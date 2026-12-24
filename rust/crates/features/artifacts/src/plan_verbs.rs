//! The plan verbs `present`, `amend`, `approve` and `close`.
//! Each verb changes one session's `plans.json` under the session's lock. It loads the registry, changes the plans,
//! saves the registry and marks the sidebar dirty. Then it broadcasts `plan_updated` after the lock is released.
//! `present` and
//! `amend` also check the page with the plan assertion set before they bind it. The reads and the projection belong to
//! `plans`. The check belongs to `artifact_check`.

use std::collections::HashMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};

use charliebot_core::artifact_genre::Genre;
use charliebot_core::{event_types, posix_path, str_methods, text_repr, timefmt};
use charliebot_services::FeatureContext;
use charliebot_store::Store;
use charliebot_store::compact::CompactValue;
use charliebot_store::sidebar_state;
use charliebot_tasks::cold_read;
use charliebot_tasks::plan_close_gate;
use serde_json::{Map, Value, json};
use tokio::sync::{Mutex, OwnedMutexGuard};

use crate::artifact_check;
use crate::plan_diff;
use crate::plan_paths;
use crate::plans::{self, EscapedError, PLANS_FILE, PlanCloseMode};

/// How a verb fails, as its route answers it.
#[derive(Debug)]
pub(crate) enum VerbError {
  /// A refusal of the verb: the route answers 400 with the message as `detail`.
  Refused(String),
  /// An exception that is not a `ValueError`: the unhandled-exception 500. The kind names the exception class the
  /// route reports.
  Failed { kind: &'static str, detail: String },
}

/// The per-session locks of the verbs. A session's lock is made by its first verb and kept.
#[derive(Default)]
pub(crate) struct SessionLocks {
  locks: StdMutex<HashMap<String, Arc<Mutex<()>>>>,
}

impl SessionLocks {
  async fn lock(&self, session_id: &str) -> OwnedMutexGuard<()> {
    let lock = {
      let mut locks = self.locks.lock().expect("the session lock map is not poisoned");
      Arc::clone(locks.entry(session_id.to_string()).or_default())
    };
    lock.lock_owned().await
  }
}

/// The version fields of an `amend` request: the plan it extends, its trigger, its note and its base.
pub(crate) struct Amendment {
  /// The plan to extend, or `None` for the one open lineage.
  pub(crate) plan_id: Option<Value>,
  pub(crate) trigger: String,
  pub(crate) note: String,
  /// The base the version records, or `null`.
  pub(crate) base: Value,
}

/// `present(session_id, file, title, base)`: registers `file` as version 1 of a new plan lineage. Answers `{plan, v, state}`.
pub(crate) async fn present(
  features: &FeatureContext,
  locks: &SessionLocks,
  session_id: &str,
  file: &str,
  title: String,
  base: Value,
) -> Result<Value, VerbError> {
  let path = registry_path(features, session_id);
  let (plan_id, state) = {
    let _guard = locks.lock(session_id).await;
    let mut registry = read_registry(path.clone()).await?;
    let file_relative =
      validate_new_version_file(features, session_id, file, plans_of(&registry)?, None).await?;
    let plans = plans_of_mut(&mut registry)?;
    let plan_id = next_plan_id(plans)?;
    let version = plans::version_entry(
      json!(1),
      &file_relative,
      &timefmt::utc_now_iso(),
      "initial",
      base,
      Value::Null,
    );
    let plan = plans::lineage_entry(plan_id.clone(), &title, vec![version]);
    let state = plans::derive_state_str(plan_map(&plan)?).map_err(VerbError::Refused)?;
    plans.push(plan);
    write_registry(path, session_id.to_string(), registry).await?;
    (plan_id, state)
  };
  broadcast(features, session_id, &plan_id).await?;
  Ok(json!({"plan": plan_id, "v": 1, "state": state}))
}

/// `amend(session_id, file, note, plan_id, trigger, base)`: appends `file` as the next version of one open lineage.
/// Answers `{plan, v, state}`. The verb refuses a blank note first, before it reads the registry. The candidate keeps
/// the section 1 words of the lineage's most recent registered version, and it runs `non-goals-line` only when the
/// lineage's first registered version carries the paragraph.
pub(crate) async fn amend(
  features: &FeatureContext,
  locks: &SessionLocks,
  session_id: &str,
  file: &str,
  amendment: Amendment,
) -> Result<Value, VerbError> {
  if amendment.note.trim_matches(str_methods::is_whitespace).is_empty() {
    return Err(VerbError::Refused(
      "amend requires a non-empty --note stating why this version differs from its predecessor"
        .to_string(),
    ));
  }
  let path = registry_path(features, session_id);
  let (plan_id, v, state) = {
    let _guard = locks.lock(session_id).await;
    let mut registry = read_registry(path.clone()).await?;
    let plans = plans_of_mut(&mut registry)?;
    let index = resolve_target_plan_for_amend(plans, amendment.plan_id.as_ref())?;
    let only = amend_assertion_names(features, session_id, &plans[index]).await?;
    let file_relative = validate_new_version_file(features, session_id, file, plans, only).await?;
    let plan = plan_map_mut(&mut plans[index])?;
    enforce_section1_freeze(features, session_id, plan, &file_relative).await?;
    let v = next_version_number(versions_of(plan)?)?;
    let version = plans::version_entry(
      v.clone(),
      &file_relative,
      &timefmt::utc_now_iso(),
      &amendment.trigger,
      amendment.base,
      Value::String(amendment.note),
    );
    let Some(Value::Array(versions)) = plan.get_mut("versions") else {
      unreachable!("the versions list was read above");
    };
    versions.push(version);
    plan.insert("takeoff".to_string(), Value::Null);
    let plan_id = id_of(plan)?.clone();
    let state = plans::derive_state_str(plan).map_err(VerbError::Refused)?;
    write_registry(path, session_id.to_string(), registry).await?;
    (plan_id, v, state)
  };
  broadcast(features, session_id, &plan_id).await?;
  Ok(json!({"plan": plan_id, "v": v, "state": state}))
}

/// `approve(session_id, plan_id)`: records the approval against the latest version of one plan. `plan_id` names the
/// plan, or `None` names the one open plan. Answers `{plan, v, state}`.
pub(crate) async fn approve(
  features: &FeatureContext,
  locks: &SessionLocks,
  session_id: &str,
  plan_id: Option<Value>,
) -> Result<Value, VerbError> {
  let plan =
    mutate(features, locks, session_id, move |plans| approve_plan(plans, plan_id.as_ref())).await?;
  let plan_id = id_of(&plan)?.clone();
  broadcast(features, session_id, &plan_id).await?;
  let v = plan["takeoff"]["v"].clone();
  let state = plans::derive_state_str(&plan).map_err(VerbError::Refused)?;
  Ok(json!({"plan": plan_id, "v": v, "state": state}))
}

/// `close(session_id, plan_id, close_as, report)`: terminates one plan as `close_as`. `report` is the session-relative
/// delivery file a covered plan's `completed` close is checked against. Answers `{plan, state}`.
pub(crate) async fn close(
  features: &FeatureContext,
  locks: &SessionLocks,
  session_id: &str,
  plan_id: Value,
  close_as: PlanCloseMode,
  report: Option<String>,
) -> Result<Value, VerbError> {
  let changed = plan_id.clone();
  let store = Arc::clone(&features.store);
  let session = session_id.to_string();
  let plan = mutate(features, locks, session_id, move |plans| {
    close_plan_gated(&store, &session, plans, &changed, close_as, report.as_deref())
  })
  .await?;
  broadcast(features, session_id, &plan_id).await?;
  let state = plans::derive_state_str(&plan).map_err(VerbError::Refused)?;
  Ok(json!({"plan": plan_id, "state": state}))
}

/// One locked read-modify-write of the session's plan registry: `change` applies to its plans list, and the
/// registry is saved. The verb's plan, as `change` returns it, comes back once the lock is released. The file work
/// runs on the blocking pool.
async fn mutate<F>(
  features: &FeatureContext,
  locks: &SessionLocks,
  session_id: &str,
  change: F,
) -> Result<Map<String, Value>, VerbError>
where
  F: FnOnce(&mut Vec<Value>) -> Result<Map<String, Value>, VerbError> + Send + 'static,
{
  let path = registry_path(features, session_id);
  let _guard = locks.lock(session_id).await;
  let session_id = session_id.to_string();
  blocking(move || {
    let mut registry = load(&path)?;
    let plan = change(plans_of_mut(&mut registry)?)?;
    save(&path, &session_id, &registry)?;
    Ok(plan)
  })
  .await
}

/// One file step on the blocking pool. A step that the pool cannot finish is a `RuntimeError` of the verb.
async fn blocking<T, F>(step: F) -> Result<T, VerbError>
where
  F: FnOnce() -> Result<T, VerbError> + Send + 'static,
  T: Send + 'static,
{
  tokio::task::spawn_blocking(step)
    .await
    .map_err(|error| VerbError::Failed { kind: "RuntimeError", detail: error.to_string() })?
}

fn registry_path(features: &FeatureContext, session_id: &str) -> PathBuf {
  features.store.session_dir(session_id).join(PLANS_FILE)
}

/// `load` on the blocking pool.
async fn read_registry(path: PathBuf) -> Result<Value, VerbError> {
  blocking(move || load(&path)).await
}

/// A save on the blocking pool, with the lock still held by the caller.
async fn write_registry(
  path: PathBuf,
  session_id: String,
  registry: Value,
) -> Result<(), VerbError> {
  blocking(move || save(&path, &session_id, &registry)).await
}

/// The raw registry of a session, unknown keys included. An absent file reads as no plans. Bytes that do not
/// decode are the `ValueError` the verb answers 400 with. A file that cannot be read escapes as the 500.
fn load(path: &Path) -> Result<Value, VerbError> {
  if !plan_paths::exists(path).map_err(|error| escaped(plans::os_escape(&error, path)))? {
    return Ok(json!({"plans": []}));
  }
  let bytes = fs::read(path).map_err(|error| escaped(plans::os_escape(&error, path)))?;
  plans::decode_registry(&bytes).map_err(VerbError::Refused)
}

/// The write of the projected registry, followed by marking the session's sidebar row dirty. The write creates no
/// directory, so a session directory that is gone fails the save.
fn save(path: &Path, session_id: &str, registry: &Value) -> Result<(), VerbError> {
  let projected = plans::project_registry(plans_of(registry)?).map_err(VerbError::Refused)?;
  plans::publish_registry(path, &projected)
    .map_err(|error| escaped(plans::os_escape(&error, path)))?;
  sidebar_state::mark_sidebar_dirty(session_id);
  Ok(())
}

/// The `plan_updated` frame on the session's channel.
async fn broadcast(
  features: &FeatureContext,
  session_id: &str,
  plan_id: &Value,
) -> Result<(), VerbError> {
  let frame = json!({"type": "plan_updated", "session_id": session_id, "plan_id": plan_id});
  features
    .store
    .broadcast_only(session_id, frame)
    .await
    .map_err(|error| VerbError::Failed { kind: "RuntimeError", detail: error.to_string() })
}

/// The session-relative path of a file that may back a new version.
/// The file must lie in the session directory, pass the plan assertion set (the `only` names when given, the whole
/// set otherwise), and back no version yet. The caller holds the session lock and passes the registry's plans.
async fn validate_new_version_file(
  features: &FeatureContext,
  session_id: &str,
  file: &str,
  plans: &[Value],
  only: Option<Vec<String>>,
) -> Result<String, VerbError> {
  let file = posix_path::normpath(file);
  let file_relative = validate_file_in_session_dir(features, session_id, &file)?;
  let artifact = features.store.session_dir(session_id).join(&file_relative);
  let config = features
    .config
    .get()
    .map_err(|error| VerbError::Failed { kind: "RuntimeError", detail: error.to_string() })?;
  let repo_root = &features.services.repo_root;
  let outcomes = artifact_check::run_assertions(
    Genre::Plan,
    artifact,
    &config,
    repo_root.as_ref().clone(),
    only,
    &features.hooks,
  )
  .await
  .map_err(|error| VerbError::Failed { kind: "RuntimeError", detail: format!("{error:#}") })?;
  let failures: Vec<String> = outcomes
    .iter()
    .filter(|outcome| !outcome.passed)
    .map(|outcome| format!("{}: {}", outcome.name, outcome.detail))
    .collect();
  if !failures.is_empty() {
    return Err(VerbError::Refused(format!(
      "plan artifact fails {} check assertion(s): {}. Measure locally with: charliebot artifact check <artifact.html> --genre plan --assertions-only",
      failures.len(),
      failures.join("; ")
    )));
  }
  if let Some((plan_id, v)) = find_binding_by_file(plans, &file_relative)? {
    return Err(VerbError::Refused(format!(
      "file {} already bound to plan {} v{}",
      text_repr::str_repr(&file),
      text_repr::value_str(&plan_id),
      text_repr::value_str(&v)
    )));
  }
  Ok(file_relative)
}

/// The session-relative path of a file that lies in the session directory and exists. The caller passes the
/// normalized spelling, which the messages name.
fn validate_file_in_session_dir(
  features: &FeatureContext,
  session_id: &str,
  file: &str,
) -> Result<String, VerbError> {
  // A NUL byte refuses before any containment check.
  if file.contains('\0') {
    return Err(VerbError::Refused("lstat: embedded null character in path".to_string()));
  }
  let session_dir = features.store.session_dir(session_id);
  let (candidate, relative) = plan_paths::resolve_plan_file(&session_dir, file);
  let Some(relative) = relative else {
    return Err(VerbError::Refused(format!(
      "file {} resolves outside the session directory",
      text_repr::str_repr(file)
    )));
  };
  if !plan_paths::exists(&candidate)
    .map_err(|error| escaped(plans::os_escape(&error, &candidate)))?
  {
    return Err(VerbError::Refused(format!(
      "file {} not found inside the session directory",
      text_repr::str_repr(file)
    )));
  }
  Ok(relative.to_string_lossy().into_owned())
}

/// The `only` list of an amend's assertion run: the whole plan set when the lineage's first registered version
/// carries the `p.non-goals` paragraph, and the set without `non-goals-line` otherwise. A first version whose file is
/// gone from disk counts as carrying none, so an in-flight lineage never gains the paragraph by force.
async fn amend_assertion_names(
  features: &FeatureContext,
  session_id: &str,
  plan: &Value,
) -> Result<Option<Vec<String>>, VerbError> {
  let versions = versions_of(plan_map(plan)?)?;
  let Some(first) = versions.first() else {
    return Err(VerbError::Refused("the lineage has no registered version to amend".to_string()));
  };
  let first_file = version_file(first)?;
  let first_source = read_session_file(features, session_id, &first_file).await?;
  let carries = match &first_source {
    Some(source) => artifact_check::page_has_non_goals(source)
      .map_err(|error| VerbError::Failed { kind: "RuntimeError", detail: format!("{error:#}") })?,
    None => false,
  };
  Ok((!carries).then(|| {
    artifact_check::assertion_names_excluding(Genre::Plan, &[artifact_check::NON_GOALS_LINE])
  }))
}

/// The section 1 freeze: the candidate keeps the section 1 words of the lineage's most recent registered version. A
/// change to them is a refusal, because only a user reply that changes the goal can — and that reply opens a new
/// lineage through `present`.
async fn enforce_section1_freeze(
  features: &FeatureContext,
  session_id: &str,
  plan: &Map<String, Value>,
  candidate_relative: &str,
) -> Result<(), VerbError> {
  let versions = versions_of(plan)?;
  let latest = versions.last().expect("a plan carries at least one version");
  let latest_relative = version_file(latest)?;
  let latest_source = read_session_file(features, session_id, &latest_relative).await?.ok_or_else(|| {
    VerbError::Refused(format!(
      "plan amend cannot read the lineage's most recent registered version {}: the file is gone from the session \
         directory",
      text_repr::str_repr(&latest_relative)
    ))
  })?;
  let candidate_source = read_session_file(features, session_id, candidate_relative)
    .await?
    .expect("the candidate file was read by the assertion run above");
  let missing = || {
    VerbError::Refused(
      "plan amend cannot compare section 1: a version page has no Problem / Goal section"
        .to_string(),
    )
  };
  let latest_section = artifact_check::section_text(&latest_source, GOAL_SECTION_TITLE)
    .map_err(|error| runtime_failure(format!("{error:#}")))?
    .ok_or_else(missing)?;
  let candidate_section = artifact_check::section_text(&candidate_source, GOAL_SECTION_TITLE)
    .map_err(|error| runtime_failure(format!("{error:#}")))?
    .ok_or_else(missing)?;
  let diff = plan_diff::diff_text(
    &format!("<p>{latest_section}</p>"),
    &format!("<p>{candidate_section}</p>"),
  )
  .map_err(|error| runtime_failure(format!("{error:#}")))?;
  if !diff.trim().is_empty() {
    return Err(VerbError::Refused(format!(
      "plan amend refuses a section 1 change; a user reply that changes the goal opens a new lineage:\n{diff}"
    )));
  }
  Ok(())
}

/// The title a plan's goal section carries on its first h2.
const GOAL_SECTION_TITLE: &str = "Problem / Goal";

fn runtime_failure(error: String) -> VerbError {
  VerbError::Failed { kind: "RuntimeError", detail: error }
}

/// The session-relative file of one registered version.
fn version_file(version: &Value) -> Result<String, VerbError> {
  let file = plan_map(version)?.get("file").ok_or_else(|| key_error("file"))?;
  match file {
    Value::String(file) => Ok(file.clone()),
    other => {
      Err(type_error(format!("a version's file must be a string, got {}", plans::type_name(other))))
    }
  }
}

/// The text of a session-relative file, read on the blocking pool. `None` when the file is gone.
async fn read_session_file(
  features: &FeatureContext,
  session_id: &str,
  file_relative: &str,
) -> Result<Option<String>, VerbError> {
  let path = features.store.session_dir(session_id).join(file_relative);
  blocking(move || match fs::read_to_string(&path) {
    Ok(text) => Ok(Some(text)),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
    Err(error) => Err(escaped(plans::os_escape(&error, &path))),
  })
  .await
}

/// The plan id and version number of the first version whose file, normalized, is
/// `file`. Both sides are normalized, so a registry row spelled `./artifacts/c.html` matches `artifacts/c.html`.
fn find_binding_by_file(plans: &[Value], file: &str) -> Result<Option<(Value, Value)>, VerbError> {
  for plan in plans {
    let plan_fields = plan_map(plan)?;
    for version in versions_of(plan_fields)? {
      let bound = plan_map(version)?.get("file").ok_or_else(|| key_error("file"))?;
      let Value::String(bound) = bound else {
        return Err(type_error(format!(
          "normpath() argument must be str, not {}",
          plans::type_name(bound)
        )));
      };
      if posix_path::normpath(bound) == file {
        let v = plan_map(version)?.get("v").ok_or_else(|| key_error("v"))?;
        return Ok(Some((id_of(plan_fields)?.clone(), v.clone())));
      }
    }
  }
  Ok(None)
}

/// The index of the plan an amend extends. A named plan must be open. With
/// no id, the one open lineage is the target.
fn resolve_target_plan_for_amend(
  plans: &[Value],
  plan_id: Option<&Value>,
) -> Result<usize, VerbError> {
  let Some(plan_id) = plan_id else {
    return match open_candidates(plans)?.as_slice() {
      [] => Err(VerbError::Refused(
        "no open lineage to amend; pass --plan to amend an approved one".to_string(),
      )),
      [index] => Ok(*index),
      several => Err(VerbError::Refused(format!(
        "amend requires --plan (multiple open lineages: {})",
        candidate_ids(plans, several)?
      ))),
    };
  };
  require_open_plan(plans, plan_id)
}

/// The change of `approve`: the named plan, or the one open plan, gains a takeoff at its latest version.
fn approve_plan(
  plans: &mut [Value],
  plan_id: Option<&Value>,
) -> Result<Map<String, Value>, VerbError> {
  let index = match plan_id {
    Some(plan_id) => {
      let index = require_open_plan(plans, plan_id)?;
      if !absent(plan_map(&plans[index])?, "takeoff") {
        return Err(VerbError::Refused(format!(
          "plan {} is already approved",
          text_repr::value_str(plan_id)
        )));
      }
      index
    }
    None => match open_candidates(plans)?.as_slice() {
      [] => return Err(VerbError::Refused("no plan available for approval".to_string())),
      [index] => *index,
      several => {
        return Err(VerbError::Refused(format!(
          "approve requires --plan (multiple candidates: {})",
          candidate_ids(plans, several)?
        )));
      }
    },
  };
  let plan = plan_map_mut(&mut plans[index])?;
  let v = latest_version_number(plan)?;
  plan.insert("takeoff".to_string(), plans::takeoff_entry(v, &timefmt::utc_now_iso()));
  Ok(plan.clone())
}

/// The change of `close`: a `report` belongs to a `completed` close alone, and a covered plan closed as `completed`
/// passes the plan-close gate before the closed mark lands.
fn close_plan_gated(
  store: &Store,
  session_id: &str,
  plans: &mut [Value],
  plan_id: &Value,
  close_as: PlanCloseMode,
  report: Option<&str>,
) -> Result<Map<String, Value>, VerbError> {
  if report.is_some() && close_as != PlanCloseMode::Completed {
    return Err(VerbError::Refused(format!(
      "--report belongs to a completed close; plan {} closes as {} without it",
      text_repr::value_str(plan_id),
      close_as.as_str()
    )));
  }
  let index = require_plan(plans, plan_id)?;
  let gated = close_as == PlanCloseMode::Completed && plan_close_gate::covered_open(&plans[index]);
  if gated {
    verify_plan_close(store, session_id, &plans[index], report)?;
  }
  close_plan(plans, plan_id, close_as)
}

/// The server half of the plan-close gate. The report file's digest must match a recorded `plan_close` check of the
/// same plan and approved version that has no findings, or that sits at the third submission or later; anything else
/// refuses the close, so a direct call that skipped the read cannot close a covered plan.
fn verify_plan_close(
  store: &Store,
  session_id: &str,
  plan: &Value,
  report: Option<&str>,
) -> Result<(), VerbError> {
  let plan_id = plan.get("id").cloned().unwrap_or(Value::Null);
  let Some(report) = report else {
    return Err(VerbError::Refused(format!(
      "closing plan {} as completed needs --report <file>: the delivery page or a text file with the delivery text",
      text_repr::value_str(&plan_id)
    )));
  };
  let session_dir = store.session_dir(session_id);
  let (candidate, relative) =
    plan_paths::resolve_plan_file(&session_dir, &posix_path::normpath(report));
  if relative.is_none() {
    return Err(VerbError::Refused(format!(
      "report {} resolves outside the session directory",
      text_repr::str_repr(report)
    )));
  }
  let bytes = match fs::read(&candidate) {
    Ok(bytes) => bytes,
    Err(error) if error.kind() == ErrorKind::NotFound => {
      return Err(VerbError::Refused(format!(
        "report {} not found inside the session directory",
        text_repr::str_repr(report)
      )));
    }
    Err(error) => return Err(escaped(plans::os_escape(&error, &candidate))),
  };
  if bytes.is_empty() {
    return Err(VerbError::Refused(format!("report {} is empty", text_repr::str_repr(report))));
  }
  let digest = text_repr::sha256_bytes_hex(&bytes);
  let target = plan_close_gate::close_target(plan);
  let events = store
    .chat_facts_of_types_sync(session_id, &[event_types::COLD_READ_CHECK])
    .map_err(|error| VerbError::Failed { kind: "RuntimeError", detail: error.to_string() })?;
  let mut position = 0usize;
  let mut allowed = false;
  for event in &events {
    if event.get("name").and_then(CompactValue::as_str) != Some(cold_read::PLAN_CLOSE)
      || event.get("target").and_then(CompactValue::as_str) != Some(target.as_str())
    {
      continue;
    }
    position += 1;
    if event.get(cold_read::REPORT_SHA256_FIELD).and_then(CompactValue::as_str)
      != Some(digest.as_str())
    {
      continue;
    }
    let no_findings = event
      .get("findings")
      .and_then(CompactValue::as_array)
      .is_none_or(|findings| findings.is_empty());
    if no_findings || position >= 3 {
      allowed = true;
    }
  }
  if allowed {
    return Ok(());
  }
  Err(VerbError::Refused(format!(
    "closing plan {} as completed needs a plan_close record of report {} for the approved plan and version; \
     run `charliebot plan close --plan {} --as completed --report {}` so the delivery is compared first",
    text_repr::value_str(&plan_id),
    text_repr::str_repr(report),
    text_repr::value_str(&plan_id),
    text_repr::str_repr(report)
  )))
}

/// The change of `close`: the named plan gains a closed mark that names its mode.
fn close_plan(
  plans: &mut [Value],
  plan_id: &Value,
  close_as: PlanCloseMode,
) -> Result<Map<String, Value>, VerbError> {
  let index = require_plan(plans, plan_id)?;
  let plan = plan_map_mut(&mut plans[index])?;
  if !absent(plan, "closed") {
    return Err(VerbError::Refused(format!(
      "plan {} is already closed ({})",
      text_repr::value_str(plan_id),
      closed_as_repr(plan)?
    )));
  }
  plan.insert("closed".to_string(), plans::closed_entry(close_as, &timefmt::utc_now_iso()));
  Ok(plan.clone())
}

/// The index of the plan with this id, which must not be closed.
fn require_open_plan(plans: &[Value], plan_id: &Value) -> Result<usize, VerbError> {
  let index = require_plan(plans, plan_id)?;
  let plan = plan_map(&plans[index])?;
  if !absent(plan, "closed") {
    return Err(VerbError::Refused(format!(
      "plan {} is closed ({})",
      text_repr::value_str(plan_id),
      closed_as_repr(plan)?
    )));
  }
  Ok(index)
}

/// The index of the plan with this id. The scan stops at the first match, and a plan that is not a JSON object fails
/// the scan before it.
fn require_plan(plans: &[Value], plan_id: &Value) -> Result<usize, VerbError> {
  let indexed_plans = plans.iter().enumerate();
  for (index, plan) in indexed_plans {
    if plan_map(plan)?.get("id") == Some(plan_id) {
      return Ok(index);
    }
  }
  Err(VerbError::Refused(format!("plan {} not found in session", text_repr::value_str(plan_id))))
}

/// The indices of the plans with neither a closed mark nor a takeoff, in registry order.
fn open_candidates(plans: &[Value]) -> Result<Vec<usize>, VerbError> {
  let mut candidates = Vec::new();
  let indexed_plans = plans.iter().enumerate();
  for (index, plan) in indexed_plans {
    let plan = plan_map(plan)?;
    if absent(plan, "closed") && absent(plan, "takeoff") {
      candidates.push(index);
    }
  }
  Ok(candidates)
}

/// The ids of the plans at `candidates`, joined as the refusal messages list them.
fn candidate_ids(plans: &[Value], candidates: &[usize]) -> Result<String, VerbError> {
  let ids = candidates
    .iter()
    .map(|&index| plan_map(&plans[index]).and_then(id_of).map(text_repr::value_str))
    .collect::<Result<Vec<_>, _>>()?;
  Ok(ids.join(", "))
}

/// The number of the latest version. An empty list is the `IndexError` the verb reports.
fn latest_version_number(plan: &Map<String, Value>) -> Result<Value, VerbError> {
  let latest = versions_of(plan)?.last().ok_or_else(|| VerbError::Failed {
    kind: text_repr::INDEX_ERROR,
    detail: text_repr::LIST_INDEX_OUT_OF_RANGE.to_string(),
  })?;
  plan_map(latest)?.get("v").cloned().ok_or_else(|| key_error("v"))
}

/// The id a new lineage takes: one more than the largest plan id, or 1 with no plans. Plan ids are integers, as the
/// verbs write them. Another type fails the largest-id scan, and the verb answers 500.
fn next_plan_id(plans: &[Value]) -> Result<Value, VerbError> {
  let largest = max_integer(
    plans.iter().map(|plan| -> Result<i64, VerbError> { integer_of(id_of(plan_map(plan)?)?) }),
  )?;
  let next = match largest {
    None => 1,
    Some(largest) => largest.checked_add(1).ok_or_else(|| VerbError::Failed {
      kind: "OverflowError",
      detail: "plan id is too large".to_string(),
    })?,
  };
  Ok(json!(next))
}

/// The number of the next version: one more than the largest version number. An empty list is the `ValueError`
/// the verb answers 400 with.
fn next_version_number(versions: &[Value]) -> Result<Value, VerbError> {
  let largest = max_integer(versions.iter().map(|version| -> Result<i64, VerbError> {
    integer_of(plan_map(version)?.get("v").ok_or_else(|| key_error("v"))?)
  }))?;
  let largest =
    largest.ok_or_else(|| VerbError::Refused("max() iterable argument is empty".to_string()))?;
  let next = largest.checked_add(1).ok_or_else(|| VerbError::Failed {
    kind: "OverflowError",
    detail: "version number is too large".to_string(),
  })?;
  Ok(json!(next))
}

/// The largest of `values`, or `None` for no values. The first failing value stops the scan.
fn max_integer(
  values: impl Iterator<Item = Result<i64, VerbError>>,
) -> Result<Option<i64>, VerbError> {
  let mut largest = None;
  for value in values {
    let value = value?;
    largest = Some(largest.map_or(value, |largest: i64| largest.max(value)));
  }
  Ok(largest)
}

/// An integer field of the registry. A value of another type fails the check the verb answers 500 with.
fn integer_of(value: &Value) -> Result<i64, VerbError> {
  value
    .as_i64()
    .ok_or_else(|| type_error(format!("expected an integer, got {}", plans::type_name(value))))
}

/// The versions of a plan, as the `[...]` lookup and the `.get` of the verbs read them. A list is the only type that holds them.
fn versions_of(plan: &Map<String, Value>) -> Result<&Vec<Value>, VerbError> {
  match plan.get("versions").ok_or_else(|| key_error("versions"))? {
    Value::Array(versions) => Ok(versions),
    other => Err(type_error(format!("versions must be a list, got {}", plans::type_name(other)))),
  }
}

/// A missing key and a null value both read as absent.
fn absent(plan: &Map<String, Value>, key: &str) -> bool {
  plan.get(key).is_none_or(Value::is_null)
}

/// The close mode a closed plan names, in the registry's repr form (`value_repr`).
fn closed_as_repr(plan: &Map<String, Value>) -> Result<String, VerbError> {
  let closed = plan.get("closed").unwrap_or(&Value::Null);
  let Value::Object(closed) = closed else {
    return Err(type_error(text_repr::not_subscriptable(plans::type_name(closed))));
  };
  Ok(plans::value_repr(closed.get("as").ok_or_else(|| key_error("as"))?))
}

/// The plan's id, which a plan without one lacks.
fn id_of(plan: &Map<String, Value>) -> Result<&Value, VerbError> {
  plan.get("id").ok_or_else(|| key_error("id"))
}

/// The registry's plans list. A top level that is not a JSON object, or a registry without a list of plans,
/// fails the lookup, so the verb answers 500.
fn plans_of(registry: &Value) -> Result<&Vec<Value>, VerbError> {
  let Value::Object(registry) = registry else {
    return Err(type_error(text_repr::not_subscriptable(plans::type_name(registry))));
  };
  match registry.get("plans") {
    Some(Value::Array(plans)) => Ok(plans),
    Some(other) => {
      Err(type_error(format!("plans must be a list, got {}", plans::type_name(other))))
    }
    None => Err(key_error("plans")),
  }
}

/// The registry's plans list, as a list to change.
fn plans_of_mut(registry: &mut Value) -> Result<&mut Vec<Value>, VerbError> {
  let Value::Object(registry) = registry else {
    return Err(type_error(text_repr::not_subscriptable(plans::type_name(registry))));
  };
  match registry.get_mut("plans") {
    Some(Value::Array(plans)) => Ok(plans),
    Some(other) => {
      Err(type_error(format!("plans must be a list, got {}", plans::type_name(other))))
    }
    None => Err(key_error("plans")),
  }
}

/// A plan or a version as a JSON object. A value that is not one fails the `.get` or the subscript the verbs make
/// on it.
fn plan_map(plan: &Value) -> Result<&Map<String, Value>, VerbError> {
  plan.as_object().ok_or_else(|| attribute_error(plan))
}

fn plan_map_mut(plan: &mut Value) -> Result<&mut Map<String, Value>, VerbError> {
  let kind = plans::type_name(plan);
  plan.as_object_mut().ok_or_else(|| attribute_error_named(kind))
}

fn attribute_error(plan: &Value) -> VerbError {
  attribute_error_named(plans::type_name(plan))
}

fn attribute_error_named(kind: &str) -> VerbError {
  VerbError::Failed { kind: "AttributeError", detail: text_repr::no_attribute(kind, "get") }
}

fn key_error(key: &str) -> VerbError {
  VerbError::Failed { kind: "KeyError", detail: text_repr::str_repr(key) }
}

fn type_error(detail: String) -> VerbError {
  VerbError::Failed { kind: "TypeError", detail }
}

fn escaped(error: EscapedError) -> VerbError {
  VerbError::Failed { kind: error.kind, detail: error.detail }
}

#[cfg(test)]
mod tests {
  use std::fs;

  use charliebot_store::{Subscription, session_channel};

  use super::*;
  use crate::test_support::{
    APPROVED_REGISTRY, AWAITING_REGISTRY, CLOSED_REGISTRY, TWO_AWAITING_REGISTRY, plan_page,
    plan_session, session_with_registry, write_plan_artifact,
  };

  fn registry_bytes(features: &FeatureContext, session_id: &str) -> Vec<u8> {
    fs::read(features.store.session_dir(session_id).join(PLANS_FILE))
      .expect("the registry is on disk")
  }

  async fn next_frame(subscription: &mut Subscription) -> Value {
    serde_json::from_str(&subscription.recv().await.expect("the verb broadcasts a frame"))
      .expect("the frame is JSON")
  }

  fn amendment(plan_id: Option<Value>, note: &str) -> Amendment {
    Amendment {
      plan_id,
      trigger: "feedback".to_string(),
      note: note.to_string(),
      base: Value::Null,
    }
  }

  /// `present` of `file` as a new lineage titled `P1`, with no base.
  async fn present_p1(
    features: &FeatureContext,
    session_id: &str,
    file: &str,
  ) -> Result<Value, VerbError> {
    present(features, &SessionLocks::default(), session_id, file, "P1".to_string(), Value::Null)
      .await
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn present_returns_awaiting_approval() {
    let (_home, features) = plan_session("sess", None);
    write_plan_artifact(&features, "sess", "plan_01.html", &plan_page("Ship the fix."));
    let result = present_p1(&features, "sess", "artifacts/plan_01.html").await;
    assert_eq!(
      result.expect("the presentation succeeds"),
      json!({"plan": 1, "v": 1, "state": "awaiting approval"})
    );
  }

  /// A file bound by one version refuses a second binding under its other spelling, the relative or the absolute one.
  async fn cross_format_duplicate(first_absolute: bool, amend_second: bool) {
    let (_home, features) = plan_session("sess", None);
    let relative =
      write_plan_artifact(&features, "sess", "plan_01.html", &plan_page("Ship the fix."));
    let absolute = fs::canonicalize(features.store.session_dir("sess").join(&relative))
      .expect("the artifact resolves")
      .to_string_lossy()
      .into_owned();
    let (first, second) =
      if first_absolute { (&absolute, &relative) } else { (&relative, &absolute) };
    let locks = SessionLocks::default();
    present(&features, &locks, "sess", first, "P1".to_string(), Value::Null)
      .await
      .expect("the first registration succeeds");
    let error = if amend_second {
      amend(&features, &locks, "sess", second, amendment(Some(json!(1)), "why changed")).await
    } else {
      present(&features, &locks, "sess", second, "P2".to_string(), Value::Null).await
    };
    let message = format!(
      "file {} already bound to plan 1 v1",
      text_repr::str_repr(&posix_path::normpath(second))
    );
    assert!(matches!(&error, Err(VerbError::Refused(detail)) if *detail == message), "{error:?}");
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn cross_format_duplicate_present_after_a_relative_present() {
    cross_format_duplicate(false, false).await;
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn cross_format_duplicate_present_after_an_absolute_present() {
    cross_format_duplicate(true, false).await;
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn cross_format_duplicate_amend_after_a_relative_present() {
    cross_format_duplicate(false, true).await;
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn cross_format_duplicate_amend_after_an_absolute_present() {
    cross_format_duplicate(true, true).await;
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn present_refuses_a_file_outside_the_session_directory() {
    let (home, features) = plan_session("sess", None);
    let outside = home.path().join("outside.html");
    fs::write(&outside, plan_page("Ship the fix.")).expect("the file is written");
    let error = present_p1(&features, "sess", &outside.to_string_lossy()).await.unwrap_err();
    let file = posix_path::normpath(&outside.to_string_lossy());
    assert!(
      matches!(&error, VerbError::Refused(detail) if *detail == format!("file {} resolves outside the session directory", text_repr::str_repr(&file))),
      "{error:?}"
    );
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn present_refuses_a_nul_byte_as_resolve_does() {
    let (_home, features) = plan_session("sess", None);
    let error = present_p1(&features, "sess", "artifacts/a\0b.html").await.unwrap_err();
    assert!(
      matches!(&error, VerbError::Refused(detail) if detail == "lstat: embedded null character in path")
    );
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn present_accepts_goal_over_the_former_length_limit() {
    let (_home, features) = plan_session("sess", None);
    write_plan_artifact(&features, "sess", "plan_01.html", &plan_page(&"x".repeat(241)));
    present_p1(&features, "sess", "artifacts/plan_01.html").await.unwrap();
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn present_names_every_failed_assertion_with_the_measure_hint() {
    let (_home, features) = plan_session("sess", None);
    let broken = plan_page("Ship the fix.")
      .replace("<span class=\"n\">4</span>", "<span class=\"n\">9</span>")
      .replace("<div class=\"foot\"><p>How to respond.</p></div>", "");
    write_plan_artifact(&features, "sess", "plan_01.html", &broken);
    let error = present_p1(&features, "sess", "artifacts/plan_01.html").await.unwrap_err();
    let VerbError::Refused(detail) = &error else {
      panic!("a failed check is a refusal: {error:?}")
    };
    assert!(
      detail.starts_with("plan artifact fails 2 check assertion(s): sections-numbered: "),
      "{detail}"
    );
    assert!(detail.contains("; foot-present: "), "{detail}");
    assert!(
      detail
        .ends_with(". Measure locally with: charliebot artifact check <artifact.html> --genre plan --assertions-only"),
      "{detail}"
    );
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn present_refuses_a_page_with_a_retired_prefix_link_before_registering_it() {
    let (_home, features) = plan_session("sess", None);
    let page =
      plan_page(r#"The result is <a href="https://example.invalid/files/result.tsv">here</a>."#);
    write_plan_artifact(&features, "sess", "plan_01.html", &page);

    let error = present_p1(&features, "sess", "artifacts/plan_01.html").await.unwrap_err();

    let VerbError::Refused(detail) = error else { panic!("the raw link is refused: {error:?}") };
    assert!(
      detail.starts_with("plan artifact fails 1 check assertion(s): link-renderable: "),
      "{detail}"
    );
    assert!(detail.contains("result.tsv"), "{detail}");
    assert!(detail.contains("block"), "{detail}");
    assert!(detail.contains("link an HTML page, or the directory that holds the file"), "{detail}");
    assert!(!features.store.session_dir("sess").join(PLANS_FILE).exists());
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn amend_requires_non_empty_note() {
    let (_home, features) = plan_session("sess", None);
    write_plan_artifact(&features, "sess", "plan_01.html", &plan_page("Ship the fix."));
    present_p1(&features, "sess", "artifacts/plan_01.html")
      .await
      .expect("the first registration succeeds");
    let f2 = write_plan_artifact(&features, "sess", "plan_02.html", &plan_page("Ship the fix."));
    let error =
      amend(&features, &SessionLocks::default(), "sess", &f2, amendment(Some(json!(1)), ""))
        .await
        .unwrap_err();
    assert!(
      matches!(&error, VerbError::Refused(detail) if detail.starts_with("amend requires a non-empty --note")),
      "{error:?}"
    );
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn amend_requires_non_empty_note_whitespace() {
    let (_home, features) = plan_session("sess", None);
    write_plan_artifact(&features, "sess", "plan_01.html", &plan_page("Ship the fix."));
    present_p1(&features, "sess", "artifacts/plan_01.html")
      .await
      .expect("the first registration succeeds");
    let f2 = write_plan_artifact(&features, "sess", "plan_02.html", &plan_page("Ship the fix."));
    let error =
      amend(&features, &SessionLocks::default(), "sess", &f2, amendment(Some(json!(1)), "   "))
        .await
        .unwrap_err();
    assert!(
      matches!(&error, VerbError::Refused(detail) if detail.starts_with("amend requires a non-empty --note")),
      "{error:?}"
    );
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn plans_json_shape_matches_schema() {
    let (_home, features) = plan_session("sess", None);
    write_plan_artifact(&features, "sess", "plan_01.html", &plan_page("Ship the fix."));
    let base = json!({"repo": "r", "branch": "b", "sha": "s"});
    present(
      &features,
      &SessionLocks::default(),
      "sess",
      "artifacts/plan_01.html",
      "P1".to_string(),
      base.clone(),
    )
    .await
    .expect("the presentation succeeds");
    let data: Value =
      serde_json::from_slice(&registry_bytes(&features, "sess")).expect("the registry is JSON");
    assert_eq!(
      data.as_object().expect("the registry is a dict").keys().collect::<Vec<_>>(),
      ["plans"]
    );
    let plan = &data["plans"][0];
    assert_eq!(
      plan.as_object().expect("a plan is a dict").keys().collect::<Vec<_>>(),
      ["id", "title", "versions", "takeoff", "closed"]
    );
    let version = &plan["versions"][0];
    assert_eq!(
      version.as_object().expect("a version is a dict").keys().collect::<Vec<_>>(),
      ["v", "file", "created_at", "trigger", "base", "note"]
    );
    assert_eq!(version["v"], 1);
    assert_eq!(version["file"], "artifacts/plan_01.html");
    assert_eq!(version["trigger"], "initial");
    assert_eq!(version["base"], base);
    assert_eq!(version["note"], Value::Null);
    assert_eq!(plan["takeoff"], Value::Null);
    assert_eq!(plan["closed"], Value::Null);
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn present_broadcasts_the_frame_and_marks_the_sidebar() {
    let (_home, features) = plan_session("frames-present", None);
    write_plan_artifact(&features, "frames-present", "plan_01.html", &plan_page("Ship the fix."));
    let mut frames = features.store.subscribe(&session_channel("frames-present"));
    present_p1(&features, "frames-present", "artifacts/plan_01.html")
      .await
      .expect("the presentation succeeds");
    assert_eq!(
      next_frame(&mut frames).await,
      json!({"type": "plan_updated", "session_id": "frames-present", "plan_id": 1})
    );
    assert!(sidebar_state::is_dirty("frames-present"));
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn amend_appends_a_version_and_clears_the_takeoff() {
    let (_home, features) = plan_session("sess", Some(APPROVED_REGISTRY));
    // The section 1 freeze reads the lineage's most recent registered version, so its page is on disk.
    write_plan_artifact(&features, "sess", "plan_01.html", &plan_page("Ship the fix."));
    let f2 = write_plan_artifact(&features, "sess", "plan_02.html", &plan_page("Ship the fix."));
    let result = amend(
      &features,
      &SessionLocks::default(),
      "sess",
      &f2,
      amendment(Some(json!(1)), "split it"),
    )
    .await
    .expect("the amendment succeeds");
    assert_eq!(result, json!({"plan": 1, "v": 2, "state": "awaiting approval"}));
    let data: Value =
      serde_json::from_slice(&registry_bytes(&features, "sess")).expect("the registry is JSON");
    assert_eq!(data["plans"][0]["takeoff"], Value::Null);
    assert_eq!(data["plans"][0]["versions"][1]["note"], "split it");
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn amend_refuses_without_an_open_lineage_or_with_several() {
    let (_home, features) = plan_session("closed", Some(CLOSED_REGISTRY));
    let f2 = write_plan_artifact(&features, "closed", "plan_02.html", &plan_page("Ship the fix."));
    let error = amend(&features, &SessionLocks::default(), "closed", &f2, amendment(None, "why"))
      .await
      .unwrap_err();
    assert!(
      matches!(&error, VerbError::Refused(detail) if detail == "no open lineage to amend; pass --plan to amend an approved one"),
      "{error:?}"
    );
    let (_home, features) = plan_session("two", Some(TWO_AWAITING_REGISTRY));
    let f3 = write_plan_artifact(&features, "two", "plan_03.html", &plan_page("Ship the fix."));
    let error = amend(&features, &SessionLocks::default(), "two", &f3, amendment(None, "why"))
      .await
      .unwrap_err();
    assert!(
      matches!(&error, VerbError::Refused(detail) if detail == "amend requires --plan (multiple open lineages: 1, 2)"),
      "{error:?}"
    );
  }

  /// A plan page without the closing non-goals paragraph: the form a lineage first registered before the
  /// `non-goals-line` assertion took effect keeps.
  fn page_without_non_goals(goal: &str) -> String {
    plan_page(goal).replace("<p class=\"non-goals\" data-nolabel>Non-goals: none.</p>", "")
  }

  /// Plan 1 awaiting approval at two versions whose pages carry no non-goals paragraph.
  const IN_FLIGHT_REGISTRY: &str = r#"{"plans": [{"id": 1, "title": "P1", "versions": [
    {"v": 1, "file": "artifacts/plan_01.html"}, {"v": 2, "file": "artifacts/plan_02.html"}],
    "takeoff": null, "closed": null}]}"#;

  #[tokio::test]
  #[ignore = "integration"]
  async fn present_refuses_a_page_without_the_non_goals_paragraph() {
    let (_home, features) = plan_session("sess", None);
    write_plan_artifact(
      &features,
      "sess",
      "plan_01.html",
      &page_without_non_goals("Ship the fix."),
    );
    let error = present_p1(&features, "sess", "artifacts/plan_01.html").await.unwrap_err();
    let VerbError::Refused(detail) = &error else {
      panic!("a missing non-goals paragraph is a refusal: {error:?}")
    };
    assert!(
      detail.starts_with("plan artifact fails 1 check assertion(s): non-goals-line: "),
      "{detail}"
    );
    assert!(!features.store.session_dir("sess").join(PLANS_FILE).exists());
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn amend_refuses_a_section_1_change_against_the_latest_registered_version() {
    let (_home, features) = plan_session("sess", Some(APPROVED_REGISTRY));
    write_plan_artifact(&features, "sess", "plan_01.html", &plan_page("Ship the fix."));
    let f2 = write_plan_artifact(&features, "sess", "plan_02.html", &plan_page("Ship it faster."));
    let error =
      amend(&features, &SessionLocks::default(), "sess", &f2, amendment(Some(json!(1)), "why"))
        .await
        .unwrap_err();
    let VerbError::Refused(detail) = &error else {
      panic!("a section 1 change is a refusal: {error:?}")
    };
    assert!(detail.starts_with("plan amend refuses a section 1 change"), "{detail}");
    let before = fs::read(features.store.session_dir("sess").join(PLANS_FILE))
      .expect("the registry is on disk");
    let data: Value = serde_json::from_slice(&before).expect("the registry is JSON");
    assert_eq!(data["plans"][0]["versions"].as_array().expect("the versions list").len(), 1);
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn amend_of_an_in_flight_lineage_keeps_its_landed_section_1_and_form() {
    let (_home, features) = plan_session("sess", Some(IN_FLIGHT_REGISTRY));
    // v1 carried section 1 "Goal A." and no non-goals paragraph. v2 landed with section 1 "Goal B.".
    write_plan_artifact(&features, "sess", "plan_01.html", &page_without_non_goals("Goal A."));
    write_plan_artifact(&features, "sess", "plan_02.html", &page_without_non_goals("Goal B."));
    // The candidate keeps B, changes other content, and adds no non-goals paragraph.
    let f3 = write_plan_artifact(
      &features,
      "sess",
      "plan_03.html",
      &page_without_non_goals("Goal B.")
        .replace("<p>The design.</p>", "<p>The design, extended.</p>"),
    );
    let result =
      amend(&features, &SessionLocks::default(), "sess", &f3, amendment(Some(json!(1)), "why"))
        .await
        .expect("the amendment succeeds");
    assert_eq!(result, json!({"plan": 1, "v": 3, "state": "awaiting approval"}));
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn amend_refuses_a_section_1_change_on_an_in_flight_lineage() {
    let (_home, features) = plan_session("sess", Some(IN_FLIGHT_REGISTRY));
    write_plan_artifact(&features, "sess", "plan_01.html", &page_without_non_goals("Goal A."));
    write_plan_artifact(&features, "sess", "plan_02.html", &page_without_non_goals("Goal B."));
    let f3 =
      write_plan_artifact(&features, "sess", "plan_03.html", &page_without_non_goals("Goal C."));
    let error =
      amend(&features, &SessionLocks::default(), "sess", &f3, amendment(Some(json!(1)), "why"))
        .await
        .unwrap_err();
    let VerbError::Refused(detail) = &error else {
      panic!("a section 1 change is a refusal: {error:?}")
    };
    assert!(detail.starts_with("plan amend refuses a section 1 change"), "{detail}");
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn approve_returns_approved() {
    let (_home, features) = session_with_registry("sess", AWAITING_REGISTRY);
    let result = approve(&features, &SessionLocks::default(), "sess", None)
      .await
      .expect("the approval succeeds");
    assert_eq!(result, json!({"plan": 1, "v": 1, "state": "approved"}));
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn close_superseded_and_abandoned() {
    let (_home, features) = session_with_registry("sess", TWO_AWAITING_REGISTRY);
    let locks = SessionLocks::default();
    let first = close(&features, &locks, "sess", json!(1), PlanCloseMode::Superseded, None).await;
    assert_eq!(first.expect("the first close succeeds"), json!({"plan": 1, "state": "superseded"}));
    let second = close(&features, &locks, "sess", json!(2), PlanCloseMode::Abandoned, None).await;
    assert_eq!(
      second.expect("the second close succeeds"),
      json!({"plan": 2, "state": "abandoned"})
    );
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn closing_already_closed_rejected() {
    let (_home, features) = session_with_registry("sess", AWAITING_REGISTRY);
    let locks = SessionLocks::default();
    close(&features, &locks, "sess", json!(1), PlanCloseMode::Superseded, None)
      .await
      .expect("the first close succeeds");
    let error =
      close(&features, &locks, "sess", json!(1), PlanCloseMode::Abandoned, None).await.unwrap_err();
    assert!(
      matches!(&error, VerbError::Refused(message) if message == "plan 1 is already closed ('superseded')")
    );
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn approve_refuses_each_plan_it_cannot_approve_with_the_message() {
    let cases = [
      (TWO_AWAITING_REGISTRY, None, "approve requires --plan (multiple candidates: 1, 2)"),
      (CLOSED_REGISTRY, None, "no plan available for approval"),
      (APPROVED_REGISTRY, Some(json!(1)), "plan 1 is already approved"),
      (CLOSED_REGISTRY, Some(json!(1)), "plan 1 is closed ('completed')"),
      (AWAITING_REGISTRY, Some(json!(9)), "plan 9 not found in session"),
    ];
    let indexed_cases = cases.into_iter().enumerate();
    for (index, (text, plan_id, message)) in indexed_cases {
      let session_id = format!("refusal-{index}");
      let (_home, features) = session_with_registry(&session_id, text);
      let before = registry_bytes(&features, &session_id);
      let error =
        approve(&features, &SessionLocks::default(), &session_id, plan_id).await.unwrap_err();
      assert!(matches!(&error, VerbError::Refused(detail) if detail == message), "{error:?}");
      assert_eq!(
        registry_bytes(&features, &session_id),
        before,
        "a refused approval writes nothing"
      );
      assert!(!sidebar_state::is_dirty(&session_id), "a refused approval marks nothing");
    }
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn approve_broadcasts_the_frame_and_marks_the_sidebar() {
    let (_home, features) = session_with_registry("frames-approve", AWAITING_REGISTRY);
    let mut frames = features.store.subscribe(&session_channel("frames-approve"));
    assert!(!sidebar_state::is_dirty("frames-approve"));
    approve(&features, &SessionLocks::default(), "frames-approve", None)
      .await
      .expect("the approval succeeds");
    assert_eq!(
      next_frame(&mut frames).await,
      json!({"type": "plan_updated", "session_id": "frames-approve", "plan_id": 1})
    );
    assert!(sidebar_state::is_dirty("frames-approve"));
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn close_broadcasts_the_frame_and_marks_the_sidebar() {
    let (_home, features) = session_with_registry("frames-close", AWAITING_REGISTRY);
    let mut frames = features.store.subscribe(&session_channel("frames-close"));
    assert!(!sidebar_state::is_dirty("frames-close"));
    close(
      &features,
      &SessionLocks::default(),
      "frames-close",
      json!(1),
      PlanCloseMode::Completed,
      None,
    )
    .await
    .expect("the close succeeds");
    assert_eq!(
      next_frame(&mut frames).await,
      json!({"type": "plan_updated", "session_id": "frames-close", "plan_id": 1})
    );
    assert!(sidebar_state::is_dirty("frames-close"));
  }

  /// Plan 1 approved after the coverage constant and still open.
  const COVERED_APPROVED_REGISTRY: &str = r#"{"plans": [{"id": 1, "title": "P1", "versions": [{"v": 1, "file": "artifacts/plan_01.html"}],
    "takeoff": {"v": 1, "at": "2026-12-26T00:00:00Z"}, "closed": null}]}"#;

  /// Write `name` into the session directory and answer its bytes' digest.
  fn write_report(features: &FeatureContext, session_id: &str, name: &str, text: &str) -> String {
    let path = features.store.session_dir(session_id).join(name);
    fs::write(&path, text).expect("the report writes");
    text_repr::sha256_bytes_hex(text.as_bytes())
  }

  /// Record one `plan_close` check of `target` whose `report_sha256` is `digest`, with `findings`.
  async fn record_plan_close(
    features: &FeatureContext,
    session_id: &str,
    target: &str,
    digest: &str,
    findings: &[&str],
  ) {
    let findings: Vec<String> = findings.iter().map(|finding| finding.to_string()).collect();
    features
      .store
      .persist_and_broadcast(
        session_id,
        json!({
          "type": event_types::COLD_READ_CHECK,
          "name": cold_read::PLAN_CLOSE,
          "target": target,
          cold_read::REPORT_SHA256_FIELD: digest,
          "findings": findings,
        }),
      )
      .await
      .expect("the check records");
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_covered_completed_close_needs_a_matching_clean_or_third_record() {
    let (_home, features) = session_with_registry("sess", COVERED_APPROVED_REGISTRY);
    let locks = SessionLocks::default();
    let digest = write_report(&features, "sess", "delivery.txt", "the delivery text");

    // No report at all refuses before the file checks.
    let error =
      close(&features, &locks, "sess", json!(1), PlanCloseMode::Completed, None).await.unwrap_err();
    assert!(
      matches!(&error, VerbError::Refused(detail) if detail.contains("needs --report")),
      "{error:?}"
    );

    // A report with no recorded read refuses: a direct call cannot skip the comparison.
    let error = close(
      &features,
      &locks,
      "sess",
      json!(1),
      PlanCloseMode::Completed,
      Some("delivery.txt".to_string()),
    )
    .await
    .unwrap_err();
    assert!(
      matches!(&error, VerbError::Refused(detail) if detail.contains("needs a plan_close record")),
      "{error:?}"
    );

    // The first two submissions of this digest carry findings and hold the close.
    record_plan_close(&features, "sess", "plan 1 v1", &digest, &["a dropped step"]).await;
    record_plan_close(&features, "sess", "plan 1 v1", &digest, &["a dropped step"]).await;
    let error = close(
      &features,
      &locks,
      "sess",
      json!(1),
      PlanCloseMode::Completed,
      Some("delivery.txt".to_string()),
    )
    .await
    .unwrap_err();
    assert!(
      matches!(&error, VerbError::Refused(detail) if detail.contains("needs a plan_close record")),
      "{error:?}"
    );

    // The third submission of the same plan and version closes whatever its read gave.
    record_plan_close(&features, "sess", "plan 1 v1", &digest, &["a dropped step"]).await;
    let result = close(
      &features,
      &locks,
      "sess",
      json!(1),
      PlanCloseMode::Completed,
      Some("delivery.txt".to_string()),
    )
    .await
    .expect("the third submission closes");
    assert_eq!(result, json!({"plan": 1, "state": "completed"}));
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_record_of_another_reports_digest_does_not_match() {
    let (_home, features) = session_with_registry("sess-digest", COVERED_APPROVED_REGISTRY);
    let locks = SessionLocks::default();
    write_report(&features, "sess-digest", "delivery.txt", "the delivery text");
    record_plan_close(&features, "sess-digest", "plan 1 v1", &"0".repeat(64), &[]).await;
    let error = close(
      &features,
      &locks,
      "sess-digest",
      json!(1),
      PlanCloseMode::Completed,
      Some("delivery.txt".to_string()),
    )
    .await
    .unwrap_err();
    assert!(
      matches!(&error, VerbError::Refused(detail) if detail.contains("needs a plan_close record")),
      "{error:?}"
    );
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_covered_completed_close_passes_on_a_clean_first_read() {
    let (_home, features) = session_with_registry("sess-clean", COVERED_APPROVED_REGISTRY);
    let locks = SessionLocks::default();
    let digest = write_report(&features, "sess-clean", "delivery.txt", "the delivery text");
    record_plan_close(&features, "sess-clean", "plan 1 v1", &digest, &[]).await;
    let result = close(
      &features,
      &locks,
      "sess-clean",
      json!(1),
      PlanCloseMode::Completed,
      Some("delivery.txt".to_string()),
    )
    .await
    .expect("the clean read closes");
    assert_eq!(result, json!({"plan": 1, "state": "completed"}));
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn an_uncovered_completed_close_and_a_report_on_other_modes_behave_as_before() {
    // APPROVED_REGISTRY's takeoff predates the coverage constant.
    let (_home, features) = session_with_registry("sess-old", APPROVED_REGISTRY);
    let locks = SessionLocks::default();
    let result = close(&features, &locks, "sess-old", json!(1), PlanCloseMode::Completed, None)
      .await
      .expect("an uncovered plan closes without a report");
    assert_eq!(result, json!({"plan": 1, "state": "completed"}));

    let (_home, features) = session_with_registry("sess-mode", COVERED_APPROVED_REGISTRY);
    let error = close(
      &features,
      &locks,
      "sess-mode",
      json!(1),
      PlanCloseMode::Superseded,
      Some("delivery.txt".to_string()),
    )
    .await
    .unwrap_err();
    assert!(
      matches!(&error, VerbError::Refused(detail) if detail.contains("--report belongs to a completed close")),
      "{error:?}"
    );
    let result = close(&features, &locks, "sess-mode", json!(1), PlanCloseMode::Superseded, None)
      .await
      .expect("superseded closes without the gate");
    assert_eq!(result, json!({"plan": 1, "state": "superseded"}));
  }
}

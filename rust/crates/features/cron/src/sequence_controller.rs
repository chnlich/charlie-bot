//! The cron task binding and durable `cron_steps` sequence controller.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use charliebot_core::config::CharlieBotConfig;
use charliebot_core::event_types;
use charliebot_core::home;
use charliebot_core::repo_root::REPO_ROOT_ENV;
use charliebot_registry::Registry;
use charliebot_registry::context::FeatureContext;
use charliebot_registry::sequence::{
  ListingContribution, QuotaFailure, SequenceBinding, SequenceController, SequenceTree,
};
use charliebot_registry::wiring::{Phase, Service, ServiceContext};
use charliebot_store::StoreResult;
use charliebot_store::metadata::{
  SCHEDULE_ALLOW_FAILURE, SCHEDULE_CRON, SCHEDULE_ENABLED, SCHEDULE_NEXT_RUN, SCHEDULE_TASK, SCHEDULE_TIMEZONE,
  SCHEDULED_TASK, SessionMetadata, UtcDateTime,
};
use charliebot_store::run_records::{self, RunKind, RunOutcomeKind, RunRecord, SequenceRef};
use charliebot_tasks::auto_switch::{self, MemberSwitch};
use charliebot_tasks::completion::SequenceCloseOutcome;
use charliebot_tasks::handoff::HandoffSource;
use chrono::{Datelike, TimeZone, Utc};
use futures_util::future::BoxFuture;
use serde_json::{Map, Value};
use tokio::sync::watch;

use crate::boundary::BoundaryState;
use crate::config::{ScheduledTaskConfig, StepConfig};
use crate::firing::{firing_ref, parse_firing_ref};
use crate::steps::{
  SEQUENCE_KIND, StepMember, distinct_backend_conflict, distinct_exclusion, option_model, select_step_member,
  step_backend_id,
};
use crate::{loader, rounds, schedule};

/// A set of task configs bound to the same manager node.
pub struct CronBinding {
  name: String,
  names: Vec<String>,
  /// Whether a bound task sets `improve_host`, so a round of it launches through the improve launcher.
  keyed: bool,
  registry: watch::Receiver<Option<Weak<Registry>>>,
}

impl CronBinding {
  async fn feature_context(&self) -> anyhow::Result<Arc<FeatureContext>> {
    feature_context(&self.registry).await
  }
}

/// The live feature context, once the binding service has published the registry.
async fn feature_context(registry: &watch::Receiver<Option<Weak<Registry>>>) -> anyhow::Result<Arc<FeatureContext>> {
  let mut registry_receiver = registry.clone();
  let registry = loop {
    if let Some(registry) = registry_receiver.borrow_and_update().as_ref() {
      break registry
        .upgrade()
        .ok_or_else(|| anyhow::anyhow!("the cron binding registry was dropped before its duties completed"))?;
    }
    registry_receiver
      .changed()
      .await
      .map_err(|_| anyhow::anyhow!("the cron binding registry context service stopped before its duties"))?;
  };
  registry.feature_context().ok_or_else(|| anyhow::anyhow!("the cron binding registry has no live FeatureContext"))
}

impl SequenceBinding for CronBinding {
  fn name(&self) -> &str {
    &self.name
  }

  fn backend_refusal(&self, cfg: &CharlieBotConfig, backend: &str) -> anyhow::Result<Option<String>> {
    if !self.keyed {
      return Ok(None);
    }
    rounds::session_backend_refusal(cfg, backend, true)
  }

  fn on_wake<'a>(
    &'a self,
    meta: &'a SessionMetadata,
    input_events: &'a [Value],
  ) -> BoxFuture<'a, anyhow::Result<Option<String>>> {
    Box::pin(async move {
      let features = self.feature_context().await?;
      let mut cc_session_id = meta.cc_session_id.clone();
      if let (Some(_), Some(started_at)) = (cc_session_id.as_ref(), meta.cc_session_started_at) {
        let now = UtcDateTime::now();
        let instant = now.into_inner();
        let now_chrono = chrono::DateTime::<Utc>::from_timestamp(instant.unix_timestamp(), instant.nanosecond())
          .ok_or_else(|| anyhow::anyhow!("the current time is outside chrono's supported range"))?;
        let cutoff = last_saturday_1am_utc(now_chrono)?;
        if started_at < cutoff && cutoff < now {
          tracing::info!(session = %meta.id, started_at = %started_at, "scheduled_cc_session_expired");
          features.store.clear_cc_session_anchor(&meta.id).await?;
          cc_session_id = None;
          match features.store.archive_events_before(&meta.id, cutoff).await {
            Ok(archive_path) => {
              tracing::info!(session = %meta.id, archive = ?archive_path, "scheduled_session_recycled");
            }
            Err(error) => {
              tracing::error!(session = %meta.id, error = %error, "scheduled_session_recycle_failed");
            }
          }
        }
      }
      let woken_by_report =
        input_events.iter().any(|event| event.get("type").and_then(Value::as_str) == Some(event_types::CHILD_REPORT));
      if woken_by_report && cc_session_id.is_none() {
        return Ok(Some(format!(
          "[Auto-triggered scheduled task result for '{}']\nReview the worker/reviewer results below. Check: was the branch merged? Are there errors? Summarize the outcome.\n\n",
          self.name
        )));
      }
      Ok(None)
    })
  }

  fn on_archive<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      let features = self.feature_context().await?;
      let cfg = features.config.get()?;
      let home = cfg.charliebot_home.clone();
      let names = self.names.clone();
      tokio::task::spawn_blocking(move || {
        for name in &names {
          loader::write_task_key(&home, name, "enabled", Value::Bool(false))?;
        }
        Ok::<(), anyhow::Error>(())
      })
      .await??;
      Ok(())
    })
  }
}

/// The durable `cron_steps` sequence controller.
pub struct CronSequenceController {
  registry: watch::Receiver<Option<Weak<Registry>>>,
  row_schedule_memo: Mutex<Option<RowScheduleMemo>>,
  listing_snapshot: Mutex<Option<ListingSnapshot>>,
}

#[derive(Clone)]
struct RowScheduleMemo {
  fingerprint: u64,
  session_ids: Vec<String>,
  fields: HashMap<String, Map<String, Value>>,
  earliest_next_fire: Option<UtcDateTime>,
  #[cfg(test)]
  builds: usize,
}

/// The cron tree one listing read, and when it read it.
struct ListingSnapshot {
  read_at: Instant,
  snapshot: Arc<loader::CronSnapshot>,
}

/// How long a listing's snapshot answers the next listing read.
///
/// One listing reads the rows' schedule fields and the bound ids with them, and each read fingerprinted the cron tree:
/// one directory read and a stat per config and prompt file. The read within this window serves the snapshot the
/// previous read took, so a listing fingerprints the tree once instead of once per read. The window stays under the
/// sidebar's own poll interval: an edit shows on the poll after it.
const LISTING_SNAPSHOT_TTL: Duration = Duration::from_millis(250);

impl CronSequenceController {
  pub fn new(registry: watch::Receiver<Option<Weak<Registry>>>) -> Self {
    Self { registry, row_schedule_memo: Mutex::new(None), listing_snapshot: Mutex::new(None) }
  }

  /// The cron tree as the last listing read within [`LISTING_SNAPSHOT_TTL`] saw it, or a fresh read.
  fn listing_snapshot(&self) -> Arc<loader::CronSnapshot> {
    let started = Instant::now();
    {
      let held = self.listing_snapshot.lock().expect("the cron listing snapshot mutex is not poisoned");
      if let Some(entry) = held.as_ref()
        && entry.read_at.elapsed() < LISTING_SNAPSHOT_TTL
      {
        return Arc::clone(&entry.snapshot);
      }
    }
    let snapshot = Arc::new(self.read_snapshot_for_listing());
    let mut held = self.listing_snapshot.lock().expect("the cron listing snapshot mutex is not poisoned");
    // Two reads that both missed raced: the one that started later holds the fresher tree, and installs itself first.
    // Replacing it here would serve the tree the other read already replaced for another window.
    if let Some(entry) = held.as_ref()
      && entry.read_at >= started
    {
      return Arc::clone(&entry.snapshot);
    }
    *held = Some(ListingSnapshot { read_at: started, snapshot: Arc::clone(&snapshot) });
    snapshot
  }

  /// The browser-login hosts of the config under `home`, for a listing read that no feature context serves. The bound
  /// registry loads that config the way the server does.
  fn listing_login_hosts(&self, home: &Path) -> anyhow::Result<Vec<String>> {
    let registry = self
      .registry
      .borrow()
      .as_ref()
      .and_then(Weak::upgrade)
      .ok_or_else(|| anyhow::anyhow!("no registry is bound to read the cron listing's config"))?;
    let cfg = registry.load_config(home)?;
    Ok(crate::config::browser_login_hosts(&cfg))
  }

  fn read_snapshot_for_listing(&self) -> loader::CronSnapshot {
    if let Some(registry) = self.registry.borrow().as_ref().and_then(Weak::upgrade)
      && let Some(features) = registry.feature_context()
    {
      return match features.config.get() {
        Ok(cfg) => match loader::load_snapshot(&features, &cfg) {
          Ok(snapshot) => snapshot,
          Err(error) => {
            tracing::error!(error = %error, "cron_listing_snapshot_failed");
            loader::CronSnapshot::default()
          }
        },
        Err(error) => {
          tracing::error!(error = %error, "cron_listing_config_failed");
          loader::CronSnapshot::default()
        }
      };
    }

    // The server binds FeatureContext before requests. The path loader keeps isolated registry tests on the same
    // fingerprinted snapshot when they invoke listing hooks without starting that service.
    let home = cron_home();
    let directory = loader::cron_dir_for_home(&home);
    match std::env::var_os(REPO_ROOT_ENV).map(PathBuf::from) {
      Some(repo) => match self
        .listing_login_hosts(&home)
        .and_then(|hosts| loader::load_snapshot_for_paths(&directory, &repo, &hosts))
      {
        Ok(snapshot) => snapshot,
        Err(error) => {
          tracing::error!(error = %error, "cron_listing_snapshot_failed");
          loader::CronSnapshot::default()
        }
      },
      None => {
        tracing::error!(variable = REPO_ROOT_ENV, "cron_listing_repo_root_missing");
        loader::CronSnapshot { tasks: bound_configs_for_listing(&home), errors: Vec::new(), fingerprint: 0 }
      }
    }
  }

  /// The binding of `session_id` among `tasks`, whether the caller read that list fresh or from the listing window.
  fn cron_binding(&self, tasks: &[ScheduledTaskConfig], session_id: &str) -> Option<Arc<dyn SequenceBinding>> {
    let names = names_for_binding(tasks, session_id);
    let name = names.first()?.clone();
    let keyed = tasks.iter().any(|task| task.session_id.as_deref() == Some(session_id) && task.improve_host.is_some());
    Some(Arc::new(CronBinding { name, names, keyed, registry: self.registry.clone() }))
  }
}

/// The task a session's sidebar row shows: its enabled task with the earliest next fire, or, when every task is disabled,
/// its first task, which the row shows as disabled.
fn shown_task<'a>(candidates: &[&'a ScheduledTaskConfig], now: UtcDateTime) -> Option<&'a ScheduledTaskConfig> {
  candidates
    .iter()
    .copied()
    .filter(|task| task.enabled)
    .min_by_key(|task| {
      let next = next_fire_or_report(task, now);
      (next.is_none(), next)
    })
    .or_else(|| candidates.first().copied())
}

/// The next fire time of a task, or None when its cron cannot be read; each failure is logged.
fn next_fire_or_report(task: &ScheduledTaskConfig, now: UtcDateTime) -> Option<UtcDateTime> {
  let next_iso = match schedule::next_fire_iso(&task.cron, &task.timezone, now) {
    Ok(next_iso) => next_iso,
    Err(error) => {
      tracing::error!(task = %task.name, error = %error, "cron_row_next_fire_failed");
      return None;
    }
  };
  match UtcDateTime::parse(&next_iso) {
    Ok(next) => Some(next),
    Err(error) => {
      tracing::error!(task = %task.name, error = %error, "cron_row_next_fire_unparsable");
      None
    }
  }
}

fn row_schedule_fields(
  memo: &mut Option<RowScheduleMemo>,
  tasks: &[ScheduledTaskConfig],
  fingerprint: u64,
  session_ids: &[String],
  now: UtcDateTime,
) -> HashMap<String, Map<String, Value>> {
  // The row memo stays valid while the snapshot fingerprint and the sorted session ids match
  // and the earliest fire is ahead.
  let mut ids = session_ids.to_vec();
  ids.sort();
  ids.dedup();
  if let Some(cached) = memo.as_ref()
    && cached.fingerprint == fingerprint
    && cached.session_ids == ids
    && cached.earliest_next_fire.is_none_or(|expiry| now < expiry)
  {
    return cached.fields.clone();
  }

  #[cfg(test)]
  let builds = memo.as_ref().map_or(1, |cached| cached.builds + 1);

  let mut bound_tasks: HashMap<&str, Vec<&ScheduledTaskConfig>> = HashMap::new();
  for task in tasks {
    if let Some(session_id) = task.session_id.as_deref() {
      bound_tasks.entry(session_id).or_default().push(task);
    }
  }
  let mut fields_by_session = HashMap::new();
  let mut earliest_next_fire = None;
  for session_id in &ids {
    // A session with no bound task owns no row fields: the row writer emits `schedule_task: null` itself.
    // An entry holding only that null would make one map per listed session for every listing response.
    let Some(candidates) = bound_tasks.get(session_id.as_str()) else { continue };
    let Some(task) = shown_task(candidates, now) else { continue };
    let mut fields = Map::new();
    fields.insert(SCHEDULE_TASK.to_string(), Value::String(task.name.clone()));
    fields.insert(SCHEDULE_CRON.to_string(), Value::String(task.cron.clone()));
    fields.insert(SCHEDULE_TIMEZONE.to_string(), Value::String(task.timezone.clone()));
    fields.insert(SCHEDULE_ENABLED.to_string(), Value::Bool(task.enabled));
    fields.insert(SCHEDULE_ALLOW_FAILURE.to_string(), Value::Bool(task.allow_failure));
    match schedule::next_fire_iso(&task.cron, &task.timezone, now) {
      Ok(next) => {
        earliest_next_fire = Some(earliest_next_fire.map_or_else(
          || UtcDateTime::parse(&next).expect("the cron next-fire value is an ISO datetime"),
          |earliest: UtcDateTime| {
            earliest.min(UtcDateTime::parse(&next).expect("the cron next-fire value is an ISO datetime"))
          },
        ));
        fields.insert(SCHEDULE_NEXT_RUN.to_string(), Value::String(next));
      }
      Err(error) => tracing::error!(task = %task.name, error = %error, "cron_listing_next_run_failed"),
    }
    fields_by_session.insert(session_id.clone(), fields);
  }
  *memo = Some(RowScheduleMemo {
    fingerprint,
    session_ids: ids,
    fields: fields_by_session.clone(),
    earliest_next_fire,
    #[cfg(test)]
    builds,
  });
  fields_by_session
}

/// The service that makes the registry available to cron bindings before crash recovery can wake a session.
pub struct BindingContextService {
  registry: watch::Sender<Option<Weak<Registry>>>,
}

impl BindingContextService {
  pub fn new(registry: watch::Sender<Option<Weak<Registry>>>) -> Self {
    Self { registry }
  }
}

impl Service for BindingContextService {
  fn name(&self) -> &'static str {
    "cron_binding_context"
  }

  fn phase(&self) -> Phase {
    Phase::Early
  }

  fn start<'a>(&'a self, ctx: ServiceContext) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      self.registry.send_replace(Some(Arc::downgrade(&ctx.features.registry)));
      Ok(())
    })
  }

  fn stop<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async { Ok(()) })
  }
}

impl SequenceController for CronSequenceController {
  fn sequence_kind(&self) -> &'static str {
    SEQUENCE_KIND
  }

  fn redrive<'a>(&'a self, session_id: &'a str, tree: &'a dyn SequenceTree) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      let features = feature_context(&self.registry).await?;
      redrive_firing(&features, session_id, tree).await.map(|_| ())
    })
  }

  fn launch_context<'a>(
    &'a self,
    _meta: &'a SessionMetadata,
    _run: &'a RunRecord,
    _launch_text: &'a str,
  ) -> BoxFuture<'a, anyhow::Result<Option<String>>> {
    Box::pin(async { Ok(None) })
  }

  fn after_run<'a>(
    &'a self,
    session_id: &'a str,
    run: &'a RunRecord,
    quota: Option<&'a QuotaFailure>,
    tree: &'a dyn SequenceTree,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      let owner_ref = run
        .sequence_ref
        .as_ref()
        .filter(|sequence| sequence.kind == SEQUENCE_KIND)
        .map(|sequence| sequence.owner_ref.clone());
      let features = feature_context(&self.registry).await?;
      let result = match quota {
        Some(quota) => {
          let switched = match steps_task_of(run, tree) {
            Ok(Some(task)) => switch_failed_step(&features, session_id, run, quota, tree, &task).await,
            Ok(None) => Ok(None),
            Err(error) => Err(error),
          };
          match switched {
            Ok(Some(state)) => Ok(state),
            Ok(None) => redrive_firing(&features, session_id, tree).await,
            Err(error) => Err(error),
          }
        }
        None => redrive_firing(&features, session_id, tree).await,
      };
      if let Some(owner_ref) = owner_ref {
        let state = match &result {
          Ok(state) => *state,
          Err(_) => BoundaryState::Errored,
        };
        crate::boundary::notify_boundary(session_id, &owner_ref, state);
      }
      result.map(|_| ())
    })
  }

  fn recover_run<'a>(
    &'a self,
    session_id: &'a str,
    run: &'a RunRecord,
    outcome: Option<&'a str>,
    tree: &'a dyn SequenceTree,
  ) -> BoxFuture<'a, anyhow::Result<bool>> {
    Box::pin(async move {
      if outcome.is_none() && run.pid.is_some() {
        return Ok(false);
      }
      let features = feature_context(&self.registry).await?;
      redrive_firing(&features, session_id, tree).await?;
      Ok(true)
    })
  }

  fn reconcile_interrupted<'a>(&'a self, _tree: &'a dyn SequenceTree) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async { Ok(()) })
  }

  fn binding(&self, session_id: &str) -> Option<Arc<dyn SequenceBinding>> {
    // A binding lookup reads the same loader snapshot the listing renders. The write paths that ask for a binding
    // decide from its names, so this read fingerprints the tree rather than serving a listing's cached snapshot.
    self.cron_binding(&self.read_snapshot_for_listing().tasks, session_id)
  }

  fn binding_for_render(&self, session_id: &str) -> Option<Arc<dyn SequenceBinding>> {
    // A page shows the binding and decides nothing from it, so it serves the snapshot its sidebar listing read.
    self.cron_binding(&self.listing_snapshot().tasks, session_id)
  }

  fn owns_session(&self, meta: &SessionMetadata) -> bool {
    meta.extra.get(SCHEDULED_TASK).is_some_and(|value| !value.is_null())
  }

  fn listing_fields(&self, session_ids: &[String], now: UtcDateTime) -> HashMap<String, Map<String, Value>> {
    let tasks = self.listing_snapshot();
    let mut memo = self.row_schedule_memo.lock().expect("cron row schedule memo is not poisoned");
    row_schedule_fields(&mut memo, &tasks.tasks, tasks.fingerprint, session_ids, now)
  }

  fn bound_session_ids(&self) -> Option<Vec<String>> {
    let tasks = self.listing_snapshot();
    Some(tasks.tasks.iter().filter_map(|task| task.session_id.clone()).collect())
  }

  fn listing_bound_and_fields(&self, _rows: &[Arc<SessionMetadata>], now: UtcDateTime) -> ListingContribution {
    // The bound ids and the rows' schedule fields both come from one loader snapshot, and the snapshot's
    // fingerprint check is what a listing pays to see the current config. A listing reads it once.
    let tasks = self.listing_snapshot();
    let bound: Vec<String> = tasks.tasks.iter().filter_map(|task| task.session_id.clone()).collect();
    let mut memo = self.row_schedule_memo.lock().expect("cron row schedule memo is not poisoned");
    let fields = row_schedule_fields(&mut memo, &tasks.tasks, tasks.fingerprint, &bound, now);
    (Some(bound), fields)
  }

  fn move_bindings<'a>(&'a self, source: &'a str, new: &'a str) -> BoxFuture<'a, anyhow::Result<bool>> {
    Box::pin(async move {
      let home = cron_home();
      let snapshot = self.read_snapshot_for_listing();
      let names = names_for_binding(&snapshot.tasks, source);
      let moved_to = new.to_string();
      let source = source.to_string();
      let writes = names.clone();
      tokio::task::spawn_blocking(move || {
        for name in &writes {
          loader::write_task_key(&home, name, "session_id", Value::String(moved_to.clone()))?;
          tracing::info!(task = %name, source, session = %moved_to, "scheduled_task_moved");
        }
        Ok::<(), anyhow::Error>(())
      })
      .await??;
      Ok(!names.is_empty())
    })
  }
}

fn last_saturday_1am_utc(now: chrono::DateTime<Utc>) -> anyhow::Result<UtcDateTime> {
  let timezone = chrono_tz::America::Los_Angeles;
  let now_pt = now.with_timezone(&timezone);
  let days_since_saturday = (i64::from(now_pt.weekday().num_days_from_sunday()) + 1).rem_euclid(7);
  let mut saturday_1am = now_pt
    .date_naive()
    .and_hms_opt(1, 0, 0)
    .ok_or_else(|| anyhow::anyhow!("Saturday 01:00 is not a valid local time"))?
    - chrono::Duration::days(days_since_saturday);
  // On a Saturday before 01:00 PT, this week's boundary is still ahead; the last one is a week back.
  if saturday_1am > now_pt.naive_local() {
    saturday_1am -= chrono::Duration::days(7);
  }
  let saturday_1am = timezone
    .from_local_datetime(&saturday_1am)
    .single()
    .ok_or_else(|| anyhow::anyhow!("Saturday 01:00 is ambiguous or nonexistent in America/Los_Angeles"))?;
  UtcDateTime::parse(&saturday_1am.with_timezone(&Utc).to_rfc3339()).map_err(Into::into)
}

/// The latest run of each step position of one firing. A run that a quota switch retried is superseded by its retry,
/// which holds the position now.
fn current_step_runs(
  tree: &dyn SequenceTree,
  leaf_id: &str,
  task: &ScheduledTaskConfig,
  firing: &str,
) -> anyhow::Result<BTreeMap<usize, RunRecord>> {
  let records = tree.list_run_records_sync(leaf_id)?;
  let superseded = records.iter().filter_map(|run| run.retry_of_run_id.clone()).collect::<HashSet<_>>();
  let owner_ref = firing_ref(task, firing);
  let mut by_position = BTreeMap::new();
  for run in records {
    if superseded.contains(&run.id) {
      continue;
    }
    if let Some(sequence) =
      run.sequence_ref.as_ref().filter(|sequence| sequence.kind == SEQUENCE_KIND && sequence.owner_ref == owner_ref)
    {
      by_position.insert(sequence.position as usize, run);
    }
  }
  Ok(by_position)
}

/// The cron task a steps run belongs to, when the run is a step of a task that declares steps. A run whose task file is
/// gone, or whose task has no steps, takes the normal chain path, so it yields None.
fn steps_task_of(run: &RunRecord, tree: &dyn SequenceTree) -> anyhow::Result<Option<ScheduledTaskConfig>> {
  let Some(sequence) = run.sequence_ref.as_ref() else { return Ok(None) };
  let Some((task_name, _)) = parse_firing_ref(&sequence.owner_ref) else { return Ok(None) };
  let Some(task) = load_bound_task(&task_name, tree.config())? else { return Ok(None) };
  Ok(task.steps.as_ref().is_some_and(|steps| !steps.is_empty()).then_some(task))
}

/// The switch of a failed step to the next member of its pool, when its run ended on a spent quota and the step runs on
/// a `backends.pools` id. The member is recorded out, the next member is selected, and the step reruns on it as a retry
/// run. Returns the chain's state after the switch, or None when the step is not on a pool and the chain takes its
/// normal path.
async fn switch_failed_step(
  features: &FeatureContext,
  leaf_id: &str,
  run: &RunRecord,
  quota: &QuotaFailure,
  tree: &dyn SequenceTree,
  task: &ScheduledTaskConfig,
) -> anyhow::Result<Option<BoundaryState>> {
  let Some(sequence) = run.sequence_ref.as_ref() else { return Ok(None) };
  let Some((_, firing)) = parse_firing_ref(&sequence.owner_ref) else { return Ok(None) };
  let Some(steps) = task.steps.as_ref().filter(|steps| !steps.is_empty()) else { return Ok(None) };
  let position = sequence.position as usize;
  let leaf = tree
    .load_meta(leaf_id)
    .await?
    .ok_or_else(|| anyhow::anyhow!("cron step leaf {leaf_id} vanished during its quota switch"))?;
  let parent_id =
    leaf.task_parent_id.as_deref().ok_or_else(|| anyhow::anyhow!("cron step leaf {leaf_id} names no bound session"))?;
  let parent = tree
    .load_meta(parent_id)
    .await?
    .ok_or_else(|| anyhow::anyhow!("cron step leaf {leaf_id} names no bound session {parent_id}"))?;
  let pool_id = step_backend_id(steps[position].backend.as_deref(), &parent.backend);
  if tree.config().backends.pool(&pool_id).is_none() {
    return Ok(None);
  }
  let from = run
    .backend
    .as_deref()
    .filter(|backend| !backend.is_empty())
    .ok_or_else(|| anyhow::anyhow!("step run {} records no backend; refusing to substitute one", run.id))?;
  match auto_switch::switch_member(features, &pool_id, &leaf, HandoffSource::WorkerRun { run }, from, quota, &[])
    .await?
  {
    MemberSwitch::Exhausted(message) => {
      deliver_boundary_report(tree, leaf_id, parent_id, task, &firing, SequenceCloseOutcome::Failed, &message).await?;
      Ok(Some(BoundaryState::Finished))
    }
    MemberSwitch::Moved { member } => {
      let option = tree
        .config()
        .get_backend_option(&member)
        .ok_or_else(|| anyhow::anyhow!("pool member '{member}' is not a backends.options id"))?;
      let retry = register_step_run(
        tree,
        leaf_id,
        task,
        &firing,
        position,
        &parent.backend,
        &option.id,
        option_model(option).as_deref(),
        Some(run),
      )
      .await?;
      let by_position = current_step_runs(tree, leaf_id, task, &firing)?;
      let prompt = step_prompt(steps, position, &by_position, tree, task.repo.as_deref())?;
      schedule_settle(tree.executor(), leaf_id.to_string(), retry.id, prompt);
      Ok(Some(BoundaryState::Running))
    }
  }
}

async fn redrive_firing(
  features: &FeatureContext,
  leaf_id: &str,
  tree: &dyn SequenceTree,
) -> anyhow::Result<BoundaryState> {
  // A leaf that is not open has no firing left to drive, so its run records are not read and its task file is not
  // looked up.
  if tree.task_state(leaf_id)? != "open" {
    return Ok(BoundaryState::Finished);
  }
  let records = tree.list_run_records_sync(leaf_id)?;
  let Some(sequence) =
    records.iter().filter_map(|run| run.sequence_ref.as_ref()).find(|sequence| sequence.kind == SEQUENCE_KIND)
  else {
    return Ok(BoundaryState::Finished);
  };
  let Some((task_name, firing)) = parse_firing_ref(&sequence.owner_ref) else {
    tracing::warn!(leaf = leaf_id, owner_ref = %sequence.owner_ref, "cron_firing_ref_unparsable");
    return Ok(BoundaryState::Finished);
  };
  let Some(task) = load_bound_task(&task_name, tree.config())? else {
    tracing::warn!(leaf = leaf_id, task = task_name, "cron_firing_task_missing");
    return Ok(BoundaryState::Finished);
  };
  let Some(leaf_meta) = tree.load_meta(leaf_id).await? else { return Ok(BoundaryState::Finished) };
  let Some(parent_id) = leaf_meta.task_parent_id.as_deref() else { return Ok(BoundaryState::Finished) };
  let Some(parent) = tree.load_meta(parent_id).await? else { return Ok(BoundaryState::Finished) };
  reconcile_bound_firing(features, &task, &parent, tree, &firing, leaf_id).await
}

async fn reconcile_bound_firing(
  features: &FeatureContext,
  task: &ScheduledTaskConfig,
  parent: &SessionMetadata,
  tree: &dyn SequenceTree,
  firing: &str,
  leaf_id: &str,
) -> anyhow::Result<BoundaryState> {
  if tree.task_state(leaf_id)? != "open" {
    return Ok(BoundaryState::Finished);
  }
  let Some(steps) = task.steps.as_ref().filter(|steps| !steps.is_empty()) else {
    return Ok(BoundaryState::Finished);
  };
  let events = tree.load_events_sync(leaf_id)?;
  let by_position = current_step_runs(tree, leaf_id, task, firing)?;
  let executed = by_position
    .iter()
    .filter(|(_, run)| tree.run_has_terminal_fact(run, &events))
    .map(|(position, _)| *position)
    .collect::<Vec<_>>();
  let pending = by_position
    .iter()
    .filter(|(_, run)| !tree.run_has_terminal_fact(run, &events))
    .map(|(position, _)| *position)
    .collect::<Vec<_>>();
  if let Some(position) = pending.first().copied() {
    let run = &by_position[&position];
    if run.pid.is_some() {
      return Ok(BoundaryState::Running);
    }
    if let Some(conflict) = distinct_backend_conflict(task, tree.config(), &parent.backend)? {
      let summary = format!(
        "Scheduled task '{}' stopped before relaunching step '{}': {conflict}.",
        task.name, steps[position].name
      );
      return deliver_boundary_report(
        tree,
        leaf_id,
        parent.id.as_str(),
        task,
        firing,
        SequenceCloseOutcome::Failed,
        &summary,
      )
      .await
      .map(|()| BoundaryState::Finished);
    }
    let prompt = step_prompt(steps, position, &by_position, tree, task.repo.as_deref())?;
    schedule_settle(tree.executor(), leaf_id.to_string(), run.id.clone(), prompt);
    return Ok(BoundaryState::Running);
  }
  let Some(last_position) = executed.last().copied() else { return Ok(BoundaryState::Finished) };
  let last_run = &by_position[&last_position];
  let last_outcome = tree.terminal_outcome(&events, &last_run.id);
  if last_position + 1 < steps.len()
    && last_outcome.as_deref() == Some(RunOutcomeKind::Success.as_str())
    && last_run.exit_code == Some(0)
  {
    if let Some(conflict) = distinct_backend_conflict(task, tree.config(), &parent.backend)? {
      let summary = format!(
        "Scheduled task '{}' stopped before launching step '{}': {conflict}.",
        task.name,
        steps[last_position + 1].name
      );
      return deliver_boundary_report(
        tree,
        leaf_id,
        parent.id.as_str(),
        task,
        firing,
        SequenceCloseOutcome::Failed,
        &summary,
      )
      .await
      .map(|()| BoundaryState::Finished);
    }
    let position = last_position + 1;
    let backend = step_backend_id(steps[position].backend.as_deref(), &parent.backend);
    let exclude = distinct_exclusion(steps, position, &by_position);
    let option = match select_step_member(features, tree.config(), &backend, &exclude)? {
      StepMember::Selected(option) => option,
      StepMember::Exhausted(message) => {
        let summary =
          format!("Scheduled task '{}' stopped before launching step '{}': {message}", task.name, steps[position].name);
        return deliver_boundary_report(
          tree,
          leaf_id,
          parent.id.as_str(),
          task,
          firing,
          SequenceCloseOutcome::Failed,
          &summary,
        )
        .await
        .map(|()| BoundaryState::Finished);
      }
    };
    let next = register_step_run(
      tree,
      leaf_id,
      task,
      firing,
      position,
      &parent.backend,
      &option.id,
      option_model(&option).as_deref(),
      None,
    )
    .await?;
    let prompt = step_prompt(steps, position, &by_position, tree, task.repo.as_deref())?;
    schedule_settle(tree.executor(), leaf_id.to_string(), next.id, prompt);
    return Ok(BoundaryState::Running);
  }
  if last_outcome.as_deref() == Some(RunOutcomeKind::Success.as_str()) && last_position + 1 == steps.len() {
    return finish_successful_chain(tree, leaf_id, parent.id.as_str(), task, firing, steps, &by_position)
      .await
      .map(|()| BoundaryState::Finished);
  }
  let mut blocks = Vec::new();
  for position in &executed {
    let result = run_result_text(tree, leaf_id, &by_position[position].id)?;
    blocks.push(format!(
      "**{} result:**\n{}",
      steps[*position].name,
      if result.is_empty() { "(no result)" } else { &result }
    ));
  }
  let summary = format!(
    "Scheduled task '{}' stopped at step '{}' (outcome {}); no later step ran.\n\n{}",
    task.name,
    steps[last_position].name,
    last_outcome.as_deref().unwrap_or("None"),
    blocks.join("\n\n")
  );
  deliver_boundary_report(tree, leaf_id, parent.id.as_str(), task, firing, SequenceCloseOutcome::Failed, &summary)
    .await
    .map(|()| BoundaryState::Finished)
}

async fn finish_successful_chain(
  tree: &dyn SequenceTree,
  leaf_id: &str,
  parent_id: &str,
  task: &ScheduledTaskConfig,
  firing: &str,
  steps: &[StepConfig],
  by_position: &BTreeMap<usize, RunRecord>,
) -> anyhow::Result<()> {
  let mut blocks = Vec::new();
  let mut result_refs = Vec::new();
  let indexed_steps = steps.iter().enumerate();
  for (position, step) in indexed_steps {
    let Some(run) = by_position.get(&position) else { continue };
    let result = run_result_text(tree, leaf_id, &run.id)?;
    let backend = run.backend.as_deref().unwrap_or("None");
    blocks.push(format!(
      "**{} result ({}):**\n{}",
      step.name,
      backend,
      if result.is_empty() { "(no result)" } else { &result }
    ));
    result_refs.push(format!("run:{}", run.id));
  }
  let summary =
    format!("Scheduled task '{}' completed all {} step(s).\n\n{}", task.name, result_refs.len(), blocks.join("\n\n"));
  let last_run =
    by_position.values().next_back().ok_or_else(|| anyhow::anyhow!("cron step sequence has no final run"))?;
  let request_id = format!("auto:{}", firing_ref(task, firing));
  match tree
    .completion()
    .evaluate_automatic_completion(leaf_id, &last_run.id, Some(&summary), Some(&result_refs), Some(&request_id))
    .await
  {
    Ok(_) => Ok(()),
    Err(error) => {
      let blocked = format!(
        "Scheduled task '{}' completed all {} step(s) but the leaf's automatic close is blocked ({}); the task stays open with its evidence.\n\n{}",
        task.name,
        result_refs.len(),
        error,
        blocks.join("\n\n")
      );
      deliver_boundary_report(tree, leaf_id, parent_id, task, firing, SequenceCloseOutcome::Blocked, &blocked).await
    }
  }
}

async fn deliver_boundary_report(
  tree: &dyn SequenceTree,
  leaf_id: &str,
  recipient: &str,
  task: &ScheduledTaskConfig,
  firing: &str,
  outcome: SequenceCloseOutcome,
  summary: &str,
) -> anyhow::Result<()> {
  let source = tree.dispatch().report_source_event(leaf_id, "scheduled firing leaf")?;
  let epoch = tree.session_events().prime_aggregator(recipient).await?;
  let (report, created) = {
    let guard = tree.control_lock().await;
    tree
      .dispatch()
      .deliver_child_report_locked(
        &guard,
        leaf_id,
        source,
        outcome.as_str(),
        summary,
        Some(&[firing_ref(task, firing)]),
        Some(recipient),
      )
      .await?
  };
  if created {
    tree.session_events().announce_appended_event(recipient, &report, epoch).await?;
    tree.dispatch().wake_parent(recipient, report).await?;
  }
  if outcome == SequenceCloseOutcome::Failed
    && let Some(run_id) = tree.last_ended_run_id(leaf_id)?
  {
    tree.completion().archive_unsuccessful_worker(leaf_id, &run_id, SequenceCloseOutcome::Failed.as_str()).await?;
  }
  tracing::info!(task = %task.name, leaf = leaf_id, firing, outcome = outcome.as_str(), created, "cron_sequence_report_delivered");
  Ok(())
}

fn schedule_settle(
  executor: Option<Arc<dyn charliebot_registry::sequence::SequenceExecutor>>,
  leaf_id: String,
  run_id: String,
  prompt: String,
) {
  let Some(executor) = executor else {
    tracing::error!(leaf = %leaf_id, run = %run_id, "cron_sequence_executor_missing");
    return;
  };
  tokio::spawn(async move {
    if let Err(error) = executor.launch_and_settle(&leaf_id, &run_id, Some(&prompt)).await {
      tracing::error!(leaf = %leaf_id, run = %run_id, error = %error, "cron_recovered_step_failed");
    }
  });
}

#[allow(clippy::too_many_arguments)]
async fn register_step_run(
  tree: &dyn SequenceTree,
  leaf_id: &str,
  task: &ScheduledTaskConfig,
  firing: &str,
  position: usize,
  session_backend: &str,
  backend: &str,
  model: Option<&str>,
  retry_of: Option<&RunRecord>,
) -> StoreResult<RunRecord> {
  let request_id = match retry_of {
    None => format!("{}:step:{position}", firing_ref(task, firing)),
    Some(failed) => format!("{}:step:{position}:failover:{}", firing_ref(task, firing), failed.id),
  };
  let run_id = charliebot_store::control_events::stable_run_id(leaf_id, &request_id);
  if let Some(run) = tree.get_run(leaf_id, &run_id).await? {
    return Ok(run);
  }
  let task_spec_text = task.steps.as_ref().expect("a scheduled-step run has step configuration")[position]
    .prompt
    .as_deref()
    .expect("validated scheduled steps have prompt text");
  let task_spec_text = rounds::scheduled_step_prompt(task_spec_text, task.repo.as_deref())
    .map_err(|error| charliebot_store::StoreError::invalid(error.to_string()))?;
  let run = RunRecord {
    id: run_id,
    session_id: leaf_id.to_string(),
    kind: RunKind::ScheduledStep,
    input_event_ids: Vec::new(),
    task_spec_hash: None,
    task_spec_ref: None,
    prompt_snapshot_ref: None,
    retry_of_run_id: retry_of.map(|failed| failed.id.clone()),
    review_of_run_id: None,
    backend: Some(backend.to_string()),
    model: model.map(str::to_string),
    native_session_id: None,
    pid: None,
    pid_start: None,
    started_at: None,
    ended_at: None,
    exit_code: None,
    error: None,
    repo_path: task.repo.clone(),
    base_branch: None,
    branch_name: None,
    worktree_path: None,
    work_commits: None,
    sequence_ref: Some(SequenceRef {
      kind: SEQUENCE_KIND.to_string(),
      owner_ref: firing_ref(task, firing),
      position: position as i64,
    }),
    raw_log_ref: None,
    events_ref: None,
    result_ref: None,
    claimed_at: None,
  };
  let guard = tree.control_lock().await;
  let run = tree.register_run_locked(&guard, leaf_id, run, Some(&task_spec_text)).await?;
  // A pool step records the member its run launches on, as every pool-id child does.
  let step_backend = step_backend_id(
    task.steps.as_ref().and_then(|steps| steps.get(position).and_then(|step| step.backend.as_deref())),
    session_backend,
  );
  if tree.config().backends.pool(&step_backend).is_some() {
    tree
      .set_slot_fields_locked(
        &guard,
        leaf_id,
        charliebot_agents::model_pool::OWNER,
        serde_json::Map::from_iter([(
          charliebot_agents::model_pool::POOL_MEMBER_FIELD.to_string(),
          Value::String(backend.to_string()),
        )]),
      )
      .await?;
  }
  Ok(run)
}

fn step_prompt(
  steps: &[StepConfig],
  position: usize,
  by_position: &BTreeMap<usize, RunRecord>,
  tree: &dyn SequenceTree,
  repo: Option<&str>,
) -> anyhow::Result<String> {
  let prompt = rounds::scheduled_step_prompt(steps[position].prompt.as_deref().unwrap_or_default(), repo)?;
  if position == 0 {
    return Ok(prompt);
  }
  let previous = by_position.get(&(position - 1));
  let result = previous.map(|run| run_result_text(tree, &run.session_id, &run.id)).transpose()?.unwrap_or_default();
  Ok(format!("{}\n\n## Result of the previous step ({})\n{}", prompt.trim_end(), steps[position - 1].name, result))
}

fn run_result_text(tree: &dyn SequenceTree, session_id: &str, run_id: &str) -> anyhow::Result<String> {
  let path = tree.run_dir(session_id, run_id).join(run_records::RUN_EVENTS_NAME);
  Ok(charliebot_tasks::review::read_worker_summary_file(&path)?.unwrap_or_default())
}

fn load_bound_task(name: &str, cfg: &CharlieBotConfig) -> anyhow::Result<Option<ScheduledTaskConfig>> {
  let path = loader::cron_path(cfg, name);
  if !path.is_file() {
    return Ok(None);
  }
  let repo =
    std::env::var_os(REPO_ROOT_ENV).map(PathBuf::from).ok_or_else(|| anyhow::anyhow!("{REPO_ROOT_ENV} is not set"))?;
  loader::load_file(&path, name, &repo, &crate::config::browser_login_hosts(cfg)).map(Some).map_err(anyhow::Error::msg)
}

fn cron_home() -> PathBuf {
  home::charliebot_home_dir().expect("the server validated the profile home before registering cron")
}

fn names_for_binding(tasks: &[ScheduledTaskConfig], session_id: &str) -> Vec<String> {
  tasks.iter().filter(|task| task.session_id.as_deref() == Some(session_id)).map(|task| task.name.clone()).collect()
}

fn bound_configs_for_listing(home: &Path) -> Vec<ScheduledTaskConfig> {
  let cron_dir = loader::cron_dir_for_home(home);
  let mut paths = match std::fs::read_dir(&cron_dir) {
    Ok(entries) => entries
      .filter_map(|entry| match entry {
        Ok(entry) => Some(entry.path()),
        Err(error) => {
          tracing::error!(dir = %cron_dir.display(), error = %error, "cron_listing_dir_entry_unreadable");
          None
        }
      })
      .collect::<Vec<_>>(),
    Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
    Err(error) => {
      tracing::error!(dir = %cron_dir.display(), error = %error, "cron_listing_dir_unreadable");
      return Vec::new();
    }
  };
  paths.sort();
  paths
    .into_iter()
    .filter(|path| path.extension().and_then(|extension| extension.to_str()) == Some("yaml"))
    .filter_map(|path| {
      let name = path.file_stem()?.to_str()?.to_string();
      let mut body = match loader::read_task_file(&path) {
        Ok(body) => body,
        Err(error) => {
          tracing::error!(path = %path.display(), error = %error, "cron_listing_task_file_unreadable");
          return None;
        }
      };
      body.insert("name".to_string(), Value::String(name));
      match serde_json::from_value::<ScheduledTaskConfig>(Value::Object(body)) {
        Ok(task) => Some(task),
        Err(error) => {
          tracing::error!(path = %path.display(), error = %error, "cron_listing_task_decode_failed");
          None
        }
      }
    })
    .collect()
}

#[cfg(test)]
mod tests {
  use std::collections::BTreeMap;
  use std::sync::Arc;

  use charliebot_agents::slot_selector::SelectionContext;
  use charliebot_core::config::{PoolConfig, PoolMember, PoolRule};
  use charliebot_core::event_types;
  use charliebot_core::test_support::RecordedEvents;
  use charliebot_registry::sequence::{QuotaFailure, SequenceBinding, SequenceController, SequenceTree};
  use charliebot_store::control_events::{ACTOR_USER, archived_close_event};
  use charliebot_store::metadata::{SCHEDULE_TASK, TaskApprover, TaskProfile, TaskSpec, UtcDateTime};
  use charliebot_store::{CreateTask, TaskCaller};
  use serde_json::Map;
  use serde_json::{Value, json};
  use tokio::sync::watch;

  use super::{
    CronBinding, CronSequenceController, last_saturday_1am_utc, redrive_firing, register_step_run, row_schedule_fields,
    switch_failed_step,
  };
  use crate::boundary::BoundaryState;
  use crate::config::{ScheduledTaskConfig, StepConfig, TaskMode};
  use crate::test_support::{AUTO_POOL_ID, auto_manager, feature_context, feature_context_with_auto, manager};
  use charliebot_tasks::test_support::recovery_support::task_spec_markdown;

  #[tokio::test]
  async fn boundary_receiver_wakes_for_progress_and_terminal_notice() {
    let leaf_id = "synthetic-boundary-leaf";
    let owner_ref = "cron:synthetic-task:synthetic-firing";
    let mut receiver = crate::boundary::subscribe_boundary(leaf_id, owner_ref);

    crate::boundary::notify_boundary(leaf_id, owner_ref, BoundaryState::Running);
    receiver.changed().await.unwrap();
    assert_eq!(receiver.borrow_and_update().generation, 1);
    assert_eq!(receiver.borrow().state, BoundaryState::Running);

    crate::boundary::notify_boundary(leaf_id, owner_ref, BoundaryState::Finished);
    receiver.changed().await.unwrap();
    assert_eq!(receiver.borrow_and_update().generation, 2);
    assert_eq!(receiver.borrow().state, BoundaryState::Finished);

    // A settled chain keeps its state, so a late report cannot reopen it.
    crate::boundary::notify_boundary(leaf_id, owner_ref, BoundaryState::Errored);
    receiver.changed().await.unwrap();
    assert_eq!(receiver.borrow_and_update().generation, 3);
    assert_eq!(receiver.borrow().state, BoundaryState::Finished);
    crate::boundary::remove_boundary(leaf_id, owner_ref);
  }

  #[test]
  fn a_listing_read_serves_the_snapshot_another_read_in_the_window_took() {
    let (_home, features) = feature_context();
    features.registry.bind_feature_context(&features).unwrap();
    let (sender, receiver) = watch::channel(None);
    sender.send_replace(Some(Arc::downgrade(&features.registry)));
    let controller = CronSequenceController::new(receiver);
    let first = controller.listing_snapshot();
    let second = controller.listing_snapshot();
    assert!(Arc::ptr_eq(&first, &second), "a listing read in the window keeps the snapshot the previous read took");
  }

  #[test]
  fn a_render_binding_serves_the_snapshot_the_listing_read_took_while_a_write_reads_fresh() {
    let (home, features) = feature_context();
    features.registry.bind_feature_context(&features).unwrap();
    let (sender, receiver) = watch::channel(None);
    sender.send_replace(Some(Arc::downgrade(&features.registry)));
    let controller = CronSequenceController::new(receiver);
    let task = |session_id: &str| json!({"cron": "0 8 * * *", "handler": "synthetic_handler", "timezone": "UTC", "session_id": session_id});
    write_cron(home.path(), "synthetic-task", task("synthetic-bound"));
    // The listing's read takes the snapshot a render then answers from.
    controller.listing_snapshot();
    // A config edit moves the binding before the window ends.
    write_cron(home.path(), "synthetic-task", task("synthetic-other-session"));
    assert!(
      controller.binding_for_render("synthetic-bound").is_some(),
      "a render serves the snapshot the listing read inside its window"
    );
    assert!(
      controller.binding("synthetic-bound").is_none(),
      "a write path fingerprints the tree and sees the moved binding"
    );
  }

  #[test]
  fn sidebar_schedule_rows_reuse_the_id_and_fingerprint_memo_until_next_fire() {
    let session_ids = (0..4_317).map(|index| format!("synthetic-session-{index:04}")).collect::<Vec<_>>();
    let tasks = (0..13)
      .map(|index| {
        serde_json::from_value::<ScheduledTaskConfig>(json!({
          "name": format!("synthetic-task-{index:02}"),
          "cron": "0 8 * * *",
          "timezone": "UTC",
          "session_id": session_ids[index],
        }))
        .unwrap()
      })
      .collect::<Vec<_>>();
    let now = UtcDateTime::parse("2026-01-01T00:00:00Z").unwrap();
    let mut memo = None;

    let first = row_schedule_fields(&mut memo, &tasks, 17, &session_ids, now);
    // Only a bound session owns fields; an unbound one renders its default without an entry.
    assert_eq!(first.len(), tasks.len());
    assert_eq!(first[&session_ids[0]][SCHEDULE_TASK], json!("synthetic-task-00"));
    assert!(!first.contains_key(&session_ids[tasks.len()]));
    let warm = row_schedule_fields(&mut memo, &tasks, 17, &session_ids, now);
    assert_eq!(warm, first);
    assert_eq!(memo.as_ref().unwrap().builds, 1);

    let at_fire = UtcDateTime::parse("2026-01-01T08:00:00Z").unwrap();
    row_schedule_fields(&mut memo, &tasks, 17, &session_ids, at_fire);
    assert_eq!(memo.as_ref().unwrap().builds, 2);
    row_schedule_fields(&mut memo, &tasks, 18, &session_ids, at_fire);
    assert_eq!(memo.as_ref().unwrap().builds, 3);
  }

  #[test]
  fn the_last_saturday_boundary_is_always_in_the_past() {
    // Saturday 00:14 PT: this week's 01:00 boundary is still ahead, so the last one is a week back.
    let before_one = chrono::DateTime::parse_from_rfc3339("2026-10-31T07:14:00Z").expect("the stamp parses").to_utc();
    assert_eq!(
      last_saturday_1am_utc(before_one).expect("the boundary builds").into_inner().unix_timestamp(),
      chrono::DateTime::parse_from_rfc3339("2026-10-24T08:00:00Z").expect("the stamp parses").timestamp()
    );
    // Saturday 02:14 PT: this week's boundary has passed and is the last one.
    let after_one = chrono::DateTime::parse_from_rfc3339("2026-10-31T09:14:00Z").expect("the stamp parses").to_utc();
    assert_eq!(
      last_saturday_1am_utc(after_one).expect("the boundary builds").into_inner().unix_timestamp(),
      chrono::DateTime::parse_from_rfc3339("2026-10-31T08:00:00Z").expect("the stamp parses").timestamp()
    );
  }

  fn binding(features: &Arc<charliebot_registry::context::FeatureContext>, names: &[&str]) -> CronBinding {
    features.registry.bind_feature_context(features).unwrap();
    let (sender, receiver) = watch::channel(None);
    sender.send_replace(Some(Arc::downgrade(&features.registry)));
    CronBinding {
      name: names[0].to_string(),
      names: names.iter().map(|name| (*name).to_string()).collect(),
      keyed: false,
      registry: receiver,
    }
  }

  #[test]
  fn a_keyed_binding_refuses_a_session_backend_the_launcher_refuses() {
    let (_home, features) = crate::test_support::feature_context_with_login_hosts(&["synthetic-login-host"]);
    let mut cfg = features.config.get().unwrap().as_ref().clone();
    let base = binding(&features, &["synthetic-keyed"]);
    let unkeyed =
      CronBinding { keyed: false, name: base.name.clone(), names: base.names.clone(), registry: base.registry.clone() };
    let keyed = CronBinding { keyed: true, ..base };
    assert_eq!(keyed.backend_refusal(&cfg, crate::test_support::KEYED_BACKEND_ID).unwrap(), None);
    let refusal = keyed
      .backend_refusal(&cfg, crate::test_support::NON_KEYED_BACKEND_ID)
      .unwrap()
      .expect("a gemini option is refused for a keyed binding");
    assert!(refusal.contains("(type 'gemini')"), "{refusal}");
    assert_eq!(unkeyed.backend_refusal(&cfg, crate::test_support::NON_KEYED_BACKEND_ID).unwrap(), None);

    // A cc-openai-compatible member is refused at save with its proxy route named. A pool whose only refused member is
    // that one is refused through it. An unkeyed binding takes both.
    let proxy = crate::test_support::PROXY_BACKEND_ID;
    let refusal =
      keyed.backend_refusal(&cfg, proxy).unwrap().expect("a proxy-route option is refused for a keyed binding");
    assert!(refusal.contains("'proxy' (type 'cc-openai-compatible')"), "{refusal}");
    assert!(refusal.contains("proxy route"), "{refusal}");
    cfg.backends.pools.push(PoolConfig {
      id: "keyed-and-proxy".to_string(),
      label: "Keyed and proxy".to_string(),
      rule: PoolRule::Rotate,
      members: vec![
        PoolMember { backend: crate::test_support::KEYED_BACKEND_ID.to_string() },
        PoolMember { backend: proxy.to_string() },
      ],
      visible: true,
    });
    let refusal =
      keyed.backend_refusal(&cfg, "keyed-and-proxy").unwrap().expect("a pool holding the proxy member is refused");
    assert!(refusal.contains("'proxy' (type 'cc-openai-compatible')"), "{refusal}");
    assert_eq!(unkeyed.backend_refusal(&cfg, proxy).unwrap(), None);
    assert_eq!(unkeyed.backend_refusal(&cfg, "keyed-and-proxy").unwrap(), None);
  }

  #[test]
  fn the_sidebar_row_shows_the_enabled_task_with_the_earliest_next_fire() {
    let task_at = |name: &str, cron: &str, enabled: bool| {
      crate::loader::validate_body(
        name,
        json!({"cron": cron, "enabled": enabled, "timezone": "UTC", "handler": "synthetic_handler"}),
        std::path::Path::new("."),
        &[],
      )
      .unwrap()
    };
    let now = UtcDateTime::parse("2026-11-19T10:00:00Z").unwrap();
    let daily = task_at("daily", "0 12 * * *", true);
    let early = task_at("early", "0 11 * * *", true);
    let stopped = task_at("stopped", "5 10 * * *", false);
    let shown = |tasks: &[&ScheduledTaskConfig]| super::shown_task(tasks, now).map(|task| task.name.clone());
    assert_eq!(shown(&[&daily, &early, &stopped]).as_deref(), Some("early"));
    assert_eq!(shown(&[&stopped, &daily]).as_deref(), Some("daily"), "a disabled task shows only when none is enabled");
    assert_eq!(shown(&[&stopped]).as_deref(), Some("stopped"), "a row of disabled tasks shows its first one");
  }

  fn write_cron(home: &std::path::Path, name: &str, value: Value) {
    let path = home.join("config.d/cron.d").join(format!("{name}.yaml"));
    std::fs::write(&path, crate::yaml::dump(&value).unwrap()).unwrap();
  }

  #[tokio::test]
  async fn stale_anchor_wake_recycles_chat_events_and_keeps_worker_threads() {
    let (home, features) = feature_context();
    let node = manager(&features, "synthetic-stale-anchor-node").await.unwrap();
    features
      .store
      .persist_cc_session_id_at(
        &node.id,
        "synthetic-native-session",
        Some("synthetic"),
        UtcDateTime::parse("2020-01-01T00:00:00Z").unwrap(),
      )
      .await
      .unwrap();
    let events_path = features.store.chat_events_path(&node.id);
    std::fs::create_dir_all(events_path.parent().unwrap()).unwrap();
    let old_event = json!({"id":"synthetic-old-event","timestamp":"2020-01-01T00:00:00+00:00"});
    std::fs::write(&events_path, format!("{}\n", serde_json::to_string(&old_event).unwrap())).unwrap();
    let thread_file = features.store.session_dir(&node.id).join("threads/legacy-round/sentinel.txt");
    std::fs::create_dir_all(thread_file.parent().unwrap()).unwrap();
    std::fs::write(&thread_file, "retained").unwrap();
    let meta = features.store.get_session(&node.id).await.unwrap().unwrap();

    let prefix = binding(&features, &["synthetic-cron"])
      .on_wake(&meta, &[json!({"type": event_types::CHILD_REPORT})])
      .await
      .unwrap()
      .unwrap();

    assert_eq!(
      prefix,
      "[Auto-triggered scheduled task result for 'synthetic-cron']\nReview the worker/reviewer results below. Check: was the branch merged? Are there errors? Summarize the outcome.\n\n"
    );
    let fresh = features.store.get_session(&node.id).await.unwrap().unwrap();
    assert_eq!(fresh.cc_session_id, None);
    assert_eq!(fresh.cc_session_started_at, None);
    assert_eq!(fresh.archive_offset, 1);
    assert!(std::fs::read_to_string(&events_path).unwrap().is_empty());
    assert_eq!(std::fs::read_to_string(thread_file).unwrap(), "retained");
    let archive_dir = home.path().join("sessions").join(&node.id).join("data/archives");
    let archive = std::fs::read_dir(archive_dir).unwrap().next().unwrap().unwrap().path();
    assert_eq!(std::fs::read_to_string(archive).unwrap(), format!("{}\n", serde_json::to_string(&old_event).unwrap()));
  }

  #[tokio::test]
  async fn live_anchor_wake_keeps_its_conversation_and_has_no_prefix() {
    let (_home, features) = feature_context();
    let node = manager(&features, "synthetic-live-anchor-node").await.unwrap();
    features.store.persist_cc_session_id(&node.id, "synthetic-live-native", Some("synthetic")).await.unwrap();
    let events_path = features.store.chat_events_path(&node.id);
    std::fs::create_dir_all(events_path.parent().unwrap()).unwrap();
    let old_event = json!({"id":"synthetic-unrecycled-event","timestamp":"2020-01-01T00:00:00+00:00"});
    std::fs::write(&events_path, format!("{}\n", serde_json::to_string(&old_event).unwrap())).unwrap();
    let meta = features.store.get_session(&node.id).await.unwrap().unwrap();

    let prefix = binding(&features, &["synthetic-cron"])
      .on_wake(&meta, &[json!({"type": event_types::CHILD_REPORT})])
      .await
      .unwrap();

    assert_eq!(prefix, None);
    let fresh = features.store.get_session(&node.id).await.unwrap().unwrap();
    assert_eq!(fresh.cc_session_id.as_deref(), Some("synthetic-live-native"));
    assert_eq!(fresh.archive_offset, 0);
    assert_eq!(
      std::fs::read_to_string(events_path).unwrap(),
      format!("{}\n", serde_json::to_string(&old_event).unwrap())
    );
  }

  /// Test ⑤: a two-step chain whose first step's run ends on a spent quota reruns that step on the next Auto member as
  /// one retry run. The child keeps the pool id and moves its own member, so the switch records once in its chat.
  #[tokio::test]
  #[ignore = "integration"]
  async fn a_quota_end_on_an_auto_step_reruns_that_step_on_the_next_member() {
    let (_home, features) = feature_context_with_auto(&["member-a", "member-b"]);
    let parent = auto_manager(&features, "synthetic-auto-steps-parent", "member-a").await.unwrap();
    let leaf = features
      .store
      .create_task(
        CreateTask {
          request_id: "synthetic-auto-steps-leaf".to_string(),
          task_parent_id: Some(parent.id.clone()),
          profile: TaskProfile::Worker,
          task: Some(TaskSpec {
            goal: "synthetic scheduled steps".to_string(),
            repo_path: None,
            base_branch: None,
            task_type: None,
            keep_worktree: false,
            cold_read: None,
            approver: TaskApprover::User,
            improve_host: None,
          }),
          name: Some("Synthetic scheduled steps".to_string()),
          backend: Some(AUTO_POOL_ID.to_string()),
          group: None,
          session_id: None,
        },
        TaskCaller::System,
        Map::new(),
      )
      .await
      .unwrap();
    let step = |name: &str, prompt: &str| StepConfig {
      name: name.to_string(),
      prompt_file: None,
      prompt: Some(task_spec_markdown(prompt)),
      backend: None,
      distinct_backend_from: None,
    };
    let task = ScheduledTaskConfig {
      name: "synthetic-auto-steps".to_string(),
      cron: "0 3 * * *".to_string(),
      prompt_file: None,
      repo: None,
      timezone: "America/Los_Angeles".to_string(),
      enabled: true,
      allow_failure: false,
      session_id: Some(parent.id.clone()),
      mode: Some(TaskMode::Worker),
      prompt: None,
      handler: None,
      steps: Some(vec![step("select", "Select candidates."), step("review", "Review the diff.")]),
      improve_host: None,
    };
    charliebot_tasks::execution::pre_recovery_step(Arc::clone(&features)).await.unwrap();
    let adapter = features.startup.require::<charliebot_tasks::execution::TaskExecutionAdapter>().unwrap();
    let tree = charliebot_tasks::recovery::sequence_tree(&features, &adapter).unwrap();
    let firing = "2026-10-21T03:00:00-07:00";
    let failed =
      register_step_run(&tree, &leaf.id, &task, firing, 0, AUTO_POOL_ID, "member-a", Some("member-a-model"), None)
        .await
        .unwrap();
    let quota = QuotaFailure {
      resets_at: None,
      message: "API Error: 402 Insufficient Balance".to_string(),
      reason: Some(event_types::QUOTA_REASON_QUOTA_ERROR.to_string()),
      account_label: None,
    };

    let state = switch_failed_step(&features, &leaf.id, &failed, &quota, &tree, &task).await.unwrap();
    assert_eq!(state, Some(BoundaryState::Running), "the chain waits on the rerun");

    let runs = features.store.list_run_records_sync(&leaf.id).unwrap();
    let retries =
      runs.iter().filter(|run| run.retry_of_run_id.as_deref() == Some(failed.id.as_str())).collect::<Vec<_>>();
    assert_eq!(retries.len(), 1, "one retry run: {runs:?}");
    let retry = retries[0];
    assert_eq!(retry.backend.as_deref(), Some("member-b"), "the next Auto member runs the retry");
    assert_eq!(retry.sequence_ref.as_ref().map(|sequence| sequence.position as usize), Some(0), "the same step reruns");
    let retry_id = retry.id.clone();

    let switches = features
      .store
      .load_chat_events_sync(&leaf.id)
      .unwrap()
      .iter()
      .map(|event| event.to_value())
      .filter(|event| event["type"] == event_types::QUOTA_FAILOVER)
      .collect::<Vec<_>>();
    assert_eq!(switches.len(), 1, "one switch record in the step child's chat: {switches:?}");
    assert_eq!(switches[0]["from"], "member-a");
    assert_eq!(switches[0]["to"], "member-b");
    assert_eq!(switches[0]["set"], AUTO_POOL_ID);
    let cfg = features.config.get().unwrap();
    let pool = charliebot_agents::backend_pool::backend_pool(&features).unwrap();
    assert!(
      pool.selector(&cfg).cooling_until("member-a", &SelectionContext::new(UtcDateTime::now())).unwrap().is_some(),
      "the spent member is recorded out"
    );
    let leaf_meta = features.store.get_session(&leaf.id).await.unwrap().unwrap();
    assert_eq!(leaf_meta.backend, AUTO_POOL_ID, "the step child keeps the pool id");
    assert_eq!(leaf_meta.extra(charliebot_agents::model_pool::POOL_MEMBER_FIELD), Some(&json!("member-b")));
    let parent_meta = features.store.get_session(&parent.id).await.unwrap().unwrap();
    assert_eq!(
      parent_meta.extra(charliebot_agents::model_pool::POOL_MEMBER_FIELD),
      Some(&json!("member-a")),
      "the child's switch leaves the bound session's member alone"
    );
    // A later step of the chain selects from its pool, which the switch left on the next member.
    let cfg = features.config.get().unwrap();
    let later_step = match crate::steps::select_step_member(&features, &cfg, AUTO_POOL_ID, &[]).unwrap() {
      crate::steps::StepMember::Selected(option) => option.id,
      crate::steps::StepMember::Exhausted(message) => panic!("{message}"),
    };
    assert_eq!(later_step, "member-b", "a later step's pool selects the member the switch left");

    // The retry launches in the background; wait for its terminal fact so the run does not outlive the test.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
      let facts = features.store.load_all_facts(&leaf.id).unwrap();
      if charliebot_store::run_records::terminal_outcome(&facts, &retry_id).unwrap().is_some() {
        break;
      }
      assert!(std::time::Instant::now() < deadline, "the retry run settles");
      tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
  }

  #[tokio::test]
  async fn recovered_step_runs_pin_each_configured_prompt_before_chaining() {
    let (_home, features) = feature_context();
    let parent = manager(&features, "synthetic-step-spec-parent").await.unwrap();
    let leaf = features
      .store
      .create_task(
        CreateTask {
          request_id: "synthetic-step-spec-leaf".to_string(),
          task_parent_id: Some(parent.id.clone()),
          profile: TaskProfile::Worker,
          task: Some(TaskSpec {
            goal: "synthetic scheduled steps".to_string(),
            repo_path: None,
            base_branch: None,
            task_type: None,
            keep_worktree: false,
            cold_read: None,
            approver: TaskApprover::User,
            improve_host: None,
          }),
          name: Some("Synthetic scheduled steps".to_string()),
          backend: Some("synthetic".to_string()),
          group: None,
          session_id: None,
        },
        TaskCaller::System,
        Map::new(),
      )
      .await
      .unwrap();
    let task = ScheduledTaskConfig {
      name: "synthetic-step-task".to_string(),
      cron: "0 3 * * *".to_string(),
      prompt_file: None,
      repo: None,
      timezone: "America/Los_Angeles".to_string(),
      enabled: true,
      allow_failure: false,
      session_id: Some(parent.id.clone()),
      mode: Some(TaskMode::Worker),
      prompt: None,
      handler: None,
      steps: Some(vec![
        StepConfig {
          name: "select".to_string(),
          prompt_file: None,
          prompt: Some(task_spec_markdown("Select candidates.")),
          backend: None,
          distinct_backend_from: None,
        },
        StepConfig {
          name: "review".to_string(),
          prompt_file: None,
          prompt: Some(task_spec_markdown("Review the diff.")),
          backend: None,
          distinct_backend_from: None,
        },
      ]),
      improve_host: None,
    };
    charliebot_tasks::execution::pre_recovery_step(Arc::clone(&features)).await.unwrap();
    let adapter = features.startup.require::<charliebot_tasks::execution::TaskExecutionAdapter>().unwrap();
    let tree = charliebot_tasks::recovery::sequence_tree(&features, &adapter).unwrap();

    let numbered_prompts =
      [task_spec_markdown("Select candidates."), task_spec_markdown("Review the diff.")].into_iter().enumerate();
    for (position, prompt) in numbered_prompts {
      let run = register_step_run(
        &tree,
        &leaf.id,
        &task,
        "2026-10-21T03:00:00-07:00",
        position,
        "synthetic",
        "synthetic",
        Some("synthetic-model"),
        None,
      )
      .await
      .unwrap();
      let task_spec_path = std::path::Path::new(run.task_spec_ref.as_deref().unwrap());
      assert_eq!(task_spec_path.file_name().and_then(|name| name.to_str()), Some("task_spec.md"));
      assert_eq!(std::fs::read_to_string(task_spec_path).unwrap(), prompt);
      let expected_hash = charliebot_core::text_repr::sha256_hex(&prompt);
      assert_eq!(run.task_spec_hash.as_deref(), Some(expected_hash.as_str()));
    }
  }

  #[tokio::test]
  async fn failed_history_recycle_keeps_the_cleared_anchor_and_wake_prefix() {
    let (_home, features) = feature_context();
    let node = manager(&features, "synthetic-recycle-failure-node").await.unwrap();
    features
      .store
      .persist_cc_session_id_at(
        &node.id,
        "synthetic-old-native",
        Some("synthetic"),
        UtcDateTime::parse("2020-01-01T00:00:00Z").unwrap(),
      )
      .await
      .unwrap();
    let events_path = features.store.chat_events_path(&node.id);
    std::fs::remove_file(&events_path).unwrap();
    std::fs::create_dir_all(&events_path).unwrap();
    let meta = features.store.get_session(&node.id).await.unwrap().unwrap();

    let prefix = binding(&features, &["synthetic-cron"])
      .on_wake(&meta, &[json!({"type": event_types::CHILD_REPORT})])
      .await
      .unwrap();

    assert!(prefix.is_some());
    let fresh = features.store.get_session(&node.id).await.unwrap().unwrap();
    assert_eq!(fresh.cc_session_id, None);
    assert_eq!(fresh.cc_session_started_at, None);
  }

  #[tokio::test]
  async fn archiving_a_bound_node_disables_every_task_and_preserves_other_yaml_fields() {
    let (home, features) = feature_context();
    let node = manager(&features, "synthetic-archive-bound-node").await.unwrap();
    for name in ["synthetic-nightly", "synthetic-weekly"] {
      write_cron(
        home.path(),
        name,
        json!({
          "cron": "0 8 * * *",
          "handler": "synthetic_handler",
          "session_id": node.id,
          "enabled": true,
          "project": "synthetic-project",
        }),
      );
    }

    binding(&features, &["synthetic-nightly", "synthetic-weekly"]).on_archive().await.unwrap();

    for name in ["synthetic-nightly", "synthetic-weekly"] {
      let path = home.path().join("config.d/cron.d").join(format!("{name}.yaml"));
      let task: serde_yaml::Value = serde_yaml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
      assert_eq!(task["enabled"].as_bool(), Some(false));
      assert_eq!(task["session_id"].as_str(), Some(node.id.as_str()));
      assert_eq!(task["project"].as_str(), Some("synthetic-project"));
    }
  }

  /// The task name the test leaf's step run names. No task file of this name is written to the cron directory.
  const MISSING_TASK: &str = "synthetic-missing-task";

  /// Redrives a step leaf whose one run names [`MISSING_TASK`], after a `task_closed` fact when `closed` is set. Returns
  /// the state the redrive returns and the events it logged on this thread.
  async fn redrive_step_leaf_with_missing_task(
    request_id: &str,
    closed: bool,
  ) -> (BoundaryState, Vec<BTreeMap<String, String>>) {
    let (_home, features) = feature_context();
    let parent = manager(&features, &format!("{request_id}-parent")).await.unwrap();
    let leaf = features
      .store
      .create_task(
        CreateTask {
          request_id: request_id.to_string(),
          task_parent_id: Some(parent.id.clone()),
          profile: TaskProfile::Worker,
          task: Some(TaskSpec {
            goal: "synthetic scheduled steps".to_string(),
            repo_path: None,
            base_branch: None,
            task_type: None,
            keep_worktree: false,
            cold_read: None,
            approver: TaskApprover::User,
            improve_host: None,
          }),
          name: Some("Synthetic scheduled steps".to_string()),
          backend: Some("synthetic".to_string()),
          group: None,
          session_id: None,
        },
        TaskCaller::System,
        Map::new(),
      )
      .await
      .unwrap();
    let task = ScheduledTaskConfig {
      name: MISSING_TASK.to_string(),
      cron: "0 3 * * *".to_string(),
      prompt_file: None,
      repo: None,
      timezone: "America/Los_Angeles".to_string(),
      enabled: true,
      allow_failure: false,
      session_id: Some(parent.id.clone()),
      mode: Some(TaskMode::Worker),
      prompt: None,
      handler: None,
      steps: Some(vec![StepConfig {
        name: "select".to_string(),
        prompt_file: None,
        prompt: Some(task_spec_markdown("Select candidates.")),
        backend: None,
        distinct_backend_from: None,
      }]),
      improve_host: None,
    };
    charliebot_tasks::execution::pre_recovery_step(Arc::clone(&features)).await.unwrap();
    let adapter = features.startup.require::<charliebot_tasks::execution::TaskExecutionAdapter>().unwrap();
    let tree = charliebot_tasks::recovery::sequence_tree(&features, &adapter).unwrap();
    register_step_run(
      &tree,
      &leaf.id,
      &task,
      "2026-10-21T03:00:00-07:00",
      0,
      "synthetic",
      "synthetic",
      Some("synthetic-model"),
      None,
    )
    .await
    .unwrap();
    if closed {
      let guard = features.store.control_lock().await;
      let close = archived_close_event(
        &leaf.id,
        "synthetic-leaf-close",
        "synthetic close",
        None,
        None,
        None,
        ACTOR_USER,
        &[],
        &[],
      );
      features.store.append_control_fact(&guard, &leaf.id, close).await.unwrap();
      drop(guard);
      features.store.invalidate_tree_index();
    }
    let expected = if closed { "archived" } else { "open" };
    assert_eq!(tree.task_state(&leaf.id).unwrap(), expected, "the leaf's task state before the redrive");

    let recorded = RecordedEvents::default();
    let _capture = charliebot_core::test_support::install_events(Arc::new(recorded.clone()));
    let state = redrive_firing(&features, &leaf.id, &tree).await.unwrap();
    (state, recorded.events())
  }

  fn missing_task_warnings(events: &[BTreeMap<String, String>]) -> Vec<&BTreeMap<String, String>> {
    events
      .iter()
      .filter(|fields| fields.get("message").is_some_and(|text| text == "cron_firing_task_missing"))
      .collect()
  }

  #[tokio::test]
  async fn a_closed_step_leaf_whose_task_file_is_gone_finishes_without_a_warning() {
    let (state, events) = redrive_step_leaf_with_missing_task("synthetic-closed-step-leaf", true).await;
    assert_eq!(state, BoundaryState::Finished);
    assert!(missing_task_warnings(&events).is_empty(), "a closed leaf logs no missing-task warning: {events:?}");
  }

  #[tokio::test]
  async fn an_open_step_leaf_whose_task_file_is_gone_warns_and_finishes() {
    let (state, events) = redrive_step_leaf_with_missing_task("synthetic-open-step-leaf", false).await;
    assert_eq!(state, BoundaryState::Finished);
    let warnings = missing_task_warnings(&events);
    assert_eq!(warnings.len(), 1, "an open leaf logs one missing-task warning: {events:?}");
    assert!(warnings[0]["task"].contains(MISSING_TASK), "the warning names the missing task: {events:?}");
  }
}

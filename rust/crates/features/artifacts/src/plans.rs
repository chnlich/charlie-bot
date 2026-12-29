//! The plan registry's read side holds the derived state of a plan and the projection of a
//! registry to the schema it persists and emits. It also holds the tolerant read of a session's `plans.json`.
//!
//! The tolerant read is the one reader of `plans.json` for the plan listing and the sidebar. `publish_registry`, reached
//! through `write_registry`, is its one writer, and the constructors below spell each lineage, version and mark that the
//! writer persists. A corrupt file becomes error entries. A few failures escape the read as exceptions: a `plans`
//! value that is not iterable, and a number the JSON reader cannot hold. Those come back as [`EscapedError`], and
//! each caller fails with them.

use std::fmt::{self, Display, Formatter};
use std::fs;
use std::io::{self, ErrorKind};
use std::path::Path;

use anyhow::{Context, anyhow};
use charliebot_core::fsutil;
use charliebot_core::str_methods;
pub(crate) use charliebot_core::text_repr::type_name;
use charliebot_core::text_repr::{self, JsonStyle};
use clap::ValueEnum;
use serde_json::{Map, Value, json};

use crate::plan_paths;

/// The registry file of a session directory.
pub const PLANS_FILE: &str = charliebot_services::hooks::PLAN_REGISTRY_FILE;

/// The derived state of a plan. A plan with no approved version awaits approval, an approved plan shows approved, and a
/// closed plan shows its close mode. The spelling of each state is what the registry emits and the sidebar matches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PlanState {
  AwaitingApproval,
  Approved,
  Closed(PlanCloseMode),
}

impl PlanState {
  pub(crate) const fn as_str(self) -> &'static str {
    match self {
      Self::AwaitingApproval => "awaiting approval",
      Self::Approved => "approved",
      Self::Closed(mode) => mode.as_str(),
    }
  }
}

/// The close modes that `plan close` accepts. A closed plan's state is its mode's spelling.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum PlanCloseMode {
  Superseded,
  Abandoned,
  Completed,
}

impl PlanCloseMode {
  pub(crate) const ALL: [Self; 3] = [Self::Superseded, Self::Abandoned, Self::Completed];

  pub const fn as_str(self) -> &'static str {
    match self {
      Self::Superseded => "superseded",
      Self::Abandoned => "abandoned",
      Self::Completed => "completed",
    }
  }

  /// The mode that a spelling names, or `None` for any other text.
  pub(crate) fn from_spelling(text: &str) -> Option<Self> {
    Self::ALL.into_iter().find(|mode| mode.as_str() == text)
  }
}

/// The revision triggers that `plan amend` accepts.
pub(crate) const PLAN_AMEND_TRIGGERS: [&str; 2] = ["auto_amend", "feedback"];
/// The revision trigger that a request uses when it names none.
pub(crate) const PLAN_AMEND_TRIGGER_DEFAULT: &str = "feedback";
/// The close-mode spellings that the close request's `close_as` field admits.
pub(crate) const PLAN_CLOSE_MODES: [&str; 3] = [
  PlanCloseMode::Superseded.as_str(),
  PlanCloseMode::Abandoned.as_str(),
  PlanCloseMode::Completed.as_str(),
];

/// The plan fields the registry persists, in the order it emits them.
const PLAN_FIELDS: [&str; 5] = ["id", "title", "versions", "takeoff", "closed"];
/// The version fields the registry persists, in the order it emits them.
const VERSION_FIELDS: [&str; 6] = ["v", "file", "created_at", "trigger", "base", "note"];

/// One error entry of the tolerant read: a plan that did not derive, or the file that did not load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadError {
  pub session_id: String,
  /// The plan's raw `id`. It is `null` for a file-level error and for a plan without an id.
  pub plan_id: Value,
  pub error: String,
}

/// The tolerant read's answer: each plan that derived, projected and enriched with its `state`, and each error.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PlansRead {
  pub plans: Vec<Map<String, Value>>,
  pub errors: Vec<ReadError>,
  /// The error text of a plans file that did not load, which is also its entry in `errors`.
  /// `None` for a file that loaded or is absent.
  pub file_error: Option<String>,
}

impl PlansRead {
  /// The `{"plans": [...], "errors": [...]}` body of the listing route.
  pub fn into_json(self) -> Value {
    let errors: Vec<Value> = self
      .errors
      .into_iter()
      .map(|error| json!({"session_id": error.session_id, "plan_id": error.plan_id, "error": error.error}))
      .collect();
    json!({"plans": self.plans, "errors": errors})
  }
}

/// A failure the tolerant read does not catch. It escapes the read and fails the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EscapedError {
  /// The exception class name the failure reports.
  pub kind: &'static str,
  pub detail: String,
}

impl Display for EscapedError {
  fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
    write!(f, "{}: {}", self.kind, self.detail)
  }
}

/// How a verb fails, as its route answers it.
#[derive(Debug)]
pub(crate) enum VerbError {
  /// A refusal of the verb: the route answers 400 with the message as `detail`.
  Refused(String),
  /// An exception that is not a `ValueError`: the unhandled-exception 500. The kind names the exception class the
  /// route reports.
  Failed { kind: &'static str, detail: String },
}

/// The display state of a projected plan.
pub fn derive_state_str(plan: &Map<String, Value>) -> Result<&'static str, String> {
  let has_versions =
    plan.get("versions").and_then(Value::as_array).is_some_and(|versions| !versions.is_empty());
  if !has_versions {
    let id = plan.get("id").unwrap_or(&Value::Null);
    return Err(format!("plan {} has no versions", text_repr::value_str(id)));
  }
  derive_state(
    plan.get("closed").unwrap_or(&Value::Null),
    plan.get("takeoff").unwrap_or(&Value::Null),
  )
  .map(PlanState::as_str)
}

/// The display state of one plan: a closed plan shows its close mode, an unapproved plan awaits approval, and an
/// approved plan shows approved. A value of the wrong type fails with its type name.
fn derive_state(closed: &Value, takeoff: &Value) -> Result<PlanState, String> {
  if !closed.is_null() {
    let Value::Object(closed) = closed else {
      return Err(format!("closed must be a dict or None, got {}", type_name(closed)));
    };
    let close_as = closed.get("as").unwrap_or(&Value::Null);
    return close_as
      .as_str()
      .and_then(PlanCloseMode::from_spelling)
      .map(PlanState::Closed)
      .ok_or_else(|| format!("unknown closed.as: {}", value_repr(close_as)));
  }
  if takeoff.is_null() {
    return Ok(PlanState::AwaitingApproval);
  }
  if !takeoff.is_object() {
    return Err(format!("takeoff must be a dict or None, got {}", type_name(takeoff)));
  }
  Ok(PlanState::Approved)
}

/// `require_plan(plans, plan_id)`: the plan with this id in a registry's plans list.
pub fn require_plan(plans: &[Value], plan_id: i64) -> Result<&Value, String> {
  plans
    .iter()
    .find(|plan| plan.get("id").and_then(Value::as_i64) == Some(plan_id))
    .ok_or_else(|| format!("plan {plan_id} not found in session"))
}

/// The version's registry fields, `null` where it has none.
fn project_version(version: &Value) -> Result<Value, String> {
  let Value::Object(version) = version else {
    return Err(format!("version must be a dict, got {}", type_name(version)));
  };
  Ok(Value::Object(picked(version, &VERSION_FIELDS)))
}

/// The plan's registry fields, with each version projected.
fn project_plan(plan: &Value) -> Result<Map<String, Value>, String> {
  let Value::Object(plan) = plan else {
    return Err(format!("plan must be a dict, got {}", type_name(plan)));
  };
  let mut projected = picked(plan, &PLAN_FIELDS);
  let versions = plan.get("versions").cloned().unwrap_or_else(|| Value::Array(Vec::new()));
  let versions = match versions {
    Value::Array(versions) => versions,
    other => return Err(format!("versions must be a list, got {}", type_name(&other))),
  };
  let versions = versions.iter().map(project_version).collect::<Result<Vec<_>, _>>()?;
  projected.insert("versions".to_string(), Value::Array(versions));
  Ok(projected)
}

/// `project_plan` and `derive_state_str` together: the enriched plan the read returns, or the error it reports.
fn project_and_derive(plan: &Value) -> Result<Map<String, Value>, String> {
  let mut projected = project_plan(plan)?;
  let state = derive_state_str(&projected)?;
  projected.insert("state".to_string(), Value::String(state.to_string()));
  Ok(projected)
}

/// `{field: source.get(field)}` for each field, with `null` for a field the source lacks.
fn picked(source: &Map<String, Value>, fields: &[&str]) -> Map<String, Value> {
  fields
    .iter()
    .map(|field| (field.to_string(), source.get(*field).cloned().unwrap_or(Value::Null)))
    .collect()
}

/// The session's plan list for item links, read strictly: `None` when the session has no `plans.json`, and the plans of
/// the file otherwise. A file that exists but does not read or parse fails, because the status page's link check must
/// refuse a link it cannot resolve.
pub fn read_session_plans(session_dir: &Path) -> anyhow::Result<Option<Vec<Value>>> {
  let path = session_dir.join(PLANS_FILE);
  let text = match fs::read_to_string(&path) {
    Ok(text) => text,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
    Err(error) => return Err(anyhow!("{} is unreadable: {error}", path.display())),
  };
  let data: Value = serde_json::from_str(&text)
    .map_err(|error| anyhow!("{} holds an unreadable plan registry: {error}", path.display()))?;
  let plans = data.get("plans").ok_or_else(|| anyhow!("{} has no plans key", path.display()))?;
  let plans = plans
    .as_array()
    .cloned()
    .ok_or_else(|| anyhow!("{} holds plans that are not a list", path.display()))?;
  Ok(Some(plans))
}

/// The session's `/plans` answer, read tolerantly as the listing route reads it: the same
/// `{"plans": [...], "errors": [...]}` body. The bootstrap answer carries it, so its shape
/// stays the listing's shape. A plans file that does not load is an `Err` that names the file
/// and the error text.
pub fn read_plan_answer(session_dir: &Path, session_id: &str) -> anyhow::Result<Value> {
  let path = session_dir.join(PLANS_FILE);
  let read = read_plans_tolerant(&path, session_id)
    .map_err(|error| anyhow!("{}: {error}", path.display()))?;
  match read.file_error {
    Some(error) => Err(anyhow!("{}: {error}", path.display())),
    None => Ok(read.into_json()),
  }
}

/// The session's plans as the listing and the sidebar read them.
///
/// A missing file reads as no plans. An unreadable file, invalid UTF-8, invalid JSON, or a top level that is not an
/// object is one file-level error entry. A plan that does not project or derive is skipped with its own entry, and the
/// other plans are still returned. An `Err` is a failure the read does not catch.
pub fn read_plans_tolerant(plans_path: &Path, session_id: &str) -> Result<PlansRead, EscapedError> {
  let mut read = PlansRead::default();
  if !plan_paths::exists(plans_path).map_err(|error| os_escape(&error, plans_path))? {
    return Ok(read);
  }
  let data = match load_registry(plans_path).and_then(registry_object) {
    Ok(data) => data,
    Err(error) => {
      read.errors.push(file_error(session_id, error.clone()));
      read.file_error = Some(error);
      return Ok(read);
    }
  };
  let plans = match data.get("plans") {
    Some(plans) => iter_items(plans)?,
    None => Vec::new(),
  };
  for plan in plans {
    match project_and_derive(&plan) {
      Ok(enriched) => read.plans.push(enriched),
      Err(error) => read.errors.push(ReadError {
        session_id: session_id.to_string(),
        plan_id: plan_id_of(&plan),
        error,
      }),
    }
  }
  Ok(read)
}

/// The registry document, read as UTF-8 text and parsed as JSON, or the failure that decides the read's answer.
pub(crate) fn load_registry(plans_path: &Path) -> Result<Value, String> {
  charliebot_core::read_tally::note(plans_path);
  let bytes = fs::read(plans_path).map_err(|error| os_error_text(&error, plans_path))?;
  decode_registry(&bytes)
}

/// The registry document's object, or the text of a document whose top level is not one.
fn registry_object(document: Value) -> Result<Map<String, Value>, String> {
  match document {
    Value::Object(data) => Ok(data),
    other => Err(format!("registry top level is {}, expected dict", type_name(&other))),
  }
}

/// The registry document decoded from the file's bytes, or the decode failure's text.
pub(crate) fn decode_registry(bytes: &[u8]) -> Result<Value, String> {
  let text = std::str::from_utf8(bytes).map_err(|error| error.to_string())?;
  // The text-mode read translates every line ending to "\n", and the JSON error positions count that text.
  let text = str_methods::universal_newlines(text);
  serde_json::from_str(&text).map_err(|error| error.to_string())
}

/// The registry a save writes. Each plan is projected to the persisted fields, and the top
/// level keeps only `plans`, so keys the schema does not know are dropped on save.
pub(crate) fn project_registry(plans: &[Value]) -> Result<Value, String> {
  let projected = plans
    .iter()
    .map(|plan| project_plan(plan).map(Value::Object))
    .collect::<Result<Vec<_>, _>>()?;
  Ok(json!({"plans": projected}))
}

/// The bytes of a registry file, which `publish_registry` publishes, so a registry has one spelling on disk.
pub(crate) fn registry_text(registry: &Value) -> String {
  text_repr::json_dumps(registry, &REGISTRY_JSON)
}

/// Publishes `registry` as the `plans.json` at `path`, in one rename. Every writer of the file goes through here.
pub(crate) fn publish_registry(path: &Path, registry: &Value) -> io::Result<()> {
  fsutil::atomic_write_text_renamed(path, &registry_text(registry))
}

/// Writes `plans` as the session's `plans.json` at `path`: each plan is projected to the persisted fields, then the file
/// is published. The mock home writes its plan registries through this function.
pub fn write_registry(path: &Path, plans: &[Value]) -> anyhow::Result<()> {
  let projected = project_registry(plans).map_err(anyhow::Error::msg)?;
  publish_registry(path, &projected).with_context(|| format!("cannot write {}", path.display()))
}

/// A plan lineage as the registry holds it. Its takeoff and closed marks stay `null` until an approval or a close sets
/// them with `takeoff_entry` or `closed_entry`.
pub fn lineage_entry(id: Value, title: &str, versions: Vec<Value>) -> Value {
  json!({"id": id, "title": title, "versions": versions, "takeoff": null, "closed": null})
}

/// One version of a lineage as the registry holds it: its number, its session-relative file, the time it was created,
/// its trigger, the base it records and its note, which is `null` for the initial version.
pub fn version_entry(
  v: Value,
  file: &str,
  created_at: &str,
  trigger: &str,
  base: Value,
  note: Value,
) -> Value {
  json!({"v": v, "file": file, "created_at": created_at, "trigger": trigger, "base": base, "note": note})
}

/// The takeoff mark of an approved plan: the version that the approval names, and the time of the approval.
pub fn takeoff_entry(v: Value, at: &str) -> Value {
  json!({"v": v, "at": at})
}

/// The closed mark of a closed plan: its close mode, and the time of the close.
pub fn closed_entry(close_as: PlanCloseMode, at: &str) -> Value {
  json!({"as": close_as.as_str(), "at": at})
}

/// The registry's JSON style: non-ASCII text stays literal, keys keep their order, and the output indents by two.
const REGISTRY_JSON: JsonStyle = JsonStyle {
  ensure_ascii: false,
  sort_keys: false,
  item_separator: ",",
  key_separator: ": ",
  indent: Some(2),
};

/// The items a registry list yields: an array's elements, an object's keys, a string's characters. A number, `null`
/// or a boolean fails the read with a `TypeError`.
fn iter_items(value: &Value) -> Result<Vec<Value>, EscapedError> {
  match value {
    Value::Array(items) => Ok(items.clone()),
    Value::Object(members) => Ok(members.keys().map(|key| Value::String(key.clone())).collect()),
    Value::String(text) => {
      Ok(text.chars().map(|character| Value::String(character.to_string())).collect())
    }
    other => {
      Err(EscapedError { kind: "TypeError", detail: text_repr::not_iterable(type_name(other)) })
    }
  }
}

/// The `plan_id` of an error entry: the plan's raw `id` when the plan is a JSON object that has one.
fn plan_id_of(plan: &Value) -> Value {
  match plan {
    Value::Object(plan) => plan.get("id").cloned().unwrap_or(Value::Null),
    Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) | Value::Array(_) => {
      Value::Null
    }
  }
}

fn file_error(session_id: &str, error: String) -> ReadError {
  ReadError { session_id: session_id.to_string(), plan_id: Value::Null, error }
}

/// A filesystem failure the read does not catch, as a failing `Path::exists` raises it.
pub(crate) fn os_escape(error: &io::Error, path: &Path) -> EscapedError {
  let kind = match error.kind() {
    ErrorKind::PermissionDenied => "PermissionError",
    _ => "OSError",
  };
  EscapedError { kind, detail: os_error_text(error, path) }
}

/// The failure text for a failed call on `path`: `[Errno N] strerror: 'path'`.
fn os_error_text(error: &io::Error, path: &Path) -> String {
  let filename = text_repr::str_repr(&path.to_string_lossy());
  charliebot_core::os_error::errno_text(error, &filename)
    .expect("a filesystem call fails with an errno")
}

/// The repr form of a JSON value: strings quoted, the rest in their value spelling.
pub(crate) fn value_repr(value: &Value) -> String {
  match value {
    Value::String(text) => text_repr::str_repr(text),
    other => text_repr::value_str(other),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn read_bytes(bytes: &[u8]) -> Result<PlansRead, EscapedError> {
    let dir = tempfile::tempdir().expect("a temporary session directory is available");
    let path = dir.path().join(PLANS_FILE);
    fs::write(&path, bytes).expect("the registry is written");
    read_plans_tolerant(&path, "sess")
  }

  fn file_entry(error: &str) -> ReadError {
    ReadError { session_id: "sess".to_string(), plan_id: Value::Null, error: error.to_string() }
  }

  fn plan_entry(plan_id: Value, error: &str) -> ReadError {
    ReadError { session_id: "sess".to_string(), plan_id, error: error.to_string() }
  }

  #[test]
  fn an_unreadable_registry_is_a_file_error_that_fails_the_answer() {
    let dir = tempfile::tempdir().expect("a temporary session directory is available");
    let path = dir.path().join(PLANS_FILE);
    fs::write(&path, "{not valid json").expect("the registry is written");
    let error = "key must be a string at line 1 column 2";
    let read =
      read_plans_tolerant(&path, "sess").expect("a corrupt registry does not escape the read");
    let expected = PlansRead {
      plans: Vec::new(),
      errors: vec![file_entry(error)],
      file_error: Some(error.to_string()),
    };
    assert_eq!(read, expected);
    let refused = read_plan_answer(dir.path(), "sess")
      .expect_err("a registry that does not load fails the answer");
    assert!(format!("{refused:#}").contains(&path.display().to_string()), "{refused:#}");
  }

  #[test]
  fn a_plans_file_that_cannot_be_read_fails_the_answer_by_its_path() {
    let dir = tempfile::tempdir().expect("a temporary session directory is available");
    let path = dir.path().join(PLANS_FILE);
    fs::create_dir(&path).expect("a directory stands where the registry is");
    let refused =
      read_plan_answer(dir.path(), "sess").expect_err("an unreadable registry fails the answer");
    assert!(format!("{refused:#}").contains(&path.display().to_string()), "{refused:#}");
  }

  #[test]
  fn corrupt_registries_yield_the_error_entries() {
    let cases: [(&str, Vec<ReadError>); 7] = [
      (
        r#"{"plans": {"a": 1, "b": 2}}"#,
        vec![
          file_entry("plan must be a dict, got str"),
          file_entry("plan must be a dict, got str"),
        ],
      ),
      (
        r#"{"plans": [5, "x", null, true, 1.5, [1], {"id": 9}]}"#,
        vec![
          file_entry("plan must be a dict, got int"),
          file_entry("plan must be a dict, got str"),
          file_entry("plan must be a dict, got NoneType"),
          file_entry("plan must be a dict, got bool"),
          file_entry("plan must be a dict, got float"),
          file_entry("plan must be a dict, got list"),
          plan_entry(json!(9), "plan 9 has no versions"),
        ],
      ),
      (
        r#"{"plans": [{"id": 1, "versions": []}]}"#,
        vec![plan_entry(json!(1), "plan 1 has no versions")],
      ),
      (
        r#"{"plans": [{"id": 2, "versions": [5]}]}"#,
        vec![plan_entry(json!(2), "version must be a dict, got int")],
      ),
      (
        r#"{"plans": [{"id": 3, "versions": [{"v": 1}], "closed": {"as": "bogus"}}]}"#,
        vec![plan_entry(json!(3), "unknown closed.as: 'bogus'")],
      ),
      (
        r#"{"plans": [{"id": 4, "versions": [{"v": 1}], "takeoff": "yes"}]}"#,
        vec![plan_entry(json!(4), "takeoff must be a dict or None, got str")],
      ),
      (
        r#"{"plans": [{"id": "x y", "versions": "x"}]}"#,
        vec![plan_entry(json!("x y"), "versions must be a list, got str")],
      ),
    ];
    for (text, errors) in cases {
      let read = read_bytes(text.as_bytes()).expect("a corrupt registry does not escape the read");
      let expected = PlansRead { plans: Vec::new(), errors, file_error: None };
      assert_eq!(read, expected, "registry {text}");
    }
  }

  #[test]
  fn a_plan_error_keeps_the_raw_id_and_the_other_plans() {
    let read = read_bytes(
      br#"{"plans": [{"id": {"a": "it's"}, "versions": []}, {"id": 5, "versions": [{"v": 1}], "closed": {"as": "it's\n"}}]}"#,
    )
    .expect("a corrupt registry does not escape the read");
    assert_eq!(
      read.errors,
      vec![
        plan_entry(json!({"a": "it's"}), "plan {'a': \"it's\"} has no versions"),
        plan_entry(json!(5), "unknown closed.as: \"it's\\n\""),
      ]
    );
    assert!(read.plans.is_empty());
  }

  #[test]
  fn a_plans_value_that_is_not_iterable_escapes_the_read() {
    let escaped =
      read_bytes(br#"{"plans": null}"#).expect_err("Python's read raises TypeError here");
    assert_eq!(
      escaped,
      EscapedError { kind: "TypeError", detail: "'NoneType' object is not iterable".to_string() }
    );
  }

  #[test]
  fn undecodable_bytes_name_the_position() {
    let start = read_bytes(b"\xff{}").expect("a decode failure is an error entry");
    assert_eq!(start.errors, vec![file_entry("invalid utf-8 sequence of 1 bytes from index 0")]);
    let continuation =
      read_bytes(b"{\"plans\": \"\xe4\x41\"}").expect("a decode failure is an error entry");
    assert_eq!(
      continuation.errors,
      vec![file_entry("invalid utf-8 sequence of 1 bytes from index 11")]
    );
    let truncated =
      read_bytes(b"{\"plans\": \"\xe4\xb8").expect("a decode failure is an error entry");
    assert_eq!(truncated.errors, vec![file_entry("incomplete utf-8 byte sequence from index 11")]);
  }

  #[test]
  fn a_missing_registry_reads_as_no_plans() {
    let dir = tempfile::tempdir().expect("a temporary session directory is available");
    let read = read_plans_tolerant(&dir.path().join(PLANS_FILE), "sess")
      .expect("a missing file is not an error");
    assert_eq!(read, PlansRead::default());
  }

  #[test]
  fn plans_are_projected_to_the_registry_schema_with_their_derived_state() {
    let read = read_bytes(
      br#"{"plans": [
        {"id": 1, "title": "P1", "unknown": "dropped", "takeoff": null, "closed": null,
         "versions": [{"v": 1, "file": "artifacts/a.html", "created_at": "t", "trigger": "initial",
                       "base": null, "note": null, "extra": 1}]},
        {"id": 2, "title": "P2", "versions": [{"v": 1, "file": "artifacts/b.html"}],
         "takeoff": {"v": 1, "at": "t"}, "closed": null},
        {"id": 3, "versions": [{"v": 1}], "closed": {"as": "completed", "at": "t"}, "takeoff": null},
        {"id": 4, "versions": [{"v": 1}], "closed": {"as": "superseded"}, "takeoff": {"v": 1}}
      ], "extra_top": 1}"#,
    )
    .expect("the registry reads");
    assert!(read.errors.is_empty());
    let states: Vec<&str> =
      read.plans.iter().map(|plan| plan["state"].as_str().expect("a state string")).collect();
    assert_eq!(states, ["awaiting approval", "approved", "completed", "superseded"]);
    assert_eq!(
      read.into_json(),
      json!({
        "plans": [
          {
            "id": 1, "title": "P1", "takeoff": null, "closed": null, "state": "awaiting approval",
            "versions": [{"v": 1, "file": "artifacts/a.html", "created_at": "t", "trigger": "initial",
                          "base": null, "note": null}]
          },
          {
            "id": 2, "title": "P2", "takeoff": {"v": 1, "at": "t"}, "closed": null, "state": "approved",
            "versions": [{"v": 1, "file": "artifacts/b.html", "created_at": null, "trigger": null,
                          "base": null, "note": null}]
          },
          {
            "id": 3, "title": null, "takeoff": null, "closed": {"as": "completed", "at": "t"},
            "state": "completed",
            "versions": [{"v": 1, "file": null, "created_at": null, "trigger": null, "base": null, "note": null}]
          },
          {
            "id": 4, "title": null, "takeoff": {"v": 1}, "closed": {"as": "superseded"}, "state": "superseded",
            "versions": [{"v": 1, "file": null, "created_at": null, "trigger": null, "base": null, "note": null}]
          }
        ],
        "errors": []
      })
    );
  }

  /// The registry the verbs published on origin/main before the lineage constructors existed, for the plans that the test
  /// below builds with the constructors. The writer must publish these bytes unchanged.
  const PUBLISHED_BEFORE_CONSTRUCTORS: &str = r#"{
  "plans": [
    {
      "id": 1,
      "title": "Scheduled 清单 listing",
      "versions": [
        {
          "v": 1,
          "file": "artifacts/plan_queue-render_v1.html",
          "created_at": "2026-07-20T00:00:00+00:00",
          "trigger": "initial",
          "base": {
            "repo": "workspace/synthetic",
            "branch": "main",
            "sha": "0123456789abcdef0123456789abcdef01234567"
          },
          "note": null
        },
        {
          "v": 2,
          "file": "artifacts/plan_queue-render_v2.html",
          "created_at": "2026-07-20T01:30:00+00:00",
          "trigger": "feedback",
          "base": {
            "repo": "workspace/synthetic",
            "branch": "main",
            "sha": "0123456789abcdef0123456789abcdef01234567"
          },
          "note": "split the executor"
        }
      ],
      "takeoff": {
        "v": 2,
        "at": "2026-07-20T03:00:00+00:00"
      },
      "closed": null
    },
    {
      "id": 2,
      "title": "Closed plan",
      "versions": [
        {
          "v": 1,
          "file": "artifacts/plan_timing_v1.html",
          "created_at": "2026-07-21T00:00:00+00:00",
          "trigger": "initial",
          "base": null,
          "note": null
        }
      ],
      "takeoff": null,
      "closed": {
        "as": "superseded",
        "at": "2026-07-21T02:00:00+00:00"
      }
    }
  ]
}"#;

  #[test]
  fn the_writer_publishes_the_bytes_the_verbs_published_before_the_constructors() {
    let dir = tempfile::tempdir().expect("a temporary session directory is available");
    let path = dir.path().join(PLANS_FILE);
    let base = json!({"repo": "workspace/synthetic", "branch": "main", "sha": "0123456789abcdef0123456789abcdef01234567"});
    let mut approved = lineage_entry(
      json!(1),
      "Scheduled 清单 listing",
      vec![
        version_entry(
          json!(1),
          "artifacts/plan_queue-render_v1.html",
          "2026-07-20T00:00:00+00:00",
          "initial",
          base.clone(),
          Value::Null,
        ),
        version_entry(
          json!(2),
          "artifacts/plan_queue-render_v2.html",
          "2026-07-20T01:30:00+00:00",
          "feedback",
          base,
          json!("split the executor"),
        ),
      ],
    );
    approved["takeoff"] = takeoff_entry(json!(2), "2026-07-20T03:00:00+00:00");
    approved["unknown"] = json!("dropped");
    let mut closed = lineage_entry(
      json!(2),
      "Closed plan",
      vec![version_entry(
        json!(1),
        "artifacts/plan_timing_v1.html",
        "2026-07-21T00:00:00+00:00",
        "initial",
        Value::Null,
        Value::Null,
      )],
    );
    closed["closed"] = closed_entry(PlanCloseMode::Superseded, "2026-07-21T02:00:00+00:00");
    write_registry(&path, &[approved, closed]).expect("the registry is written");
    assert_eq!(
      fs::read_to_string(&path).expect("the registry reads"),
      PUBLISHED_BEFORE_CONSTRUCTORS
    );
  }
}

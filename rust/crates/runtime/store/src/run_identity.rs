//! The refusal for run tokens that do not identify a registered, launched, active run.

use std::fmt::Display;
use std::path::Path;

use charliebot_core::event_types;
use charliebot_core::proc_identity::PID_START_FIELD;
use charliebot_core::run_token::RUN_IDENTITY_UNKNOWN_DETAIL;
use serde_json::Value;

use crate::run_records::RunRecord;
use crate::{Store, StoreError, StoreResult};

pub const RUN_IDENTITY_NOT_LAUNCHED_DETAIL: &str =
  "run token references a run that has not launched";

/// The identity fields read from a run record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RunIdentity {
  pub id: String,
  pub pid: Option<u32>,
  pub pid_start: Option<String>,
}

/// The refusal detail for a run that cannot authorize an agent caller.
pub fn run_identity_refusal(run: Option<&RunRecord>, events: &[Value]) -> Option<&'static str> {
  let Some(run) = run else { return Some(RUN_IDENTITY_UNKNOWN_DETAIL) };
  if events.iter().any(|event| {
    event.get("type").and_then(Value::as_str) == Some(event_types::RUN_FINISHED)
      && event.get(event_types::RUN_ID).and_then(Value::as_str) == Some(run.id.as_str())
  }) {
    return Some(RUN_IDENTITY_UNKNOWN_DETAIL);
  }
  if run.pid.is_none() || run.pid_start.is_none() {
    return Some(RUN_IDENTITY_NOT_LAUNCHED_DETAIL);
  }
  None
}

/// The `id`, `pid` and `pid_start` fields read from a run record file.
pub fn read_run_identity_sync(path: &Path) -> StoreResult<Option<RunIdentity>> {
  if !path.is_file() {
    return Ok(None);
  }
  let record: Value =
    crate::metadata::read_metadata_value(path).map_err(|error| run_metadata_error(path, error))?;
  let id = record.get("id").and_then(Value::as_str).ok_or_else(|| {
    StoreError::new(format!(
      "run metadata unreadable at {}: run id must be a string",
      path.display()
    ))
  })?;
  let pid = match record.get("pid") {
    None | Some(Value::Null) => None,
    Some(value) => {
      Some(value.as_u64().and_then(|pid| u32::try_from(pid).ok()).ok_or_else(|| {
        StoreError::new(format!(
          "run metadata unreadable at {}: pid must be an unsigned 32-bit integer",
          path.display()
        ))
      })?)
    }
  };
  let pid_start = match record.get(PID_START_FIELD) {
    None | Some(Value::Null) => None,
    Some(value) => Some(
      value
        .as_str()
        .ok_or_else(|| {
          StoreError::new(format!(
            "run metadata unreadable at {}: pid_start must be a string",
            path.display()
          ))
        })?
        .to_string(),
    ),
  };
  Ok(Some(RunIdentity { id: id.to_string(), pid, pid_start }))
}

impl Store {
  /// The reason a run token fails the caller identity check.
  pub fn run_identity_refusal(
    &self,
    session_id: &str,
    run_id: &str,
  ) -> StoreResult<Option<&'static str>> {
    let run = self.read_run_sync(session_id, run_id)?;
    let Some(run) = run.as_ref() else {
      return Ok(Some(RUN_IDENTITY_UNKNOWN_DETAIL));
    };
    let facts = self.node_state(session_id)?;
    if facts.runs.has_terminal_fact(&run.id) {
      return Ok(Some(RUN_IDENTITY_UNKNOWN_DETAIL));
    }
    if run.pid.is_none() || run.pid_start.is_none() {
      return Ok(Some(RUN_IDENTITY_NOT_LAUNCHED_DETAIL));
    }
    Ok(None)
  }
}

fn run_metadata_error(path: &Path, error: impl Display) -> StoreError {
  StoreError::new(format!("run metadata unreadable at {}: {error}", path.display()))
}

#[cfg(test)]
mod tests {
  use serde_json::Map;

  use super::*;

  fn run(pid: Option<u32>, pid_start: Option<&str>) -> RunRecord {
    RunRecord {
      charliebot_home: None,
      id: "run-a".to_string(),
      session_id: "session-a".to_string(),
      kind: crate::run_records::RunKind::Work,
      input_event_ids: Vec::new(),
      task_spec_hash: None,
      task_spec_ref: None,
      prompt_snapshot_ref: None,
      retry_of_run_id: None,
      review_of_run_id: None,
      backend: None,
      model: None,
      native_session_id: None,
      pid,
      pid_start: pid_start.map(str::to_string),
      started_at: None,
      ended_at: None,
      exit_code: None,
      error: None,
      repo_path: None,
      base_branch: None,
      branch_name: None,
      worktree_path: None,
      work_commits: None,
      review_start_sha: None,
      force_push_start_sha: None,
      sequence_ref: None,
      raw_log_ref: None,
      events_ref: None,
      result_ref: None,
      claimed_at: None,
      held_since: None,
      output_keys: Vec::new(),
      extra: Map::new(),
    }
  }

  #[test]
  fn identity_refusal_requires_an_unfinished_run_with_a_pinned_pair() {
    assert_eq!(run_identity_refusal(None, &[]), Some(RUN_IDENTITY_UNKNOWN_DETAIL));
    assert_eq!(
      run_identity_refusal(Some(&run(None, None)), &[]),
      Some(RUN_IDENTITY_NOT_LAUNCHED_DETAIL)
    );
    assert_eq!(
      run_identity_refusal(Some(&run(Some(42), None)), &[]),
      Some(RUN_IDENTITY_NOT_LAUNCHED_DETAIL)
    );
    assert_eq!(run_identity_refusal(Some(&run(Some(42), Some("100"))), &[]), None);
    assert_eq!(
      run_identity_refusal(
        Some(&run(Some(42), Some("100"))),
        &[serde_json::json!({
          "type": "run_finished",
          "run_id": "run-a"
        })]
      ),
      Some(RUN_IDENTITY_UNKNOWN_DETAIL)
    );
  }
}

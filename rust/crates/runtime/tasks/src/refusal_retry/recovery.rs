//! The refusal episode a re-attached run rebuilds from its rotated raw logs, so a resumed run keeps the same
//! budget and the same fallback decision the dead process would have made.

use std::path::{Path, PathBuf};

use charliebot_core::config::BackendOption;
use charliebot_core::event_types as ET;
use charliebot_core::model_id;
use charliebot_services::backend::BackendLifecycle;
use charliebot_store::run_logs::{RAW_LOG_NAME, RunLogKind};
use serde_json::Value;

use super::detect::{Refusal, refusal_of};
use super::state::{RefusalRetry, RefusalRetryState};
use super::{CATEGORY_FRONTIER_LLM, MAX_REFUSAL_RETRIES};
use crate::backend_retry;

/// The raw-log files of one run directory, oldest attempt first: the rotated logs from suffix 1 upward, then the
/// live `agent.raw.ndjson`. A higher suffix holds a later attempt.
fn raw_logs_oldest_first(log_dir: &Path) -> Vec<PathBuf> {
  let mut logs: Vec<(u64, PathBuf)> = (1..=99u64)
    .map(|suffix| (suffix, log_dir.join(RunLogKind::RawRotated(suffix).file_name())))
    .filter(|(_, path)| path.is_file())
    .collect();
  logs.sort_by_key(|(suffix, _)| *suffix);
  logs
    .into_iter()
    .map(|(_, path)| path)
    .chain(std::iter::once(log_dir.join(RAW_LOG_NAME)))
    .collect()
}

/// One raw log's refusal scan: whether it holds a refusal signal, the first refused user uuid it names, the
/// session id and served model its events carry, and whether it produced output.
#[derive(Default)]
struct RawAttempt {
  refused: bool,
  /// The refusal category of this attempt's first refusal signal.
  refusal_category: Option<String>,
  first_refused_uuid: Option<String>,
  /// The attempt's refusal signals merged, for the dead attempt's pending decision.
  refusal: Option<Refusal>,
  session_id: Option<String>,
  served_model: Option<String>,
  produced_output: bool,
}

/// Scans one raw log's JSONL lines. Output is judged by the same rule the retry counters use, on the
/// untranslated stream events.
fn scan_raw_log(path: &Path) -> anyhow::Result<RawAttempt> {
  let mut attempt = RawAttempt::default();
  let Ok(text) = std::fs::read_to_string(path) else { return Ok(attempt) };
  for line in text.lines() {
    let line = line.trim();
    if line.is_empty() {
      continue;
    }
    let Ok(value) = serde_json::from_str::<Value>(line) else { continue };
    let events: Vec<&Value> = match &value {
      Value::Array(items) => items.iter().collect(),
      _ => vec![&value],
    };
    for event in events {
      if attempt.session_id.is_none()
        && let Some(id) =
          event.get("session_id").and_then(Value::as_str).filter(|id| !id.is_empty())
      {
        attempt.session_id = Some(id.to_string());
      }
      if attempt.served_model.is_none() {
        attempt.served_model = served_model_of(event);
      }
      if backend_retry::is_output_event(event) {
        attempt.produced_output = true;
      }
      if let Some(refusal) = refusal_of(event) {
        if !attempt.refused {
          attempt.refusal_category = refusal.category.clone();
          attempt.first_refused_uuid = refusal.refused_user_uuid.clone();
        }
        attempt.refused = true;
        match &mut attempt.refusal {
          Some(current) => current.fill_from(refusal),
          None => attempt.refusal = Some(refusal),
        }
      }
    }
  }
  Ok(attempt)
}

/// The model a raw stream event says served the main conversation: the init record's model, else a
/// main-conversation assistant message's model. Subagent (`parent_tool_use_id`) and synthetic messages do not
/// count.
fn served_model_of(event: &Value) -> Option<String> {
  match event.get("type").and_then(Value::as_str) {
    Some(ET::SYSTEM) if event.get("subtype").and_then(Value::as_str) == Some("init") => {
      event.get("model").and_then(Value::as_str).map(str::to_string)
    }
    Some(ET::ASSISTANT)
      if event.get(ET::PARENT_TOOL_USE_ID).is_none()
        && event
          .pointer(ET::MESSAGE_MODEL_POINTER)
          .and_then(Value::as_str)
          .is_some_and(|model| model != model_id::SYNTHETIC_MODEL) =>
    {
      event.pointer(ET::MESSAGE_MODEL_POINTER).and_then(Value::as_str).map(str::to_string)
    }
    _ => None,
  }
}

/// What the rotated raw logs of a re-attached run say about its refusal episode.
#[derive(Default)]
pub(crate) struct RecoveredRefusal {
  /// The dead process's attempt ended in a refusal and the run owes it a retry or a fallback decision.
  pub refused_now: bool,
  /// Whether that dead attempt produced output before the refusal.
  pub attempt_output: bool,
  /// The rebuilt state, `model_override` included when the dead process ran a fallback model.
  pub state: RefusalRetryState,
  /// The conversation the fork truncated, for the frontier fallback's return.
  pub pre_fork_session_id: Option<String>,
  /// The session the dead process ran on, for the pending decision's transcript lookups.
  pub dead_session_id: Option<String>,
  /// The dead attempt's own refusal, when it ended in one.
  pub dead_refusal: Option<Refusal>,
}

/// Rebuilds the refusal state of a run whose process died mid-episode, from the run directory's raw logs alone.
/// `log_dir` holds `agent.raw.ndjson` (the dead process) and its rotated `agent.raw.ndjson.N` predecessors.
/// `configured_model` is the run's configured model id; a dead process that served another model was a fallback
/// run, and its refusal ends the turn again.
pub(crate) fn recover(log_dir: &Path, configured_model: &str) -> anyhow::Result<RecoveredRefusal> {
  let mut files = Vec::new();
  for path in raw_logs_oldest_first(log_dir) {
    files.push(scan_raw_log(&path)?);
  }
  let mut recovered = RecoveredRefusal::default();
  let Some(dead_index) = files.len().checked_sub(1) else { return Ok(recovered) };
  let dead = &files[dead_index];
  recovered.dead_session_id = dead.session_id.clone();
  recovered.dead_refusal = dead.refusal.clone();
  recovered.attempt_output = dead.produced_output;
  recovered.state.model_override = served_override(dead.served_model.as_deref(), configured_model);

  // Replay the decided refusals in launch order: a frontier refusal without output consumes one retry while the
  // budget lasts; anything else launches the fallback and ends the episode's decisions. The dead file's own
  // refusal is still owed a decision, so it does not replay.
  let mut attempts = 0u8;
  let mut pre_fork: Option<String> = None;
  let mut first_uuid: Option<String> = None;
  for (index, attempt) in files.iter().enumerate() {
    if index == dead_index && dead.refused {
      break;
    }
    if !attempt.refused {
      continue;
    }
    if first_uuid.is_none() {
      first_uuid = attempt.first_refused_uuid.clone();
      pre_fork = attempt.session_id.clone();
    }
    let frontier = attempt.refusal_category.as_deref() == Some(CATEGORY_FRONTIER_LLM);
    if frontier && !attempt.produced_output && attempts < MAX_REFUSAL_RETRIES {
      attempts += 1;
      if attempts == MAX_REFUSAL_RETRIES
        && let Some(fork) = files.get(index + 1).and_then(|next| next.session_id.clone())
      {
        // The process launched after the second refusal is the fork (or the fresh start, whose id differs the
        // same way); its session id is the fork's resume target.
        recovered.state.fork_resume_id = Some(fork);
      }
    } else {
      // The fallback ran here; every later file belongs to it or its relays.
      break;
    }
  }
  recovered.state.attempts = attempts;
  recovered.state.rewritten = attempts >= MAX_REFUSAL_RETRIES;
  recovered.state.first_refused_user_uuid = first_uuid;
  recovered.pre_fork_session_id = pre_fork;
  recovered.refused_now = dead.refused;
  Ok(recovered)
}

/// The refusal episode a re-attached process rebuilds from its rotated raw logs, or the empty one when the backend
/// takes no retry. `lifecycle` and `option` are the run's own, so the support answer matches the dead process's.
pub(crate) fn recover_for(
  lifecycle: &dyn BackendLifecycle,
  option: &BackendOption,
  log_dir: &Path,
) -> anyhow::Result<RecoveredRefusal> {
  if !lifecycle.supports_refusal_retry(option) {
    return Ok(RecoveredRefusal::default());
  }
  recover(log_dir, &option.model)
}

/// The fallback model a dead process's raw log proves it ran on: its served model when it differs from the
/// configured one by `model_key`.
fn served_override(served: Option<&str>, configured: &str) -> Option<String> {
  let served = served?;
  match (model_id::model_key(served), model_id::model_key(configured)) {
    (Some(served), Some(configured)) if served != configured => Some(served.to_string()),
    _ => None,
  }
}

impl RefusalRetry {
  /// The controller a re-attached run rebuilds from its rotated raw logs: the dead process's refusal decision is
  /// still owed, so `refused` and `pending_output` arrive pre-filled. `supported` is the backend's answer for the
  /// run's option; an unsupported option rebuilds the disabled controller either way.
  pub(crate) fn resume(supported: bool, recovered: &RecoveredRefusal) -> Self {
    Self::recovered(
      supported,
      recovered.state.clone(),
      recovered.pre_fork_session_id.clone(),
      if recovered.refused_now { recovered.dead_refusal.clone() } else { None },
      recovered.attempt_output,
    )
  }
}

//! What a manager turn that holds a native conversation tells the model about that conversation: the reason of the
//! reset note when the turn starts a fresh one, and the note that names the changed instruction blocks when the turn
//! continues under a changed prompt snapshot.

use std::fs;

use anyhow::{Context, anyhow};
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::event_types;
use charliebot_services::hooks::FeatureContext;
use charliebot_store::StoreResult;
use charliebot_store::compact::CompactValue;
use charliebot_store::metadata::{SessionMetadata, UtcDateTime};
use charliebot_store::run_records::RunRecord;
use serde_json::Value;

use super::wake::backend_holds_conversation;
use crate::prompts::{self, PromptSnapshot, SnapshotChange};
use crate::session_anchors;

/// The backend that produced the held conversation when a turn on `option` replaces it. `None` when no backend was
/// recorded or the conversation can continue on `option`.
fn replaced_native_backend<'a>(
  cfg: &CharlieBotConfig,
  meta: &'a SessionMetadata,
  option: &BackendOption,
) -> Option<&'a str> {
  meta
    .native_backend
    .as_deref()
    .filter(|backend| !backend.is_empty() && !backend_holds_conversation(cfg, backend, option))
}

/// Why a manager turn that holds a native conversation starts a fresh one: the backend changed, the model changed, or
/// the instructions changed on a backend whose resumed conversation keeps its first instruction text.
pub(super) fn reset_reason(
  cfg: &CharlieBotConfig,
  meta: &SessionMetadata,
  option: &BackendOption,
) -> String {
  if let Some(previous) = replaced_native_backend(cfg, meta, option) {
    return session_anchors::backend_switch_reset_reason(previous, &option.id);
  }
  match meta.native_model.as_deref().filter(|model| !model.is_empty() && *model != option.model) {
    Some(previous) => session_anchors::model_switch_reset_reason(previous, &option.model),
    None => session_anchors::INSTRUCTIONS_RESET_REASON.to_string(),
  }
}

/// Whether the fresh conversation that a backend change starts carries the handoff summary of `previous`, the session's
/// last manager turn that launched. The summary goes to a pool session whose recorded backend the turn replaces, unless
/// a `backend_switched` event (a user switch) came after that turn started: such a switch keeps the plain reset note.
pub(super) fn carries_handoff_summary(
  features: &FeatureContext,
  cfg: &CharlieBotConfig,
  meta: &SessionMetadata,
  option: &BackendOption,
  previous: &RunRecord,
) -> anyhow::Result<bool> {
  if replaced_native_backend(cfg, meta, option).is_none()
    || cfg.backends.pool(&meta.backend).is_none()
  {
    return Ok(false);
  }
  let started_at = previous.started_at.context("the previous manager turn has no start time")?;
  // Events append in time order, so the read starts at the log's end and stops at the first one from before the turn.
  let mut switched = false;
  let mut failure = None;
  features.store.live_events_from_end_sync(
    &meta.id,
    &[event_types::BACKEND_SWITCHED, event_types::RUN_FINISHED],
    |event| {
      let is_switch =
        event.get("type").and_then(CompactValue::as_str) == Some(event_types::BACKEND_SWITCHED);
      let at = event
        .get("timestamp")
        .and_then(CompactValue::as_str)
        .and_then(|text| UtcDateTime::parse(text).ok());
      match at {
        Some(at) if at > started_at => {
          switched |= is_switch;
          switched
        }
        Some(_) => true,
        None if is_switch => {
          failure = Some(anyhow!("a backend_switched event has no valid timestamp"));
          true
        }
        None => false,
      }
    },
  )?;
  match failure {
    Some(error) => Err(error),
    None => Ok(!switched),
  }
}

/// The note that opens a turn which continues its native conversation under changed instructions. It names the blocks
/// that differ from the snapshot of `previous_run`, the lookup of the session's previous launched manager turn.
pub(super) fn instructions_changed_note(
  previous_run: StoreResult<Option<RunRecord>>,
  meta: &SessionMetadata,
  run_id: &str,
  snapshot: &PromptSnapshot,
) -> String {
  let change = instructions_change(previous_run, meta, run_id, snapshot);
  session_anchors::manager_instructions_changed_note(&change.changed, &change.removed)
}

/// The blocks that differ between the snapshot of the session's previous launched manager turn and `snapshot`. The
/// change names no block when that turn's lookup failed, or when its snapshot is missing, unreadable, or not the one
/// the held conversation recorded; the turn still launches and its note then names no block.
fn instructions_change(
  previous_run: StoreResult<Option<RunRecord>>,
  meta: &SessionMetadata,
  run_id: &str,
  snapshot: &PromptSnapshot,
) -> SnapshotChange {
  let previous = || -> anyhow::Result<Option<PromptSnapshot>> {
    let Some(run) = previous_run? else { return Ok(None) };
    let Some(path) = run.prompt_snapshot_ref else { return Ok(None) };
    let text =
      fs::read_to_string(&path).with_context(|| format!("reading prompt snapshot {path}"))?;
    let data: Value =
      serde_json::from_str(&text).with_context(|| format!("parsing prompt snapshot {path}"))?;
    Ok(Some(PromptSnapshot::from_json_dict(&data)?))
  };
  match previous() {
    Ok(Some(previous))
      if meta.native_prompt_hash.as_deref() == Some(previous.prompt_hash().as_str()) =>
    {
      prompts::snapshot_change(&previous, snapshot)
    }
    Ok(_) => SnapshotChange::default(),
    Err(error) => {
      tracing::warn!(
        target: "charliebot_tasks",
        session_id = %meta.id,
        run_id,
        error = %format!("{error:#}"),
        "previous_prompt_snapshot_unreadable"
      );
      SnapshotChange::default()
    }
  }
}

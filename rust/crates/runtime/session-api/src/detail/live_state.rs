//! The live state the bootstrap payload carries beside its messages: the session's usage (the header's usage row) and its
//! pending delayed triggers (the tray). Each field is the body its route answers with, and the route and the payload
//! call the same helper for it, so each field has one owner.
//!
//! The state changes without the message tail changing, so the payload memos read it per request and compare it by
//! value: a memo serves its body only while the state it was built with still holds.
//!
//! The payload's usage is null while reading it would take a whole long log: the server has just started and the
//! warm-up has not reached the session, or the session is one the warm-up skips. A page asks
//! `GET /api/sessions/{id}/usage` after every open, and that route reads the log.

use std::fs;
use std::sync::Arc;
use std::time::Instant;

use charliebot_agents::usage::SessionUsage;
use charliebot_core::timefmt::duration_millis;
use charliebot_services::FeatureContext;
use charliebot_store::Store;
use charliebot_store::metadata::{SessionMetadata, TaskProfile};
use charliebot_store::request_probe;
use charliebot_store::trigger_files::{PendingTrigger, TriggerStatus};
use charliebot_store::{StoreError, StoreResult};
use charliebot_triggers::triggers::list_unended_session_triggers_sync;
use serde_json::{Map, Value};

use crate::long_log_warmup::LONG_LOG_BYTES;
use crate::page_phases::PagePhases;
use crate::worker_transcript;

/// The payload key holding the session's usage: the `usage` field of `GET /api/sessions/{id}/usage`.
pub const USAGE_FIELD: &str = "usage";

/// The payload key holding the session's pending delayed triggers: the body of `GET /api/sessions/{id}/pending-triggers`.
pub const PENDING_TRIGGERS_FIELD: &str = "pending_triggers";

/// One payload's live state. It compares by value, so a memo that holds a payload knows whether that payload still
/// carries the state it reads now.
#[derive(Clone, PartialEq)]
pub struct LiveState {
  usage: Value,
  pending_triggers: Value,
}

impl LiveState {
  /// The live state of one payload, from the two bodies its routes answer with.
  #[cfg(test)]
  pub(crate) fn new(usage: Value, pending_triggers: Value) -> LiveState {
    LiveState { usage, pending_triggers }
  }

  /// Adds the two fields to a payload object.
  pub(crate) fn insert_into(&self, payload: &mut Map<String, Value>) {
    payload.insert(USAGE_FIELD.to_string(), self.usage.clone());
    payload.insert(PENDING_TRIGGERS_FIELD.to_string(), self.pending_triggers.clone());
  }
}

/// The live state of `meta` as the page reads it now. It reads the session's files synchronously, so a caller on an
/// async task runs it on a blocking thread.
pub fn live_state(
  usage_owner: &SessionUsage,
  features: &FeatureContext,
  meta: &SessionMetadata,
) -> StoreResult<LiveState> {
  let usage = if usage_needs_long_read(usage_owner, &features.store, meta, LONG_LOG_BYTES) {
    Value::Null
  } else {
    session_usage(usage_owner, &features.store, meta)?.0
  };
  let triggers = request_probe::timed(
    |p| &mut p.live_triggers,
    || list_unended_session_triggers_sync(features, &meta.id),
  )
  .map_err(|error| StoreError::new(format!("{error:#}")))?;
  Ok(LiveState {
    usage,
    pending_triggers: pending_triggers_value(pending_sorted(triggers)).map_err(json_error)?,
  })
}

/// Whether the session's usage is not yet folded and its live log holds `min_bytes` or more. A worker's usage comes from its transcript,
/// which the payload reads anyway.
pub(super) fn usage_needs_long_read(
  owner: &SessionUsage,
  store: &Store,
  meta: &SessionMetadata,
  min_bytes: u64,
) -> bool {
  meta.profile != TaskProfile::Worker
    && !owner.has_kept_fold(&meta.id)
    && fs::metadata(store.chat_events_path(&meta.id)).is_ok_and(|log| log.len() >= min_bytes)
}

/// [`live_state`] with its lap and the laps of its parts recorded in `phases`.
pub fn live_state_timed(
  usage_owner: &SessionUsage,
  features: &FeatureContext,
  meta: &SessionMetadata,
  phases: &mut PagePhases,
) -> StoreResult<LiveState> {
  let started = Instant::now();
  let (live, probe) = request_probe::collect(|| live_state(usage_owner, features, meta));
  PagePhases::record(&mut phases.live_state_ms, started);
  phases.live_transcript_ms = probe.live_transcript.map(duration_millis);
  phases.live_usage_fold_ms = probe.live_usage_fold.map(duration_millis);
  phases.live_usage_resolver_ms = probe.live_usage_resolver.map(duration_millis);
  phases.live_usage_window_ms = probe.live_usage_window.map(duration_millis);
  phases.live_triggers_ms = probe.live_triggers.map(duration_millis);
  live
}

/// The session's usage, and the active run a worker's transcript names (`None` for every other session). The body of
/// `GET /api/sessions/{id}/usage` carries both.
pub fn session_usage(
  owner: &SessionUsage,
  store: &Store,
  meta: &SessionMetadata,
) -> StoreResult<(Value, Option<String>)> {
  if meta.profile == TaskProfile::Worker {
    let transcript = request_probe::timed(
      |p| &mut p.live_transcript,
      || worker_transcript::load_worker_transcript(store, &meta.id),
    )?;
    let events = transcript.events.iter().map(Arc::as_ref).collect::<Vec<_>>();
    let usage = owner.resolve_events_usage(&meta.id, meta, &events)?;
    return Ok((usage, transcript.active_run_id.clone()));
  }
  Ok((owner.resolve_session_usage(&meta.id, meta)?, None))
}

/// The pending triggers of one session, `fire_at` ascending. Fired and cancelled records stay out: the transcript shows
/// fired triggers, and the cancel route owns removal.
pub fn pending_sorted(triggers: Vec<PendingTrigger>) -> Vec<PendingTrigger> {
  let mut pending: Vec<PendingTrigger> =
    triggers.into_iter().filter(|trigger| trigger.status == TriggerStatus::Pending).collect();
  // A stable sort keeps `list_triggers`' creation order among equal deadlines.
  pending.sort_by_key(|trigger| trigger.fire_at);
  pending
}

/// The body of `GET /api/sessions/{id}/pending-triggers` for the sorted pending triggers.
pub fn pending_triggers_value(pending: Vec<PendingTrigger>) -> Result<Value, serde_json::Error> {
  let values = pending.iter().map(serde_json::to_value).collect::<Result<Vec<Value>, _>>()?;
  Ok(Value::Array(values))
}

fn json_error(error: serde_json::Error) -> StoreError {
  StoreError::new(error.to_string())
}

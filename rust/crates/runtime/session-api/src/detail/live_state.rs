//! The live state the bootstrap payload carries beside its messages: the session's usage (the header's usage row), its
//! pending delayed triggers (the tray) and the external-usage snapshot (the usage strip). Each field is the body its
//! route answers with, and the route and the payload call the same helper for it, so each field has one owner.
//!
//! The state changes without the message tail changing, so the payload memos read it per request and compare it by
//! value: a memo serves its body only while the state it was built with still holds.

use std::sync::Arc;

use charliebot_registry::FeatureContext;
use charliebot_store::Store;
use charliebot_store::metadata::{SessionMetadata, TaskProfile, UtcDateTime};
use charliebot_store::trigger_files::{PendingTrigger, TriggerStatus};
use charliebot_store::{StoreError, StoreResult};
use charliebot_triggers::triggers::TriggerManager;
use charliebot_usage::{ExtUsageSnapshot, SessionUsage};
use serde_json::{Map, Value};

use crate::worker_transcript;

/// The payload key holding the session's usage: the `usage` field of `GET /api/sessions/{id}/usage`.
pub const USAGE_FIELD: &str = "usage";

/// The payload key holding the session's pending delayed triggers: the body of `GET /api/sessions/{id}/pending-triggers`.
pub const PENDING_TRIGGERS_FIELD: &str = "pending_triggers";

/// The payload key holding the external-usage snapshot: the body of `GET /api/ext-usage`.
pub const EXT_USAGE_FIELD: &str = "ext_usage";

/// One payload's live state. It compares by value, so a memo that holds a payload knows whether that payload still
/// carries the state it reads now.
#[derive(Clone, PartialEq)]
pub struct LiveState {
  usage: Value,
  pending_triggers: Value,
  ext_usage: Value,
}

impl LiveState {
  /// The live state of one payload, from the three bodies its routes answer with.
  #[cfg(test)]
  pub(crate) fn new(usage: Value, pending_triggers: Value, ext_usage: Value) -> LiveState {
    LiveState { usage, pending_triggers, ext_usage }
  }

  /// Adds the three fields to a payload object.
  pub(crate) fn insert_into(&self, payload: &mut Map<String, Value>) {
    payload.insert(USAGE_FIELD.to_string(), self.usage.clone());
    payload.insert(PENDING_TRIGGERS_FIELD.to_string(), self.pending_triggers.clone());
    payload.insert(EXT_USAGE_FIELD.to_string(), self.ext_usage.clone());
  }
}

/// The live state of `meta` as the page reads it now.
pub fn live_state(features: &FeatureContext, meta: &SessionMetadata) -> StoreResult<LiveState> {
  let usage_owner = features.startup.require::<SessionUsage>().map_err(startup_error)?;
  let manager = features.startup.require::<Arc<TriggerManager>>().map_err(startup_error)?;
  let ext_usage = features.startup.require::<Arc<dyn ExtUsageSnapshot>>().map_err(startup_error)?;
  let (usage, _active_run_id) = session_usage(&usage_owner, &features.store, meta)?;
  let triggers = manager.list_triggers_sync(&meta.id).map_err(|error| StoreError::new(format!("{error:#}")))?;
  Ok(LiveState {
    usage,
    pending_triggers: pending_triggers_value(pending_sorted(triggers)).map_err(json_error)?,
    ext_usage: ext_usage_body(&**ext_usage, UtcDateTime::now())?,
  })
}

/// The session's usage, and the active run a worker's transcript names (`None` for every other session). The body of
/// `GET /api/sessions/{id}/usage` carries both.
pub fn session_usage(
  owner: &SessionUsage,
  store: &Store,
  meta: &SessionMetadata,
) -> StoreResult<(Value, Option<String>)> {
  if meta.profile == TaskProfile::Worker {
    let transcript = worker_transcript::load_worker_transcript(store, &meta.id)?;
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

/// The body of `GET /api/ext-usage` at `now`, read through the snapshot the usage feature registered.
pub fn ext_usage_body(snapshot: &dyn ExtUsageSnapshot, now: UtcDateTime) -> StoreResult<Value> {
  snapshot.body(now).map_err(|error| StoreError::new(format!("{error:#}")))
}

fn startup_error(error: impl std::fmt::Display) -> StoreError {
  StoreError::new(error.to_string())
}

fn json_error(error: serde_json::Error) -> StoreError {
  StoreError::new(error.to_string())
}

//! The locked part of a web reply: the history check that decides whether it posts, and the append
//! that posts it.
//!
//! The history check runs under the store's control lock and reads only the history since the
//! snapshot's version, so the check never scans the whole history under the lock. When that history
//! cannot be read as an appended suffix, the check returns `Unreadable`: the caller searches the
//! whole history for a stored reply off the lock, and refuses the reply when none exists, because
//! the history it changed cannot be judged.

use axum::http::StatusCode;
use serde_json::{Value, json};

use charliebot_core::event_types::{self, RUN_ID, WEB_REPLY};
use charliebot_services::FeatureContext;
use charliebot_store::history_lookup::ChatHistoryVersion;
use charliebot_store::{control_events, live_append, reply_order};

use crate::history_relevance;
use crate::post_timing::PostTiming;
use crate::reply_history::{self, PostSnapshot, SuffixReplay};
use crate::reply_shared::WebReplyError;

/// What the locked part of a web reply decided.
pub(super) enum LockedOutcome {
  /// A stored reply answers the request, and the caller receives it.
  Replayed(Value),
  /// The reply was appended to the history.
  Posted,
  /// The history since the snapshot cannot be read as an appended suffix, so the caller searches
  /// the whole history.
  Unreadable,
}

/// The refusal of a reply whose history changed since its snapshot, when no stored reply answers
/// the request.
pub(super) fn changed_history() -> WebReplyError {
  WebReplyError::refused(
    StatusCode::CONFLICT,
    "Session history changed while checking the reply; retry the reply",
  )
}

/// Check the history under the control lock and, when no event that can alter the reply's judgment
/// landed since `snapshot`, append `event`. `text` is the reply's content, which a stored reply of
/// the same request must match.
pub(super) async fn check_and_append(
  features: &FeatureContext,
  session_id: &str,
  text: &str,
  request_id: Option<&str>,
  event: Value,
  snapshot: &PostSnapshot,
  timing: &mut PostTiming,
) -> Result<LockedOutcome, WebReplyError> {
  let guard = features.store.control_lock_with_facts(&[session_id]).await?;
  timing.lap("lock");
  let Some(checked_version) =
    reply_history::unchanged_since(&features.store, session_id, &snapshot.version, request_id)?
  else {
    let outcome = locked_replay(features, session_id, text, request_id, &snapshot.version)?;
    guard.release().await?;
    return Ok(outcome);
  };
  let current_run = reply_order::running_manager_run(&features.store, session_id)?;
  if current_run != snapshot.running_run {
    return Err(WebReplyError::refused(
      StatusCode::CONFLICT,
      "The running turn changed while checking the reply; retry the reply",
    ));
  }
  let live_epoch = features.store.live_aggregator_epoch(session_id);
  let appended = features.store.append_chat_event_if_history_unchanged_locked(
    &guard,
    session_id,
    event,
    &checked_version,
    history_relevance::relevance(session_id, request_id),
  )?;
  let Some(appended) = appended else {
    let outcome = locked_replay(features, session_id, text, request_id, &checked_version)?;
    guard.release().await?;
    return Ok(outcome);
  };
  timing.lap("append");
  guard.release().await?;
  live_append::announce_without_cold_build(&features.store, session_id, &appended, live_epoch)
    .await?;
  Ok(LockedOutcome::Posted)
}

/// The stored reply of this request in the history since `version`. Without a request id, nothing
/// can replay.
fn locked_replay(
  features: &FeatureContext,
  session_id: &str,
  text: &str,
  request_id: Option<&str>,
  version: &ChatHistoryVersion,
) -> Result<LockedOutcome, WebReplyError> {
  let Some(request_id) = request_id else { return Err(changed_history()) };
  match reply_history::replay_after_snapshot(
    &features.store,
    session_id,
    text,
    request_id,
    version,
  )? {
    SuffixReplay::Replayed(existing) => Ok(LockedOutcome::Replayed(existing)),
    SuffixReplay::Absent => Err(changed_history()),
    SuffixReplay::Unreadable => Ok(LockedOutcome::Unreadable),
  }
}

/// The stored reply of this request in the whole history, read off the control lock. When none
/// exists, the reply is refused: a change that the locked check could not read may be relevant, and
/// the reply was checked before it.
pub(super) async fn unreadable_replay(
  features: &FeatureContext,
  session_id: &str,
  text: &str,
  request_id: Option<&str>,
) -> Result<Value, WebReplyError> {
  let Some(request_id) = request_id else { return Err(changed_history()) };
  reply_history::replay(features, session_id, text, request_id).await?.ok_or_else(changed_history)
}

/// The reply event that `check_and_append` appends: the content, the character count, and the
/// optional fields.
pub(super) fn reply_event(
  session_id: &str,
  text: &str,
  chars: usize,
  keep_language: Option<&str>,
  findings: &[String],
  request_id: Option<&str>,
  run_id: Option<&str>,
) -> Value {
  let mut web_reply = json!({"chars": chars});
  if let Some(reason) = keep_language {
    web_reply["keep_language"] = json!(reason);
  }
  if !findings.is_empty() {
    web_reply["findings"] = json!(findings);
  }
  let mut event = json!({"type": WEB_REPLY, "content": text, WEB_REPLY: web_reply});
  if let Some(request_id) = request_id {
    event["id"] = json!(control_events::stable_request_event_id(session_id, request_id));
    event[event_types::REQUEST_ID] = json!(request_id);
  }
  if let Some(run_id) = run_id {
    event[RUN_ID] = json!(run_id);
  }
  event
}

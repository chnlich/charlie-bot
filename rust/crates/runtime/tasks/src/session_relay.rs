//! The session-message relay's request model and sender rules, behind `charliebot session send`.
//!
//! The sender is the caller's session: the one its run token binds, or the one its caller-session header names. The body
//! never names a sender. A message sent `no_wake` is queued through `dispatch::deferred_delivery` and starts no turn. A
//! message from a running manager reopens an archived manager below it (`dispatch::archived_relay`); a `no_wake` message
//! reopens nothing.
//!
//! The log line of a message names the milliseconds of each step (`charliebot_core::step_laps`). The step `lock` is the
//! wait for the control lock that every session shares, with the source position that held the lock when the wait began.

use std::sync::Arc;
use std::time::Instant;

use charliebot_core::event_types;
use charliebot_core::step_laps::{lap, time_steps};
use charliebot_store::StoreResult;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::detached_run::run_to_end;
use crate::dispatch::{Dispatcher, deferred_delivery};
use crate::session_archive::{self, point};

/// The session-message request's field naming the task that receives the message.
pub const SESSION_MESSAGE_TARGET_SESSION_ID_FIELD: &str = "target_session_id";

/// The session-message request's optional field that sends the message without waking the target.
pub const SESSION_MESSAGE_NO_WAKE_FIELD: &str = event_types::NO_WAKE;

/// The detail of a session message whose request names no caller: neither a run token nor a caller-session header.
pub const NO_CALLER_SESSION_DETAIL: &str = "the session message names no caller: the request has neither a run token nor a caller-session header";

/// The body of a session-message request. `no_wake` sends the message without waking the target.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionMessageRequest {
  pub target_session_id: String,
  pub content: String,
  #[serde(default)]
  pub no_wake: bool,
}

/// Admit a `--no-wake` session message from `sender_id`: stored for the target's next turn, with no turn started.
pub async fn queue_no_wake(
  dispatch: &Dispatcher,
  request: &SessionMessageRequest,
  sender_id: &str,
  mut fields: Value,
) -> StoreResult<Value> {
  let (target, content) = (&request.target_session_id, &request.content);
  deferred_delivery::mark_deferred(&mut fields)?;
  let admit_started = Instant::now();
  let (admitted, admit_steps) =
    time_steps(dispatch.admit_session_message(target, content, sender_id, fields)).await;
  admitted?;
  tracing::info!(
    target: "charliebot_tasks",
    session = %sender_id,
    target_session = %target,
    content_chars = content.chars().count(),
    admit_ms = elapsed_ms(admit_started),
    %admit_steps,
    "session_message_queued_no_wake"
  );
  Ok(json!({ "status": "queued" }))
}

/// Store a session message from `sender_id` and, unless it is `no_wake`, dispatch it to the target. The work runs to its
/// end whatever the sender's request does, so a stored message is always dispatched once, and a retry replays it.
pub async fn deliver(
  dispatch: Arc<Dispatcher>,
  request: SessionMessageRequest,
  sender_id: String,
  target_name: String,
  fields: Value,
) -> StoreResult<Value> {
  run_to_end(async move {
    let request_id = fields[event_types::REQUEST_ID].as_str().map(str::to_string);
    if request.no_wake {
      let answer = queue_no_wake(&dispatch, &request, &sender_id, fields).await?;
      dispatch
        .record_message_sent(
          &sender_id,
          &request.target_session_id,
          &target_name,
          &request.content,
          request_id.as_deref(),
        )
        .await?;
      return Ok(answer);
    }
    let target = &request.target_session_id;
    let admit_started = Instant::now();
    let (admitted, admit_steps) =
      time_steps(dispatch.admit_session_message(target, &request.content, &sender_id, fields))
        .await;
    admitted?;
    let admit_ms = elapsed_ms(admit_started);
    dispatch
      .record_message_sent(
        &sender_id,
        &request.target_session_id,
        &target_name,
        &request.content,
        request_id.as_deref(),
      )
      .await?;
    session_archive::checkpoint(point::SESSION_MESSAGE_ADMITTED, target).await;
    let dispatch_started = Instant::now();
    let (dispatched, dispatch_steps) = time_steps(async {
      let dispatched = dispatch.dispatch_pending(target).await;
      lap("remaining");
      dispatched
    })
    .await;
    dispatched?;
    tracing::info!(
      target: "charliebot_tasks",
      session = %sender_id,
      target_session = %target,
      content_chars = request.content.chars().count(),
      admit_ms,
      %admit_steps,
      dispatch_ms = elapsed_ms(dispatch_started),
      %dispatch_steps,
      "session_message_dispatched"
    );
    Ok(json!({ "status": "accepted" }))
  })
  .await
}

/// Whole milliseconds since `started`, for the relay's timing fields.
fn elapsed_ms(started: Instant) -> u64 {
  started.elapsed().as_millis() as u64
}

#[cfg(test)]
#[path = "session_relay_tests.rs"]
mod tests;

//! A chat send's admission and dispatch, and how long its answer waits for them.
//!
//! The answer waits for the admission, which stores the message, and only briefly for the dispatch: a dispatch queues on
//! the control lock behind every agent's writes. A dispatch that fails after the answer writes its error into the
//! session's chat.

use std::sync::Arc;
use std::time::{Duration, Instant};

use charliebot_core::event_types;
use charliebot_core::step_laps::{lap, time_steps};
use charliebot_store::compact::CompactValue;
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::{ChatEvent, Store, StoreError, StoreResult};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::detached_run;
use crate::dispatch::Dispatcher;

/// How long the answer waits for the dispatch of the stored message, counted from the start of its admission.
const DISPATCH_ANSWER_WAIT: Duration = Duration::from_secs(1);

/// The dispatch decision of a send answered while its dispatch was still running.
pub(crate) fn still_dispatching() -> Value {
  json!({"launch": false, "reason": "dispatch is still running"})
}

/// Whether `error` refuses the dispatch for a reason that sending again cannot change.
pub(crate) fn is_refusal(error: &StoreError) -> bool {
  matches!(
    error,
    StoreError::Conflict(_)
      | StoreError::Forbidden(_)
      | StoreError::Invalid(_)
      | StoreError::NotFound(_)
  )
}

/// Put the error of a dispatch that failed after its send was answered into the session's chat.
async fn record_unanswered_failure(
  store: &Store,
  session_id: &str,
  error: &StoreError,
) -> StoreResult<()> {
  let epoch = store.prime_aggregator(session_id).await?;
  let guard = store.control_lock().await;
  let event = store.append_chat_event_locked(
    &guard,
    session_id,
    json!({
      "id": Uuid::new_v4().to_string(),
      "type": event_types::ERROR,
      "source": "send_dispatch",
      "content": error.to_string(),
      "timestamp": UtcDateTime::now().to_isoformat_text(),
    }),
  )?;
  guard.release().await?;
  store.announce_appended_event(session_id, &event, epoch).await
}

/// Store the message and dispatch it, both to their end also when the caller leaves. The second value is the dispatch
/// decision, or `None` when the dispatch is still running at the deadline.
pub(crate) async fn admit_and_dispatch(
  dispatcher: Arc<Dispatcher>,
  session_id: String,
  request_id: String,
  content: String,
  event_type: &'static str,
  actor: &'static str,
  fields: Value,
) -> StoreResult<(ChatEvent, Option<StoreResult<Value>>)> {
  let admit = {
    let dispatcher = Arc::clone(&dispatcher);
    let session_id = session_id.clone();
    async move {
      let started = Instant::now();
      let (admitted, admit_steps) =
        time_steps(dispatcher.admit_input(&session_id, event_type, &content, actor, fields)).await;
      Ok::<_, StoreError>((
        admitted?,
        started.elapsed().as_millis() as u64,
        admit_steps.to_string(),
      ))
    }
  };
  let unanswered = {
    let dispatcher = Arc::clone(&dispatcher);
    let session_id = session_id.clone();
    move |decision: StoreResult<Value>| async move {
      let Err(error) = decision else { return };
      if let Err(record_error) =
        record_unanswered_failure(dispatcher.store(), &session_id, &error).await
      {
        tracing::error!(
          target: "charliebot_tasks",
          session = %session_id,
          error = %error,
          record_error = %record_error,
          "send_message_dispatch_failure_unrecorded"
        );
      }
      // Before the early answer the browser sent such a message again until a dispatch took it.
      if !is_refusal(&error) {
        dispatcher.retry_parent_wake(&session_id, &session_id, "send_message");
      }
    }
  };
  let dispatch = move |(admitted, admit_ms, admit_steps): (ChatEvent, u64, String)| async move {
    let started = Instant::now();
    let (decision, dispatch_steps) = time_steps(async {
      let decision = dispatcher.dispatch_pending(&session_id).await;
      lap("remaining");
      decision
    })
    .await;
    tracing::info!(
      target: "charliebot_tasks",
      session = %session_id,
      admit_ms,
      %admit_steps,
      dispatch_ms = started.elapsed().as_millis() as u64,
      %dispatch_steps,
      "chat_message_dispatched"
    );
    if let Err(error) = &decision {
      tracing::warn!(
        target: "charliebot_tasks",
        session = %session_id,
        request_id = %request_id,
        input_event_id = %admitted.get("id").and_then(CompactValue::as_str).expect("admitted input event has an id"),
        error = %error,
        "send_message_dispatch_failed"
      );
    }
    decision
  };
  let ((admitted, ..), dispatched) =
    detached_run::run_to_end_awaiting_first(admit, dispatch, unanswered, DISPATCH_ANSWER_WAIT)
      .await?;
  Ok((admitted, dispatched))
}

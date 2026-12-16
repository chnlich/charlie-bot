//! Recording a web reply: the round records, the history snapshot, the append under the control lock, the announce, and
//! the receipt that answers the caller. The reply's checks, its records and its For-you readback are in `reply.rs`.
//!
//! The post runs as its own task. A caller that disconnects leaves the task running, and the caller waits at most
//! `WEB_REPLY_SERVER_LIMIT`.

use std::sync::Arc;

use axum::http::StatusCode;

use charliebot_core::event_types::{self, RUN_ID, WEB_REPLY};
use charliebot_core::reply::{OVER_BUDGET_FIELD, is_over_budget};
use charliebot_core::str_methods;
use charliebot_services::FeatureContext;
use charliebot_store::{live_append, reply_order};
use serde_json::{Value, json};

use crate::history_relevance;
use crate::post_timing::PostTiming;
use crate::reply::{
  file_link_scan_context, language_check_holds, record_reply_check, refuse_dead_links, reply_sha256,
  require_manager_session, visible_reply_chars,
};
use crate::reply_bound::run_bounded;
use crate::reply_history;
use crate::reply_holds;
use crate::reply_rounds::{self, Round};
use crate::reply_shared::WebReplyError;
use crate::taste_delivery::unchecked_taste_reason;

#[cfg(test)]
pub async fn post_web_reply(
  features: &Arc<FeatureContext>,
  session_id: &str,
  text: &str,
  keep_language: Option<&str>,
) -> Result<Value, WebReplyError> {
  post_web_reply_with_identity(features, session_id, text, keep_language, None, None).await
}

/// Record a web reply for one caller request. The post runs as a task of its own, so it stores the reply even when the
/// caller has disconnected. The caller waits at most `WEB_REPLY_SERVER_LIMIT`; past it, the caller gets a timeout
/// error, and a retry of the same reply returns the stored receipt.
pub async fn post_web_reply_with_identity(
  features: &Arc<FeatureContext>,
  session_id: &str,
  text: &str,
  keep_language: Option<&str>,
  request_id: Option<&str>,
  run_id: Option<&str>,
) -> Result<Value, WebReplyError> {
  let features = Arc::clone(features);
  let session_id = session_id.to_string();
  let text = text.to_string();
  let keep_language = keep_language.map(str::to_string);
  let request_id = request_id.map(str::to_string);
  let run_id = run_id.map(str::to_string);
  run_bounded(async move {
    let mut timing = PostTiming::start(&session_id);
    let result = post_phases(
      &features,
      &session_id,
      &text,
      keep_language.as_deref(),
      request_id.as_deref(),
      run_id.as_deref(),
      &mut timing,
    )
    .await;
    timing.finish(&result);
    result
  })
  .await
}

async fn post_phases(
  features: &FeatureContext,
  session_id: &str,
  text: &str,
  keep_language: Option<&str>,
  request_id: Option<&str>,
  run_id: Option<&str>,
  timing: &mut PostTiming,
) -> Result<Value, WebReplyError> {
  require_manager_session(features, session_id).await?;
  if str_methods::strip(text).is_empty() {
    return Err(WebReplyError::refused(StatusCode::UNPROCESSABLE_ENTITY, "Reply text is empty"));
  }
  let file_scan_context = file_link_scan_context(features, session_id)?;
  refuse_dead_links([text], &file_scan_context)?;
  let config = features.config.get().map_err(|error| WebReplyError::Failed(error.into()))?;
  if let Some(reason) = unchecked_taste_reason(features, &config.charliebot_home, session_id, text)? {
    let reason = format!("{}{reason}", reply_holds::BOUNDARY_REFUSAL);
    tracing::info!(session = %session_id, reason = %reason, "web_reply_taste_refused");
    return Err(WebReplyError::refused(StatusCode::UNPROCESSABLE_ENTITY, reason));
  }
  let mut wording = reply_holds::wording_of(features, text)?;
  let digest = reply_sha256(text);
  let records = reply_rounds::check_records(features, session_id, &digest, run_id).await?;
  timing.lap("rounds");
  let counts_post = matches!(reply_rounds::round_of(&records), Round::Post { .. });
  if keep_language.is_some_and(|reason| str_methods::strip(reason).is_empty()) {
    return Err(WebReplyError::refused(StatusCode::UNPROCESSABLE_ENTITY, "Keep-language reason is empty"));
  }
  let chars = visible_reply_chars(text)?;
  let snapshot = reply_history::post_snapshot(features, session_id, text, request_id).await?;
  timing.lap("snapshot");
  if let Some(existing) = snapshot.replay.as_ref() {
    timing.replayed();
    return Ok(web_reply_receipt(existing));
  }
  if keep_language.is_none() && language_check_holds(snapshot.received_user_texts.as_deref(), text)? {
    wording.push(reply_holds::LANGUAGE_FINDING.to_string());
  }
  let findings = if counts_post || wording.is_empty() {
    reply_holds::union(reply_rounds::recorded_findings(&records), wording)
  } else {
    record_reply_check(features, session_id, text, reply_holds::HELD_BACKEND, &wording, None, run_id).await?;
    tracing::info!(session = %session_id, chars, "web_reply_held");
    return Err(reply_holds::hold_refusal(&wording));
  };
  {
    let _guard = features.store.control_lock().await;
    timing.lap("lock");
    let Some(checked_version) =
      reply_history::unchanged_since(&features.store, session_id, &snapshot.version, request_id)?
    else {
      if let Some(request_id) = request_id
        && let Some(existing) =
          reply_history::replay_after_snapshot(&features.store, session_id, text, request_id, &snapshot.version)?
      {
        timing.replayed();
        return Ok(web_reply_receipt(&existing));
      }
      return Err(WebReplyError::refused(
        StatusCode::CONFLICT,
        "Session history changed while checking the reply; retry the reply",
      ));
    };
    let current_run = reply_order::running_manager_run(&features.store, session_id)?;
    if current_run != snapshot.running_run {
      return Err(WebReplyError::refused(
        StatusCode::CONFLICT,
        "The running turn changed while checking the reply; retry the reply",
      ));
    }
    let mut web_reply = json!({"chars": chars});
    if let Some(reason) = keep_language {
      web_reply["keep_language"] = json!(reason);
    }
    if !findings.is_empty() {
      web_reply["findings"] = json!(findings);
    }
    let mut event = json!({"type": WEB_REPLY, "content": text, WEB_REPLY: web_reply});
    if let Some(request_id) = request_id {
      event["id"] = json!(charliebot_store::control_events::stable_request_event_id(session_id, request_id));
      event[event_types::REQUEST_ID] = json!(request_id);
    }
    if let Some(run_id) = run_id {
      event[RUN_ID] = json!(run_id);
    }
    if live_append::append_and_announce_if_history_unchanged(
      &features.store,
      session_id,
      event,
      &checked_version,
      history_relevance::relevance(session_id, request_id),
    )
    .await?
    .is_none()
    {
      if let Some(request_id) = request_id
        && let Some(existing) =
          reply_history::replay_after_snapshot(&features.store, session_id, text, request_id, &checked_version)?
      {
        timing.replayed();
        return Ok(web_reply_receipt(&existing));
      }
      return Err(WebReplyError::refused(
        StatusCode::CONFLICT,
        "Session history changed while checking the reply; retry the reply",
      ));
    }
  }
  timing.lap("append");
  features.store.mark_unread(session_id).await?;
  timing.lap("mark_unread");
  let over_budget = is_over_budget(chars);
  tracing::info!(session = %session_id, chars, over_budget, "web_reply_posted");
  let mut receipt = json!({"posted": true, "chars": chars, (OVER_BUDGET_FIELD): over_budget});
  if !findings.is_empty() {
    receipt["remaining_findings"] = json!(findings);
  }
  Ok(receipt)
}

fn web_reply_receipt(event: &Value) -> Value {
  let reply = event.get(WEB_REPLY).expect("a stored web reply contains its payload");
  let chars = reply.get("chars").and_then(Value::as_u64).expect("a stored web reply contains its character count");
  let mut receipt = json!({
    "posted": true,
    "chars": chars,
    (OVER_BUDGET_FIELD): is_over_budget(chars as usize),
  });
  if let Some(findings) = reply.get("findings") {
    receipt["remaining_findings"] = findings.clone();
  }
  receipt
}

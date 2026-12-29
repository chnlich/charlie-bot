//! Recording a web reply: the round records, the history snapshot, the append under the control lock, the announce, and
//! the receipt that answers the caller. The reply's checks, its records and its For-you readback are in `reply.rs`.
//!
//! The post runs as its own task. A caller that disconnects leaves the task running, and the caller waits at most
//! `WEB_REPLY_SERVER_LIMIT`.

use std::sync::Arc;

use axum::http::StatusCode;

use charliebot_core::event_types::{self, WEB_REPLY};
use charliebot_core::reply::{OVER_BUDGET_FIELD, is_over_budget};
use charliebot_core::str_methods;
use charliebot_services::FeatureContext;
use charliebot_store::metadata::SessionMetadata;
use serde_json::{Value, json};

use crate::post_timing::PostTiming;
use crate::reach::{self, DIGEST_FIELD};
use crate::reply::{
  file_link_scan_context, language_check_holds, load_events, record_reply_check, refuse_dead_links,
  reply_sha256, require_manager_session, visible_reply_chars,
};
use crate::reply_bound::run_bounded;
use crate::reply_history;
use crate::reply_holds;
use crate::reply_locked::{self, LockedOutcome};
use crate::reply_rounds::{self, Round};
use crate::reply_shared::WebReplyError;
use crate::taste_delivery::{broken_page_reason, unchecked_taste_reason};

#[cfg(test)]
pub async fn post_web_reply(
  features: &Arc<FeatureContext>,
  session_id: &str,
  text: &str,
  keep_language: Option<&str>,
) -> Result<Value, WebReplyError> {
  post_web_reply_with_identity(features, session_id, text, keep_language, None, None).await
}

#[cfg(test)]
pub async fn post_web_reply_with_identity(
  features: &Arc<FeatureContext>,
  session_id: &str,
  text: &str,
  keep_language: Option<&str>,
  request_id: Option<&str>,
  run_id: Option<&str>,
) -> Result<Value, WebReplyError> {
  post_web_reply_request(features, session_id, text, keep_language, request_id, run_id, false).await
}

/// Record a web reply for one caller request. The post runs as a task of its own, so it stores the reply even when the
/// caller has disconnected. The caller waits at most `WEB_REPLY_SERVER_LIMIT`; past it, the caller gets a timeout
/// error, and a retry of the same reply returns the stored receipt. `for_digest` carries the reach read's answer; the
/// server stores the reply for the digest only while its records still allow the judgement.
pub async fn post_web_reply_request(
  features: &Arc<FeatureContext>,
  session_id: &str,
  text: &str,
  keep_language: Option<&str>,
  request_id: Option<&str>,
  run_id: Option<&str>,
  for_digest: bool,
) -> Result<Value, WebReplyError> {
  let features = Arc::clone(features);
  let session_id = session_id.to_string();
  let text = text.to_string();
  let keep_language = keep_language.map(str::to_string);
  let request_id = request_id.map(str::to_string);
  let run_id = run_id.map(str::to_string);
  run_bounded(async move {
    let mut timing = PostTiming::start(&session_id);
    let caller = Caller {
      keep_language: keep_language.as_deref(),
      request_id: request_id.as_deref(),
      run_id: run_id.as_deref(),
      for_digest,
    };
    let result = post_phases(&features, &session_id, &text, caller, &mut timing).await;
    timing.finish(&result);
    result
  })
  .await
}

/// What the caller of one reply post sent beside the session and the text.
struct Caller<'a> {
  keep_language: Option<&'a str>,
  request_id: Option<&'a str>,
  run_id: Option<&'a str>,
  for_digest: bool,
}

async fn post_phases(
  features: &FeatureContext,
  session_id: &str,
  text: &str,
  caller: Caller<'_>,
  timing: &mut PostTiming,
) -> Result<Value, WebReplyError> {
  let Caller { keep_language, request_id, run_id, for_digest } = caller;
  let meta = require_manager_session(features, session_id).await?;
  if str_methods::strip(text).is_empty() {
    return Err(WebReplyError::refused(StatusCode::UNPROCESSABLE_ENTITY, "Reply text is empty"));
  }
  let file_scan_context = file_link_scan_context(features, session_id)?;
  refuse_dead_links([text], &file_scan_context)?;
  let config = features.config.get().map_err(|error| WebReplyError::Failed(error.into()))?;
  if let Some(reason) = unchecked_taste_reason(features, &config.charliebot_home, session_id, text)?
  {
    let reason = format!("{}{reason}", reply_holds::BOUNDARY_REFUSAL);
    tracing::info!(session = %session_id, reason = %reason, "web_reply_taste_refused");
    return Err(WebReplyError::refused(StatusCode::UNPROCESSABLE_ENTITY, reason));
  }
  if let Some(reason) = broken_page_reason(features, text).await? {
    let reason = format!("{}{reason}", reply_holds::BOUNDARY_REFUSAL);
    tracing::info!(session = %session_id, reason = %reason, "web_reply_page_refused");
    return Err(WebReplyError::refused(StatusCode::UNPROCESSABLE_ENTITY, reason));
  }
  let mut wording = reply_holds::wording_of(features, text)?;
  let digest = reply_sha256(text);
  let records = reply_rounds::check_records(features, session_id, &digest, run_id).await?;
  timing.lap("rounds");
  let counts_post = matches!(reply_rounds::round_of(&records), Round::Post { .. });
  if keep_language.is_some_and(|reason| str_methods::strip(reason).is_empty()) {
    return Err(WebReplyError::refused(
      StatusCode::UNPROCESSABLE_ENTITY,
      "Keep-language reason is empty",
    ));
  }
  let chars = visible_reply_chars(text)?;
  let snapshot = reply_history::post_snapshot(features, session_id, text, request_id).await?;
  timing.lap("snapshot");
  if let Some(existing) = snapshot.replay.as_ref() {
    timing.replayed();
    return Ok(web_reply_receipt(existing));
  }
  if keep_language.is_none() && language_check_holds(snapshot.received_user_texts.as_deref(), text)?
  {
    wording.push(reply_holds::LANGUAGE_FINDING.to_string());
  }
  let findings = if counts_post || wording.is_empty() {
    reply_holds::union(reply_rounds::recorded_findings(&records), wording)
  } else {
    record_reply_check(features, session_id, text, &wording, run_id).await?;
    tracing::info!(session = %session_id, chars, "web_reply_held");
    return Err(reply_holds::hold_refusal(&wording));
  };
  // Checked after the snapshot, so a message or status that lands later refuses the append.
  let for_digest = for_digest
    && reach::applies(features, session_id).unwrap_or_else(|error| {
      tracing::warn!(session = %session_id, error = %error, "web_reply_reach_check_failed");
      false
    });
  timing.lap("reach");
  let mut event = reply_locked::reply_event(
    session_id,
    text,
    chars,
    keep_language,
    &findings,
    request_id,
    run_id,
  );
  if for_digest {
    event[WEB_REPLY][DIGEST_FIELD] = json!(true);
  }
  match reply_locked::check_and_append(
    features, session_id, text, request_id, event, &snapshot, timing,
  )
  .await?
  {
    LockedOutcome::Replayed(existing) => {
      timing.replayed();
      Ok(web_reply_receipt(&existing))
    }
    LockedOutcome::Posted => posted(features, &meta, chars, &findings, for_digest, timing).await,
    LockedOutcome::Unreadable => {
      let existing =
        reply_locked::unreadable_replay(features, session_id, text, request_id).await?;
      timing.replayed();
      Ok(web_reply_receipt(&existing))
    }
  }
}

/// Whether the reply answers the switch's chat check: the session has its status checks off and holds a message whose
/// `request_id` is the check's for this session. Nobody is to read that reply.
async fn answers_switch_chat_check(
  features: &FeatureContext,
  meta: &SessionMetadata,
) -> anyhow::Result<bool> {
  if meta.extra.get(event_types::STATUS_CHECKS) != Some(&json!(false)) {
    return Ok(false);
  }
  let events = load_events(features, &meta.id).await?;
  Ok(events.iter().any(|event| {
    event.to_value()[event_types::REQUEST_ID].as_str().is_some_and(|id| {
      let prefix = event_types::SWITCH_CHAT_CHECK_REQUEST_PREFIX;
      event_types::is_switch_check_request(id, prefix, &meta.id)
    })
  }))
}

/// The receipt of a reply that the locked check appended: the session is marked unread unless the
/// reply is stored for the digest or answers the switch's chat check, and the caller gets the count.
async fn posted(
  features: &FeatureContext,
  meta: &SessionMetadata,
  chars: usize,
  findings: &[String],
  for_digest: bool,
  timing: &mut PostTiming,
) -> Result<Value, WebReplyError> {
  let session_id = meta.id.as_str();
  if !for_digest && !answers_switch_chat_check(features, meta).await? {
    features.store.mark_unread(session_id).await?;
    timing.lap("mark_unread");
  }
  let over_budget = is_over_budget(chars);
  tracing::info!(session = %session_id, chars, over_budget, digest = for_digest, "web_reply_posted");
  let mut receipt = json!({"posted": true, "chars": chars, (OVER_BUDGET_FIELD): over_budget});
  if !findings.is_empty() {
    receipt["remaining_findings"] = json!(findings);
  }
  if for_digest {
    receipt[DIGEST_FIELD] = json!(true);
  }
  Ok(receipt)
}

fn web_reply_receipt(event: &Value) -> Value {
  let reply = event.get(WEB_REPLY).expect("a stored web reply contains its payload");
  let chars = reply
    .get("chars")
    .and_then(Value::as_u64)
    .expect("a stored web reply contains its character count");
  let mut receipt = json!({
    "posted": true,
    "chars": chars,
    (OVER_BUDGET_FIELD): is_over_budget(chars as usize),
  });
  if let Some(findings) = reply.get("findings") {
    receipt["remaining_findings"] = findings.clone();
  }
  if let Some(digest) = reply.get(DIGEST_FIELD) {
    receipt[DIGEST_FIELD] = digest.clone();
  }
  receipt
}

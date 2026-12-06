//! The event ranges a web reply checks before it is recorded.

use std::collections::HashSet;
use std::sync::Arc;

use charliebot_core::event_types::{COLD_READ_CHECK, RUN_ID, WEB_ASK_CHECK, WEB_REPLY, WEB_REPLY_CHECK};
use charliebot_registry::FeatureContext;
use charliebot_store::control_events;
use charliebot_store::history_lookup::ChatHistoryVersion;
use charliebot_store::reply_order::{self, RunningReceiptHistory};
use charliebot_store::{CompactValue, RunRecord, Store, StoreError};
use http::StatusCode;
use serde_json::Value;

use crate::cold_read_record;
use crate::reply_shared::{REPLY_SHA256, WebReplyError, answered_user_id};

/// The history facts read before the reply takes the control lock.
pub(super) struct PostSnapshot {
  pub version: ChatHistoryVersion,
  pub running_run: Option<RunRecord>,
  pub received_user_texts: Option<String>,
  pub replay: Option<Value>,
}

/// Snapshot the replay and per-run receipt facts off the control lock.
pub(super) async fn post_snapshot(
  features: &FeatureContext,
  session_id: &str,
  text: &str,
  request_id: Option<&str>,
) -> Result<PostSnapshot, WebReplyError> {
  let store = Arc::clone(&features.store);
  let session_id = session_id.to_string();
  let text = text.to_string();
  let request_id = request_id.map(str::to_string);
  tokio::task::spawn_blocking(move || post_snapshot_sync(&store, &session_id, &text, request_id.as_deref()))
    .await
    .map_err(|error| WebReplyError::Failed(anyhow::anyhow!("the web reply history read stopped: {error}")))?
}

fn post_snapshot_sync(
  store: &Store,
  session_id: &str,
  text: &str,
  request_id: Option<&str>,
) -> Result<PostSnapshot, WebReplyError> {
  let version = store.chat_history_version_sync(session_id)?;
  if let Some(replay) = replay_sync(store, session_id, text, request_id)? {
    return Ok(PostSnapshot { version, running_run: None, received_user_texts: None, replay: Some(replay) });
  }
  let receipts = reply_order::running_receipt_history(store, session_id)?;
  let received_user_texts = received_user_texts(store, session_id, &receipts)?;
  let after = store.chat_history_version_sync(session_id)?;
  if after != version {
    // The change may be this same request's duplicate append landing concurrently; the locked check resolves such a
    // change as a replay, and so does this one, instead of answering a duplicate with a retry conflict.
    if let Some(replay) = replay_sync(store, session_id, text, request_id)? {
      return Ok(PostSnapshot { version, running_run: None, received_user_texts: None, replay: Some(replay) });
    }
    return Err(WebReplyError::refused(
      StatusCode::CONFLICT,
      "Session history changed while checking the reply; retry the reply",
    ));
  }
  Ok(PostSnapshot { version, running_run: receipts.run, received_user_texts, replay: None })
}

/// Whether this request already has an event, with the same conflict and receipt rules as the locked check. Its event
/// may be archived, so absence requires searching the full archive prefix; this read runs outside the control lock.
pub(super) async fn replay(
  features: &FeatureContext,
  session_id: &str,
  text: &str,
  request_id: &str,
) -> Result<Option<Value>, WebReplyError> {
  let store = Arc::clone(&features.store);
  let session_id = session_id.to_string();
  let text = text.to_string();
  let request_id = request_id.to_string();
  tokio::task::spawn_blocking(move || replay_sync(&store, &session_id, &text, Some(&request_id)))
    .await
    .map_err(|error| WebReplyError::Failed(anyhow::anyhow!("the web reply replay read stopped: {error}")))?
}

fn replay_sync(
  store: &Store,
  session_id: &str,
  text: &str,
  request_id: Option<&str>,
) -> Result<Option<Value>, WebReplyError> {
  let Some(request_id) = request_id else { return Ok(None) };
  let event_id = control_events::stable_request_event_id(session_id, request_id);
  let Some(existing) = store.find_event_by_id(session_id, &event_id)? else { return Ok(None) };
  Ok(control_events::replay_request_event(std::iter::once(&existing), &event_id, request_id, WEB_REPLY, text, None)?)
}

/// Re-read only the new live suffix to resolve a concurrent replay while the caller holds the control lock.
pub(super) fn replay_after_snapshot(
  store: &Store,
  session_id: &str,
  text: &str,
  request_id: &str,
  version: &ChatHistoryVersion,
) -> Result<Option<Value>, WebReplyError> {
  let event_id = control_events::stable_request_event_id(session_id, request_id);
  let Some(existing) = store.chat_event_by_id_since_sync(session_id, &event_id, version)? else { return Ok(None) };
  Ok(control_events::replay_request_event(std::iter::once(&existing), &event_id, request_id, WEB_REPLY, text, None)?)
}

/// Read only the event types that a web reply check consumes.
pub(super) async fn facts_of_types(
  features: &FeatureContext,
  session_id: &str,
  types: &[&str],
) -> anyhow::Result<Vec<charliebot_store::ChatEvent>> {
  let store = Arc::clone(&features.store);
  let session_id = session_id.to_string();
  let types = types.iter().map(|event_type| event_type.to_string()).collect::<Vec<_>>();
  tokio::task::spawn_blocking(move || {
    let types = types.iter().map(String::as_str).collect::<Vec<_>>();
    store.chat_facts_of_types_sync(&session_id, &types)
  })
  .await
  .map_err(|error| anyhow::anyhow!("the filtered history read stopped: {error}"))?
  .map_err(anyhow::Error::from)
}

fn received_user_texts(
  store: &Store,
  session_id: &str,
  receipts: &RunningReceiptHistory,
) -> Result<Option<String>, WebReplyError> {
  let mut user_ids = Vec::new();
  let mut seen = HashSet::new();
  for receipt in &receipts.receipts {
    let input = receipts.input_events.get(&receipt.input_event_id).ok_or_else(|| {
      WebReplyError::Failed(anyhow::anyhow!(
        "run {} claims the input {} that the session log does not hold",
        receipt.run_id,
        receipt.input_event_id
      ))
    })?;
    if let Some(user_event_id) = answered_user_id(input)
      && seen.insert(user_event_id.clone())
    {
      user_ids.push(user_event_id);
    }
  }
  if user_ids.is_empty() {
    return Ok(None);
  }
  let user_events = store.chat_events_by_ids_sync(session_id, &user_ids)?;
  let mut texts = Vec::new();
  let mut seen = HashSet::new();
  for receipt in &receipts.receipts {
    let input = &receipts.input_events[&receipt.input_event_id];
    let Some(user_event_id) = answered_user_id(input) else { continue };
    if !seen.insert(user_event_id.clone()) {
      continue;
    }
    let user_event = user_events.get(&user_event_id).ok_or_else(|| {
      WebReplyError::Failed(anyhow::anyhow!("the turn's input names the missing user message {user_event_id}"))
    })?;
    if let Some(text) = user_event.get("content").and_then(CompactValue::as_str) {
      texts.push(text.to_string());
    }
  }
  Ok((!texts.is_empty()).then(|| texts.join("\n")))
}

/// The findings record for this run's next reply, or for this reply text when no run id names it.
pub(super) async fn checked_reply_findings(
  features: &FeatureContext,
  session_id: &str,
  digest: &str,
  run_id: Option<&str>,
) -> Result<Option<Vec<String>>, WebReplyError> {
  let store = Arc::clone(&features.store);
  let session_id = session_id.to_string();
  let digest = digest.to_string();
  let run_id = run_id.map(str::to_string);
  tokio::task::spawn_blocking(move || -> Result<Option<Vec<String>>, StoreError> {
    let events =
      store.chat_facts_of_types_sync(&session_id, &[WEB_REPLY, COLD_READ_CHECK, WEB_REPLY_CHECK, WEB_ASK_CHECK])?;
    let reply_index = run_id.as_deref().map(|run_id| {
      events
        .iter()
        .filter(|event| {
          event.get("type").and_then(CompactValue::as_str) == Some(WEB_REPLY)
            && event.get(RUN_ID).and_then(CompactValue::as_str) == Some(run_id)
        })
        .count()
    });
    let newest_first_events = events.iter().rev();
    for event in newest_first_events {
      let matches = match (run_id.as_deref(), reply_index) {
        (Some(run_id), Some(reply_index)) => {
          event.get(RUN_ID).and_then(CompactValue::as_str) == Some(run_id)
            && event.get("reply_index").and_then(CompactValue::as_u64) == Some(reply_index as u64)
        }
        (None, None) => event.get(REPLY_SHA256).and_then(CompactValue::as_str) == Some(&digest),
        _ => unreachable!("a reply index is present exactly when a run id is present"),
      };
      if cold_read_record::cold_read_record_name(event) == Some(charliebot_tasks::cold_read::REPLY) && matches {
        let findings = event
          .get("findings")
          .and_then(CompactValue::as_array)
          .map(|values| values.iter().filter_map(CompactValue::as_str).map(str::to_string).collect())
          .unwrap_or_default();
        return Ok(Some(findings));
      }
    }
    Ok(None)
  })
  .await
  .map_err(|error| WebReplyError::Failed(anyhow::anyhow!("the checked-reply history read stopped: {error}")))?
  .map_err(WebReplyError::from)
}

/// The number of replies already posted by `run_id`, which identifies the next reply within the run.
pub(super) async fn run_reply_index(
  features: &FeatureContext,
  session_id: &str,
  run_id: &str,
) -> Result<usize, WebReplyError> {
  let store = Arc::clone(&features.store);
  let session_id = session_id.to_string();
  let run_id = run_id.to_string();
  tokio::task::spawn_blocking(move || -> Result<usize, StoreError> {
    let replies = store.chat_facts_of_types_sync(&session_id, &[WEB_REPLY])?;
    Ok(replies.iter().filter(|event| event.get(RUN_ID).and_then(CompactValue::as_str) == Some(run_id.as_str())).count())
  })
  .await
  .map_err(|error| WebReplyError::Failed(anyhow::anyhow!("the reply-index history read stopped: {error}")))?
  .map_err(WebReplyError::from)
}

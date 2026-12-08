//! The event ranges a web reply checks before it is recorded.

use std::collections::HashSet;
use std::sync::Arc;

use charliebot_core::event_types::{COLD_READ_CHECK, RUN_ID, WEB_ASK_CHECK, WEB_REPLY, WEB_REPLY_CHECK};
use charliebot_registry::FeatureContext;
use charliebot_store::control_events;
use charliebot_store::history_lookup::{ChatHistoryVersion, HistoryChangeCheck};
use charliebot_store::reply_order::{self, RunningReceiptHistory};
use charliebot_store::{CompactValue, RunRecord, Store, StoreError};
use http::StatusCode;
use serde_json::Value;

use crate::cold_read_record;
use crate::history_relevance;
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
  let Some(after) = unchanged_since(store, session_id, &version, request_id)? else {
    // The change may be this same request's duplicate append landing concurrently; the locked check resolves such a
    // change as a replay, and so does this one, instead of answering a duplicate with a retry conflict.
    if let Some(replay) = replay_sync(store, session_id, text, request_id)? {
      return Ok(PostSnapshot { version, running_run: None, received_user_texts: None, replay: Some(replay) });
    }
    return Err(WebReplyError::refused(
      StatusCode::CONFLICT,
      "Session history changed while checking the reply; retry the reply",
    ));
  };
  Ok(PostSnapshot { version: after, running_run: receipts.run, received_user_texts, replay: None })
}

/// The history version that still holds when no event that can alter this reply's judgment landed since `version`,
/// or `None` when one did. Reads only the appended live-log suffix.
pub(super) fn unchanged_since(
  store: &Store,
  session_id: &str,
  version: &ChatHistoryVersion,
  request_id: Option<&str>,
) -> Result<Option<ChatHistoryVersion>, StoreError> {
  let relevance = history_relevance::relevance(session_id, request_id);
  match store.check_history_change_since_sync(session_id, version, relevance)? {
    HistoryChangeCheck::Unchanged(current) => Ok(Some(current)),
    HistoryChangeCheck::Changed => Ok(None),
  }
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

#[cfg(test)]
mod tests {
  use std::fs::{self, OpenOptions};
  use std::io::Write;

  use serde_json::json;

  use super::*;
  use crate::test_support::Home;

  /// Turn-internal output that a backend appends while a web reply checks its history.
  fn turn_internal_events() -> Vec<Value> {
    vec![
      json!({"type": "assistant", "content": "working"}),
      json!({"type": "tool_progress"}),
      json!({"type": "user", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "ok"}]}}),
      json!({"type": "rate_limit_event"}),
      json!({"type": "command_lifecycle"}),
      json!({"type": "system", "subtype": "hook_progress"}),
      json!({"type": "thinking"}),
      json!({"type": "tool_use"}),
      json!({"type": "tool_result"}),
    ]
  }

  /// Events that can change a reply's judgment, each of which must refuse the reply.
  fn relevant_events() -> Vec<Value> {
    vec![
      json!({"type": "user", "content": "wait"}),
      json!({"type": "user", "uploaded_files": [{"filename": "a.txt", "path": "/p"}]}),
      json!({"type": "agent_message", "no_wake": true}),
      json!({"type": "child_report"}),
      json!({"type": "scheduled_trigger"}),
      json!({"type": "input_delivered"}),
      json!({"type": "web_reply", "id": "other-request"}),
      json!({"type": "cold_read_check"}),
      json!({"type": "master_done"}),
      json!({"type": "run_finished"}),
      json!({"type": "system", "subtype": "listener"}),
      json!({"type": "future_custom_input"}),
    ]
  }

  #[tokio::test]
  async fn a_snapshot_check_passes_turn_internal_events_and_refuses_real_input() {
    let home = Home::reply_only();
    let sid = home.manager("session", None).await;
    let store = &home.features.store;
    let request_id = "request-one";
    let mut version = store.chat_history_version_sync(&sid).unwrap();

    for event in turn_internal_events() {
      home.append(&sid, event).await;
    }
    assert!(unchanged_since(store, &sid, &version, Some(request_id)).unwrap().is_some());

    for event in relevant_events() {
      version = store.chat_history_version_sync(&sid).unwrap();
      home.append(&sid, event.clone()).await;
      assert!(unchanged_since(store, &sid, &version, Some(request_id)).unwrap().is_none(), "{event} refuses");
    }
  }

  #[tokio::test]
  async fn a_snapshot_check_resolves_the_same_requests_own_event_as_a_replay() {
    let home = Home::reply_only();
    let sid = home.manager("session", None).await;
    let store = &home.features.store;
    let request_id = "request-one";
    let version = store.chat_history_version_sync(&sid).unwrap();
    let event_id = control_events::stable_request_event_id(&sid, request_id);

    let reply = json!({
      "id": event_id,
      "type": WEB_REPLY,
      "content": "answer",
      WEB_REPLY: {"chars": 6},
      charliebot_core::event_types::REQUEST_ID: request_id,
    });
    home.append(&sid, reply).await;

    assert!(unchanged_since(store, &sid, &version, Some(request_id)).unwrap().is_none());
    assert!(replay_after_snapshot(store, &sid, "answer", request_id, &version).unwrap().is_some());
  }

  #[tokio::test]
  async fn replay_check_handles_archive_changes_and_live_log_replacement() {
    let home = Home::reply_only();
    let sid = home.manager("session", None).await;
    let store = &home.features.store;
    let version = store.chat_history_version_sync(&sid).unwrap();
    home.append(&sid, json!({"type": "user", "content": "wait"})).await;
    let cutoff = charliebot_store::metadata::UtcDateTime::parse("2100-01-01T00:00:00Z").unwrap();
    store.archive_events_before(&sid, cutoff).await.unwrap().expect("the appended event is archived");
    assert!(replay_after_snapshot(store, &sid, "answer", "request-one", &version).unwrap().is_none());

    let version = store.chat_history_version_sync(&sid).unwrap();
    let request_id = "request-one";
    let reply = json!({
      "id": control_events::stable_request_event_id(&sid, request_id),
      "type": WEB_REPLY,
      "content": "answer",
      WEB_REPLY: {"chars": 6},
      charliebot_core::event_types::REQUEST_ID: request_id,
    });
    home.append(&sid, reply).await;
    store.archive_events_before(&sid, cutoff).await.unwrap().expect("the duplicate reply is archived");
    assert!(replay_after_snapshot(store, &sid, "answer", request_id, &version).unwrap().is_some());

    let version = store.chat_history_version_sync(&sid).unwrap();
    let path = store.chat_events_path(&sid);
    let replacement = path.with_file_name("replacement.tmp");
    fs::write(&replacement, b"").unwrap();
    fs::rename(&replacement, &path).unwrap();
    assert!(replay_after_snapshot(store, &sid, "answer", "request-two", &version).unwrap().is_none());
  }

  #[tokio::test]
  async fn a_snapshot_check_fails_on_a_corrupt_appended_line() {
    let home = Home::reply_only();
    let sid = home.manager("session", None).await;
    let store = &home.features.store;
    let version = store.chat_history_version_sync(&sid).unwrap();
    let mut log = OpenOptions::new().append(true).open(store.chat_events_path(&sid)).unwrap();
    writeln!(log, "not json").unwrap();
    drop(log);

    assert!(unchanged_since(store, &sid, &version, Some("request-one")).is_err());
  }
}

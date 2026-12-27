//! The event ranges a web reply checks before it is recorded.

use std::collections::HashSet;
use std::sync::Arc;

use charliebot_core::event_types::{MASTER_DONE, RUN_ID, WEB_REPLY};
use charliebot_services::FeatureContext;
use charliebot_store::control_events;
use charliebot_store::history_lookup::{ChatHistoryVersion, HistoryChangeCheck, SuffixEvent};
use charliebot_store::reply_order::{self, RunningReceiptHistory};
use charliebot_store::{ChatEvent, CompactValue, FactFilter, RunRecord, Store, StoreError};
use serde_json::Value;

use crate::history_relevance;
use crate::reply_shared::{WebReplyError, answered_user_id};

/// The history facts read before the reply takes the control lock.
pub(super) struct PostSnapshot {
  pub version: ChatHistoryVersion,
  pub running_run: Option<RunRecord>,
  pub received_user_texts: Option<String>,
  pub replay: Option<Value>,
}

/// The locked read of a request's stored reply, from the history since a version.
pub(super) enum SuffixReplay {
  /// The stored reply of this request.
  Replayed(Value),
  /// The whole lines of the history since the version hold no stored reply for this request.
  Absent,
  /// The history since the version cannot be read as an appended suffix; the caller searches the
  /// whole history off the lock.
  Unreadable,
}

/// Snapshot the history facts off the control lock: the stored reply of this request when one
/// exists, and the receipt facts of the running turn. The history version is read before the facts,
/// so the locked check reads everything that lands after it. A duplicate of this request that is
/// still appending holds the control lock until its line is whole.
pub(super) async fn post_snapshot(
  features: &FeatureContext,
  session_id: &str,
  text: &str,
  request_id: Option<&str>,
) -> Result<PostSnapshot, WebReplyError> {
  let version = history_version(features, session_id).await?;
  let store = Arc::clone(&features.store);
  let session_id = session_id.to_string();
  let text = text.to_string();
  let request_id = request_id.map(str::to_string);
  tokio::task::spawn_blocking(move || {
    post_snapshot_sync(&store, &session_id, version, &text, request_id.as_deref())
  })
  .await
  .map_err(|error| {
    WebReplyError::Failed(anyhow::anyhow!("the web reply history read stopped: {error}"))
  })?
}

async fn history_version(
  features: &FeatureContext,
  session_id: &str,
) -> Result<ChatHistoryVersion, WebReplyError> {
  let store = Arc::clone(&features.store);
  let session_id = session_id.to_string();
  let version = tokio::task::spawn_blocking(move || store.chat_history_version_sync(&session_id))
    .await
    .map_err(|error| {
      WebReplyError::Failed(anyhow::anyhow!("the web reply history version read stopped: {error}"))
    })?;
  Ok(version?)
}

fn post_snapshot_sync(
  store: &Store,
  session_id: &str,
  version: ChatHistoryVersion,
  text: &str,
  request_id: Option<&str>,
) -> Result<PostSnapshot, WebReplyError> {
  if let Some(replay) = replay_sync(store, session_id, text, request_id)? {
    return Ok(PostSnapshot {
      version,
      running_run: None,
      received_user_texts: None,
      replay: Some(replay),
    });
  }
  let receipts = reply_order::running_receipt_history(store, session_id)?;
  let received_user_texts = received_user_texts(store, session_id, &receipts)?;
  Ok(PostSnapshot { version, running_run: receipts.run, received_user_texts, replay: None })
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
/// may be archived, so this asks the event-id index, which covers the full archive prefix; this read runs outside the
/// control lock.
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
    .map_err(|error| {
      WebReplyError::Failed(anyhow::anyhow!("the web reply replay read stopped: {error}"))
    })?
}

fn replay_sync(
  store: &Store,
  session_id: &str,
  text: &str,
  request_id: Option<&str>,
) -> Result<Option<Value>, WebReplyError> {
  let Some(request_id) = request_id else { return Ok(None) };
  let event_id = control_events::stable_request_event_id(session_id, request_id);
  let Some(existing) = store.stored_event_sync(session_id, &event_id)? else { return Ok(None) };
  Ok(control_events::replay_request_event(
    std::iter::once(&existing),
    &event_id,
    request_id,
    WEB_REPLY,
    text,
    None,
  )?)
}

/// The locked read of this request's stored reply in the history since `version`. It reads only
/// that suffix, so this read under the control lock never scans the whole history.
pub(super) fn replay_after_snapshot(
  store: &Store,
  session_id: &str,
  text: &str,
  request_id: &str,
  version: &ChatHistoryVersion,
) -> Result<SuffixReplay, WebReplyError> {
  let event_id = control_events::stable_request_event_id(session_id, request_id);
  match store.chat_event_by_id_since_sync(session_id, &event_id, version)? {
    SuffixEvent::Found(existing) => {
      let replay = control_events::replay_request_event(
        std::iter::once(&existing),
        &event_id,
        request_id,
        WEB_REPLY,
        text,
        None,
      )?;
      Ok(SuffixReplay::Replayed(replay.expect("the event was found by its id")))
    }
    SuffixEvent::Absent => Ok(SuffixReplay::Absent),
    SuffixEvent::Unreadable => Ok(SuffixReplay::Unreadable),
  }
}

/// Read only the event types that a web reply check consumes.
pub(super) async fn facts_of_types(
  features: &FeatureContext,
  session_id: &str,
  types: &[&str],
) -> anyhow::Result<Vec<ChatEvent>> {
  facts_matching(features, session_id, types, |_| true).await
}

/// [`facts_of_types`] for a reader that uses only the place of each turn end: a `master_done` may hold nothing but its
/// `id` and `type`.
pub(super) async fn turn_facts(
  features: &FeatureContext,
  session_id: &str,
  types: &'static [&'static str],
) -> anyhow::Result<Vec<ChatEvent>> {
  let store = Arc::clone(&features.store);
  let session_id = session_id.to_string();
  tokio::task::spawn_blocking(move || {
    store.chat_facts_with_bare_sync(&session_id, types, &[MASTER_DONE])
  })
  .await
  .map_err(|error| anyhow::anyhow!("the turn history read stopped: {error}"))?
  .map_err(anyhow::Error::from)
}

/// [`facts_of_types`], less the events that `filter` rejects.
pub(super) async fn facts_matching(
  features: &FeatureContext,
  session_id: &str,
  types: &[&str],
  filter: FactFilter,
) -> anyhow::Result<Vec<ChatEvent>> {
  let store = Arc::clone(&features.store);
  let session_id = session_id.to_string();
  let types = types.iter().map(|event_type| event_type.to_string()).collect::<Vec<_>>();
  tokio::task::spawn_blocking(move || {
    let types = types.iter().map(String::as_str).collect::<Vec<_>>();
    store.chat_facts_matching_sync(&session_id, &types, filter)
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
  let user_events = store.stored_events_sync(session_id, &user_ids)?;
  let mut texts = Vec::new();
  let mut seen = HashSet::new();
  for receipt in &receipts.receipts {
    let input = &receipts.input_events[&receipt.input_event_id];
    let Some(user_event_id) = answered_user_id(input) else { continue };
    if !seen.insert(user_event_id.clone()) {
      continue;
    }
    let user_event = user_events.get(&user_event_id).ok_or_else(|| {
      WebReplyError::Failed(anyhow::anyhow!(
        "the turn's input names the missing user message {user_event_id}"
      ))
    })?;
    if let Some(text) = user_event.get("content").and_then(CompactValue::as_str) {
      texts.push(text.to_string());
    }
  }
  Ok((!texts.is_empty()).then(|| texts.join("\n")))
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
    Ok(
      replies
        .iter()
        .filter(|event| event.get(RUN_ID).and_then(CompactValue::as_str) == Some(run_id.as_str()))
        .count(),
    )
  })
  .await
  .map_err(|error| {
    WebReplyError::Failed(anyhow::anyhow!("the reply-index history read stopped: {error}"))
  })?
  .map_err(WebReplyError::from)
}

#[cfg(test)]
mod tests {
  use std::fs::{self, OpenOptions};
  use std::io::Write;

  use charliebot_store::metadata::UtcDateTime;
  use serde_json::json;

  use http::StatusCode;

  use super::*;
  use crate::post_timing::PostTiming;
  use crate::reply_locked::{self, LockedOutcome};
  use crate::test_support::Home;

  /// The snapshot that `post_snapshot` takes at `version` when no stored reply and no running turn
  /// exists.
  fn snapshot_at(version: ChatHistoryVersion) -> PostSnapshot {
    PostSnapshot { version, running_run: None, received_user_texts: None, replay: None }
  }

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
      assert!(
        unchanged_since(store, &sid, &version, Some(request_id)).unwrap().is_none(),
        "{event} refuses"
      );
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
    assert!(matches!(
      replay_after_snapshot(store, &sid, "answer", request_id, &version).unwrap(),
      SuffixReplay::Replayed(_)
    ));
  }

  #[tokio::test]
  async fn replay_check_handles_archive_changes_and_live_log_replacement() {
    let home = Home::reply_only();
    let sid = home.manager("session", None).await;
    let store = &home.features.store;
    let version = store.chat_history_version_sync(&sid).unwrap();
    home.append(&sid, json!({"type": "user", "content": "wait"})).await;
    let cutoff = UtcDateTime::parse("2100-01-01T00:00:00Z").unwrap();
    store
      .archive_events_before(&sid, cutoff)
      .await
      .unwrap()
      .expect("the appended event is archived");
    // An archive change makes the suffix unreadable, so the locked read asks for a whole-history
    // read off the lock.
    assert!(matches!(
      replay_after_snapshot(store, &sid, "answer", "request-one", &version).unwrap(),
      SuffixReplay::Unreadable
    ));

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
    store
      .archive_events_before(&sid, cutoff)
      .await
      .unwrap()
      .expect("the duplicate reply is archived");
    assert!(matches!(
      replay_after_snapshot(store, &sid, "answer", request_id, &version).unwrap(),
      SuffixReplay::Unreadable
    ));
    assert!(replay_sync(store, &sid, "answer", Some(request_id)).unwrap().is_some());

    let version = store.chat_history_version_sync(&sid).unwrap();
    let path = store.chat_events_path(&sid);
    let replacement = path.with_file_name("replacement.tmp");
    fs::write(&replacement, b"").unwrap();
    fs::rename(&replacement, &path).unwrap();
    assert!(matches!(
      replay_after_snapshot(store, &sid, "answer", "request-two", &version).unwrap(),
      SuffixReplay::Unreadable
    ));
  }

  /// The line that a web reply for `request_id` appends, newline included, in the shape that
  /// `reply_locked::reply_event` builds.
  fn reply_line(sid: &str, request_id: &str) -> String {
    let reply = json!({
      "id": control_events::stable_request_event_id(sid, request_id),
      "type": WEB_REPLY,
      "content": "answer",
      WEB_REPLY: {"chars": 6},
      charliebot_core::event_types::REQUEST_ID: request_id,
    });
    format!("{reply}\n")
  }

  #[tokio::test]
  async fn a_snapshot_taken_mid_append_replays_the_append_once_it_lands() {
    let home = Home::reply_only();
    let sid = home.manager("session", None).await;
    let store = &home.features.store;
    let request_id = "request-one";
    let line = reply_line(&sid, request_id);
    let (first_half, second_half) = line.as_bytes().split_at(line.len() / 2);
    let mut log = OpenOptions::new().append(true).open(store.chat_events_path(&sid)).unwrap();
    // The appender has written half of its line when the snapshot reads the log.
    log.write_all(first_half).unwrap();
    let version = store.chat_history_version_sync(&sid).unwrap();
    // The appender completes its line before the locked check reads the log.
    log.write_all(second_half).unwrap();
    drop(log);

    assert!(matches!(
      replay_after_snapshot(store, &sid, "answer", request_id, &version).unwrap(),
      SuffixReplay::Replayed(_)
    ));
  }

  #[tokio::test]
  async fn a_duplicate_half_appended_is_a_change_until_its_line_is_whole() {
    let home = Home::reply_only();
    let sid = home.manager("session", None).await;
    let store = &home.features.store;
    let request_id = "request-one";
    let line = reply_line(&sid, request_id);
    let (first_half, second_half) = line.as_bytes().split_at(line.len() / 2);
    let version = store.chat_history_version_sync(&sid).unwrap();
    let mut log = OpenOptions::new().append(true).open(store.chat_events_path(&sid)).unwrap();
    // The duplicate's line is half written: the check reports a change rather than an error, and no
    // stored reply answers the request yet.
    log.write_all(first_half).unwrap();
    assert!(unchanged_since(store, &sid, &version, Some(request_id)).unwrap().is_none());
    assert!(replay_sync(store, &sid, "answer", Some(request_id)).unwrap().is_none());
    log.write_all(second_half).unwrap();
    drop(log);

    assert!(matches!(
      replay_after_snapshot(store, &sid, "answer", request_id, &version).unwrap(),
      SuffixReplay::Replayed(_)
    ));
  }

  /// The locked check of a reply for `request_id` that holds `snapshot`.
  async fn check_locked(
    home: &Home,
    sid: &str,
    snapshot: &PostSnapshot,
    request_id: &str,
  ) -> Result<LockedOutcome, WebReplyError> {
    let mut timing = PostTiming::start(sid);
    let event = reply_locked::reply_event(sid, "answer", 6, None, &[], Some(request_id), None);
    reply_locked::check_and_append(
      &home.features,
      sid,
      "answer",
      Some(request_id),
      event,
      snapshot,
      &mut timing,
    )
    .await
  }

  #[tokio::test]
  async fn a_reply_checked_against_older_history_is_refused_under_the_lock() {
    let home = Home::reply_only();
    let sid = home.manager("session", None).await;
    let snapshot = snapshot_at(home.features.store.chat_history_version_sync(&sid).unwrap());
    home.append(&sid, relevant_events()[0].clone()).await;

    // The reply was checked against older history, and a relevant event landed since: it is
    // refused, as on main.
    let result = check_locked(&home, &sid, &snapshot, "request-one").await;
    assert!(
      matches!(result, Err(WebReplyError::Refused { status, .. }) if status == StatusCode::CONFLICT)
    );
  }

  #[tokio::test]
  async fn a_reply_posts_when_the_backend_session_attaches_after_the_snapshot() {
    let home = Home::reply_only();
    let sid = home.manager("session", None).await;
    let snapshot = snapshot_at(home.features.store.chat_history_version_sync(&sid).unwrap());
    home.append(&sid, json!({"type": "session_attached", "session_id": "native"})).await;

    let result = check_locked(&home, &sid, &snapshot, "request-one").await.unwrap();
    assert!(matches!(result, LockedOutcome::Posted));
  }

  #[tokio::test]
  async fn a_duplicate_that_landed_after_the_version_replays_under_the_lock() {
    let home = Home::reply_only();
    let sid = home.manager("session", None).await;
    let store = &home.features.store;
    let snapshot = snapshot_at(store.chat_history_version_sync(&sid).unwrap());
    let mut log = OpenOptions::new().append(true).open(store.chat_events_path(&sid)).unwrap();
    log.write_all(reply_line(&sid, "request-one").as_bytes()).unwrap();
    drop(log);

    let result = check_locked(&home, &sid, &snapshot, "request-one").await.unwrap();
    assert!(matches!(result, LockedOutcome::Replayed(_)));
  }

  #[tokio::test]
  async fn a_locked_check_that_cannot_read_the_history_asks_for_a_whole_history_read() {
    let home = Home::reply_only();
    let sid = home.manager("session", None).await;
    let store = &home.features.store;
    let snapshot = snapshot_at(store.chat_history_version_sync(&sid).unwrap());
    home.append(&sid, relevant_events()[0].clone()).await;
    let cutoff = UtcDateTime::parse("2100-01-01T00:00:00Z").unwrap();
    store
      .archive_events_before(&sid, cutoff)
      .await
      .unwrap()
      .expect("the appended event is archived");

    let result = check_locked(&home, &sid, &snapshot, "request-one").await.unwrap();
    assert!(matches!(result, LockedOutcome::Unreadable));
  }

  #[tokio::test]
  async fn an_unreadable_history_refuses_a_reply_that_has_no_stored_reply() {
    let home = Home::reply_only();
    let sid = home.manager("session", None).await;
    let store = &home.features.store;
    let snapshot = snapshot_at(store.chat_history_version_sync(&sid).unwrap());
    // A relevant event lands after the reply was checked, and then the archive makes the history
    // unreadable.
    home.append(&sid, relevant_events()[0].clone()).await;
    let cutoff = UtcDateTime::parse("2100-01-01T00:00:00Z").unwrap();
    store
      .archive_events_before(&sid, cutoff)
      .await
      .unwrap()
      .expect("the appended event is archived");

    assert!(matches!(
      check_locked(&home, &sid, &snapshot, "request-one").await.unwrap(),
      LockedOutcome::Unreadable
    ));
    let refused =
      reply_locked::unreadable_replay(&home.features, &sid, "answer", Some("request-one")).await;
    assert!(
      matches!(refused, Err(WebReplyError::Refused { status, .. }) if status == StatusCode::CONFLICT)
    );
  }

  #[tokio::test]
  async fn an_unreadable_history_replays_an_archived_stored_reply() {
    let home = Home::reply_only();
    let sid = home.manager("session", None).await;
    let store = &home.features.store;
    let snapshot = snapshot_at(store.chat_history_version_sync(&sid).unwrap());
    let reply = json!({
      "id": control_events::stable_request_event_id(&sid, "request-one"),
      "type": WEB_REPLY,
      "content": "answer",
      WEB_REPLY: {"chars": 6},
      charliebot_core::event_types::REQUEST_ID: "request-one",
    });
    home.append(&sid, reply).await;
    let cutoff = UtcDateTime::parse("2100-01-01T00:00:00Z").unwrap();
    store.archive_events_before(&sid, cutoff).await.unwrap().expect("the stored reply is archived");

    assert!(matches!(
      check_locked(&home, &sid, &snapshot, "request-one").await.unwrap(),
      LockedOutcome::Unreadable
    ));
    let replay =
      reply_locked::unreadable_replay(&home.features, &sid, "answer", Some("request-one"))
        .await
        .unwrap();
    assert_eq!(replay["content"], "answer");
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

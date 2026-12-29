//! The context state's tail read: a cold log's answer must equal the whole fold's on every log shape, and the read
//! must stay in the tail — the event cache staying cold is the observable that proves no whole-log load ran.

use super::tests::{owner_over, write_events};
use super::*;

fn registry() -> RuntimeHooks {
  RuntimeHooks::default()
}

fn meta(session_id: &str) -> SessionMetadata {
  let mut meta = SessionMetadata::new(session_id, "tail state", TaskProfile::Manager);
  meta.backend = "unregistered-backend".to_string();
  meta
}

fn assistant(timestamp: &str, input_tokens: i64, model: &str) -> Value {
  json!({
    "type": "assistant",
    "timestamp": timestamp,
    "message": {"model": model, "usage": {"input_tokens": input_tokens}},
  })
}

/// `context_state` on a cold cache takes the tail walk; warming the cache takes the whole fold. The two answers
/// must be the same tuple, and the cold read must leave the event cache cold.
fn state_matches_fold(
  usage: &SessionUsage,
  store: &Store,
  session_id: &str,
  meta: &SessionMetadata,
) -> (Option<i64>, Option<UtcDateTime>) {
  let cold = usage.context_state(session_id, meta).unwrap();
  assert!(
    !store.has_cached_live_events(session_id),
    "the tail read filled the event cache, so the whole log was read"
  );
  store.load_chat_events_shared_sync(session_id).unwrap();
  let warm = usage.context_state(session_id, meta).unwrap();
  assert_eq!(cold, warm, "the tail answer differs from the whole fold's");
  cold
}

fn owner() -> (SessionUsage, Arc<Store>, tempfile::TempDir) {
  let home = tempfile::tempdir().unwrap();
  let (usage, store) = owner_over(home.path(), Arc::new(registry()));
  (usage, store, home)
}

#[test]
fn claude_reading_with_a_compaction_after_it_matches_the_fold() {
  let (usage, store, _home) = owner();
  let session_id = "tail-claude-compacted";
  let meta = meta(session_id);
  write_events(
    &store,
    session_id,
    &[
      assistant("2026-01-01T00:00:01Z", 100, "model-a"),
      assistant("2026-01-01T00:00:02Z", 281_000, "model-a"),
      json!({"type": "context_compacted", "compact_metadata": {"post_tokens": 9111}}),
      json!({"type": "result", "timestamp": "2026-01-01T00:00:03Z", "total_cost_usd": 0.5}),
    ],
  );

  let (tokens, request_at) = state_matches_fold(&usage, &store, session_id, &meta);
  assert_eq!(tokens, Some(9111));
  assert_eq!(request_at, Some(UtcDateTime::parse("2026-01-01T00:00:03Z").unwrap()));
}

#[test]
fn a_compaction_before_the_last_reading_is_reset_by_it() {
  let (usage, store, _home) = owner();
  let session_id = "tail-claude-reset";
  let meta = meta(session_id);
  write_events(
    &store,
    session_id,
    &[
      assistant("2026-01-01T00:00:01Z", 100, "model-a"),
      json!({"type": "context_compacted", "compact_metadata": {"post_tokens": 9111}}),
      assistant("2026-01-01T00:00:02Z", 20, "model-a"),
    ],
  );

  let (tokens, request_at) = state_matches_fold(&usage, &store, session_id, &meta);
  assert_eq!(tokens, Some(20));
  assert_eq!(request_at, Some(UtcDateTime::parse("2026-01-01T00:00:02Z").unwrap()));
}

#[test]
fn a_snapshot_reading_last_wins_over_an_older_assistant() {
  let (usage, store, _home) = owner();
  let session_id = "tail-snapshot";
  let meta = meta(session_id);
  write_events(
    &store,
    session_id,
    &[
      assistant("2026-01-01T00:00:01Z", 100, "model-a"),
      json!({
        "type": "result",
        "timestamp": "2026-01-01T00:00:02Z",
        "context_snapshot": {
          "model": "snapshot-model",
          "tokens": {"input": 21, "output": 3, "reasoning": 2, "cache_read": 4, "cache_write": 5},
        }
      }),
    ],
  );

  let (tokens, request_at) = state_matches_fold(&usage, &store, session_id, &meta);
  assert_eq!(tokens, Some(35));
  assert_eq!(request_at, Some(UtcDateTime::parse("2026-01-01T00:00:02Z").unwrap()));
}

#[test]
fn a_resolved_reading_last_wins_over_older_kinds() {
  let (usage, store, _home) = owner();
  let session_id = "tail-resolved";
  let meta = meta(session_id);
  write_events(
    &store,
    session_id,
    &[
      assistant("2026-01-01T00:00:01Z", 100, "model-a"),
      json!({
        "type": "system",
        "subtype": "context_reading",
        "context_reading": {"context_tokens": 31, "context_full": 80, "model": "resolved"}
      }),
      json!({"type": "result", "timestamp": "2026-01-01T00:00:03Z"}),
    ],
  );

  let (tokens, request_at) = state_matches_fold(&usage, &store, session_id, &meta);
  assert_eq!(tokens, Some(31));
  assert_eq!(request_at, Some(UtcDateTime::parse("2026-01-01T00:00:03Z").unwrap()));
}

#[test]
fn the_last_reading_kind_wins_whatever_the_order() {
  let (usage, store, _home) = owner();
  let snapshot = || {
    json!({
      "type": "result",
      "context_snapshot": {"tokens": {"input": 35}},
    })
  };
  for (name, events, expected) in [
    (
      "claude-snapshot-claude",
      vec![
        assistant("2026-01-01T00:00:01Z", 10, "model-a"),
        snapshot(),
        assistant("2026-01-01T00:00:03Z", 20, "model-a"),
      ],
      20,
    ),
    (
      "snapshot-claude-snapshot",
      vec![
        assistant("2026-01-01T00:00:01Z", 10, "model-a"),
        assistant("2026-01-01T00:00:02Z", 20, "model-a"),
        snapshot(),
      ],
      35,
    ),
  ] {
    let session_id = format!("tail-order-{name}");
    let meta = meta(&session_id);
    write_events(&store, &session_id, &events);
    let (tokens, _) = state_matches_fold(&usage, &store, &session_id, &meta);
    assert_eq!(tokens, Some(expected), "case {name}");
  }
}

#[test]
fn a_subagent_assistant_neither_reads_nor_hides_the_main_reading() {
  let (usage, store, _home) = owner();
  let session_id = "tail-subagent";
  let meta = meta(session_id);
  write_events(
    &store,
    session_id,
    &[
      assistant("2026-01-01T00:00:01Z", 20, "model-a"),
      json!({
        "type": "assistant",
        "timestamp": "2026-01-01T00:00:02Z",
        "parent_tool_use_id": "tool-1",
        "message": {"model": "subagent", "usage": {"input_tokens": 999}},
      }),
    ],
  );

  let (tokens, request_at) = state_matches_fold(&usage, &store, session_id, &meta);
  assert_eq!(tokens, Some(20));
  // The subagent's timestamp still stamps the last request time, as the fold's timestamp arm reads it.
  assert_eq!(request_at, Some(UtcDateTime::parse("2026-01-01T00:00:02Z").unwrap()));
}

#[test]
fn an_unread_log_and_an_empty_log_answer_unknown() {
  let (usage, store, _home) = owner();
  for (name, events) in
    [("tail-unread", vec![json!({"type": "user", "content": "hello"})]), ("tail-empty", vec![])]
  {
    let meta = meta(name);
    write_events(&store, name, &events);
    let (tokens, request_at) = state_matches_fold(&usage, &store, name, &meta);
    assert_eq!((tokens, request_at), (None, None), "case {name}");
  }

  // A session with no log file at all answers the same.
  let meta = meta("tail-missing");
  let (tokens, request_at) = state_matches_fold(&usage, &store, "tail-missing", &meta);
  assert_eq!((tokens, request_at), (None, None));
}

#[test]
fn a_half_written_last_line_is_skipped_like_the_fold_skips_it() {
  let (usage, store, _home) = owner();
  let session_id = "tail-partial";
  let meta = meta(session_id);
  write_events(&store, session_id, &[assistant("2026-01-01T00:00:01Z", 42, "model-a")]);
  let path = store.chat_events_path(session_id);
  use std::io::Write;
  let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
  // A truncated assistant line with no newline: both readers drop it.
  write!(file, "{{\"type\":\"assistant\",\"message\":{{\"usage\":{{\"input_tokens\":").unwrap();
  drop(file);

  let (tokens, request_at) = state_matches_fold(&usage, &store, session_id, &meta);
  assert_eq!(tokens, Some(42));
  assert_eq!(request_at, Some(UtcDateTime::parse("2026-01-01T00:00:01Z").unwrap()));
}

#[test]
fn an_unparseable_timestamp_does_not_stamp_the_request_time() {
  let (usage, store, _home) = owner();
  let session_id = "tail-bad-ts";
  let meta = meta(session_id);
  write_events(
    &store,
    session_id,
    &[
      assistant("2026-01-01T00:00:01Z", 20, "model-a"),
      json!({"type": "assistant", "timestamp": "not-a-date", "message": {"usage": {"input_tokens": 0}}}),
      json!({"type": "result", "timestamp": "2026-01-01T00:00:03Z"}),
    ],
  );

  let (tokens, request_at) = state_matches_fold(&usage, &store, session_id, &meta);
  assert_eq!(tokens, Some(20));
  assert_eq!(request_at, Some(UtcDateTime::parse("2026-01-01T00:00:03Z").unwrap()));
}

#[test]
fn a_long_prefix_of_unrelated_events_still_reads_the_same_state() {
  let (usage, store, _home) = owner();
  let session_id = "tail-long-prefix";
  let meta = meta(session_id);
  let mut events: Vec<Value> = (0..2_000)
    .map(
      |index| json!({"type": "user", "id": format!("fill-{index}"), "content": "synthetic filler"}),
    )
    .collect();
  events.push(assistant("2026-01-01T00:00:01Z", 77, "model-a"));
  write_events(&store, session_id, &events);

  let (tokens, request_at) = state_matches_fold(&usage, &store, session_id, &meta);
  assert_eq!(tokens, Some(77));
  assert_eq!(request_at, Some(UtcDateTime::parse("2026-01-01T00:00:01Z").unwrap()));
}

#[tokio::test]
async fn an_archived_session_reads_the_same_state_from_the_live_tail() {
  let (usage, store, _home) = owner();
  let session_id = "tail-archived";
  let meta = meta(session_id);
  // History that archives away holds a different reading; the live tail must answer from what remains.
  store
    .append_chat_event(session_id, assistant("2025-01-01T00:00:01Z", 999_999, "model-old"))
    .await
    .unwrap();
  store
    .append_chat_event(session_id, json!({"type": "result", "timestamp": "2025-01-01T00:00:02Z"}))
    .await
    .unwrap();
  std::fs::write(store.metadata_path(session_id), meta.to_json_string(&[], true)).unwrap();
  let far_future = UtcDateTime::parse("2100-01-01T00:00:00Z").unwrap();
  store.archive_events_before(session_id, far_future).await.unwrap();
  store
    .append_chat_event(session_id, assistant("2026-01-01T00:00:01Z", 33, "model-a"))
    .await
    .unwrap();

  let (tokens, request_at) = state_matches_fold(&usage, &store, session_id, &meta);
  assert_eq!(tokens, Some(33));
  assert_eq!(request_at, Some(UtcDateTime::parse("2026-01-01T00:00:01Z").unwrap()));
}

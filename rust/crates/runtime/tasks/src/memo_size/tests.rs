use std::path::Path;

use serde_json::json;

use super::*;
use crate::task_runtime::TaskRuntime;
use crate::turn_hooks::{Checkpoint, HOOKS_FILE, checkpoint};

fn at(text: &str) -> UtcDateTime {
  UtcDateTime::parse(text).unwrap()
}

#[test]
fn the_bound_is_exceeded_only_above_twenty_thousand_bytes() {
  assert!(!over_bound(MEMO_BOUND_BYTES));
  assert!(over_bound(MEMO_BOUND_BYTES + 1));
}

#[test]
fn a_notice_is_due_when_none_was_sent_or_the_last_is_4_hours_old() {
  let now = at("2026-12-15T12:00:00Z");
  assert!(notice_due(None, now));
  assert!(!notice_due(Some(at("2026-12-15T08:00:01Z")), now));
  assert!(notice_due(Some(at("2026-12-15T08:00:00Z")), now));
  assert!(notice_due(Some(at("2026-12-13T00:00:00Z")), now));
}

/// A manager session in a fresh checkout at `home` whose turn-end list is the memo check alone.
async fn memo_session(home: &Path, request_id: &str) -> (Arc<TaskRuntime>, SessionMetadata) {
  let features = crate::test_fixtures::features_with(
    home,
    home,
    &crate::test_fixtures::claude_config(None),
    |registry| {
      charliebot_backends::drivers::claude_code::register(registry)?;
      register(registry)
    },
  );
  crate::test_fixtures::write_checkout(home);
  let tasks = crate::test_support::task_runtime_over(features);
  std::fs::write(home.join(HOOKS_FILE), json!([TURN_END_CHECK]).to_string()).unwrap();
  let meta = crate::test_fixtures::manager_session(
    &tasks.features,
    request_id,
    "fable",
    None,
    "cc-synthetic",
  )
  .await;
  (tasks, meta)
}

fn write_memo(features: &FeatureContext, session_id: &str, bytes: u64) {
  let dir = features.store.session_dir(session_id);
  std::fs::create_dir_all(&dir).unwrap();
  std::fs::write(layout::memo_path(&dir), vec![b'a'; bytes as usize]).unwrap();
}

async fn turn_end(tasks: &TaskRuntime, meta: &SessionMetadata) -> Checkpoint {
  checkpoint(&tasks.features, &tasks.completion, &meta.id, "synthetic-run", meta, 0, true)
    .await
    .unwrap()
}

async fn append(features: &FeatureContext, session_id: &str, event: Value) {
  features.store.append_chat_event(session_id, event).await.unwrap();
}

/// The session's `turn_hooks` records whose memo check blocked.
fn memo_block_records(features: &FeatureContext, session_id: &str) -> usize {
  let events = features.store.load_chat_events_shared_sync(session_id).unwrap();
  events
    .iter()
    .filter(|event| event.get("type").and_then(CompactValue::as_str) == Some(TURN_HOOKS))
    .map(|event| event.to_value())
    .filter(is_memo_block_record)
    .count()
}

/// Appends a memo message's `turn_hooks` record stamped `age` before now, then the event that ends its continuation.
async fn seed_memo_message(features: &FeatureContext, session_id: &str, age: Duration) {
  let stamp = UtcDateTime::from(UtcDateTime::now().into_inner() - age).to_str();
  let record = json!({
    "type": TURN_HOOKS,
    "id": "seeded-record",
    "timestamp": stamp,
    "results": [{"name": TURN_END_CHECK, "result": "block", "reason": "seeded"}],
  });
  append(features, session_id, record).await;
  append(features, session_id, json!({"type": "continuation_ran", "id": "seeded-continuation"}))
    .await;
}

#[tokio::test]
async fn only_a_manager_session_owes_the_memo_check() {
  let home = tempfile::tempdir().unwrap();
  let (tasks, meta) = memo_session(home.path(), "memo-size-profile").await;
  let mut worker = meta.clone();
  worker.profile = TaskProfile::Worker;
  assert!(MemoSizeTurn.applies_to_turn(&tasks.features, &meta).unwrap());
  assert!(!MemoSizeTurn.applies_to_turn(&tasks.features, &worker).unwrap());
}

#[tokio::test]
async fn a_memo_over_the_bound_gets_one_message_and_none_again_within_4_hours() {
  let home = tempfile::tempdir().unwrap();
  let (tasks, meta) = memo_session(home.path(), "memo-size-once").await;
  write_memo(&tasks.features, &meta.id, MEMO_BOUND_BYTES + 1);

  let first = turn_end(&tasks, &meta).await;
  let Checkpoint::Continue(prompt) = first else {
    panic!("a memo over the bound continues the turn: {first:?}")
  };
  assert!(prompt.starts_with("memo-size: "), "{prompt}");
  assert!(prompt.contains("20001"), "the message gives the size: {prompt}");
  assert!(prompt.contains("20000"), "the message gives the bound: {prompt}");
  assert!(prompt.contains("12000"), "the message gives the target: {prompt}");
  assert_eq!(memo_block_records(&tasks.features, &meta.id), 1);

  append(&tasks.features, &meta.id, json!({"type": "continuation_ran", "id": "c1"})).await;
  assert_eq!(turn_end(&tasks, &meta).await, Checkpoint::Finish);
  assert_eq!(memo_block_records(&tasks.features, &meta.id), 1);
}

#[tokio::test]
async fn a_memo_at_the_bound_or_no_memo_gets_no_message() {
  let home = tempfile::tempdir().unwrap();
  let (tasks, meta) = memo_session(home.path(), "memo-size-quiet").await;
  write_memo(&tasks.features, &meta.id, MEMO_BOUND_BYTES);
  assert_eq!(turn_end(&tasks, &meta).await, Checkpoint::Finish);

  std::fs::remove_file(layout::memo_path(&tasks.features.store.session_dir(&meta.id))).unwrap();
  assert_eq!(turn_end(&tasks, &meta).await, Checkpoint::Finish);
  assert_eq!(memo_block_records(&tasks.features, &meta.id), 0);
}

#[tokio::test]
async fn a_memo_message_within_the_last_4_hours_is_not_repeated() {
  let home = tempfile::tempdir().unwrap();
  let (tasks, meta) = memo_session(home.path(), "memo-size-recent").await;
  write_memo(&tasks.features, &meta.id, MEMO_BOUND_BYTES + 1);
  seed_memo_message(&tasks.features, &meta.id, Duration::hours(3)).await;

  assert_eq!(turn_end(&tasks, &meta).await, Checkpoint::Finish);
  assert_eq!(memo_block_records(&tasks.features, &meta.id), 1);
}

#[tokio::test]
async fn a_memo_message_4_hours_old_is_sent_again_while_the_memo_stays_over_the_bound() {
  let home = tempfile::tempdir().unwrap();
  let (tasks, meta) = memo_session(home.path(), "memo-size-again").await;
  write_memo(&tasks.features, &meta.id, MEMO_BOUND_BYTES + 1);
  seed_memo_message(&tasks.features, &meta.id, Duration::hours(4)).await;

  let next = turn_end(&tasks, &meta).await;
  assert!(matches!(next, Checkpoint::Continue(_)), "a 4-hour-old message is due again: {next:?}");
  assert_eq!(memo_block_records(&tasks.features, &meta.id), 2);
}

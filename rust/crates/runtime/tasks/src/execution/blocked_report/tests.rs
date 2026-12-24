use charliebot_core::event_types;
use charliebot_store::run_records::{RunKind, RunRecord};
use serde_json::{Value, json};

use super::super::worker_run_record;
use super::UtcDateTime;
use crate::test_fixtures;

/// Against a parent whose archive holds a large history, the check reads only the archive bytes back to the first
/// report older than the run, and the read under the lock only what follows the earlier read. Neither loads the
/// parent's history.
#[tokio::test]
async fn the_blocked_report_check_reads_a_bounded_tail_of_a_large_parent_archive() {
  let home = tempfile::tempdir().unwrap();
  let tasks =
    test_fixtures::claude_tasks(&home.path().join("home"), &test_fixtures::claude_config(None));
  let features = &tasks.features;
  let store = &features.store;
  let parent =
    test_fixtures::manager_session(features, "large-parent", "fable", None, "claude-parent").await;
  let meta =
    test_fixtures::child_manager_session(features, &parent.id, "large-child", "claude-child").await;
  let report = |child: &str, outcome: &str, at: Value| {
    json!({
      "type": event_types::CHILD_REPORT,
      (event_types::CHILD_SESSION_ID): child,
      "outcome": outcome,
      "timestamp": at,
    })
  };
  let body = "x".repeat(10_000);
  let filler = json!({"type": "assistant", "content": body, "timestamp": "2026-12-01T00:00:00Z"});
  let mut old: Vec<Value> = vec![filler.clone(); 100];
  old.push(report("sibling", "completed", json!("2026-12-01T00:00:00Z")));
  // After the older report: a blocked report since the run, followed by records that must not end the walk before it.
  let since_run = [
    report(&meta.id, "blocked", json!("2026-12-03T11:30:00Z")),
    report(&meta.id, "blocked", Value::Null),
    report("sibling", "completed", json!("2026-12-03T10:55:00Z")),
    json!({"type": "agent_message", "content": "late", "timestamp": "2026-01-01T00:00:00Z"}),
  ];
  // The archive cut ends at the first newer line, so the parent's own creation facts move behind the old history.
  let path = store.chat_events_path(&parent.id);
  let own = std::fs::read_to_string(&path).unwrap();
  let lines: String = old.iter().map(|event| format!("{event}\n")).collect();
  std::fs::write(&path, format!("{lines}{own}")).unwrap();
  let run = RunRecord {
    kind: RunKind::Review,
    started_at: Some(UtcDateTime::parse("2026-12-03T11:00:00Z").unwrap()),
    ..worker_run_record(&meta.id, "run-review", "fable", None)
  };
  for event in since_run {
    store.append_chat_event(&parent.id, event).await.unwrap();
  }
  store
    .archive_events_before(&parent.id, UtcDateTime::parse("2099-01-01T00:00:00Z").unwrap())
    .await
    .unwrap()
    .expect("the parent's history is archived");
  let views = store.history_work().event_history_views;
  let walked = || store.history_fact_walk_archive_byte_count();

  assert!(tasks.adapter.read_parent_reports(&meta, &run, None).unwrap().blocked);
  assert!(walked() < 10_000, "found near the tail, read {} archive bytes", walked());

  // A run that started after that report ends the walk at the newest report older than itself.
  let later = RunRecord {
    id: "run-later".to_string(),
    started_at: Some(UtcDateTime::parse("2026-12-03T12:00:00Z").unwrap()),
    ..run.clone()
  };
  let before = walked();
  let earlier = tasks.adapter.read_parent_reports(&meta, &later, None).unwrap();
  assert!(!earlier.blocked);
  assert!(walked() - before < 10_000, "read {} archive bytes", walked() - before);

  store
    .append_chat_event(&parent.id, report(&meta.id, "blocked", json!("2026-12-03T12:30:00Z")))
    .await
    .unwrap();
  let before = walked();
  assert!(tasks.adapter.read_parent_reports(&meta, &later, Some(&earlier)).unwrap().blocked);
  assert_eq!(walked(), before, "the new report is in the live log");
  assert_eq!(store.history_work().event_history_views, views, "no history is loaded");
}

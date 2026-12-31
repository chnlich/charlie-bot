//! Tests for the per-session run-record generation that keys each activity verdict in [`crate::task_tree`].

use crate::Store;
use crate::metadata::TaskProfile;
use crate::run_records::{RunOutcome, RunOutcomeKind, run_record_text};
use crate::task_tree::TaskCaller;
use crate::task_tree::tests::{create_node, make_store, queued_run};
use crate::task_tree_state::{TaskTreeActivity, TaskTreeRow};
use serde_json::json;

fn idle() -> TaskTreeActivity {
  TaskTreeActivity {
    has_running_tasks: false,
    work_state: "idle".to_string(),
    has_queued_start: false,
  }
}

/// Start a run on the session and finish it, so the session's run record is settled.
async fn settle_run(store: &Store, session_id: &str, run_id: &str) {
  let guard = store.control_lock().await;
  store
    .register_run_locked(&guard, session_id, queued_run(session_id, run_id), None)
    .await
    .unwrap();
  store
    .record_finish_locked(guard, session_id, run_id, RunOutcome::new(RunOutcomeKind::Success))
    .await
    .unwrap();
}

async fn start_run(store: &Store, session_id: &str, run_id: &str) {
  let guard = store.control_lock().await;
  store
    .register_run_locked(&guard, session_id, queued_run(session_id, run_id), None)
    .await
    .unwrap();
}

/// The row of `session_id` in the page of `parent_id`.
fn row_of(store: &Store, parent_id: &str, session_id: &str) -> TaskTreeRow {
  let snapshot = store.task_tree_snapshot().unwrap();
  let rows = store.task_tree_page(&snapshot, Some(parent_id), true, None, 100).unwrap().rows;
  rows.iter().find(|row| row.session_id == session_id).cloned().expect("the child is in the page")
}

#[tokio::test]
async fn a_write_to_one_session_leaves_a_sibling_verdict_cached() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let root = create_node(&store, "gen-root", None, TaskProfile::Manager).await;
  let a = create_node(&store, "gen-a", Some(&root.id), TaskProfile::Manager).await;
  let b = create_node(&store, "gen-b", Some(&root.id), TaskProfile::Manager).await;
  settle_run(&store, &a.id, "a-1").await;
  settle_run(&store, &b.id, "b-1").await;

  // The page warms the activity memo for both children.
  let snapshot = store.task_tree_snapshot().unwrap();
  store.task_tree_page(&snapshot, Some(&root.id), true, None, 100).unwrap();
  assert_eq!(store.task_tree_activity(&a.id).unwrap(), idle());
  assert_eq!(store.task_tree_activity(&b.id).unwrap(), idle());

  // B's on-disk run file now holds an unsettled run. A derivation of B walks that run's history, which a memo hit does
  // not, so the walk count shows whether B's verdict was derived.
  std::fs::write(store.run_metadata_path(&b.id, "b-1"), run_record_text(&queued_run(&b.id, "b-1")))
    .unwrap();

  let b_gen = store.session_records_generation(&b.id);
  let a_gen = store.session_records_generation(&a.id);
  start_run(&store, &a.id, "a-2").await;
  assert_eq!(
    store.session_records_generation(&b.id),
    b_gen,
    "A's write leaves B's generation alone"
  );
  assert_ne!(store.session_records_generation(&a.id), a_gen, "A's write moves A's generation");

  let walks = store.history_fact_walk_count();
  assert_eq!(store.task_tree_activity(&b.id).unwrap(), idle(), "B's verdict still hits the memo");
  assert_eq!(store.history_fact_walk_count(), walks, "B's hit walks no history");
  assert_eq!(row_of(&store, &root.id, &b.id).work_state, "idle", "B's row still hits the memo");
  assert_eq!(
    store.task_tree_activity(&a.id).unwrap().work_state,
    "waiting",
    "A's verdict reflects its new run"
  );

  // The control: an invalidation of B drops its verdict, and the next read derives it from the mutated file. The
  // derivation reads the history's facts: by the walk, by the fact checkpoint that covers it, or by folding the lines
  // appended since the memo.
  let fact_reads = || {
    let work = store.history_work();
    store.history_fact_walk_count() + work.checkpoint_parses + work.folded_events
  };
  let reads = fact_reads();
  store.invalidate_cache(&b.id);
  store.task_tree_activity(&b.id).unwrap();
  assert!(fact_reads() > reads, "a derivation of B reads its history's facts");
}

#[tokio::test]
async fn a_session_that_changes_state_shows_it_on_the_next_page() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let root = create_node(&store, "live-root", None, TaskProfile::Manager).await;
  let a = create_node(&store, "live-a", Some(&root.id), TaskProfile::Manager).await;
  let descendant = create_node(&store, "live-descendant", Some(&a.id), TaskProfile::Worker).await;
  let row = row_of(&store, &root.id, &a.id);
  assert_eq!((row.work_state.as_str(), row.running_descendant_count), ("idle", 0));

  start_run(&store, &a.id, "live-run").await;
  let row = row_of(&store, &root.id, &a.id);
  assert_eq!((row.work_state.as_str(), row.running_descendant_count), ("waiting", 0));

  let pid = std::process::id();
  let pid_start = charliebot_core::proc_identity::read_pid_stat(pid).unwrap().pid_start;
  store.record_launch(&a.id, "live-run", pid, &pid_start).await.unwrap();
  let row = row_of(&store, &root.id, &a.id);
  assert_eq!((row.work_state.as_str(), row.running_descendant_count), ("running", 0));

  start_run(&store, &descendant.id, "descendant-run").await;
  store.record_launch(&descendant.id, "descendant-run", pid, &pid_start).await.unwrap();
  let row = row_of(&store, &root.id, &a.id);
  assert_eq!((row.work_state.as_str(), row.running_descendant_count), ("running", 1));

  let guard = store.control_lock().await;
  store
    .record_finish_locked(guard, &a.id, "live-run", RunOutcome::new(RunOutcomeKind::Success))
    .await
    .unwrap();
  let row = row_of(&store, &root.id, &a.id);
  assert_eq!((row.work_state.as_str(), row.running_descendant_count), ("idle", 1));

  let guard = store.control_lock().await;
  store
    .record_finish_locked(
      guard,
      &descendant.id,
      "descendant-run",
      RunOutcome::new(RunOutcomeKind::Success),
    )
    .await
    .unwrap();
  let row = row_of(&store, &root.id, &a.id);
  assert_eq!((row.work_state.as_str(), row.running_descendant_count), ("idle", 0));
}

#[tokio::test]
async fn a_verdict_derived_before_a_write_to_its_session_is_not_stored() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let node = create_node(&store, "stale-verdict", None, TaskProfile::Manager).await;
  let derived_at = store.session_records_generation(&node.id);

  // A write lands while the verdict is derived: its generation moves on before the verdict is stored.
  start_run(&store, &node.id, "during").await;
  store.memoize_activity(&node.id, None, derived_at, idle());
  assert!(
    !store.activity_cache.lock().unwrap().contains_key(&node.id),
    "a stale derivation is not stored"
  );

  store.memoize_activity(&node.id, None, store.session_records_generation(&node.id), idle());
  assert!(
    store.activity_cache.lock().unwrap().contains_key(&node.id),
    "a current derivation is stored"
  );
}

#[tokio::test]
async fn a_recovery_idle_fill_returns_the_derived_row_and_a_later_run_write_misses() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let root = create_node(&store, "fill-root", None, TaskProfile::Manager).await;
  let child = create_node(&store, "fill-child", Some(&root.id), TaskProfile::Manager).await;
  settle_run(&store, &child.id, "settled").await;
  crate::task_tree::tests::append(
    &store,
    &child.id,
    json!({"type": "task_closed", "outcome": "completed"}),
  )
  .await;

  // What the startup walk records for a node it skips: idle, keyed on the current generation and
  // history identity. The memo then answers without reading the node's run records.
  store.note_recovery_idle(&child.id);
  let record_reads = store.run_record_read_count();
  assert_eq!(store.task_tree_activity(&child.id).unwrap(), idle());
  assert_eq!(
    store.run_record_read_count(),
    record_reads,
    "the filled verdict reads no run records"
  );
  let filled = row_of(&store, &root.id, &child.id);
  assert_eq!(filled.task_state, "completed");

  // The same row derived from the run records, with the fill dropped. A run-record write moves the
  // page's generation too, so the next page re-derives the row rather than serving its memo.
  store.invalidate_cache(&child.id);
  start_run(&store, &root.id, "page-poke").await;
  assert_eq!(row_of(&store, &root.id, &child.id), filled, "fill and derivation agree");

  // A run record written after the fill moves the generation, so the next read derives the run.
  start_run(&store, &child.id, "after-start").await;
  let pid = std::process::id();
  let pid_start = charliebot_core::proc_identity::read_pid_stat(pid).unwrap().pid_start;
  store.record_launch(&child.id, "after-start", pid, &pid_start).await.unwrap();
  assert_eq!(store.task_tree_activity(&child.id).unwrap().work_state, "running");
}

#[tokio::test]
async fn invalidation_and_deletion_leave_no_stale_verdict_for_the_session() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let root = create_node(&store, "del-root", None, TaskProfile::Manager).await;
  let doomed = create_node(&store, "del-doomed", Some(&root.id), TaskProfile::Manager).await;
  let kept = create_node(&store, "del-kept", Some(&root.id), TaskProfile::Manager).await;
  assert_eq!(store.task_tree_activity(&doomed.id).unwrap(), idle());
  assert_eq!(store.task_tree_activity(&kept.id).unwrap(), idle());

  let gen_before = store.session_records_generation(&doomed.id);
  store.invalidate_cache(&doomed.id);
  assert_ne!(store.session_records_generation(&doomed.id), gen_before);
  assert!(
    !store.activity_cache.lock().unwrap().contains_key(&doomed.id),
    "invalidation evicts the verdict"
  );
  assert!(
    store.activity_cache.lock().unwrap().contains_key(&kept.id),
    "another session keeps its verdict"
  );

  // A deletion of the empty node removes the session and leaves it no verdict.
  assert!(store.delete_permanently(&doomed.id, TaskCaller::Operator).await.unwrap());
  assert!(
    !store.activity_cache.lock().unwrap().contains_key(&doomed.id),
    "deletion leaves no verdict"
  );
  assert_ne!(store.session_records_generation(&doomed.id), gen_before);
  assert_eq!(store.task_tree_activity(&kept.id).unwrap(), idle());
}

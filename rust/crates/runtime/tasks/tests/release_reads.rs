//! What a user send, a move and an agent start wait for after they give the control lock up: the fsyncs of the logs
//! they wrote or decided on, and no other. Each case holds one log's fsync by signal.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use charliebot_core::{event_types, text_repr};
use charliebot_store::compact::CompactValue;
use charliebot_store::metadata::{TaskProfile, UtcDateTime};
use charliebot_store::run_records::{RunKind, RunOutcomeKind, RunRecord};
use charliebot_store::write_faults::{self, SyncHold};
use charliebot_store::{PatchTask, StoreResult, StructuralBlockers, TaskCaller, control_events};
use charliebot_tasks::session_archive::{interleave, point};
use charliebot_tasks::test_support::recovery_support::{
  BACKEND_ID, Stack, script_run_spec, synthetic_run,
};
use futures_util::future::BoxFuture;
use nix::errno::Errno;
use serde_json::{Value, json};
use tokio::task::JoinHandle;

#[derive(Clone, Copy, Debug)]
enum Op {
  Send,
  Move,
  Start,
}

/// Two managers and, under the first, a worker and a manager. `unrelated` shares no line with any of them.
struct Tree {
  stack: Arc<Stack>,
  unrelated: String,
  parent: String,
  other_parent: String,
  worker: String,
  child: String,
  /// The id of the worker's pending input.
  input: String,
}

async fn tree() -> anyhow::Result<Tree> {
  let stack = Stack::start("exit 0").await?;
  let node = async |name: &str, parent: Option<&str>, profile| {
    let spec = (profile == TaskProfile::Worker).then(script_run_spec);
    anyhow::Ok(stack.node(name, parent, profile, spec).await?.id)
  };
  let unrelated = node("unrelated", None, TaskProfile::Manager).await?;
  let parent = node("parent", None, TaskProfile::Manager).await?;
  let other_parent = node("other-parent", None, TaskProfile::Manager).await?;
  let worker = node("worker", Some(&parent), TaskProfile::Worker).await?;
  let child = node("child", Some(&parent), TaskProfile::Manager).await?;
  // The worker's start below takes this input.
  let input =
    stack.dispatch.admit_input(&worker, event_types::USER, "Do it.", "user", json!({})).await?;
  let input = input.get("id").and_then(CompactValue::as_str).expect("the input id").to_string();
  Ok(Tree { stack: Arc::new(stack), unrelated, parent, other_parent, worker, child, input })
}

/// Hold the fsync of `session_id`'s log and leave `event` in it, unconfirmed.
async fn hold_one_line(
  stack: &Arc<Stack>,
  session_id: &str,
  event: Value,
) -> (SyncHold, JoinHandle<StoreResult<()>>) {
  let hold =
    write_faults::hold_append_syncs(stack.store(), &stack.store().chat_events_path(session_id));
  let (stack, session_id) = (Arc::clone(stack), session_id.to_string());
  let append =
    tokio::spawn(
      async move { stack.store().append_chat_event(&session_id, event).await.map(drop) },
    );
  until(|| hold.reached()).await;
  (hold, append)
}

/// An event that decides nothing.
fn held_event() -> Value {
  json!({"type": "assistant", "content": "held"})
}

/// Poll until `condition` holds. The bound only ends a hung test.
async fn until(condition: impl Fn() -> bool) {
  let poll = async {
    while !condition() {
      tokio::time::sleep(Duration::from_millis(5)).await;
    }
  };
  tokio::time::timeout(Duration::from_secs(120), poll).await.expect("the condition holds");
}

fn run(tree: &Tree, op: Op, target: String) -> BoxFuture<'static, ()> {
  let stack = Arc::clone(&tree.stack);
  let new_parent = tree.other_parent.clone();
  Box::pin(async move {
    match op {
      Op::Send => {
        stack
          .dispatch
          .admit_input(&target, event_types::USER, "Hello.", "user", json!({}))
          .await
          .expect("the send");
      }
      Op::Move => {
        let patch = PatchTask { task_parent_id: Some(Some(new_parent)), ..PatchTask::default() };
        stack
          .store()
          .patch_task(&target, patch, TaskCaller::Operator, &*stack.dispatch)
          .await
          .expect("the move");
      }
      Op::Start => {
        let decision = stack.dispatch.dispatch_pending(&target).await.expect("the dispatch");
        assert_eq!(decision["launch"], true, "{decision}");
        until(|| {
          stack.run_records(&target).expect("the runs read").iter().any(|run| run.pid.is_some())
        })
        .await;
      }
    }
  })
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "integration"]
async fn a_send_a_move_and_a_start_do_not_wait_for_an_unrelated_log() -> anyhow::Result<()> {
  let tree = tree().await?;
  let (hold, append) = hold_one_line(&tree.stack, &tree.unrelated, held_event()).await;
  for (op, target) in [(Op::Send, &tree.parent), (Op::Move, &tree.child), (Op::Start, &tree.worker)]
  {
    // Spawned, because a wait for the disk blocks its own task and a timeout there would never fire.
    let done = tokio::spawn(run(&tree, op, target.clone()));
    tokio::time::timeout(Duration::from_secs(60), done)
      .await
      .unwrap_or_else(|_| panic!("{op:?} waits for an unrelated log"))?;
  }
  // A manager's process is recorded by its turn's task, and the native anchor follows the release of that record.
  let manager = &tree.other_parent;
  tree.stack.dispatch.admit_input(manager, event_types::USER, "Go.", "user", json!({})).await?;
  tree.stack.dispatch.dispatch_pending(manager).await?;
  until(|| {
    let meta = tree.stack.store().read_metadata_fresh(manager).expect("the metadata reads");
    meta.expect("the node").native_prompt_hash.is_some()
  })
  .await;
  assert!(!append.is_finished(), "the fsync is still held");
  drop(hold);
  Ok(append.await??)
}

/// Each operation decides on a line of another session: it does not end before that line is on disk.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "integration"]
async fn an_operation_waits_for_the_logs_of_other_sessions_that_it_decides_on() -> anyhow::Result<()>
{
  // The start reads the parent's task state, the move the new parent's, and a send to a closed task the chain above it.
  for (op, held_is_new_parent, closed) in
    [(Op::Start, false, false), (Op::Move, true, false), (Op::Send, false, true)]
  {
    let tree = tree().await?;
    if closed {
      tree.stack.close(&tree.child, "close-child").await?;
    }
    let held = if held_is_new_parent { &tree.other_parent } else { &tree.parent };
    let (hold, append) = hold_one_line(&tree.stack, held, held_event()).await;
    let path = tree.stack.store().chat_events_path(held);
    let waits = write_faults::queued_sync_waits(tree.stack.store(), &path);
    let target = if matches!(op, Op::Start) { &tree.worker } else { &tree.child };
    let done = tokio::spawn(run(&tree, op, target.clone()));
    until(|| write_faults::queued_sync_waits(tree.stack.store(), &path) > waits).await;
    assert!(!done.is_finished(), "{op:?} ended before the line it read was on disk");
    drop(hold);
    done.await?;
    append.await??;
  }
  Ok(())
}

/// The worker's latest run is a successful review, so its next start reads the parent for a blocked report.
async fn finish_a_review(tree: &Tree) -> anyhow::Result<()> {
  let (stack, worker) = (&tree.stack, &tree.worker);
  stack.queue_run(worker, "run-work", RunKind::Work).await?;
  stack.record_terminal(worker, "run-work", RunOutcomeKind::Success).await?;
  // The id of a work run's first review, under which a continuation looks it up.
  let review_id = control_events::stable_run_id(worker, "review:run-work:1");
  let review = RunRecord {
    review_of_run_id: Some("run-work".to_string()),
    started_at: Some(UtcDateTime::parse("2026-12-01T00:00:00Z")?),
    backend: Some(BACKEND_ID.to_string()),
    ..synthetic_run(worker, &review_id, RunKind::Review)
  };
  stack.register(review).await?;
  stack.record_terminal(worker, &review_id, RunOutcomeKind::Success).await?;
  Ok(())
}

/// Moves `session_id`'s guard reads into the test: `once` runs in the first of them, which the move makes before it
/// takes the control lock.
struct BeforeTheLock {
  stack: Arc<Stack>,
  once: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl StructuralBlockers for BeforeTheLock {
  fn pending_input_blockers(&self, session_id: &str) -> StoreResult<Vec<String>> {
    if let Some(once) = self.once.lock().expect("the action").take() {
      once();
    }
    self.stack.dispatch.pending_input_blockers(session_id)
  }

  fn undelivered_report_blockers(&self, session_id: &str) -> StoreResult<Vec<String>> {
    self.stack.dispatch.undelivered_report_blockers(session_id)
  }
}

/// An operation reads a line before it takes the control lock, and the fsync of that line fails before the take: the
/// operation fails, and no run is launched from what it read.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "integration"]
async fn a_line_rolled_back_between_a_read_and_the_lock_fails_the_operation() -> anyhow::Result<()>
{
  for op in [Op::Start, Op::Send, Op::Move] {
    let tree = tree().await?;
    match op {
      Op::Start => finish_a_review(&tree).await?,
      Op::Send => tree.stack.close(&tree.child, "close-child").await?,
      Op::Move => {}
    }
    let held = if matches!(op, Op::Move) { &tree.other_parent } else { &tree.parent };
    let path = tree.stack.store().chat_events_path(held);
    let _fault =
      write_faults::inject_append_sync_fault(tree.stack.store(), &path, 1, Errno::EIO as i32);
    let report = json!({
      "type": event_types::CHILD_REPORT,
      "id": "report-that-is-rolled-back",
      "child_session_id": tree.worker,
      "outcome": "blocked",
      "timestamp": "2100-01-01T00:00:00Z",
    });
    let (hold, append) = hold_one_line(&tree.stack, held, report).await;

    match op {
      Op::Start => {
        let request = format!("dispatch:{}", text_repr::sha256_hex(&tree.input));
        let run_id = control_events::stable_run_id(&tree.worker, &request);
        // The start takes its run's lock after its read of the parent and before the control lock.
        let run_lock = tree.stack.store().run_lock(&tree.worker, &run_id).await;
        let start = tokio::spawn({
          let (stack, worker) = (Arc::clone(&tree.stack), tree.worker.clone());
          async move { stack.dispatch.dispatch_pending(&worker).await }
        });
        until(|| write_faults::run_lock_waited(tree.stack.store(), &tree.worker, &run_id)).await;
        drop(hold);
        assert!(append.await?.is_err());
        drop(run_lock);
        assert!(start.await?.is_err(), "the start succeeds");
        assert_eq!(tree.stack.run_records(&tree.worker)?.len(), 2, "no run is registered");
        // The next start reads the parent again, finds no report, and continues the review.
        let next = tree.stack.dispatch.dispatch_pending(&tree.worker).await?;
        assert_eq!(next["launch"], true, "{next}");
        let runs = tree.stack.run_records(&tree.worker)?;
        let new = runs.iter().find(|run| run.id == run_id).expect("the new run");
        assert_eq!(new.kind, RunKind::Review);
      }
      Op::Send => {
        interleave::hold(point::INPUT_BEFORE_ADMISSION, &tree.child, move || {
          Box::pin(async move {
            drop(hold);
            assert!(append.await.expect("the append task").is_err());
          })
        });
        let sent = tree
          .stack
          .dispatch
          .admit_input(&tree.child, event_types::USER, "Hello.", "user", json!({}))
          .await;
        assert!(sent.is_err(), "the send succeeds");
      }
      Op::Move => {
        let guards = BeforeTheLock {
          stack: Arc::clone(&tree.stack),
          once: Mutex::new(Some(Box::new(move || {
            drop(hold);
            while !append.is_finished() {
              std::thread::sleep(Duration::from_millis(5));
            }
          }))),
        };
        let patch = PatchTask {
          task_parent_id: Some(Some(tree.other_parent.clone())),
          ..PatchTask::default()
        };
        let moved =
          tree.stack.store().patch_task(&tree.child, patch, TaskCaller::Operator, &guards).await;
        assert!(moved.is_err(), "the move succeeds");
      }
    }
  }
  Ok(())
}

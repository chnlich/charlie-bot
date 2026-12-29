//! A worker's report reaches its parent when the first wake fails, and the startup replay starts the review that a
//! restart cut off. The launches are held, so a registered run stays queued and no backend runs.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use charliebot_core::event_types;
use charliebot_store::metadata::{SessionMetadata, TaskProfile, TaskSpec, TaskType};
use charliebot_store::run_records::{RunKind, RunRecord};
use charliebot_store::{ChatEvent, CompactValue, CreateTask, StoreError, StoreResult, TaskCaller};
use futures_util::future::BoxFuture;
use serde_json::{Map, json};

use super::UtcDateTime;
use crate::dispatch::DispatchExecutor;
use crate::recovery::{PassCounters, replay_followups};
use crate::task_runtime::TaskRuntime;
use crate::test_fixtures;

const WORK_RUN: &str = "run-work";

/// Fails its first launch, then answers as a launch that started nothing.
#[derive(Default)]
struct FailsOnce(AtomicUsize);

impl DispatchExecutor for FailsOnce {
  fn launch<'a>(
    &'a self,
    _session_id: &'a str,
    _pending_inputs: &'a [ChatEvent],
    _launch_run_id: Option<&'a str>,
  ) -> BoxFuture<'a, StoreResult<Option<String>>> {
    let call = self.0.fetch_add(1, Ordering::SeqCst);
    Box::pin(async move {
      if call == 0 {
        return Err(StoreError::new("synthetic launch failure"));
      }
      Ok(None)
    })
  }
}

struct Fixture {
  _home: tempfile::TempDir,
  tasks: Arc<TaskRuntime>,
  parent_id: String,
  worker: SessionMetadata,
  work: RunRecord,
}

impl Fixture {
  /// An implement worker without a repository under a manager, its one work run registered and ended with `outcome`.
  async fn new(request_id: &str, outcome: &str) -> Fixture {
    let home = tempfile::tempdir().unwrap();
    let login = home.path().join("login");
    test_fixtures::write_login(&login);
    let tasks = test_fixtures::claude_tasks(
      &home.path().join("home"),
      &test_fixtures::claude_config(Some(&login)),
    );
    tasks.adapter.let_go_launches().await.unwrap();
    tasks.features.services.startup_stop.mark_ready();
    let store = &tasks.features.store;
    let parent = test_fixtures::manager_session(
      &tasks.features,
      &format!("{request_id}-parent"),
      "fable",
      None,
      "claude-parent-wake",
    )
    .await;
    let spec = TaskSpec {
      goal: "Synthetic work on host files.".to_string(),
      task_type: Some(TaskType::Implement),
      ..TaskSpec::default()
    };
    let worker = store
      .create_task(
        CreateTask {
          request_id: request_id.to_string(),
          task_parent_id: Some(parent.id.clone()),
          profile: TaskProfile::Worker,
          task: Some(spec),
          name: Some("Synthetic worker".to_string()),
          backend: Some("fable".to_string()),
          group: None,
          session_id: None,
        },
        TaskCaller::System,
        Map::new(),
      )
      .await
      .unwrap();
    let work = RunRecord {
      kind: RunKind::Work,
      started_at: Some(UtcDateTime::parse("2026-12-17T10:00:00Z").unwrap()),
      ..super::worker_run_record(&worker.id, WORK_RUN, "fable", None)
    };
    let guard = store.control_lock().await;
    store.register_run_locked(&guard, &worker.id, work.clone(), None).await.unwrap();
    drop(guard);
    store
      .append_chat_event(
        &worker.id,
        json!({"type":"run_finished","run_id":WORK_RUN,"outcome":outcome}),
      )
      .await
      .unwrap();
    Fixture { _home: home, tasks, parent_id: parent.id, worker, work }
  }

  /// Installs the parent's executor whose first launch fails, and stops the clock.
  fn fail_first_wake(&self) -> Arc<FailsOnce> {
    let executor = Arc::new(FailsOnce::default());
    self.tasks.dispatch.set_executor(Some(executor.clone()));
    tokio::time::pause();
    executor
  }

  /// Passes one retry period, then checks that the retry woke the parent and that it holds one report.
  async fn assert_woken_once(&self, executor: &FailsOnce) {
    assert_eq!(executor.0.load(Ordering::SeqCst), 1, "the first wake");
    tokio::time::sleep(Duration::from_secs(10 * 60)).await;
    assert_eq!(executor.0.load(Ordering::SeqCst), 2, "one retry, which succeeds");
    assert_eq!(self.outcomes().len(), 1);
  }

  /// The outcomes of the child reports that the parent holds.
  fn outcomes(&self) -> Vec<String> {
    self
      .tasks
      .features
      .store
      .load_all_facts(&self.parent_id)
      .unwrap()
      .iter()
      .filter(|event| {
        event.get("type").and_then(CompactValue::as_str) == Some(event_types::CHILD_REPORT)
      })
      .map(|event| event.get("outcome").and_then(CompactValue::as_str).unwrap().to_string())
      .collect()
  }

  async fn replay(&self) {
    replay_followups(
      &self.tasks.features,
      &self.tasks.adapter,
      &self.worker.id,
      &mut PassCounters::default(),
      &self.tasks.features.store.list_run_records_sync(&self.worker.id).unwrap(),
      None,
      None,
    )
    .await
    .unwrap();
  }

  fn review_count(&self) -> usize {
    let runs = self.tasks.features.store.list_run_records_sync(&self.worker.id).unwrap();
    runs.iter().filter(|run| run.kind == RunKind::Review).count()
  }
}

#[tokio::test]
async fn a_failed_wake_for_a_worker_failure_is_retried_and_the_worker_is_archived() {
  let fixture = Fixture::new("wake-failure", "failed").await;
  let executor = fixture.fail_first_wake();
  fixture
    .tasks
    .adapter
    .report_failure_to_parent(&fixture.worker.id, &fixture.work, "failed", Some("boom"))
    .await
    .unwrap();
  assert_eq!(fixture.tasks.features.store.task_state(&fixture.worker.id).unwrap(), "archived");
  fixture.assert_woken_once(&executor).await;
}

#[tokio::test]
async fn a_failed_wake_for_a_long_wait_is_retried() {
  let fixture = Fixture::new("wake-wait", "success").await;
  let executor = fixture.fail_first_wake();
  let held_since = UtcDateTime::parse("2026-12-17T10:00:00Z").unwrap();
  let now = UtcDateTime::parse("2026-12-17T11:00:00Z").unwrap();
  fixture
    .tasks
    .adapter
    .report_long_wait(now, &fixture.worker.id, &fixture.work, held_since, "low disk")
    .await
    .unwrap();
  fixture.assert_woken_once(&executor).await;
}

#[tokio::test]
async fn a_failed_wake_for_a_withheld_start_is_retried() {
  let fixture = Fixture::new("wake-withheld", "success").await;
  let executor = fixture.fail_first_wake();
  fixture
    .tasks
    .adapter
    .record_launch_withheld(&fixture.worker, &fixture.work, "synthetic refusal")
    .await
    .unwrap();
  fixture.assert_woken_once(&executor).await;
}

#[tokio::test]
async fn a_failed_wake_for_a_sequence_report_is_retried() {
  let fixture = Fixture::new("wake-sequence", "success").await;
  let executor = fixture.fail_first_wake();
  fixture
    .tasks
    .dispatch
    .deliver_child_report(
      &fixture.worker.id,
      json!({"id": "synthetic-iteration"}).into(),
      "completed",
      "iteration 1",
      None,
      Some(&fixture.parent_id),
    )
    .await
    .unwrap();
  fixture.assert_woken_once(&executor).await;
}

#[tokio::test]
async fn the_replay_starts_one_review_for_a_worker_without_a_repository() {
  let fixture = Fixture::new("replay-review", "success").await;
  fixture.replay().await;
  fixture.replay().await;
  assert_eq!(fixture.review_count(), 1);
}

#[tokio::test]
async fn the_replay_starts_no_review_for_a_closed_task() {
  let fixture = Fixture::new("replay-closed", "success").await;
  fixture
    .tasks
    .completion
    .archive_subtree(
      &fixture.worker.id,
      Some("close"),
      "done",
      &[],
      &[],
      &crate::completion::ArchiveAuthority::Operator,
    )
    .await
    .unwrap();
  fixture.replay().await;
  assert_eq!(fixture.review_count(), 0);
}

#[tokio::test]
async fn the_replay_sends_a_declared_blocker_instead_of_starting_a_review() {
  let fixture = Fixture::new("replay-blocked", "success").await;
  let run_dir = fixture.tasks.features.store.run_dir(&fixture.worker.id, WORK_RUN);
  std::fs::create_dir_all(&run_dir).unwrap();
  std::fs::write(
    run_dir.join(charliebot_store::run_conclusion::REPORT_FILE_NAME),
    "BLOCKED: approve the login\n",
  )
  .unwrap();
  fixture.replay().await;
  assert_eq!(fixture.outcomes(), ["blocked"]);
  assert_eq!(fixture.review_count(), 0);
}

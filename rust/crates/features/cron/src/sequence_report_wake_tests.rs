//! The parent of a scheduled sequence hears of its report when the first wake fails.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use charliebot_store::{ChatEvent, StoreError, StoreResult};
use charliebot_tasks::completion::SequenceCloseOutcome;
use charliebot_tasks::dispatch::DispatchExecutor;
use futures_util::future::BoxFuture;
use serde_json::json;

use crate::config::ScheduledTaskConfig;
use crate::sequence_controller::deliver_boundary_report;
use crate::test_support::{feature_context, manager};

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

#[tokio::test]
async fn a_failed_wake_for_a_scheduled_sequence_report_is_retried() {
  let (_home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let parent = manager(&features, "synthetic-wake-parent").await.unwrap();
  let leaf = manager(&features, "synthetic-wake-leaf").await.unwrap();
  let task: ScheduledTaskConfig =
    serde_json::from_value(json!({"name": "synthetic-wake", "cron": "0 3 * * *"})).unwrap();
  let adapter = Arc::clone(&tasks.adapter);
  let tree = charliebot_tasks::recovery::sequence_tree(&features, &adapter).unwrap();
  let executor = Arc::new(FailsOnce::default());
  tasks.dispatch.set_executor(Some(executor.clone()));
  tokio::time::pause();

  deliver_boundary_report(
    &tree,
    &leaf.id,
    &parent.id,
    &task,
    "2026-10-21T03:00:00-07:00",
    SequenceCloseOutcome::Blocked,
    "synthetic summary",
  )
  .await
  .unwrap();
  assert_eq!(executor.0.load(Ordering::SeqCst), 1);
  tokio::time::sleep(Duration::from_secs(10 * 60)).await;
  assert_eq!(executor.0.load(Ordering::SeqCst), 2);
  assert_eq!(tasks.dispatch.pending_inputs(&parent.id).unwrap().len(), 1);
}

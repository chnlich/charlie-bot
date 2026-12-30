//! The test doubles of the failure wake and the dispatch: a handler that fails on request and executors that record or
//! hold turns.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use charliebot_services::hooks::FeatureContext;
use charliebot_services::{HookError, RuntimeHooks};
use charliebot_store::{ChatEvent, CompactValue, StoreResult};
use charliebot_tasks::dispatch::DispatchExecutor;
use charliebot_tasks::task_runtime::TaskRuntime;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value};
use tokio::sync::Notify;

/// The memory reader is the one a real manager turn needs to start.
pub(super) fn register(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  charliebot_tasks::test_support::empty_memory::register(registry)?;
  registry
    .scheduled_handler("scripted_failure_synthetic_handler", scripted_failure_synthetic_handler)
}

/// The file, in a profile home, whose text `scripted_failure_synthetic_handler` fails with.
pub const SCRIPTED_FAILURE_FILE: &str = "scripted-failure.txt";

/// Fails with the text in [`SCRIPTED_FAILURE_FILE`] of its profile home, and succeeds when that file is empty or absent.
fn scripted_failure_synthetic_handler(
  features: Arc<FeatureContext>,
  _args: Map<String, Value>,
) -> BoxFuture<'static, anyhow::Result<String>> {
  Box::pin(async move {
    let home = features.config.get()?.charliebot_home.clone();
    let text = std::fs::read_to_string(home.join(SCRIPTED_FAILURE_FILE)).unwrap_or_default();
    let text = text.trim();
    if text.is_empty() {
      Ok("scripted synthetic result".to_string())
    } else {
      Err(anyhow::anyhow!("{text}"))
    }
  })
}

/// One turn that a [`RecordingExecutor`] recorded: the session it woke and the input events it carried.
#[derive(Clone, Debug)]
pub struct RecordedTurn {
  pub session_id: String,
  pub input_ids: Vec<String>,
  pub contents: Vec<String>,
}

/// A dispatch executor that records each launch as one turn and starts no process. It answers with the run id it was
/// given, or one it mints, so the dispatcher reads a launch.
#[derive(Clone, Default)]
pub struct RecordingExecutor {
  turns: Arc<Mutex<Vec<RecordedTurn>>>,
  minted: Arc<AtomicUsize>,
}

impl RecordingExecutor {
  /// The turns recorded so far, in launch order.
  pub fn turns(&self) -> Vec<RecordedTurn> {
    self.turns.lock().expect("the turn record is not poisoned").clone()
  }
}

impl DispatchExecutor for RecordingExecutor {
  fn launch<'a>(
    &'a self,
    session_id: &'a str,
    pending_inputs: &'a [ChatEvent],
    launch_run_id: Option<&'a str>,
  ) -> BoxFuture<'a, StoreResult<Option<String>>> {
    Box::pin(async move {
      let field = |name: &str| {
        pending_inputs
          .iter()
          .map(|event| {
            event.get(name).and_then(CompactValue::as_str).unwrap_or_default().to_string()
          })
          .collect::<Vec<_>>()
      };
      self.turns.lock().expect("the turn record is not poisoned").push(RecordedTurn {
        session_id: session_id.to_string(),
        input_ids: field("id"),
        contents: field("content"),
      });
      let run_id = match launch_run_id {
        Some(run_id) => run_id.to_string(),
        None => format!("synthetic-turn-{}", self.minted.fetch_add(1, Ordering::SeqCst)),
      };
      Ok(Some(run_id))
    })
  }
}

/// Install a [`RecordingExecutor`] on `tasks` and return it, so a test reads each wake as one turn.
pub fn record_turns(tasks: &TaskRuntime) -> RecordingExecutor {
  let recorder = RecordingExecutor::default();
  tasks.dispatch.set_executor(Some(Arc::new(recorder.clone())));
  recorder
}

/// A dispatch executor whose launch marks `started` and then never answers, so a fire's dispatch stays in flight for a
/// test to cut. The held launch ends only when its task is aborted.
#[derive(Clone, Default)]
pub struct HeldExecutor {
  started: Arc<Notify>,
}

impl HeldExecutor {
  /// Waits until a launch has started. A start before the wait keeps its permit.
  pub async fn started(&self) {
    self.started.notified().await;
  }
}

impl DispatchExecutor for HeldExecutor {
  fn launch<'a>(
    &'a self,
    _session_id: &'a str,
    _pending_inputs: &'a [ChatEvent],
    _launch_run_id: Option<&'a str>,
  ) -> BoxFuture<'a, StoreResult<Option<String>>> {
    Box::pin(async move {
      self.started.notify_one();
      std::future::pending::<StoreResult<Option<String>>>().await
    })
  }
}

/// Install a [`HeldExecutor`] on `tasks` and return it, so a test holds a fire's dispatch in flight.
pub fn hold_launches(tasks: &TaskRuntime) -> HeldExecutor {
  let held = HeldExecutor::default();
  tasks.dispatch.set_executor(Some(Arc::new(held.clone())));
  held
}

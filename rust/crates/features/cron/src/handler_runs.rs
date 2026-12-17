use std::collections::HashSet;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use charliebot_services::StartupStop;
use futures_util::future::BoxFuture;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::Instant;

#[derive(Default)]
struct State {
  running: HashSet<String>,
  tasks: Vec<Tracked>,
  /// Set when a stop begins. No run starts after it, and a detached run is refused.
  stopping: bool,
}

/// A task the runs track. `on_abort` undoes what a scheduled run began when the stop aborts it; a run that finishes,
/// and a detached run, has none.
struct Tracked {
  handle: JoinHandle<()>,
  on_abort: Option<BoxFuture<'static, Result<()>>>,
}

#[derive(Clone, Default)]
pub(super) struct HandlerRuns(Arc<Mutex<State>>);

impl HandlerRuns {
  pub(super) fn is_running(&self, name: &str) -> bool {
    self.0.lock().expect("scheduled handler runs mutex is not poisoned").running.contains(name)
  }

  /// Starts `run` under `name`, unless a stop began or `name` already runs. When the stop aborts the run, `on_abort`
  /// runs once the run is gone; a run that finishes does not run it.
  pub(super) fn start<F, U>(&self, name: String, run: F, on_abort: U) -> bool
  where
    F: Future<Output = ()> + Send + 'static,
    U: Future<Output = Result<()>> + Send + 'static,
  {
    let mut state = self.0.lock().expect("scheduled handler runs mutex is not poisoned");
    if state.stopping || !state.running.insert(name.clone()) {
      return false;
    }
    let active = Arc::clone(&self.0);
    let handle = tokio::spawn(async move {
      let _in_flight = InFlight { active, name };
      run.await;
    });
    let on_abort: BoxFuture<'static, Result<()>> = Box::pin(on_abort);
    state.tasks.push(Tracked { handle, on_abort: Some(on_abort) });
    true
  }

  /// Runs `run` on a task of its own and waits for its output. The task outlives a caller that stops waiting, as a
  /// scheduled fire does, until `stop` ends it. The run does not mark its name running. A run asked for once the
  /// startup stop began does not start: the caller gets the stopping error and can ask again at the next start.
  pub(super) async fn run_detached<T>(
    &self,
    startup_stop: &StartupStop,
    run: impl Future<Output = Result<T>> + Send + 'static,
  ) -> Result<T>
  where
    T: Send + 'static,
  {
    let (output, received) = oneshot::channel();
    {
      let mut state = self.0.lock().expect("scheduled handler runs mutex is not poisoned");
      if state.stopping || startup_stop.is_cancelled() {
        bail!("the server is stopping, so the scheduled handler run did not start");
      }
      let handle = tokio::spawn(async move {
        let result = run.await;
        if let Err(error) = &result {
          tracing::error!(error = %format!("{error:#}"), "detached_run_failed");
        }
        if output.send(result).is_err() {
          tracing::info!("detached_run_caller_left");
        }
      });
      state.tasks.push(Tracked { handle, on_abort: None });
    }
    received.await.map_err(|_| anyhow!("the detached run ended without an output"))?
  }

  pub(super) async fn reap_finished(&self) -> Result<()> {
    let finished = {
      let mut state = self.0.lock().expect("scheduled handler runs mutex is not poisoned");
      let tasks = std::mem::take(&mut state.tasks);
      let (finished, pending): (Vec<_>, Vec<_>) = tasks.into_iter().partition(|run| run.handle.is_finished());
      state.tasks = pending;
      finished
    };
    let mut failures = Vec::new();
    for run in finished {
      if let Err(error) = run.handle.await {
        failures.push(error.to_string());
      }
    }
    if !failures.is_empty() {
      bail!("scheduled handler task failures: {}", failures.join("; "));
    }
    Ok(())
  }

  /// Stops the runs. No run starts from here on. A run that finishes within `grace` ends normally; a run still going
  /// then is aborted, which drops its future and so the work it holds, and then its `on_abort` runs. A run that was
  /// aborted is not a failure.
  pub(super) async fn stop(&self, grace: Duration) -> Result<()> {
    let tasks = {
      let mut state = self.0.lock().expect("scheduled handler runs mutex is not poisoned");
      state.stopping = true;
      std::mem::take(&mut state.tasks)
    };
    let deadline = Instant::now() + grace;
    let mut failures = Vec::new();
    let mut still_going = Vec::new();
    for mut run in tasks {
      match tokio::time::timeout_at(deadline, &mut run.handle).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => failures.push(error.to_string()),
        Err(_elapsed) => still_going.push(run),
      }
    }
    if !still_going.is_empty() {
      tracing::warn!(count = still_going.len(), grace = ?grace, "scheduled_handler_runs_aborted");
      for run in &still_going {
        run.handle.abort();
      }
      for Tracked { handle, on_abort } in still_going {
        match handle.await {
          Ok(()) => {}
          Err(error) if error.is_cancelled() => {
            if let Some(undo) = on_abort
              && let Err(undo_error) = undo.await
            {
              failures.push(format!("undo of an aborted run failed: {undo_error:#}"));
            }
          }
          Err(error) => failures.push(error.to_string()),
        }
      }
    }
    if !failures.is_empty() {
      bail!("scheduled handler task failures while stopping: {}", failures.join("; "));
    }
    Ok(())
  }

  #[cfg(test)]
  pub(super) fn has_running(&self) -> bool {
    !self.0.lock().expect("scheduled handler runs mutex is not poisoned").running.is_empty()
  }

  #[cfg(test)]
  pub(super) async fn wait_for_idle(&self) {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
      while self.has_running() {
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
      }
    })
    .await
    .expect("scheduled handlers finish");
    self.reap_finished().await.expect("scheduled handler tasks succeed");
  }
}

struct InFlight {
  active: Arc<Mutex<State>>,
  name: String,
}

impl Drop for InFlight {
  fn drop(&mut self) {
    self.active.lock().expect("scheduled handler runs mutex is not poisoned").running.remove(&self.name);
  }
}

#[cfg(test)]
mod tests {
  use std::sync::atomic::{AtomicBool, Ordering};

  use super::*;

  /// Marks its flag when dropped, which is when a run future is dropped.
  struct DropMark(Arc<AtomicBool>);

  impl Drop for DropMark {
    fn drop(&mut self) {
      self.0.store(true, Ordering::SeqCst);
    }
  }

  #[tokio::test]
  async fn a_run_still_going_at_the_grace_end_is_aborted_and_no_run_starts_after() {
    let runs = HandlerRuns::default();
    let dropped = Arc::new(AtomicBool::new(false));
    let mark = DropMark(Arc::clone(&dropped));
    assert!(runs.start(
      "sweep".to_string(),
      async move {
        let _mark = mark;
        std::future::pending::<()>().await;
      },
      async { Ok(()) }
    ));

    runs.stop(Duration::ZERO).await.expect("an aborted run is not a failure");

    assert!(dropped.load(Ordering::SeqCst), "the aborted run's future is dropped");
    assert!(!runs.start("next".to_string(), async {}, async { Ok(()) }), "no run starts once the stop began");
  }

  /// With paused time the grace is spent at once when every run is idle, so the test waits no real time.
  #[tokio::test(start_paused = true)]
  async fn an_aborted_run_runs_its_undo_and_a_finished_run_does_not() {
    let runs = HandlerRuns::default();
    let undone = Arc::new(AtomicBool::new(false));
    let undo_mark = Arc::clone(&undone);
    assert!(runs.start("sweep".to_string(), std::future::pending::<()>(), async move {
      undo_mark.store(true, Ordering::SeqCst);
      Ok(())
    }));
    assert!(runs.start("quick".to_string(), async {}, async { bail!("a finished run ran its undo") }));

    runs.stop(Duration::from_secs(1)).await.expect("only the aborted run's undo runs, and it succeeds");

    assert!(undone.load(Ordering::SeqCst), "the aborted run's undo ran");
  }
}

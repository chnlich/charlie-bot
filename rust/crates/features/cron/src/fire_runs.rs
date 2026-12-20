//! The runs of the cron scheduler that the tick does not wait for: each task's tick work, and each handler run. A run is
//! tracked under its kind and its task name, with the firing it serves, so a task has at most one run of each kind in
//! flight. The registry also owns the stop: a run that outlives the grace is aborted, and its undo runs.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use charliebot_services::StartupStop;
use futures_util::future::BoxFuture;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::Instant;

/// The kinds of run a task has in flight. A task's tick work is one run, which starts its due fire; a handler fire is
/// another run, which the tick work starts and which may outlive it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum FireRunKind {
  Tick,
  Handler,
}

#[derive(Default)]
struct State {
  /// The runs in flight, each under its kind and task name, with the firing it serves: a scheduled fire's due time, a
  /// run-now's start time, or a tick's wake time.
  running: HashMap<(FireRunKind, String), String>,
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

/// Why a run did not start.
#[derive(Debug)]
pub(super) enum Refused {
  /// A stop began, so no run starts.
  Stopping,
  /// A run of the same kind under the same name is in flight; `firing` is the firing that run serves.
  InFlight { firing: String },
}

#[derive(Clone, Default)]
pub(super) struct FireRuns(Arc<Mutex<State>>);

impl FireRuns {
  pub(super) fn is_running(&self, kind: FireRunKind, name: &str) -> bool {
    self
      .0
      .lock()
      .expect("scheduled fire runs mutex is not poisoned")
      .running
      .contains_key(&(kind, name.to_string()))
  }

  /// Starts `run` as a run of `kind` under `name`, serving `firing`, unless a stop began or that run already runs. A run
  /// that already runs refuses this one, and the refusal names that run's firing. When the stop aborts the run, `on_abort`
  /// runs once the run is gone; a run that finishes does not run it.
  pub(super) fn start<F, U>(
    &self,
    kind: FireRunKind,
    name: String,
    firing: String,
    run: F,
    on_abort: U,
  ) -> Result<(), Refused>
  where
    F: Future<Output = ()> + Send + 'static,
    U: Future<Output = Result<()>> + Send + 'static,
  {
    let mut state = self.0.lock().expect("scheduled fire runs mutex is not poisoned");
    if state.stopping {
      return Err(Refused::Stopping);
    }
    let key = (kind, name);
    if let Some(running) = state.running.get(&key) {
      return Err(Refused::InFlight { firing: running.clone() });
    }
    state.running.insert(key.clone(), firing);
    let active = Arc::clone(&self.0);
    let handle = tokio::spawn(async move {
      let _in_flight = InFlight { active, key };
      run.await;
    });
    let on_abort: BoxFuture<'static, Result<()>> = Box::pin(on_abort);
    state.tasks.push(Tracked { handle, on_abort: Some(on_abort) });
    Ok(())
  }

  /// Starts a task's tick work, unless its previous tick work still runs or a stop began. The tick serves the fires it
  /// decides at its `wake` time. A tick run has no undo: an aborted tick leaves its occurrence as the store records it,
  /// and the next tick decides it.
  pub(super) fn start_tick(
    &self,
    name: String,
    wake: String,
    run: impl Future<Output = ()> + Send + 'static,
  ) -> bool {
    self.start(FireRunKind::Tick, name, wake, run, async { Ok(()) }).is_ok()
  }

  /// Runs `run` on a task of its own and waits for its output. The task outlives a caller that stops waiting, until
  /// `stop` ends it. The run does not mark its name in flight: a steps or prompt run-now uses this path, and a handler
  /// run-now uses `run_marked`. A run asked for once the startup stop began does not start: the caller gets the stopping
  /// error and can ask again at the next start.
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
      let mut state = self.0.lock().expect("scheduled fire runs mutex is not poisoned");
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

  /// Runs `run` on a task of its own as a run of `kind` under `name`, serving `firing`, and waits for its output. The run
  /// holds its name in flight until it ends, as a scheduled fire does, so a due fire and another run of the name see it.
  /// The outer error is a refusal, and the run starts nothing; the inner result is the run's own output.
  pub(super) async fn run_marked<T>(
    &self,
    startup_stop: &StartupStop,
    kind: FireRunKind,
    name: &str,
    firing: String,
    run: impl Future<Output = Result<T>> + Send + 'static,
  ) -> Result<Result<T>, Refused>
  where
    T: Send + 'static,
  {
    if startup_stop.is_cancelled() {
      return Err(Refused::Stopping);
    }
    let (output, received) = oneshot::channel();
    let fire = async move {
      let result = run.await;
      if let Err(error) = &result {
        tracing::error!(error = %format!("{error:#}"), "detached_run_failed");
      }
      if output.send(result).is_err() {
        tracing::info!("detached_run_caller_left");
      }
    };
    self.start(kind, name.to_string(), firing, fire, async { Ok(()) })?;
    Ok(match received.await {
      Ok(result) => result,
      Err(_) => Err(anyhow!("the detached run ended without an output")),
    })
  }

  /// Takes the runs that finished and logs each one that panicked. A panic does not fail the tick that reaps it: the
  /// other tasks' fires are decided as usual, and the panicked task's next tick decides its own due fire.
  pub(super) async fn reap_finished(&self) {
    let finished = {
      let mut state = self.0.lock().expect("scheduled fire runs mutex is not poisoned");
      let tasks = std::mem::take(&mut state.tasks);
      let (finished, pending): (Vec<_>, Vec<_>) =
        tasks.into_iter().partition(|run| run.handle.is_finished());
      state.tasks = pending;
      finished
    };
    for run in finished {
      if let Err(error) = run.handle.await {
        tracing::error!(error = %error, "scheduled_fire_run_failed");
      }
    }
  }

  /// Stops the runs. No run starts from here on. A run that finishes within `grace` ends normally; a run still going
  /// then is aborted, which drops its future and so the work it holds, and then its `on_abort` runs. A run that was
  /// aborted is not a failure.
  pub(super) async fn stop(&self, grace: Duration) -> Result<()> {
    let tasks = {
      let mut state = self.0.lock().expect("scheduled fire runs mutex is not poisoned");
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
      bail!("scheduled fire task failures while stopping: {}", failures.join("; "));
    }
    Ok(())
  }

  /// Waits until no run of `kind` runs, so a test reads the effects of the runs it ticked. It yields rather than sleeps
  /// between checks, so a test that waits on runs spends no real time.
  #[cfg(test)]
  pub(super) async fn wait_for_idle(&self, kind: FireRunKind) {
    tokio::time::timeout(Duration::from_secs(5), async {
      while self
        .0
        .lock()
        .expect("scheduled fire runs mutex is not poisoned")
        .running
        .keys()
        .any(|(k, _)| *k == kind)
      {
        tokio::task::yield_now().await;
      }
    })
    .await
    .expect("scheduled fire runs finish");
    self.reap_finished().await;
  }

  /// Whether every tracked run's task has finished, so a test reaps a run that has ended without reaping it itself.
  #[cfg(test)]
  pub(super) fn all_finished(&self) -> bool {
    self
      .0
      .lock()
      .expect("scheduled fire runs mutex is not poisoned")
      .tasks
      .iter()
      .all(|run| run.handle.is_finished())
  }
}

struct InFlight {
  active: Arc<Mutex<State>>,
  key: (FireRunKind, String),
}

impl Drop for InFlight {
  fn drop(&mut self) {
    self
      .active
      .lock()
      .expect("scheduled fire runs mutex is not poisoned")
      .running
      .remove(&self.key);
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
    let runs = FireRuns::default();
    let dropped = Arc::new(AtomicBool::new(false));
    let mark = DropMark(Arc::clone(&dropped));
    assert!(
      runs
        .start(
          FireRunKind::Handler,
          "sweep".to_string(),
          "firing".to_string(),
          async move {
            let _mark = mark;
            std::future::pending::<()>().await;
          },
          async { Ok(()) }
        )
        .is_ok()
    );

    runs.stop(Duration::ZERO).await.expect("an aborted run is not a failure");

    assert!(dropped.load(Ordering::SeqCst), "the aborted run's future is dropped");
    assert!(
      runs
        .start(FireRunKind::Handler, "next".to_string(), "firing".to_string(), async {}, async {
          Ok(())
        })
        .is_err(),
      "no run starts once the stop began"
    );
  }

  /// With paused time the grace is spent at once when every run is idle, so the test waits no real time.
  #[tokio::test(start_paused = true)]
  async fn an_aborted_run_runs_its_undo_and_a_finished_run_does_not() {
    let runs = FireRuns::default();
    let undone = Arc::new(AtomicBool::new(false));
    let undo_mark = Arc::clone(&undone);
    assert!(
      runs
        .start(
          FireRunKind::Handler,
          "sweep".to_string(),
          "firing".to_string(),
          std::future::pending::<()>(),
          async move {
            undo_mark.store(true, Ordering::SeqCst);
            Ok(())
          }
        )
        .is_ok()
    );
    assert!(
      runs
        .start(FireRunKind::Handler, "quick".to_string(), "firing".to_string(), async {}, async {
          bail!("a finished run ran its undo")
        })
        .is_ok()
    );

    runs
      .stop(Duration::from_secs(1))
      .await
      .expect("only the aborted run's undo runs, and it succeeds");

    assert!(undone.load(Ordering::SeqCst), "the aborted run's undo ran");
  }

  /// A task's tick work that still runs refuses the same task's next tick work, while another task's tick work starts.
  /// The held run is released by a channel, so the test spends no real time.
  #[tokio::test]
  async fn a_task_tick_is_not_started_while_its_previous_tick_runs() {
    let runs = FireRuns::default();
    let (release, held) = oneshot::channel::<()>();
    assert!(runs.start_tick("a".to_string(), "wake".to_string(), async move {
      let _ = held.await;
    }));

    assert!(
      !runs.start_tick("a".to_string(), "wake".to_string(), async {}),
      "the task's next tick waits for its previous tick"
    );
    assert!(
      runs.start_tick("b".to_string(), "wake".to_string(), async {}),
      "another task's tick starts at once"
    );
    assert!(runs.is_running(FireRunKind::Tick, "a"), "the held tick is tracked under its kind");
    assert!(
      !runs.is_running(FireRunKind::Handler, "a"),
      "a tick does not count as the task's handler run"
    );

    release.send(()).expect("the held tick is still waiting");
    runs.wait_for_idle(FireRunKind::Tick).await;
    assert!(
      runs.start_tick("a".to_string(), "wake".to_string(), async {}),
      "the task's tick starts once its previous tick ended"
    );
  }

  /// A tick work that panics is logged by the reap, which does not fail, and its task's next tick starts. The panic
  /// runs on a task of its own, so the test waits for that task to finish before it reaps.
  #[tokio::test]
  async fn a_panicked_tick_is_reaped_without_failing_and_frees_its_task() {
    let runs = FireRuns::default();
    assert!(
      runs
        .start_tick("a".to_string(), "wake".to_string(), async { panic!("the tick work panics") })
    );
    while !runs.all_finished() {
      tokio::task::yield_now().await;
    }

    runs.reap_finished().await;

    assert!(
      runs.start_tick("a".to_string(), "wake".to_string(), async {}),
      "the panicked task's next tick starts"
    );
  }
}

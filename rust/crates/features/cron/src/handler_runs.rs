use std::collections::HashSet;
use std::future::Future;
use std::sync::{Arc, Mutex};

use anyhow::{Result, anyhow, bail};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

#[derive(Default)]
struct State {
  running: HashSet<String>,
  tasks: Vec<JoinHandle<()>>,
}

#[derive(Clone, Default)]
pub(super) struct HandlerRuns(Arc<Mutex<State>>);

impl HandlerRuns {
  pub(super) fn is_running(&self, name: &str) -> bool {
    self.0.lock().expect("scheduled handler runs mutex is not poisoned").running.contains(name)
  }

  pub(super) fn start<F>(&self, name: String, run: F) -> bool
  where
    F: Future<Output = ()> + Send + 'static,
  {
    let mut state = self.0.lock().expect("scheduled handler runs mutex is not poisoned");
    if !state.running.insert(name.clone()) {
      return false;
    }
    let active = Arc::clone(&self.0);
    state.tasks.push(tokio::spawn(async move {
      let _in_flight = InFlight { active, name };
      run.await;
    }));
    true
  }

  /// Runs `run` on a task of its own and waits for its output. The task is awaited at `stop`, as a scheduled fire is, so
  /// a caller that stops waiting leaves the run going. The run does not mark its name running.
  pub(super) async fn run_detached<T>(&self, run: impl Future<Output = Result<T>> + Send + 'static) -> Result<T>
  where
    T: Send + 'static,
  {
    let (output, received) = oneshot::channel();
    let handle = tokio::spawn(async move {
      let result = run.await;
      if let Err(error) = &result {
        tracing::error!(error = %format!("{error:#}"), "detached_run_failed");
      }
      if output.send(result).is_err() {
        tracing::info!("detached_run_caller_left");
      }
    });
    self.0.lock().expect("scheduled handler runs mutex is not poisoned").tasks.push(handle);
    received.await.map_err(|_| anyhow!("the detached run ended without an output"))?
  }

  pub(super) async fn reap_finished(&self) -> Result<()> {
    let finished = {
      let mut state = self.0.lock().expect("scheduled handler runs mutex is not poisoned");
      let tasks = std::mem::take(&mut state.tasks);
      let (finished, pending): (Vec<_>, Vec<_>) = tasks.into_iter().partition(JoinHandle::is_finished);
      state.tasks = pending;
      finished
    };
    let mut failures = Vec::new();
    for run in finished {
      if let Err(error) = run.await {
        failures.push(error.to_string());
      }
    }
    if !failures.is_empty() {
      bail!("scheduled handler task failures: {}", failures.join("; "));
    }
    Ok(())
  }

  pub(super) async fn stop(&self) -> Result<()> {
    let tasks = {
      let mut state = self.0.lock().expect("scheduled handler runs mutex is not poisoned");
      std::mem::take(&mut state.tasks)
    };
    let mut failures = Vec::new();
    for run in tasks {
      if let Err(error) = run.await {
        failures.push(error.to_string());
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

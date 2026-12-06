use std::collections::HashSet;
use std::future::Future;
use std::sync::{Arc, Mutex};

use anyhow::{Result, bail};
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

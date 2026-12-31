//! The one background task a service stores between its start and its stop, and the cancel that
//! ends a task: abort it, wait for it, and read a cancelled join as the expected end.

use std::sync::{Mutex, MutexGuard};

use tokio::task::JoinHandle;

/// The slot for one task of a service. It is empty before the service starts and after it stops.
#[derive(Default)]
pub struct ServiceTask {
  slot: Mutex<Option<JoinHandle<()>>>,
}

impl ServiceTask {
  fn slot(&self) -> MutexGuard<'_, Option<JoinHandle<()>>> {
    self.slot.lock().expect("the service task slot is never poisoned")
  }

  /// Store the running `task`.
  pub fn hold(&self, task: JoinHandle<()>) {
    *self.slot() = Some(task);
  }

  /// Whether the slot holds a task that has not finished.
  pub fn is_running(&self) -> bool {
    self.slot().as_ref().is_some_and(|task| !task.is_finished())
  }

  /// Empty the slot and [`cancel_and_wait`] for its task. `false` means the slot was already empty.
  pub async fn stop(&self) -> anyhow::Result<bool> {
    let task = self.slot().take();
    let Some(task) = task else {
      return Ok(false);
    };
    cancel_and_wait(task).await?;
    Ok(true)
  }
}

/// Cancel `task` and wait for it. A task that ended by cancellation is the expected end, and its join error is not
/// reported; a task that panicked is.
pub async fn cancel_and_wait(task: JoinHandle<()>) -> anyhow::Result<()> {
  task.abort();
  match task.await {
    Ok(()) => Ok(()),
    Err(error) if error.is_cancelled() => Ok(()),
    Err(error) => Err(error.into()),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[tokio::test]
  async fn a_cancelled_task_ends_the_stop_cleanly() {
    cancel_and_wait(tokio::spawn(std::future::pending::<()>())).await.unwrap();
  }

  #[tokio::test]
  async fn a_finished_task_ends_the_stop_cleanly() {
    cancel_and_wait(tokio::spawn(async {})).await.unwrap();
  }

  #[tokio::test]
  async fn a_panicked_task_is_the_stops_error() {
    let task = tokio::spawn(async { panic!("synthetic task panic") });
    tokio::task::yield_now().await;
    let error = cancel_and_wait(task).await.unwrap_err();
    assert!(error.to_string().contains("synthetic task panic"), "{error}");
  }
}

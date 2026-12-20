//! The boot walk of the pending triggers, run again after each failed walk until one succeeds. The
//! walk runs after the port opens, so a failed walk cannot stop the server; without this retry its
//! pending triggers would wait for the next boot. Each failure is logged at error. A trigger that a
//! failed walk already started stays registered, so a later walk does not start it a second time.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use charliebot_core::logging::TRIGGERS_LOG_TARGET;
use charliebot_services::StartupStop;

use crate::triggers::TriggerManager;

/// The pause between a failed boot walk and the next attempt.
pub(crate) const WALK_RETRY_EVERY: Duration = Duration::from_secs(60);

/// Runs the boot walk of the manager's pending triggers until one walk succeeds.
pub(crate) async fn recover_pending_until_walked(
  manager: Arc<TriggerManager>,
) -> anyhow::Result<()> {
  let stop = manager.features().services.startup_stop.clone();
  retry_until_walked(WALK_RETRY_EVERY, &stop, || {
    let manager = Arc::clone(&manager);
    async move { manager.recover_pending().await }
  })
  .await
}

/// Runs `walk` until it succeeds, waiting `retry_every` after each failure. The wait ends early
/// when the startup stop is cancelled, and the call returns `Ok` then, as a walk does when the stop
/// ends its own scan.
async fn retry_until_walked<Walk, Fut>(
  retry_every: Duration,
  stop: &StartupStop,
  mut walk: Walk,
) -> anyhow::Result<()>
where
  Walk: FnMut() -> Fut,
  Fut: Future<Output = anyhow::Result<()>>,
{
  loop {
    let error = match walk().await {
      Ok(()) => return Ok(()),
      Err(error) => error,
    };
    tracing::error!(
      target: TRIGGERS_LOG_TARGET,
      error = %format!("{error:#}"),
      retry_seconds = retry_every.as_secs(),
      "trigger_walk_failed"
    );
    tokio::select! {
      () = tokio::time::sleep(retry_every) => {}
      () = stop.cancelled() => return Ok(()),
    }
  }
}

#[cfg(test)]
mod tests {
  use std::sync::atomic::{AtomicUsize, Ordering};

  use super::*;

  #[tokio::test(start_paused = true)]
  async fn a_failed_walk_is_run_again_until_one_succeeds() {
    let stop = StartupStop::default();
    let attempts = AtomicUsize::new(0);
    let started = tokio::time::Instant::now();
    retry_until_walked(Duration::from_secs(60), &stop, || {
      let attempt = attempts.fetch_add(1, Ordering::SeqCst) + 1;
      async move {
        if attempt < 3 {
          anyhow::bail!("walk {attempt} failed");
        }
        Ok(())
      }
    })
    .await
    .expect("the third walk succeeds");
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
    assert_eq!(started.elapsed(), Duration::from_secs(120));
  }

  #[tokio::test(start_paused = true)]
  async fn a_cancelled_stop_ends_the_retry_wait() {
    let stop = Arc::new(StartupStop::default());
    let canceller = Arc::clone(&stop);
    tokio::spawn(async move {
      tokio::time::sleep(Duration::from_secs(10)).await;
      canceller.cancel();
    });
    let started = tokio::time::Instant::now();
    retry_until_walked(Duration::from_secs(60), &stop, || async { anyhow::bail!("walk failed") })
      .await
      .expect("a stop ends the retry without an error");
    assert_eq!(started.elapsed(), Duration::from_secs(10));
  }
}

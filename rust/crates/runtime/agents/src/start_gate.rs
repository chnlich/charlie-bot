//! The check that keeps a launch from starting its agent process after the server's stop began.
//!
//! A launch passes the stop check of its scheduler, then builds its backend, which can take seconds. The runner
//! checks again immediately before each process start, so a stop that began in between starts no agent.

use std::fmt::{self, Display, Formatter};

use charliebot_services::StartupStop;
use tokio::sync::OwnedRwLockReadGuard;

use crate::runner::RunRequest;

/// The agent process was not started because the server's stop began first.
///
/// The run keeps no process identity and stays queued; the next server start launches it.
#[derive(Debug)]
pub struct StartRefusedByStop;

impl Display for StartRefusedByStop {
  fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
    formatter
      .write_str("agent start refused: the server stop began before the agent process started")
  }
}

impl std::error::Error for StartRefusedByStop {}

impl RunRequest {
  pub(crate) async fn enter_spawn(&self) -> Option<OwnedRwLockReadGuard<()>> {
    match self.spawn_lock.clone() {
      Some(lock) => Some(lock.read_owned().await),
      None => None,
    }
  }

  /// Refuse to start the agent process once `stop` has begun.
  pub fn refuse_start_after(&mut self, stop: StartupStop) {
    self.start_stop = Some(stop);
  }

  /// Fails with `StartRefusedByStop` once the stop has begun. The runner calls it immediately before each process
  /// start, and before it opens a spawn gate.
  pub(crate) fn check_start(&self) -> Result<(), StartRefusedByStop> {
    match &self.start_stop {
      Some(stop) if stop.is_cancelled() => Err(StartRefusedByStop),
      _ => Ok(()),
    }
  }
}

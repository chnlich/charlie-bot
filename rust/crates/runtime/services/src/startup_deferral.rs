//! Holds the background disk reads of a server start until the first session list is served, so they do not queue ahead
//! of it on a volume with an IOPS cap. A server that no one asks for the list starts them [`BOUND`] after its port
//! opens. Work that dispatches a run does not wait here.
//!
//! The switch `USE_STARTUP_READ_DEFERRAL` turns it off; the held work then starts when the port opens.

use std::sync::OnceLock;
use std::time::Duration;

use charliebot_core::env_switch;
use tokio::sync::watch::{self, Sender};
use tokio::time::Instant;

const USE_STARTUP_READ_DEFERRAL: &str = "USE_STARTUP_READ_DEFERRAL";

/// The longest the held work waits for the first list, from the port's opening.
pub const BOUND: Duration = Duration::from_secs(60);

pub(crate) struct StartupDeferral {
  port_opened: OnceLock<Instant>,
  list_served: Sender<bool>,
}

impl StartupDeferral {
  pub(crate) fn new() -> Self {
    Self { port_opened: OnceLock::new(), list_served: watch::channel(false).0 }
  }

  pub(crate) fn port_opened(&self) {
    self.port_opened.get_or_init(Instant::now);
  }

  pub(crate) fn list_served(&self) {
    self.list_served.send_if_modified(|served| !std::mem::replace(served, true));
  }

  pub(crate) fn holds_reads() -> bool {
    env_switch::on_unless_off(USE_STARTUP_READ_DEFERRAL)
  }

  /// Waits for the first list or the bound. The caller has seen the port open.
  pub(crate) async fn first_list_or_bound(&self) {
    let deadline = *self.port_opened.get_or_init(Instant::now) + BOUND;
    let mut served = self.list_served.subscribe();
    let _ = tokio::time::timeout_at(deadline, served.wait_for(|served| *served)).await;
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  /// The held work is not lost when no list request arrives.
  #[tokio::test(start_paused = true)]
  async fn the_wait_ends_at_the_bound_without_a_list_and_at_once_with_one() {
    let unasked = StartupDeferral::new();
    unasked.port_opened();
    let started = Instant::now();
    unasked.first_list_or_bound().await;
    assert_eq!(started.elapsed(), BOUND);

    let asked = StartupDeferral::new();
    asked.port_opened();
    asked.list_served();
    let started = Instant::now();
    asked.first_list_or_bound().await;
    assert_eq!(started.elapsed(), Duration::ZERO);
  }
}

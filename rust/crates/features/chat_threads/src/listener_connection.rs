//! The connection every chat channel listener shares: the socket options it connects with, the wait a close allows the
//! peer's reply, and the retry delay before a refused or dropped connection retries. A channel's crate keeps its own
//! connect and reconnect loop.

use std::time::Duration;

use charliebot_compat::ws_client::{Options, WEBSOCKETS_16_DEFAULTS};

/// The wait the sender allows the peer's close reply before the connection is abandoned.
pub const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);
/// The delay before the first retry of a refused or dropped connection.
pub const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
/// The cap on the retry delay.
pub const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// The WebSocket options every chat listener connects with.
pub fn socket_options() -> Options {
  Options {
    open_timeout: WEBSOCKETS_16_DEFAULTS.open_timeout,
    close_timeout: Some(CLOSE_TIMEOUT),
    max_size: None,
    ping_interval: WEBSOCKETS_16_DEFAULTS.ping_interval,
    ping_timeout: WEBSOCKETS_16_DEFAULTS.ping_timeout,
  }
}

/// The delay that follows `backoff`: doubled, and no longer than [`MAX_BACKOFF`].
fn next_backoff(backoff: Duration) -> Duration {
  backoff.saturating_mul(2).min(MAX_BACKOFF)
}

/// The retry delay of one reconnect loop. It starts at `initial`, doubles after each wait up to [`MAX_BACKOFF`], and
/// `reset` returns it to `initial` once a connection has run.
pub struct Backoff {
  delay: Duration,
  initial: Duration,
}

impl Backoff {
  pub fn new(initial: Duration) -> Self {
    Self { delay: initial, initial }
  }

  /// A backoff already at `delay`, for the tests of the rules that read it.
  #[cfg(test)]
  pub fn at_delay(initial: Duration, delay: Duration) -> Self {
    Self { delay, initial }
  }

  #[cfg(test)]
  pub fn delay(&self) -> Duration {
    self.delay
  }

  pub fn reset(&mut self) {
    self.delay = self.initial;
  }

  /// Waits the current delay, then doubles it for the next wait.
  pub async fn wait(&mut self) {
    tokio::time::sleep(self.delay).await;
    self.delay = next_backoff(self.delay);
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use tokio::time::Instant;

  #[test]
  fn the_retry_delay_doubles_from_the_first_delay_to_its_cap() {
    let mut backoff = INITIAL_BACKOFF;
    let mut seconds = vec![backoff.as_secs()];
    for _ in 0..7 {
      backoff = next_backoff(backoff);
      seconds.push(backoff.as_secs());
    }
    assert_eq!(seconds, [1, 2, 4, 8, 16, 30, 30, 30]);
  }

  #[tokio::test(start_paused = true)]
  async fn a_reset_returns_the_wait_to_the_first_delay() {
    let mut backoff = Backoff::new(Duration::from_secs(1));
    let start = Instant::now();
    backoff.wait().await;
    backoff.wait().await;
    assert_eq!(start.elapsed(), Duration::from_secs(3), "the waits run 1 s then 2 s");
    backoff.reset();
    let before = Instant::now();
    backoff.wait().await;
    assert_eq!(before.elapsed(), Duration::from_secs(1), "a reset wait is the first delay again");
  }
}

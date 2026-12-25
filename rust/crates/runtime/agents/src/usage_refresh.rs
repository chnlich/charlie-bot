//! The on-demand usage read a turn start makes before its session leaves a login on an old reading.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use charliebot_core::logging::AGENTS_LOG_TARGET;
use futures_util::FutureExt;
use futures_util::future::{BoxFuture, Shared};
use tokio::time::Instant;

/// The longest a turn start waits for one read. A read past it is dropped, and the stored reading decides.
pub const USAGE_READ_LIMIT: Duration = Duration::from_secs(5);
/// The shortest span between two reads of one login.
pub const USAGE_READ_INTERVAL: Duration = Duration::from_secs(60);

type Read = Shared<BoxFuture<'static, ()>>;
/// Provider id and login label.
type Login = (&'static str, String);

/// The latest read of each login, keyed by provider id and login label. Callers that arrive while a read runs wait for
/// that read, and callers within [`USAGE_READ_INTERVAL`] of its start get its finished result without a new one.
#[derive(Default)]
pub struct UsageRefresher {
  reads: Mutex<HashMap<Login, (Instant, Read)>>,
}

impl UsageRefresher {
  /// Wait until `login` has a read no older than the interval. `start` makes the read that stores the new reading; a
  /// failed or timed-out one leaves the stored reading in place.
  pub async fn read(
    &self,
    login: Login,
    start: impl FnOnce() -> BoxFuture<'static, anyhow::Result<()>>,
  ) {
    let read = {
      let mut reads = self.reads.lock().expect("the usage reads are not poisoned");
      match reads.get(&login) {
        Some((started, read)) if started.elapsed() < USAGE_READ_INTERVAL => read.clone(),
        _ => {
          let (provider, label) = (login.0, login.1.clone());
          let pending = start();
          let read = async move {
            let error = match tokio::time::timeout(USAGE_READ_LIMIT, pending).await {
              Ok(Ok(())) => return,
              Ok(Err(error)) => format!("{error:#}"),
              Err(_) => "timed out".to_string(),
            };
            tracing::warn!(target: AGENTS_LOG_TARGET, provider, account = %label, error, "usage_read_failed");
          }
          .boxed()
          .shared();
          reads.insert(login, (Instant::now(), read.clone()));
          read
        }
      }
    };
    read.await;
  }
}

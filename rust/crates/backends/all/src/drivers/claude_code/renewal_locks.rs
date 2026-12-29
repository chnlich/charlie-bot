//! The per-login locks that a login renewal holds and a start on that login waits for.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio::sync::RwLock;

/// One lock per login, held while a keyed placement's renewal of that login runs. A renewal revokes
/// the login's former token, so no start launches a process on the login in that time.
#[derive(Default)]
pub struct RenewalLocks(Mutex<HashMap<String, Arc<RwLock<()>>>>);

impl RenewalLocks {
  pub fn of(&self, label: &str) -> Arc<RwLock<()>> {
    let mut locks = self.0.lock().expect("renewal lock table mutex is not poisoned");
    Arc::clone(locks.entry(label.to_string()).or_default())
  }

  /// Returns once no renewal of `label` runs. The caller must not hold `pool_choice`.
  pub async fn wait(&self, label: &str) {
    drop(self.of(label).read_owned().await);
  }

  /// How many renewals and waiting starts hold or await the lock of `label`.
  #[cfg(test)]
  pub fn users(&self, label: &str) -> usize {
    Arc::strong_count(&self.of(label)) - 2
  }
}

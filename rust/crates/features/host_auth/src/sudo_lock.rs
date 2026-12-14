//! The per-request lock.
//!
//! One lock per request id wraps every read-check-write of that request's record. A double click on approve then runs
//! one decision, and the second request reads the record the first one wrote. A lock lives only while a holder keeps
//! it: the map keeps a weak reference, and an entry whose holders have ended is dropped.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, Weak};

use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

static LOCKS: LazyLock<Mutex<HashMap<String, Weak<AsyncMutex<()>>>>> =
  LazyLock::new(|| Mutex::new(HashMap::new()));

/// The guard of one request's lock, awaited while another holder has it.
pub async fn acquire(id: &str) -> OwnedMutexGuard<()> {
  let lock = {
    let mut locks = LOCKS.lock().expect("the request lock map mutex is not poisoned");
    locks.retain(|_, weak| weak.strong_count() > 0);
    match locks.get(id).and_then(Weak::upgrade) {
      Some(lock) => lock,
      None => {
        let lock = Arc::new(AsyncMutex::new(()));
        locks.insert(id.to_string(), Arc::downgrade(&lock));
        lock
      }
    }
  };
  lock.lock_owned().await
}

#[cfg(test)]
mod tests {
  use std::time::Duration;

  use super::*;

  #[tokio::test]
  async fn one_request_serializes_two_holders_and_another_request_does_not_wait() {
    let first = acquire("sr_lockaaaaaaaa").await;
    let other = tokio::time::timeout(Duration::from_secs(1), acquire("sr_lockbbbbbbbb")).await;
    assert!(other.is_ok(), "a different request takes its own lock without waiting");
    drop(other.unwrap());

    let waiting = tokio::spawn(async { acquire("sr_lockaaaaaaaa").await });
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!waiting.is_finished(), "the second holder of one request waits");
    drop(first);
    let second =
      tokio::time::timeout(Duration::from_secs(1), waiting).await.expect("the lock releases");
    drop(second.unwrap());
  }
}

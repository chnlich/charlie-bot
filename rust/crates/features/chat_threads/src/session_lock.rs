//! The process-local lock of one session, which reply, summon, audit and late-answer registration work hold.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex as StdMutex, Weak};

use tokio::sync::Mutex;

static SESSION_LOCKS: LazyLock<StdMutex<HashMap<String, Weak<Mutex<()>>>>> =
  LazyLock::new(|| StdMutex::new(HashMap::new()));

/// Return the process-local lock shared by reply, summon, and audit work for one session.
pub fn session_lock_for(session_id: &str) -> Arc<Mutex<()>> {
  let mut locks = SESSION_LOCKS.lock().expect("thread session lock map is not poisoned");
  locks.retain(|_, lock| lock.strong_count() > 0);
  if let Some(lock) = locks.get(session_id).and_then(Weak::upgrade) {
    return lock;
  }
  let lock = Arc::new(Mutex::new(()));
  locks.insert(session_id.to_string(), Arc::downgrade(&lock));
  lock
}

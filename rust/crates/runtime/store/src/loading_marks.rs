//! What a whole-log load is reading, published so a status read does not wait for it.
//!
//! A load holds its session's event-cache lock while it reads and parses the log, seconds for a log of hundreds of
//! MB, and a status read takes that lock only to learn whether the events are cached and which file holds them. The
//! load publishes the identity it took under the lock. No append lands while the lock is held, so a reader that finds
//! the mark has the answer it would get after waiting: cold, at that identity. The mark is removed before the lock is
//! released.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};

use charliebot_core::logging::STORE_LOG_TARGET;
use charliebot_core::off_worker::off_worker;

use crate::event_types::FileIdentity;
use crate::lock::lock;
use crate::request_probe;

/// How often a reader that found the cache lock held looks again for the holder's mark.
const RECHECK: Duration = Duration::from_millis(1);
/// A reader that waited this long for the cache lock writes one `status_read_lock_wait` line.
const LOGGED_WAIT: Duration = Duration::from_millis(500);

#[derive(Default)]
pub(crate) struct LoadingMarks(Mutex<HashMap<String, FileIdentity>>);

/// Removes the session's mark when the load ends, on a return or an unwind. Declare it after the cache lock's guard,
/// so it drops first.
pub(crate) struct LoadingMark<'a> {
  marks: &'a LoadingMarks,
  session_id: &'a str,
}

impl Drop for LoadingMark<'_> {
  fn drop(&mut self) {
    lock(&self.marks.0, "loading marks mutex").remove(self.session_id);
  }
}

impl LoadingMarks {
  /// Publish `identity`, which the caller read under the session's event-cache lock and holds that lock for.
  pub(crate) fn publish<'a>(
    &'a self,
    session_id: &'a str,
    identity: Option<FileIdentity>,
  ) -> Option<LoadingMark<'a>> {
    lock(&self.0, "loading marks mutex").insert(session_id.to_string(), identity?);
    Some(LoadingMark { marks: self, session_id })
  }

  pub(crate) fn of(&self, session_id: &str) -> Option<FileIdentity> {
    lock(&self.0, "loading marks mutex").get(session_id).copied()
  }

  /// The session's cache lock, or the identity a load holding it published.
  ///
  /// A reader can queue for the lock before the load that takes it next has published: the lock's holder is then an
  /// append or another reader. Blocking on the lock would sleep through the mark and the whole load, so a reader that
  /// finds the lock held looks for the mark again until one of the two answers.
  pub(crate) fn lock_unless_loading<'a, T>(
    &self,
    session_id: &str,
    entry: &'a Mutex<T>,
  ) -> Result<MutexGuard<'a, T>, FileIdentity> {
    if let Some(identity) = self.of(session_id) {
      return Err(identity);
    }
    if let Ok(guard) = entry.try_lock() {
      return Ok(guard);
    }
    let started = Instant::now();
    // As in `lock`, the wait leaves the runtime's workers free. A poisoned lock panics in the loop.
    let answer = off_worker(|| {
      loop {
        if let Some(identity) = self.of(session_id) {
          break Err(identity);
        }
        match entry.try_lock() {
          Ok(guard) => break Ok(guard),
          Err(TryLockError::WouldBlock) => std::thread::sleep(RECHECK),
          Err(TryLockError::Poisoned(_)) => panic!("session event cache mutex is not poisoned"),
        }
      }
    });
    let waited = started.elapsed();
    request_probe::note(|probe| *probe.status_lock_wait.get_or_insert_default() += waited);
    if waited >= LOGGED_WAIT {
      tracing::info!(
        target: STORE_LOG_TARGET,
        session = %session_id,
        wait_ms = waited.as_millis() as u64,
        loading = answer.is_err(),
        "status_read_lock_wait"
      );
    }
    answer
  }
}

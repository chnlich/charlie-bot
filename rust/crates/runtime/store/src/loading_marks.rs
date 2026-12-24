//! What a whole-log load is reading, published so a status read does not wait for it.
//!
//! A load holds its session's event-cache lock while it reads and parses the log, seconds for a log of hundreds of
//! MB, and a status read takes that lock only to learn whether the events are cached and which file holds them. The
//! load publishes the identity it took under the lock. No append lands while the lock is held, so a reader that finds
//! the mark has the answer it would get after waiting: cold, at that identity. The mark is removed before the lock is
//! released.

use std::collections::HashMap;
use std::sync::Mutex;

use charliebot_core::env_switch;

use crate::event_types::FileIdentity;
use crate::lock::lock;
use crate::{Store, StoreResult};

/// Unset means on; `0` or `false` makes a status read wait for the load.
const USE_UNLOCKED_READS_DURING_LOAD: &str = "USE_UNLOCKED_READS_DURING_LOAD";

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
    if !env_switch::on_unless_off(USE_UNLOCKED_READS_DURING_LOAD) {
      return None;
    }
    lock(&self.0, "loading marks mutex").insert(session_id.to_string(), identity?);
    Some(LoadingMark { marks: self, session_id })
  }

  pub(crate) fn of(&self, session_id: &str) -> Option<FileIdentity> {
    lock(&self.0, "loading marks mutex").get(session_id).copied()
  }
}

impl Store {
  /// Publish what a load of this session is about to read. The caller holds the session's event-cache lock.
  pub(crate) fn mark_loading<'a>(
    &'a self,
    session_id: &'a str,
  ) -> StoreResult<Option<LoadingMark<'a>>> {
    let identity = FileIdentity::read(&self.chat_events_path(session_id))?;
    Ok(self.loading_marks.publish(session_id, identity))
  }
}

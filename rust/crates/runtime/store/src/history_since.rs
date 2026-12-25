//! A session's history from a point in time, for a reader that needs only what happened since then. It parses no archive
//! file that was last written before that point.

use std::fs;
use std::time::SystemTime;

use charliebot_core::off_worker::off_worker;
use charliebot_core::utc_datetime::UtcDateTime;

use crate::events::ChatEventHistory;
use crate::{Store, StoreResult, path_error};

impl Store {
  /// The live log's events, after the events of each archive file written at or after `since`, in history order. `None`
  /// reads the whole history.
  ///
  /// A recycle archives only timestamped events older than its cutoff, which has passed when it writes the file. A file
  /// written before `since` therefore holds no event from `since` on. The result can start with events older than
  /// `since`. A recycle that runs during the read can put an event in it twice, so the reader must tolerate both.
  pub fn load_facts_since_sync(
    &self,
    session_id: &str,
    since: Option<UtcDateTime>,
  ) -> StoreResult<ChatEventHistory> {
    let Some(since) = since else { return self.load_all_facts_view_sync(session_id) };
    let since = SystemTime::from(since.into_inner());
    // The live events come first: a recycle after this read leaves a second copy in an archive, and loses nothing.
    let (live, archive_offset) = self.live_events_with_archive_offset(session_id)?;
    let mut archived = Vec::new();
    if archive_offset > 0 {
      off_worker(|| -> StoreResult<()> {
        for path in self.archive_paths(session_id)?.iter() {
          let written = fs::metadata(path)
            .and_then(|metadata| metadata.modified())
            .map_err(|error| path_error(path, error))?;
          if written >= since {
            archived.extend(self.read_archive_file(path, session_id).iter().cloned());
          }
        }
        Ok(())
      })?;
    }
    Ok(ChatEventHistory { archived, live })
  }
}

#[cfg(test)]
#[path = "history_since_tests.rs"]
mod tests;

//! The repair of a recycle that a server death, a power loss or an error cut (`crate::archive_recycle`). The sign is
//! a hard link of the old live log in `<home>/recycle-links/`, named by the session id. A repair finishes the recycle:
//! the live log must begin with the old log's lines that no archive file holds, and `archive_offset` must count the
//! archived events. Running it again changes nothing.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

use charliebot_core::fsutil::{self, StagedFile};
use charliebot_core::off_worker::off_worker;
use charliebot_core::str_methods;

use crate::archive_recycle::joined_lines;
#[cfg(test)]
use crate::archive_recycle::{RecycleStep, pause_recycle};
use crate::chat_events::decode_line;
use crate::event_types::FileIdentity;
use crate::lock::lock;
use crate::metadata::SessionMetadata;
use crate::recycle_split::lines;
use crate::state_sync::Opener;
use crate::{Store, StoreError, StoreResult, path_error};

/// The directory of the home that holds the links of unfinished recycles and nothing else.
const LINKS_DIR_NAME: &str = "recycle-links";

impl Store {
  /// Where the session's recycle keeps its old live log until it has ended.
  pub(crate) fn recycle_link(&self, session_id: &str) -> PathBuf {
    self.config().charliebot_home.join(LINKS_DIR_NAME).join(session_id)
  }

  /// Repair every cut recycle, before the server reads or appends any history. A session that cannot be repaired is
  /// logged and left as it is.
  pub async fn repair_cut_recycles(&self) {
    // While the database decides, what a repair writes has to reach its row, so the database is open first. A failed
    // open leaves the report to the state repair, which follows and fails on it.
    if self.owed.enabled()
      && let Err(error) = self.state_db_open(Opener::Comparison)
    {
      tracing::error!(error = format!("{error:#}"), "state_db_open_failed");
    }
    let directory = self.config().charliebot_home.join(LINKS_DIR_NAME);
    let names = fs::read_dir(&directory).and_then(|entries| {
      entries.map(|entry| Ok(entry?.file_name())).collect::<std::io::Result<Vec<_>>>()
    });
    let names = match names {
      Ok(names) => names,
      Err(error) if error.kind() == ErrorKind::NotFound => return,
      Err(error) => {
        tracing::error!(directory = %directory.display(), error = %error, "cut_recycle_search_failed");
        return;
      }
    };
    for name in names {
      let session_id = name.to_string_lossy();
      let _recycle = self.recycle_lock(&session_id).await;
      // The repair logs its own failure.
      let _ = self.repair_and_log(&session_id, true).await;
    }
  }

  /// Repair the session's recycle if one was cut; without a link this is one `stat`. The caller holds the session's
  /// recycle lock and no other.
  pub(crate) async fn repair_cut_recycle(&self, session_id: &str) -> StoreResult<()> {
    self.repair_and_log(session_id, false).await
  }

  async fn repair_and_log(&self, session_id: &str, at_start: bool) -> StoreResult<()> {
    self.try_repair(session_id, at_start).await.inspect_err(|error| {
      tracing::error!(session = %session_id, link = %self.recycle_link(session_id).display(), error = %error,
        "cut_recycle_repair_failed");
    })
  }

  async fn try_repair(&self, session_id: &str, at_start: bool) -> StoreResult<()> {
    let link = self.recycle_link(session_id);
    let failed = |error| path_error(&link, error);
    if !link.try_exists().map_err(failed)? {
      return Ok(());
    }
    let session = self.session_dir(session_id);
    if !session.try_exists().map_err(|error| path_error(&session, error))? {
      return fs::remove_file(&link).map_err(failed);
    }
    // The repair writes the metadata file from what it reads there, so a committed edit the file lost comes back first.
    if at_start {
      off_worker(|| self.restore_committed_metadata(session_id))
        .map_err(|error| StoreError::new(format!("{session_id}: {error:#}")))?;
    }
    let live_path = self.chat_events_path(session_id);
    // Read and check the old log and the archive before the locks: neither changes, except that a live log that was
    // never rewritten is the old log and may grow. Its lines up to here are synced, so no rollback cuts them.
    let size = {
      let cache_entry = self.events_cache_entry(session_id);
      let _cache = lock(&cache_entry, "session event cache mutex");
      FileIdentity::read(&link)?.map_or(0, |identity| identity.size())
    };
    self.append_syncs.settle(&live_path);
    let mut old = String::new();
    File::open(&link).and_then(|file| file.take(size).read_to_string(&mut old)).map_err(failed)?;
    let old: Vec<&str> = lines(&old).collect();
    let (archived, moved) = off_worker(|| self.count_archived(session_id, &old))?;
    let offset = self.read_archive_offset(session_id)?;
    if offset != archived && offset + moved != archived {
      return Err(StoreError::new(format!(
        "{session_id}: the archive holds {archived} events, {moved} of them from the old log, but archive_offset is \
         {offset}"
      )));
    }
    let _old_cache = self
      .with_settled_log(session_id, |cache| {
        self.restore_live_log(&live_path, &old, moved, at_start)?;
        #[cfg(test)]
        pause_recycle(RecycleStep::RepairRewritten);
        let old_cache = cache.take();
        lock(&self.event_cache_ledger, "event cache ledger mutex").forget(session_id);
        let updated =
          self.mutate_fresh_locked(session_id, false, true, |meta: &mut SessionMetadata| {
            meta.archive_offset = archived as i64;
            Ok(true)
          });
        self.note_history_change();
        self.note_state_session(session_id);
        updated?;
        Ok(old_cache)
      })
      .await?;
    #[cfg(test)]
    pause_recycle(RecycleStep::RepairCounted);
    off_worker(|| self.end_recycle(session_id))
  }

  /// The events the archive files hold, and how many of them are the first events of the old log: the ones the cut
  /// recycle moved.
  fn count_archived(&self, session_id: &str, old: &[&str]) -> StoreResult<(usize, usize)> {
    let old: Vec<&str> = old.iter().copied().filter(filled).collect();
    let (mut archived, mut moved) = (0, 0);
    for path in self.archive_paths(session_id)?.iter() {
      let text = fs::read_to_string(path).map_err(|error| path_error(path, error))?;
      let events: Vec<&str> = lines(&text).filter(filled).collect();
      archived += events.len();
      let longest =
        (1..=events.len().min(old.len())).rev().find(|&n| events[events.len() - n..] == old[..n]);
      moved = moved.max(longest.unwrap_or(0));
    }
    Ok((archived, moved))
  }

  /// Make the live log begin with the lines of `old` that stay after its first `moved` events leave. A live log that
  /// does not is one the recycle has not rewritten, or one that a power loss damaged: it is replaced by those lines and
  /// each whole event line it holds that `old` does not. The caller holds the session's event cache lock.
  ///
  /// `at_start` leaves the owed entries and the agreed length as they are: a power loss can have taken a line that no
  /// sync covered, which only its entry still holds, and the state repair that follows brings it back.
  fn restore_live_log(
    &self,
    path: &Path,
    old: &[&str],
    moved: usize,
    at_start: bool,
  ) -> StoreResult<()> {
    let mut left = moved;
    let mut expected: Vec<&str> = old
      .iter()
      .copied()
      .filter(|line| {
        let leaves = left > 0 && filled(line);
        left -= usize::from(leaves);
        !leaves
      })
      .collect();
    let bytes = fs::read(path).map_err(|error| path_error(path, error))?;
    // A cut inside a character leaves invalid UTF-8.
    let text = String::from_utf8_lossy(&bytes);
    let current: Vec<&str> = lines(&text).collect();
    let still_holds_moved =
      moved > 0 && current.iter().find(|l| filled(l)) == old.iter().find(|l| filled(l));
    if current.starts_with(&expected) && !still_holds_moved {
      return Ok(());
    }
    let known: HashSet<&str> = old.iter().copied().collect();
    expected.extend(
      text
        .split_inclusive('\n')
        .filter(|line| line.ends_with('\n'))
        .flat_map(lines)
        .filter(|line| !known.contains(line) && decode_line(line.as_bytes()).is_ok()),
    );
    let replacement = joined_lines(&expected);
    // Not synced here: the link stays until `end_recycle` has synced the live log.
    let mut live = StagedFile::create(path).map_err(|error| path_error(path, error))?;
    live
      .file
      .write_all(replacement.as_bytes())
      .and_then(|()| live.publish())
      .map_err(|error| path_error(path, error))?;
    // At a start nothing has appended, so there is no rollback baseline to move either.
    if !at_start {
      self.append_syncs.note_rewritten(path, replacement.len() as u64);
    }
    Ok(())
  }

  /// Remove the link, once the live log and the metadata file as they are now are on disk. The caller holds no lock
  /// that a send takes.
  pub(crate) fn end_recycle(&self, session_id: &str) -> StoreResult<()> {
    for path in [self.chat_events_path(session_id), self.metadata_path(session_id)] {
      fsutil::sync_data(&path).map_err(|error| path_error(&path, error))?;
    }
    // While the database decides, the link stays until the recycle's jobs are committed: a start that finds rows from
    // before the recycle would write them over its files.
    if self.owed.enabled() {
      let db = lock(&self.state_queue, "state database queue").clone();
      if let Some(db) = db {
        db.write(|_| Ok(())).map_err(|error| StoreError::new(error.to_string()))?;
      }
    }
    let link = self.recycle_link(session_id);
    fs::remove_file(&link).map_err(|error| path_error(&link, error))
  }
}

fn filled(line: &&str) -> bool {
  !str_methods::strip(line).is_empty()
}

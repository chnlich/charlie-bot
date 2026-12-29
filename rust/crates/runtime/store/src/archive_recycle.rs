//! The recycle that moves a session's oldest live events into its archive and advances `archive_offset`.
//!
//! A send holds the control lock while it waits for its session's event, metadata and event cache locks, so a recycle
//! that held them over a long log would stall every session. It therefore reads, splits and stages both new files
//! under its own recycle lock, which no holder of the control lock takes. The locked part copies the lines appended
//! since the read, renames the staged files and moves `archive_offset`.
//!
//! A server death leaves the staged siblings (ignored by every listing), or one of two states between the writes: the
//! new archive beside the old live log, where every event is live and `archive_offset` is right; or both new files with
//! the old `archive_offset`, which nothing repairs.

use std::fs::{self, File};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

use charliebot_core::fsutil::StagedFile;
use charliebot_core::off_worker::off_worker;
use charliebot_core::str_methods;

use crate::archive_write;
use crate::event_types::FileIdentity;
use crate::events::LiveHistory;
use crate::layout;
use crate::lock::lock;
use crate::metadata::{SessionMetadata, UtcDateTime};
use crate::recycle_split::{lines, split_point};
use crate::store::CachedChatEvents;
use crate::task_tree_state::NodeFactsKey;
use crate::{Store, StoreError, StoreResult, path_error};

/// The points of a recycle that a test pauses at.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RecycleStep {
  /// The live log has been read and nothing is staged. No lock that a send takes is held.
  Read,
  /// Both new files are staged. No lock that a send takes is held.
  Prepared,
  /// The new archive is in place and the live log is not yet rewritten.
  AfterArchiveRename,
  /// The live log has been rewritten and `archive_offset` is not yet advanced.
  AfterLiveRewrite,
}

#[cfg(test)]
type RecyclePause = Box<dyn FnMut(RecycleStep)>;

#[cfg(test)]
thread_local! {
  static RECYCLE_PAUSE: std::cell::RefCell<Option<RecyclePause>> = const { std::cell::RefCell::new(None) };
}

/// Installs `pause` to run at each recycle step on this thread.
#[cfg(test)]
fn pause_recycle_with(pause: impl FnMut(RecycleStep) + 'static) {
  RECYCLE_PAUSE.with(|slot| *slot.borrow_mut() = Some(Box::new(pause)));
}

/// Removes the pause installed on this thread.
#[cfg(test)]
fn clear_recycle_pause() {
  RECYCLE_PAUSE.with(|slot| slot.borrow_mut().take());
}

/// Runs the installed pause, if any, at `step`.
#[cfg(test)]
fn pause_recycle(step: RecycleStep) {
  RECYCLE_PAUSE.with(|slot| {
    if let Some(pause) = slot.borrow_mut().as_mut() {
      pause(step);
    }
  });
}

/// The new files of one recycle, staged from the first `read` bytes of the live log.
struct PreparedRecycle {
  /// The live log as read, held open so the rename over it does not free its blocks under the locks.
  old_live: File,
  identity: FileIdentity,
  read: u64,
  /// The read bytes end inside a line.
  unterminated: bool,
  /// [`crate::append_sync::AppendSyncs::failures`] before the read: a later rollback may have cut a line that was read.
  sync_failures: u64,
  archive: StagedFile,
  /// The archive as read, held open for the same reason as the live log.
  _old_archive: Option<File>,
  archive_path: PathBuf,
  live: StagedFile,
  live_len: u64,
  archived_count: usize,
}

impl Store {
  /// Archive the oldest consecutive events before `cutoff` and advance metadata `archive_offset`.
  ///
  /// The live log is decoded as strict UTF-8 before any write. Invalid
  /// UTF-8, a non-object line, or a truthy non-string `timestamp` before the split point fails before any write, so
  /// the live log, the archive and `archive_offset` stay unchanged.
  ///
  /// An event appended while the new files are staged stays live. The session's event lock, metadata lock and event
  /// cache lock are held from the copy of the appended lines through the `archive_offset` update, so an append, an
  /// event-index stamp and a status read see the log and `archive_offset` together, either before the recycle or after
  /// it.
  pub async fn archive_events_before(
    &self,
    session_id: &str,
    cutoff: UtcDateTime,
  ) -> StoreResult<Option<PathBuf>> {
    let _recycle = self.recycle_lock(session_id).await;
    loop {
      let Some(mut prepared) = off_worker(|| self.prepare_recycle(session_id, cutoff))? else {
        return Ok(None);
      };
      #[cfg(test)]
      pause_recycle(RecycleStep::Prepared);
      let (published, _old_cache) = {
        // Lock order: the event lock, the metadata lock, then the event cache lock. Only sync code takes the cache
        // lock, so no await runs while it is held.
        let _event_guard = self.event_lock(session_id).await;
        let _metadata_guard = self.lock_for(session_id).await;
        let cache_entry = self.events_cache_entry(session_id);
        let mut cache = lock(&cache_entry, "session event cache mutex");
        self.publish_recycle(session_id, &mut cache, &mut prepared)?
      };
      if published {
        return Ok(Some(prepared.archive_path));
      }
    }
  }

  /// Read the live log, split it at `cutoff` and stage both new files. `None` when nothing is old enough.
  fn prepare_recycle(
    &self,
    session_id: &str,
    cutoff: UtcDateTime,
  ) -> StoreResult<Option<PreparedRecycle>> {
    let live_path = self.chat_events_path(session_id);
    let sync_failures = self.append_syncs.failures();
    // The size is read under the cache lock that every append holds, so it ends on a whole write.
    let identity = {
      let cache_entry = self.events_cache_entry(session_id);
      let _cache = lock(&cache_entry, "session event cache mutex");
      FileIdentity::read(&live_path)?
    };
    let Some(identity) = identity else { return Ok(None) };
    let mut old_live = match File::open(&live_path) {
      Ok(file) => file,
      Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
      Err(error) => return Err(path_error(&live_path, error)),
    };
    let mut raw = Vec::new();
    (&mut old_live)
      .take(identity.size())
      .read_to_end(&mut raw)
      .map_err(|error| path_error(&live_path, error))?;
    #[cfg(test)]
    pause_recycle(RecycleStep::Read);
    let text =
      std::str::from_utf8(&raw).map_err(|error| invalid_utf8(&live_path, error.valid_up_to()))?;
    let split = split_point(text, 0, cutoff, &live_path)?;
    // Blank lines are kept, not dropped, so each surviving line's physical index falls by exactly the archived count and
    // `archive_offset` keeps naming the same events across the rewrite. The rewrite drops a `\r` before a `\n`.
    let (mut kept, archived): (Vec<&str>, Vec<&str>) =
      lines(&text[..split]).partition(|line| str_methods::strip(line).is_empty());
    kept.extend(lines(&text[split..]));
    if archived.is_empty() {
      return Ok(None);
    }
    let date = cutoff.into_inner().date();
    let (iso_year, iso_week, _) = date.to_iso_week_date();
    let archive_dir =
      live_path.parent().expect("event log path has a parent").join(layout::ARCHIVES_DIR_NAME);
    fs::create_dir_all(&archive_dir).map_err(|error| path_error(&archive_dir, error))?;
    let archive_path = archive_dir.join(format!("chat_events.{iso_year}-W{iso_week:02}.jsonl"));
    let old_archive = File::open(&archive_path).ok();
    let archive = archive_write::stage_archive_lines(&archive_path, &archived)?;
    let replacement = joined_lines(&kept);
    let mut live = StagedFile::create(&live_path).map_err(|error| path_error(&live_path, error))?;
    live
      .file
      .write_all(replacement.as_bytes())
      .and_then(|()| live.file.sync_data())
      .map_err(|error| path_error(&live_path, error))?;
    let archived_count = archived.len();
    Ok(Some(PreparedRecycle {
      old_live,
      identity,
      read: raw.len() as u64,
      unterminated: !raw.ends_with(b"\n"),
      sync_failures,
      archive,
      _old_archive: old_archive,
      archive_path,
      live,
      live_len: replacement.len() as u64,
      archived_count,
    }))
  }

  /// Put the staged files in place with the lines appended since the read, and advance `archive_offset`. The caller holds
  /// the session's event lock, metadata lock and event cache lock. `false` when the log is no longer the one that was
  /// read plus appended lines. The second value is the cached list to drop once the locks are free.
  fn publish_recycle(
    &self,
    session_id: &str,
    cache: &mut Option<CachedChatEvents>,
    prepared: &mut PreparedRecycle,
  ) -> StoreResult<(bool, Option<CachedChatEvents>)> {
    let live_path = self.chat_events_path(session_id);
    // The cache lock already excludes new appends. Lines still waiting on their sync get their result first, so a
    // failed sync's rollback lands before the tail is read and no rollback can hit the file the rewrite replaces.
    self.append_syncs.settle(&live_path);
    let previous_identity = FileIdentity::read(&live_path)?;
    if self.append_syncs.failures() != prepared.sync_failures
      || !FileIdentity::keeps_prefix_of(previous_identity, Some(prepared.identity))
    {
      return Ok((false, None));
    }
    let mut tail = Vec::new();
    prepared
      .old_live
      .seek(SeekFrom::Start(prepared.read))
      .and_then(|_| prepared.old_live.read_to_end(&mut tail))
      .map_err(|error| path_error(&live_path, error))?;
    let mut tail = std::str::from_utf8(&tail)
      .map_err(|error| invalid_utf8(&live_path, prepared.read as usize + error.valid_up_to()))?;
    // An append after an unterminated line adds the newline first, and the staged log already ends that line.
    if prepared.unterminated {
      tail = tail.strip_prefix('\n').unwrap_or(tail);
    }
    let tail = joined_lines(&lines(tail).collect::<Vec<_>>());
    prepared.live.file.write_all(tail.as_bytes()).map_err(|error| path_error(&live_path, error))?;
    let previous_archived = self.read_archive_offset(session_id)?;
    let previous_history = LiveHistory::under_cache_lock(cache, previous_identity);
    self.fold_appended_into_facts(session_id, cache)?;
    let previous_live_events = self.status_fact_coverage(
      session_id,
      &previous_history,
      previous_identity,
      previous_archived,
    );
    prepared.archive.publish().map_err(|error| path_error(&prepared.archive_path, error))?;
    #[cfg(test)]
    pause_recycle(RecycleStep::AfterArchiveRename);
    let rewritten = prepared.live.publish().map_err(|error| path_error(&live_path, error));
    // The count moves after every attempt, as the offset update below does.
    self.note_history_change();
    rewritten?;
    // The replaced file's length is the rollback baseline from here on: a later failed sync keeps the rewritten
    // content instead of truncating it to the old file's durable length.
    self.append_syncs.note_rewritten(&live_path, prepared.live_len + tail.len() as u64);
    // The cached list still holds the log from before the rewrite, so it goes before the offset update.
    let old_cache = cache.take();
    lock(&self.event_cache_ledger, "event cache ledger mutex").forget(session_id);
    #[cfg(test)]
    pause_recycle(RecycleStep::AfterLiveRewrite);
    let archived_count = prepared.archived_count;
    let offset_updated =
      self.mutate_fresh_locked(session_id, false, true, |meta: &mut SessionMetadata| {
        meta.archive_offset += archived_count as i64;
        Ok(true)
      });
    // The count moves after the offset update too, as the cache clear used to announce. A memo stamped between the
    // rewrite and this update read the new log with the old offset, so it must not survive the recycle.
    self.note_history_change();
    offset_updated?;
    if let Some(previous_live_events) = previous_live_events {
      self.rebase_status_facts_after_archive(
        session_id,
        previous_identity,
        previous_archived,
        previous_live_events,
        archived_count,
        FileIdentity::read(&live_path)?,
      );
    }
    Ok((true, old_cache))
  }

  /// Fold the lines appended to the cached list into a fact memo of that list, so the rebase past the rewrite covers
  /// them. A memo of another list is left as it is, since its fold would read the whole list.
  fn fold_appended_into_facts(
    &self,
    session_id: &str,
    cache: &Option<CachedChatEvents>,
  ) -> StoreResult<()> {
    let Some(cached) = cache else { return Ok(()) };
    let current = self
      .node_facts_cache
      .lock()
      .expect("node facts cache mutex is not poisoned")
      .get(session_id)
      .is_some_and(|entry| {
        matches!(entry.key, NodeFactsKey::Cached { generation, .. } if generation == cached.generation)
      });
    if current {
      let mut never_stop = || false;
      self.node_facts_of(
        session_id,
        cached.generation,
        std::sync::Arc::clone(&cached.identity),
        &cached.events,
        &mut never_stop,
      )?;
    }
    Ok(())
  }
}

fn joined_lines(lines: &[&str]) -> String {
  lines.iter().flat_map(|line| [line, "\n"]).collect()
}

fn invalid_utf8(path: &std::path::Path, at: usize) -> StoreError {
  StoreError::new(format!("{}: invalid UTF-8 at byte {at}", path.display()))
}

#[cfg(test)]
mod tests {
  use std::sync::{Arc, Mutex, mpsc};
  use std::time::Duration;

  use serde_json::json;

  use super::*;
  use crate::event_types::ChatEvent;
  use crate::metadata::TaskProfile;
  use crate::task_tree::tests::make_store;
  use crate::write_faults::{Hit, inject_append_sync_fault};
  use nix::errno::Errno;

  /// A log rewritten after the read is read again, so a line that no longer precedes the cutoff
  /// stays live.
  #[tokio::test]
  async fn a_log_rewritten_after_the_read_is_read_again() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    seed_recycle_fixture(&store, "reread");
    let live = store.chat_events_path("reread");
    let rewritten =
      "{\"id\": \"new\", \"type\": \"user\", \"timestamp\": \"2025-02-06T00:00:00+00:00\"}\n";
    let target = live.clone();
    pause_recycle_with(move |step| {
      if step == RecycleStep::Prepared {
        std::fs::write(&target, rewritten).unwrap();
      }
    });
    let cutoff = UtcDateTime::parse("2025-02-04T00:00:00Z").unwrap();
    let archived = store.archive_events_before("reread", cutoff).await;
    clear_recycle_pause();

    assert_eq!(archived.unwrap(), None);
    assert_eq!(std::fs::read_to_string(&live).unwrap(), rewritten);
  }

  /// Writes a live log of two old events and one kept event, with no archive and no cached list.
  fn seed_recycle_fixture(store: &Store, session_id: &str) {
    let metadata = SessionMetadata::new(session_id, "recycle fixture", TaskProfile::Manager);
    let live = store.chat_events_path(session_id);
    std::fs::create_dir_all(live.parent().unwrap()).unwrap();
    std::fs::write(store.metadata_path(session_id), metadata.to_json_string(&[], true)).unwrap();
    std::fs::write(
      &live,
      concat!(
        "{\"id\": \"old-created\", \"type\": \"task_created\", \"timestamp\": \"2025-02-01T00:00:00+00:00\"}\n",
        "{\"id\": \"old-closed\", \"type\": \"task_closed\", \"outcome\": \"completed\", ",
        "\"timestamp\": \"2025-02-02T00:00:00+00:00\"}\n",
        "{\"id\": \"kept\", \"type\": \"user\", \"content\": \"later\", ",
        "\"timestamp\": \"2025-02-05T00:00:00+00:00\"}\n",
      ),
    )
    .unwrap();
  }

  fn ids(events: &[ChatEvent]) -> Vec<String> {
    events.iter().map(|event| event["id"].as_str().unwrap().to_string()).collect()
  }

  /// How long a paused recycle waits for its racer. A racing append or read on a free session finishes in milliseconds,
  /// so a fixed recycle that holds the session leaves the racer blocked for the whole wait, and the result does not
  /// depend on the wait's length. Kept under the 0.15 s unit-test gate, which judges each test
  /// alone.
  const RACER_WINDOW: Duration = Duration::from_millis(50);

  /// A send under the control lock, on its own thread and runtime, as a request races a recycle.
  fn send_under_control(store: &Arc<Store>, session_id: &'static str, id: &str) {
    let (store, id) = (Arc::clone(store), id.to_string());
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(async {
      let guard = store.control_lock().await;
      let event =
        json!({"id": id, "type": "user", "content": id, "timestamp": "2026-03-01T00:00:00+00:00"});
      store.persist_and_broadcast_locked(&guard, session_id, event).await.unwrap();
      guard.release().await.unwrap();
    });
  }

  /// [`RACER_WINDOW`] for a test that waits it out at two steps and so has to stay under the gate with both.
  const LOCKED_STEP_WINDOW: Duration = Duration::from_millis(15);

  /// A send that arrives at each step of a recycle is in the log once, after it. While the files are staged the send,
  /// and a send to another session, finish without waiting for the recycle.
  #[tokio::test]
  async fn a_send_at_any_step_of_a_recycle_is_kept_once() {
    let steps = [
      (RecycleStep::Read, false),
      (RecycleStep::Prepared, false),
      (RecycleStep::AfterArchiveRename, true),
      (RecycleStep::AfterLiveRewrite, true),
    ];
    for (at, locked) in steps {
      let home = tempfile::tempdir().unwrap();
      let store = Arc::new(make_store(home.path()));
      seed_recycle_fixture(&store, "raced-session");
      let (done_tx, done_rx) = mpsc::channel::<()>();
      let racer = Arc::new(Mutex::new(None));
      let (racing, slot) = (Arc::clone(&store), Arc::clone(&racer));
      pause_recycle_with(move |step| {
        if step != at || slot.lock().unwrap().is_some() {
          return;
        }
        let (store, done) = (Arc::clone(&racing), done_tx.clone());
        *slot.lock().unwrap() = Some(std::thread::spawn(move || {
          if !locked {
            send_under_control(&store, "other-session", "elsewhere");
          }
          send_under_control(&store, "raced-session", "raced");
          done.send(()).unwrap();
        }));
        // An unlocked step waits for the send itself, and the long timeout only ends a hung test.
        let window = if locked { LOCKED_STEP_WINDOW } else { Duration::from_secs(60) };
        let answered = done_rx.recv_timeout(window).is_ok();
        assert_eq!(answered, !locked, "the send at {step:?}");
      });

      let cutoff = UtcDateTime::parse("2025-02-04T00:00:00Z").unwrap();
      let archive = store.archive_events_before("raced-session", cutoff).await.unwrap();
      racer.lock().unwrap().take().unwrap().join().unwrap();
      clear_recycle_pause();
      assert!(archive.is_some(), "the recycle archives the two old events");
      assert_eq!(store.read_archive_offset("raced-session").unwrap(), 2, "{at:?}");
      assert_eq!(
        ids(&store.load_all_facts("raced-session").unwrap()),
        ["old-created", "old-closed", "kept", "raced"],
        "{at:?}"
      );
    }
  }

  /// A server death at each write point loses no event. Before the live rewrite every event is live and
  /// `archive_offset` is right. Between the rewrite and the offset update the old events are only in the archive.
  #[tokio::test]
  async fn a_server_death_at_any_write_point_loses_no_event() {
    let steps = [
      (RecycleStep::Prepared, 3),
      (RecycleStep::AfterArchiveRename, 3),
      (RecycleStep::AfterLiveRewrite, 1),
    ];
    for (at, live_events) in steps {
      let home = tempfile::tempdir().unwrap();
      let store = make_store(home.path());
      seed_recycle_fixture(&store, "died");
      let died = std::thread::spawn(move || {
        pause_recycle_with(move |step| assert_ne!(step, at, "the server dies here"));
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let cutoff = UtcDateTime::parse("2025-02-04T00:00:00Z").unwrap();
        runtime.block_on(store.archive_events_before("died", cutoff)).unwrap();
      });
      assert!(died.join().is_err(), "{at:?}");

      let after = make_store(home.path());
      let events = ids(&after.load_all_facts("died").unwrap());
      assert_eq!(after.read_archive_offset("died").unwrap(), 0, "{at:?}");
      assert_eq!(events.len(), live_events, "{at:?}: {events:?}");
      if at == RecycleStep::AfterLiveRewrite {
        let archive = &after.archive_paths("died").unwrap()[0];
        assert_eq!(std::fs::read_to_string(archive).unwrap().lines().count(), 2);
      }
    }
  }

  /// A status read that runs between a recycle's live-log rewrite and its `archive_offset` update answers the history
  /// before the recycle or after it. Both end in `completed`: the recycle moves the closing `task_closed` into the
  /// archive, and the read still counts it. A read that pairs the new log with the old offset misses it and answers
  /// `open`.
  #[tokio::test]
  async fn a_status_read_racing_a_recycle_answers_the_recycled_history() {
    let home = tempfile::tempdir().unwrap();
    let store = Arc::new(make_store(home.path()));
    let session_id = "recycle-status-race";
    seed_recycle_fixture(&store, session_id);
    let cutoff = UtcDateTime::parse("2025-02-04T00:00:00Z").unwrap();

    let (start_tx, start_rx) = mpsc::channel::<()>();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let answer = Arc::new(Mutex::new(None));
    let reading = Arc::clone(&store);
    let reader_answer = Arc::clone(&answer);
    let reader = std::thread::spawn(move || {
      start_rx.recv().unwrap();
      *reader_answer.lock().unwrap() = Some(reading.status_task_state(session_id));
      done_tx.send(()).unwrap();
    });
    pause_recycle_with(move |step| {
      if step == RecycleStep::AfterLiveRewrite {
        start_tx.send(()).unwrap();
        let _ = done_rx.recv_timeout(RACER_WINDOW);
      }
    });

    store.archive_events_before(session_id, cutoff).await.unwrap().unwrap();
    reader.join().unwrap();
    clear_recycle_pause();
    let read = answer.lock().unwrap().take().expect("the status read answered");
    assert_eq!(read.unwrap(), "completed");
  }

  /// An append whose sync fails while a recycle runs rolls back before the recycle reads the log, so the
  /// recycle archives and keeps only durable lines; the rewrite's new length is the rollback baseline, so the
  /// rolled-back line leaves no trace: no lost kept line, no extra line, no NUL byte.
  #[tokio::test]
  async fn a_failed_sync_racing_a_recycle_loses_no_kept_line() {
    let home = tempfile::tempdir().unwrap();
    let store = Arc::new(make_store(home.path()));
    let session_id = "recycle-sync-fault";
    seed_recycle_fixture(&store, session_id);
    let cutoff = UtcDateTime::parse("2025-02-04T00:00:00Z").unwrap();
    let live = store.chat_events_path(session_id);
    let fault = inject_append_sync_fault(&store, &live, 1, Errno::EIO as i32);

    // The append's line is written and its sync pending while the recycle settles the file.
    let guard = store.control_lock().await;
    store
      .append_chat_event_locked(
        &guard,
        session_id,
        json!({
          "id": "unconfirmed", "type": "user", "content": "raced",
          "timestamp": "2026-03-01T00:00:00+00:00"
        }),
      )
      .unwrap();
    let archive = store.archive_events_before(session_id, cutoff).await.unwrap();
    assert!(archive.is_some(), "the recycle archives the two old events");
    assert!(guard.release().await.is_err(), "the failed sync reaches the holder");

    // The rolled-back line is gone everywhere; the kept line survived the rewrite byte for byte.
    let raw = std::fs::read(&live).unwrap();
    assert!(!raw.contains(&0), "the rewrite left no NUL byte: {raw:?}");
    let text = String::from_utf8(raw).unwrap();
    assert_eq!(text.lines().count(), 1, "only the kept line remains: {text}");
    assert!(text.contains("kept"));
    assert_eq!(
      ids(&store.load_all_facts(session_id).unwrap()),
      ["old-created", "old-closed", "kept"]
    );
    assert_eq!(fault.hits(), [Hit::Failed]);
  }

  /// A history stamp taken between the recycle's live-log rewrite and its `archive_offset` update is superseded when
  /// the recycle ends. Memos compare the history count, so a memo stamped in that window must not survive the recycle.
  #[tokio::test]
  async fn a_history_stamp_taken_mid_recycle_is_superseded_by_it() {
    let home = tempfile::tempdir().unwrap();
    let store = Arc::new(make_store(home.path()));
    let session_id = "recycle-history-stamp";
    seed_recycle_fixture(&store, session_id);
    let cutoff = UtcDateTime::parse("2025-02-04T00:00:00Z").unwrap();

    let stamp = Arc::new(Mutex::new(None));
    let stamp_slot = Arc::clone(&stamp);
    let observed = Arc::clone(&store);
    pause_recycle_with(move |step| {
      if step == RecycleStep::AfterLiveRewrite {
        *stamp_slot.lock().unwrap() = Some(observed.history_changes());
      }
    });

    store.archive_events_before(session_id, cutoff).await.unwrap().unwrap();
    clear_recycle_pause();
    let mid_recycle = stamp.lock().unwrap().take().expect("the recycle paused after its rewrite");
    assert!(store.history_changes() > mid_recycle, "the count moves again after the offset update");
  }
}

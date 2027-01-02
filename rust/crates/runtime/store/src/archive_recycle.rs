//! The recycle that moves a session's oldest live events into its archive and advances `archive_offset`.
//!
//! A send holds the control lock while it waits for its session's metadata and event cache locks, so a recycle
//! that held them over a long log would stall every session. It therefore reads, splits and stages both new files
//! under its own recycle lock, which no holder of the control lock takes. The locked part copies the lines appended
//! since the read, renames the staged files and moves `archive_offset`.
//!
//! Before the archive changes, the old live log is hard-linked into the home's `recycle-links` directory, and the link
//! goes only when the new live log and `archive_offset` are on disk. [`crate::recycle_repair`] repairs a session that
//! still has one.

#[cfg(test)]
use std::cell::RefCell;
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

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
  /// The old live log is linked and the archive is not yet replaced.
  Linked,
  /// The new archive is in place and the live log is not yet rewritten.
  AfterArchiveRename,
  /// The live log has been rewritten and `archive_offset` is not yet advanced.
  AfterLiveRewrite,
  /// `archive_offset` is advanced and the link is not yet removed.
  AfterOffset,
  /// A repair has seen to the live log and not yet set `archive_offset`.
  RepairRewritten,
  /// A repair has set `archive_offset` and not yet removed the link.
  RepairCounted,
}

#[cfg(test)]
type RecyclePause = Box<dyn FnMut(RecycleStep)>;

#[cfg(test)]
thread_local! {
  static RECYCLE_PAUSE: RefCell<Option<RecyclePause>> = const { RefCell::new(None) };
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
pub(crate) fn pause_recycle(step: RecycleStep) {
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
  /// An append can skip the event lock. Check for its pending rollback under the cache lock,
  /// then release both locks a control holder needs before waiting for the sync.
  pub(crate) async fn with_settled_log<T>(
    &self,
    session_id: &str,
    publish: impl FnOnce(&mut Option<CachedChatEvents>) -> StoreResult<T>,
  ) -> StoreResult<T> {
    let _event = self.event_lock(session_id).await;
    let path = self.chat_events_path(session_id);
    loop {
      let ticket = {
        let _metadata = self.lock_for(session_id).await;
        let entry = self.events_cache_entry(session_id);
        let mut cache = lock(&entry, "session event cache mutex");
        let Some(ticket) = self.append_syncs.pending_for(&path) else {
          return publish(&mut cache);
        };
        ticket
      };
      // A failed sync has rolled back its lines by the time the ticket resolves.
      let _ = off_worker(|| ticket.wait());
    }
  }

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
    self.repair_cut_recycle(session_id).await?;
    loop {
      let Some(mut prepared) = off_worker(|| self.prepare_recycle(session_id, cutoff))? else {
        return Ok(None);
      };
      #[cfg(test)]
      pause_recycle(RecycleStep::Prepared);
      let published = self
        .with_settled_log(session_id, |cache| {
          self.publish_recycle(session_id, cache, &mut prepared)
        })
        .await;
      match published {
        Ok((true, _old_cache)) => {
          #[cfg(test)]
          pause_recycle(RecycleStep::AfterOffset);
          off_worker(|| self.end_recycle(session_id))?;
          return Ok(Some(prepared.archive_path));
        }
        Ok((false, _)) => {}
        Err(error) => {
          // The repair logs its own failure and leaves the link; this recycle's error is the one to return.
          let _ = self.repair_cut_recycle(session_id).await;
          return Err(error);
        }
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
    let link = self.recycle_link(session_id);
    let link_dir = link.parent().expect("a recycle link has a parent");
    fs::create_dir_all(link_dir).map_err(|error| path_error(link_dir, error))?;
    let old_archive = File::open(&archive_path).ok();
    let archive = archive_write::stage_archive_lines(&archive_path, &archived)?;
    let replacement = joined_lines(&kept);
    let live = archive_write::stage_synced(&live_path, &replacement)?;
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
    let link = self.recycle_link(session_id);
    fs::hard_link(&live_path, &link).map_err(|error| path_error(&link, error))?;
    #[cfg(test)]
    pause_recycle(RecycleStep::Linked);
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
    self.note_state_session(session_id);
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
        Arc::clone(&cached.identity),
        &cached.events,
        &mut never_stop,
      )?;
    }
    Ok(())
  }
}

pub(crate) fn joined_lines(lines: &[&str]) -> String {
  lines.iter().flat_map(|line| [line, "\n"]).collect()
}

fn invalid_utf8(path: &Path, at: usize) -> StoreError {
  StoreError::new(format!("{}: invalid UTF-8 at byte {at}", path.display()))
}

#[cfg(test)]
mod tests {
  use std::sync::{Arc, Mutex, mpsc};
  use std::time::Duration;

  use serde_json::json;
  use tokio::runtime::Builder;

  use super::*;
  use crate::event_types::ChatEvent;
  use crate::metadata::TaskProfile;
  use crate::task_tree::tests::make_store;
  use crate::write_faults::{Hit, inject_append_sync_fault};
  use nix::errno::Errno;

  #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
  async fn recycle_leaves_metadata_and_cache_free_while_an_append_syncs() {
    let home = tempfile::tempdir().unwrap();
    let store = Arc::new(make_store(home.path()));
    let sid = "pending";
    seed_recycle_fixture(&store, sid);
    let path = store.chat_events_path(sid);
    let hold = crate::write_faults::hold_append_syncs(&store, &path);
    let guard = store.control_lock().await;
    store.append_chat_event_locked(&guard, sid, json!({"type": "user"})).unwrap();
    let queued = store.append_syncs.queued(&path);
    let recycle = tokio::spawn({
      let store = Arc::clone(&store);
      async move { store.with_settled_log(sid, |_| Ok(())).await }
    });
    while store.append_syncs.queued(&path) == queued {
      tokio::task::yield_now().await;
    }
    let metadata = store.lock_for(sid).await;
    assert!(store.events_cache_entry(sid).try_lock().is_ok());
    assert!(!recycle.is_finished());
    drop(metadata);
    drop(hold);
    guard.release().await.unwrap();
    recycle.await.unwrap().unwrap();
  }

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
    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(async {
      let guard = store.control_lock().await;
      let event =
        json!({"id": id, "type": "user", "content": id, "timestamp": "2026-03-01T00:00:00+00:00"});
      store.append_chat_event_locked(&guard, session_id, event).unwrap();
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
      (RecycleStep::Linked, true),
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

  /// A recycle of the fixture on its own thread, or a server start's repair, that dies at `step`. `before` runs at each
  /// step the recycle reaches.
  fn dies_at(
    store: &Arc<Store>,
    step: RecycleStep,
    repairing: bool,
    before: impl Fn(RecycleStep) + Send + 'static,
  ) {
    let store = Arc::clone(store);
    let died = std::thread::spawn(move || {
      pause_recycle_with(move |at| {
        before(at);
        assert_ne!(at, step, "the server dies here");
      });
      let runtime = Builder::new_current_thread().enable_all().build().unwrap();
      runtime.block_on(async {
        if repairing {
          store.repair_cut_recycles().await;
        } else {
          let cutoff = UtcDateTime::parse("2025-02-04T00:00:00Z").unwrap();
          store.archive_events_before("died", cutoff).await.unwrap();
        }
      });
    });
    assert!(died.join().is_err(), "{step:?}");
  }

  /// The fixture, which no cron task binds.
  fn seed_died(home: &Path) -> Arc<Store> {
    let store = make_store(home);
    seed_recycle_fixture(&store, "died");
    Arc::new(store)
  }

  /// Every event is visible once and in order, `archive_offset` counts the archived ones and no link is left.
  fn assert_whole(store: &Store, expected: &[&str], case: &str) {
    assert_eq!(ids(&store.load_all_facts("died").unwrap()), expected, "{case}");
    let archived: usize = store
      .archive_paths("died")
      .unwrap()
      .iter()
      .map(|path| std::fs::read_to_string(path).unwrap().lines().count())
      .sum();
    assert_eq!(store.read_archive_offset("died").unwrap(), archived, "{case}");
    assert!(!store.recycle_link("died").exists(), "{case}");
  }

  /// The content of the session's logs, metadata and link, to tell that nothing changed.
  fn files(store: &Store) -> Vec<Option<Vec<u8>>> {
    let mut paths = vec![store.chat_events_path("died"), store.metadata_path("died")];
    paths.push(store.recycle_link("died"));
    paths.extend(store.archive_paths("died").unwrap().iter().cloned());
    paths.iter().map(|path| std::fs::read(path).ok()).collect()
  }

  /// A server death at each write point of a recycle, and of the repair after it, loses and repeats no event once the
  /// next server has started, also after that server appends and recycles again.
  #[tokio::test]
  async fn a_server_death_at_any_write_point_keeps_every_event_once() {
    use RecycleStep::{
      AfterArchiveRename, AfterLiveRewrite, AfterOffset, Linked, Prepared, RepairCounted,
      RepairRewritten,
    };
    let cases = [
      (Prepared, None),
      (Linked, None),
      (AfterArchiveRename, None),
      (AfterArchiveRename, Some(RepairRewritten)),
      (AfterArchiveRename, Some(RepairCounted)),
      (AfterLiveRewrite, None),
      (AfterLiveRewrite, Some(RepairRewritten)),
      (AfterLiveRewrite, Some(RepairCounted)),
      (AfterOffset, None),
    ];
    for (at, repair_at) in cases {
      let case = format!("{at:?}, then {repair_at:?}");
      let home = tempfile::tempdir().unwrap();
      dies_at(&seed_died(home.path()), at, false, |_| {});
      if let Some(step) = repair_at {
        dies_at(&Arc::new(make_store(home.path())), step, true, |_| {});
      }

      let after = Arc::new(make_store(home.path()));
      after.repair_cut_recycles().await;
      assert_whole(&after, &["old-created", "old-closed", "kept"], &case);

      let appending = Arc::clone(&after);
      std::thread::spawn(move || send_under_control(&appending, "died", "later")).join().unwrap();
      let cutoff = UtcDateTime::parse("2025-02-10T00:00:00Z").unwrap();
      after.archive_events_before("died", cutoff).await.unwrap().expect("an archive is written");
      assert_whole(&after, &["old-created", "old-closed", "kept", "later"], &case);
      assert_eq!(after.read_archive_offset("died").unwrap(), 3, "{case}");
    }
  }

  /// With the database deciding, a recycle that dies after its rewrite, before its rows are committed, is repaired
  /// from the archive with no report.
  #[tokio::test]
  async fn a_recycle_cut_before_its_rows_commit_is_repaired_with_no_report() {
    let home = tempfile::tempdir().unwrap();
    let store = seed_died(home.path());
    store.sync_state(|| false).unwrap();
    let database = home.path().join("state.sqlite3");
    // The rows as they were before the recycle.
    let before = home.path().join("before.sqlite3");
    let connection = rusqlite::Connection::open(&database).unwrap();
    connection.execute("VACUUM INTO ?1", [before.to_str().unwrap()]).unwrap();
    drop(connection);
    dies_at(&store, RecycleStep::AfterLiveRewrite, false, |_| {});
    drop(store);
    for suffix in ["-wal", "-shm"] {
      let _ = std::fs::remove_file(home.path().join(format!("state.sqlite3{suffix}")));
    }
    std::fs::rename(&before, &database).unwrap();
    rusqlite::Connection::open(&database).unwrap().pragma_update(None, "user_version", 2).unwrap();

    let after = make_store(home.path());
    crate::write_faults::enable_database_authority(&after);
    let mut reports = after.take_state_rebuild_receiver().unwrap();
    after.repair_cut_recycles().await;
    after.repair_state_at_start().unwrap();
    assert!(reports.try_recv().is_err());
    assert_whole(&after, &["old-created", "old-closed", "kept"], "cut before the commit");
    after.sync_state(|| false).unwrap();
    assert!(after.check_state().unwrap());
  }

  /// With the database deciding, a power loss during a recycle can also take a committed metadata edit that no sync had
  /// covered: the start keeps the row's text.
  #[tokio::test]
  async fn a_start_keeps_a_committed_metadata_edit_that_a_cut_recycle_would_write_over() {
    let home = tempfile::tempdir().unwrap();
    let store = seed_died(home.path());
    store.sync_state(|| false).unwrap();
    dies_at(&store, RecycleStep::AfterArchiveRename, false, |_| {});
    drop(store);
    let connection = rusqlite::Connection::open(home.path().join("state.sqlite3")).unwrap();
    connection.pragma_update(None, "user_version", 2).unwrap();
    // The row holds an edit that the file lost.
    let edit = "UPDATE session SET doc = replace(doc, 'recycle fixture', 'renamed'), meta_sig = 'due:' || meta_sig";
    assert_eq!(connection.execute(edit, []).unwrap(), 1);
    drop(connection);

    let after = make_store(home.path());
    crate::write_faults::enable_database_authority(&after);
    after.repair_cut_recycles().await;
    after.repair_state_at_start().unwrap();
    assert_eq!(after.read_metadata_fresh("died").unwrap().unwrap().name, "renamed");
    assert_whole(&after, &["old-created", "old-closed", "kept"], "metadata edit");
  }

  /// With the database deciding, a power loss during a recycle can take a committed line that no sync had covered: the
  /// recycle's repair leaves its owed entry for the state repair, which brings the line back.
  #[tokio::test]
  async fn a_start_brings_back_an_owed_line_after_it_rewrites_a_cut_recycle() {
    let home = tempfile::tempdir().unwrap();
    let store = seed_died(home.path());
    store.sync_state(|| false).unwrap();
    let size = std::fs::metadata(store.chat_events_path("died")).unwrap().len();
    dies_at(&store, RecycleStep::AfterArchiveRename, false, |_| {});
    drop(store);
    let line = r#"{"id":"lost","type":"user","actor":"user","content":"made up","timestamp":"2025-02-05T00:00:00Z"}"#;
    let connection = rusqlite::Connection::open(home.path().join("state.sqlite3")).unwrap();
    connection.pragma_update(None, "user_version", 2).unwrap();
    connection
      .execute(
        "INSERT INTO message (session_id, id, seq, kind, state, text, digest, data) \
         VALUES ('died', 'lost', 0, ?1, '', ?2, '', '')",
        [charliebot_state_db::OWED_ONLY_KIND, &format!("{size} {line}")],
      )
      .unwrap();
    drop(connection);

    let after = make_store(home.path());
    crate::write_faults::enable_database_authority(&after);
    after.repair_cut_recycles().await;
    after.repair_state_at_start().unwrap();
    assert_whole(&after, &["old-created", "old-closed", "kept", "lost"], "owed line");
  }

  /// A line appended while the files were staged is in the new live log only unsynced, so a power loss can cut it.
  #[tokio::test]
  async fn a_power_loss_keeps_a_line_appended_while_the_recycle_prepared() {
    // The bytes of the new live log that survive, given where the appended line starts.
    let cuts: [fn(usize) -> usize; 3] = [|line| line, |line| line + 5, |_| 0];
    for (index, cut) in cuts.iter().enumerate() {
      for old_metadata in [false, true] {
        let case = format!("cut {index}, old metadata {old_metadata}");
        let home = tempfile::tempdir().unwrap();
        let store = seed_died(home.path());
        let metadata = std::fs::read(store.metadata_path("died")).unwrap();
        let appending = Arc::clone(&store);
        dies_at(&store, RecycleStep::AfterOffset, false, move |at| {
          if at == RecycleStep::Prepared {
            std::thread::scope(|scope| {
              scope.spawn(|| send_under_control(&appending, "died", "raced"));
            });
          }
        });
        let live = store.chat_events_path("died");
        let bytes = std::fs::read(&live).unwrap();
        let appended = bytes.iter().position(|&byte| byte == b'\n').unwrap() + 1;
        std::fs::write(&live, &bytes[..cut(appended)]).unwrap();
        if old_metadata {
          std::fs::write(store.metadata_path("died"), metadata).unwrap();
        }

        let after = make_store(home.path());
        after.repair_cut_recycles().await;
        assert_whole(&after, &["old-created", "old-closed", "kept", "raced"], &case);
      }
    }
  }

  /// A live rewrite that fails is repaired before the error returns.
  #[tokio::test]
  async fn a_failed_recycle_is_repaired_at_once() {
    let home = tempfile::tempdir().unwrap();
    let store = seed_died(home.path());
    let data = store.chat_events_path("died").parent().unwrap().to_path_buf();
    pause_recycle_with(move |step| {
      if step != RecycleStep::AfterArchiveRename {
        return;
      }
      // The staged live log is the one sibling.
      for entry in std::fs::read_dir(&data).unwrap() {
        let entry = entry.unwrap();
        if charliebot_core::fsutil::is_sibling_name(&entry.file_name()) {
          std::fs::remove_file(entry.path()).unwrap();
        }
      }
    });
    let cutoff = UtcDateTime::parse("2025-02-04T00:00:00Z").unwrap();
    let failed = store.archive_events_before("died", cutoff).await;
    clear_recycle_pause();

    assert!(failed.is_err());
    assert_whole(&store, &["old-created", "old-closed", "kept"], "failed rewrite");
  }

  /// A count that contradicts `archive_offset` changes no file and keeps the link.
  #[tokio::test]
  async fn a_repair_that_cannot_decide_changes_nothing() {
    let home = tempfile::tempdir().unwrap();
    dies_at(&seed_died(home.path()), RecycleStep::AfterArchiveRename, false, |_| {});
    let store = make_store(home.path());
    let mut metadata = SessionMetadata::new("died", "recycle fixture", TaskProfile::Manager);
    metadata.archive_offset = 5;
    std::fs::write(store.metadata_path("died"), metadata.to_json_string(&[], true)).unwrap();
    let before = files(&store);

    assert!(store.repair_cut_recycle("died").await.is_err());
    assert_eq!(files(&store), before);
  }

  /// A server start repairs the sessions its link directory names and no other; a link with no session goes.
  #[tokio::test]
  async fn a_server_start_reads_only_the_linked_sessions() {
    let home = tempfile::tempdir().unwrap();
    dies_at(&seed_died(home.path()), RecycleStep::AfterArchiveRename, false, |_| {});
    let store = make_store(home.path());
    let link = store.recycle_link("died");
    std::fs::remove_file(&link).unwrap();
    let before = files(&store);

    store.repair_cut_recycles().await;
    std::fs::remove_dir(link.parent().unwrap()).unwrap();
    store.repair_cut_recycles().await;
    assert_eq!(files(&store), before);

    let gone = store.recycle_link("gone");
    std::fs::create_dir(link.parent().unwrap()).unwrap();
    std::fs::write(&gone, "").unwrap();
    store.repair_cut_recycles().await;
    assert!(!gone.exists());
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
    // The recycle runs as its own task: its renames are not the holder's.
    let recycle = tokio::spawn({
      let store = Arc::clone(&store);
      async move { store.archive_events_before(session_id, cutoff).await }
    });
    let archive = recycle.await.unwrap().unwrap();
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

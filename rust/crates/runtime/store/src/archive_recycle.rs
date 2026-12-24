//! The recycle that moves a session's oldest live events into its archive and advances `archive_offset`.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use charliebot_core::{fsutil, str_methods, text_repr};
use serde_json::Value;

use crate::archive_write;
use crate::chat_events::decode_line;
use crate::event_types::FileIdentity;
use crate::events::LiveHistory;
use crate::layout;
use crate::lock::lock;
use crate::metadata::{SessionMetadata, UtcDateTime};
use crate::store::CachedChatEvents;
use crate::{Store, StoreError, StoreResult, path_error};

/// The points of a recycle that a test pauses at, with the recycle's locks held.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RecycleStep {
  /// The live log has been read and not yet rewritten.
  AfterRawRead,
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

impl Store {
  /// Archive the oldest consecutive events before `cutoff` and advance metadata `archive_offset`.
  ///
  /// The live log is decoded as strict UTF-8 before any write. Invalid
  /// UTF-8, a non-object line, or a truthy non-string `timestamp` before the split point fails before any write, so
  /// the live log, the archive and `archive_offset` stay unchanged.
  ///
  /// The recycle holds the session's event lock, its metadata lock and its event cache lock from the raw read of the
  /// live log through the `archive_offset` update. An append, an event-index stamp and a status read therefore see the
  /// log and `archive_offset` together, either before the recycle or after it.
  pub async fn archive_events_before(
    &self,
    session_id: &str,
    cutoff: UtcDateTime,
  ) -> StoreResult<Option<PathBuf>> {
    // Lock order: the event lock, the metadata lock, then the event cache lock. Only sync code takes the cache lock, so
    // no await runs while it is held.
    let _event_guard = self.event_lock(session_id).await;
    let _metadata_guard = self.lock_for(session_id).await;
    let cache_entry = self.events_cache_entry(session_id);
    let mut cache = lock(&cache_entry, "session event cache mutex");
    self.recycle_locked(session_id, &mut cache, cutoff)
  }

  /// The recycle's reads and writes. The caller holds the session's event lock, its metadata lock and its event cache
  /// lock.
  fn recycle_locked(
    &self,
    session_id: &str,
    cache: &mut Option<CachedChatEvents>,
    cutoff: UtcDateTime,
  ) -> StoreResult<Option<PathBuf>> {
    let live_path = self.chat_events_path(session_id);
    // The cache lock already excludes new appends. Lines still waiting on their sync get their result first, so a
    // failed sync's rollback lands before the raw read and no rollback can hit the file the rewrite replaces.
    self.append_syncs.settle(&live_path);
    let previous_identity = FileIdentity::read(&live_path)?;
    let previous_archived = self.read_archive_offset(session_id)?;
    let previous_history = LiveHistory::under_cache_lock(cache, previous_identity);
    let previous_live_events = self.status_fact_coverage(
      session_id,
      &previous_history,
      previous_identity,
      previous_archived,
    );
    let raw = match fs::read(&live_path) {
      Ok(raw) => raw,
      Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
      Err(error) => return Err(path_error(&live_path, error)),
    };
    #[cfg(test)]
    pause_recycle(RecycleStep::AfterRawRead);
    let text = std::str::from_utf8(&raw).map_err(|error| {
      StoreError::new(format!(
        "{}: invalid UTF-8 at byte {}",
        live_path.display(),
        error.valid_up_to()
      ))
    })?;
    // `\n`-only lines, the same split every event reader counts: a lone `\r` stays inside its line. A `\r` right before
    // the `\n` is the terminator, which the rewrite drops as the base's universal-newline rewrite did. Blank lines are
    // kept, not dropped, so each surviving line's physical index falls by exactly the archived count and
    // `archive_offset` keeps naming the same events across the rewrite.
    let mut archived_raw = Vec::new();
    let mut kept_raw = Vec::new();
    let mut split_reached = false;
    let numbered_lines =
      text.split_terminator('\n').map(|line| line.strip_suffix('\r').unwrap_or(line)).enumerate();
    for (index, line) in numbered_lines {
      if split_reached {
        kept_raw.push(line);
        continue;
      }
      if str_methods::strip(line).is_empty() {
        kept_raw.push(line);
        continue;
      }
      if archives_line(line, cutoff, &live_path, index + 1)? {
        archived_raw.push(line);
      } else {
        split_reached = true;
        kept_raw.push(line);
      }
    }
    if archived_raw.is_empty() {
      return Ok(None);
    }
    let date = cutoff.into_inner().date();
    let (iso_year, iso_week, _) = date.to_iso_week_date();
    let archive_dir =
      live_path.parent().expect("event log path has a parent").join(layout::ARCHIVES_DIR_NAME);
    fs::create_dir_all(&archive_dir).map_err(|error| path_error(&archive_dir, error))?;
    let archive_path = archive_dir.join(format!("chat_events.{iso_year}-W{iso_week:02}.jsonl"));
    archive_write::append_archive_lines(&archive_path, &archived_raw)?;
    let mut replacement = String::new();
    for line in kept_raw {
      replacement.push_str(line);
      replacement.push('\n');
    }
    let rewritten = fsutil::atomic_write_text(&live_path, &replacement)
      .map_err(|error| path_error(&live_path, error));
    // The count moves after every attempt: a rewrite whose later step fails can still have replaced the log.
    self.note_history_change();
    rewritten?;
    // The replaced file's length is the rollback baseline from here on: a later failed sync keeps the rewritten
    // content instead of truncating it to the old file's durable length.
    self.append_syncs.note_rewritten(&live_path, replacement.len() as u64);
    // The cached list still holds the log from before the rewrite, so it goes before the offset update.
    *cache = None;
    lock(&self.event_cache_ledger, "event cache ledger mutex").forget(session_id);
    #[cfg(test)]
    pause_recycle(RecycleStep::AfterLiveRewrite);
    let archived_count = archived_raw.len();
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
    Ok(Some(archive_path))
  }
}

/// Whether a non-blank line before the split point is an event older than `cutoff`. A line that is not JSON, or
/// whose `timestamp` is missing, falsy or unparsable, is not archived and starts the kept part. A JSON value that
/// is not an object, or a truthy `timestamp` that is not a string, fails the archive.
fn archives_line(
  line: &str,
  cutoff: UtcDateTime,
  live_path: &Path,
  line_number: usize,
) -> StoreResult<bool> {
  let Ok(event) = decode_line(str_methods::strip(line).as_bytes()) else {
    tracing::debug!(path = %live_path.display(), line = line_number, "chat_event_archive_parse_skip");
    return Ok(false);
  };
  let Value::Object(event) = event else {
    return Err(StoreError::new(format!(
      "{}:{line_number}: chat event is not a JSON object",
      live_path.display()
    )));
  };
  let timestamp = match event.get("timestamp") {
    Some(timestamp) if text_repr::is_truthy(timestamp) => timestamp,
    _ => return Ok(false),
  };
  let Value::String(timestamp) = timestamp else {
    return Err(StoreError::new(format!(
      "{}:{line_number}: chat event timestamp is not a string",
      live_path.display()
    )));
  };
  let Ok(parsed) = UtcDateTime::parse(timestamp) else {
    tracing::debug!(path = %live_path.display(), line = line_number, "chat_event_archive_ts_parse_skip");
    return Ok(false);
  };
  Ok(parsed < cutoff)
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

  /// An append that runs while a recycle has read the live log lands after the recycle, and the recycle keeps it. The
  /// append runs on its own thread. The recycle pauses after its raw read until the append has had its chance to
  /// finish, or until `RACER_WINDOW` passes.
  #[tokio::test]
  async fn an_append_racing_a_recycle_is_in_the_log_after_it() {
    let home = tempfile::tempdir().unwrap();
    let store = Arc::new(make_store(home.path()));
    let session_id = "recycle-append-race";
    seed_recycle_fixture(&store, session_id);
    let cutoff = UtcDateTime::parse("2025-02-04T00:00:00Z").unwrap();

    let (start_tx, start_rx) = mpsc::channel::<()>();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let racing = Arc::clone(&store);
    let racer = std::thread::spawn(move || {
      start_rx.recv().unwrap();
      let raced = json!({"id": "raced", "type": "user", "content": "raced", "timestamp": "2026-03-01T00:00:00+00:00"});
      let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
      runtime.block_on(racing.persist_and_broadcast(session_id, raced)).unwrap();
      done_tx.send(()).unwrap();
    });
    pause_recycle_with(move |step| {
      if step == RecycleStep::AfterRawRead {
        start_tx.send(()).unwrap();
        let _ = done_rx.recv_timeout(RACER_WINDOW);
      }
    });

    let archive = store.archive_events_before(session_id, cutoff).await.unwrap();
    racer.join().unwrap();
    clear_recycle_pause();
    assert!(archive.is_some(), "the recycle archives the two old events");
    assert_eq!(
      ids(&store.load_all_facts(session_id).unwrap()),
      ["old-created", "old-closed", "kept", "raced"]
    );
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

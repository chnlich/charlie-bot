//! Deferred durability for appended log lines.
//!
//! An append writes its line without a data sync, so no caller holds a lock across an fsync. Each written line registers
//! a [`SyncTicket`]; a per-file drain thread runs one fsync and answers every ticket that fsync covers. An fsync covers
//! every write to the file made before it, so one sync confirms a whole batch, and a file's tickets answer in the order
//! their lines were written.
//!
//! While the database decides ([`crate::state_owed`]), a fact line is owed: its answer rests on the commit of its job
//! ([`crate::commit_count`]) and no longer on this fsync, which only chat content still waits for.
//! [`AppendSyncs::wait_answer`] is the one place that decides what an answer waits for.
//!
//! A failed fsync rolls the file back to its last durable length and fails every ticket of that file, so no later
//! writer reads an unconfirmed line as a fact. [`AppendSyncs::failures`] counts those rollbacks: a lock holder that
//! read a line before the rollback learns of it from the count, and the store drops its caches of the lines.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex as StdMutex};
use std::thread::Builder;
use std::time::{Duration, Instant};

use charliebot_core::control_hold::check_disk_wait;
use charliebot_core::fsutil;
use charliebot_core::logging::STORE_LOG_TARGET;
use charliebot_core::off_worker::off_worker;
use charliebot_state_db::FileMark;

use crate::commit_count::{Commits, Since};
use crate::lock::lock;
use crate::state_notes::StateLive;
#[cfg(any(test, feature = "write-faults"))]
use crate::write_fault_types::{Write, WriteFaults};
use crate::{StoreResult, read_set};

/// What is told which bytes of a log are on disk. Both calls come under the file's own locks, so neither may wait
/// for one of them.
pub(crate) trait SyncListener: Send + Sync {
  /// A sync covered the first `synced` bytes of the log at `path`, whose mark at that length is `mark`, and an owed
  /// line among them.
  fn log_synced(self: Arc<Self>, path: &Path, synced: u64, mark: FileMark);

  /// The log at `path` was rewritten under its appends' exclusion and stands synced.
  fn log_rewritten(self: Arc<Self>, path: &Path);
}

/// The fsync outcome one drain shares with every ticket it covers.
type SyncOutcome = Result<(), Arc<io::Error>>;

/// One file's deferred appends, in write order.
struct FileSync {
  path: PathBuf,
  /// Held over each write and its registration, and over a rollback, so a rollback never cuts a line that is not yet
  /// registered and never splits one.
  write: StdMutex<()>,
  state: StdMutex<FileSyncState>,
  failures: Arc<AtomicU64>,
  state_live: Option<Arc<StateLive>>,
  /// Takes the settle step of each sync that covered an owed line.
  owed: Option<Arc<dyn SyncListener>>,
  #[cfg(any(test, feature = "write-faults"))]
  faults: Option<Arc<WriteFaults>>,
  #[cfg(test)]
  flush_hook: StdMutex<Option<Box<dyn FnOnce() + Send>>>,
}

#[derive(Default)]
struct FileSyncState {
  /// The waits that the next fsync answers.
  pending: Vec<Sender<SyncOutcome>>,
  /// A line that the database owes is among those the next fsync covers.
  pending_owed: bool,
  /// A line that the database does not owe is among those the next fsync covers.
  pending_unowed: bool,
  /// The same for the fsync under way.
  running_unowed: bool,
  /// The waits that the fsync under way answers. It covers every line that was registered when it began.
  running: Vec<Sender<SyncOutcome>>,
  /// A drain thread is running and will answer `pending`.
  draining: bool,
  /// The file's length up to which every line is on disk, while `draining`.
  durable_len: u64,
  /// The times the file was replaced. A sync that began before a replacement measured the old file.
  rewrites: u64,
}

/// The store's registry of files with deferred appends.
#[derive(Default)]
pub(crate) struct AppendSyncs {
  files: StdMutex<HashMap<PathBuf, Arc<FileSync>>>,
  failures: Arc<AtomicU64>,
  pub(crate) commits: Arc<Commits>,
  /// Told of each rollback, since a state row may hold what the rollback cut. `None` only in this module's tests.
  state_live: Option<Arc<StateLive>>,
  owed: Option<Arc<dyn SyncListener>>,
  #[cfg(any(test, feature = "write-faults"))]
  faults: StdMutex<Option<Arc<WriteFaults>>>,
}

/// The durability wait of one appended line, or of every line pending when a barrier was taken.
pub(crate) struct SyncTicket {
  receiver: Receiver<SyncOutcome>,
  /// Set when the database owes the ticket's line, so its answer waits for the commit in this ticket's place: the
  /// refusals there were before the line's job was queued.
  owed: Option<usize>,
}

impl AppendSyncs {
  pub(crate) fn new(state_live: Arc<StateLive>, owed: Arc<dyn SyncListener>) -> Self {
    Self { state_live: Some(state_live), owed: Some(owed), ..Self::default() }
  }

  /// Run `write`, which appends one line to `path` without syncing it, and return its byte count with the ticket of
  /// the line's durability. `owed` says the database holds the line until that sync.
  pub(crate) fn append(
    &self,
    path: &Path,
    owed: bool,
    write: impl FnOnce() -> StoreResult<usize>,
  ) -> StoreResult<(usize, SyncTicket)> {
    let file = {
      let mut files = lock(&self.files, "append sync registry");
      Arc::clone(files.entry(path.to_path_buf()).or_insert_with(|| {
        Arc::new(FileSync {
          path: path.to_path_buf(),
          write: StdMutex::new(()),
          state: StdMutex::new(FileSyncState::default()),
          failures: Arc::clone(&self.failures),
          state_live: self.state_live.clone(),
          owed: self.owed.clone(),
          #[cfg(any(test, feature = "write-faults"))]
          faults: lock(&self.faults, "append sync faults").clone(),
          #[cfg(test)]
          flush_hook: StdMutex::new(None),
        })
      }))
    };
    let _write = lock(&file.write, "append sync write");
    let before = file_len(path);
    let bytes = write()?;
    let (sender, receiver) = channel();
    let spawn = {
      let mut state = lock(&file.state, "append sync state");
      state.pending.push(sender);
      state.pending_owed |= owed;
      state.pending_unowed |= !owed;
      if state.draining {
        false
      } else {
        // An idle file has no unconfirmed line before this one.
        state.draining = true;
        state.durable_len = before;
        true
      }
    };
    // A rollback takes the write lock itself.
    drop(_write);
    if spawn {
      let drain = Arc::clone(&file);
      if let Err(error) =
        Builder::new().name("append-sync".to_string()).spawn(move || drain.drain())
      {
        file.roll_back(&io::Error::new(error.kind(), format!("no append sync thread: {error}")));
      }
    }
    let owed = owed.then(|| self.commits.refusals());
    Ok((bytes, SyncTicket { receiver, owed }))
  }

  /// Tickets that resolve once every line appended before this call that the database does not owe is on disk, or
  /// inside `Store::narrowed` every such line of the logs that the task touched. While the files decide that is every
  /// line. It waits out the write under way on each of those files, so a caller
  /// frees the control lock first.
  pub(crate) fn barrier(&self) -> Vec<SyncTicket> {
    // The registry lock is dropped first: a file's ticket waits out an append that is writing it.
    let files = {
      let files = lock(&self.files, "append sync registry");
      match read_set::touched() {
        Some(only) => only.iter().filter_map(|path| files.get(path).cloned()).collect::<Vec<_>>(),
        None => files.values().cloned().collect(),
      }
    };
    files.iter().filter_map(|file| file_barrier(file, false)).collect()
  }

  /// The ticket that resolves once every line appended to `path` so far has a sync result, or none when the file
  /// has no deferred appends pending. A caller that replaces the file waits on it first, so no rollback of the old
  /// content can land on the new file.
  pub(crate) fn pending_for(&self, path: &Path) -> Option<SyncTicket> {
    let file = lock(&self.files, "append sync registry").get(path).cloned()?;
    file_barrier(&file, true)
  }

  /// `path`'s file was replaced under its appends' exclusion: the new file's `len` bytes are the durable baseline a
  /// later rollback keeps. Without this a rollback would truncate the rewritten file to the old file's length.
  pub(crate) fn note_rewritten(&self, path: &Path, len: u64) {
    let file = lock(&self.files, "append sync registry").get(path).cloned();
    if let Some(file) = file {
      let mut state = lock(&file.state, "append sync state");
      state.durable_len = len;
      state.rewrites += 1;
    }
    if let Some(owed) = &self.owed {
      Arc::clone(owed).log_rewritten(path);
    }
  }

  pub(crate) fn since(&self) -> Since {
    Since { rollbacks: self.failures(), refused: self.commits.refusals() }
  }

  /// The one decision of what an answer waits for: the fsyncs of `tickets`, and with `jobs` the commit of every job
  /// queued by now, which fails on a refusal after that count. A release and a dropped guard pass the barrier and their
  /// holder's [`Since`]; an append passes its own ticket, whose line rests on the commit instead when it is owed.
  ///
  /// While the files decide, a success rests on the fsyncs. While the database decides, it rests on the commits, and on
  /// an fsync only for chat content, which has no job. The commit wait covers the whole queue, also for a holder inside
  /// `Store::narrowed`, whose file barrier is limited to the logs it touched. It blocks: async callers run it inside
  /// `off_worker`.
  #[track_caller]
  pub(crate) fn wait_answer(
    &self,
    tickets: &[SyncTicket],
    jobs: Option<usize>,
  ) -> Result<(), String> {
    let mut failure = None;
    let mut since = jobs;
    for ticket in tickets {
      if let Some(owed) = ticket.owed {
        since = Some(since.map_or(owed, |since| since.min(owed)));
      } else if let Err(error) = ticket.wait() {
        failure.get_or_insert(error.to_string());
      }
    }
    if let Some(since) = since
      && let Err(error) = self.commits.wait(since)
    {
      failure.get_or_insert(error);
    }
    failure.map_or(Ok(()), Err)
  }

  /// Fail when a line that an operation begun at `since` may have read is gone, from a rollback or a refused job.
  pub(crate) fn check_lost(&self, since: Since) -> Result<(), String> {
    if self.failures() != since.rollbacks {
      return Err("an append sync failed during the operation".to_string());
    }
    if self.commits.refusals() != since.refused {
      return Err("the state database refused a write during the operation".to_string());
    }
    Ok(())
  }

  /// Run `hook` on the drain thread just before the next fsync of `path`, which has to have appended once.
  #[cfg(test)]
  fn before_next_flush(&self, path: &Path, hook: impl FnOnce() + Send + 'static) {
    let file = Arc::clone(&lock(&self.files, "append sync registry")[path]);
    *lock(&file.flush_hook, "append sync flush hook") = Some(Box::new(hook));
  }

  /// Wait until every line appended to `path` so far has a sync result. A failed sync's rollback has already run
  /// when the wait returns, so the caller reads the file's durable content either way; its error is not reported
  /// here because the rollback, not this wait, owns it.
  pub(crate) fn settle(&self, path: &Path) {
    let Some(ticket) = self.pending_for(path) else { return };
    let _ = off_worker(|| ticket.wait());
  }

  /// The waits for the sync of `path` under way and for the ones after it.
  #[cfg(any(test, feature = "write-faults"))]
  pub(crate) fn queued(&self, path: &Path) -> usize {
    let file = lock(&self.files, "append sync registry").get(path).cloned();
    file.map_or(0, |file| {
      let state = lock(&file.state, "append sync state");
      state.pending.len() + state.running.len()
    })
  }

  /// The length of `path` up to which every line is on disk.
  #[cfg(any(test, feature = "test-hooks"))]
  pub(crate) fn synced_len(&self, path: &Path) -> u64 {
    let file = lock(&self.files, "append sync registry").get(path).cloned();
    let draining = file.and_then(|file| {
      let state = lock(&file.state, "append sync state");
      state.draining.then_some(state.durable_len)
    });
    draining.unwrap_or_else(|| file_len(path))
  }

  /// Wait until every line appended so far has a sync result, as [`AppendSyncs::settle`] does for one path but for
  /// every file. A file whose sync a test gate holds is skipped: its settle step cannot exist yet, and the test
  /// that holds the gate owns that wait. For the test drain.
  #[cfg(any(test, feature = "test-hooks"))]
  pub(crate) fn settle_pending(&self) {
    let files: Vec<Arc<FileSync>> =
      lock(&self.files, "append sync registry").values().cloned().collect();
    for file in files {
      if file.gate_held() {
        continue;
      }
      if let Some(ticket) = file_barrier(&file, true) {
        let _ = off_worker(|| ticket.wait());
      }
    }
  }

  /// The number of rollbacks a failed fsync has caused.
  pub(crate) fn failures(&self) -> u64 {
    self.failures.load(Ordering::Acquire)
  }

  /// The count behind [`AppendSyncs::failures`], for a reader that runs off the store.
  pub(crate) fn failure_counter(&self) -> Arc<AtomicU64> {
    Arc::clone(&self.failures)
  }

  /// Share the store's write-fault registry so an injected sync fault reaches the drain threads.
  #[cfg(any(test, feature = "write-faults"))]
  pub(crate) fn set_faults(&self, faults: Arc<WriteFaults>) {
    *lock(&self.faults, "append sync faults") = Some(faults);
  }
}

fn file_len(path: &Path) -> u64 {
  std::fs::metadata(path).map_or(0, |metadata| metadata.len())
}

/// A ticket for `file`'s unconfirmed lines that the database does not owe, or with `all` for every unconfirmed line,
/// when it has any: the fsync under way answers it when no such line was appended since that fsync began, else the next
/// one does.
fn file_barrier(file: &Arc<FileSync>, all: bool) -> Option<SyncTicket> {
  // Every written line is registered once this lock is free.
  let _write = lock(&file.write, "append sync write");
  let mut state = lock(&file.state, "append sync state");
  let (sender, receiver) = channel();
  if !state.pending.is_empty() && (all || state.pending_unowed) {
    state.pending.push(sender);
  } else if !state.running.is_empty() && (all || state.running_unowed) {
    state.running.push(sender);
  } else {
    return None;
  }
  Some(SyncTicket { receiver, owed: None })
}

impl FileSync {
  /// Whether a test gate holds this file's syncs closed.
  #[cfg(all(any(test, feature = "test-hooks"), any(test, feature = "write-faults")))]
  fn gate_held(&self) -> bool {
    self.faults.as_ref().is_some_and(|faults| faults.sync_gate_holds(&self.path))
  }

  #[cfg(all(any(test, feature = "test-hooks"), not(any(test, feature = "write-faults"))))]
  fn gate_held(&self) -> bool {
    false
  }

  /// One fsync of the file. It covers every line written before it, in or out of this registry.
  fn flush(&self) -> io::Result<()> {
    #[cfg(test)]
    {
      let hook = lock(&self.flush_hook, "append sync flush hook").take();
      if let Some(hook) = hook {
        hook();
      }
    }
    #[cfg(any(test, feature = "write-faults"))]
    if let Some(faults) = &self.faults {
      faults.pass_sync_gate(&self.path);
      if let Some(errno) = faults.decide(&Write::Sync { path: &self.path }) {
        return Err(io::Error::from_raw_os_error(errno));
      }
    }
    fsutil::sync_data(&self.path)
  }

  /// The drain thread: fsync and answer each batch until none is pending, then exit. It runs on its own thread so the
  /// wait works on every runtime, a single-threaded one and a synchronous `Drop` included.
  fn drain(&self) {
    loop {
      let (len, rewrites, mark) = {
        let _write = lock(&self.write, "append sync write");
        let mut state = lock(&self.state, "append sync state");
        if state.pending.is_empty() {
          state.draining = false;
          return;
        }
        state.running = std::mem::take(&mut state.pending);
        state.running_unowed = std::mem::take(&mut state.pending_unowed);
        // The mark is read here, where no append is writing, so its size and time are those of the synced length.
        let mark = std::mem::take(&mut state.pending_owed)
          .then(|| FileMark::of(&self.path).ok().flatten())
          .flatten();
        (mark.map_or_else(|| file_len(&self.path), |mark| mark.size), state.rewrites, mark)
      };
      let started = Instant::now();
      let flushed = self.flush();
      // `slow_state_commit` is the database's line of the same form, so the two can be counted against each other.
      let elapsed = started.elapsed();
      if elapsed >= Duration::from_secs(1) {
        tracing::warn!(
          target: STORE_LOG_TARGET,
          elapsed_ms = elapsed.as_millis(),
          path = %self.path.display(),
          "slow_chat_log_sync"
        );
      }
      match flushed {
        Ok(()) => {
          let mut state = lock(&self.state, "append sync state");
          if state.rewrites == rewrites {
            state.durable_len = len;
            if let (Some(owed), Some(mark)) = (&self.owed, mark) {
              Arc::clone(owed).log_synced(&self.path, len, mark);
            }
          }
          let batch = std::mem::take(&mut state.running);
          drop(state);
          for sender in batch {
            let _ = sender.send(Ok(()));
          }
        }
        Err(error) => {
          self.roll_back(&error);
          return;
        }
      }
    }
  }

  /// Truncate the file to its last durable length and fail every unanswered ticket. Each of their lines is past that
  /// length.
  fn roll_back(&self, error: &io::Error) {
    let _write = lock(&self.write, "append sync write");
    let mut state = lock(&self.state, "append sync state");
    let durable_len = state.durable_len;
    let message = match fsutil::truncate_locked(&self.path, durable_len) {
      Ok(()) => format!("append sync failed; file rolled back to its {durable_len} bytes: {error}"),
      Err(truncate) => format!(
        "append sync failed ({error}) and rollback to {durable_len} bytes also failed ({truncate})"
      ),
    };
    tracing::error!(target: STORE_LOG_TARGET, path = %self.path.display(), "{message}");
    let outcome = Err(Arc::new(io::Error::new(error.kind(), message)));
    // Counted before any answer, so a woken waiter already sees the rollback.
    self.failures.fetch_add(1, Ordering::Release);
    let mut batch = std::mem::take(&mut state.running);
    batch.append(&mut state.pending);
    state.pending_unowed = false;
    if let Some(live) = &self.state_live {
      live.note_rolled_back(&self.path);
    }
    state.draining = false;
    for sender in batch {
      let _ = sender.send(outcome.clone());
    }
  }
}

impl SyncTicket {
  /// Wait until an fsync covering this ticket completes. Blocks the calling thread; async callers run it inside
  /// `off_worker`.
  #[track_caller]
  pub(crate) fn wait(&self) -> io::Result<()> {
    check_disk_wait();
    match self.receiver.recv() {
      Ok(Ok(())) => Ok(()),
      Ok(Err(error)) => Err(io::Error::new(error.kind(), error.to_string())),
      Err(_) => Err(io::Error::other("the append sync drain ended without an answer")),
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::Store;
  use crate::store::test_support::make_test_store;
  use crate::write_fault_types::{Hit, SyncGate, Target};
  use crate::write_faults::{hold_append_syncs, inject_append_sync_fault, queued_sync_waits};
  use nix::errno::Errno;
  use serde_json::json;
  use std::sync::Arc as StdArc;

  fn os_error_text(errno: i32) -> String {
    io::Error::from_raw_os_error(errno).to_string()
  }

  #[tokio::test]
  async fn sync_fault_fails_the_waiter_and_the_next_append_writes_through() {
    let (_home, store) = make_test_store();
    let path = store.chat_events_path("worker");
    let errno = Errno::ENOSPC as i32;
    let fault = inject_append_sync_fault(&store, &path, 1, errno);
    let error =
      store.append_chat_event("worker", json!({"type": "user", "n": 1})).await.unwrap_err();
    assert!(error.to_string().contains(&os_error_text(errno)), "{error}");

    // The failed line is gone from the log and from the cache: no later writer reads it.
    assert!(store.load_chat_events_sync("worker").unwrap().is_empty());
    store.append_chat_event("worker", json!({"type": "user", "n": 2})).await.unwrap();
    let events = store.load_chat_events_sync("worker").unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].get("n").and_then(|v| v.as_u64()), Some(2));
    assert_eq!(fault.hits()[0], Hit::Failed);
    assert!(fault.hits()[1..].iter().all(|hit| *hit == Hit::Written));
  }

  #[tokio::test]
  async fn guarded_appends_share_one_release_and_stay_durable() {
    let (_home, store) = make_test_store();
    let guard = store.control_lock().await;
    store.append_chat_event_locked(&guard, "worker", json!({"type": "user", "n": 1})).unwrap();
    store.append_chat_event_locked(&guard, "worker", json!({"type": "user", "n": 2})).unwrap();
    guard.release().await.unwrap();
    let events = store.load_chat_events_sync("worker").unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].get("n").and_then(|v| v.as_u64()), Some(1));
    assert_eq!(events[1].get("n").and_then(|v| v.as_u64()), Some(2));
  }

  #[tokio::test]
  async fn release_reports_a_sync_failure_to_the_caller() {
    let (_home, store) = make_test_store();
    let path = store.chat_events_path("worker");
    let errno = Errno::EIO as i32;
    let _fault = inject_append_sync_fault(&store, &path, 1, errno);
    let guard = store.control_lock().await;
    store.append_chat_event_locked(&guard, "worker", json!({"type": "user"})).unwrap();
    let error = guard.release().await.unwrap_err();
    // The drain may answer before the release, so the error names the sync and not always the errno.
    assert!(error.to_string().contains("append sync"), "{error}");
  }

  #[tokio::test]
  async fn a_holder_that_wrote_nothing_learns_of_another_writers_rollback() {
    let (_home, store) = make_test_store();
    let store = StdArc::new(store);
    let path = store.chat_events_path("worker");
    let errno = Errno::EIO as i32;
    let _fault = inject_append_sync_fault(&store, &path, 1, errno);
    let guard = store.control_lock().await;
    let writer = store.clone();
    tokio::spawn(async move { writer.append_chat_event("worker", json!({"type": "user"})).await })
      .await
      .unwrap()
      .unwrap_err();
    assert!(guard.release().await.is_err());
  }

  /// The sync of an earlier holder's line fails after the later holder, which read the line, has freed the lock.
  #[tokio::test(flavor = "multi_thread")]
  async fn a_holder_fails_when_a_line_it_read_is_rolled_back_after_its_unlock() {
    let (_home, store) = make_test_store();
    let store = StdArc::new(store);
    let path = store.chat_events_path("worker");
    let hold = hold_append_syncs(&store, &path);
    let _fault = inject_append_sync_fault(&store, &path, 1, Errno::EIO as i32);
    let earlier = store.control_lock().await;
    store.append_chat_event_locked(&earlier, "worker", json!({"type": "user"})).unwrap();
    let earlier = tokio::spawn(earlier.release());
    while !hold.reached() {
      tokio::task::yield_now().await;
    }
    let later = store.control_lock().await;
    assert_eq!(store.load_chat_events_sync("worker").unwrap().len(), 1);
    let waits = queued_sync_waits(&store, &path);
    let later = tokio::spawn(later.release());
    while queued_sync_waits(&store, &path) == waits {
      tokio::task::yield_now().await;
    }
    // Both holders have freed the lock. A dropped guard waits for the held sync too, so the gate opens first.
    let third = store.control_lock().await;
    drop(hold);
    drop(third);
    assert!(later.await.unwrap().is_err());
    assert!(earlier.await.unwrap().is_err());
  }

  /// A narrowed holder fails on the log it wrote or only read, while the fsync of that log fails under it.
  #[tokio::test(flavor = "multi_thread")]
  async fn a_narrowed_holder_fails_with_the_fsync_of_a_log_it_wrote_or_read() {
    for writes in [true, false] {
      let (_home, store) = make_test_store();
      let store = StdArc::new(store);
      let path = store.chat_events_path("worker");
      let hold = hold_append_syncs(&store, &path);
      let _fault = inject_append_sync_fault(&store, &path, 1, Errno::EIO as i32);
      let writer = tokio::spawn({
        let store = StdArc::clone(&store);
        async move { store.append_chat_event("worker", json!({"type": "user"})).await }
      });
      while !hold.reached() {
        tokio::task::yield_now().await;
      }
      let waits = queued_sync_waits(&store, &path);
      let holder = tokio::spawn(store.narrowed({
        let store = StdArc::clone(&store);
        async move {
          let guard = store.control_lock().await;
          if writes {
            store.append_chat_event_locked(&guard, "worker", json!({"type": "user"})).unwrap();
          } else {
            assert_eq!(store.load_chat_events_sync("worker").unwrap().len(), 1);
          }
          guard.release().await
        }
      }));
      while queued_sync_waits(&store, &path) == waits {
        tokio::task::yield_now().await;
      }
      assert!(!holder.is_finished(), "writes: {writes}");
      drop(hold);
      assert!(holder.await.unwrap().is_err(), "writes: {writes}");
      writer.await.unwrap().unwrap_err();
    }
  }

  #[test]
  fn a_ticket_taken_while_a_covering_fsync_runs_is_answered_by_it() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("log");
    let syncs = AppendSyncs::default();
    let faults = StdArc::new(WriteFaults::default());
    syncs.set_faults(StdArc::clone(&faults));
    // It fails nothing and records each fsync of the file.
    let fsyncs = faults.install(Target::Sync { path: path.clone() }, 0, 0);
    let gate = StdArc::<SyncGate>::default();
    faults.gate_syncs(&path, StdArc::clone(&gate));
    let write = || Ok(fsutil::append_line_unsynced(&path, b"line\n", 0o666).unwrap());
    let appended = syncs.append(&path, false, write).unwrap().1;
    while !gate.reached() {
      std::thread::yield_now();
    }
    let barrier = syncs.barrier();
    gate.open();
    appended.wait().unwrap();
    barrier.iter().for_each(|ticket| ticket.wait().unwrap());
    assert_eq!((barrier.len(), fsyncs.hits().len()), (1, 1));
  }

  /// A sync still running when the file is replaced measured the old file: it must not restore that length over the
  /// replacement's baseline, or a later rollback would keep lines no sync confirmed.
  #[test]
  fn a_sync_that_outlives_a_rewrite_keeps_the_new_baseline() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("log");
    let syncs = AppendSyncs::default();
    let faults = StdArc::new(WriteFaults::default());
    syncs.set_faults(StdArc::clone(&faults));
    let append = |line: &[u8]| {
      let write = || Ok(fsutil::append_line_unsynced(&path, line, 0o666).unwrap());
      syncs.append(&path, false, write).unwrap().1
    };
    let (entered_tx, entered_rx) = channel();
    let (resume_tx, resume_rx) = channel::<()>();
    // The first append registers the file for the hook.
    append(b"an old line that the rewrite drops\n").wait().unwrap();
    syncs.before_next_flush(&path, move || {
      entered_tx.send(()).unwrap();
      resume_rx.recv().unwrap();
    });
    let slow = append(b"also dropped by the rewrite\n");
    entered_rx.recv().unwrap();
    std::fs::write(&path, b"kept\n").unwrap();
    syncs.note_rewritten(&path, 5);
    let unconfirmed = append(b"unconfirmed\n");
    // The slow sync succeeds; the one after it, which covers the unconfirmed line, fails.
    let target = Target::Sync { path: path.clone() };
    syncs.before_next_flush(&path, move || {
      std::mem::forget(faults.install(target, 1, Errno::EIO as i32));
    });
    resume_tx.send(()).unwrap();
    assert!(slow.wait().is_ok());
    assert!(unconfirmed.wait().is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"kept\n");
  }

  /// A reader that arrives while another is still dropping the caches must not read the rolled-back line.
  #[tokio::test]
  async fn a_second_reader_never_sees_a_rolled_back_line() {
    let (_home, store) = make_test_store();
    let store = StdArc::new(store);
    let held = (0..8).map(|n| format!("held-{n}")).collect::<Vec<_>>();
    for id in &held {
      store.load_chat_events_sync(id).unwrap();
    }
    store.append_chat_event("worker", json!({"type": "user", "n": 1})).await.unwrap();
    assert_eq!(store.load_chat_events_sync("worker").unwrap().len(), 1);
    let path = store.chat_events_path("worker");
    let _fault = inject_append_sync_fault(&store, &path, 1, Errno::EIO as i32);
    store.append_chat_event("worker", json!({"type": "user", "n": 2})).await.unwrap_err();

    // The first reader blocks part-way through the drop, on a cache lock the test holds.
    let entries = {
      let cache = lock(&store.events_cache, "event cache mutex");
      held.iter().map(|id| StdArc::clone(&cache[id])).collect::<Vec<_>>()
    };
    let guards = entries.iter().map(|entry| lock(entry, "held cache")).collect::<Vec<_>>();
    let read = |store: StdArc<Store>| {
      std::thread::spawn(move || store.load_chat_events_sync("worker").unwrap().len())
    };
    let first = read(StdArc::clone(&store));
    // The first reader holds the applied-failures mutex for its whole cache drop, and the held entry
    // guards keep it inside the drop; once it holds the mutex, the second reader parks on it.
    while store.sync_failures_applied.try_lock().is_ok() {
      std::thread::yield_now();
    }
    let second = read(StdArc::clone(&store));
    drop(guards);
    assert_eq!((first.join().unwrap(), second.join().unwrap()), (1, 1));
  }

  #[tokio::test]
  async fn concurrent_writers_keep_every_acknowledged_line_in_order() {
    let (_home, store) = make_test_store();
    let store = StdArc::new(store);
    let mut handles = Vec::new();
    for writer in 0..4 {
      let store = StdArc::clone(&store);
      handles.push(tokio::spawn(async move {
        for seq in 0..25 {
          store
            .append_chat_event("worker", json!({"type": "user", "writer": writer, "seq": seq}))
            .await
            .unwrap();
        }
      }));
    }
    for handle in handles {
      handle.await.unwrap();
    }
    let events = store.load_chat_events_sync("worker").unwrap();
    assert_eq!(events.len(), 100);
    let mut next = [0u64; 4];
    for event in &events {
      let writer = event.get("writer").and_then(|v| v.as_u64()).unwrap() as usize;
      let seq = event.get("seq").and_then(|v| v.as_u64()).unwrap();
      assert_eq!(seq, next[writer]);
      next[writer] += 1;
    }
    assert_eq!(next, [25; 4]);
  }
}

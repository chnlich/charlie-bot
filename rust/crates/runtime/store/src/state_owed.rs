//! What the state database holds while the database decides (`user_version` 2): every fact line and document that the
//! disk may still lose, until its file is synced. This module owns the switch, the owed line's format, the settle
//! steps that the syncs hand in, and the guard on the background writes. The switch is off in every production
//! build; only a test build can turn it on ([`Store::enable_database_authority`]).
//!
//! A settle step is gathered for up to [`GATHER`], then all that wait go to the database writer as one job. The job
//! of a log is queued only after its session's event-cache lock was free once, so the lines job of every line below
//! the synced length is ahead of it in the queue. The step of a document is queued only while no write of it stands
//! between its file and its job, so the job of every write whose file the sync read is ahead of it too.

use std::collections::BTreeMap;
use std::fs::{File, Metadata};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex as StdMutex};
use std::thread::{Builder, JoinHandle};
use std::time::Duration;

use charliebot_core::fsutil::SyncObserver;
use charliebot_state_db::{FileMark, OWED_ONLY_KIND, SessionRow, StateDb, Tx};

use crate::append_sync::SyncListener;
use crate::lock::lock;
use crate::message_sig::{mark_part, message_sig_text, parse_message_sig, run_mark_part};
use crate::state_notes::StateLive;

/// How long the settle steps collect before they go to the writer.
const GATHER: Duration = Duration::from_secs(1);

/// Waits until the lock that orders a session's appends is free once.
pub(crate) type AppendOrder = Arc<dyn Fn() + Send + Sync>;

/// One fact line as its owed entry holds it: the id, and the line's byte offset in the log before the line.
pub(crate) struct OwedLine {
  pub(crate) id: String,
  entry: String,
}

impl OwedLine {
  /// The owed entry of `line`, the bytes an append wrote without its newline, at byte `offset`.
  pub(crate) fn new(id: String, offset: u64, line: &str) -> Self {
    Self { id, entry: format!("{offset} {line}") }
  }

  pub(crate) fn entry(&self) -> &str {
    &self.entry
  }
}

/// The entries of `text` that a sync of the log's first `synced` bytes does not cover.
fn unsynced_entries(text: &str, synced: u64) -> String {
  let beyond = |entry: &&str| {
    entry.split_once(' ').is_none_or(|(offset, line)| {
      offset.parse::<u64>().map_or(true, |offset| offset + line.len() as u64 + 1 > synced)
    })
  };
  text.split('\n').filter(beyond).collect::<Vec<_>>().join("\n")
}

/// Which document a sync reported.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum DocKey {
  Meta(String),
  Run(String, String),
}

/// One log's settle step.
#[derive(Clone, Copy)]
struct LogStep {
  /// The bytes of the log that are synced.
  synced: u64,
  /// The log's mark at that length.
  mark: FileMark,
  /// Set when the step was made, and kept by later syncs: a rewrite of the log drops the step, so a step read
  /// before the rewrite never stands for one made after it.
  epoch: u64,
  /// The step already went back once, for a session with no row.
  retried: bool,
}

#[derive(Default)]
struct Pending {
  logs: BTreeMap<String, (LogStep, PathBuf)>,
  docs: BTreeMap<DocKey, (String, FileMark)>,
  /// How many writes of each document have yet to queue their job.
  writing: BTreeMap<DocKey, usize>,
  orders: BTreeMap<String, AppendOrder>,
  epoch: u64,
  thread: Option<JoinHandle<()>>,
  stopping: bool,
}

/// Held by a document write from before it hands its file to the background sync until its job is queued.
pub(crate) struct DocWriting {
  owed: Arc<Owed>,
  key: DocKey,
}

impl Drop for DocWriting {
  fn drop(&mut self) {
    let mut pending = lock(&self.owed.pending, "owed steps");
    if let Some(writes) = pending.writing.get_mut(&self.key) {
      *writes -= 1;
      if *writes == 0 {
        pending.writing.remove(&self.key);
      }
    }
  }
}

/// The switch and the settle steps that wait.
pub(crate) struct Owed {
  enabled: AtomicBool,
  pending: StdMutex<Pending>,
  wake: Condvar,
  /// Held over a whole flush, so a caller that flushes returns after every earlier step is queued.
  flushing: StdMutex<()>,
  queue: Arc<StdMutex<Option<Arc<StateDb>>>>,
  state_live: Arc<StateLive>,
}

impl Owed {
  pub(crate) fn new(
    queue: Arc<StdMutex<Option<Arc<StateDb>>>>,
    state_live: Arc<StateLive>,
  ) -> Arc<Self> {
    Arc::new(Self {
      enabled: AtomicBool::new(false),
      pending: StdMutex::default(),
      wake: Condvar::new(),
      flushing: StdMutex::new(()),
      queue,
      state_live,
    })
  }

  /// Whether the database decides.
  pub(crate) fn enabled(&self) -> bool {
    self.enabled.load(Ordering::Acquire)
  }

  #[cfg(any(test, feature = "write-faults"))]
  pub(crate) fn enable(&self) {
    self.enabled.store(true, Ordering::Release);
  }

  /// Keep the lock that orders the appends of session `id`, for the settle step of its log.
  pub(crate) fn note_order(&self, id: &str, order: AppendOrder) {
    lock(&self.pending, "owed steps").orders.insert(id.to_string(), order);
  }

  fn add_log(self: &Arc<Self>, id: String, path: PathBuf, step: LogStep) {
    let mut pending = lock(&self.pending, "owed steps");
    pending.epoch += 1;
    let step = LogStep { epoch: pending.epoch, ..step };
    pending
      .logs
      .entry(id)
      .and_modify(|(held, _)| *held = LogStep { epoch: held.epoch, ..step })
      .or_insert((step, path));
    self.start(pending);
  }

  /// Keep the settle step of `key` waiting while the returned value lives; `None` with the switch off.
  pub(crate) fn writing(self: &Arc<Self>, key: &DocKey) -> Option<DocWriting> {
    if !self.enabled() {
      return None;
    }
    *lock(&self.pending, "owed steps").writing.entry(key.clone()).or_default() += 1;
    Some(DocWriting { owed: Arc::clone(self), key: key.clone() })
  }

  /// The observer a document write hands to the background sync.
  pub(crate) fn doc_observer(self: &Arc<Self>, key: DocKey) -> Option<SyncObserver> {
    if !self.enabled() {
      return None;
    }
    let owed = Arc::clone(self);
    Some(Arc::new(move |path: &Path, file: &File, metadata: &Metadata| {
      let mut file = file;
      let mut text = String::new();
      let read = file.read_to_string(&mut text);
      match (read, FileMark::from_metadata(metadata)) {
        (Ok(_), Ok(mark)) => {
          let mut pending = lock(&owed.pending, "owed steps");
          pending.docs.insert(key.clone(), (text, mark));
          owed.start(pending);
        }
        // The mark stays due.
        (read, mark) => tracing::warn!(
          path = %path.display(),
          read = ?read.err(),
          mark = ?mark.err(),
          "owed_document_unread"
        ),
      }
    }))
  }

  /// Wake the settle thread, starting it for the first step.
  fn start(self: &Arc<Self>, mut pending: std::sync::MutexGuard<'_, Pending>) {
    if pending.thread.is_none() && !pending.stopping {
      let owed = Arc::clone(self);
      match Builder::new().name("state-settle".to_string()).spawn(move || owed.run()) {
        Ok(thread) => pending.thread = Some(thread),
        // The steps wait for the stop's flush, and their rows stay owed until then.
        Err(error) => {
          self.state_live.faults.fault(format!("the settle thread could not start: {error}"))
        }
      }
    }
    self.wake.notify_all();
  }

  fn run(self: Arc<Self>) {
    loop {
      {
        let pending = lock(&self.pending, "owed steps");
        let pending = self
          .wake
          .wait_while(pending, |pending| {
            !pending.stopping && pending.logs.is_empty() && pending.docs.is_empty()
          })
          .unwrap_or_else(std::sync::PoisonError::into_inner);
        if pending.stopping {
          return;
        }
        let _gathered = self
          .wake
          .wait_timeout_while(pending, GATHER, |pending| !pending.stopping)
          .unwrap_or_else(std::sync::PoisonError::into_inner);
      }
      self.flush();
    }
  }

  /// Queue every step that waits, as one job.
  pub(crate) fn flush(self: &Arc<Self>) {
    let _flushing = lock(&self.flushing, "owed flush");
    let held: Vec<(String, LogStep, PathBuf, Option<AppendOrder>)> = {
      let pending = lock(&self.pending, "owed steps");
      pending
        .logs
        .iter()
        .map(|(id, (step, path))| {
          (id.clone(), *step, path.clone(), pending.orders.get(id).cloned())
        })
        .collect()
    };
    // An append holds its session's lock from its write until its lines job is queued.
    for order in held.iter().filter_map(|(_, _, _, order)| order.as_ref()) {
      order();
    }
    let mut pending = lock(&self.pending, "owed steps");
    let mut logs = Vec::new();
    for (id, step, path, _) in held {
      let Some((now, _)) = pending.logs.get(&id) else { continue };
      if now.epoch != step.epoch {
        continue;
      }
      // A later sync's step waits for the next flush.
      if now.synced == step.synced && now.mark == step.mark {
        pending.logs.remove(&id);
      }
      logs.push((id, step, path));
    }
    let Pending { docs, writing, .. } = &mut *pending;
    // The step of a document whose write has yet to queue its job waits for a later flush.
    let docs = docs.extract_if(.., |key, _| !writing.contains_key(key)).collect();
    // Queued under the steps' lock, so a rewrite's step never passes one read before it.
    self.submit(logs, docs);
  }

  fn submit(
    self: &Arc<Self>,
    logs: Vec<(String, LogStep, PathBuf)>,
    docs: BTreeMap<DocKey, (String, FileMark)>,
  ) {
    if (logs.is_empty() && docs.is_empty()) || self.state_live.db_halted() {
      return;
    }
    let Some(db) = lock(&self.queue, "state database queue").clone() else { return };
    let noted: Vec<String> = logs
      .iter()
      .map(|(id, _, _)| id.clone())
      .chain(docs.keys().map(|key| match key {
        DocKey::Meta(id) | DocKey::Run(id, _) => id.clone(),
      }))
      .collect();
    let (owed, state_live) = (Arc::clone(self), Arc::clone(&self.state_live));
    let job = move |tx: &mut Tx<'_>| {
      for (id, step, path) in logs {
        if !settle_log(tx, &id, step)?
          && !step.retried
          && session_dir_of_log(&path).is_some_and(has_metadata)
        {
          // The background pass has yet to make the session's row, which holds the log's mark. A row that it
          // cannot make leaves the entries to the step of the log's next sync.
          owed.state_live.note_session(&id);
          let synced = step.synced.min(step.mark.size);
          owed.add_log(id, path, LogStep { synced, retried: true, ..step });
        }
      }
      for (key, (text, mark)) in &docs {
        settle_doc(tx, key, text, *mark)?;
      }
      Ok(())
    };
    // A closed writer is the stop's: the rows stay owed.
    let _ = db.submit_or(job, move || {
      for id in &noted {
        state_live.note_session(id);
      }
    });
  }

  /// At an orderly stop: end the thread and queue what waits, before the handle closes.
  pub(crate) fn stop(self: &Arc<Self>) {
    let thread = {
      let mut pending = lock(&self.pending, "owed steps");
      pending.stopping = true;
      self.wake.notify_all();
      pending.thread.take()
    };
    if let Some(thread) = thread
      && thread.join().is_err()
    {
      tracing::error!("state_settle_thread_panicked");
    }
    self.flush();
  }

  /// Whether a step waits, for the test drain.
  #[cfg(any(test, feature = "test-hooks"))]
  pub(crate) fn has_steps(&self) -> bool {
    let pending = lock(&self.pending, "owed steps");
    !pending.logs.is_empty() || !pending.docs.is_empty()
  }
}

impl SyncListener for Owed {
  fn log_synced(self: Arc<Self>, path: &Path, synced: u64, mark: FileMark) {
    let Some(id) = session_of_log(path) else { return };
    let step = LogStep { synced, mark, epoch: 0, retried: false };
    self.add_log(id, path.to_path_buf(), step);
  }

  /// The offsets of the old log's entries mean nothing in the new one, and all of them were synced, so the step
  /// empties every one. It is queued here, ahead of the lines job of any later append.
  fn log_rewritten(self: Arc<Self>, path: &Path) {
    if !self.enabled() {
      return;
    }
    let (Some(id), Ok(Some(mark))) = (session_of_log(path), FileMark::of(path)) else { return };
    let mut pending = lock(&self.pending, "owed steps");
    pending.logs.remove(&id);
    let step = LogStep { synced: u64::MAX, mark, epoch: 0, retried: false };
    self.submit(vec![(id, step, path.to_path_buf())], BTreeMap::new());
  }
}

/// `<sessions>/<id>/data/<log>` names session `id`.
fn session_dir_of_log(path: &Path) -> Option<&Path> {
  path.parent().and_then(Path::parent)
}

fn session_of_log(path: &Path) -> Option<String> {
  Some(session_dir_of_log(path)?.file_name()?.to_string_lossy().into_owned())
}

fn has_metadata(session_dir: &Path) -> bool {
  session_dir.join(charliebot_core::metadata_slot::METADATA_FILE_NAME).exists()
}

/// Exchange one mark's share of the session's `msg_sig`, which keeps a fitting signature fitting.
fn swap_mark(session: &mut SessionRow, old: u64, new: u64) {
  if let Some(mut sig) = session.msg_sig.as_deref().and_then(parse_message_sig) {
    sig.marks ^= old ^ new;
    session.msg_sig = Some(message_sig_text(&sig.position, sig.marks));
  }
}

/// Empty the owed entries that lie whole below the synced length and move the log's mark there. `false` when the
/// session has no row to hold the mark, which leaves every entry.
fn settle_log(tx: &mut Tx<'_>, id: &str, step: LogStep) -> charliebot_state_db::Result<bool> {
  let Some(mut session) = counted_read(tx.get_session(id))? else { return Ok(false) };
  for row in tx.owed_rows(id)? {
    #[cfg(test)]
    crate::state_messages::work::add(|work| work.rows_read += 1);
    let kept = unsynced_entries(&row.text, step.synced);
    if kept == row.text {
      continue;
    }
    if kept.is_empty() && row.kind == OWED_ONLY_KIND {
      counted_write(tx.delete_message(id, &row.id))?;
    } else {
      counted_write(tx.set_owed_text(id, &row.id, &kept))?;
    }
  }
  if session.log_sig != Some(step.mark) {
    let old = mark_part("log:", &session.log_sig);
    swap_mark(&mut session, old, mark_part("log:", &Some(step.mark)));
    session.log_sig = Some(step.mark);
    counted_write(tx.upsert_session(&session))?;
  }
  Ok(true)
}

/// Move the row's mark to the synced one when the synced text is the row's document and the mark is due, or older:
/// the same text written again and synced later.
fn settle_doc(
  tx: &mut Tx<'_>,
  key: &DocKey,
  text: &str,
  mark: FileMark,
) -> charliebot_state_db::Result<()> {
  let behind =
    |sig: Option<FileMark>| sig.is_some_and(|sig| sig.copy_due || sig.mtime_ns < mark.mtime_ns);
  match key {
    DocKey::Meta(id) => {
      let Some(mut session) = counted_read(tx.get_session(id))? else { return Ok(()) };
      if behind(session.meta_sig) && session.doc == text {
        let old = mark_part("meta:", &session.meta_sig);
        swap_mark(&mut session, old, mark_part("meta:", &Some(mark)));
        session.meta_sig = Some(mark);
        counted_write(tx.upsert_session(&session))?;
      }
    }
    DocKey::Run(id, run) => {
      let Some(mut row) = counted_read(tx.get_run(id, run))? else { return Ok(()) };
      if behind(row.file_sig) && row.doc == text {
        let old = run_mark_part(run, &row.file_sig);
        row.file_sig = Some(mark);
        counted_write(tx.upsert_run(&row))?;
        if let Some(mut session) = counted_read(tx.get_session(id))? {
          swap_mark(&mut session, old, run_mark_part(run, &row.file_sig));
          counted_write(tx.upsert_session(&session))?;
        }
      }
    }
  }
  Ok(())
}

/// The due mark a document's job writes: it keeps the size and time the row and the file last agreed on, both zero
/// for a file they never agreed on.
pub(crate) fn due_mark(stored: Option<FileMark>) -> FileMark {
  stored.map_or(FileMark::due(0, 0), |mark| FileMark::due(mark.size, mark.mtime_ns))
}

/// Count one stored row a job read, for the work measure; a no-op outside tests.
#[inline]
pub(crate) fn counted_read<T>(
  result: charliebot_state_db::Result<T>,
) -> charliebot_state_db::Result<T> {
  #[cfg(test)]
  crate::state_messages::work::add(|work| work.rows_read += 1);
  result
}

/// Count one row a job writes, for the work measure; a no-op outside tests.
#[inline]
pub(crate) fn counted_write<T>(
  result: charliebot_state_db::Result<T>,
) -> charliebot_state_db::Result<T> {
  #[cfg(test)]
  crate::state_messages::work::add(|work| work.rows_written += 1);
  result
}

#[cfg(test)]
#[path = "state_owed_tests.rs"]
mod tests;

//! What the live state writer ([`crate::state_live`]) holds in memory: the notes of changed sessions and runs, and
//! the fault record. It knows nothing of the store, so the modules that write files can take notes.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Condvar, Mutex as StdMutex};
use std::time::{Duration, Instant};

use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::lock::lock;

/// The fault marker's name in the home's `state` directory: its presence means the current fault was reported.
const FAULT_MARKER: &str = "state_db_fault";

/// The notes one session owes the database: its session row and run facts, and the records of the named runs.
#[derive(Default)]
pub(crate) struct SessionNote {
  pub(crate) session: bool,
  pub(crate) whole: bool,
  pub(crate) runs: BTreeSet<String>,
  /// A note that went back waits until then.
  not_before: Option<Instant>,
}

/// The operator-report side of a state-database fault: one marker file whose presence means the current fault
/// was already reported, cleared by the next successful write, and the channel the server drains into an owner
/// DM. The marker survives a restart, so one fault reports once however often the server restarts.
pub(crate) struct StateFaults {
  pub(crate) marker: PathBuf,
  reported: AtomicBool,
  reporter: StdMutex<Option<UnboundedSender<String>>>,
  receiver: StdMutex<Option<UnboundedReceiver<String>>>,
}

impl StateFaults {
  fn new(home: &Path) -> Self {
    let marker = charliebot_core::home::state_dir(home).join(FAULT_MARKER);
    let reported = marker.exists();
    let (sender, receiver) = unbounded_channel();
    Self {
      marker,
      reported: AtomicBool::new(reported),
      reporter: StdMutex::new(Some(sender)),
      receiver: StdMutex::new(Some(receiver)),
    }
  }

  /// Report `text` once per fault: suppressed while an earlier report of this fault stands uncleared, and
  /// re-armed by [`StateFaults::ok`].
  pub(crate) fn fault(&self, text: String) {
    if self.reported.swap(true, Ordering::AcqRel) {
      return;
    }
    tracing::error!(fault = %text, "state_db_fault");
    // A marker that cannot be written costs only a repeated report after a restart.
    if let Some(parent) = self.marker.parent() {
      let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(&self.marker, b"");
    if let Some(sender) = lock(&self.reporter, "state fault reporter").as_ref() {
      let _ = sender.send(text);
    }
  }

  /// A successful state-database write clears the standing fault report.
  pub(crate) fn ok(&self) {
    if self.reported.swap(false, Ordering::AcqRel) {
      let _ = fs::remove_file(&self.marker);
    }
  }

  /// The report channel's receiving end, for the server's owner-DM drain. `None` when already taken.
  pub(crate) fn take_receiver(&self) -> Option<UnboundedReceiver<String>> {
    lock(&self.receiver, "state fault receiver").take()
  }
}

/// The pending notes and whether the server is stopping.
#[derive(Default)]
struct Notes {
  pending: BTreeMap<String, SessionNote>,
  stopping: bool,
}

/// What a damaged-file rebuild set aside, kept for the report the finished import sends.
pub(crate) struct StateDbRebuild {
  /// What SQLite's open or quick_check said was wrong with the file.
  pub(crate) damaged: String,
  /// The set-aside main file: `state.sqlite3.<utc stamp>` beside the live name.
  pub(crate) aside: PathBuf,
}

/// The live writer's in-memory side: the pending notes, the database halt and the fault record. A note call is a
/// map insert under a lock the database work never holds, and a condvar wake.
pub(crate) struct StateLive {
  notes: StdMutex<Notes>,
  wake: Condvar,
  /// Closed by the thread when it ends.
  pub(crate) ended: StdMutex<Option<Receiver<()>>>,
  pub(crate) faults: Arc<StateFaults>,
  /// Set when the database file itself is found damaged: no further writes are attempted until the next start's
  /// rebuild.
  db_halted: AtomicBool,
}

impl StateLive {
  pub(crate) fn new(home: &Path) -> Self {
    Self {
      notes: StdMutex::new(Notes::default()),
      wake: Condvar::new(),
      ended: StdMutex::new(None),
      faults: Arc::new(StateFaults::new(home)),
      db_halted: AtomicBool::new(false),
    }
  }

  /// Whether a damage verdict has stopped every further write to the database file.
  pub(crate) fn db_halted(&self) -> bool {
    self.db_halted.load(Ordering::Relaxed)
  }

  /// Stop every further write to the database file until the next start's rebuild. The caller reports the fault.
  pub(crate) fn halt_db(&self) {
    self.db_halted.store(true, Ordering::Relaxed);
  }

  /// A detached write job's failure: damage halts further writes to the file; every failure is reported once.
  pub(crate) fn detached_error(&self, error: charliebot_state_db::Error) {
    if error.is_damage() {
      self.halt_db();
    }
    self.faults.fault(format!("{} write failed: {error}", charliebot_state_db::FILE_NAME));
  }

  fn note(&self, id: &str, add: impl FnOnce(&mut SessionNote)) {
    add(lock(&self.notes, "state live notes").pending.entry(id.to_string()).or_default());
    self.wake.notify_one();
  }

  /// Note that session `id`'s metadata or chat log changed, or that its directory went.
  pub(crate) fn note_session(&self, id: &str) {
    self.note(id, |note| note.session = true);
  }

  /// A startup scan that lost a race still owes every run, including offline changes.
  pub(crate) fn note_whole(&self, id: &str) {
    self.note(id, |note| note.whole = true);
  }

  /// Note the session of the chat log at `path`, `<sessions>/<id>/data/<log>`.
  pub(crate) fn note_rolled_back(&self, path: &Path) {
    if let Some(id) = path.parent().and_then(Path::parent).and_then(Path::file_name) {
      self.note_session(&id.to_string_lossy());
    }
  }

  /// Note that run `run`'s record of session `id` changed.
  pub(crate) fn note_run(&self, id: &str, run: &str) {
    self.note(id, |note| {
      note.runs.insert(run.to_string());
    });
  }

  /// Ask the thread to write what it holds and end.
  pub(crate) fn stop(&self) {
    lock(&self.notes, "state live notes").stopping = true;
    self.wake.notify_all();
  }

  /// The next notes that are due, or `None` once the stop asked for the rest and got it.
  pub(crate) fn take(&self) -> Option<BTreeMap<String, SessionNote>> {
    let mut notes = lock(&self.notes, "state live notes");
    loop {
      if notes.stopping {
        let rest = std::mem::take(&mut notes.pending);
        return (!rest.is_empty()).then_some(rest);
      }
      let now = Instant::now();
      let due = |note: &SessionNote| note.not_before.is_none_or(|at| at <= now);
      if notes.pending.values().any(due) {
        let (batch, later) =
          std::mem::take(&mut notes.pending).into_iter().partition(|(_, note)| due(note));
        notes.pending = later;
        return Some(batch);
      }
      notes = match notes.pending.values().filter_map(|note| note.not_before).min() {
        Some(at) => {
          self
            .wake
            .wait_timeout(notes, at - now)
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0
        }
        None => self.wake.wait(notes).unwrap_or_else(std::sync::PoisonError::into_inner),
      };
    }
  }

  /// Put a note back, to be tried again after `delay`. `false` once the server is stopping: nothing waits then.
  pub(crate) fn put_back(&self, id: &str, run: Option<&str>, whole: bool, delay: Duration) {
    let mut notes = lock(&self.notes, "state live notes");
    if notes.stopping {
      return;
    }
    let note = notes.pending.entry(id.to_string()).or_default();
    note.whole |= whole;
    match run {
      Some(run) => {
        note.runs.insert(run.to_string());
      }
      None => note.session = true,
    }
    note.not_before = Some(Instant::now() + delay);
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_fault_reports_once_until_a_success_re_arms_it() {
    let home = tempfile::tempdir().unwrap();
    let faults = StateFaults::new(home.path());
    let (sender, mut receiver) = unbounded_channel::<String>();
    *lock(&faults.reporter, "test reporter") = Some(sender);
    faults.fault("first".to_string());
    faults.fault("second".to_string());
    assert_eq!(receiver.try_recv().unwrap(), "first");
    assert!(receiver.try_recv().is_err(), "the standing fault suppresses the next");
    faults.ok();
    faults.fault("third".to_string());
    assert_eq!(receiver.try_recv().unwrap(), "third");
    // A restart with the marker still in place reports nothing.
    let restarted = StateFaults::new(home.path());
    let (sender, mut receiver) = unbounded_channel::<String>();
    *lock(&restarted.reporter, "test reporter") = Some(sender);
    restarted.fault("fourth".to_string());
    assert!(receiver.try_recv().is_err());
    restarted.ok();
    let marker = charliebot_core::home::state_dir(home.path()).join(FAULT_MARKER);
    assert!(!marker.exists());
  }
}

//! What the live state writer ([`crate::state_live`]) holds in memory: the notes of changed sessions and runs, and
//! the fault record. It knows nothing of the store, so the modules that write files can take notes.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Condvar, Mutex as StdMutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use charliebot_state_db::{FileMark, SessionSeed};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::lock::lock;

/// The fault marker's name in the home's `state` directory: its presence means the current fault was reported.
const FAULT_MARKER: &str = "state_db_fault";

/// The first wait before a run whose record could not be read is tried again.
const RUN_BACKOFF_FIRST: Duration = Duration::from_secs(30);
/// The longest wait between tries of such a run.
const RUN_BACKOFF_MAX: Duration = Duration::from_secs(600);
/// How often a held unreadable record's file is looked at, without reading it: a repair made outside the server
/// sends no note. Unit tests look far more often, so a test of such a repair does not wait out a second.
const RUN_FILE_POLL: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 1000 });

/// One run's held note: when it may be tried again, and the wait its last unreadable failure used. A run that went
/// back on a flat delay keeps `backoff` at zero, so its first unreadable failure starts the growth.
#[derive(Clone)]
pub(crate) struct RunNote {
  pub(crate) not_before: Instant,
  backoff: Duration,
  /// The unreadable record's path and the mark it had when read: another mark makes the note due at once.
  unreadable: Option<(PathBuf, FileMark)>,
}

impl RunNote {
  /// Whether no unreadable failure stands behind this note since the run's file last changed.
  pub(crate) fn first_failure(&self) -> bool {
    self.backoff.is_zero()
  }

  /// A note that is due now, with no backoff behind it.
  fn due() -> Self {
    Self { not_before: Instant::now(), backoff: Duration::ZERO, unreadable: None }
  }
}

/// The notes one session owes the database: its session row and run facts, and the records of the named runs. The
/// session part and each run come due on their own holds, so a run that went back holds up nothing else.
#[derive(Default)]
pub(crate) struct SessionNote {
  pub(crate) session: bool,
  pub(crate) whole: bool,
  pub(crate) runs: BTreeMap<String, RunNote>,
  /// A session-level note that went back waits until then.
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

/// The operator-report side of a damaged-file rebuild: the channel the server drains into an owner DM. One
/// message per rebuild, sent when the damaged file is set aside — before the import fills the new one — so it
/// shares nothing with the fault record: a standing fault neither hides it nor is hidden by it, and it needs no
/// stored state to survive a stop between the set-aside and the import's end.
pub(crate) struct StateRebuilds {
  reporter: StdMutex<Option<UnboundedSender<String>>>,
  receiver: StdMutex<Option<UnboundedReceiver<String>>>,
}

impl StateRebuilds {
  fn new() -> Self {
    let (sender, receiver) = unbounded_channel();
    Self { reporter: StdMutex::new(Some(sender)), receiver: StdMutex::new(Some(receiver)) }
  }

  /// Send the rebuild's one operator message. It is never suppressed and suppresses nothing.
  pub(crate) fn report(&self, text: String) {
    tracing::warn!(report = %text, "state_db_rebuild");
    if let Some(sender) = lock(&self.reporter, "state rebuild reporter").as_ref() {
      let _ = sender.send(text);
    }
  }

  /// The report channel's receiving end, for the server's owner-DM drain. `None` when already taken.
  pub(crate) fn take_receiver(&self) -> Option<UnboundedReceiver<String>> {
    lock(&self.receiver, "state rebuild receiver").take()
  }
}

/// The load's answer: every row or why there is none, and how long it took.
pub(crate) type SeedLoad = (Result<HashMap<String, SessionSeed>, String>, Duration);

/// The rows the first index build may take its task states from ([`crate::state_seed`]).
#[derive(Default)]
pub(crate) struct StateSeed {
  pub(crate) pending: StdMutex<Option<PendingSeed>>,
  pub(crate) used: StdMutex<SeedUse>,
}

pub(crate) struct PendingSeed {
  pub(crate) load: JoinHandle<SeedLoad>,
  /// Recovery has finished, so the next index build may use the rows.
  pub(crate) armed: bool,
}

#[derive(Default)]
pub(crate) struct SeedUse {
  /// The database was found damaged: no row may answer any more.
  pub(crate) condemned: bool,
  /// The sessions whose cached state came from a row.
  pub(crate) sessions: HashSet<String>,
}

/// The live writer's in-memory side: the pending notes, the database halt, the fault record and the rebuild
/// report. A note call is a map insert under a lock the database work never holds, and a condvar wake.
pub(crate) struct StateLive {
  notes: StdMutex<Notes>,
  wake: Condvar,
  /// Closed by the thread when it ends.
  pub(crate) ended: StdMutex<Option<Receiver<()>>>,
  pub(crate) faults: Arc<StateFaults>,
  /// The damaged-file rebuild's operator message, sent as the file is set aside.
  pub(crate) rebuilds: StateRebuilds,
  pub(crate) seed: StateSeed,
  /// Set when the database file itself is found damaged: no further writes are attempted until the next start's
  /// rebuild.
  db_halted: AtomicBool,
  /// Set once the startup comparison has tried its open: no import follows a later live writer's open.
  comparison_tried: AtomicBool,
}

impl StateLive {
  pub(crate) fn new(home: &Path) -> Self {
    Self {
      notes: StdMutex::new(Notes::default()),
      wake: Condvar::new(),
      ended: StdMutex::new(None),
      faults: Arc::new(StateFaults::new(home)),
      rebuilds: StateRebuilds::new(),
      seed: StateSeed::default(),
      db_halted: AtomicBool::new(false),
      comparison_tried: AtomicBool::new(false),
    }
  }

  pub(crate) fn comparison_tried(&self) -> bool {
    self.comparison_tried.load(Ordering::Relaxed)
  }

  pub(crate) fn set_comparison_tried(&self) {
    self.comparison_tried.store(true, Ordering::Relaxed);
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

  /// Note that run `run`'s record of session `id` changed. A held note for the run comes due again: a repaired
  /// record is read on the next pass, not after its backoff.
  pub(crate) fn note_run(&self, id: &str, run: &str) {
    self.note(id, |note| {
      note.runs.insert(run.to_string(), RunNote::due());
    });
  }

  /// Ask the thread to write what it holds and end.
  pub(crate) fn stop(&self) {
    lock(&self.notes, "state live notes").stopping = true;
    self.wake.notify_all();
  }

  /// The next notes that are due, or `None` once the stop asked for the rest and got it. A note's session part and
  /// each of its runs come due on their own holds: a session note whose files keep moving, or a run whose record
  /// cannot be read, waits alone. An unreadable record's note is also due once its file changes; the file look runs
  /// outside the notes lock, so a stat never holds a note call.
  pub(crate) fn take(&self) -> Option<BTreeMap<String, SessionNote>> {
    loop {
      // The held unreadable records whose files are looked at: only a hold that is not already due needs the look.
      let look = {
        let mut notes = lock(&self.notes, "state live notes");
        if notes.stopping {
          let rest = std::mem::take(&mut notes.pending);
          return (!rest.is_empty()).then_some(rest);
        }
        let now = Instant::now();
        let mut look = Vec::new();
        for (id, note) in notes.pending.iter() {
          for (run, hold) in note.runs.iter() {
            if hold.not_before > now
              && let Some((path, mark)) = &hold.unreadable
            {
              look.push((id.clone(), run.clone(), path.clone(), *mark));
            }
          }
        }
        look
      };
      let mut changed: HashMap<String, HashSet<String>> = HashMap::new();
      for (id, run, path, mark) in look {
        if FileMark::of(&path).is_ok_and(|now| now != Some(mark)) {
          changed.entry(id).or_default().insert(run);
        }
      }
      let mut notes = lock(&self.notes, "state live notes");
      if notes.stopping {
        let rest = std::mem::take(&mut notes.pending);
        return (!rest.is_empty()).then_some(rest);
      }
      let now = Instant::now();
      let mut batch = BTreeMap::new();
      let mut drained = Vec::new();
      let mut wake_at: Option<Instant> = None;
      for (id, note) in notes.pending.iter_mut() {
        let session_due =
          (note.session || note.whole) && note.not_before.is_none_or(|at| at <= now);
        if (note.session || note.whole)
          && !session_due
          && let Some(at) = note.not_before
        {
          wake_at = Some(wake_at.map_or(at, |earliest| earliest.min(at)));
        }
        let changed_runs = changed.get(id.as_str());
        let mut due_runs = BTreeMap::new();
        let due: Vec<String> = note
          .runs
          .iter()
          .filter(|(run, hold)| {
            hold.not_before <= now
              || (hold.unreadable.is_some()
                && changed_runs.is_some_and(|runs| runs.contains(run.as_str())))
          })
          .map(|(run, _)| run.clone())
          .collect();
        for run in due {
          due_runs.insert(run.clone(), note.runs.remove(&run).expect("a due run is held"));
        }
        for hold in note.runs.values() {
          let at = match hold.unreadable {
            Some(_) => hold.not_before.min(now + RUN_FILE_POLL),
            None => hold.not_before,
          };
          wake_at = Some(wake_at.map_or(at, |earliest| earliest.min(at)));
        }
        if !session_due && due_runs.is_empty() {
          continue;
        }
        let mut taken = SessionNote::default();
        if session_due {
          taken.session = note.session;
          taken.whole = note.whole;
          note.session = false;
          note.whole = false;
          note.not_before = None;
        }
        taken.runs = due_runs;
        batch.insert(id.clone(), taken);
        if !note.session && !note.whole && note.runs.is_empty() {
          drained.push(id.clone());
        }
      }
      for id in drained {
        notes.pending.remove(&id);
      }
      if !batch.is_empty() {
        return Some(batch);
      }
      notes = match wake_at {
        Some(at) => {
          self
            .wake
            .wait_timeout(notes, at.saturating_duration_since(now))
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0
        }
        None => self.wake.wait(notes).unwrap_or_else(std::sync::PoisonError::into_inner),
      };
    }
  }

  /// Put a note back, to be tried again after `delay`. A run's hold keeps its own wait, so it delays no other run of
  /// the session. `false` once the server is stopping: nothing waits then.
  pub(crate) fn put_back(&self, id: &str, run: Option<&str>, whole: bool, delay: Duration) {
    let mut notes = lock(&self.notes, "state live notes");
    if notes.stopping {
      return;
    }
    let note = notes.pending.entry(id.to_string()).or_default();
    match run {
      Some(run) => {
        let hold = note.runs.entry(run.to_string()).or_insert_with(RunNote::due);
        hold.not_before = Instant::now() + delay;
      }
      None => {
        note.whole |= whole;
        note.session = true;
        note.not_before = Some(Instant::now() + delay);
      }
    }
  }

  /// Put a run note back after its record could not be read: the wait doubles each failure, up to ten minutes, so a
  /// damaged record costs one read per wait until its file changes. `taken` is the note [`StateLive::take`] handed
  /// out, which carries the last wait. A note made since then reports a newer file and stays due.
  pub(crate) fn put_back_run_backoff(
    &self,
    id: &str,
    run: &str,
    taken: &RunNote,
    unreadable: (PathBuf, FileMark),
  ) {
    let mut notes = lock(&self.notes, "state live notes");
    if notes.stopping {
      return;
    }
    let note = notes.pending.entry(id.to_string()).or_default();
    if let Entry::Vacant(slot) = note.runs.entry(run.to_string()) {
      let backoff = if taken.first_failure() {
        RUN_BACKOFF_FIRST
      } else {
        taken.backoff.saturating_mul(2).min(RUN_BACKOFF_MAX)
      };
      let not_before = Instant::now() + backoff;
      slot.insert(RunNote { not_before, backoff, unreadable: Some(unreadable) });
    }
  }

  /// Whether any note waits, for the test drain: [`StateLive::take`] blocks on an empty set.
  #[cfg(any(test, feature = "test-hooks"))]
  pub(crate) fn has_notes(&self) -> bool {
    !lock(&self.notes, "state live notes").pending.is_empty()
  }

  /// When the held note of run `run` of session `id` may run again, for tests.
  #[cfg(test)]
  pub(crate) fn held_run_not_before(&self, id: &str, run: &str) -> Option<Instant> {
    lock(&self.notes, "state live notes")
      .pending
      .get(id)
      .and_then(|note| note.runs.get(run))
      .map(|hold| hold.not_before)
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

  /// The wait an unreadable run record's note is held for, as the notes report it now.
  fn held_wait(live: &StateLive, id: &str, run: &str) -> Duration {
    live
      .held_run_not_before(id, run)
      .expect("the run's note is held")
      .saturating_duration_since(Instant::now())
  }

  #[test]
  fn an_unreadable_run_backs_off_to_ten_minutes_and_a_change_resets_it() {
    let home = tempfile::tempdir().unwrap();
    let live = StateLive::new(home.path());
    live.note_run("s", "run-1");
    // Each failure puts back the note that was taken: 30 s, then doubling to the ten-minute cap.
    let record = home.path().join("record.json");
    fs::write(&record, "{").unwrap();
    let unreadable =
      (record.clone(), FileMark::of(&record).unwrap().expect("the record has a mark"));
    let mut taken = live.take().expect("the note is due")["s"].runs["run-1"].clone();
    for expected in [30, 60, 120, 240, 480, 600, 600] {
      live.put_back_run_backoff("s", "run-1", &taken, unreadable.clone());
      let wait = held_wait(&live, "s", "run-1");
      assert!(
        wait > Duration::from_secs(expected - 1) && wait <= Duration::from_secs(expected),
        "the wait after each failure: {wait:?}, expected about {expected} s"
      );
      // Take the held note as its wait running out would.
      let mut notes = lock(&live.notes, "state live notes");
      taken = notes.pending.get_mut("s").unwrap().runs.remove("run-1").unwrap();
    }
    // A rewrite that sends no note makes the held note due too.
    live.put_back_run_backoff("s", "run-1", &taken, unreadable.clone());
    fs::write(&record, "{}").unwrap();
    taken = live.take().expect("the changed file is due")["s"].runs["run-1"].clone();
    // A change to the record's file notes the run due at once, whatever the backoff reached.
    live.note_run("s", "run-1");
    let batch = live.take().expect("the due note is taken");
    let note = &batch["s"];
    assert!(note.runs["run-1"].first_failure(), "the changed run is due and starts over");
    // A change noted while the failing read ran stays due.
    live.note_run("s", "run-1");
    live.put_back_run_backoff("s", "run-1", &taken, unreadable.clone());
    assert!(held_wait(&live, "s", "run-1").is_zero(), "the newer note is not held back");
  }

  #[test]
  fn a_held_run_does_not_hold_up_the_session_or_sibling_runs() {
    let home = tempfile::tempdir().unwrap();
    let live = StateLive::new(home.path());
    live.note_run("s", "run-1");
    live.note_run("s", "run-2");
    live.note_session("s");
    let batch = live.take().expect("the notes are due");
    let note = &batch["s"];
    assert!(note.session, "the session part is due");
    assert_eq!(note.runs.len(), 2, "both runs are due");
    let first = note.runs["run-1"].clone();
    // run-1's record cannot be read and goes back; run-2's pass and the session part still run.
    let record = home.path().join("record.json");
    fs::write(&record, "{").unwrap();
    let mark = FileMark::of(&record).unwrap().expect("the record has a mark");
    live.put_back_run_backoff("s", "run-1", &first, (record, mark));
    live.note_run("s", "run-2");
    live.note_session("s");
    let batch = live.take().expect("the sibling notes are due");
    let note = &batch["s"];
    assert!(note.session, "the session part is not held by run-1");
    assert!(note.runs.contains_key("run-2"), "run-2 is not held by run-1");
    assert!(!note.runs.contains_key("run-1"), "run-1 waits out its backoff");
    // The held run's own wait is the only thing left.
    live.stop();
    let rest = live.take().expect("the stop drains the held note");
    assert!(rest["s"].runs.contains_key("run-1"), "the held run drains at stop");
  }
}

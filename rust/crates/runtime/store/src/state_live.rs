//! Live state writes: every change to a session record, a run record or a chat line is noted in memory after its
//! file write succeeds, and one background thread turns the notes into row writes through the store's shared
//! [`StateDb`]. The note is a mutex insert and a condvar wake — no disk access, no wait, and no lock the database
//! work also holds — so a request never waits on the database. A failing, locked or slow database is reported to
//! the operator once per fault and never fails or delays a request; the next start's import repairs what a kill
//! or a fault lost.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::{Context, Result};
use charliebot_state_db::{FILE_NAME, FileMark, MessageRow, RunRow, SessionRow, StateDb, Tx};
use serde_json::Value;
use tokio::sync::mpsc::UnboundedReceiver;

use crate::lock::lock;
use crate::metadata::SessionMetadata;
use crate::state_notes::RunNote;
use crate::state_sync::{Marks, Opener, Rows, run_facts, run_row, session_row, state_db_damage};
use crate::{Store, layout};

/// How many times a session whose files keep moving is read before its note goes back for a later drain.
const LIVE_READ_TRIES: usize = 4;
/// How long an orderly stop waits for the thread to write the notes it holds.
const LIVE_DRAIN: Duration = Duration::from_secs(2);
/// How soon a session whose files kept moving is read again.
const MOVING_RETRY: Duration = Duration::from_millis(50);
/// How soon a note is tried again after the database refused it.
const FAULT_RETRY: Duration = Duration::from_secs(1);

/// The marks a run pass brackets its read with: the session's existence, its chat log, and the run's record.
#[derive(PartialEq)]
struct RunMarks {
  meta: Option<FileMark>,
  log: Option<FileMark>,
  run: Option<FileMark>,
}

/// What one pass decided: the rows match, the files or rows moved under the read, the database refused it, or a run
/// record could not be read.
enum LivePass {
  Done,
  Moved,
  Refused,
  Unreadable(FileMark),
}

/// What a run's record says now.
enum LiveRun {
  /// The record file is gone: the run's row goes with it.
  Gone,
  /// The record is not a JSON object: its row waits for the file to change or the backoff to run out.
  Unreadable,
  /// The record's current row.
  Row(Box<RunRow>),
}

impl Store {
  /// Note that session `session_id`'s files changed; the live writer reads them again. Called after the file
  /// write succeeds, never before.
  pub(crate) fn note_state_session(&self, session_id: &str) {
    self.state_live.note_session(session_id);
  }

  /// Note that run `run_id`'s record of session `session_id` changed.
  pub(crate) fn note_state_run(&self, session_id: &str, run_id: &str) {
    self.state_live.note_run(session_id, run_id);
  }

  /// Report a state-database fault to the operator once; a later successful write re-arms it.
  pub(crate) fn note_state_fault(&self, text: String) {
    self.state_live.faults.fault(text);
  }

  /// The report did not reach the operator: the next start reports the fault again.
  pub fn state_fault_unsent(&self) {
    let _ = fs::remove_file(&self.state_live.faults.marker);
  }

  /// The operator-report channel's receiving end, taken once by the server's owner-DM drain.
  pub fn take_state_fault_receiver(&self) -> Option<UnboundedReceiver<String>> {
    self.state_live.faults.take_receiver()
  }

  /// The rebuild report channel's receiving end, taken once by the server's owner-DM drain.
  pub fn take_state_rebuild_receiver(&self) -> Option<UnboundedReceiver<String>> {
    self.state_live.rebuilds.take_receiver()
  }

  /// Start the live writer thread. It turns notes into row writes until [`Store::stop_state_live`].
  pub fn start_state_live(self: &Arc<Self>) {
    let store = Arc::clone(self);
    let (ended, end) = std::sync::mpsc::channel();
    *lock(&self.state_live.ended, "state live end") = Some(end);
    let spawned = std::thread::Builder::new().name("state-live".to_string()).spawn(move || {
      let _ended = ended;
      while let Some(batch) = store.state_live.take() {
        for (id, note) in batch {
          if note.session || note.whole {
            store.state_sync_note(&id, None, note.whole);
          }
          if note.whole {
            continue;
          }
          for (run, hold) in &note.runs {
            store.state_sync_note(&id, Some((run, hold)), false);
          }
        }
      }
    });
    if let Err(error) = spawned {
      self.note_state_fault(format!("the state database writer could not start: {error}"));
    }
  }

  /// At an orderly stop: wait at most [`LIVE_DRAIN`] for the held notes to be written, then drop the handle.
  pub fn stop_state_live(&self) {
    self.state_live.stop();
    if let Some(end) = lock(&self.state_live.ended, "state live end").take() {
      // The thread sends nothing: the channel closes when it ends.
      let _ = end.recv_timeout(LIVE_DRAIN);
    }
    // A held lock means an open is still waiting on the database; the process exit closes it.
    if let Ok(mut slot) = self.state_db_slot.try_lock() {
      slot.take();
    }
  }

  /// One note: a few tries while the files keep moving, then the note goes back so it holds up no other session.
  fn state_sync_note(&self, id: &str, taken: Option<(&str, &RunNote)>, whole: bool) {
    let run = taken.map(|(run, _)| run);
    let mut delay = MOVING_RETRY;
    for _ in 0..LIVE_READ_TRIES {
      let pass = match run {
        Some(run) => self.live_run_once(id, run),
        None => self.live_session_once(id, whole),
      };
      match pass {
        Ok(LivePass::Done) => return,
        Ok(LivePass::Moved) => std::thread::sleep(Duration::from_millis(2)),
        Ok(LivePass::Refused) => {
          delay = FAULT_RETRY;
          break;
        }
        Ok(LivePass::Unreadable(mark)) => {
          // Only a run pass reads one record; a session pass treats an unreadable record as the import does.
          match taken {
            Some((run, hold)) => {
              // Reported on the first failure only: any other write re-arms the once-per-fault path, so a later
              // retry of the same file would report it again.
              if hold.first_failure() {
                self.note_state_fault(format!(
                  "run record {id}/{run} cannot be parsed; its row updates when the file changes"
                ));
              }
              self.state_live.put_back_run_backoff(
                id,
                run,
                hold,
                (self.run_metadata_path(id, run), mark),
              );
            }
            None => self.state_live.put_back(id, run, whole, FAULT_RETRY),
          }
          return;
        }
        Err(error) => {
          tracing::warn!(session_id = id, error = %error, "state_note_failed");
          delay = FAULT_RETRY;
          break;
        }
      }
    }
    self.state_live.put_back(id, run, whole, delay);
  }

  /// The database handle, or `None` with the fault reported. A damage verdict that the open may not rebuild
  /// ([`Store::state_db_open`]) stops writes.
  fn live_db(&self) -> Option<Arc<StateDb>> {
    match self.state_db_open(Opener::LiveWriter) {
      Ok(db) => Some(db),
      Err(error) => {
        if state_db_damage(&error) {
          self.state_live.halt_db();
          self.note_state_fault(format!(
            "{FILE_NAME} is damaged ({error:#}); writes to it stopped and the next server start rebuilds it"
          ));
        } else {
          self.note_state_fault(format!("{FILE_NAME} could not be opened: {error:#}"));
        }
        None
      }
    }
  }

  fn live_read_fault(&self, error: &charliebot_state_db::Error) -> LivePass {
    if error.is_damage() {
      self.state_live.halt_db();
      self.note_state_fault(format!(
        "{FILE_NAME} is damaged ({error}); writes to it stopped and the next server start rebuilds it"
      ));
    } else {
      self.note_state_fault(format!("{FILE_NAME} could not be read: {error}"));
    }
    LivePass::Refused
  }

  fn live_commit(&self, outcome: charliebot_state_db::Result<LiveWrite>) -> LivePass {
    match outcome {
      Ok(LiveWrite::Applied) => {
        self.state_live.faults.ok();
        LivePass::Done
      }
      Ok(LiveWrite::Skipped) => LivePass::Moved,
      Err(error) => {
        if error.is_damage() {
          self.state_live.halt_db();
          self.note_state_fault(format!(
            "{FILE_NAME} is damaged ({error}); writes to it stopped and the next server start rebuilds it"
          ));
        } else {
          self.note_state_fault(format!("{FILE_NAME} write failed: {error}"));
        }
        LivePass::Refused
      }
    }
  }

  /// Bring the session's row and the facts of its run rows up to its files. A session with no row
  /// yet is read whole. A read error reads as the session's absence, as the import's does. The pass
  /// writes no message rows: `msg_sig` stays as stored, so a mark it moves leaves the session's
  /// message rows owed to the next full pass.
  fn live_session_once(&self, id: &str, whole: bool) -> Result<LivePass> {
    let Some(db) = self.live_db() else { return Ok(LivePass::Refused) };
    let previous = match db.reader().session_snapshot(id, false) {
      Ok(previous) => previous,
      Err(error) => return Ok(self.live_read_fault(&error)),
    };
    let stored = !whole && previous.0.is_some();
    let read_marks = || if stored { self.session_state_marks(id) } else { self.state_marks(id) };
    let before = read_marks()?;
    let rows = match self.live_rows(
      id,
      &before,
      previous.0.as_ref(),
      stored.then_some(previous.1.as_slice()),
    ) {
      Ok(rows) => rows,
      Err(error) => {
        tracing::warn!(session_id = id, error = %error, "state_record_unreadable");
        Rows::default()
      }
    };
    if read_marks()? != before {
      return Ok(LivePass::Moved);
    }
    if same_content(&previous, &rows) {
      return Ok(LivePass::Done);
    }
    let id = id.to_string();
    let live_written = Arc::clone(&self.state_live_written);
    Ok(self.live_commit(db.write(move |tx| apply_session(tx, &id, previous, rows, &live_written))))
  }

  /// [`Store::state_marks`] without the walk over the run records.
  fn session_state_marks(&self, id: &str) -> Result<Marks> {
    let meta = FileMark::of(&self.metadata_path(id))?;
    if meta.is_none() {
      return Ok(Marks::default());
    }
    Ok(Marks {
      meta,
      log: FileMark::of(&self.chat_events_path(id))?,
      dir: FileMark::of(&layout::runs_dir(&self.session_dir(id)))?,
      runs: BTreeMap::new(),
    })
  }

  /// The session's rows as its files state them now, with the chat facts from the fold the server holds. For a
  /// session that has a row, each stored run keeps its record's text and mark and takes the current facts.
  /// `session` is the stored session row, whose `msg_sig` the fresh row keeps: the live writer derives no
  /// message rows, so a mark it moves leaves them owed.
  fn live_rows(
    &self,
    id: &str,
    marks: &Marks,
    session: Option<&SessionRow>,
    previous: Option<&[RunRow]>,
  ) -> Result<Rows> {
    if marks.meta.is_none() {
      return Ok(Rows::default());
    }
    let path = self.metadata_path(id);
    let doc = fs::read_to_string(&path)?;
    SessionMetadata::from_json(&doc, Some(&path.to_string_lossy()))?;
    let state = self.node_state(id)?;
    let task = state.task()?;
    let runs = match previous {
      None => self.run_rows(id, marks, task, &state.runs)?,
      Some(rows) => rows
        .iter()
        .map(|run| {
          let mut row = run.clone();
          row.facts = run_facts(&run.id, task, &state.runs).to_string();
          (run.id.clone(), row)
        })
        .collect(),
    };
    let mut row = session_row(id, doc, task, marks);
    row.msg_sig = session.and_then(|stored| stored.msg_sig.clone());
    Ok(Rows { session: Some(row), runs, messages: BTreeMap::new() })
  }

  /// Bring one run's row up to its record. A session with no row yet takes the session pass, which reads it whole.
  fn live_run_once(&self, id: &str, run: &str) -> Result<LivePass> {
    let Some(db) = self.live_db() else { return Ok(LivePass::Refused) };
    match db.reader().get_session(id) {
      Ok(Some(_)) => {}
      Ok(None) => return self.live_session_once(id, false),
      Err(error) => return Ok(self.live_read_fault(&error)),
    }
    let previous = match db.reader().get_run(id, run) {
      Ok(previous) => previous,
      Err(error) => return Ok(self.live_read_fault(&error)),
    };
    let before = self.run_state_marks(id, run)?;
    if before.meta.is_none() {
      return self.live_session_once(id, false);
    }
    // A record that does not parse keeps its stored row: the note goes back on a wait that grows to ten minutes,
    // and a change of the file makes it due long before then.
    let current = match self.live_run_row(id, run, &before)? {
      LiveRun::Gone => None,
      // Only a record that exists reads as unreadable, so the mark taken before the read is there.
      LiveRun::Unreadable => {
        return Ok(LivePass::Unreadable(
          before.run.context("an unreadable run record has a mark")?,
        ));
      }
      LiveRun::Row(row) => Some(*row),
    };
    if self.run_state_marks(id, run)? != before {
      return Ok(LivePass::Moved);
    }
    if run_content_same(previous.as_ref(), current.as_ref()) {
      return Ok(LivePass::Done);
    }
    // The run's record feeds the claim rule. Writing the run row moves its mark, which leaves the
    // session's message rows owed until the next full pass derives them.
    let (id, run) = (id.to_string(), run.to_string());
    let live_written = Arc::clone(&self.state_live_written);
    Ok(
      self.live_commit(
        db.write(move |tx| apply_run(tx, &id, &run, previous, current, &live_written)),
      ),
    )
  }

  /// The run's marks: its record, its session's metadata and chat log.
  fn run_state_marks(&self, id: &str, run: &str) -> Result<RunMarks> {
    Ok(RunMarks {
      meta: FileMark::of(&self.metadata_path(id))?,
      log: FileMark::of(&self.chat_events_path(id))?,
      run: FileMark::of(&self.run_metadata_path(id, run))?,
    })
  }

  /// The run's current row from its record and the session's held facts: `Gone` when the record is gone,
  /// `Unreadable` when it is not a JSON object in UTF-8.
  fn live_run_row(&self, id: &str, run: &str, marks: &RunMarks) -> Result<LiveRun> {
    let Some(mark) = marks.run else { return Ok(LiveRun::Gone) };
    let path = self.run_metadata_path(id, run);
    let doc = match fs::read_to_string(&path) {
      Ok(doc) => doc,
      Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(LiveRun::Gone),
      // Bytes that are not UTF-8 are as unparseable as bad JSON.
      Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
        return Ok(LiveRun::Unreadable);
      }
      Err(error) => return Err(error).with_context(|| path.display().to_string()),
    };
    let Ok(value) = serde_json::from_str::<Value>(&doc) else {
      return Ok(LiveRun::Unreadable);
    };
    if !value.is_object() {
      return Ok(LiveRun::Unreadable);
    }
    let state = self.node_state(id)?;
    let task = state.task()?;
    Ok(LiveRun::Row(Box::new(run_row(id, run, doc, mark, task, &state.runs))))
  }
}

/// Whether the stored rows already hold the session row's and every run row's `doc` and `facts`. The
/// marks are not compared: they catch up with the next real change, so a chat line that changes
/// neither causes no commit.
fn same_content(
  previous: &(Option<SessionRow>, Vec<RunRow>, Vec<MessageRow>),
  current: &Rows,
) -> bool {
  let session_same = match (&previous.0, &current.session) {
    (None, None) => true,
    (Some(stored), Some(fresh)) => stored.doc == fresh.doc && stored.facts == fresh.facts,
    _ => false,
  };
  session_same
    && previous.1.len() == current.runs.len()
    && previous.1.iter().all(|run| {
      current
        .runs
        .get(&run.id)
        .is_some_and(|fresh| fresh.doc == run.doc && fresh.facts == run.facts)
    })
}

/// Whether two run rows' stored content matches, marks aside.
fn run_content_same(stored: Option<&RunRow>, fresh: Option<&RunRow>) -> bool {
  match (stored, fresh) {
    (None, None) => true,
    (Some(stored), Some(fresh)) => stored.doc == fresh.doc && stored.facts == fresh.facts,
    _ => false,
  }
}

/// Whether a stored run row differs from the fresh one in any stored column.
fn run_differs(stored: &RunRow, fresh: &RunRow) -> bool {
  stored.doc != fresh.doc || stored.facts != fresh.facts || stored.file_sig != fresh.file_sig
}

/// What a guarded live write decided inside its transaction.
enum LiveWrite {
  Applied,
  /// The stored rows moved since the read: a newer writer owns them, so this pass yields.
  Skipped,
}

/// Write `current` over the session's rows when the stored rows still equal `previous`. `live_written` marks the
/// session before the work so the import's finish check exempts it.
fn apply_session(
  tx: &mut Tx<'_>,
  id: &str,
  previous: (Option<SessionRow>, Vec<RunRow>, Vec<MessageRow>),
  current: Rows,
  live_written: &Arc<StdMutex<BTreeSet<String>>>,
) -> charliebot_state_db::Result<LiveWrite> {
  live_written.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(id.to_string());
  let stored = tx.get_session(id)?;
  let stored_runs = tx.session_runs(id)?;
  if stored != previous.0 || stored_runs != previous.1 {
    return Ok(LiveWrite::Skipped);
  }
  let Some(session) = current.session else {
    // A deleted session takes its message rows with it.
    tx.delete_session(id)?;
    return Ok(LiveWrite::Applied);
  };
  let session_changed = previous.0.as_ref().is_none_or(|old| {
    old.doc != session.doc
      || old.facts != session.facts
      || old.meta_sig != session.meta_sig
      || old.log_sig != session.log_sig
      || old.runs_sig != session.runs_sig
  });
  if session_changed {
    tx.upsert_session(&session)?;
  }
  let previous_runs: BTreeMap<&str, &RunRow> =
    previous.1.iter().map(|run| (run.id.as_str(), run)).collect();
  for old in &previous.1 {
    match current.runs.get(&old.id) {
      None => tx.delete_run(id, &old.id)?,
      Some(fresh) if run_differs(old, fresh) => tx.upsert_run(fresh)?,
      _ => {}
    }
  }
  for (run_id, fresh) in &current.runs {
    if !previous_runs.contains_key(run_id.as_str()) {
      tx.upsert_run(fresh)?;
    }
  }
  Ok(LiveWrite::Applied)
}

/// Write the run's row when the stored one still equals `previous`. The run's mark moves, which owes
/// the session's message rows to the next full pass.
fn apply_run(
  tx: &mut Tx<'_>,
  id: &str,
  run: &str,
  previous: Option<RunRow>,
  current: Option<RunRow>,
  live_written: &Arc<StdMutex<BTreeSet<String>>>,
) -> charliebot_state_db::Result<LiveWrite> {
  live_written.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(id.to_string());
  if tx.get_run(id, run)? != previous {
    return Ok(LiveWrite::Skipped);
  }
  match &current {
    Some(fresh) => tx.upsert_run(fresh)?,
    None => {
      if previous.is_some() {
        tx.delete_run(id, run)?;
      }
    }
  }
  Ok(LiveWrite::Applied)
}

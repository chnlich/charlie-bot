//! Live state writes: every change to a session record, a run record or a chat line is noted in memory after its
//! file write succeeds, and one background thread turns the notes into row writes through the store's shared
//! [`StateDb`]. The note is a mutex insert and a condvar wake — no disk access, no wait, and no lock the database
//! work also holds — so a request never waits on the database. A failing, locked or slow database is reported to
//! the operator once per fault and never fails or delays a request; the next start's import repairs what a kill
//! or a fault lost.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::{Context, Result};
use charliebot_state_db::{FILE_NAME, FileMark, MessageRow, RunRow, SessionRow, StateDb, Tx};
use serde_json::Value;
use tokio::sync::mpsc::UnboundedReceiver;

use crate::lock::lock;
use crate::message_sig::{
  MessagePosition, MessageSig, marks_hash, message_sig_text, parse_message_sig, run_mark_part,
};
use crate::metadata::SessionMetadata;
use crate::run_facts::RunFacts;
use crate::run_record::RunRecord;
use crate::state_messages::{
  self, StoredMessages, changed_message_rows, holder_key, newest_holder, run_holds_inputs,
};
use crate::state_notes::{RunNote, SessionNote};
use crate::state_sync::{
  Marks, Opener, Rows, keep_owed_marks, run_facts, run_row, session_row, state_db_damage,
};
use crate::task_tree::NodeState;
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
        store.write_state_batch(batch);
      }
    });
    if let Err(error) = spawned {
      self.note_state_fault(format!("the state database writer could not start: {error}"));
    }
  }

  fn write_state_batch(&self, batch: BTreeMap<String, SessionNote>) {
    for (id, note) in batch {
      if note.session || note.whole {
        self.state_sync_note(&id, None, note.whole);
      }
      if note.whole {
        continue;
      }
      for (run, hold) in &note.runs {
        self.state_sync_note(&id, Some((run, hold)), false);
      }
    }
  }

  /// At an orderly stop: wait at most [`LIVE_DRAIN`] for the held notes to be written, then drop the handle.
  pub fn stop_state_live(&self) {
    self.state_live.stop();
    if let Some(end) = lock(&self.state_live.ended, "state live end").take() {
      // The thread sends nothing: the channel closes when it ends.
      let _ = end.recv_timeout(LIVE_DRAIN);
    }
    // After the notes, whose pass makes any row a settle step still waits for.
    self.owed.stop();
    lock(&self.state_queue, "state database queue").take();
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

  /// Bring the session's row, the facts of its run rows and the message rows the change altered up to
  /// its files. A session with no row yet is read whole. A read error reads as the session's absence,
  /// as the import's does.
  fn live_session_once(&self, id: &str, whole: bool) -> Result<LivePass> {
    let Some(db) = self.live_db() else { return Ok(LivePass::Refused) };
    let previous = match db.reader().session_snapshot(id, false) {
      Ok(previous) => previous,
      Err(error) => return Ok(self.live_read_fault(&error)),
    };
    let decides = self.owed.enabled();
    // A row made for an owed document alone has no `msg_sig` and no run rows beside it.
    let stored = !whole && previous.0.as_ref().is_some_and(|row| !decides || row.msg_sig.is_some());
    let read_marks = || if stored { self.session_state_marks(id) } else { self.state_marks(id) };
    let before = read_marks()?;
    let (mut rows, state) =
      match self.live_rows(id, &before, stored.then_some(previous.1.as_slice())) {
        Ok(read) => read,
        Err(error) => {
          tracing::warn!(session_id = id, error = %error, "state_record_unreadable");
          // Owed rows are not deleted for a file that cannot be read.
          if decides {
            return Ok(LivePass::Done);
          }
          (Rows::default(), None)
        }
      };
    let mut messages = MessageWrites::default();
    if let Some(state) = &state {
      // A whole pass stands for run records that no run pass will see, so it takes no incremental path.
      let sig = previous.0.as_ref().filter(|_| !whole).and_then(|row| row.msg_sig.as_deref());
      let sig = sig.and_then(parse_message_sig);
      messages = match self.live_messages(&db, id, sig, &previous, &rows, state) {
        Ok(messages) => messages,
        Err(LiveReadError::Database(error)) => return Ok(self.live_read_fault(&error)),
        Err(LiveReadError::Store(error)) => return Err(error),
      };
    }
    if read_marks()? != before {
      return Ok(LivePass::Moved);
    }
    if same_content(&previous, &rows) && messages.is_clean() {
      return Ok(LivePass::Done);
    }
    if let (Some(state), Some(session)) = (&state, rows.session.as_ref()) {
      let runs: Vec<RunRow> = rows.runs.values().cloned().collect();
      let marks = marks_hash(session, &runs);
      let position = MessagePosition::of(state.task()?);
      if let Some(session) = rows.session.as_mut() {
        session.msg_sig = Some(message_sig_text(&position, marks));
      }
    }
    if decides {
      let runs = &previous.1;
      let stored_run =
        |run: &str| runs.iter().find(|row| row.id == run).and_then(|row| row.file_sig);
      self.sync_unagreed_log(id, previous.0.as_ref(), &rows)?;
      keep_owed_marks(previous.0.as_ref(), stored_run, &mut rows);
    }
    #[cfg(test)]
    messages.count();
    let id = id.to_string();
    let live_written = Arc::clone(&self.state_live_written);
    Ok(self.live_commit(
      db.write(move |tx| apply_session(tx, &id, previous, rows, messages, &live_written)),
    ))
  }

  /// The message rows this change altered. `sig` is the stored `msg_sig`; when it fits the history, only
  /// the events past its position and the rows they can move are read, else the session is derived whole.
  fn live_messages(
    &self,
    db: &StateDb,
    id: &str,
    sig: Option<MessageSig>,
    previous: &(Option<SessionRow>, Vec<RunRow>, Vec<MessageRow>),
    current: &Rows,
    state: &NodeState,
  ) -> std::result::Result<MessageWrites, LiveReadError> {
    let task = state.task().map_err(anyhow::Error::from)?;
    let fitting = sig.and_then(|sig| {
      let stored = previous.0.as_ref()?;
      let position = sig.position;
      let lines = task.covered.checked_sub(position.lines)?;
      let events = task.events_by_id.len().checked_sub(position.events)?;
      if sig.marks != marks_hash(stored, &previous.1) || lines != events {
        return None;
      }
      // The event before the new ones must be the one the position names.
      let mut tail = task.events_by_id.events_from(position.events.saturating_sub(1));
      let last = if position.events == 0 { 0 } else { state_messages::event_hash(tail.first()?) };
      if last != position.last {
        return None;
      }
      if position.events > 0 {
        tail.remove(0);
      }
      Some((tail, position.events))
    });

    let Some((delta, first_seq)) = fitting else {
      let records = state_messages::records_of(&current.runs);
      let derived = state_messages::message_rows(id, task, &state.runs, &records)
        .map_err(anyhow::Error::from)?;
      let stored = db.reader().session_messages(id)?;
      #[cfg(test)]
      state_messages::work::add(|work| work.rows_read += stored.len());
      return Ok(MessageWrites::diff(stored, derived));
    };

    let reader = db.reader();
    let waiting = reader.waiting_messages(id)?;
    #[cfg(test)]
    state_messages::work::add(|work| work.rows_read += waiting.len());
    let failed = RefCell::new(None);
    let read = RefCell::new(HashMap::new());
    let get = |message: &str| match reader.get_message(id, message) {
      Ok(row) => {
        #[cfg(test)]
        state_messages::work::add(|work| work.rows_read += usize::from(row.is_some()));
        read.borrow_mut().insert(message.to_string(), row.clone());
        row
      }
      Err(error) => {
        *failed.borrow_mut() = Some(error);
        None
      }
    };
    let changed = changed_message_rows(
      id,
      task,
      &state.runs,
      &current.runs,
      &StoredMessages { waiting: &waiting, get: &get },
      &delta,
      first_seq as i64,
    )
    .map_err(anyhow::Error::from)?;
    if let Some(error) = failed.into_inner() {
      return Err(error.into());
    }
    let upsert = changed
      .into_iter()
      .filter(|row| read.borrow().get(&row.id).and_then(Option::as_ref) != Some(row))
      .collect();
    Ok(MessageWrites { upsert, delete: Vec::new(), repair: false })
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

  /// The session and run rows as its files state them now, with the chat facts from the fold the server
  /// holds, and that fold's state. For a session that has a row, each stored run keeps its record's text
  /// and mark and takes the current facts. The `msg_sig` is the caller's to set.
  fn live_rows(
    &self,
    id: &str,
    marks: &Marks,
    previous: Option<&[RunRow]>,
  ) -> Result<(Rows, Option<Arc<NodeState>>)> {
    if marks.meta.is_none() {
      return Ok((Rows::default(), None));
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
    let row = session_row(id, doc, task, marks);
    let rows = Rows { session: Some(row), runs, messages: BTreeMap::new() };
    Ok((rows, Some(state)))
  }

  /// Bring one run's row up to its record. A session with no row yet takes the session pass, which reads it whole.
  fn live_run_once(&self, id: &str, run: &str) -> Result<LivePass> {
    let Some(db) = self.live_db() else { return Ok(LivePass::Refused) };
    let session = match db.reader().get_session(id) {
      Ok(Some(session)) => session,
      Ok(None) => return self.live_session_once(id, false),
      Err(error) => return Ok(self.live_read_fault(&error)),
    };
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
      LiveRun::Row(mut row) => {
        let due = previous.as_ref().and_then(|row| row.file_sig).filter(|mark| mark.copy_due);
        if due.is_some() {
          row.file_sig = due;
        }
        Some(*row)
      }
    };
    if self.run_state_marks(id, run)? != before {
      return Ok(LivePass::Moved);
    }
    if run_content_same(previous.as_ref(), current.as_ref()) {
      return Ok(LivePass::Done);
    }
    // The run's record feeds the claim rule, so its inputs' holders may move.
    let messages = match self.live_run_messages(&db, id, run, previous.as_ref(), current.as_ref()) {
      Ok(messages) => messages,
      Err(LiveReadError::Database(error)) => return Ok(self.live_read_fault(&error)),
      Err(LiveReadError::Store(error)) => return Err(error),
    };
    if self.run_state_marks(id, run)? != before {
      return Ok(LivePass::Moved);
    }
    #[cfg(test)]
    messages.count();
    let (id, run) = (id.to_string(), run.to_string());
    let live_written = Arc::clone(&self.state_live_written);
    Ok(self.live_commit(db.write(move |tx| {
      apply_run(tx, &id, &run, session, previous, current, messages, &live_written)
    })))
  }

  /// The holder changes a run record's change makes to the rows of the inputs it binds, before or after.
  fn live_run_messages(
    &self,
    db: &StateDb,
    id: &str,
    run: &str,
    previous: Option<&RunRow>,
    current: Option<&RunRow>,
  ) -> std::result::Result<MessageWrites, LiveReadError> {
    let parse =
      |row: Option<&RunRow>| row.and_then(|row| serde_json::from_str::<RunRecord>(&row.doc).ok());
    let (old, new) = (parse(previous), parse(current));
    let mut inputs: BTreeSet<&str> = BTreeSet::new();
    for record in [&old, &new].into_iter().flatten() {
      inputs.extend(record.input_event_ids.iter().map(String::as_str));
    }
    let mut writes = MessageWrites::default();
    if inputs.is_empty() {
      return Ok(writes);
    }
    let state = self.node_state(id).map_err(anyhow::Error::from)?;
    let runs: &RunFacts = &state.runs;
    let reader = db.reader();
    // The session's run rows with this run's row replaced, read only when a holder has to be found.
    let mut all: Option<BTreeMap<String, RunRow>> = None;
    for input in inputs {
      let Some(mut row) = reader.get_message(id, input)? else { continue };
      #[cfg(test)]
      state_messages::work::add(|work| work.rows_read += 1);
      let holds = match &new {
        Some(record) if record.input_event_ids.iter().any(|bound| bound == input) => {
          run_holds_inputs(record, runs).map_err(anyhow::Error::from)?
        }
        _ => false,
      };
      let mut search = false;
      let holder = match row.run_id.as_deref() {
        Some(held) if held == run => {
          let went_down = match (&old, &new) {
            (Some(old), Some(new)) => holder_key(new) < holder_key(old),
            _ => false,
          };
          search = !holds || went_down;
          row.run_id.clone()
        }
        Some(held) if holds => match parse(reader.get_run(id, held)?.as_ref()) {
          Some(other) if new.as_ref().is_some_and(|new| holder_key(new) < holder_key(&other)) => {
            row.run_id.clone()
          }
          Some(_) => Some(run.to_string()),
          None => {
            search = true;
            None
          }
        },
        None if holds => Some(run.to_string()),
        _ => row.run_id.clone(),
      };
      let holder = if search {
        if all.is_none() {
          let mut rows: BTreeMap<String, RunRow> =
            reader.session_runs(id)?.into_iter().map(|row| (row.id.clone(), row)).collect();
          match current {
            Some(current) => rows.insert(run.to_string(), current.clone()),
            None => rows.remove(run),
          };
          all = Some(rows);
        }
        let rows = all.as_ref().context("the run rows were just read")?;
        newest_holder(rows, runs, input).map_err(anyhow::Error::from)?
      } else {
        holder
      };
      if holder != row.run_id {
        row.run_id = holder;
        writes.upsert.push(row);
      }
    }
    Ok(writes)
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

/// The live writer driven by a test: the notes `self` took are written through `writer`'s passes on the caller's
/// thread, and the rows are read back as text.
#[cfg(any(test, feature = "test-hooks"))]
impl Store {
  /// Write every note this store holds, through `writer`, which may be a second store over the same home, and
  /// wait until the jobs the funnels queued have committed: a barrier write answers only after the jobs ahead
  /// of it do, and a job that fell back to a note is drained by the next round.
  pub fn drain_state_notes_through(&self, writer: &Store) {
    loop {
      while self.state_live.has_notes() {
        let Some(batch) = self.state_live.take() else { return };
        writer.write_state_batch(batch);
      }
      let Some(db) = self.live_db() else { return };
      // The barrier before the flush opens the queue's way for a step that a job handed back.
      if db.write(|_| Ok(())).is_err() {
        return;
      }
      self.owed.flush();
      if db.write(|_| Ok(())).is_err() {
        return;
      }
      // A log sync still running hands its settle step over when it ends, so the check below counts it only
      // after the syncs that are not held by a test gate have run. With the switch off no sync makes a step.
      if self.owed.enabled() {
        self.append_syncs.settle_pending();
      }
      if !self.state_live.has_notes() && !self.owed.has_steps() {
        return;
      }
    }
  }

  /// The session's stored message rows, the rows its files derive, and the stored waiting ids no run holds.
  pub fn message_rows_for_test(&self, id: &str) -> Result<(Vec<String>, Vec<String>, Vec<String>)> {
    let db = self.live_db().context("the state database opens")?;
    let stored = db.reader().session_messages(id)?;
    let marks = self.state_marks(id)?;
    let mut derived: Vec<MessageRow> =
      self.file_rows(id, &marks, true)?.messages.into_values().collect();
    derived.sort_by(|a, b| (a.seq, &a.id).cmp(&(b.seq, &b.id)));
    let text = |rows: &[MessageRow]| rows.iter().map(|row| format!("{row:?}")).collect();
    let waiting = stored
      .iter()
      .filter(|row| row.state == "waiting" && row.run_id.is_none())
      .map(|row| row.id.clone())
      .collect();
    Ok((text(&stored), text(&derived), waiting))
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

/// The message rows one pass writes.
#[derive(Default)]
struct MessageWrites {
  upsert: Vec<MessageRow>,
  delete: Vec<String>,
  /// The stored `msg_sig` did not fit, so the pass commits to stamp a fitting one.
  repair: bool,
}

impl MessageWrites {
  /// The writes that turn `stored` into `derived`, for a session derived whole.
  fn diff(stored: Vec<MessageRow>, mut derived: BTreeMap<String, MessageRow>) -> Self {
    let mut delete = Vec::new();
    for mut old in stored {
      // An owed text is the settle step's to empty, and no derivation states it.
      let owed = !std::mem::take(&mut old.text).is_empty();
      match derived.get(&old.id) {
        None if owed => {}
        None => delete.push(old.id),
        Some(fresh) if *fresh == old => {
          derived.remove(&old.id);
        }
        Some(_) => {}
      }
    }
    Self { upsert: derived.into_values().collect(), delete, repair: true }
  }

  fn is_clean(&self) -> bool {
    !self.repair && self.upsert.is_empty() && self.delete.is_empty()
  }

  #[cfg(test)]
  fn count(&self) {
    state_messages::work::add(|work| work.rows_written += self.upsert.len() + self.delete.len());
  }

  fn apply(&self, tx: &mut Tx<'_>, session_id: &str) -> charliebot_state_db::Result<()> {
    for row in &self.upsert {
      tx.upsert_message(row)?;
    }
    for id in &self.delete {
      tx.delete_message(session_id, id)?;
    }
    Ok(())
  }
}

/// Why a pass could not read what it derives from.
enum LiveReadError {
  Database(charliebot_state_db::Error),
  Store(anyhow::Error),
}

impl From<charliebot_state_db::Error> for LiveReadError {
  fn from(error: charliebot_state_db::Error) -> Self {
    Self::Database(error)
  }
}

impl From<anyhow::Error> for LiveReadError {
  fn from(error: anyhow::Error) -> Self {
    Self::Store(error)
  }
}

/// Write `current` and `messages` over the session's rows when the stored session and run rows still equal
/// `previous`. `live_written` marks the session before the work so the import's finish check exempts it.
fn apply_session(
  tx: &mut Tx<'_>,
  id: &str,
  previous: (Option<SessionRow>, Vec<RunRow>, Vec<MessageRow>),
  current: Rows,
  messages: MessageWrites,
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
      || old.msg_sig != session.msg_sig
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
  messages.apply(tx, id)?;
  Ok(LiveWrite::Applied)
}

/// Write the run's row and the message rows when the stored session and run rows still equal `session`
/// and `previous`. The run's share of the `msg_sig` marks hash is swapped, which keeps a fitting signature
/// fitting and a stale one stale, without reading the other runs.
#[allow(clippy::too_many_arguments)]
fn apply_run(
  tx: &mut Tx<'_>,
  id: &str,
  run: &str,
  session: SessionRow,
  previous: Option<RunRow>,
  current: Option<RunRow>,
  messages: MessageWrites,
  live_written: &Arc<StdMutex<BTreeSet<String>>>,
) -> charliebot_state_db::Result<LiveWrite> {
  live_written.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(id.to_string());
  if tx.get_session(id)?.as_ref() != Some(&session) || tx.get_run(id, run)? != previous {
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
  if let Some(mut sig) = session.msg_sig.as_deref().and_then(parse_message_sig) {
    for row in [&previous, &current].into_iter().flatten() {
      sig.marks ^= run_mark_part(run, &row.file_sig);
    }
    let mut stamped = session;
    stamped.msg_sig = Some(message_sig_text(&sig.position, sig.marks));
    tx.upsert_session(&stamped)?;
  }
  messages.apply(tx, id)?;
  Ok(LiveWrite::Applied)
}

#[cfg(test)]
#[path = "state_live_message_tests.rs"]
mod message_tests;

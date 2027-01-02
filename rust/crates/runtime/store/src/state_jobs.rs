//! The jobs the three write funnels queue on the state database: one per appended fact line, run
//! record and metadata write, submitted under the lock that orders the write and run inside the
//! writer's transaction. A job writes only its own columns and reads only what its write names, so
//! its cost does not grow with the session's runs or messages. Anything a job cannot serve bounded
//! — no stored row, a position that does not fit, a boundary change, a holder that needs the whole
//! run set — leaves a note instead, as does a job whose work does not commit, and the background pass
//! brings the rows up to the files. While the database decides ([`crate::state_owed`]), a job first writes what the
//! disk may still lose, and that write commits whatever the rest of the job falls back on.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use charliebot_core::event_types;
use charliebot_state_db::{FileMark, MessageRow, RunRow, SessionRow, Tx};

use crate::Store;
use crate::chat_event_type::ChatEventType;
use crate::chat_event_type::is_chat_content;
use crate::compact::CompactValue;
use crate::event_types::SharedChatEvent;
use crate::lock::lock;
use crate::message_sig::{
  MessagePosition, mark_part, message_sig_text, parse_message_sig, run_mark_part,
};
use crate::run_facts::RunFacts;
use crate::run_record::RunRecord;
use crate::run_records::RunOutcomeKind;
use crate::state_messages::{
  HolderKey, event_hash, event_run_id, holder_key, message_row_static, row_state, run_holds_inputs,
};
use crate::state_notes::StateLive;
use crate::state_owed::{OwedLine, counted_read, counted_write, due_mark};
use crate::state_sync::{run_facts, session_facts};
use crate::task_tree::{NodeState, admits_input};
use crate::task_tree_state::NodeFactsKey;

/// The event types whose fold can move a stored `waiting` row without naming it: a boundary change
/// clears or repopulates the candidate set, so the job falls back to the whole pass rather than read
/// every waiting row.
fn moves_waiting_rows(kind: Option<&str>) -> bool {
  matches!(
    ChatEventType::of(kind),
    ChatEventType::CloneStart
      | ChatEventType::TaskClosed
      | ChatEventType::TaskCreated
      | ChatEventType::TaskImported
      | ChatEventType::TaskReopened
  )
}

/// What a job could not serve inside its transaction.
enum JobFail {
  /// The bounded reads could not answer; the change goes back to the notes.
  Fallback,
  /// The transaction itself failed.
  Error(charliebot_state_db::Error),
}

impl From<charliebot_state_db::Error> for JobFail {
  fn from(error: charliebot_state_db::Error) -> Self {
    Self::Error(error)
  }
}

type JobResult = Result<(), JobFail>;

/// The `facts` JSON one run row stores, folded back to the single run's [`RunFacts`]: the record job
/// reads hold-status from it, since every query [`run_holds_inputs`] makes names this run alone.
fn stored_run_facts(facts: &str, run: &str) -> RunFacts {
  let mut folded = RunFacts::default();
  let Ok(value) = serde_json::from_str::<serde_json::Value>(facts) else { return folded };
  if let Some(outcome) = value.get("outcome").and_then(|outcome| outcome.as_str()) {
    folded.outcomes.insert(run.to_string(), Some(outcome.to_string()));
  }
  if let Some(ids) = value.get("stop_requests").and_then(|ids| ids.as_array()) {
    folded.stop_requests.insert(
      run.to_string(),
      ids.iter().map(|id| id.as_str().map(str::to_string)).collect::<HashSet<Option<String>>>(),
    );
  }
  if let Some(reason) = value.get("withheld").and_then(|reason| reason.as_str()) {
    folded.withheld.insert(run.to_string(), reason.to_string());
  }
  folded
}

/// What the delta's events name for the message rows, gathered in one pass before any stored row is
/// read. The runs `named_runs` holds are exactly the ones whose hold-status and `run.facts` the
/// delta can move; their bound inputs join `affected` once their stored records are read.
#[derive(Default)]
struct DeltaScan {
  /// A boundary change the bounded pass cannot serve.
  boundary: bool,
  /// `input_delivered` lines: input id to the run it was handed to.
  delivered: HashMap<String, String>,
  /// The runs a `run_finished`, `run_launch_withheld` or `run_stop_requested` line names.
  named_runs: BTreeSet<String>,
  /// The input and request ids the delta's own events name.
  direct: HashSet<String>,
}

fn scan_delta(delta: &[SharedChatEvent]) -> DeltaScan {
  let mut found = DeltaScan::default();
  for event in delta {
    let event = event.as_ref();
    let kind = event.get("type").and_then(CompactValue::as_str);
    if moves_waiting_rows(kind) {
      found.boundary = true;
    }
    match kind {
      Some(event_types::INPUT_DELIVERED) => {
        if let (Some(input), Some(run)) = (
          event.get(event_types::INPUT_EVENT_ID).and_then(CompactValue::as_str),
          event.get(event_types::RUN_ID).and_then(CompactValue::as_str),
        ) {
          found.delivered.insert(input.to_string(), run.to_string());
          found.direct.insert(input.to_string());
        }
      }
      Some(event_types::RUN_FINISHED) => {
        if let Some(run_id) = event.get(event_types::RUN_ID).and_then(CompactValue::as_str) {
          found.named_runs.insert(run_id.to_string());
          if event.get("outcome").and_then(CompactValue::as_str)
            == Some(RunOutcomeKind::Success.as_str())
            && let Some(ids) =
              event.get(event_types::INPUT_EVENT_IDS).and_then(CompactValue::as_array)
          {
            found.direct.extend(ids.iter().filter_map(|id| id.as_str().map(str::to_string)));
          }
        }
      }
      Some(event_types::TASK_INPUT_ACKNOWLEDGED) | Some(event_types::LISTENER_MOVED) => {
        if let Some(ids) = event.get(event_types::INPUT_IDS).and_then(CompactValue::as_array) {
          found.direct.extend(ids.iter().filter_map(|id| id.as_str().map(str::to_string)));
        }
      }
      Some(event_types::RUN_LAUNCH_WITHHELD) | Some(event_types::RUN_STOP_REQUESTED) => {
        if let Some(run_id) = event.get(event_types::RUN_ID).and_then(CompactValue::as_str) {
          found.named_runs.insert(run_id.to_string());
        }
      }
      _ => {}
    }
  }
  found
}

/// The newest holder of `input` among the runs this job can name: the stored holder and the runs the
/// delta's status events name that bind it. `Fallback` when the stored holder lost its hold — an
/// unnamed older claimant may be next, and only the whole pass can name it.
#[allow(clippy::too_many_arguments)]
fn bounded_holder(
  tx: &Tx<'_>,
  session_id: &str,
  input: &str,
  stored: Option<&MessageRow>,
  named_runs: &BTreeSet<String>,
  inputs_of: &HashMap<String, Vec<String>>,
  records: &mut HashMap<String, Option<RunRecord>>,
  runs: &RunFacts,
) -> Result<Option<String>, JobFail> {
  let mut best: Option<(HolderKey, String)> = None;
  let mut consider = |run_id: &str| -> Result<(), JobFail> {
    if !records.contains_key(run_id) {
      let record = counted_read(tx.get_run(session_id, run_id))?
        .and_then(|row| serde_json::from_str::<RunRecord>(&row.doc).ok());
      records.insert(run_id.to_string(), record);
    }
    let Some(record) = records.get(run_id).and_then(Option::as_ref) else { return Ok(()) };
    if !record.input_event_ids.iter().any(|bound| bound == input)
      || !run_holds_inputs(record, runs).map_err(|_| JobFail::Fallback)?
    {
      return Ok(());
    }
    let key = holder_key(record);
    if best.as_ref().is_none_or(|(held, _)| key > *held) {
      best = Some((key, run_id.to_string()));
    }
    Ok(())
  };
  let stored_holder = stored.and_then(|row| row.run_id.as_deref());
  if let Some(holder) = stored_holder {
    consider(holder)?;
  }
  for run_id in named_runs {
    if inputs_of.get(run_id).is_some_and(|inputs| inputs.iter().any(|id| id == input)) {
      consider(run_id)?;
    }
  }
  // The stored holder fell: the next holder can be a run this job never named.
  if let Some(holder) = stored_holder
    && named_runs.contains(holder)
  {
    let holds = records.get(holder).and_then(Option::as_ref).is_some_and(|record| {
      record.input_event_ids.iter().any(|id| id == input)
        && run_holds_inputs(record, runs).unwrap_or(false)
    });
    if !holds {
      return Err(JobFail::Fallback);
    }
  }
  Ok(best.map(|(_, run)| run))
}

impl Store {
  /// Hand `job` to the state database's writer without waiting. While the database decides, the job is counted, so the
  /// answers that rest on it wait for its commit ([`crate::commit_count`]). `note` records what the job writes for
  /// the background pass: it runs when the job cannot serve the change, when its work does not commit,
  /// and here when no open handle takes the job — the database is not open yet, writes are halted, or
  /// the queue is gone.
  fn queue_state_job(
    &self,
    session_id: &str,
    job: impl FnOnce(&mut Tx<'_>) -> JobResult + Send + 'static,
    note: impl Fn(&StateLive) + Send + Sync + 'static,
  ) {
    let note = Arc::new(note);
    let decides = self.owed.enabled();
    // A job that is not queued, or not decided, drops its ticket, which counts it as refused.
    let ticket = decides.then(|| self.append_syncs.commits.ticket());
    #[cfg(any(test, feature = "write-faults"))]
    let refuse = self.write_faults.take_job_refusal();
    let queued = !self.state_live.db_halted() && {
      lock(&self.state_queue, "state database queue").as_ref().is_some_and(|db| {
        let (state_live, fallback) = (Arc::clone(&self.state_live), Arc::clone(&note));
        let (live_written, written) =
          (Arc::clone(&self.state_live_written), session_id.to_string());
        let work = move |tx: &mut Tx<'_>| {
          // As the pass does: the import's finish check exempts a session written behind its walk.
          lock(&live_written, "state live writes").insert(written.clone());
          #[cfg(any(test, feature = "write-faults"))]
          if refuse {
            return Err(charliebot_state_db::Error::failure("an injected job refusal"));
          }
          match job(tx) {
            Ok(()) => Ok(()),
            Err(JobFail::Fallback) => {
              if decides {
                underive(tx, &written)?;
              }
              fallback(&state_live);
              Ok(())
            }
            Err(JobFail::Error(error)) => Err(error),
          }
        };
        let (state_live, undone) = (Arc::clone(&self.state_live), Arc::clone(&note));
        db.submit_then(work, move |committed| {
          if !committed {
            undone(&state_live);
          }
          if let Some(ticket) = ticket {
            ticket.finish(committed);
          }
        })
        .is_ok()
      })
    };
    if !queued {
      note(&self.state_live);
    }
  }

  /// Queue the lines job of one appended line: the folded node state that includes it and the mark
  /// of the log at `path`. Chat content queues nothing: the next fact line's job covers it. A session
  /// whose fold cannot answer warm, or whose log gives no mark, leaves the note the append always
  /// wrote. An `owed` line, given only while the database decides, is written by the job in every case.
  #[allow(clippy::too_many_arguments)]
  pub(crate) fn queue_state_lines(
    &self,
    session_id: &str,
    path: &Path,
    line: &CompactValue,
    generation: u64,
    list_identity: &Arc<()>,
    live: &Arc<Vec<SharedChatEvent>>,
    owed: Option<OwedLine>,
  ) {
    let kind = line.get("type").and_then(CompactValue::as_str).unwrap_or_default();
    if is_chat_content(kind, line.get("content").is_some_and(CompactValue::is_string)) {
      return;
    }
    let folded = self.fold_warm_node_state(session_id, generation, list_identity, live);
    let (Some(state), Ok(Some(mark))) = (folded, FileMark::of(path)) else {
      self.note_state_session(session_id);
      if let Some(owed) = owed {
        self.queue_state_owed(session_id, owed);
      }
      return;
    };
    let (id, noted) = (session_id.to_string(), session_id.to_string());
    let decides = self.owed.enabled();
    self.queue_state_job(
      session_id,
      move |tx| {
        if let Some(owed) = &owed {
          add_owed(tx, &id, owed)?;
        }
        lines_job(tx, &id, &state, mark, decides)
      },
      move |state_live| state_live.note_session(&noted),
    );
  }

  /// Queue the job of an owed line whose append has nothing else to write.
  pub(crate) fn queue_state_owed(&self, session_id: &str, owed: OwedLine) {
    let (id, noted) = (session_id.to_string(), session_id.to_string());
    self.queue_state_job(
      session_id,
      move |tx| add_owed(tx, &id, &owed),
      move |state_live| state_live.note_session(&noted),
    );
  }

  /// Queue the record job of one `write_run_record`: the record's text and mark.
  pub(crate) fn queue_state_run(
    &self,
    session_id: &str,
    run_id: &str,
    doc: String,
    mark: FileMark,
  ) {
    let (id, run) = (session_id.to_string(), run_id.to_string());
    let (noted_id, noted_run) = (id.clone(), run.clone());
    let decides = self.owed.enabled();
    self.queue_state_job(
      session_id,
      move |tx| run_job(tx, &id, &run, &doc, mark, decides),
      move |state_live| {
        // While the database decides, the job has written the new record into the row, so a run pass would find
        // nothing changed and leave the holders: the session is derived whole.
        if decides {
          state_live.note_whole(&noted_id);
        } else {
          state_live.note_run(&noted_id, &noted_run);
        }
      },
    );
  }

  /// Queue the metadata job of one `save_metadata_locked`: the document and its mark.
  pub(crate) fn queue_state_meta(&self, session_id: &str, doc: String, mark: FileMark) {
    let (id, noted) = (session_id.to_string(), session_id.to_string());
    let decides = self.owed.enabled();
    self.queue_state_job(
      session_id,
      move |tx| meta_job(tx, &id, &doc, mark, decides),
      move |state_live| state_live.note_session(&noted),
    );
  }

  /// The node state of the cached live list `live`, folded without touching the event cache: the
  /// archive offset and the facts and run memos must already cover its generation, or the append
  /// leaves a note and the pass folds off the lock. The state is built from the facts fold and the
  /// run memo directly — `node_state`'s own view can fall back to a history read, which would
  /// re-enter the event-cache lock this runs under.
  fn fold_warm_node_state(
    &self,
    session_id: &str,
    generation: u64,
    list_identity: &Arc<()>,
    live: &Arc<Vec<SharedChatEvent>>,
  ) -> Option<Arc<NodeState>> {
    let archived = lock(&self.metadata_cache, "metadata cache mutex")
      .get(session_id)
      .map(|meta| meta.value.archive_offset.max(0) as usize)?;
    let entry =
      self.node_facts_cache.lock_off_worker("node facts cache").get(session_id).cloned()?;
    let NodeFactsKey::Cached { generation: folded, .. } = entry.key else { return None };
    if folded != generation || entry.archived != archived || entry.covered > live.len() {
      return None;
    }
    let memo = self.run_facts_memo.lock_off_worker("run facts memo").get(list_identity)?;
    if memo.covered != entry.covered {
      return None;
    }
    let mut never_stop = || false;
    let facts = self
      .node_facts_of(session_id, generation, Arc::clone(list_identity), live, &mut never_stop)
      .ok()??;
    let runs = self
      .run_facts_memo
      .lock_off_worker("run facts memo")
      .get(list_identity)
      .filter(|memo| memo.covered == live.len())
      .map(|memo| memo.facts)?;
    self.node_state_from(facts, runs).ok()
  }
}

/// Write the owed entry of one line.
fn add_owed(tx: &mut Tx<'_>, id: &str, owed: &OwedLine) -> JobResult {
  counted_write(tx.add_owed_line(id, &owed.id, owed.entry()))?;
  Ok(())
}

/// A job that could not serve its change bounded leaves the session's derived columns to the pass the note asks
/// for. While the database decides the row says so durably — no `msg_sig` — so a kill before the pass cannot leave
/// marks that agree while the facts and messages behind them lag. The pass reads the session whole without one.
fn underive(tx: &mut Tx<'_>, id: &str) -> charliebot_state_db::Result<()> {
  if let Some(mut session) = counted_read(tx.get_session(id))?
    && session.msg_sig.is_some()
  {
    session.msg_sig = None;
    counted_write(tx.upsert_session(&session))?;
  }
  Ok(())
}

/// The lines job inside its transaction: `session.facts`, the log's mark, the `run.facts` of the runs
/// the new events name, the message rows they move, and the `msg_sig` position and marks. When the
/// database `decides`, the log's mark stays for the settle step.
fn lines_job(
  tx: &mut Tx<'_>,
  id: &str,
  state: &NodeState,
  mark: FileMark,
  decides: bool,
) -> JobResult {
  let Some(mut session) = counted_read(tx.get_session(id))? else {
    return Err(JobFail::Fallback);
  };
  let Some(sig) = session.msg_sig.as_deref().and_then(parse_message_sig) else {
    return Err(JobFail::Fallback);
  };
  let task = state.task().map_err(|_| JobFail::Fallback)?;
  let position = MessagePosition::of(task);
  // A snapshot that ends at or before the stored position writes nothing; one that ends beside it
  // cannot be fitted and goes back to the pass.
  if position.events < sig.position.events {
    return Ok(());
  }
  if position.events == sig.position.events {
    return if position.lines == sig.position.lines && position.last == sig.position.last {
      Ok(())
    } else {
      Err(JobFail::Fallback)
    };
  }
  let (Some(lines_delta), Some(events_delta)) = (
    task.covered.checked_sub(sig.position.lines),
    task.events_by_id.len().checked_sub(sig.position.events),
  ) else {
    return Err(JobFail::Fallback);
  };
  if lines_delta != events_delta {
    return Err(JobFail::Fallback);
  }
  // The event before the new ones must be the one the position names.
  let mut tail = task.events_by_id.events_from(sig.position.events.saturating_sub(1));
  let last = if sig.position.events == 0 {
    0
  } else {
    tail.first().map(|event| event_hash(event.as_ref())).ok_or(JobFail::Fallback)?
  };
  if last != sig.position.last {
    return Err(JobFail::Fallback);
  }
  if sig.position.events > 0 {
    tail.remove(0);
  }
  let first_seq = sig.position.events as i64;

  let found = scan_delta(&tail);
  if found.boundary {
    return Err(JobFail::Fallback);
  }
  // The bound inputs of every run the delta names; a run without a usable record cannot be served.
  let mut records: HashMap<String, Option<RunRecord>> = HashMap::new();
  let mut inputs_of: HashMap<String, Vec<String>> = HashMap::new();
  for run in &found.named_runs {
    let record = counted_read(tx.get_run(id, run))?
      .and_then(|row| serde_json::from_str::<RunRecord>(&row.doc).ok());
    let Some(record) = record else { return Err(JobFail::Fallback) };
    inputs_of.insert(run.clone(), record.input_event_ids.clone());
    records.insert(run.clone(), Some(record));
  }
  let mut affected: BTreeSet<String> = found.direct.iter().cloned().collect();
  for inputs in inputs_of.values() {
    affected.extend(inputs.iter().cloned());
  }

  let is_task = !(task.boundary_index.is_none() && task.imported_pending_ids.is_empty());
  let confirmed = &task.confirmed_input_ids;
  let candidate = |input: &str| is_task && task.candidate_ids.contains(input);

  // The rows the delta's own events state.
  let mut written: HashSet<String> = HashSet::new();
  let mut upserts: Vec<MessageRow> = Vec::new();
  for (index, event) in tail.iter().enumerate() {
    let event = event.as_ref();
    let Some((mut row, input)) = message_row_static(id, first_seq + index as i64, event) else {
      continue;
    };
    let row_id = row.id.clone();
    let kind = event.get("type").and_then(CompactValue::as_str).unwrap_or_default();
    row.state = row_state(input, &row_id, confirmed, &candidate).to_string();
    row.run_id = if input {
      bounded_holder(
        tx,
        id,
        &row_id,
        None,
        &found.named_runs,
        &inputs_of,
        &mut records,
        &state.runs,
      )?
    } else {
      event_run_id(event, kind)
    };
    row.delivered_run = found.delivered.get(&row_id).cloned();
    written.insert(row_id);
    upserts.push(row);
  }

  // The stored rows whose changeable columns the delta can move.
  affected.retain(|input| !written.contains(input));
  for input in affected {
    let Some(mut row) = counted_read(tx.get_message(id, &input))? else { continue };
    let Some(found_event) = task.events_by_id.find_event(&input) else { continue };
    let is_input = admits_input(found_event.as_ref());
    let state_text = row_state(is_input, &input, confirmed, &candidate);
    let run_id = if is_input {
      bounded_holder(
        tx,
        id,
        &input,
        Some(&row),
        &found.named_runs,
        &inputs_of,
        &mut records,
        &state.runs,
      )?
    } else {
      row.run_id.clone()
    };
    let delivered_run = found.delivered.get(&input).cloned().or_else(|| row.delivered_run.clone());
    if state_text != row.state || run_id != row.run_id || delivered_run != row.delivered_run {
      row.state = state_text.to_string();
      row.run_id = run_id;
      row.delivered_run = delivered_run;
      upserts.push(row);
    }
  }

  // The facts of the runs the delta names, where they moved.
  for run in &found.named_runs {
    let Some(mut row) = counted_read(tx.get_run(id, run))? else { continue };
    let facts = run_facts(run, task, &state.runs).to_string();
    if row.facts != facts {
      row.facts = facts;
      counted_write(tx.upsert_run(&row))?;
    }
  }

  // The session row: facts and the log's mark always move with a fact line; the signature's marks
  // exchange the log's share and its position moves to the snapshot's.
  let mut marks = sig.marks;
  session.facts = session_facts(task);
  if !decides {
    marks ^= mark_part("log:", &session.log_sig) ^ mark_part("log:", &Some(mark));
    session.log_sig = Some(mark);
  }
  session.msg_sig = Some(message_sig_text(&position, marks));
  counted_write(tx.upsert_session(&session))?;
  for row in &upserts {
    counted_write(tx.upsert_message(row))?;
  }
  Ok(())
}

/// The record job inside its transaction: `run.doc` and its mark, and the holder of the inputs the
/// stored and the new record name. A case that needs the whole run set leaves a run note, whose pass
/// derives exactly this.
fn run_job(
  tx: &mut Tx<'_>,
  id: &str,
  run: &str,
  doc: &str,
  mark: FileMark,
  decides: bool,
) -> JobResult {
  let session = counted_read(tx.get_session(id))?;
  let stored = counted_read(tx.get_run(id, run))?;
  let old_record = stored.as_ref().and_then(|row| serde_json::from_str::<RunRecord>(&row.doc).ok());
  let old_file_sig = stored.as_ref().map(|row| row.file_sig);
  let (mut row, mark) = if decides {
    // The document is owed before anything that can fall back.
    let mut row = stored.unwrap_or_else(|| RunRow::new(run, id, doc, "{}"));
    let due = due_mark(row.file_sig);
    row.doc = doc.to_string();
    row.file_sig = Some(due);
    counted_write(tx.upsert_run(&row))?;
    (row, due)
  } else {
    (stored.ok_or(JobFail::Fallback)?, mark)
  };
  let Some(mut session) = session else {
    return Err(JobFail::Fallback);
  };
  let Ok(new_record) = serde_json::from_str::<RunRecord>(doc) else {
    return Err(JobFail::Fallback);
  };
  let facts = stored_run_facts(&row.facts, run);

  let mut inputs: BTreeSet<String> = BTreeSet::new();
  if let Some(old) = &old_record {
    inputs.extend(old.input_event_ids.iter().cloned());
  }
  inputs.extend(new_record.input_event_ids.iter().cloned());
  let mut upserts: Vec<MessageRow> = Vec::new();
  let mut records: HashMap<String, Option<RunRecord>> = HashMap::new();
  for input in inputs {
    let Some(mut message) = counted_read(tx.get_message(id, &input))? else { continue };
    let holds = new_record.input_event_ids.iter().any(|bound| bound == &input)
      && run_holds_inputs(&new_record, &facts).map_err(|_| JobFail::Fallback)?;
    let mut search = false;
    let holder = match message.run_id.as_deref() {
      Some(held) if held == run => {
        let went_down =
          old_record.as_ref().is_some_and(|old| holder_key(&new_record) < holder_key(old));
        search = !holds || went_down;
        message.run_id.clone()
      }
      Some(held) if holds => {
        if !records.contains_key(held) {
          let record = counted_read(tx.get_run(id, held))?
            .and_then(|row| serde_json::from_str::<RunRecord>(&row.doc).ok());
          records.insert(held.to_string(), record);
        }
        match records.get(held).and_then(Option::as_ref) {
          Some(other) if holder_key(&new_record) < holder_key(other) => message.run_id.clone(),
          Some(_) => Some(run.to_string()),
          None => {
            search = true;
            None
          }
        }
      }
      None if holds => Some(run.to_string()),
      _ => message.run_id.clone(),
    };
    if search {
      return Err(JobFail::Fallback);
    }
    if holder != message.run_id {
      message.run_id = holder;
      upserts.push(message);
    }
  }

  // Already written above when the database decides.
  if row.doc != doc || row.file_sig != Some(mark) {
    row.doc = doc.to_string();
    row.file_sig = Some(mark);
    counted_write(tx.upsert_run(&row))?;
  }
  if let Some(mut sig) = session.msg_sig.as_deref().and_then(parse_message_sig) {
    // A run with no row had no share in the hash.
    if let Some(old_file_sig) = old_file_sig {
      sig.marks ^= run_mark_part(run, &old_file_sig);
    }
    sig.marks ^= run_mark_part(run, &Some(mark));
    let text = message_sig_text(&sig.position, sig.marks);
    if session.msg_sig.as_deref() != Some(text.as_str()) {
      session.msg_sig = Some(text);
      counted_write(tx.upsert_session(&session))?;
    }
  }
  for message in &upserts {
    counted_write(tx.upsert_message(message))?;
  }
  Ok(())
}

/// The metadata job inside its transaction: `session.doc` and its mark.
fn meta_job(tx: &mut Tx<'_>, id: &str, doc: &str, mark: FileMark, decides: bool) -> JobResult {
  let stored = counted_read(tx.get_session(id))?;
  crate::metadata::SessionMetadata::from_json(doc, Some(id)).map_err(|_| JobFail::Fallback)?;
  let Some(mut session) = stored else {
    if decides {
      // A row for the owed document alone. It has no `msg_sig`, so the pass reads the session whole.
      let mut row = SessionRow::new(id, doc, "{}");
      row.meta_sig = Some(due_mark(None));
      counted_write(tx.upsert_session(&row))?;
    }
    return Err(JobFail::Fallback);
  };
  let mark = if decides { due_mark(session.meta_sig) } else { mark };
  if session.doc == doc && session.meta_sig == Some(mark) {
    return Ok(());
  }
  if let Some(mut sig) = session.msg_sig.as_deref().and_then(parse_message_sig) {
    sig.marks ^= mark_part("meta:", &session.meta_sig) ^ mark_part("meta:", &Some(mark));
    session.msg_sig = Some(message_sig_text(&sig.position, sig.marks));
  }
  session.doc = doc.to_string();
  session.meta_sig = Some(mark);
  counted_write(tx.upsert_session(&session))?;
  Ok(())
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::io::Write;

  use charliebot_state_db::{FileMark, StateReader};
  use serde_json::json;

  use crate::Store;
  use crate::state_messages::work;
  use crate::store::test_support::{make_test_store, write_manager_session};
  use crate::test_doubles::blank_run_record;

  const SESSION: &str = "s";

  /// A barrier write on the shared handle: it answers after every job ahead of it has committed.
  fn barrier(store: &crate::Store) {
    store.state_db().unwrap().write(|_| Ok(())).unwrap();
  }

  /// The row work the writer thread counted since the last take, read through a barrier write that
  /// runs on that thread after every job ahead of it.
  fn job_work(store: &Store) -> work::Work {
    store.state_db().unwrap().write(|_| Ok(work::take())).unwrap()
  }

  /// A session with `messages` waiting inputs and `runs` run records, its rows derived and its
  /// caches warm, so each measured write queues its job instead of a note.
  fn seeded(id: &str, messages: usize, runs: usize) -> (tempfile::TempDir, Store) {
    let (home, store) = make_test_store();
    write_manager_session(&store, id);
    fs::create_dir_all(store.chat_events_path(id).parent().unwrap()).unwrap();
    let mut file =
      fs::OpenOptions::new().create(true).append(true).open(store.chat_events_path(id)).unwrap();
    writeln!(
      file,
      r#"{{"id":"tc","type":"task_created","actor":"system","timestamp":"2020-01-01T00:00:00Z"}}"#
    )
    .unwrap();
    for index in 0..messages {
      writeln!(
        file,
        r#"{{"id":"m{index}","type":"user","content":"made up","actor":"user","timestamp":"2020-01-01T00:00:01Z"}}"#
      )
      .unwrap();
    }
    for run in 0..runs {
      let run_id = format!("r{run}");
      let mut record = blank_run_record(id, &run_id);
      if run == 0 {
        record.input_event_ids = vec!["m0".to_string()];
      }
      let path = store.run_metadata_path(id, &run_id);
      fs::create_dir_all(path.parent().unwrap()).unwrap();
      fs::write(path, crate::run_records::run_record_text(&record)).unwrap();
    }
    let _ = store.get_session_cached_or_read_sync(id).unwrap();
    let _ = store.load_chat_events_sync(id).unwrap();
    let _ = store.node_state(id).unwrap();
    store.sync_state(|| false).unwrap();
    store.drain_state_notes_through(&store);
    (home, store)
  }

  /// One lines job (a `run_finished` naming a run and its input), one record job (a rewrite binding
  /// the same input) and one metadata job (a rename), each drained before the next is queued.
  async fn measured_writes(store: &Store, id: &str) -> [work::Work; 3] {
    let _ = job_work(store);
    store
      .append_chat_event(
        id,
        json!({"type": "run_finished", "run_id": "r0", "outcome": "success", "input_event_ids": ["m0"]}),
      )
      .await
      .unwrap();
    let lines = job_work(store);
    assert!(!store.state_live.has_notes(), "the lines job queued instead of a note");
    let mut record = blank_run_record(id, "r0");
    record.input_event_ids = vec!["m0".to_string()];
    record.backend = Some("test-backend".to_string());
    store.write_run_record(id, &record).unwrap();
    let record = job_work(store);
    assert!(!store.state_live.has_notes(), "the record job queued instead of a note");
    let mut meta = store.read_metadata_fresh(id).unwrap().unwrap();
    meta.name = "renamed".to_string();
    store.save_metadata_locked(&mut meta, true).unwrap();
    let metadata = job_work(store);
    assert!(!store.state_live.has_notes(), "the metadata job queued instead of a note");
    [lines, record, metadata]
  }

  /// The counted work of each job is the same for a small session and a large one: a job reads and
  /// writes only what its change names, never the session's runs or messages.
  #[tokio::test]
  async fn one_change_writes_the_same_work_at_any_size() {
    let (_small_home, small) = seeded("small", 50, 5);
    let small = measured_writes(&small, "small").await;
    let (_large_home, large) = seeded("large", 500, 50);
    let large = measured_writes(&large, "large").await;
    assert_eq!(small, large);
  }

  /// The same measure at the acceptance sizes; past the unit-test time limit.
  #[tokio::test]
  #[ignore = "integration"]
  async fn one_change_writes_the_same_work_at_acceptance_sizes() {
    let (_small_home, small) = seeded("small", 50, 5);
    let small = measured_writes(&small, "small").await;
    let (_large_home, large) = seeded("large", 5_000, 2_000);
    let large = measured_writes(&large, "large").await;
    assert_eq!(small, large);
  }

  /// Writes from several threads each queue their job: one writer's hold of the handle costs no
  /// other writer its job.
  #[test]
  fn concurrent_writes_each_queue_their_job() {
    let ids = ["a", "b", "c", "d"];
    let (_home, store) = make_test_store();
    for id in ids {
      write_manager_session(&store, id);
      store.write_run_record(id, &blank_run_record(id, "r")).unwrap();
    }
    store.sync_state(|| false).unwrap();
    store.drain_state_notes_through(&store);
    let path = store.run_metadata_path("a", "r");
    let mark = FileMark::of(&path).unwrap().unwrap();
    let start = std::sync::Barrier::new(ids.len());
    std::thread::scope(|scope| {
      for id in ids {
        let store = &store;
        let start = &start;
        scope.spawn(move || {
          let doc = crate::run_records::run_record_text(&blank_run_record(id, "r"));
          start.wait();
          for _ in 0..100 {
            store.queue_state_run(id, "r", doc.clone(), mark);
          }
        });
      }
    });
    barrier(&store);
    assert!(!store.state_live.has_notes(), "a write left a note instead of its job");
  }

  /// Two snapshots of one session whose jobs queue newest first end with the newer state: the older
  /// one ends before the stored position and writes nothing.
  #[tokio::test]
  async fn an_older_snapshot_queued_last_writes_nothing() {
    let (_home, store) = seeded(SESSION, 1, 0);
    // With the queue taken away the appends only note, so each snapshot is left for the test to queue.
    let queue = store.state_queue.lock().unwrap().take();
    let mut snapshots = Vec::new();
    for id in ["n1", "n2"] {
      let event = json!({"id": id, "type": "user", "actor": "user", "content": "made up"});
      store.append_chat_event(SESSION, event).await.unwrap();
      let mark = FileMark::of(&store.chat_events_path(SESSION)).unwrap().unwrap();
      snapshots.push((store.node_state(SESSION).unwrap(), mark));
    }
    let _ = store.state_live.take();
    *store.state_queue.lock().unwrap() = queue;
    for (state, mark) in snapshots.into_iter().rev() {
      store.queue_state_job(
        SESSION,
        move |tx| super::lines_job(tx, SESSION, &state, mark, false),
        |state_live| state_live.note_session(SESSION),
      );
    }
    barrier(&store);
    assert!(!store.state_live.has_notes(), "a job fell back to a note");
    assert!(store.check_state().unwrap());
  }

  /// A job the database refuses leaves a note, the operator gets one report, and the rows equal the
  /// files once the fault ends. The fault is a second connection holding the write lock past the
  /// writer's busy wait.
  #[test]
  #[ignore = "integration"]
  fn a_refused_job_leaves_a_note_and_one_report() {
    let (home, store) = make_test_store();
    write_manager_session(&store, SESSION);
    let mut record = blank_run_record(SESSION, "r");
    store.write_run_record(SESSION, &record).unwrap();
    store.sync_state(|| false).unwrap();
    store.drain_state_notes_through(&store);
    let faults = store.take_state_fault_receiver().unwrap();
    let blocker = rusqlite::Connection::open(home.path().join("state.sqlite3")).unwrap();
    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
    for backend in ["first", "second"] {
      record.backend = Some(backend.to_string());
      store.write_run_record(SESSION, &record).unwrap();
    }
    // The report comes once the writer's busy wait runs out, after the jobs' notes.
    let mut faults = faults;
    let report = faults.blocking_recv().unwrap();
    assert!(store.state_live.has_notes(), "the refused job left no note");
    assert!(report.contains("write failed"), "{report}");
    blocker.execute_batch("ROLLBACK").unwrap();
    store.drain_state_notes_through(&store);
    assert!(store.check_state().unwrap());
    assert!(faults.try_recv().is_err(), "a second report");
  }

  fn message_rows(home: &std::path::Path) -> Vec<charliebot_state_db::MessageRow> {
    StateReader::open(home.join("state.sqlite3")).unwrap().session_messages(SESSION).unwrap()
  }

  /// A fact line appended through the funnel queues its job under the event-cache lock: the barrier
  /// alone lands its row, with no note left for the pass. A boundary line the job cannot serve
  /// bounded goes back to the notes, and so does the line after one that changed no row: the pass
  /// moves the stored position with the first row it writes.
  #[tokio::test]
  async fn a_fact_line_queues_its_job() {
    let (home, store) = make_test_store();
    write_manager_session(&store, SESSION);
    fs::create_dir_all(store.chat_events_path(SESSION).parent().unwrap()).unwrap();
    let _ = store.get_session_cached_or_read_sync(SESSION).unwrap();
    let _ = store.load_chat_events_sync(SESSION).unwrap();
    let _ = store.node_state(SESSION).unwrap();
    store.sync_state(|| false).unwrap();
    store
      .append_chat_event(SESSION, json!({"type": "task_created", "actor": "system"}))
      .await
      .unwrap();
    store.drain_state_notes_through(&store);
    let user = json!({"type": "user", "actor": "user", "content": "made up"});
    store.append_chat_event(SESSION, user.clone()).await.unwrap();
    store.drain_state_notes_through(&store);
    store.append_chat_event(SESSION, user).await.unwrap();
    barrier(&store);
    assert!(!store.state_live.has_notes(), "the lines job fell back to a note");
    let rows = message_rows(home.path());
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[1].state, "waiting");
  }

  /// Chat content queues nothing: the position moves with the next fact line's job.
  #[tokio::test]
  async fn chat_content_queues_nothing() {
    let (home, store) = make_test_store();
    write_manager_session(&store, SESSION);
    fs::create_dir_all(store.chat_events_path(SESSION).parent().unwrap()).unwrap();
    let _ = store.get_session_cached_or_read_sync(SESSION).unwrap();
    let _ = store.load_chat_events_sync(SESSION).unwrap();
    let _ = store.node_state(SESSION).unwrap();
    store.sync_state(|| false).unwrap();
    store
      .append_chat_event(SESSION, json!({"type": "assistant", "content": "made up"}))
      .await
      .unwrap();
    assert!(!store.state_live.has_notes());
    barrier(&store);
    assert!(message_rows(home.path()).is_empty());
    store
      .append_chat_event(SESSION, json!({"type": "user", "actor": "user", "content": "made up"}))
      .await
      .unwrap();
    assert!(!store.state_live.has_notes());
    barrier(&store);
    assert_eq!(message_rows(home.path()).len(), 1);
  }

  /// A record write queues its job: with the run row stored, the barrier alone lands the new doc.
  /// A run with no row yet goes back to the notes, whose pass derives it.
  #[tokio::test]
  async fn a_record_write_queues_its_job() {
    let (home, store) = make_test_store();
    write_manager_session(&store, SESSION);
    fs::create_dir_all(store.chat_events_path(SESSION).parent().unwrap()).unwrap();
    let _ = store.get_session_cached_or_read_sync(SESSION).unwrap();
    let _ = store.load_chat_events_sync(SESSION).unwrap();
    let _ = store.node_state(SESSION).unwrap();
    store.sync_state(|| false).unwrap();
    let mut record = crate::test_doubles::blank_run_record(SESSION, "r");
    store.write_run_record(SESSION, &record).unwrap();
    store.drain_state_notes_through(&store);
    record.backend = Some("test-backend".to_string());
    store.state_live_written.lock().unwrap().clear();
    store.write_run_record(SESSION, &record).unwrap();
    assert!(!store.state_live.has_notes(), "the record job queued instead of a note");
    barrier(&store);
    let reader = StateReader::open(home.path().join("state.sqlite3")).unwrap();
    let row = reader.get_run(SESSION, "r").unwrap().expect("the run row");
    assert!(row.doc.contains("test-backend"), "{}", row.doc);
    assert!(
      store.state_live_written.lock().unwrap().contains(SESSION),
      "the import check exempts it"
    );
  }
}

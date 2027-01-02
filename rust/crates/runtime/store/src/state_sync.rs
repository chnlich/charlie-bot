//! File snapshots shared by the startup import and the read-only audit.
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use charliebot_core::{event_types, fsutil};
use charliebot_state_db::{
  FILE_NAME, FileMark, MessageRow, RunRow, SessionRow, StateDb, StateReader, rows_digest,
};
use serde_json::{Value, json};
use time::OffsetDateTime;

use crate::lock::lock;
use crate::message_sig::{MessagePosition, marks_hash, message_sig_text, parse_message_sig};
use crate::state_messages::{self};
use crate::{
  FileIdentity, Store, layout, metadata::SessionMetadata, run_facts::RunFacts, task_tree::TaskFacts,
};

#[derive(Clone, Default, PartialEq)]
pub(crate) struct Marks {
  pub(crate) meta: Option<FileMark>,
  pub(crate) log: Option<FileMark>,
  pub(crate) dir: Option<FileMark>,
  pub(crate) runs: BTreeMap<String, FileMark>,
}
#[derive(Default)]
pub(crate) struct Rows {
  pub(crate) session: Option<SessionRow>,
  pub(crate) runs: BTreeMap<String, RunRow>,
  pub(crate) messages: BTreeMap<String, MessageRow>,
}

fn directories(path: &Path) -> Result<BTreeSet<String>> {
  let entries = match fs::read_dir(path) {
    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
    other => other?,
  };
  let mut ids = BTreeSet::new();
  for entry in entries {
    let entry = entry?;
    // A name that is not UTF-8 cannot be a session or run id; the server's own listings read it lossy and find no
    // record under it either, so the sync skips it the same way.
    if entry.file_type()?.is_dir()
      && let Ok(name) = entry.file_name().into_string()
    {
      ids.insert(name);
    }
  }
  Ok(ids)
}

/// Sync every directory from the one that holds `path` up to `top`, so that the entry of `path` is on disk.
pub(crate) fn sync_directories(path: &Path, top: &Path) -> Result<()> {
  for directory in path.ancestors().skip(1).take_while(|directory| directory.starts_with(top)) {
    File::open(directory)
      .and_then(|file| file.sync_all())
      .with_context(|| format!("syncing {}", directory.display()))?;
  }
  Ok(())
}

/// How often the walk reads a session whose files move under the read.
const WALK_READ_TRIES: usize = 4;

impl Store {
  pub(crate) fn state_marks(&self, id: &str) -> Result<Marks> {
    let meta = FileMark::of(&self.metadata_path(id))?;
    if meta.is_none() {
      return Ok(Marks::default());
    }
    let path = layout::runs_dir(&self.session_dir(id));
    let mut marks = Marks {
      meta,
      log: FileMark::of(&self.chat_events_path(id))?,
      dir: FileMark::of(&path)?,
      ..Default::default()
    };
    for run in directories(&path)? {
      if let Some(mark) = FileMark::of(&self.run_metadata_path(id, &run))? {
        marks.runs.insert(run, mark);
      }
    }
    Ok(marks)
  }

  /// The rows the session's files state. `with_messages` derives the message rows too; a caller that
  /// only needs the session and run rows — or whose stored `msg_sig` already matches — passes false.
  pub(crate) fn file_rows(&self, id: &str, marks: &Marks, with_messages: bool) -> Result<Rows> {
    if marks.meta.is_none() {
      return Ok(Rows::default());
    }
    let path = self.metadata_path(id);
    let doc = fs::read_to_string(&path)?;
    let meta = SessionMetadata::from_json(&doc, Some(&path.to_string_lossy()))?;
    let (node, runs) = match FileIdentity::read(&self.chat_events_path(id))? {
      Some(identity) => {
        let scan = self.scan_prefix(id, identity, false)?.context("log changed during scan")?;
        (scan.facts(), scan.runs())
      }
      None if meta.archive_offset > 0 => {
        let offset = meta.archive_offset as usize;
        let archive = self.scan_archive_events(id, offset)?;
        let (facts, runs) =
          crate::task_tree::fold_scanned_history(&self.fold_session(id), &archive, &[], offset)?;
        (facts.into(), runs.into())
      }
      None => Default::default(),
    };
    let task = node.task()?;
    let run_rows = self.run_rows(id, marks, task, &runs)?;
    let messages = if with_messages {
      let records = state_messages::records_of(&run_rows);
      state_messages::message_rows(id, task, &runs, &records)?
    } else {
      BTreeMap::new()
    };
    let mut session = session_row(id, doc, task, marks);
    let run_list: Vec<RunRow> = run_rows.values().cloned().collect();
    session.msg_sig =
      Some(message_sig_text(&MessagePosition::of(task), marks_hash(&session, &run_list)));
    Ok(Rows { session: Some(session), runs: run_rows, messages })
  }

  pub(crate) fn run_rows(
    &self,
    id: &str,
    marks: &Marks,
    task: &TaskFacts,
    runs: &RunFacts,
  ) -> Result<BTreeMap<String, RunRow>> {
    let mut rows = BTreeMap::new();
    for (run, mark) in &marks.runs {
      let path = self.run_metadata_path(id, run);
      let doc = fs::read_to_string(&path).with_context(|| path.display().to_string())?;
      ensure!(serde_json::from_str::<Value>(&doc)?.is_object(), "invalid run {run}");
      rows.insert(run.clone(), run_row(id, run, doc, *mark, task, runs));
    }
    Ok(rows)
  }
}

/// The facts one run's row carries, as the JSON object its `facts` column stores.
pub(crate) fn run_facts(run: &str, task: &TaskFacts, runs: &RunFacts) -> Value {
  let mut facts = json!({});
  if let Some(Some(outcome)) = runs.outcomes.get(run) {
    facts["outcome"] = json!(outcome);
  }
  if let Some(seq) = task.run_finish_positions.get(run) {
    facts["finish_seq"] = json!(seq);
  }
  if let Some(reason) = runs.withheld.get(run) {
    facts["withheld"] = json!(reason);
  }
  if let Some(ids) = runs.stop_requests.get(run) {
    let mut ids: Vec<_> = ids.iter().collect();
    ids.sort();
    facts["stop_requests"] = json!(ids);
  }
  facts
}

/// One run row as the file walk and the live writer both build it.
pub(crate) fn run_row(
  id: &str,
  run: &str,
  doc: String,
  mark: FileMark,
  task: &TaskFacts,
  runs: &RunFacts,
) -> RunRow {
  let mut row = RunRow::new(run, id, doc, run_facts(run, task, runs).to_string());
  row.file_sig = Some(mark);
  row
}

/// Give the rows that a background write derived from the files the marks that only a settle step may move: the
/// log's mark, and each due mark. `previous` are the stored rows.
pub(crate) fn keep_owed_marks<'a>(
  previous: Option<&SessionRow>,
  previous_run: impl Fn(&str) -> Option<FileMark> + 'a,
  rows: &mut Rows,
) {
  for (id, run) in &mut rows.runs {
    if let Some(mark) = previous_run(id).filter(|mark| mark.copy_due) {
      run.file_sig = Some(mark);
    }
  }
  let Some(session) = rows.session.as_mut() else { return };
  // A row that names no length yet takes the log's mark, which the caller has synced.
  session.log_sig = previous.and_then(|row| row.log_sig).or(session.log_sig);
  if let Some(mark) = previous.and_then(|row| row.meta_sig).filter(|mark| mark.copy_due) {
    session.meta_sig = Some(mark);
  }
  if let Some(sig) = session.msg_sig.as_deref().and_then(parse_message_sig) {
    let runs: Vec<_> = rows.runs.values().cloned().collect();
    session.msg_sig = Some(message_sig_text(&sig.position, marks_hash(session, &runs)));
  }
}

/// The `facts` text a session row stores: the task state and the two flags a lines job rewrites.
pub(crate) fn session_facts(task: &TaskFacts) -> String {
  let mut facts = json!({"state":task.task_state});
  if task.page_handed_over {
    facts["page_handed_over"] = json!(true);
  }
  if task.user_spoke_after_page {
    facts["user_spoke_after_page"] = json!(true);
  }
  facts.to_string()
}

pub(crate) fn session_row(id: &str, doc: String, task: &TaskFacts, marks: &Marks) -> SessionRow {
  let mut row = SessionRow::new(id, doc, session_facts(task));
  row.meta_sig = marks.meta;
  row.log_sig = marks.log;
  row.runs_sig = marks.dir;
  row
}

impl Rows {
  /// Whether the message rows are complete for the marks the rows hold: `msg_sig` was written under
  /// them. Lines that came later are the live writer's to cover.
  fn messages_complete(&self) -> bool {
    self.session.as_ref().is_some_and(|session| {
      let runs: Vec<RunRow> = self.runs.values().cloned().collect();
      session
        .msg_sig
        .as_deref()
        .and_then(parse_message_sig)
        .is_some_and(|sig| sig.marks == marks_hash(session, &runs))
    })
  }

  /// Whether the rows are complete for the files `m` marks: the message rows are complete, and the marks
  /// the rows hold are the files' marks.
  fn agrees(&self, m: &Marks) -> bool {
    self
      .session
      .as_ref()
      .is_some_and(|s| s.meta_sig == m.meta && s.log_sig == m.log && s.runs_sig == m.dir)
      && self.messages_complete()
      && self.runs.len() == m.runs.len()
      && self.runs.iter().all(|(id, r)| r.file_sig.as_ref() == m.runs.get(id))
  }

  fn counts(&self) -> [usize; 4] {
    [
      usize::from(self.session.is_some()),
      self.runs.len(),
      usize::from(self.session.as_ref().is_some_and(|s| {
        serde_json::from_str::<Value>(&s.facts).is_ok_and(|v| v["state"] == "open")
      })),
      self.messages.len(),
    ]
  }

  /// `complete` is [`Rows::messages_complete`] for these stored rows.
  fn compare(
    &self,
    id: &str,
    file: &Rows,
    complete: bool,
    lines: &mut Vec<String>,
    pending: &mut Vec<String>,
  ) {
    compare(
      &format!("session {id}"),
      self.session.as_ref().map(|s| (&s.doc, &s.facts)),
      file.session.as_ref().map(|s| (&s.doc, &s.facts)),
      lines,
    );
    for run in self.runs.keys().chain(file.runs.keys()).collect::<BTreeSet<_>>() {
      compare(
        &format!("run {id}/{run}"),
        self.runs.get(run).map(|r| (&r.doc, &r.facts)),
        file.runs.get(run).map(|r| (&r.doc, &r.facts)),
        lines,
      );
    }
    // Rows whose `msg_sig` lags their own marks owe a re-derivation, not a difference.
    if self.session.is_some() && !complete {
      pending.push(format!("session {id} messages incomplete"));
      return;
    }
    for message in self.messages.keys().chain(file.messages.keys()).collect::<BTreeSet<_>>() {
      compare_message(
        &format!("message {message}"),
        self.messages.get(message),
        file.messages.get(message),
        lines,
      );
    }
  }
}

/// One message difference per changed column, on lines that start with `message `.
fn compare_message(
  label: &str,
  row: Option<&MessageRow>,
  file: Option<&MessageRow>,
  lines: &mut Vec<String>,
) {
  let (Some(row), Some(file)) = (row, file) else {
    // A row that the files no longer state and that still owes its line is no difference.
    let owed = file.is_none() && row.is_some_and(|row| !row.text.is_empty());
    if row.is_some() != file.is_some() && !owed {
      lines.push(format!("{label} row={} file={}", row.is_some(), file.is_some()));
    }
    return;
  };
  // `text` is what the log can still lose, which no file states.
  let fields: [(&str, String, String); 10] = [
    ("seq", row.seq.to_string(), file.seq.to_string()),
    ("kind", row.kind.clone(), file.kind.clone()),
    (event_types::REQUEST_ID, opt(&row.request_id), opt(&file.request_id)),
    ("state", row.state.clone(), file.state.clone()),
    (event_types::RUN_ID, opt(&row.run_id), opt(&file.run_id)),
    ("delivered_run", opt(&row.delivered_run), opt(&file.delivered_run)),
    (
      event_types::NO_WAKE,
      opt(&row.no_wake.map(|flag| flag.to_string())),
      opt(&file.no_wake.map(|flag| flag.to_string())),
    ),
    ("place", opt(&row.place), opt(&file.place)),
    ("digest", row.digest.clone(), file.digest.clone()),
    ("data", row.data.clone(), file.data.clone()),
  ];
  for (name, row_value, file_value) in fields {
    if row_value != file_value {
      lines.push(format!("{label} {name} row={row_value:?} file={file_value:?}"));
    }
  }
}

fn opt(value: &Option<String>) -> String {
  value.clone().unwrap_or_else(|| "-".to_string())
}

/// Write the message rows `current` changes against the stored `previous`, upserting each row that
/// differs and deleting each the derivation no longer holds. The import's flush and `state copy`'s
/// kept-file re-import share it, so a session's message rows land the same way everywhere.
pub(crate) fn write_message_diff(
  tx: &mut charliebot_state_db::Tx<'_>,
  session_id: &str,
  previous: &[MessageRow],
  current: &BTreeMap<String, MessageRow>,
) -> charliebot_state_db::Result<()> {
  let previous_by_id: BTreeMap<&str, &MessageRow> =
    previous.iter().map(|message| (message.id.as_str(), message)).collect();
  for (id, row) in current {
    if previous_by_id.get(id.as_str()).copied() != Some(row) {
      tx.upsert_message(row)?;
    }
  }
  for old in previous {
    if !current.contains_key(old.id.as_str()) && old.text.is_empty() {
      tx.delete_message(session_id, &old.id)?;
    }
  }
  Ok(())
}
type Document<'a> = (&'a String, &'a String);
fn compare(label: &str, row: Option<Document>, file: Option<Document>, lines: &mut Vec<String>) {
  let (Some((a, x)), Some((b, y))) = (row, file) else {
    if row == file {
      return;
    }
    lines.push(format!("{label} row={row:?} file={file:?}"));
    return;
  };
  if a != b {
    doc_diff(label, a, b, lines);
  }
  let facts = |s: &str| serde_json::from_str::<BTreeMap<String, Value>>(s);
  let (Ok(x), Ok(y)) = (facts(x), facts(y)) else {
    lines.push(format!("{label} facts row={x:?} file={y:?}"));
    return;
  };
  for k in x.keys().chain(y.keys()).collect::<BTreeSet<_>>() {
    if x.get(k) != y.get(k) {
      lines.push(format!("{label} {k} row={:?} file={:?}", x.get(k), y.get(k)));
    }
  }
}

/// The `doc` difference of `label`, one line per JSON key whose values differ, each value cut to 200 characters.
/// Two documents that parse to the same JSON differ only in bytes, and the line says so.
fn doc_diff(label: &str, row: &str, file: &str, lines: &mut Vec<String>) {
  let clip = |text: &str| -> String {
    if text.chars().count() > 200 {
      format!("{}...", text.chars().take(200).collect::<String>())
    } else {
      text.to_string()
    }
  };
  let (Ok(a), Ok(b)) = (serde_json::from_str::<Value>(row), serde_json::from_str::<Value>(file))
  else {
    lines.push(format!("{label} doc row={} file={}", clip(row), clip(file)));
    return;
  };
  let mut diffs = Vec::new();
  doc_value_diffs("$", &a, &b, &mut diffs);
  if diffs.is_empty() {
    lines.push(format!("{label} doc differs only in bytes"));
    return;
  }
  for (path, left, right) in diffs {
    lines.push(format!("{label} doc {path} row={left} file={right}"));
  }
}

/// Collect `(path, left, right)` for every JSON value that differs between `a` and `b`, recursing into objects.
fn doc_value_diffs(path: &str, a: &Value, b: &Value, diffs: &mut Vec<(String, String, String)>) {
  let clip = |value: &Value| -> String {
    let text = match value {
      Value::String(text) => text.clone(),
      other => other.to_string(),
    };
    if text.chars().count() > 200 {
      format!("{}...", text.chars().take(200).collect::<String>())
    } else {
      text
    }
  };
  if a == b {
    return;
  }
  if let (Value::Object(a), Value::Object(b)) = (a, b) {
    for key in a.keys().chain(b.keys()).collect::<BTreeSet<_>>() {
      let child = format!("{path}.{key}");
      match (a.get(key), b.get(key)) {
        (Some(left), Some(right)) => doc_value_diffs(&child, left, right, diffs),
        (left, right) => diffs.push((
          child,
          left.map_or_else(|| "<absent>".to_string(), clip),
          right.map_or_else(|| "<absent>".to_string(), clip),
        )),
      }
    }
    return;
  }
  diffs.push((path.to_string(), clip(a), clip(b)));
}

struct Update {
  id: String,
  previous: Rows,
  current: Rows,
}

fn flush(db: &StateDb, batch: &mut Vec<Update>) -> Result<Vec<(String, Option<Rows>)>> {
  if batch.is_empty() {
    return Ok(Vec::new());
  }
  let updates = std::mem::take(batch);
  let written = db.write(move |tx| {
    let mut written = Vec::new();
    for Update { id, previous, current } in updates {
      // A live writer that committed since the scan owns the newer snapshot. Every writer of message
      // rows stamps `msg_sig`, so an equal session row shows that nobody changed them.
      let stored = tx.get_session(&id)?;
      let runs = tx.session_runs(&id)?;
      let stored_messages = tx.session_messages(&id)?;
      if stored != previous.session
        || runs.len() != previous.runs.len()
        || runs.iter().any(|run| previous.runs.get(&run.id) != Some(run))
      {
        written.push((id, None));
        continue;
      }
      let Some(session) = &current.session else {
        tx.delete_session(&id)?;
        written.push((id, Some(current)));
        continue;
      };
      tx.upsert_session(session)?;
      for run in runs {
        if !current.runs.contains_key(&run.id) {
          tx.delete_run(&id, &run.id)?;
        }
      }
      for run in current.runs.values() {
        tx.upsert_run(run)?;
      }
      write_message_diff(tx, &id, &stored_messages, &current.messages)?;
      written.push((id, Some(current)));
    }
    Ok(written)
  })?;
  Ok(written)
}

/// Who asks [`Store::state_db_open`] for the handle, which decides what the open may change.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Opener {
  /// The startup comparison, whose import follows its open.
  Comparison,
  LiveWriter,
  /// `state copy`.
  Copy,
}

/// Whether `error`'s chain holds a state-database damage verdict: the walk and the import report their failures
/// as `anyhow::Error`, so the typed [`charliebot_state_db::Error`] is found down the source chain.
pub(crate) fn state_db_damage(error: &anyhow::Error) -> bool {
  error.chain().any(|cause| {
    cause
      .downcast_ref::<charliebot_state_db::Error>()
      .is_some_and(charliebot_state_db::Error::is_damage)
  })
}

/// Whether `name` is a set-aside state database file: `state.sqlite3`, `state.sqlite3-wal` or
/// `state.sqlite3-shm` followed by `.` and a `YYYYMMDDTHHMMSSZ` stamp.
fn is_state_db_set_aside(name: &str) -> bool {
  let stamp = ["state.sqlite3-wal.", "state.sqlite3-shm.", "state.sqlite3."]
    .iter()
    .find_map(|prefix| name.strip_prefix(prefix));
  stamp.is_some_and(|stamp| {
    stamp.len() == 16
      && stamp.ends_with('Z')
      && stamp[..15].chars().all(|c| c.is_ascii_digit() || c == 'T')
  })
}

impl Store {
  /// The one write handle on `state.sqlite3`, opened on first use and shared by the import, the live writer and
  /// every later call. A failed open is not cached: the next caller tries again. A file SQLite calls damaged is set
  /// aside, the operator is told, and an empty database opens in its place for the import to fill. Only an opener an
  /// import still follows may do that: the startup comparison, or the live writer before the comparison has tried
  /// its own open. A later live writer leaves the file and stops writes, so the next start's comparison rebuilds.
  /// `state copy` never rebuilds, and keeps a `user_version` above this build's own: it settles marks on a
  /// version-2 file without ending the version that owes them. Every other open failure leaves the file where it is.
  pub(crate) fn state_db_open(&self, opener: Opener) -> Result<Arc<StateDb>> {
    if self.state_live.db_halted() {
      return Err(anyhow::anyhow!(
        "state.sqlite3 is damaged; writes to it stopped and the next server start rebuilds it"
      ));
    }
    let mut slot = lock(&self.state_db_slot, "state database slot");
    if let Some(db) = slot.as_ref() {
      return Ok(Arc::clone(db));
    }
    // Read and set under the slot lock, so no live open rebuilds after the comparison's open has failed.
    let rebuild_damaged = match opener {
      Opener::Comparison => {
        self.state_live.set_comparison_tried();
        true
      }
      Opener::LiveWriter => !self.state_live.comparison_tried(),
      Opener::Copy => false,
    };
    let preserve_user_version = opener == Opener::Copy || self.owed.enabled();
    let state_live = Arc::clone(&self.state_live);
    let options = || {
      let state_live = Arc::clone(&state_live);
      charliebot_state_db::OpenOptions {
        on_detached_error: Some(Arc::new(move |error| state_live.detached_error(error))),
        preserve_user_version,
      }
    };
    let path = self.cfg.charliebot_home.join(FILE_NAME);
    let opened = match StateDb::open(&path, options()) {
      Ok(db) => Ok(db),
      Err(error) if rebuild_damaged && error.is_damage() => {
        self.discard_seeded_states();
        let aside = self.set_aside_damaged_state_db()?;
        // The operator hears as the file is set aside, not when the import ends: a stop or a failed import
        // between the two still leaves the message sent. It shares nothing with the fault record.
        self.state_live.rebuilds.report(format!(
          "{FILE_NAME} was damaged and is being filled again from the session files; no session file changed. \
           The old file is at {}. SQLite reported: {error}.",
          aside.display()
        ));
        match StateDb::open(&path, options()) {
          Ok(db) => Ok(db),
          Err(error) => Err(error),
        }
      }
      Err(error) => Err(error),
    };
    let db = Arc::new(opened?);
    *slot = Some(Arc::clone(&db));
    *lock(&self.state_queue, "state database queue") = Some(Arc::clone(&db));
    Ok(db)
  }

  /// The startup comparison's open of the one write handle on `state.sqlite3`.
  pub(crate) fn state_db(&self) -> Result<Arc<StateDb>> {
    self.state_db_open(Opener::Comparison)
  }

  /// Rename `state.sqlite3` and its `-wal`/`-shm` sidecars to `<name>.<utc stamp>` names — the stamp is the
  /// rebuild's UTC time — then drop every older set-aside set so only the newest remains. Answers the main
  /// file's set-aside path. Runs under the home's writer fence, so no other holder touches the names.
  fn set_aside_damaged_state_db(&self) -> Result<PathBuf> {
    let stamp = format!("{}Z", charliebot_core::timefmt::compact_utc(OffsetDateTime::now_utc()));
    let home = &self.cfg.charliebot_home;
    let mut aside = None;
    // Sidecars first, the main file last: a failure part-way leaves the live names on the damaged file, so a
    // retry sets the same set aside again.
    for suffix in ["-wal", "-shm", ""] {
      let live = home.join(format!("{}{suffix}", FILE_NAME));
      if !live.try_exists()? {
        continue;
      }
      let target = home.join(format!("{}{suffix}.{stamp}", FILE_NAME));
      fs::rename(&live, &target).with_context(|| format!("setting aside {}", live.display()))?;
      if suffix.is_empty() {
        aside = Some(target);
      }
    }
    self.prune_state_db_set_asides(home, &stamp)?;
    aside.context("the damaged state database was not there to set aside")
  }

  /// Remove every set-aside state database file but the `stamp` set's, so repeated rebuilds keep only the newest.
  fn prune_state_db_set_asides(&self, home: &Path, stamp: &str) -> Result<()> {
    let keep: BTreeSet<String> =
      ["", "-wal", "-shm"].iter().map(|suffix| format!("{}{suffix}.{stamp}", FILE_NAME)).collect();
    for entry in fs::read_dir(home)? {
      let entry = entry?;
      let name = entry.file_name();
      let Some(name) = name.to_str() else { continue };
      if keep.contains(name) || !is_state_db_set_aside(name) {
        continue;
      }
      fs::remove_file(entry.path())
        .with_context(|| format!("removing {}", entry.path().display()))?;
    }
    Ok(())
  }

  /// Reconcile one startup snapshot on a background thread. The store always serves files. The database handle is
  /// the shared one the live writer also uses, so a live write landing mid-walk is no fault: the finish check
  /// exempts every session a live write touched.
  pub fn sync_state(&self, stop: impl Fn() -> bool) -> Result<()> {
    let result = self.state_db().and_then(|db| {
      let reader = db.reader();
      self.walk_state(&reader, Some(db.as_ref()), &stop)
    });
    // A stopped walk is no verdict: it reports no fault and clears none.
    if stop() {
      return result.map(|_| ());
    }
    match &result {
      Ok(_) => {
        self.state_live.faults.ok();
      }
      Err(error) => {
        if state_db_damage(error) {
          self.state_live.halt_db();
          self.discard_seeded_states();
          self.note_state_fault(format!(
            "state.sqlite3 is damaged ({error:#}); writes to it stopped and the next server start rebuilds it"
          ));
        } else {
          self.note_state_fault(format!("The startup comparison failed: {error:#}"));
        }
      }
    }
    result.map(|_| ())
  }

  /// Audit all documents and facts without refreshing checkpoints or updating marks.
  pub fn check_state(&self) -> Result<bool> {
    let path = self.cfg.charliebot_home.join(FILE_NAME);
    ensure!(path.try_exists()?, "no database at {}", path.display());
    let reader = StateReader::open(path)?;
    ensure!(reader.user_version()? != 0, "state import is incomplete");
    let report = self.walk_state(&reader, None, || false)?;
    for line in &report.differences {
      println!("{line}");
    }
    for line in &report.pending {
      println!("{line}");
    }
    println!(
      "sessions={} runs={} open={} messages={} waiting={} differences={}",
      report.sessions,
      report.runs,
      report.open,
      report.messages,
      report.pending.len(),
      report.differences.len()
    );
    Ok(report.differences.is_empty())
  }

  /// Before a row first names a length of its log: put the log on disk. A log can hold lines that no job owed, as a
  /// new session's creation fact does.
  pub(crate) fn sync_unagreed_log(
    &self,
    id: &str,
    previous: Option<&SessionRow>,
    rows: &Rows,
  ) -> Result<()> {
    let unagreed = previous.is_none_or(|row| row.log_sig.is_none());
    if unagreed && rows.session.as_ref().is_some_and(|row| row.log_sig.is_some()) {
      let path = self.chat_events_path(id);
      fsutil::sync_data(&path)?;
      sync_directories(&path, &self.cfg.sessions_dir())?;
    }
    Ok(())
  }

  fn flush_state(&self, db: &StateDb, batch: &mut Vec<Update>) -> Result<()> {
    // A live delete can find no row before the first insert. Check the files again after commit
    // so even a live pass that needed no database write supersedes the queued snapshot.
    for (id, written) in flush(db, batch)? {
      let settled = written.is_some_and(|rows| {
        self.state_marks(&id).is_ok_and(|marks| {
          if rows.session.is_none() { marks.meta.is_none() } else { rows.agrees(&marks) }
        })
      });
      if !settled {
        self.state_live.note_whole(&id);
      }
    }
    Ok(())
  }

  pub(crate) fn walk_state(
    &self,
    reader: &StateReader,
    db: Option<&StateDb>,
    stop: impl Fn() -> bool,
  ) -> Result<WalkReport> {
    let start = Instant::now();
    let version = reader.user_version()?;
    // An unpublished create's staging directory can hold a session record; the server's listings skip it, so the
    // sync does too.
    let mut ids = directories(&self.cfg.sessions_dir())?;
    ids.retain(|id| !crate::task_tree::is_staging_name(id));
    ids.extend(reader.session_ids()?);
    let active: BTreeSet<_> = reader.unended_runs()?.into_iter().map(|r| r.session_id).collect();
    let mut batch = Vec::new();
    let mut lines = Vec::new();
    let mut pending = Vec::new();
    let mut counts = [0; 4];
    // The finish check verifies each session's stored rows against the digest of what this walk found, so a
    // session a live writer touched mid-walk is exempt rather than counted as lost.
    let collect_expected = db.is_some() && version == 0;
    let mut expected = BTreeMap::new();
    for (i, id) in active.iter().chain(ids.difference(&active)).enumerate() {
      ensure!(
        Path::new(id).file_name().is_some_and(|name| name == id.as_str()),
        "invalid session id {id:?}"
      );
      if i % 32 == 31 {
        std::thread::sleep(Duration::from_millis(5));
      }
      let mut old = Rows::default();
      let mut tries = 0;
      let mut moving = false;
      let mut messages_complete = false;
      let result = loop {
        if stop() {
          return Ok(WalkReport::default());
        }
        let before = self.state_marks(id);
        let (session, runs, _) = reader.session_snapshot(id, false)?;
        old.session = session;
        old.runs = runs.into_iter().map(|r| (r.id.clone(), r)).collect();
        let before = match before {
          Ok(m) => m,
          Err(e) => break Err(e),
        };
        let complete = old.agrees(&before);
        messages_complete = old.messages_complete();
        // A session's stored message rows are read where a check compares them, and where an unfinished
        // import digests them: its finish compares that digest with every stored row.
        if (db.is_none() && messages_complete) || (collect_expected && complete) {
          old.messages =
            reader.session_messages(id)?.into_iter().map(|m| (m.id.clone(), m)).collect();
        }
        // The start fills and repairs each session whose rows do not agree with its files.
        let rows = if db.is_some() && complete {
          Ok(None)
        } else {
          self.file_rows(id, &before, db.is_some() || messages_complete).map(Some)
        };
        match self.state_marks(id) {
          Ok(after) if after != before => {
            tries += 1;
            if tries < WALK_READ_TRIES {
              std::thread::sleep(Duration::from_millis(2));
              continue;
            }
            moving = true;
            break Ok(None);
          }
          Err(e) => break Err(e),
          _ => break rows,
        }
      };
      if moving {
        // The live writer takes a session that is rewritten faster than it can be read.
        if db.is_some() {
          self.state_live.note_whole(id);
        } else {
          lines.push(format!("session {id} files are still changing"));
        }
        continue;
      }
      let (mut rows, unreadable) = match result {
        Ok(rows) => (rows, false),
        Err(e) => {
          if db.is_some() {
            tracing::warn!(session_id = id, error = %e, "state_record_unreadable");
          } else {
            lines.push(format!("session {id} file error={e:#}"));
          }
          (Some(Rows::default()), true)
        }
      };
      let decides = self.owed.enabled();
      if decides && unreadable && db.is_some() {
        // Owed rows are not deleted for a file that cannot be read.
        rows = None;
      }
      if decides
        && db.is_some()
        && let Some(rows) = rows.as_mut()
      {
        self.sync_unagreed_log(id, old.session.as_ref(), rows)?;
        keep_owed_marks(
          old.session.as_ref(),
          |run| old.runs.get(run).and_then(|row| row.file_sig),
          rows,
        );
      }
      for (total, n) in counts.iter_mut().zip(rows.as_ref().unwrap_or(&old).counts()) {
        *total += n;
      }
      if collect_expected {
        let found = rows.as_ref().unwrap_or(&old);
        expected.insert(
          id.clone(),
          rows_digest(found.session.as_ref(), found.runs.values(), found.messages.values()),
        );
      }
      if let Some(rows) = rows {
        if let Some(db) = db {
          batch.push(Update { id: id.clone(), previous: old, current: rows });
          if batch.len() >= 64 {
            self.flush_state(db, &mut batch)?;
          }
        } else if !unreadable {
          old.compare(id, &rows, messages_complete, &mut lines, &mut pending);
        }
      }
    }
    let [sessions, runs, open, messages] = counts;
    let report = WalkReport { sessions, runs, open, messages, differences: lines, pending };
    if let Some(db) = db {
      self.flush_state(db, &mut batch)?;
      if stop() {
        return Ok(WalkReport::default());
      }
      if version == 0 {
        let live_written = Arc::clone(&self.state_live_written);
        let lost = db.write(move |tx| {
          tx.finish_import(&expected, &lock(&live_written, "state live writes"))
        })?;
        ensure!(
          lost.is_empty(),
          "state rows lost in import: {}",
          lost.iter().take(8).cloned().collect::<Vec<_>>().join(", ")
        );
      }
      tracing::info!(
        sessions,
        runs,
        open,
        version,
        elapsed_ms = start.elapsed().as_millis(),
        "state_sync_complete"
      );
    }
    Ok(report)
  }
}

/// What one walk counted and, for a check, every difference it found and every session whose message
/// rows still owe a derivation.
#[derive(Default)]
pub(crate) struct WalkReport {
  sessions: usize,
  runs: usize,
  open: usize,
  messages: usize,
  pub(crate) differences: Vec<String>,
  pending: Vec<String>,
}

#[cfg(test)]
#[path = "state_sync_tests.rs"]
mod tests;

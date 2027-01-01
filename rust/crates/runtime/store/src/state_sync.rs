//! File snapshots shared by the startup import and the read-only audit.
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use charliebot_state_db::{FileMark, RunRow, SessionRow, StateDb, StateReader, rows_digest};
use serde_json::{Value, json};

use crate::lock::lock;
use crate::{
  Store, event_types::FileIdentity, layout, metadata::SessionMetadata, run_facts::RunFacts,
  task_tree::TaskFacts,
};

#[derive(Default, PartialEq)]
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

  pub(crate) fn file_rows(&self, id: &str, marks: &Marks) -> Result<Rows> {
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
    Ok(Rows {
      session: Some(session_row(id, doc, task, marks)),
      runs: self.run_rows(id, marks, task, &runs)?,
    })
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

pub(crate) fn session_row(id: &str, doc: String, task: &TaskFacts, marks: &Marks) -> SessionRow {
  let mut facts = json!({"state":task.task_state});
  if task.page_handed_over {
    facts["page_handed_over"] = json!(true);
  }
  if task.user_spoke_after_page {
    facts["user_spoke_after_page"] = json!(true);
  }
  let mut row = SessionRow::new(id, doc, facts.to_string());
  row.meta_sig = marks.meta;
  row.log_sig = marks.log;
  row.runs_sig = marks.dir;
  row
}

impl Rows {
  fn agrees(&self, m: &Marks) -> bool {
    self
      .session
      .as_ref()
      .is_some_and(|s| s.meta_sig == m.meta && s.log_sig == m.log && s.runs_sig == m.dir)
      && self.runs.len() == m.runs.len()
      && self.runs.iter().all(|(id, r)| r.file_sig.as_ref() == m.runs.get(id))
  }

  fn counts(&self) -> [usize; 3] {
    [
      usize::from(self.session.is_some()),
      self.runs.len(),
      usize::from(self.session.as_ref().is_some_and(|s| {
        serde_json::from_str::<Value>(&s.facts).is_ok_and(|v| v["state"] == "open")
      })),
    ]
  }

  fn compare(&self, id: &str, file: &Rows, lines: &mut Vec<String>) {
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
  }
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
      // A live writer that committed since the scan owns the newer snapshot.
      let stored = tx.get_session(&id)?;
      let runs = tx.session_runs(&id)?;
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
      written.push((id, Some(current)));
    }
    Ok(written)
  })?;
  Ok(written)
}

impl Store {
  /// The one write handle on `state.sqlite3`, opened on first use and shared by the import, the live writer and
  /// every later call. A failed open is not cached: the next caller tries again.
  pub(crate) fn state_db(&self) -> Result<Arc<StateDb>> {
    let mut slot = lock(&self.state_db_slot, "state database slot");
    if let Some(db) = slot.as_ref() {
      return Ok(Arc::clone(db));
    }
    let faults = Arc::clone(&self.state_live.faults);
    let options = charliebot_state_db::OpenOptions {
      on_detached_error: Some(Arc::new(move |error| {
        faults.fault(format!("state.sqlite3 write failed: {error}"))
      })),
    };
    let db = Arc::new(StateDb::open(
      self.cfg.charliebot_home.join(charliebot_state_db::FILE_NAME),
      options,
    )?);
    *slot = Some(Arc::clone(&db));
    Ok(db)
  }

  /// Reconcile one startup snapshot on a background thread. The store always serves files. The database handle is
  /// the shared one the live writer also uses, so a live write landing mid-walk is no fault: the finish check
  /// exempts every session a live write touched.
  pub fn sync_state(&self, stop: impl Fn() -> bool) -> Result<()> {
    let result = self.state_db().and_then(|db| {
      let reader = db.reader();
      self.walk_state(&reader, Some(db.as_ref()), &stop)?;
      Ok(())
    });
    // A stopped walk is no verdict: it reports no fault and clears none.
    if stop() {
      return result;
    }
    match &result {
      Ok(_) => self.state_live.faults.ok(),
      Err(error) => {
        self.note_state_fault(format!("The startup comparison failed: {error:#}"));
      }
    }
    result
  }

  /// Audit all documents and facts without refreshing checkpoints or updating marks.
  pub fn check_state(&self) -> Result<bool> {
    let path = self.cfg.charliebot_home.join("state.sqlite3");
    ensure!(path.try_exists()?, "no database at {}", path.display());
    let reader = StateReader::open(path)?;
    ensure!(reader.user_version()? != 0, "state import is incomplete");
    let report = self.walk_state(&reader, None, || false)?;
    for line in &report.differences {
      println!("{line}");
    }
    println!(
      "sessions={} runs={} open={} differences={}",
      report.sessions,
      report.runs,
      report.open,
      report.differences.len()
    );
    Ok(report.differences.is_empty())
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

  fn walk_state(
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
    let mut counts = [0; 3];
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
      let result = loop {
        if stop() {
          return Ok(WalkReport::default());
        }
        let before = self.state_marks(id);
        let (session, runs) = reader.session_snapshot(id)?;
        old.session = session;
        old.runs = runs.into_iter().map(|r| (r.id.clone(), r)).collect();
        let before = match before {
          Ok(m) => m,
          Err(e) => break Err(e),
        };
        let unchanged = db.is_some() && old.agrees(&before);
        let rows = if unchanged { Ok(None) } else { self.file_rows(id, &before).map(Some) };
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
      let (rows, unreadable) = match result {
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
      for (total, n) in counts.iter_mut().zip(rows.as_ref().unwrap_or(&old).counts()) {
        *total += n;
      }
      if collect_expected {
        let found = rows.as_ref().unwrap_or(&old);
        expected.insert(id.clone(), rows_digest(found.session.as_ref(), found.runs.values()));
      }
      if let Some(rows) = rows {
        if let Some(db) = db {
          batch.push(Update { id: id.clone(), previous: old, current: rows });
          if batch.len() >= 64 {
            self.flush_state(db, &mut batch)?;
          }
        } else if !unreadable {
          old.compare(id, &rows, &mut lines);
        }
      }
    }
    let [sessions, runs, open] = counts;
    let report = WalkReport { sessions, runs, open, differences: lines };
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

/// What one walk counted and, for a check, every difference it found.
#[derive(Default)]
struct WalkReport {
  sessions: usize,
  runs: usize,
  open: usize,
  differences: Vec<String>,
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::store::test_support::make_test_store;

  #[test]
  fn a_queued_snapshot_cannot_replace_a_newer_commit() -> Result<()> {
    let home = tempfile::tempdir()?;
    let db = StateDb::open(home.path().join("state.sqlite3"), Default::default())?;
    let mut pending = vec![Update {
      id: "s".into(),
      previous: Rows::default(),
      current: Rows {
        session: Some(SessionRow::new("s", r#"{"name":"old"}"#, "{}")),
        ..Default::default()
      },
    }];
    db.write(|tx| tx.upsert_session(&SessionRow::new("s", r#"{"name":"new"}"#, "{}")))?;
    assert!(flush(&db, &mut pending)?[0].1.is_none());
    assert_eq!(db.reader().get_session("s")?.unwrap().doc, r#"{"name":"new"}"#);
    Ok(())
  }

  #[test]
  fn a_replaced_record_keeps_its_own_mark_and_converges_on_restart() -> Result<()> {
    let (home, store) = make_test_store();
    let path = store.metadata_path("busy");
    fs::create_dir_all(path.parent().unwrap())?;
    let docs: Vec<_> =
      (1..=30).map(|i| format!(r#"{{"name":"{}","profile":"manager"}}"#, "x".repeat(i))).collect();
    fs::write(&path, &docs[0])?;
    std::thread::scope(|scope| -> Result<()> {
      let writer = scope.spawn(|| -> Result<()> {
        for doc in &docs[1..] {
          let pending = path.with_extension("pending");
          fs::write(&pending, doc)?;
          fs::rename(pending, &path)?;
          std::thread::sleep(Duration::from_millis(1));
        }
        Ok(())
      });
      store.sync_state(|| false)?;
      writer.join().unwrap()
    })?;
    let reader = StateReader::open(home.path().join("state.sqlite3"))?;
    let row = reader.get_session("busy")?.unwrap();
    assert_eq!(row.meta_sig.unwrap().size, row.doc.len() as u64);
    store.sync_state(|| false)?;
    assert_eq!(&reader.get_session("busy")?.unwrap().doc, docs.last().unwrap());
    Ok(())
  }

  #[test]
  fn a_live_rename_during_startup_keeps_the_offline_run_repair() -> Result<()> {
    let (_home, store) = make_test_store();
    let store = Arc::new(store);
    let run = store.run_metadata_path("s", "r");
    fs::create_dir_all(run.parent().unwrap())?;
    fs::write(store.metadata_path("s"), r#"{"name":"before","profile":"manager"}"#)?;
    store.sync_state(|| false)?;
    let db = store.state_db()?;
    fs::write(run, r#"{"id":"r","session_id":"s"}"#)?;
    let mut batch = vec![Update {
      id: "s".into(),
      previous: Rows { session: db.reader().get_session("s")?, ..Rows::default() },
      current: store.file_rows("s", &store.state_marks("s")?)?,
    }];
    fs::write(store.metadata_path("s"), r#"{"name":"after","profile":"manager"}"#)?;
    let mut renamed = db.reader().get_session("s")?.unwrap();
    renamed.doc = fs::read_to_string(store.metadata_path("s"))?;
    db.write(move |tx| tx.upsert_session(&renamed))?;
    store.flush_state(&db, &mut batch)?;
    store.start_state_live();
    store.stop_state_live();
    assert!(store.check_state()?);
    Ok(())
  }

  #[test]
  fn a_delete_before_the_first_insert_cannot_leave_a_session_behind() -> Result<()> {
    let (_home, store) = make_test_store();
    let store = Arc::new(store);
    store.sync_state(|| false)?;
    let db = store.state_db()?;
    let path = store.metadata_path("s");
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(path, r#"{"name":"temporary","profile":"manager"}"#)?;
    let mut batch = vec![Update {
      id: "s".into(),
      previous: Rows::default(),
      current: store.file_rows("s", &store.state_marks("s")?)?,
    }];
    fs::remove_dir_all(store.session_dir("s"))?;
    store.flush_state(&db, &mut batch)?;
    store.start_state_live();
    store.stop_state_live();
    assert!(store.check_state()?);
    Ok(())
  }

  #[test]
  fn offline_changes_are_visible_until_the_next_start() -> Result<()> {
    let (home, store) = make_test_store();
    let reader_path = home.path().join("state.sqlite3");
    for id in ["gone", "closed", "reopened"] {
      let path = store.metadata_path(id);
      fs::create_dir_all(store.chat_events_path(id).parent().unwrap())?;
      fs::write(path, r#"{"name":"before","profile":"worker"}"#)?;
    }
    store.sync_state(|| false)?;
    fs::remove_dir_all(store.session_dir("gone"))?;
    let new = store.metadata_path("new");
    fs::create_dir_all(new.parent().unwrap())?;
    fs::write(new, r#"{"name":"new","profile":"manager"}"#)?;
    let close = r#"{"id":"c","type":"task_closed","outcome":"completed"}"#;
    let archive = store.chat_events_path("closed").parent().unwrap().join("archives");
    fs::create_dir_all(&archive)?;
    fs::write(archive.join("chat_events.2026-W44.jsonl"), format!("{close}\n"))?;
    fs::write(
      store.metadata_path("closed"),
      r#"{"name":"before","profile":"worker","archive_offset":1}"#,
    )?;
    fs::write(
      store.chat_events_path("reopened"),
      format!("{close}\n{{\"id\":\"r\",\"type\":\"task_reopened\"}}\n"),
    )?;
    let reader = StateReader::open(reader_path)?;
    let report = store.walk_state(&reader, None, || false)?;
    for id in ["gone", "new", "closed"] {
      assert!(report.differences.iter().any(|s| s.starts_with(&format!("session {id} "))));
    }
    store.sync_state(|| false)?;
    assert!(store.check_state()?);
    for (id, state) in [("closed", "completed"), ("reopened", "open")] {
      let row = reader.get_session(id)?.unwrap();
      assert_eq!(serde_json::from_str::<Value>(&row.facts)?["state"], state);
    }
    Ok(())
  }

  #[test]
  fn restart_repairs_file_changes_and_check_leaves_them_alone() -> Result<()> {
    let (home, store) = make_test_store();
    let path = store.metadata_path("synthetic");
    let run = store.run_metadata_path("synthetic", "r");
    fs::create_dir_all(run.parent().unwrap())?;
    let original = r#"{"name":"a", "profile":"manager"}"#;
    fs::write(&path, original)?;
    fs::write(&run, r#"{"id":"r","session_id":"synthetic"}"#)?;
    let retry = store.run_metadata_path("synthetic", "retry");
    fs::create_dir_all(retry.parent().unwrap())?;
    fs::write(&retry, r#"{"id":"retry","session_id":"synthetic","retry_of_run_id":"r"}"#)?;
    let log = store.chat_events_path("synthetic");
    fs::write(
      &log,
      concat!(
        r#"{"id":"a","type":"run_launch_withheld","run_id":"r","reason":"closed task"}"#,
        "\n",
        r#"{"id":"b","type":"run_stop_requested","run_id":"r","request_id":"stop"}"#,
        "\n"
      ),
    )?;
    assert!(store.check_state().is_err());
    let db_path = home.path().join("state.sqlite3");
    let db = StateDb::open(&db_path, Default::default())?;
    assert!(store.check_state().is_err());
    db.close()?;
    store.sync_state(|| true)?;
    assert_eq!(StateReader::open(&db_path)?.user_version()?, 0);
    store.sync_state(|| false)?;
    assert!(store.check_state()?);
    assert!(!store.fact_checkpoint_path("synthetic").exists());
    let reader = StateReader::open(&db_path)?;
    assert_eq!(reader.user_version()?, 1);
    let retry_row = reader.get_run("synthetic", "retry")?.unwrap();
    assert_eq!(retry_row.retry_of_run_id.as_deref(), Some("r"));
    let row = reader.get_run("synthetic", "r")?.unwrap();
    let facts: Value = serde_json::from_str(&row.facts)?;
    assert_eq!(facts["withheld"], "closed task");
    assert_eq!(facts["stop_requests"], json!(["stop"]));
    fs::write(&path, format!("{original}\n"))?;
    fs::write(
      &log,
      "{\"id\":\"c\",\"type\":\"run_finished\",\"run_id\":\"r\",\"outcome\":\"success\"}\n",
    )?;
    assert!(!store.check_state()?);
    assert_eq!(reader.get_session("synthetic")?.unwrap().doc, original);
    store.sync_state(|| false)?;
    assert!(store.check_state()?);
    let active = reader.unended_runs()?;
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].id, "retry");
    fs::write(&path, "bad")?;
    store.sync_state(|| false)?;
    assert!(!store.check_state()?);
    assert!(reader.session_ids()?.is_empty());
    fs::remove_file(path)?;
    assert!(store.check_state()?);
    Ok(())
  }
}

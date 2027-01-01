//! The session and run rows: their stored fields, the generated columns reads fill, the upserts writes run, and the
//! named queries reads run.
//!
//! An upsert names only the stored columns, so a column or JSON key a newer version added survives an update by this
//! version; the generated columns recompute from `doc` and `facts` on every write.

use rusqlite::{Connection, OptionalExtension, Params, Row, params};

use crate::error::{Error, Result};
use crate::mark::FileMark;
use crate::schema;

/// One session row. `id`, `doc`, `facts` and the three marks are stored; the rest are generated columns that SQLite
/// computes from `doc` and `facts`. Writes use only the stored fields and ignore the generated ones.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionRow {
  /// The session id, the row's key.
  pub id: String,
  /// The exact bytes of the session's `metadata.json`.
  pub doc: String,
  /// The JSON text of what the chat log states for the session (see [`crate`]'s schema notes).
  pub facts: String,
  /// The copy mark of `metadata.json`.
  pub meta_sig: Option<FileMark>,
  /// The copy mark of the session's chat log.
  pub log_sig: Option<FileMark>,
  /// The copy mark of the directory that holds the session's runs.
  pub runs_sig: Option<FileMark>,
  /// Generated from `doc.task_parent_id`: the task-tree parent.
  pub task_parent_id: Option<String>,
  /// Generated from `doc.status`: `active` or `archived`.
  pub status: Option<String>,
  /// Generated from `doc.profile`: `manager` or `worker`.
  pub profile: Option<String>,
  /// Generated from `doc.group`.
  pub group: Option<String>,
  /// Generated from `doc.starred`.
  pub starred: Option<bool>,
  /// Generated from `doc.updated_at`.
  pub updated_at: Option<String>,
  /// Generated from `doc.created_at`.
  pub created_at: Option<String>,
  /// Generated from `doc.scheduled_task`.
  pub scheduled_task: Option<String>,
  /// Generated from `doc.parent_session_id`: the session this one was copied from.
  pub parent_session_id: Option<String>,
  /// Generated from `doc.successor_session_id`: the session that replaced this one.
  pub successor_session_id: Option<String>,
  /// Generated from `doc.subtree_prompt_ref`.
  pub subtree_prompt_ref: Option<String>,
  /// Generated from `doc.origin_ref.session_id`.
  pub origin_session_id: Option<String>,
  /// Generated from `doc.created_by_event.session_id`.
  pub created_by_session_id: Option<String>,
  /// Generated from `facts.state`: `open` or how the task closed.
  pub state: Option<String>,
}

impl SessionRow {
  /// A row ready to write: `id`, `doc` and `facts` given, every mark and generated column empty.
  pub fn new(id: impl Into<String>, doc: impl Into<String>, facts: impl Into<String>) -> Self {
    Self {
      id: id.into(),
      doc: doc.into(),
      facts: facts.into(),
      meta_sig: None,
      log_sig: None,
      runs_sig: None,
      task_parent_id: None,
      status: None,
      profile: None,
      group: None,
      starred: None,
      updated_at: None,
      created_at: None,
      scheduled_task: None,
      parent_session_id: None,
      successor_session_id: None,
      subtree_prompt_ref: None,
      origin_session_id: None,
      created_by_session_id: None,
      state: None,
    }
  }
}

/// One run row. `id`, `session_id`, `doc`, `facts` and `file_sig` are stored; the rest are generated columns.
/// Writes use only the stored fields and ignore the generated ones.
#[derive(Clone, Debug, PartialEq)]
pub struct RunRow {
  /// The run id.
  pub id: String,
  /// The session the run belongs to; with `id` it is the row's key.
  pub session_id: String,
  /// The exact bytes of the run's record (`data/runs/<id>/metadata.json`).
  pub doc: String,
  /// The JSON text of what the chat log states for the run (see [`crate`]'s schema notes).
  pub facts: String,
  /// The copy mark of the run record file.
  pub file_sig: Option<FileMark>,
  /// Generated from `doc.pid`.
  pub pid: Option<i64>,
  /// Generated from `doc.started_at`.
  pub started_at: Option<String>,
  /// Generated from `doc.retry_of_run_id`.
  pub retry_of_run_id: Option<String>,
  /// Generated from `facts.outcome`: `success`, `failed` or `interrupted`; empty while the run has not ended.
  pub outcome: Option<String>,
  /// Generated from `facts.finish_seq`: the order of the run's end among its session's runs.
  pub finish_seq: Option<i64>,
}

impl RunRow {
  /// A row ready to write: `id`, `session_id`, `doc` and `facts` given, the mark and generated columns empty.
  pub fn new(
    id: impl Into<String>,
    session_id: impl Into<String>,
    doc: impl Into<String>,
    facts: impl Into<String>,
  ) -> Self {
    Self {
      id: id.into(),
      session_id: session_id.into(),
      doc: doc.into(),
      facts: facts.into(),
      file_sig: None,
      pid: None,
      started_at: None,
      retry_of_run_id: None,
      outcome: None,
      finish_seq: None,
    }
  }
}

/// Insert or replace the session row `row`, naming only its stored columns.
pub(crate) fn upsert_session(conn: &Connection, row: &SessionRow) -> Result<()> {
  conn
    .prepare_cached(
      "INSERT INTO session (id, doc, facts, meta_sig, log_sig, runs_sig) \
     VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
     ON CONFLICT(id) DO UPDATE SET \
       doc = excluded.doc, facts = excluded.facts, \
       meta_sig = excluded.meta_sig, log_sig = excluded.log_sig, runs_sig = excluded.runs_sig",
    )?
    .execute(params![row.id, row.doc, row.facts, row.meta_sig, row.log_sig, row.runs_sig])?;
  Ok(())
}

/// Insert or replace the run row `row`, naming only its stored columns.
pub(crate) fn upsert_run(conn: &Connection, row: &RunRow) -> Result<()> {
  conn
    .prepare_cached(
      "INSERT INTO run (id, session_id, doc, facts, file_sig) \
     VALUES (?1, ?2, ?3, ?4, ?5) \
     ON CONFLICT(id, session_id) DO UPDATE SET \
       doc = excluded.doc, facts = excluded.facts, file_sig = excluded.file_sig",
    )?
    .execute(params![row.id, row.session_id, row.doc, row.facts, row.file_sig])?;
  Ok(())
}

/// Settle the session row `id`'s `meta_sig` — the copy mark of its `metadata.json` — to `mark` when the column
/// still holds `expected`. Answers whether the settle landed; a row whose mark moved keeps its own.
pub(crate) fn settle_session_meta(
  conn: &Connection,
  id: &str,
  expected: FileMark,
  mark: FileMark,
) -> Result<bool> {
  let changed = conn.execute(
    "UPDATE session SET meta_sig = ?3 WHERE id = ?1 AND meta_sig = ?2",
    params![id, expected, mark],
  )?;
  Ok(changed > 0)
}

/// Settle the run row `run_id` of session `session_id`'s `file_sig` — the copy mark of its record — to `mark`
/// when the column still holds `expected`. Answers whether the settle landed.
pub(crate) fn settle_run_file(
  conn: &Connection,
  session_id: &str,
  run_id: &str,
  expected: FileMark,
  mark: FileMark,
) -> Result<bool> {
  let changed = conn.execute(
    "UPDATE run SET file_sig = ?4 WHERE session_id = ?1 AND id = ?2 AND file_sig = ?3",
    params![session_id, run_id, expected, mark],
  )?;
  Ok(changed > 0)
}

/// The session row `id`, or `None`.
pub(crate) fn get_session(conn: &Connection, id: &str) -> Result<Option<SessionRow>> {
  conn
    .prepare_cached(&get_session_sql())?
    .query_row(params![id], session_from_row)
    .optional()
    .map_err(Error::from)
}

/// The children of the session `task_parent_id`, by creation time then id. This query is served by the
/// `session_children` index on `task_parent_id`.
pub(crate) fn session_children(conn: &Connection, task_parent_id: &str) -> Result<Vec<SessionRow>> {
  query_rows(conn, &session_children_sql(), params![task_parent_id], session_from_row)
}

/// The run row `run_id` of session `session_id`, or `None`.
pub(crate) fn get_run(conn: &Connection, session_id: &str, run_id: &str) -> Result<Option<RunRow>> {
  conn
    .query_row(&get_run_sql(), params![run_id, session_id], run_from_row)
    .optional()
    .map_err(Error::from)
}

/// The runs of session `session_id`, in run order: a run without a start time sorts first.
/// This query is served by the `run_session` index on `session_id`.
pub(crate) fn session_runs(conn: &Connection, session_id: &str) -> Result<Vec<RunRow>> {
  query_rows(conn, &session_runs_sql(), params![session_id], run_from_row)
}

/// The runs of session `session_id` that have not ended (`facts.outcome` is empty).
/// This query is served by the `run_unended` partial index on `session_id WHERE outcome IS NULL`.
pub(crate) fn session_unended_runs(conn: &Connection, session_id: &str) -> Result<Vec<RunRow>> {
  query_rows(conn, &session_unended_runs_sql(), params![session_id], run_from_row)
}

/// `SELECT` of one session row by id.
pub(crate) fn get_session_sql() -> String {
  format!("SELECT {} FROM session WHERE id = ?", schema::SESSION_COLUMNS)
}

/// `SELECT` of the children of a session, served by the `session_children` index.
pub(crate) fn session_children_sql() -> String {
  format!(
    "SELECT {} FROM session WHERE task_parent_id = ? ORDER BY created_at, id",
    schema::SESSION_COLUMNS
  )
}

/// `SELECT` of one run row by id and session.
pub(crate) fn get_run_sql() -> String {
  format!("SELECT {} FROM run WHERE id = ? AND session_id = ?", schema::RUN_COLUMNS)
}

/// `SELECT` of a session's runs, served by the `run_session` index.
pub(crate) fn session_runs_sql() -> String {
  format!("SELECT {} FROM run WHERE session_id = ? ORDER BY started_at, id", schema::RUN_COLUMNS)
}

/// `SELECT` of a session's unended runs, served by the `run_unended` partial index.
pub(crate) fn session_unended_runs_sql() -> String {
  format!(
    "SELECT {} FROM run WHERE session_id = ? AND outcome IS NULL ORDER BY started_at, id",
    schema::RUN_COLUMNS
  )
}

pub(crate) fn unended_runs(conn: &Connection) -> Result<Vec<RunRow>> {
  query_rows(
    conn,
    &format!("SELECT {} FROM run WHERE outcome IS NULL", schema::RUN_COLUMNS),
    [],
    run_from_row,
  )
}
fn query_rows<T>(
  conn: &Connection,
  sql: &str,
  params: impl Params,
  map: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
) -> Result<Vec<T>> {
  let mut statement = conn.prepare_cached(sql)?;
  let rows = statement.query_map(params, map)?;
  rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Error::from)
}

fn session_from_row(row: &Row<'_>) -> rusqlite::Result<SessionRow> {
  Ok(SessionRow {
    id: row.get(0).unwrap_or_default(),
    doc: row.get(1).unwrap_or_default(),
    facts: row.get(2).unwrap_or_default(),
    meta_sig: row.get(3).unwrap_or_default(),
    log_sig: row.get(4).unwrap_or_default(),
    runs_sig: row.get(5).unwrap_or_default(),
    task_parent_id: row.get(6).unwrap_or_default(),
    status: row.get(7).unwrap_or_default(),
    profile: row.get(8).unwrap_or_default(),
    group: row.get(9).unwrap_or_default(),
    starred: row.get(10).unwrap_or_default(),
    updated_at: row.get(11).unwrap_or_default(),
    created_at: row.get(12).unwrap_or_default(),
    scheduled_task: row.get(13).unwrap_or_default(),
    parent_session_id: row.get(14).unwrap_or_default(),
    successor_session_id: row.get(15).unwrap_or_default(),
    subtree_prompt_ref: row.get(16).unwrap_or_default(),
    origin_session_id: row.get(17).unwrap_or_default(),
    created_by_session_id: row.get(18).unwrap_or_default(),
    state: row.get(19).unwrap_or_default(),
  })
}

fn run_from_row(row: &Row<'_>) -> rusqlite::Result<RunRow> {
  Ok(RunRow {
    id: row.get(0).unwrap_or_default(),
    session_id: row.get(1).unwrap_or_default(),
    doc: row.get(2).unwrap_or_default(),
    facts: row.get(3).unwrap_or_default(),
    file_sig: row.get(4).unwrap_or_default(),
    pid: row.get(5).unwrap_or_default(),
    started_at: row.get(6).unwrap_or_default(),
    retry_of_run_id: row.get(7).unwrap_or_default(),
    outcome: row.get(8).unwrap_or_default(),
    finish_seq: row.get(9).unwrap_or_default(),
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  fn conn() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(&schema::schema_sql()).unwrap();
    conn
  }

  fn session_doc(id: &str) -> String {
    serde_json::json!({
      "id": id,
      "task_parent_id": format!("parent-{id}"),
      "status": "active",
      "profile": "worker",
      "group": format!("g{id}"),
      "starred": true,
      "updated_at": "2026-01-02T00:00:00Z",
      "created_at": "2026-01-01T00:00:00Z",
      "scheduled_task": format!("task-{id}"),
      "parent_session_id": format!("pp-{id}"),
      "successor_session_id": format!("ss-{id}"),
      "subtree_prompt_ref": format!("ref-{id}"),
      "origin_ref": {"session_id": format!("origin-{id}"), "event_id": format!("oe-{id}")},
      "created_by_event": {"session_id": format!("creator-{id}"), "event_id": format!("ce-{id}")},
      "future_key": format!("kept-{id}"),
    })
    .to_string()
  }

  #[test]
  fn generated_columns_come_from_doc_and_facts() {
    let conn = conn();
    let mut row = SessionRow::new("s1", session_doc("s1"), r#"{"state":"open","extra":1}"#);
    row.meta_sig = Some(FileMark::agreed(12, 34));
    upsert_session(&conn, &row).unwrap();
    let got = get_session(&conn, "s1").unwrap().unwrap();
    assert_eq!(got.doc, row.doc);
    assert_eq!(got.facts, row.facts);
    assert_eq!(got.meta_sig, row.meta_sig);
    assert_eq!(got.task_parent_id.as_deref(), Some("parent-s1"));
    assert_eq!(got.status.as_deref(), Some("active"));
    assert_eq!(got.profile.as_deref(), Some("worker"));
    assert_eq!(got.group.as_deref(), Some("gs1"));
    assert_eq!(got.starred, Some(true));
    assert_eq!(got.updated_at.as_deref(), Some("2026-01-02T00:00:00Z"));
    assert_eq!(got.created_at.as_deref(), Some("2026-01-01T00:00:00Z"));
    assert_eq!(got.scheduled_task.as_deref(), Some("task-s1"));
    assert_eq!(got.parent_session_id.as_deref(), Some("pp-s1"));
    assert_eq!(got.successor_session_id.as_deref(), Some("ss-s1"));
    assert_eq!(got.subtree_prompt_ref.as_deref(), Some("ref-s1"));
    assert_eq!(got.origin_session_id.as_deref(), Some("origin-s1"));
    assert_eq!(got.created_by_session_id.as_deref(), Some("creator-s1"));
    assert_eq!(got.state.as_deref(), Some("open"));
  }

  #[test]
  fn a_doc_only_update_moves_the_generated_columns() {
    let conn = conn();
    upsert_session(&conn, &SessionRow::new("s1", session_doc("s1"), r#"{"state":"open"}"#))
      .unwrap();
    let doc2 = r#"{"id":"s1","task_parent_id":"new-parent","status":"archived","starred":false,"created_at":"2027-01-01T00:00:00Z"}"#;
    upsert_session(&conn, &SessionRow::new("s1", doc2, r#"{"state":"closed","deleting":true}"#))
      .unwrap();
    let got = get_session(&conn, "s1").unwrap().unwrap();
    assert_eq!(got.doc, doc2);
    assert_eq!(got.facts, r#"{"state":"closed","deleting":true}"#);
    assert_eq!(got.task_parent_id.as_deref(), Some("new-parent"));
    assert_eq!(got.status.as_deref(), Some("archived"));
    assert_eq!(got.starred, Some(false));
    assert_eq!(got.created_at.as_deref(), Some("2027-01-01T00:00:00Z"));
    assert_eq!(got.state.as_deref(), Some("closed"));
    // Keys doc2 does not carry read as NULL, not as doc1's stale values.
    assert_eq!(got.profile, None);
    assert_eq!(got.updated_at, None);
  }

  #[test]
  fn a_doc_that_is_not_json_stores_and_reads_null_columns() {
    let conn = conn();
    for doc in ["{corrupt", "   ", "", "[1,2]", "\"text\""] {
      upsert_session(&conn, &SessionRow::new(format!("s-{doc:?}"), doc, "{}")).unwrap();
    }
    let got = get_session(&conn, "s-\"{corrupt\"").unwrap().unwrap();
    assert_eq!(got.doc, "{corrupt");
    assert_eq!(got.task_parent_id, None);
    assert_eq!(got.status, None);
    assert_eq!(got.state, None);
  }

  #[test]
  fn run_generated_columns_come_from_doc_and_facts() {
    let conn = conn();
    let doc = r#"{"id":"r1","session_id":"s1","pid":4321,"started_at":"2026-01-01T00:00:01Z","retry_of_run_id":"r0","ended_at":"2026-01-01T00:10:00Z"}"#;
    upsert_run(
      &conn,
      &RunRow::new("r1", "s1", doc, r#"{"outcome":"failed","finish_seq":7,"withheld":"x"}"#),
    )
    .unwrap();
    let got = get_run(&conn, "s1", "r1").unwrap().unwrap();
    assert_eq!(got.pid, Some(4321));
    assert_eq!(got.started_at.as_deref(), Some("2026-01-01T00:00:01Z"));
    assert_eq!(got.retry_of_run_id.as_deref(), Some("r0"));
    assert_eq!(got.outcome.as_deref(), Some("failed"));
    assert_eq!(got.finish_seq, Some(7));
  }

  #[test]
  fn the_named_queries_answer() {
    let conn = conn();
    upsert_session(&conn, &SessionRow::new("parent", r#"{"id":"parent"}"#, "{}")).unwrap();
    for (id, parent, created) in [
      ("c1", "parent", "2026-01-01T00:00:01Z"),
      ("c2", "parent", "2026-01-01T00:00:02Z"),
      ("c3", "other", "2026-01-01T00:00:03Z"),
    ] {
      let doc = format!(r#"{{"id":"{id}","task_parent_id":"{parent}","created_at":"{created}"}}"#);
      upsert_session(&conn, &SessionRow::new(id, doc, "{}")).unwrap();
    }
    let children = session_children(&conn, "parent").unwrap();
    assert_eq!(children.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(), ["c1", "c2"]);

    upsert_run(&conn, &RunRow::new("r1", "parent", r#"{"id":"r1","started_at":"t1"}"#, "{}"))
      .unwrap();
    upsert_run(&conn, &RunRow::new("r2", "parent", r#"{"id":"r2","started_at":"t0"}"#, "{}"))
      .unwrap();
    upsert_run(
      &conn,
      &RunRow::new("r3", "parent", r#"{"id":"r3","started_at":"t2"}"#, r#"{"outcome":"success"}"#),
    )
    .unwrap();
    upsert_run(&conn, &RunRow::new("r9", "other", r#"{"id":"r9"}"#, "{}")).unwrap();
    let runs = session_runs(&conn, "parent").unwrap();
    assert_eq!(runs.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(), ["r2", "r1", "r3"]);
    let unended = session_unended_runs(&conn, "parent").unwrap();
    assert_eq!(unended.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(), ["r2", "r1"]);
  }

  #[test]
  fn the_named_queries_use_their_indexes() {
    let conn = conn();
    for (name, sql, index) in [
      ("children", session_children_sql(), "session_children"),
      ("runs", session_runs_sql(), "run_session"),
      ("unended", session_unended_runs_sql(), "run_unended"),
    ] {
      let plan: Vec<String> = conn
        .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .unwrap()
        .query_map(rusqlite::params![0], |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
      assert!(plan.iter().any(|line| line.contains(index)), "{name} must use {index}: {plan:?}");
    }
  }
}

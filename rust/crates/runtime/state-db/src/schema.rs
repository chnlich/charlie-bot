//! The schema of this version: its tables, their generated columns, the indexes, and the named queries
//! each index serves.
//!
//! `doc` holds the exact bytes of the file a row copies (`metadata.json` for a session, the run record for a
//! run) — any text, because a file on disk can hold bytes that are not JSON at all. `facts` holds the JSON text of
//! what the chat log states for the row; it is this crate's callers' own derived data, always a JSON object, so a
//! CHECK keeps a bad write from landing.
//!
//! The generated columns compute the searchable fields from `doc` and `facts`, so a writer that only replaces
//! `doc` or `facts` keeps them right, and a key or column this version does not know survives inside the JSON or
//! beside it. Every `doc`-derived column guards its extract with `json_valid`: a doc that is not JSON yields NULL
//! instead of a malformed-JSON error, so one corrupt file cannot poison a read of its row. The `facts`-derived
//! columns extract directly, safe under the CHECK.
//!
//! `facts` is a JSON object. The keys this version's generated columns read are `state` on a session row and
//! `outcome`, `finish_seq` on a run row; the rest of the object is the caller's. The intended session keys are
//! `state` (`"open"` or how the task closed), `deleting`, `page_handed_over` and `user_spoke_after_page`; the
//! intended run keys are `outcome` (`"success"`, `"failed"` or `"interrupted"`), `finish_seq`, `withheld` (the
//! reason of the latest refused launch, empty when cleared) and `stop_requests` (the request ids asked to stop
//! the run, JSON null for a request that carried none).

use charliebot_core::session_fields::{
  PARENT_SESSION_ID, RETRY_OF_RUN_ID_FIELD, SCHEDULED_TASK, SUCCESSOR_SESSION_ID,
  TASK_PARENT_ID_FIELD,
};

/// The highest `PRAGMA user_version` this crate knows: 1, session and run rows complete. 0 means the import is not
/// complete; a higher number belongs to a later version, which a write open resets to this one so the later version
/// re-imports when it returns. The number only rises through [`crate::Tx::set_user_version`].
pub const USER_VERSION: u32 = 1;

/// The `kind` of a message row that holds an owed line and no message.
pub const OWED_ONLY_KIND: &str = "owed_only";

/// The most write jobs one commit joins.
pub const MAX_BATCH: usize = 64;

/// The guarded extract every `doc`-derived generated column uses: the JSON value at `key`, or NULL when `doc` is
/// not valid JSON. `CASE` evaluates its branches lazily, so `json_extract` never sees malformed input.
fn doc_extract(key: &str) -> String {
  format!("CASE WHEN json_valid(doc) = 1 THEN json_extract(doc, '$.{key}') END")
}

/// `CREATE TABLE` and `CREATE INDEX` statements, all `IF NOT EXISTS`, applied on every write open.
pub(crate) fn schema_sql() -> String {
  format!(
    "\
CREATE TABLE IF NOT EXISTS session (
  id TEXT PRIMARY KEY,
  doc TEXT NOT NULL,
  facts TEXT NOT NULL CHECK (json_valid(facts) AND json_type(facts) = 'object'),
  meta_sig TEXT,
  log_sig TEXT,
  runs_sig TEXT,
  task_parent_id TEXT GENERATED ALWAYS AS ({}) VIRTUAL,
  status TEXT GENERATED ALWAYS AS ({}) VIRTUAL,
  profile TEXT GENERATED ALWAYS AS ({}) VIRTUAL,
  \"group\" TEXT GENERATED ALWAYS AS ({}) VIRTUAL,
  starred INTEGER GENERATED ALWAYS AS ({}) VIRTUAL,
  updated_at TEXT GENERATED ALWAYS AS ({}) VIRTUAL,
  created_at TEXT GENERATED ALWAYS AS ({}) VIRTUAL,
  scheduled_task TEXT GENERATED ALWAYS AS ({}) VIRTUAL,
  parent_session_id TEXT GENERATED ALWAYS AS ({}) VIRTUAL,
  successor_session_id TEXT GENERATED ALWAYS AS ({}) VIRTUAL,
  subtree_prompt_ref TEXT GENERATED ALWAYS AS ({}) VIRTUAL,
  origin_session_id TEXT GENERATED ALWAYS AS ({}) VIRTUAL,
  created_by_session_id TEXT GENERATED ALWAYS AS ({}) VIRTUAL,
  state TEXT GENERATED ALWAYS AS (json_extract(facts, '$.state')) VIRTUAL,
  msg_sig TEXT
);
CREATE INDEX IF NOT EXISTS session_children ON session(task_parent_id) WHERE task_parent_id IS NOT NULL;
CREATE TABLE IF NOT EXISTS run (
  id TEXT NOT NULL,
  session_id TEXT NOT NULL,
  doc TEXT NOT NULL,
  facts TEXT NOT NULL CHECK (json_valid(facts) AND json_type(facts) = 'object'),
  file_sig TEXT,
  pid INTEGER GENERATED ALWAYS AS ({}) VIRTUAL,
  started_at TEXT GENERATED ALWAYS AS ({}) VIRTUAL,
  retry_of_run_id TEXT GENERATED ALWAYS AS ({}) VIRTUAL,
  outcome TEXT GENERATED ALWAYS AS (json_extract(facts, '$.outcome')) VIRTUAL,
  finish_seq INTEGER GENERATED ALWAYS AS (json_extract(facts, '$.finish_seq')) VIRTUAL,
  PRIMARY KEY (id, session_id)
);
CREATE INDEX IF NOT EXISTS run_session ON run(session_id);
CREATE INDEX IF NOT EXISTS run_unended ON run(session_id) WHERE outcome IS NULL;
CREATE INDEX IF NOT EXISTS session_doc_due ON session(id) WHERE meta_sig LIKE 'due:%';
CREATE INDEX IF NOT EXISTS run_doc_due ON run(session_id, id) WHERE file_sig LIKE 'due:%';
CREATE TABLE IF NOT EXISTS message (
  session_id TEXT NOT NULL,
  id TEXT NOT NULL,
  seq INTEGER NOT NULL,
  kind TEXT NOT NULL,
  request_id TEXT,
  state TEXT NOT NULL,
  run_id TEXT,
  delivered_run TEXT,
  no_wake INTEGER,
  place TEXT,
  text TEXT NOT NULL,
  digest TEXT NOT NULL,
  data TEXT NOT NULL,
  PRIMARY KEY (session_id, id)
);
CREATE INDEX IF NOT EXISTS message_waiting ON message(session_id, seq) WHERE state = 'waiting';
CREATE INDEX IF NOT EXISTS message_owed ON message(session_id, id) WHERE text <> '';
",
    doc_extract(TASK_PARENT_ID_FIELD),
    doc_extract("status"),
    doc_extract("profile"),
    doc_extract("group"),
    doc_extract("starred"),
    doc_extract("updated_at"),
    doc_extract("created_at"),
    doc_extract(SCHEDULED_TASK),
    doc_extract(PARENT_SESSION_ID),
    doc_extract(SUCCESSOR_SESSION_ID),
    doc_extract("subtree_prompt_ref"),
    doc_extract("origin_ref.session_id"),
    doc_extract("created_by_event.session_id"),
    doc_extract("pid"),
    doc_extract("started_at"),
    doc_extract(RETRY_OF_RUN_ID_FIELD),
  )
}

/// Every column a session read returns, in the order [`crate::rows::session_from_row`] maps them: the stored
/// columns, then the generated ones, then `msg_sig` — declared last so a version-1 file's `ALTER TABLE` lands it
/// in the same position.
pub(crate) const SESSION_COLUMNS: &str = "\
id, doc, facts, meta_sig, log_sig, runs_sig, \
task_parent_id, status, profile, \"group\", starred, updated_at, created_at, scheduled_task, \
parent_session_id, successor_session_id, subtree_prompt_ref, origin_session_id, \
created_by_session_id, state, msg_sig";

/// The session read of a file written before `msg_sig` and `message` existed: the same column count, with the
/// mark answered as NULL. A read-only open cannot migrate the file, so its queries use this list.
pub(crate) const SESSION_COLUMNS_LEGACY: &str = "\
id, doc, facts, meta_sig, log_sig, runs_sig, \
task_parent_id, status, profile, \"group\", starred, updated_at, created_at, scheduled_task, \
parent_session_id, successor_session_id, subtree_prompt_ref, origin_session_id, \
created_by_session_id, state, NULL AS msg_sig";

/// Every column a run read returns, in the order [`crate::rows::run_from_row`] maps them.
pub(crate) const RUN_COLUMNS: &str = "\
id, session_id, doc, facts, file_sig, pid, started_at, retry_of_run_id, outcome, finish_seq";

/// Every column a message read returns, in the order [`crate::rows::message_from_row`] maps them: all stored.
pub(crate) const MESSAGE_COLUMNS: &str = "\
session_id, id, seq, kind, request_id, state, run_id, delivered_run, no_wake, place, text, digest, data";

/// Bring a file written before message rows existed up to this schema. `CREATE TABLE IF NOT EXISTS` covers the
/// `message` table; `msg_sig` joins `session` through `ALTER TABLE`, which appends it last — the same position the
/// fresh `CREATE TABLE` declares. Answers whether the file already had it.
pub(crate) fn migrate(conn: &rusqlite::Connection) -> rusqlite::Result<bool> {
  let has_msg_sig = conn
    .prepare("SELECT 1 FROM pragma_table_xinfo('session') WHERE name = 'msg_sig'")?
    .exists([])?;
  if !has_msg_sig {
    conn.execute_batch("ALTER TABLE session ADD COLUMN msg_sig TEXT")?;
  }
  Ok(!has_msg_sig)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_stored_columns_are_in_the_read_order() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(&schema_sql()).unwrap();
    for (table, columns) in
      [("session", SESSION_COLUMNS), ("run", RUN_COLUMNS), ("message", MESSAGE_COLUMNS)]
    {
      // table_xinfo, not table_info: the virtual generated columns are hidden from table_info.
      let names = conn
        .prepare(&format!("PRAGMA table_xinfo({table})"))
        .unwrap()
        .query_map([], |row| row.get::<_, String>(1))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
      let expected: Vec<&str> =
        columns.split(", ").map(|column| column.trim_matches('"')).collect();
      assert_eq!(names, expected, "{table}'s columns drifted from the read order");
    }
  }

  #[test]
  fn a_version_one_file_gains_msg_sig_where_a_fresh_file_declares_it() {
    // A file written before message rows: the session table without `msg_sig` and no `message` table.
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn
      .execute_batch(
        "CREATE TABLE session (id TEXT PRIMARY KEY, doc TEXT NOT NULL, facts TEXT NOT NULL, \
         meta_sig TEXT, log_sig TEXT, runs_sig TEXT, state TEXT)",
      )
      .unwrap();
    assert!(migrate(&conn).unwrap());
    let names = conn
      .prepare("PRAGMA table_xinfo(session)")
      .unwrap()
      .query_map([], |row| row.get::<_, String>(1))
      .unwrap()
      .collect::<rusqlite::Result<Vec<_>>>()
      .unwrap();
    assert_eq!(names.last().map(String::as_str), Some("msg_sig"), "{names:?}");
    assert!(!migrate(&conn).unwrap(), "the second migrate is a no-op");
  }
}

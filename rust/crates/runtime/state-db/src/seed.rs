//! One safe read of every session row, for a start that seeds its in-memory lists from the database instead of
//! walking the session files.
//!
//! [`stream_sessions`] opens the file read-only with `PRAGMA cell_size_check` and no `quick_check` — the check
//! costs seconds on a large file, too long before the server answers — reads `user_version` and every session
//! row inside one read transaction, and hands each row to the caller as it is read, so the scan never holds more
//! than one row. It writes nothing, renames nothing, and a [`StateDb`](crate::StateDb) writer can hold the file
//! open meanwhile: in WAL mode the transaction reads one committed snapshot.
//!
//! The answer is all-or-nothing. [`SeedError::Missing`], [`SeedError::Version`], [`SeedError::Damage`] and
//! [`SeedError::Failed`] each mean no row may be used — including rows the caller already received — and
//! [`SeedError::Visit`] means the caller's own visitor refused a row. Damage covers what SQLite reports as
//! corrupt or not a database, and what the row content contradicts: a `state` that is none of the task states
//! this version writes, a copy mark that does not parse, and — when `doc` is read — a `doc` whose byte length
//! differs from an agreed `meta_sig`'s size or whose `id` is not the row's. A mark that is still due is no
//! damage: it is handed over as it stands, and the caller reads that file.

use std::error::Error as StdError;
use std::fmt::{self, Display, Formatter};
use std::path::Path;

use rusqlite::types::Value;
use rusqlite::{Connection, OpenFlags, Row};

use crate::error::Error;
use crate::mark::FileMark;
use crate::reader::{BUSY_TIMEOUT, open_error};
use crate::schema::USER_VERSION;
use crate::writer::user_version as conn_user_version;

/// One session row as [`stream_sessions`] hands it over: the fields a start seeds its lists from. `doc` is
/// `Some` only when the caller asked for it.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionSeed {
  /// The session id, the row's key.
  pub id: String,
  /// The task state `facts.state` holds: `open` or how the task closed, one of [`TASK_STATES`].
  pub state: String,
  /// The copy mark of the session's `metadata.json`.
  pub meta_sig: Option<FileMark>,
  /// The copy mark of the session's chat log.
  pub log_sig: Option<FileMark>,
  /// The exact bytes of `metadata.json`, when the caller asked for the document.
  pub doc: Option<String>,
}

/// How [`stream_sessions`] failed. Every variant but [`SeedError::Visit`] means the file gave no usable rows.
#[derive(Debug)]
pub enum SeedError<E> {
  /// No database file exists at the path.
  Missing,
  /// `PRAGMA user_version` is not [`USER_VERSION`]: the file belongs to another version's layout.
  Version(u32),
  /// The file is damaged: SQLite reported it corrupt or not a database, a cell-size check failed, or a row's
  /// content contradicts the schema. No row may be used, including ones already handed over.
  Damage(String),
  /// The scan failed for a reason that is not damage: a lock, a full disk, a missing permission, an I/O error,
  /// or a statement SQLite refused.
  Failed(Error),
  /// The visitor refused a row; the scan stopped at it.
  Visit(E),
}

impl<E: Display> Display for SeedError<E> {
  fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
    match self {
      Self::Missing => f.write_str("no state database file"),
      Self::Version(version) => write!(f, "state database user_version is {version}"),
      Self::Damage(message) => f.write_str(message),
      Self::Failed(error) => write!(f, "{error}"),
      Self::Visit(error) => write!(f, "{error}"),
    }
  }
}

impl<E> StdError for SeedError<E>
where
  E: StdError + 'static,
{
  fn source(&self) -> Option<&(dyn StdError + 'static)> {
    match self {
      Self::Failed(error) => Some(error),
      Self::Visit(error) => Some(error),
      _ => None,
    }
  }
}

/// The task states this version writes: `open`, and the three outcomes a task close accepts.
const TASK_STATES: [&str; 4] = ["open", "completed", "cancelled", "archived"];

/// The session columns [`stream_sessions`] reads, named so the query also runs on a file that lacks columns a
/// later release adds.
const SESSION_SEED_COLUMNS: &str = "id, state, meta_sig, log_sig";

/// [`SESSION_SEED_COLUMNS`] plus `doc` and the session id `doc` claims, for the `with_doc` pass. The `CASE`
/// guard keeps `json_extract` away from a `doc` that is not JSON: it answers NULL, which the row check reads
/// as damage.
const SESSION_SEED_COLUMNS_WITH_DOC: &str = "\
id, state, meta_sig, log_sig, doc, \
CASE WHEN json_valid(doc) = 1 THEN json_extract(doc, '$.id') END AS doc_session_id";

/// Read `user_version` and every session row of the database file at `path` in one read transaction, handing
/// each row to `visit` as a [`SessionSeed`] before the next row is read. The scan holds no more than one row at
/// a time, writes nothing and renames nothing, and works while a [`StateDb`](crate::StateDb) writer has the
/// file open: the transaction sees the last committed state and is never blocked by an open write.
///
/// The open skips `quick_check` — on a large file it costs seconds before the server can answer — and sets
/// `PRAGMA cell_size_check` instead. `with_doc` decides whether each row carries its `doc`; without it the
/// document's length and session-id checks cannot run, and the marks and state carry the row's verdict alone.
///
/// The answer is all-or-nothing: on [`SeedError::Missing`], [`SeedError::Version`], [`SeedError::Damage`] or
/// [`SeedError::Failed`] the caller uses no row, also none already handed over; [`SeedError::Visit`] carries
/// the visitor's own refusal.
pub fn stream_sessions<E>(
  path: &Path,
  with_doc: bool,
  mut visit: impl FnMut(SessionSeed) -> std::result::Result<(), E>,
) -> std::result::Result<(), SeedError<E>> {
  if matches!(path.try_exists(), Ok(false)) {
    return Err(SeedError::Missing);
  }
  let conn = Connection::open_with_flags(
    path,
    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
  )
  .map_err(|error| refuse(open_error(path, error)))?;
  conn.busy_timeout(BUSY_TIMEOUT).map_err(|error| refuse(error))?;
  conn.execute_batch("PRAGMA cell_size_check = ON").map_err(|error| refuse(error))?;
  let tx = conn.unchecked_transaction().map_err(|error| refuse(error))?;
  let version = conn_user_version(&tx).map_err(|error| refuse(error))?;
  if version != USER_VERSION {
    return Err(SeedError::Version(version));
  }
  let columns = if with_doc { SESSION_SEED_COLUMNS_WITH_DOC } else { SESSION_SEED_COLUMNS };
  let mut statement =
    tx.prepare(&format!("SELECT {columns} FROM session")).map_err(|error| refuse(error))?;
  let mut rows = statement.query([]).map_err(|error| refuse(error))?;
  while let Some(row) = rows.next().map_err(|error| refuse(error))? {
    let seed = seed_from_row(row, with_doc)?;
    visit(seed).map_err(SeedError::Visit)?;
  }
  drop(rows);
  drop(statement);
  tx.commit().map_err(|error| refuse(error))?;
  Ok(())
}

/// One row of the scan as a [`SessionSeed`], or the damage its content contradicts. Every column read is an
/// error when it fails — never an empty value — so a column SQLite cannot hand over stops the scan.
fn seed_from_row<E>(
  row: &Row<'_>,
  with_doc: bool,
) -> std::result::Result<SessionSeed, SeedError<E>> {
  let id: String = row.get(0).map_err(|error| refuse(error))?;
  let state = match row.get::<_, Value>(1).map_err(|error| refuse(error))? {
    Value::Text(text) if TASK_STATES.contains(&text.as_str()) => text,
    _ => {
      return Err(SeedError::Damage(format!("session row {id:?} has no known task state")));
    }
  };
  let meta_sig = mark_of(row, 2)?;
  let log_sig = mark_of(row, 3)?;
  let doc = if !with_doc {
    None
  } else {
    let doc: Option<String> = row.get(4).map_err(|error| refuse(error))?;
    let Some(doc) = doc else {
      return Err(SeedError::Damage(format!("session row {id:?} has a NULL doc")));
    };
    // An agreed mark records the size the file and the row shared; a due mark keeps an older agreement the
    // current doc may have outgrown, so only an agreed mark bounds the doc's length.
    if let Some(mark) = meta_sig.filter(|mark| !mark.copy_due)
      && doc.len() as u64 != mark.size
    {
      return Err(SeedError::Damage(format!(
        "session row {id:?} doc is {} bytes, its meta_sig says {}",
        doc.len(),
        mark.size
      )));
    }
    match row.get::<_, Value>(5).map_err(|error| refuse(error))? {
      Value::Text(doc_id) if doc_id == id => {}
      _ => {
        return Err(SeedError::Damage(format!(
          "session row {id:?} doc belongs to another session"
        )));
      }
    }
    Some(doc)
  };
  Ok(SessionSeed { id, state, meta_sig, log_sig, doc })
}

/// The copy mark in column `index` of `row`: `None` for NULL, the parsed [`FileMark`] for text. A text that is
/// not a mark is damage — this version writes every mark itself.
fn mark_of<E>(row: &Row<'_>, index: usize) -> std::result::Result<Option<FileMark>, SeedError<E>> {
  let text: Option<String> = row.get(index).map_err(|error| refuse(error))?;
  text
    .map(|text| text.parse::<FileMark>())
    .transpose()
    .map_err(|error| SeedError::Damage(format!("a copy mark does not parse: {error}")))
}

/// The [`SeedError`] an internal failure maps to: SQLite's corrupt-or-not-a-database answer is damage, and
/// every other failure — a lock, a full disk, a permission, an I/O error — is not.
fn refuse<E>(error: impl Into<Error>) -> SeedError<E> {
  let error = error.into();
  if error.is_damage() { SeedError::Damage(error.to_string()) } else { SeedError::Failed(error) }
}

#[cfg(test)]
mod tests {
  use std::path::{Path, PathBuf};

  use rusqlite::Connection;

  use super::*;
  use crate::{OpenOptions, RunRow, SessionRow, StateDb};

  /// A `metadata.json`-shaped document whose `id` is the row's, padded to a few hundred bytes.
  fn doc_of(id: &str) -> String {
    format!(r#"{{"id":"{id}","name":"{id}","profile":"worker","pad":"{}"}}"#, "x".repeat(400))
  }

  fn session_row(id: &str, state: &str) -> SessionRow {
    let doc = doc_of(id);
    let mut row = SessionRow::new(id, doc.clone(), format!(r#"{{"state":"{state}"}}"#));
    row.meta_sig = Some(FileMark::agreed(doc.len() as u64, 1_000));
    row.log_sig = Some(FileMark::agreed(10, 2_000));
    row.runs_sig = Some(FileMark::agreed(30, 3_000));
    row
  }

  /// A database holding `sessions` (and `runs`), `user_version` settled to 1, closed again. The write-ahead
  /// log is emptied before the file is handed over: the read pool's read-only connections pin it and cannot
  /// checkpoint it away on close, so without this step the log keeps good copies of every page and a damage
  /// written to the main file reads as intact.
  fn build_db(dir: &Path, sessions: &[SessionRow], runs: &[RunRow]) -> PathBuf {
    let path = dir.join("state.sqlite3");
    let db = StateDb::open(&path, OpenOptions::default()).unwrap();
    let sessions = sessions.to_vec();
    let runs = runs.to_vec();
    db.write(move |tx| {
      for row in &sessions {
        tx.upsert_session(row)?;
      }
      for row in &runs {
        tx.upsert_run(row)?;
      }
      tx.set_user_version(USER_VERSION)?;
      Ok(())
    })
    .unwrap();
    db.close().unwrap();
    drop(db);
    empty_log(&path);
    path
  }

  /// Fold the write-ahead log into the main file and truncate it, so the file alone holds every row.
  fn empty_log(path: &Path) {
    let conn = Connection::open(path).unwrap();
    let busy: i64 =
      conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0)).unwrap();
    assert_eq!(busy, 0, "the checkpoint could not empty the log");
  }

  fn collect(
    path: &Path,
    with_doc: bool,
  ) -> std::result::Result<Vec<SessionSeed>, SeedError<Error>> {
    let mut seeds = Vec::new();
    stream_sessions(path, with_doc, |seed| {
      seeds.push(seed);
      Ok::<(), Error>(())
    })?;
    Ok(seeds)
  }

  fn states_of(seeds: &[SessionSeed]) -> Vec<&str> {
    seeds.iter().map(|seed| seed.state.as_str()).collect()
  }

  #[test]
  fn every_row_comes_back_once_equal_with_and_without_doc() {
    let dir = tempfile::tempdir().unwrap();
    let states = ["open", "completed", "archived"];
    let rows: Vec<SessionRow> =
      (0..40).map(|i| session_row(&format!("s{i:02}"), states[i % 3])).collect();
    let runs: Vec<RunRow> = (0..7)
      .map(|i| {
        let mut row = RunRow::new(format!("r{i}"), "s00", doc_of("r"), r#"{"outcome":"success"}"#);
        row.file_sig = Some(FileMark::agreed(1, 1));
        row
      })
      .collect();
    let path = build_db(dir.path(), &rows, &runs);

    let mut with_doc = collect(&path, true).unwrap();
    with_doc.sort_by(|a, b| a.id.cmp(&b.id));
    assert_eq!(with_doc.len(), rows.len());
    for (seed, row) in with_doc.iter().zip(&rows) {
      assert_eq!(seed.id, row.id);
      assert_eq!(seed.doc.as_deref(), Some(row.doc.as_str()));
      assert_eq!(seed.state, states[rows.iter().position(|r| r.id == seed.id).unwrap() % 3]);
      assert_eq!(seed.meta_sig, row.meta_sig);
      assert_eq!(seed.log_sig, row.log_sig);
    }

    let mut without_doc = collect(&path, false).unwrap();
    without_doc.sort_by(|a, b| a.id.cmp(&b.id));
    assert_eq!(without_doc.len(), rows.len());
    for (seed, row) in without_doc.iter().zip(&rows) {
      assert_eq!(seed.id, row.id);
      assert_eq!(seed.doc, None);
      assert_eq!(seed.state, states[rows.iter().position(|r| r.id == seed.id).unwrap() % 3]);
      assert_eq!(seed.meta_sig, row.meta_sig);
      assert_eq!(seed.log_sig, row.log_sig);
    }
  }

  #[test]
  fn a_due_mark_is_handed_over_not_damage() {
    let dir = tempfile::tempdir().unwrap();
    let mut row = session_row("due-1", "open");
    // A due mark keeps an older agreement: its size need not match the doc's length.
    row.meta_sig = Some(FileMark::due(999, 1_000));
    row.log_sig = Some(FileMark::due(10, 2_000));
    let path = build_db(dir.path(), &[row], &[]);
    let seeds = collect(&path, true).unwrap();
    assert_eq!(seeds.len(), 1);
    assert_eq!(seeds[0].meta_sig, Some(FileMark::due(999, 1_000)));
    assert!(seeds[0].doc.is_some());
  }

  #[test]
  fn every_task_state_comes_back() {
    let dir = tempfile::tempdir().unwrap();
    let rows: Vec<SessionRow> =
      TASK_STATES.iter().map(|state| session_row(&format!("s-{state}"), state)).collect();
    let path = build_db(dir.path(), &rows, &[]);
    let seeds = collect(&path, false).unwrap();
    let states = states_of(&seeds);
    for state in TASK_STATES {
      assert!(states.contains(&state), "{state} must come back");
    }
  }

  #[test]
  fn an_empty_or_unknown_state_is_damage() {
    for facts in
      [r#"{"state":""}"#, r#"{"state":"paused"}"#, r#"{"state":42}"#, r#"{"state":null}"#, r#"{}"#]
    {
      let dir = tempfile::tempdir().unwrap();
      let mut row = session_row("s1", "open");
      row.facts = facts.to_string();
      let path = build_db(dir.path(), &[row], &[]);
      assert!(
        matches!(collect(&path, false), Err(SeedError::Damage(_))),
        "facts {facts} must be damage"
      );
    }
  }

  #[test]
  fn a_doc_of_the_wrong_length_is_damage() {
    let dir = tempfile::tempdir().unwrap();
    let path = build_db(dir.path(), &[session_row("s1", "open")], &[]);
    let conn = Connection::open(&path).unwrap();
    conn.execute("UPDATE session SET doc = doc || ' '", []).unwrap();
    drop(conn);
    assert!(matches!(collect(&path, true), Err(SeedError::Damage(_))));
    // Without doc the length cannot be checked; the row still answers.
    assert_eq!(collect(&path, false).unwrap().len(), 1);
  }

  #[test]
  fn a_doc_of_another_session_is_damage() {
    let dir = tempfile::tempdir().unwrap();
    let path = build_db(dir.path(), &[session_row("sess-aaa", "open")], &[]);
    let conn = Connection::open(&path).unwrap();
    // Same length, so only the session id differs.
    conn
      .execute(
        "UPDATE session SET doc = replace(doc, '\"id\":\"sess-aaa\"', '\"id\":\"sess-bbb\"')",
        [],
      )
      .unwrap();
    drop(conn);
    assert!(matches!(collect(&path, true), Err(SeedError::Damage(_))));
  }

  #[test]
  fn a_mark_that_does_not_parse_is_damage() {
    let dir = tempfile::tempdir().unwrap();
    let path = build_db(dir.path(), &[session_row("s1", "open")], &[]);
    let conn = Connection::open(&path).unwrap();
    conn.execute("UPDATE session SET meta_sig = 'not-a-mark'", []).unwrap();
    drop(conn);
    assert!(matches!(collect(&path, false), Err(SeedError::Damage(_))));
  }

  #[test]
  fn a_tampered_table_page_is_damage() {
    let dir = tempfile::tempdir().unwrap();
    let sessions: Vec<SessionRow> =
      (0..30).map(|i| session_row(&format!("s{i:02}"), "open")).collect();
    let path = build_db(dir.path(), &sessions, &[]);
    overwrite_session_page(&path);
    assert!(matches!(collect(&path, true), Err(SeedError::Damage(_))));
    assert!(matches!(collect(&path, false), Err(SeedError::Damage(_))));
  }

  #[test]
  fn a_file_cut_short_is_damage() {
    let dir = tempfile::tempdir().unwrap();
    let path = build_db(dir.path(), &[session_row("s1", "open")], &[]);
    let size = std::fs::metadata(&path).unwrap().len();
    std::fs::OpenOptions::new().write(true).open(&path).unwrap().set_len(size / 2).unwrap();
    assert!(matches!(collect(&path, true), Err(SeedError::Damage(_))));
  }

  #[test]
  fn a_garbage_header_is_damage() {
    use std::io::{Seek, SeekFrom, Write};
    let dir = tempfile::tempdir().unwrap();
    let path = build_db(dir.path(), &[session_row("s1", "open")], &[]);
    let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.seek(SeekFrom::Start(0)).unwrap();
    file.write_all(b"this is not a sqlite database at all").unwrap();
    drop(file);
    assert!(matches!(collect(&path, true), Err(SeedError::Damage(_))));
  }

  #[test]
  fn no_file_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    assert!(matches!(collect(&dir.path().join("state.sqlite3"), true), Err(SeedError::Missing)));
  }

  #[test]
  fn a_version_other_than_one_is_version() {
    for version in [0i64, 2] {
      let dir = tempfile::tempdir().unwrap();
      let path = build_db(dir.path(), &[session_row("s1", "open")], &[]);
      // user_version only rises through the crate; a raw connection rewrites the header for the test.
      let conn = Connection::open(&path).unwrap();
      conn.pragma_update(None, "user_version", version).unwrap();
      drop(conn);
      match collect(&path, false) {
        Err(SeedError::Version(found)) => assert_eq!(found, version as u32),
        other => panic!("user_version {version} must answer Version, got {other:?}"),
      }
    }
  }

  #[test]
  fn an_unreadable_file_is_a_failure_not_missing_or_damage() {
    let dir = tempfile::tempdir().unwrap();
    // A directory at the path cannot be opened as a database file.
    let path = dir.path().join("state.sqlite3");
    std::fs::create_dir(&path).unwrap();
    assert!(matches!(collect(&path, true), Err(SeedError::Failed(_))));
  }

  #[cfg(unix)]
  #[test]
  fn a_file_without_read_permission_is_a_failure() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = build_db(dir.path(), &[session_row("s1", "open")], &[]);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
    assert!(matches!(collect(&path, true), Err(SeedError::Failed(_))));
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
  }

  #[test]
  fn columns_a_later_release_adds_do_not_break_the_named_query() {
    let dir = tempfile::tempdir().unwrap();
    let path = build_db(dir.path(), &[session_row("s1", "open")], &[]);
    let conn = Connection::open(&path).unwrap();
    conn.execute("ALTER TABLE session ADD COLUMN unplanned_column TEXT", []).unwrap();
    drop(conn);
    assert_eq!(collect(&path, true).unwrap().len(), 1);
  }

  #[test]
  fn a_writer_committing_during_the_scan_is_one_snapshot() {
    for with_doc in [true, false] {
      let dir = tempfile::tempdir().unwrap();
      let initial: Vec<SessionRow> =
        (0..20).map(|i| session_row(&format!("s{i:02}"), "open")).collect();
      let path = build_db(dir.path(), &initial, &[]);
      let db = StateDb::open(&path, OpenOptions::default()).unwrap();
      let mut seeds = Vec::new();
      stream_sessions(&path, with_doc, |seed| {
        // The commit finishes while the scan holds its first row: every row is rewritten and one is added.
        if seeds.is_empty() {
          db.write(|tx| {
            for i in 0..20 {
              tx.upsert_session(&session_row(&format!("s{i:02}"), "completed"))?;
            }
            tx.upsert_session(&session_row("new", "open"))
          })?;
        }
        seeds.push(seed);
        Ok::<(), Error>(())
      })
      .unwrap();
      seeds.sort_by(|a, b| a.id.cmp(&b.id));
      let written: Vec<SessionSeed> = initial
        .into_iter()
        .map(|row| SessionSeed {
          id: row.id,
          state: "open".to_string(),
          meta_sig: row.meta_sig,
          log_sig: row.log_sig,
          doc: with_doc.then_some(row.doc),
        })
        .collect();
      assert_eq!(seeds, written, "with_doc {with_doc}");
      assert_eq!(collect(&path, with_doc).unwrap().len(), 21, "the commit landed");
      db.close().unwrap();
    }
  }

  #[test]
  fn the_visitors_refusal_stops_the_scan() {
    let dir = tempfile::tempdir().unwrap();
    let path = build_db(dir.path(), &[session_row("s1", "open"), session_row("s2", "open")], &[]);
    let mut seen = 0;
    let result = stream_sessions(&path, false, |_seed| {
      seen += 1;
      Err::<(), _>("stop here")
    });
    match result {
      Err(SeedError::Visit("stop here")) => assert_eq!(seen, 1),
      other => panic!("expected Visit, got {other:?}"),
    }
  }

  /// Overwrite the first page of the `session` table's b-tree with garbage, so the scan meets damage where the
  /// rows live. The root page comes from `sqlite_master`, the byte offset from the page size.
  fn overwrite_session_page(path: &Path) {
    use std::io::{Seek, SeekFrom, Write};
    let conn = Connection::open(path).unwrap();
    let rootpage: i64 = conn
      .query_row("SELECT rootpage FROM sqlite_master WHERE name = 'session'", [], |row| row.get(0))
      .unwrap();
    let page_size: i64 = conn.pragma_query_value(None, "page_size", |row| row.get(0)).unwrap();
    drop(conn);
    let offset = (rootpage - 1) * page_size;
    let mut file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    file.seek(SeekFrom::Start(offset as u64)).unwrap();
    file.write_all(&[0xff; 4096]).unwrap();
  }
}

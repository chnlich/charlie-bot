//! The read side: a small pool of read-only connections that answer row queries without ever waiting for the
//! writer. In WAL mode a reader sees the last committed state and is never blocked by an open write transaction.

use std::fmt::{self, Debug, Formatter};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use rusqlite::{Connection, ErrorCode, OpenFlags};

use crate::error::{Error, Result};
use crate::rows::{self, MessageRow, RunRow, SessionRow};
use crate::writer::user_version as conn_user_version;

/// How many read-only connections the pool holds. Reads are cheap and short; a few connections cover concurrent
/// readers without growing with the caller count.
const READER_COUNT: usize = 4;

/// How long a statement waits on a busy file before failing.
pub(crate) const BUSY_TIMEOUT: Duration = Duration::from_secs(30);

/// The shared pool behind [`StateDb::reader`](crate::StateDb::reader) handles.
pub struct StateReader {
  pool: Arc<ReaderPool>,
}

struct ReaderPool {
  path: PathBuf,
  /// One mutex per connection: a pooled connection serves one read at a time.
  conns: Vec<Mutex<Connection>>,
  /// Round-robin start for picking a connection.
  next: AtomicUsize,
  /// The session column list the file's schema answers: the current one, or the legacy list that reads
  /// `msg_sig` as NULL on a file a write open has not migrated yet.
  session_columns: &'static str,
  /// Whether the file has the `message` table; a pre-message file answers no message rows.
  has_messages: bool,
}

impl StateReader {
  /// Read the session and run tables at one point in time, even if a batch commits between the
  /// queries. `with_messages` adds the message rows to the same snapshot; a caller that never reads
  /// them — the live writer — passes false and pays nothing for the table.
  pub fn session_snapshot(
    &self,
    id: &str,
    with_messages: bool,
  ) -> Result<(Option<SessionRow>, Vec<RunRow>, Vec<MessageRow>)> {
    let mut conn = self.conn();
    let tx = conn.transaction()?;
    let snapshot = (
      rows::get_session_cols(&tx, id, self.pool.session_columns)?,
      rows::session_runs(&tx, id)?,
      if with_messages { self.session_messages_on(&tx, id)? } else { Vec::new() },
    );
    tx.commit()?;
    Ok(snapshot)
  }

  pub fn session_ids(&self) -> Result<Vec<String>> {
    let conn = self.conn();
    let union = if self.pool.has_messages {
      "SELECT id FROM session UNION SELECT session_id FROM run UNION SELECT session_id FROM message"
    } else {
      "SELECT id FROM session UNION SELECT session_id FROM run"
    };
    let mut stmt = conn.prepare(union)?;
    Ok(stmt.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
  }
  pub fn unended_runs(&self) -> Result<Vec<crate::RunRow>> {
    rows::unended_runs(&self.conn())
  }
  /// The read-only open: `count` read-only connections on `path`, changing nothing. The file must exist and pass
  /// SQLite's quick check; it works while a [`StateDb`](crate::StateDb) writer is open. A damaged file fails with
  /// [`Error::Unusable`](crate::Error::Unusable); a missing one is an ordinary failure.
  pub fn open(path: impl AsRef<Path>) -> Result<Self> {
    Self::open_pool(path.as_ref(), true)
  }

  /// `open_pool` with `check` deciding whether this open runs quick_check itself; the write open already ran it.
  pub(crate) fn open_pool(path: &Path, check: bool) -> Result<Self> {
    let mut conns = Vec::with_capacity(READER_COUNT);
    for _ in 0..READER_COUNT {
      conns.push(open_reader(path)?);
    }
    if check {
      // The write open already ran quick_check on the same file; a standalone reader checks its own first
      // connection before serving.
      quick_check(&conns[0], path)?;
    }
    // A file a write open has not migrated yet answers the legacy session columns and no message rows; the
    // read-only open cannot migrate it, so the pool reads what the file's schema holds.
    let session_columns = if has_column(&conns[0], "session", "msg_sig")? {
      crate::schema::SESSION_COLUMNS
    } else {
      crate::schema::SESSION_COLUMNS_LEGACY
    };
    let has_messages = has_table(&conns[0], "message")?;
    Ok(Self {
      pool: Arc::new(ReaderPool {
        path: path.to_path_buf(),
        conns: conns.into_iter().map(Mutex::new).collect(),
        next: AtomicUsize::new(0),
        session_columns,
        has_messages,
      }),
    })
  }

  /// The database file this reader reads.
  pub fn path(&self) -> &Path {
    &self.pool.path
  }

  /// The session row `id`, or `None`.
  pub fn get_session(&self, id: &str) -> Result<Option<SessionRow>> {
    let conn = self.conn();
    rows::get_session_cols(&conn, id, self.pool.session_columns)
  }

  /// The children of the session `task_parent_id`.
  pub fn session_children(&self, task_parent_id: &str) -> Result<Vec<SessionRow>> {
    let conn = self.conn();
    rows::session_children_cols(&conn, task_parent_id, self.pool.session_columns)
  }

  /// The message rows of session `session_id` in commit order; empty on a file without the table.
  pub fn session_messages(&self, session_id: &str) -> Result<Vec<MessageRow>> {
    let conn = self.conn();
    self.session_messages_on(&conn, session_id)
  }

  /// The message row `id` of session `session_id`, or `None`; also on a file without the table.
  pub fn get_message(&self, session_id: &str, id: &str) -> Result<Option<MessageRow>> {
    let conn = self.conn();
    if self.pool.has_messages { rows::get_message(&conn, session_id, id) } else { Ok(None) }
  }

  /// The `waiting` message rows of session `session_id` in commit order.
  pub fn waiting_messages(&self, session_id: &str) -> Result<Vec<MessageRow>> {
    let conn = self.conn();
    if self.pool.has_messages { rows::waiting_messages(&conn, session_id) } else { Ok(Vec::new()) }
  }

  /// [`StateReader::session_messages`] on an already-open connection.
  fn session_messages_on(&self, conn: &Connection, session_id: &str) -> Result<Vec<MessageRow>> {
    if self.pool.has_messages { rows::session_messages(conn, session_id) } else { Ok(Vec::new()) }
  }

  /// The run row `run_id` of session `session_id`, or `None`.
  pub fn get_run(&self, session_id: &str, run_id: &str) -> Result<Option<RunRow>> {
    let conn = self.conn();
    rows::get_run(&conn, session_id, run_id)
  }

  /// The runs of session `session_id`.
  pub fn session_runs(&self, session_id: &str) -> Result<Vec<RunRow>> {
    let conn = self.conn();
    rows::session_runs(&conn, session_id)
  }

  /// The runs of session `session_id` that have not ended.
  pub fn session_unended_runs(&self, session_id: &str) -> Result<Vec<RunRow>> {
    let conn = self.conn();
    rows::session_unended_runs(&conn, session_id)
  }

  /// The database's `PRAGMA user_version`.
  pub fn user_version(&self) -> Result<u32> {
    let conn = self.conn();
    conn_user_version(&conn)
  }

  /// Run SQLite's `quick_check` on a pooled connection: `ok` means the file is intact.
  pub fn quick_check(&self) -> Result<()> {
    let conn = self.conn();
    quick_check(&conn, &self.pool.path)
  }

  /// A pooled connection, round-robin, held for the length of one read.
  fn conn(&self) -> MutexGuard<'_, Connection> {
    let pool = &self.pool;
    let index = pool.next.fetch_add(1, Ordering::Relaxed) % pool.conns.len();
    pool.conns[index].lock().unwrap_or_else(|poisoned| poisoned.into_inner())
  }
}

impl Clone for StateReader {
  fn clone(&self) -> Self {
    Self { pool: Arc::clone(&self.pool) }
  }
}

impl Debug for StateReader {
  fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
    f.debug_struct("StateReader").field("path", &self.pool.path).finish_non_exhaustive()
  }
}

/// Whether `table` has a column named `name`, answered from `pragma_table_xinfo`.
fn has_column(conn: &Connection, table: &str, name: &str) -> Result<bool> {
  let mut statement =
    conn.prepare(&format!("SELECT 1 FROM pragma_table_xinfo('{table}') WHERE name = '{name}'"))?;
  Ok(statement.exists([])?)
}

/// Whether `name` names a table in the database.
fn has_table(conn: &Connection, name: &str) -> Result<bool> {
  let mut statement =
    conn.prepare("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1")?;
  Ok(statement.exists([name])?)
}

/// One read-only connection on `path`.
fn open_reader(path: &Path) -> Result<Connection> {
  if matches!(path.try_exists(), Ok(false)) {
    return Err(Error::failure(format!("no database at {}", path.display())));
  }
  let conn = Connection::open_with_flags(
    path,
    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
  )
  .map_err(|error| open_error(path, error))?;
  conn.busy_timeout(BUSY_TIMEOUT)?;
  Ok(conn)
}

/// The `user_version` of the database file at `path`, read through one short-lived read-only connection: no pool
/// and no quick_check, so it answers in milliseconds even on a large file. `Ok(None)` when `path` does not
/// exist; a damaged or unreadable file fails as its open does.
pub fn user_version(path: &Path) -> Result<Option<u32>> {
  if matches!(path.try_exists(), Ok(false)) {
    return Ok(None);
  }
  let conn = open_reader(path)?;
  Ok(Some(conn_user_version(&conn)?))
}

/// The marks of every session row, as `(id, meta_sig, log_sig)`, and of every run row, as
/// `(session_id, run_id, file_sig)`.
#[derive(Debug, Default)]
pub struct Marks {
  pub sessions: Vec<(String, Option<crate::FileMark>, Option<crate::FileMark>)>,
  pub runs: Vec<(String, String, Option<crate::FileMark>)>,
}

/// Every mark in the database at `path`, through one short-lived read-only connection for each table.
pub fn file_marks(path: &Path) -> Result<Marks> {
  std::thread::scope(|scope| {
    let runs = scope.spawn(|| -> Result<_> {
      let conn = open_reader(path)?;
      let mut statement = conn.prepare("SELECT session_id, id, file_sig FROM run")?;
      let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
      rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Error::from)
    });
    let conn = open_reader(path)?;
    let mut statement = conn.prepare("SELECT id, meta_sig, log_sig FROM session")?;
    let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
    let sessions = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(Marks { sessions, runs: runs.join().expect("the run mark read does not panic")? })
  })
}

/// Every message row with an owed text, with its session id, served by the `message_owed` partial index. A database
/// that does not exist, or has no message table, owes nothing. It runs no quick_check.
pub fn owed_lines(path: &Path) -> Result<Vec<(String, crate::OwedRow)>> {
  if matches!(path.try_exists(), Ok(false)) {
    return Ok(Vec::new());
  }
  let conn = open_reader(path)?;
  if !has_table(&conn, "message")? {
    return Ok(Vec::new());
  }
  let mut statement =
    conn.prepare("SELECT session_id, id, kind, text FROM message WHERE text <> ''")?;
  let rows = statement.query_map([], |row| {
    Ok((row.get(0)?, crate::OwedRow { id: row.get(1)?, kind: row.get(2)?, text: row.get(3)? }))
  })?;
  rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Error::from)
}

/// SQLite's `quick_check` on `conn`: every row of the pragma must answer `ok`.
pub(crate) fn quick_check(conn: &Connection, path: &Path) -> Result<()> {
  let messages = (|| -> rusqlite::Result<Vec<String>> {
    let mut statement = conn.prepare("PRAGMA quick_check")?;
    let rows = statement.query_map([], |row| row.get(0))?;
    rows.collect()
  })()
  .map_err(|error| open_error(path, error))?;
  let problems: Vec<&str> =
    messages.iter().map(String::as_str).filter(|message| *message != "ok").collect();
  if problems.is_empty() {
    Ok(())
  } else if problems.iter().any(|message| reports_unread_page(message)) {
    // The pages behind a failed read went unchecked, so nothing in this answer is a verdict on the file.
    Err(Error::Storage(format!(
      "{} could not be read through by SQLite's quick_check: {}",
      path.display(),
      problems.join("; ")
    )))
  } else {
    Err(Error::unusable(format!(
      "{} fails SQLite's quick_check: {}",
      path.display(),
      problems.join("; ")
    )))
  }
}

/// Whether a quick_check message says a page could not be read. SQLite puts such a failure into the result rows
/// instead of failing the statement, so an I/O error arrives here looking like a problem with the file. A read
/// whose code is "corrupt" or "not a database" is damage and does not count.
fn reports_unread_page(message: &str) -> bool {
  let read_failed = message.split("unable to get the page. error code=").skip(1).any(|rest| {
    let code: String = rest.chars().take_while(char::is_ascii_digit).collect();
    // The primary result code is the low byte of an extended one.
    code.parse::<i32>().is_ok_and(|code| {
      !matches!(code & 0xff, rusqlite::ffi::SQLITE_CORRUPT | rusqlite::ffi::SQLITE_NOTADB)
    })
  });
  read_failed || message.contains("failed to get page ")
}

/// The error an open-phase failure maps to: a busy or locked file stays [`Error::Sqlite`] so a caller can retry,
/// and SQLite's corrupt-or-not-a-database answer is [`Error::Unusable`] — the only damage. Every other refusal is
/// a failure of this open, not of the file: a full disk, a permission, an I/O error leaves it in place.
pub(crate) fn open_error(path: &Path, error: rusqlite::Error) -> Error {
  if Error::storage(&error) {
    return Error::Storage(format!("{}: {error}", path.display()));
  }
  if Error::damage(&error) {
    return Error::unusable(format!("{} is damaged: {error}", path.display()));
  }
  match &error {
    rusqlite::Error::SqliteFailure(failure, _)
      if matches!(failure.code, ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) =>
    {
      Error::Sqlite(error)
    }
    _ => Error::failure(format!("cannot open {}: {error}", path.display())),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_quick_check_message_about_a_failed_read_is_no_damage() {
    // 10 is SQLITE_IOERR and 266 SQLITE_IOERR_READ.
    for message in [
      "Tree 2 page 7: unable to get the page. error code=10",
      "*** in database main ***\nTree 2 page 7: unable to get the page. error code=266",
      "Freelist: failed to get page 9",
    ] {
      assert!(reports_unread_page(message), "{message}");
    }
    // 11 is SQLITE_CORRUPT and 26 SQLITE_NOTADB.
    for message in [
      "Tree 2 page 7: unable to get the page. error code=11",
      "Tree 2 page 7: btreeInitPage() returns error code 11",
      "Page 9: never used",
    ] {
      assert!(!reports_unread_page(message), "{message}");
    }
  }
}

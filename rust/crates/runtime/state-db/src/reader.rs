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
use crate::rows::{self, RunRow, SessionRow};
use crate::writer::user_version;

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
}

impl StateReader {
  /// Read both tables at one point in time, even if a batch commits between the two queries.
  pub fn session_snapshot(&self, id: &str) -> Result<(Option<SessionRow>, Vec<RunRow>)> {
    let mut conn = self.conn();
    let tx = conn.transaction()?;
    let snapshot = (rows::get_session(&tx, id)?, rows::session_runs(&tx, id)?);
    tx.commit()?;
    Ok(snapshot)
  }

  pub fn session_ids(&self) -> Result<Vec<String>> {
    let conn = self.conn();
    let mut stmt = conn.prepare("SELECT id FROM session UNION SELECT session_id FROM run")?;
    Ok(stmt.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
  }
  pub fn unended_runs(&self) -> Result<Vec<crate::RunRow>> {
    rows::unended_runs(&self.conn())
  }
  /// The read-only open: `count` read-only connections on `path`, changing nothing. The file must exist and pass
  /// SQLite's quick check; it works while a [`StateDb`](crate::StateDb) writer is open, and a missing or damaged
  /// file fails with [`Error::Unusable`](crate::Error::Unusable).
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
    Ok(Self {
      pool: Arc::new(ReaderPool {
        path: path.to_path_buf(),
        conns: conns.into_iter().map(Mutex::new).collect(),
        next: AtomicUsize::new(0),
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
    rows::get_session(&conn, id)
  }

  /// The children of the session `task_parent_id`.
  pub fn session_children(&self, task_parent_id: &str) -> Result<Vec<SessionRow>> {
    let conn = self.conn();
    rows::session_children(&conn, task_parent_id)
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
    user_version(&conn)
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

/// One read-only connection on `path`.
fn open_reader(path: &Path) -> Result<Connection> {
  if matches!(path.try_exists(), Ok(false)) {
    return Err(Error::unusable(format!("no database at {}", path.display())));
  }
  let conn = Connection::open_with_flags(
    path,
    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
  )
  .map_err(|error| open_error(path, error))?;
  conn.busy_timeout(BUSY_TIMEOUT)?;
  Ok(conn)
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
  } else {
    Err(Error::unusable(format!(
      "{} fails SQLite's quick_check: {}",
      path.display(),
      problems.join("; ")
    )))
  }
}

/// The error an open-phase failure maps to: a busy or locked file stays [`Error::Sqlite`] so a caller can retry;
/// anything else means the file cannot serve and gets [`Error::Unusable`].
pub(crate) fn open_error(path: &Path, error: rusqlite::Error) -> Error {
  if Error::storage(&error) {
    return Error::Storage(format!("{}: {error}", path.display()));
  }
  match &error {
    rusqlite::Error::SqliteFailure(failure, _)
      if matches!(failure.code, ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) =>
    {
      Error::Sqlite(error)
    }
    _ => Error::unusable(format!("cannot open {}: {error}", path.display())),
  }
}

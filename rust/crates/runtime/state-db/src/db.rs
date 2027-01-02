//! [`StateDb`]: the one handle on the state database file. A write open creates the file when missing, puts it in
//! WAL mode with `synchronous=FULL`, creates this version's tables, and lowers a `user_version` above what this
//! build knows back to [`USER_VERSION`]. A read-only open changes nothing and works while a writer is open.
//!
//! The crate deletes and renames nothing: a damaged file — one SQLite calls corrupt or not a database, or one
//! `quick_check` fails — fails the open with [`Error::Unusable`], so a later caller can rebuild it. A lock, a
//! full disk, a missing permission or an I/O error fails the open with its own class and leaves the file in
//! place.

use std::any::Any;
use std::fmt::{self, Debug, Formatter};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use rusqlite::{Connection, OpenFlags};

use crate::Tx;
use crate::error::{Error, Result};
use crate::reader::{BUSY_TIMEOUT, StateReader, open_error, quick_check};
use crate::schema::{self, USER_VERSION};
use crate::writer::{self, Job, Reply, Shared};

/// Options for [`StateDb::open`].
#[derive(Default)]
pub struct OpenOptions {
  /// The function a detached write's failure is reported to, when the caller gave one at the open.
  pub on_detached_error: Option<Arc<dyn Fn(Error) + Send + Sync>>,
  /// Leave a `user_version` above this build's own in place instead of lowering it. `state copy` opens a
  /// version-2 database without handing the files the decision back; every other open lowers it, so a later
  /// version's file is imported again.
  pub preserve_user_version: bool,
}

/// The state database: the writer queue, the read pool, and the file they serve.
///
/// `StateDb` is `Send + Sync`; share one handle. [`StateDb::close`] finishes every job handed in before it
/// returns, and [`Drop`] does the same without reporting errors.
pub struct StateDb {
  path: PathBuf,
  /// The writer thread's job queue; `None` once closed.
  tx: Mutex<Option<Sender<Job>>>,
  /// The writer thread, joined by [`StateDb::close`].
  join: Mutex<Option<JoinHandle<()>>>,
  /// What the writer shares with the handle: the detached-error hook and the commit count.
  shared: Arc<Shared>,
  /// The read-only pool.
  readers: StateReader,
}

impl StateDb {
  /// Open the state database at `path` for writing: create the file and this version's tables when missing, enter
  /// WAL mode with `synchronous=FULL`, and settle `user_version` — lowered to this build's own unless
  /// [`OpenOptions::preserve_user_version`] says otherwise. `path` is a file path, not a URI or `:memory:`.
  ///
  /// A damaged file fails with [`Error::Unusable`]; nothing is deleted or renamed. A lock, a full disk, a
  /// missing permission or an I/O error fails with its own class and leaves the file in place.
  pub fn open(path: impl AsRef<Path>, options: OpenOptions) -> Result<Self> {
    let path = path.as_ref().to_path_buf();
    let conn = open_write_connection(&path, options.preserve_user_version)?;
    let shared =
      Arc::new(Shared { on_detached_error: options.on_detached_error, commits: AtomicU64::new(0) });
    let (tx, rx) = channel::<Job>();
    let join = writer::spawn(conn, rx, Arc::clone(&shared)).map_err(|error| {
      Error::failure(format!("cannot start the state database writer: {error}"))
    })?;
    // The write open already ran quick_check on this file; the pool opens its connections without checking again.
    let readers = StateReader::open_pool(&path, false)?;
    Ok(Self { path, tx: Mutex::new(Some(tx)), join: Mutex::new(Some(join)), shared, readers })
  }

  /// The database file.
  pub fn path(&self) -> &Path {
    &self.path
  }

  /// A read handle on the same file: the queries never wait for the writer.
  pub fn reader(&self) -> StateReader {
    self.readers.clone()
  }

  /// The database's `PRAGMA user_version`.
  pub fn user_version(&self) -> Result<u32> {
    self.readers.user_version()
  }

  /// Raise `user_version` to `version` through a write, under [`crate::Tx::set_user_version`]'s rules: the number
  /// only rises through this call, and a value above [`USER_VERSION`] is refused.
  pub fn set_user_version(&self, version: u32) -> Result<()> {
    self.write(move |tx| tx.set_user_version(version))
  }

  /// Hand `job` to the writer and wait for its answer: the value comes back only after the commit that holds the
  /// job's work has reached the disk. Jobs that were already queued join the same commit, at most
  /// [`MAX_BATCH`](crate::schema::MAX_BATCH) in arrival order; a job that fails is undone alone while the rest of
  /// its group commits.
  ///
  /// A full disk, a busy file, or a stopped writer reaches the caller as an error; no caller waits for ever.
  pub fn write<T, F>(&self, job: F) -> Result<T>
  where
    F: FnOnce(&mut Tx<'_>) -> Result<T> + Send + 'static,
    T: Send + 'static,
  {
    let (sender, receiver) = channel();
    let work = move |tx: &mut Tx<'_>| job(tx).map(|value| Box::new(value) as Box<dyn Any + Send>);
    self.enqueue(Job { work: Box::new(work), reply: Reply::Wait(sender) })?;
    let boxed = receiver.recv().map_err(|_| Error::WriterStopped)??;
    boxed
      .downcast::<T>()
      .map(|boxed| *boxed)
      .map_err(|_| Error::failure("a write job answered a value of another type"))
  }

  /// Hand `job` to the writer without waiting for its answer. A failure goes to the function given at the open;
  /// without one it is dropped.
  pub fn submit<F>(&self, job: F) -> Result<()>
  where
    F: FnOnce(&mut Tx<'_>) -> Result<()> + Send + 'static,
  {
    self.submit_then(job, |_| {})
  }

  /// [`StateDb::submit`] for a caller that must hear of lost work: `undone` runs on the writer thread when the
  /// job's work did not commit, whether the job failed or its group did before or after it ran.
  pub fn submit_or<F>(&self, job: F, undone: impl FnOnce() + Send + 'static) -> Result<()>
  where
    F: FnOnce(&mut Tx<'_>) -> Result<()> + Send + 'static,
  {
    self.submit_then(job, move |committed| {
      if !committed {
        undone();
      }
    })
  }

  /// [`StateDb::submit`] for a caller that counts its jobs: `decided` runs on the writer thread once the job's group is
  /// decided, with `true` only after the `COMMIT` that holds the job's work returned. A job that is never decided, as
  /// when this call fails or the writer stops, drops `decided` without a call.
  pub fn submit_then<F>(&self, job: F, decided: impl FnOnce(bool) + Send + 'static) -> Result<()>
  where
    F: FnOnce(&mut Tx<'_>) -> Result<()> + Send + 'static,
  {
    let work = move |tx: &mut Tx<'_>| job(tx).map(|()| Box::new(()) as Box<dyn Any + Send>);
    self.enqueue(Job { work: Box::new(work), reply: Reply::Detached(Box::new(decided)) })
  }

  /// Put `job` on the writer's queue, or fail when the writer is closed or stopped.
  fn enqueue(&self, job: Job) -> Result<()> {
    let sender = self
      .tx
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner())
      .clone()
      .ok_or(Error::Closed)?;
    sender.send(job).map_err(|_| Error::WriterStopped)
  }

  /// The commits the writer has made: a count for tests and metrics. It rises once per `COMMIT` that reached the
  /// disk, so concurrent [`StateDb::write`] callers can share one.
  pub fn commits(&self) -> u64 {
    self.shared.commits.load(Ordering::Relaxed)
  }

  /// Finish every job handed in, then stop the writer. `close` is idempotent; a second call answers `Ok`.
  pub fn close(&self) -> Result<()> {
    // Take the sender out so the writer's channel closes once the queue drains; the writer then ends its loop.
    let sender = self.tx.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
    drop(sender);
    let join = self.join.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
    if let Some(join) = join {
      join.join().map_err(|_| Error::WriterStopped)?;
    }
    Ok(())
  }
}

impl Debug for StateDb {
  fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
    f.debug_struct("StateDb").field("path", &self.path).finish_non_exhaustive()
  }
}

impl Drop for StateDb {
  fn drop(&mut self) {
    // Drain handed-in work and stop the writer; errors have nowhere to go here.
    let _ = self.close();
  }
}

/// The write connection's open: flags, busy timeout, WAL with `synchronous=FULL`, quick_check, this version's
/// tables, and the `user_version` settle — in that order, so a higher number is lowered before any other write.
/// `preserve_user_version` keeps a higher number: `state copy` settles marks on a version-2 file without ending
/// the version that owes them.
fn open_write_connection(path: &Path, preserve_user_version: bool) -> Result<Connection> {
  if path.as_os_str() == ":memory:" {
    return Err(Error::failure("the state database is a file, not :memory:"));
  }
  if let Some(parent) = path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
    fs::create_dir_all(parent).map_err(|error| {
      Error::Storage(format!("cannot create the directory of {}: {error}", path.display()))
    })?;
  }
  let conn = Connection::open_with_flags(
    path,
    OpenFlags::SQLITE_OPEN_READ_WRITE
      | OpenFlags::SQLITE_OPEN_CREATE
      | OpenFlags::SQLITE_OPEN_NO_MUTEX,
  )
  .map_err(|error| open_error(path, error))?;
  conn.busy_timeout(BUSY_TIMEOUT).map_err(|error| open_error(path, error))?;
  conn.execute_batch("PRAGMA synchronous = FULL").map_err(|error| open_error(path, error))?;
  enter_wal(&conn, path)?;
  quick_check(&conn, path)?;
  // This version's tables and the `user_version` settle land in one step: a higher number is lowered before any
  // other write, and a failure leaves the file as it was found.
  conn.execute_batch("BEGIN IMMEDIATE").map_err(|error| open_error(path, error))?;
  let applied = settle_user_version(&conn, preserve_user_version)
    .and_then(|()| conn.execute_batch(&schema::schema_sql()))
    .and_then(|()| schema::migrate(&conn).map(|_| ()));
  match applied {
    Ok(()) => conn.execute_batch("COMMIT").map_err(|error| open_error(path, error))?,
    Err(error) => {
      let _ = conn.execute_batch("ROLLBACK");
      return Err(open_error(path, error));
    }
  }
  Ok(conn)
}

/// `PRAGMA journal_mode = WAL`, verified: a file that cannot enter WAL cannot serve this crate's durability.
fn enter_wal(conn: &Connection, path: &Path) -> Result<()> {
  let mode = conn
    .query_row("PRAGMA journal_mode = WAL", [], |row| row.get::<_, String>(0))
    .map_err(|error| open_error(path, error))?;
  if mode != "wal" {
    return Err(Error::failure(format!(
      "{} could not enter WAL mode (journal_mode is {mode:?})",
      path.display()
    )));
  }
  Ok(())
}

/// A `user_version` above what this build knows means a later version wrote the file; lower it to
/// [`USER_VERSION`] now, before any other write, so the later version's "import again" signal survives.
/// `preserve` leaves the number: the caller works on the file under the later version's rules. The number is
/// written back even when it does not change: on a file SQLite opened read-only — its fallback when the write
/// open's `O_RDWR` is refused — every other step of the open is a no-op, and this header write is what fails
/// the open instead of serving a handle whose writes all fail later.
fn settle_user_version(conn: &Connection, preserve: bool) -> rusqlite::Result<()> {
  let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
  let settled =
    if version > i64::from(USER_VERSION) && !preserve { i64::from(USER_VERSION) } else { version };
  conn.pragma_update(None, "user_version", settled)?;
  Ok(())
}

#[cfg(test)]
mod tests {
  use std::time::{Duration, Instant};

  use tempfile::TempDir;

  use super::*;
  use crate::{RunRow, SessionRow};

  fn temp_db() -> (TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite3");
    (dir, path)
  }

  #[test]
  fn open_creates_the_file_in_wal_with_version_zero() {
    let (_dir, path) = temp_db();
    let db = StateDb::open(&path, OpenOptions::default()).unwrap();
    assert!(path.exists());
    assert_eq!(db.user_version().unwrap(), 0);
    let conn = Connection::open(&path).unwrap();
    let mode: String = conn.pragma_query_value(None, "journal_mode", |row| row.get(0)).unwrap();
    assert_eq!(mode, "wal");
    let sync: i64 = conn.pragma_query_value(None, "synchronous", |row| row.get(0)).unwrap();
    assert_eq!(sync, 2, "synchronous=FULL");
  }

  #[test]
  fn write_and_read_round_trip() {
    let (_dir, path) = temp_db();
    let db = StateDb::open(&path, OpenOptions::default()).unwrap();
    db.write(|tx| {
      tx.upsert_session(&SessionRow::new(
        "s1",
        r#"{"id":"s1","status":"active"}"#,
        r#"{"state":"open"}"#,
      ))?;
      tx.upsert_run(&RunRow::new(
        "r1",
        "s1",
        r#"{"id":"r1","pid":9}"#,
        r#"{"outcome":"success"}"#,
      ))?;
      Ok(())
    })
    .unwrap();
    let reader = db.reader();
    let session = reader.get_session("s1").unwrap().unwrap();
    assert_eq!(session.status.as_deref(), Some("active"));
    let run = reader.get_run("s1", "r1").unwrap().unwrap();
    assert_eq!(run.outcome.as_deref(), Some("success"));
    assert_eq!(run.pid, Some(9));
    db.close().unwrap();
  }

  #[test]
  fn user_version_only_rises_through_the_call() {
    let (_dir, path) = temp_db();
    let db = StateDb::open(&path, OpenOptions::default()).unwrap();
    assert_eq!(db.user_version().unwrap(), 0);
    db.set_user_version(USER_VERSION).unwrap();
    assert_eq!(db.user_version().unwrap(), 1);
    db.set_user_version(USER_VERSION).unwrap();
    assert!(db.set_user_version(0).is_err(), "the number never lowers");
    assert!(db.set_user_version(USER_VERSION + 1).is_err(), "above the known highest");
    db.write(|tx| {
      assert_eq!(tx.user_version()?, 1);
      Ok(())
    })
    .unwrap();
  }

  #[test]
  fn a_later_version_number_is_reset_on_open() {
    let (_dir, path) = temp_db();
    {
      let db = StateDb::open(&path, OpenOptions::default()).unwrap();
      db.set_user_version(USER_VERSION).unwrap();
      db.close().unwrap();
    }
    let conn = Connection::open(&path).unwrap();
    conn.pragma_update(None, "user_version", 9).unwrap();
    drop(conn);
    let db = StateDb::open(&path, OpenOptions::default()).unwrap();
    assert_eq!(db.user_version().unwrap(), 1, "a higher number resets to this build's own");
  }

  #[test]
  fn close_drains_handed_in_work_and_refuses_later_writes() {
    let (_dir, path) = temp_db();
    let db = StateDb::open(&path, OpenOptions::default()).unwrap();
    for i in 0..50 {
      db.submit(move |tx| {
        tx.upsert_session(&SessionRow::new(format!("s{i}"), format!(r#"{{"id":"s{i}"}}"#), "{}"))?;
        Ok(())
      })
      .unwrap();
    }
    db.close().unwrap();
    db.close().unwrap();
    assert!(matches!(db.write(|_| Ok(1)).unwrap_err(), Error::Closed));
    let db = StateDb::open(&path, OpenOptions::default()).unwrap();
    let reader = db.reader();
    for i in 0..50 {
      assert!(reader.get_session(&format!("s{i}")).unwrap().is_some(), "s{i} must have committed");
    }
  }

  #[test]
  fn a_detached_failure_reaches_the_open_hook() {
    let (_dir, path) = temp_db();
    let errors = Arc::new(Mutex::new(Vec::new()));
    let hook_errors = Arc::clone(&errors);
    let options = OpenOptions {
      on_detached_error: Some(Arc::new(move |error| {
        hook_errors.lock().unwrap().push(error.to_string());
      })),
      ..Default::default()
    };
    let db = StateDb::open(&path, options).unwrap();
    db.submit(|_tx| Err(Error::failure("the detached job failed"))).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
      if !errors.lock().unwrap().is_empty() {
        break;
      }
      assert!(Instant::now() < deadline, "the hook never heard the failure");
      std::thread::sleep(Duration::from_millis(10));
    }
    assert!(errors.lock().unwrap()[0].contains("the detached job failed"));
  }

  #[test]
  fn a_panicking_job_fails_alone_and_the_writer_survives() {
    let (_dir, path) = temp_db();
    let db = StateDb::open(&path, OpenOptions::default()).unwrap();
    let error = db.write(|_tx| -> Result<()> { panic!("job boom") }).unwrap_err();
    assert!(error.to_string().contains("panicked"), "{error}");
    db.write(|tx| {
      tx.upsert_session(&SessionRow::new("after", r#"{"id":"after"}"#, "{}"))?;
      Ok(())
    })
    .unwrap();
    assert!(db.reader().get_session("after").unwrap().is_some());
  }

  #[test]
  fn a_missing_file_fails_the_read_only_open_clearly() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("state.sqlite3");
    let error = StateReader::open(&missing).unwrap_err();
    assert!(matches!(error, Error::Failure(_)), "{error:?}");
    // The write open creates the file, and a read-only open then works beside the writer.
    let db = StateDb::open(&missing, OpenOptions::default()).unwrap();
    StateReader::open(&missing).unwrap();
    db.close().unwrap();
  }

  #[test]
  fn a_directory_path_cannot_be_opened() {
    let dir = tempfile::tempdir().unwrap();
    assert!(StateDb::open(dir.path(), OpenOptions::default()).is_err());
  }

  #[test]
  fn garbage_is_unusable() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite3");
    std::fs::write(&path, vec![0xAB; 8192]).unwrap();
    let error = StateDb::open(&path, OpenOptions::default()).unwrap_err();
    assert!(matches!(error, Error::Unusable(_)), "{error:?}");
    let error = StateReader::open(&path).unwrap_err();
    assert!(matches!(error, Error::Unusable(_)), "{error:?}");
  }
}

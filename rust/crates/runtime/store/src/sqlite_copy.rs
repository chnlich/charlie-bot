//! A copy of a SQLite database that other connections are writing.

use std::path::Path;
use std::time::Duration;

use anyhow::Context;
use rusqlite::backup::Backup;
use rusqlite::{Connection, OpenFlags};

/// The pause before [`consistent_copy`] tries again when the source is momentarily locked.
const COPY_RETRY_PAUSE: Duration = Duration::from_millis(10);

/// A consistent copy of the database at `source` written to `target`, made with SQLite's online backup while other
/// connections keep writing. The copy holds the database as of one point in time and keeps the source's page
/// layout, so a snapshot of it deduplicates against the previous night's copy where a rebuilt copy would not.
/// The whole database is copied in one step, under one read snapshot: a WAL writer is not blocked by it, while a copy
/// in several steps restarts from the first page after every commit and may never finish.
/// `target` is created, or overwritten when it already holds a database; a source that is no database fails the
/// copy. The caller removes a stale `target` first when a partial copy would mislead it.
pub fn consistent_copy(source: &Path, target: &Path) -> anyhow::Result<()> {
  // No CREATE flag: a missing source fails the open instead of becoming an empty database.
  let source_conn = Connection::open_with_flags(source, OpenFlags::SQLITE_OPEN_READ_WRITE)
    .with_context(|| format!("opening database {}", source.display()))?;
  let mut target_conn = Connection::open(target)
    .with_context(|| format!("creating database copy {}", target.display()))?;
  let copy = Backup::new(&source_conn, &mut target_conn)
    .with_context(|| format!("starting the database copy at {}", target.display()))?;
  copy
    .run_to_completion(i32::MAX, COPY_RETRY_PAUSE, None)
    .with_context(|| format!("copying database {} to {}", source.display(), target.display()))?;
  Ok(())
}

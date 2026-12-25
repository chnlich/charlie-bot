//! The layout of the Devin CLI's session store: `<data home>/devin/cli/sessions.db`, whose `sessions` table holds one
//! row per conversation, with its id and its `last_activity_at` in epoch seconds. CharlieBot only reads it.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OpenFlags, OptionalExtension};

/// The end of a Devin CLI directory under its data home.
pub const CLI_DIR: &str = "devin/cli";
/// The CLI's database under its `devin/cli` directory.
const DATABASE: &str = "sessions.db";
/// How long a read waits for a writer's lock before it gives up.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// The database of the CLI directory `cli_dir`.
pub fn database(cli_dir: &Path) -> PathBuf {
  cli_dir.join(DATABASE)
}

/// The database under the XDG data directory `data_home`.
pub fn database_in(data_home: &Path) -> PathBuf {
  database(&data_home.join(CLI_DIR))
}

/// The database of `cli_dir`, opened read-only, with the columns CharlieBot reads checked.
pub fn open(cli_dir: &Path) -> Result<Connection> {
  let path = database(cli_dir);
  if !path.is_file() {
    bail!("{} is missing", path.display());
  }
  let connection = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
    .with_context(|| format!("opening {}", path.display()))?;
  connection.busy_timeout(BUSY_TIMEOUT)?;
  let columns = strings(&connection, "SELECT name FROM pragma_table_info('sessions')")
    .with_context(|| format!("reading {}", path.display()))?;
  for needed in ["id", "last_activity_at"] {
    if !columns.iter().any(|column| column == needed) {
      bail!("unknown table layout in {}: no column sessions.{needed}", path.display());
    }
  }
  Ok(connection)
}

/// The first column of every row of `query`.
pub fn strings(connection: &Connection, query: &str) -> Result<Vec<String>> {
  let mut statement = connection.prepare(query)?;
  let rows = statement.query_map([], |row| row.get(0))?;
  Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The last activity of the conversation whose id is exactly `id`.
pub fn last_activity(cli_dir: &Path, id: &str) -> Result<Option<i64>> {
  open(cli_dir)?
    .query_row("SELECT last_activity_at FROM sessions WHERE id = ?1", [id], |row| row.get(0))
    .optional()
    .with_context(|| format!("reading conversation {id}"))
}

/// Whether the store of `cli_dir` holds the conversation `id`. A host without the database holds none; a database that
/// cannot be read (locked, or of an unknown layout) is an error.
pub fn holds(cli_dir: &Path, id: &str) -> Result<bool> {
  if !database(cli_dir).is_file() {
    return Ok(false);
  }
  Ok(last_activity(cli_dir, id)?.is_some())
}

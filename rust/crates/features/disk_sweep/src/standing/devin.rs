//! The Devin CLI layout of the transcript classes. A root is a `<data home>/devin/cli` directory: its `sessions.db`
//! holds every conversation, and one unit is one row of `sessions`, named by the path `<root>/<id>`, which is not a
//! file. The unit's idle time comes from `last_activity_at`, in seconds. The database is only ever read here; a unit is
//! deleted by `devin rm --force` with `XDG_DATA_HOME` set to the root's data home, which leaves the file's size as it
//! is (SQLite reuses the freed pages), so a unit lists and frees no bytes.
//!
//! A database that is missing, locked, unreadable or of an unknown layout skips its root with the reason, and nothing
//! of that root is selected.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use charliebot_core::config::sessions_dir_in;
use charliebot_core::paths;
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags, OptionalExtension};

use super::age;
use super::closed::ClosedSessions;
use super::deadline::Deadline;
use super::kept::{Guard, Kept};
use super::resume_guard::{self, Ids};
use super::types::{Candidate, Judge, SkippedRoot};
use super::{guards, records::PathResult};
use crate::config::ClassName;

/// The CLI's database under its `devin/cli` directory.
const DATABASE: &str = "sessions.db";
/// The end of a Devin CLI directory under its data home. `devin rm` reaches no other place.
const CLI_DIR: &str = "devin/cli";
/// How long a read waits for a writer's lock before it gives up.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
/// How long one `devin rm` may run before it is killed. SQLite rolls back a delete that was cut.
const REMOVE_TIMEOUT: Duration = Duration::from_secs(60);
/// The longest the delete stage uses one read of the resume ids, counted from the end of the read, so a slow read is
/// never repeated for the next unit. A read scans every session and run record, so it cannot be made per unit; a
/// conversation that a session takes up in between has a new `last_activity_at`, which the check before each delete
/// reads. Whether a naming session has closed its task is read again for every unit.
const OWNERS_REFRESH: Duration = Duration::from_secs(300);

/// Whether `root` is a Devin CLI directory: it holds `sessions.db`, or it is a `devin/cli` directory whose database is
/// missing, which is reported.
pub(super) fn is_root(root: &Path) -> bool {
  root.join(DATABASE).is_file() || (root.ends_with(CLI_DIR) && root.is_dir())
}

/// Who owns a conversation, as one class sees it.
enum Owner {
  /// The class may delete it, once it is idle.
  Selectable,
  /// Another class's unit, or one with a live owner that the class does not report.
  Other,
  /// A session or run record resumes it.
  Kept(PathBuf),
}

/// `transcripts` takes a conversation that no record names; `closed_transcripts` takes one whose naming sessions have
/// all closed their task.
fn owner(class: ClassName, id: &str, ids: &Ids, closed: &mut ClosedSessions) -> Result<Owner> {
  let named = ids.get(id).map(Vec::as_slice).unwrap_or_default();
  if class != ClassName::ClosedTranscripts {
    return Ok(match named.first() {
      Some(first) => Owner::Kept(first.record.clone()),
      None => Owner::Selectable,
    });
  }
  if named.is_empty() {
    return Ok(Owner::Other);
  }
  for name in named {
    if !closed.is_closed(&name.session)? {
      return Ok(Owner::Other);
    }
  }
  Ok(Owner::Selectable)
}

fn idle(now: DateTime<Utc>, hours: u64, last_activity: i64) -> bool {
  age::unchanged_longer_than(now, hours, i128::from(last_activity) * 1_000_000_000)
}

/// The units of the Devin root `root`, appended to `candidates`, `kept` and `skipped`. Returns whether the run deadline
/// passed before the last unit.
#[allow(clippy::too_many_arguments)]
pub(super) fn select(
  root: &Path,
  protected: &[PathBuf],
  judge: Judge,
  ids: &Ids,
  closed: &mut ClosedSessions,
  deadline: &Deadline,
  candidates: &mut Vec<Candidate>,
  kept: &mut Vec<Kept>,
  skipped: &mut Vec<SkippedRoot>,
) -> Result<bool> {
  let real_root = paths::realpath(root);
  guards::check_entry(&real_root, &real_root.join(DATABASE), protected, None)?;
  let conversations = match data_home(&real_root).and_then(|_| conversations(&real_root)) {
    Ok(conversations) => conversations,
    Err(error) => {
      skipped.push(SkippedRoot { root: real_root, reason: format!("{error:#}") });
      return Ok(false);
    }
  };
  for (id, last_activity) in conversations {
    if deadline.expired() {
      return Ok(true);
    }
    if !idle(judge.now, judge.hours, last_activity) {
      continue;
    }
    let path = real_root.join(&id);
    match owner(judge.class, &id, ids, closed)? {
      Owner::Selectable => {
        let path = guards::check_entry(&real_root, &path, protected, None)?;
        candidates.push(Candidate {
          path,
          bytes: 0,
          root: real_root.clone(),
          uv_cache: None,
          devin_session: Some(id),
        });
      }
      Owner::Kept(record) => kept.push(Kept::of(judge.class, &path, Guard::Resume, &record)),
      Owner::Other => {}
    }
  }
  Ok(false)
}

/// The data home that `devin rm` must be given to reach the database of `root`.
fn data_home(root: &Path) -> Result<&Path> {
  if !root.ends_with(CLI_DIR) {
    bail!("not a <data home>/{CLI_DIR} directory, so `devin rm` cannot reach its database");
  }
  root.ancestors().nth(2).context("the Devin CLI directory has no data home")
}

/// The database of `root`, opened read-only, with the columns this module reads checked.
fn open(root: &Path) -> Result<Connection> {
  let path = root.join(DATABASE);
  if !path.is_file() {
    bail!("{} is missing", path.display());
  }
  let database = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
    .with_context(|| format!("opening {}", path.display()))?;
  database.busy_timeout(BUSY_TIMEOUT)?;
  let columns = strings(&database, "SELECT name FROM pragma_table_info('sessions')")
    .with_context(|| format!("reading {}", path.display()))?;
  for needed in ["id", "last_activity_at"] {
    if !columns.iter().any(|column| column == needed) {
      bail!("unknown table layout in {}: no column sessions.{needed}", path.display());
    }
  }
  Ok(database)
}

fn strings(database: &Connection, query: &str) -> Result<Vec<String>> {
  let mut statement = database.prepare(query)?;
  let rows = statement.query_map([], |row| row.get(0))?;
  Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Every conversation of `root` with its last activity in epoch seconds, in id order.
fn conversations(root: &Path) -> Result<Vec<(String, i64)>> {
  let database = open(root)?;
  let mut statement = database.prepare("SELECT id, last_activity_at FROM sessions ORDER BY id")?;
  let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
  rows
    .collect::<rusqlite::Result<_>>()
    .with_context(|| format!("unknown table layout in {}", root.join(DATABASE).display()))
}

/// The last activity of the conversation whose id is exactly `id`.
fn last_activity(root: &Path, id: &str) -> Result<Option<i64>> {
  let database = open(root)?;
  database
    .query_row("SELECT last_activity_at FROM sessions WHERE id = ?1", [id], |row| row.get(0))
    .optional()
    .with_context(|| format!("reading conversation {id}"))
}

/// The tables of `root` that still hold a row of the conversation `id`: `sessions`, and every table with a
/// `session_id` column.
fn tables_holding(root: &Path, id: &str) -> Result<Vec<String>> {
  let database = open(root)?;
  let mut tables = strings(
    &database,
    "SELECT m.name FROM sqlite_master m, pragma_table_info(m.name) c WHERE m.type = 'table' AND c.name = 'session_id'",
  )?;
  tables.push("sessions".to_string());
  let mut holding = Vec::new();
  for table in tables {
    let column = if table == "sessions" { "id" } else { "session_id" };
    let quoted = table.replace('"', "\"\"");
    let query = format!("SELECT EXISTS(SELECT 1 FROM \"{quoted}\" WHERE {column} = ?1)");
    if database.query_row(&query, [id], |row| row.get::<_, bool>(0))? {
      holding.push(table);
    }
  }
  Ok(holding)
}

/// The delete stage's view of the resume ids: read at the first Devin unit, and again after `OWNERS_REFRESH`.
#[derive(Default)]
pub(super) struct Owners {
  read: Option<(Instant, Ids)>,
}

/// What the delete of one unit reads besides the unit.
pub(super) struct Removal<'a> {
  pub(super) class: ClassName,
  pub(super) now: DateTime<Utc>,
  pub(super) hours: u64,
  pub(super) home: &'a Path,
  pub(super) command: &'a str,
  pub(super) deadline: &'a Deadline,
}

/// Rechecks the conversation `id` of `root` and deletes it. An error is a failed read of the session records, which
/// stops the run; a database that cannot be read, a failed `devin rm` and rows left behind fail this unit alone.
pub(super) fn remove(
  root: &Path,
  id: &str,
  removal: &Removal<'_>,
  owners: &mut Owners,
) -> Result<PathResult> {
  let current = match owners.read.take() {
    Some(read) if read.0.elapsed() < OWNERS_REFRESH => read,
    _ => {
      let ids = resume_guard::load(&sessions_dir_in(removal.home))?;
      (Instant::now(), ids)
    }
  };
  let (_, ids) = owners.read.insert(current);
  // Not cached: a closed task may reopen during the sweep.
  let mut closed = ClosedSessions::default();
  if !matches!(owner(removal.class, id, ids, &mut closed)?, Owner::Selectable) {
    return Ok(PathResult::Kept("resume".to_string()));
  }
  if removal.deadline.expired() {
    return Ok(PathResult::NotRun);
  }
  Ok(delete(root, id, removal).unwrap_or_else(|error| PathResult::Failed(format!("{error:#}"))))
}

/// The idle check, the CLI's delete and the check of its rows. The id is looked up exactly just before the delete:
/// `devin rm` also takes a prefix of an id, so it must never be given an id that is gone.
fn delete(root: &Path, id: &str, removal: &Removal<'_>) -> Result<PathResult> {
  let data_home = data_home(root)?;
  match last_activity(root, id)? {
    None => return Ok(PathResult::Gone),
    Some(last) if !idle(removal.now, removal.hours, last) => {
      return Ok(PathResult::Kept("changed".to_string()));
    }
    Some(_) => {}
  }
  run_remove(removal.command, data_home, id)?;
  let holding = tables_holding(root, id)?;
  if !holding.is_empty() {
    bail!("`devin rm` left rows of {id} in {}", holding.join(", "));
  }
  Ok(PathResult::Deleted)
}

/// `devin rm --force` of `id` under `data_home`. `--process-model in-process` keeps the CLI from leaving a daemon.
fn run_remove(command: &str, data_home: &Path, id: &str) -> Result<()> {
  let mut child = Command::new(command)
    .args(["rm", "--force", "--process-model", "in-process", "--", id])
    .env(paths::XDG_DATA_HOME_ENV, data_home)
    .current_dir(data_home)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::piped())
    .spawn()
    .with_context(|| format!("running {command} rm"))?;
  let started = Instant::now();
  let status = loop {
    if let Some(status) = child.try_wait()? {
      break status;
    }
    if started.elapsed() >= REMOVE_TIMEOUT {
      child.kill()?;
      child.wait()?;
      bail!("`devin rm` of {id} ran past {} s and was killed", REMOVE_TIMEOUT.as_secs());
    }
    std::thread::sleep(Duration::from_millis(20));
  };
  if status.success() {
    return Ok(());
  }
  let mut stderr = String::new();
  if let Some(mut pipe) = child.stderr.take() {
    pipe.read_to_string(&mut stderr)?;
  }
  bail!("`devin rm` of {id} exited with {status}: {}", stderr.trim());
}

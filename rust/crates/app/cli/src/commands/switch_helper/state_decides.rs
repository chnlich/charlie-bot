//! `state-decides HOME`: prints `database` when the home's state database's `user_version` is 2 or more — the
//! database decides what the session files hold — and `files` for every other answer: no database, a version below
//! 2, or a file the read cannot open (the server rebuilds such a file from the files, so they decide). The open is
//! read-only, so the file, its `-wal` and its `-shm` stay as they were.
//!
//! scripts/switch/target-tree.sh asks the serving release's binary before a switch stops anything: `database`
//! with a target whose own switch-server.sh lacks the state-copy step refuses the switch, since that target could
//! not write the copies the database owes. Every other answer allows the target as before, and a binary that lacks
//! the verb answers the usage exit, which is no `database`.

use std::ffi::OsString;
use std::path::Path;

use charliebot_cli_common::exit::CliExit;
use charliebot_state_db::{FILE_NAME, StateReader};

use super::common::exact;

/// `state-decides HOME`: the gate. See the module comment for the answers.
pub fn main(args: &[OsString]) -> Result<(), CliExit> {
  let [home] = exact::<1>(args)?;
  println!("{}", decision(Path::new(&home)));
  Ok(())
}

/// `database` when the home's state database decides, `files` otherwise. A database that does not open or read
/// decides nothing the files do not: the server rebuilds it from them.
fn decision(home: &Path) -> &'static str {
  let version =
    StateReader::open(home.join(FILE_NAME)).ok().and_then(|reader| reader.user_version().ok());
  if version.is_some_and(|version| version >= 2) { "database" } else { "files" }
}

#[cfg(test)]
mod tests {
  use std::fs;

  use rusqlite::Connection;

  use super::*;

  /// The answer for a home whose state database is at `version`, written by hand: the crate's own open would
  /// refuse a version above the one it knows.
  fn decide_at(version: u32) -> &'static str {
    let dir = tempfile::tempdir().expect("the home");
    let conn = Connection::open(dir.path().join(FILE_NAME)).expect("the database");
    conn.pragma_update(None, "journal_mode", "WAL").expect("wal");
    conn.execute_batch("CREATE TABLE t (id INTEGER PRIMARY KEY)").expect("a table");
    conn.pragma_update(None, "user_version", version).expect("the version");
    let answer = decision(dir.path());
    drop(conn);
    answer
  }

  #[test]
  fn only_user_version_2_or_more_is_the_database_deciding() {
    let dir = tempfile::tempdir().expect("the home");
    assert_eq!(decision(dir.path()), "files", "no database");
    assert_eq!(decide_at(0), "files");
    assert_eq!(decide_at(1), "files");
    assert_eq!(decide_at(2), "database");
    assert_eq!(decide_at(3), "database");
  }

  #[test]
  fn the_read_leaves_the_database_and_its_wal_files_as_they_were() {
    let dir = tempfile::tempdir().expect("the home");
    // The writer stays open, so the -wal and -shm of the live database are beside it when the read runs.
    let conn = Connection::open(dir.path().join(FILE_NAME)).expect("the database");
    conn.pragma_update(None, "journal_mode", "WAL").expect("wal");
    conn
      .execute_batch("CREATE TABLE t (id INTEGER PRIMARY KEY); INSERT INTO t VALUES (1)")
      .expect("a row");
    conn.pragma_update(None, "user_version", 2).expect("the version");
    // The -shm is the readers' shared wal-index: its bytes move with every read, so only its size is held. The
    // database and the -wal must come through byte for byte.
    let database = dir.path().join(FILE_NAME);
    let wal = dir.path().join("state.sqlite3-wal");
    let shm = dir.path().join("state.sqlite3-shm");
    let before = (
      fs::read(&database).expect("the database"),
      fs::read(&wal).expect("the wal"),
      fs::metadata(&shm).expect("the shm").len(),
    );

    assert_eq!(decision(dir.path()), "database");

    assert_eq!(fs::read(&database).expect("the database"), before.0);
    assert_eq!(fs::read(&wal).expect("the wal"), before.1);
    assert_eq!(fs::metadata(&shm).expect("the shm").len(), before.2);
  }
}

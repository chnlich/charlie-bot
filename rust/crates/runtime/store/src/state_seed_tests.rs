//! The first index build with rows from the state database: the files decide, and a damaged database leaves no
//! state from a row behind.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Arc;

use charliebot_core::test_support::LogCapture;
use rusqlite::Connection;
use serde_json::json;

use crate::Store;
use crate::metadata::TaskProfile;
use crate::task_tree::tests::{append, create_node, make_store};

const CLOSE: &str = "{\"id\":\"file-close\",\"type\":\"task_closed\",\"outcome\":\"completed\"}\n";
const REOPEN: &str = "{\"id\":\"file-reopen\",\"type\":\"task_reopened\"}\n";

/// The ids of `names`' nodes in a home whose database holds their rows. The nodes in `closed` are closed.
async fn filled_home(home: &Path, names: &[&str], closed: &[&str]) -> Vec<String> {
  let store = make_store(home);
  let mut ids = Vec::new();
  for name in names {
    let id = create_node(&store, name, None, TaskProfile::Manager).await.id;
    if closed.contains(name) {
      append(&store, &id, json!({"type": "task_closed", "outcome": "completed"})).await;
    }
    ids.push(id);
  }
  store.sync_state(|| false).unwrap();
  ids
}

/// The task state of every root as the tree page shows it.
fn tree(store: &Store) -> BTreeMap<String, String> {
  let snapshot = store.task_tree_snapshot().unwrap();
  let page = store.task_tree_page(&snapshot, None, true, None, 100).unwrap();
  page.rows.iter().map(|row| (row.session_id.clone(), row.task_state.clone())).collect()
}

/// A store as a started server holds it once recovery has finished.
fn started(home: &Path) -> Arc<Store> {
  let store = Arc::new(make_store(home));
  store.start_state_seed();
  store.arm_state_seed();
  store
}

fn append_line(store: &Store, id: &str, line: &str) {
  let mut log = OpenOptions::new().append(true).open(store.chat_events_path(id)).unwrap();
  log.write_all(line.as_bytes()).unwrap();
}

/// The database of `home` on one connection, its write-ahead log folded into the main file.
fn database(home: &Path) -> Connection {
  let conn = Connection::open(home.join("state.sqlite3")).unwrap();
  conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(())).unwrap();
  conn
}

/// Rewrite one row's state and leave its marks, so that a state from the row differs from the files'.
fn set_row_state(home: &Path, id: &str, state: &str) {
  let conn = database(home);
  let facts = json!({ "state": state }).to_string();
  conn.execute("UPDATE session SET facts = ?1 WHERE id = ?2", [&facts, id]).unwrap();
}

/// Overwrite the first page of `table`.
fn damage_table(home: &Path, table: &str) {
  let conn = database(home);
  let root: i64 = conn
    .query_row("SELECT rootpage FROM sqlite_master WHERE name = ?1", [table], |row| row.get(0))
    .unwrap();
  let page: i64 = conn.pragma_query_value(None, "page_size", |row| row.get(0)).unwrap();
  drop(conn);
  let mut file = OpenOptions::new().write(true).open(home.join("state.sqlite3")).unwrap();
  file.seek(SeekFrom::Start(((root - 1) * page) as u64)).unwrap();
  file.write_all(&vec![0xff; page as usize]).unwrap();
}

#[tokio::test]
async fn the_files_win_over_a_row_that_no_longer_matches_them() {
  let home = tempfile::tempdir().unwrap();
  let ids = filled_home(home.path(), &["closed", "reopened", "deleted"], &["reopened"]).await;
  // The server is stopped, and the files alone change. No comparison runs.
  let files = make_store(home.path());
  append_line(&files, &ids[0], CLOSE);
  append_line(&files, &ids[1], REOPEN);
  fs::remove_dir_all(files.session_dir(&ids[2])).unwrap();

  let shown = tree(&started(home.path()));

  let expected =
    BTreeMap::from([(ids[0].clone(), "completed".into()), (ids[1].clone(), "open".into())]);
  assert_eq!(shown, expected);
}

#[tokio::test]
async fn a_matching_row_answers_without_a_log_read_and_an_append_reads_only_its_bytes() {
  let home = tempfile::tempdir().unwrap();
  let ids = filled_home(home.path(), &["closed", "open"], &["closed"]).await;
  let store = started(home.path());

  let shown = tree(&store);

  assert_eq!(shown[&ids[0]], "completed");
  assert_eq!(shown[&ids[1]], "open");
  assert_eq!(store.task_state_tail_read_count(), 0, "both states come from rows");
  append(&store, &ids[1], json!({"type": "task_closed", "outcome": "completed"})).await;
  assert_eq!(store.task_state_fast(&ids[1]).unwrap(), "completed");
  assert_eq!(store.task_state_tail_read_count(), 0, "the appended bytes alone are read");
}

#[tokio::test]
async fn an_event_appended_after_the_load_started_shows_in_the_tree() {
  let home = tempfile::tempdir().unwrap();
  let ids = filled_home(home.path(), &["late"], &[]).await;
  let store = started(home.path());
  append_line(&store, &ids[0], CLOSE);

  assert_eq!(tree(&store)[&ids[0]], "completed");
}

#[tokio::test]
async fn a_build_before_recovery_ends_uses_no_row() {
  let home = tempfile::tempdir().unwrap();
  let ids = filled_home(home.path(), &["early"], &[]).await;
  set_row_state(home.path(), &ids[0], "completed");
  let store = Arc::new(make_store(home.path()));
  store.start_state_seed();

  assert_eq!(tree(&store)[&ids[0]], "open");
}

#[tokio::test]
async fn a_database_that_gives_no_rows_leaves_the_files_and_logs_the_reason() {
  type Spoil = fn(&Path);
  let cases: [(Spoil, &str); 3] = [
    (|home| fs::remove_file(home.join("state.sqlite3")).unwrap(), "no state database file"),
    (|home| database(home).pragma_update(None, "user_version", 0).unwrap(), "user_version is 0"),
    (|home| damage_table(home, "session"), "malformed"),
  ];
  for (spoil, reason) in cases {
    let home = tempfile::tempdir().unwrap();
    let ids = filled_home(home.path(), &["node"], &["node"]).await;
    spoil(home.path());
    let logs = LogCapture::default();
    let _capture = logs.install();

    assert_eq!(tree(&started(home.path()))[&ids[0]], "completed", "{reason}");

    let text = logs.text();
    let line = text.lines().find(|line| line.contains("task_state_seed")).expect("the start line");
    assert!(line.contains(reason) && line.contains("rows_used=0"), "{line}");
  }
}

#[tokio::test]
async fn a_failed_quick_check_drops_the_states_from_rows_and_reports_once() {
  let home = tempfile::tempdir().unwrap();
  let ids = filled_home(home.path(), &["node"], &[]).await;
  set_row_state(home.path(), &ids[0], "completed");
  // The load reads the session table alone, so it succeeds; quick_check reads every table.
  damage_table(home.path(), "run");
  let store = started(home.path());
  store.enable_background_refresh();
  let mut rebuilds = store.take_state_rebuild_receiver().expect("the rebuild channel");
  let mut faults = store.take_state_fault_receiver().expect("the fault channel");
  assert_eq!(tree(&store)[&ids[0]], "completed", "the start used the row");

  store.sync_state(|| false).unwrap();

  assert_eq!(tree(&store)[&ids[0]], "open");
  assert!(rebuilds.try_recv().is_ok(), "the rebuild is reported");
  assert!(rebuilds.try_recv().is_err() && faults.try_recv().is_err(), "one message");
}

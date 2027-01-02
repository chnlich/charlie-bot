//! The repair against homes as a power cut, a cut repair or outside damage leaves them.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use charliebot_core::fsutil::{hold_background_syncs, skip_merge_wait, wait_for_background_syncs};
use charliebot_state_db::StateReader;
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::Store;
use crate::append_sync::SyncTicket;
use crate::chat_history_append::Stamp;
use crate::store::test_support::{TestStoreBuilder, make_test_store, write_manager_session};
use crate::test_doubles::blank_run_record;
use crate::write_faults::{
  SyncHold, cut_state_repair, enable_database_authority, hold_append_syncs, state_repair_was_cut,
};

const SESSION: &str = "s";

fn db_path(home: &Path) -> PathBuf {
  home.join(charliebot_state_db::FILE_NAME)
}

/// Append without waiting for the sync.
fn append(store: &Store, mut event: Value) -> SyncTicket {
  let appended = store.append_chat_event_checked(SESSION, &mut event, Stamp::Now, |_| Ok(true));
  appended.unwrap().unwrap().1
}

fn user(id: &str) -> Value {
  json!({"id": id, "type": "user", "actor": "user", "content": "made up"})
}

fn chat() -> Value {
  json!({"type": "assistant", "content": "made up"})
}

/// A session with one run, its rows derived, with the database deciding.
fn deciding() -> (tempfile::TempDir, Store) {
  skip_merge_wait();
  let (home, store) = make_test_store();
  write_manager_session(&store, SESSION);
  let log = store.chat_events_path(SESSION);
  fs::create_dir_all(log.parent().unwrap()).unwrap();
  fs::write(
    &log,
    r#"{"id":"tc","type":"task_created","actor":"user","timestamp":"2020-01-01T00:00:00Z"}
{"id":"m0","type":"user","actor":"user","content":"made up","timestamp":"2020-01-01T00:00:00Z"}
"#,
  )
  .unwrap();
  let record = blank_run_record(SESSION, "r0");
  let path = store.run_metadata_path(SESSION, &record.id);
  fs::create_dir_all(path.parent().unwrap()).unwrap();
  fs::write(path, crate::run_records::run_record_text(&record)).unwrap();
  let _ = store.load_chat_events_sync(SESSION).unwrap();
  let _ = store.node_state(SESSION).unwrap();
  store.sync_state(|| false).unwrap();
  store.drain_state_notes_through(&store);
  let conn = rusqlite::Connection::open(db_path(home.path())).unwrap();
  conn.pragma_update(None, "user_version", 2).unwrap();
  enable_database_authority(&store);
  (home, store)
}

/// A copy of `home` with the times of its files, which the marks hold.
fn copy_home(home: &Path) -> tempfile::TempDir {
  let copy = tempfile::tempdir().unwrap();
  let status = Command::new("cp").arg("-a").arg(home.join(".")).arg(copy.path()).status().unwrap();
  assert!(status.success());
  copy
}

/// A new store on `home`, with the database deciding, and what it reports to the operator.
fn open(home: &Path) -> (Store, UnboundedReceiver<String>) {
  let store = TestStoreBuilder::new(home).build().unwrap();
  enable_database_authority(&store);
  let reports = store.take_state_rebuild_receiver().unwrap();
  (store, reports)
}

fn reports(receiver: &mut UnboundedReceiver<String>) -> Vec<String> {
  std::iter::from_fn(|| receiver.try_recv().ok()).collect()
}

/// A small deterministic generator.
struct Rng(u64);

impl Rng {
  fn below(&mut self, bound: usize) -> usize {
    self.0 ^= self.0 >> 12;
    self.0 ^= self.0 << 25;
    self.0 ^= self.0 >> 27;
    (self.0.wrapping_mul(0x2545F4914F6CDD1D) % bound.max(1) as u64) as usize
  }
}

fn is_chat(line: &str) -> bool {
  let event: Value = serde_json::from_str(line).unwrap();
  crate::chat_event_type::is_chat_content(
    event["type"].as_str().unwrap_or_default(),
    event["content"].is_string(),
  )
}

/// A home as a power cut leaves it, and what the repair has to make of it.
struct PowerCut {
  home: tempfile::TempDir,
  log: String,
}

/// A seeded history with syncs held from a random point, then the home copied with each unsynced part lost.
fn power_cut(seed: u64) -> PowerCut {
  let mut rng = Rng(seed * 2 + 1);
  let (home, store) = deciding();
  let path = store.chat_events_path(SESSION);
  let mut hold: Option<SyncHold> = None;
  let mut docs = None;
  let mut tickets = Vec::new();
  let held_at = rng.below(6);
  let earlier_meta = fs::read(store.metadata_path(SESSION)).unwrap();
  for step in 0..12 {
    if step == held_at {
      for ticket in tickets.drain(..) {
        SyncTicket::wait(&ticket).unwrap();
      }
      wait_for_background_syncs();
      hold = Some(hold_append_syncs(&store, &path));
      docs = Some(hold_background_syncs());
    }
    match rng.below(7) {
      0 => tickets.push(append(&store, user(&format!("m{step}")))),
      1 => tickets.push(append(&store, chat())),
      2 => tickets.push(append(&store, json!({"type": "task_closed", "actor": "system"}))),
      3 => tickets.push(append(&store, json!({"type": "task_reopened", "actor": "system"}))),
      4 => tickets.push(append(&store, user("m0"))),
      5 => {
        let mut record = blank_run_record(SESSION, "r0");
        record.backend = Some(format!("backend-{step}"));
        store.write_run_record(SESSION, &record).unwrap();
      }
      _ => {
        let mut meta = store.read_metadata_fresh(SESSION).unwrap().unwrap();
        meta.name = format!("renamed {step}");
        store.save_metadata_locked(&mut meta, true).unwrap();
      }
    }
  }
  store.owed.flush();
  store.state_db().unwrap().write(|_| Ok(())).unwrap();
  let synced = store.append_syncs.synced_len(&path) as usize;
  let copy = copy_home(home.path());
  drop(hold);
  drop(docs);

  let log = fs::read_to_string(&path).unwrap();
  let reader = StateReader::open(db_path(copy.path())).unwrap();
  let session = reader.get_session(SESSION).unwrap().unwrap();
  let synced = synced.max(session.log_sig.map_or(0, |mark| mark.size as usize));
  // The cut, sometimes inside a line, sometimes followed by zero bytes.
  let cut = synced + rng.below(log.len() - synced + 1);
  let mut bytes = log.as_bytes()[..cut].to_vec();
  if rng.below(3) == 0 {
    bytes.extend(std::iter::repeat_n(0, rng.below(40)));
  }
  let (copied, _) = open(copy.path());
  fs::write(copied.chat_events_path(SESSION), &bytes).unwrap();
  // A document that was not synced is empty or at its earlier text.
  if session.meta_sig.unwrap().copy_due {
    let text: &[u8] = if rng.below(2) == 0 { b"" } else { &earlier_meta };
    fs::write(copied.metadata_path(SESSION), text).unwrap();
  }
  if reader.get_run(SESSION, "r0").unwrap().unwrap().file_sig.unwrap().copy_due {
    fs::write(copied.run_metadata_path(SESSION, "r0"), b"").unwrap();
  }

  // Every line was committed: chat content below the cut stays, and each fact line comes back.
  let mut kept = String::new();
  let mut lost = String::new();
  let mut end = 0;
  for line in log.split_inclusive('\n') {
    end += line.len();
    if end <= cut {
      kept.push_str(line);
    } else if !is_chat(line) {
      lost.push_str(line);
    }
  }
  PowerCut { home: copy, log: kept + &lost }
}

/// The repaired home is what the database committed.
fn assert_repaired(home: &Path, log: &str) {
  let (store, mut received) = open(home);
  assert_eq!(fs::read_to_string(store.chat_events_path(SESSION)).unwrap(), log);
  let reader = StateReader::open(db_path(home)).unwrap();
  assert_eq!(
    fs::read_to_string(store.metadata_path(SESSION)).unwrap(),
    reader.get_session(SESSION).unwrap().unwrap().doc
  );
  assert_eq!(
    fs::read_to_string(store.run_metadata_path(SESSION, "r0")).unwrap(),
    reader.get_run(SESSION, "r0").unwrap().unwrap().doc
  );
  assert!(charliebot_state_db::owed_lines(&db_path(home)).unwrap().is_empty());
  assert!(store.find_repairs().unwrap().sessions.is_empty());
  assert!(store.check_state().unwrap());
  assert_eq!(reports(&mut received), Vec::<String>::new());
}

/// A store at number 1 imports `home` with no difference.
fn assert_number_one_imports(home: &Path) {
  let older = copy_home(home);
  fs::remove_file(db_path(older.path())).unwrap();
  let older_store = TestStoreBuilder::new(older.path()).build().unwrap();
  older_store.sync_state(|| false).unwrap();
  assert!(older_store.check_state().unwrap());
}

#[test]
fn a_power_cut_is_repaired_to_the_committed_lines_and_documents_0() {
  for seed in 0..2 {
    let cut = power_cut(seed);
    let (store, _) = open(cut.home.path());
    store.copy_state_files().unwrap();
    assert_repaired(cut.home.path(), &cut.log);
    assert_number_one_imports(cut.home.path());
  }
}

#[test]
fn a_power_cut_is_repaired_to_the_committed_lines_and_documents_1() {
  for seed in 2..4 {
    let cut = power_cut(seed);
    let (store, _) = open(cut.home.path());
    store.copy_state_files().unwrap();
    assert_repaired(cut.home.path(), &cut.log);
    assert_number_one_imports(cut.home.path());
  }
}

/// Cut the repair after every second write from `first`; the odd and the even test of a seed cover every write.
fn check_repair_cut_after_any_write(seed: u64, first: usize) {
  let cut = power_cut(seed);
  for step in (first..).step_by(2) {
    let home = copy_home(cut.home.path());
    let (store, _) = open(home.path());
    cut_state_repair(&store, step);
    store.repair_state_at_start().unwrap();
    let was_cut = state_repair_was_cut(&store);
    open(home.path()).0.repair_state_at_start().unwrap();
    assert_repaired(home.path(), &cut.log);
    if !was_cut {
      assert!(step > 2, "the repair has writes to cut");
      break;
    }
  }
}

#[test]
fn a_repair_cut_after_any_write_is_finished_by_the_next_one_1_odd() {
  check_repair_cut_after_any_write(1, 1);
}

#[test]
fn a_repair_cut_after_any_write_is_finished_by_the_next_one_1_even() {
  check_repair_cut_after_any_write(1, 2);
}

#[test]
fn a_repair_cut_after_any_write_is_finished_by_the_next_one_2_odd() {
  check_repair_cut_after_any_write(2, 1);
}

#[test]
fn a_repair_cut_after_any_write_is_finished_by_the_next_one_2_even() {
  check_repair_cut_after_any_write(2, 2);
}

/// A fact line that no commit holds goes; the same line stays once it is committed.
#[test]
fn only_a_committed_fact_line_stays_and_a_returned_input_counts_by_its_own_commit() {
  let (home, store) = deciding();
  for event in [
    user("n"),
    json!({"type": "task_closed", "actor": "system"}),
    json!({"type": "task_reopened", "actor": "system"}),
  ] {
    append(&store, event).wait().unwrap();
  }
  store.drain_state_notes_through(&store);
  let path = store.chat_events_path(SESSION);
  let committed = fs::read_to_string(&path).unwrap();
  // The second visit of `n` reaches the file and no commit.
  let second = r#"{"id":"n","type":"user","actor":"user","content":"made up","timestamp":"2021-01-01T00:00:00Z"}"#;
  fs::write(&path, format!("{committed}{second}\n")).unwrap();
  let (after, _) = open(home.path());
  after.copy_state_files().unwrap();
  assert_eq!(fs::read_to_string(&path).unwrap(), committed);
  assert!(after.check_state().unwrap());
  // A second run finds nothing to do.
  let database = charliebot_state_db::file_marks(&db_path(home.path())).unwrap();
  assert!(after.find_repairs().unwrap().sessions.is_empty(), "{database:?}");
}

#[test]
fn state_copy_makes_a_missing_directory_again_and_counts_what_it_cannot_write() {
  use std::os::unix::fs::PermissionsExt;
  let (home, store) = deciding();
  let (meta, dir) = (store.metadata_path(SESSION), store.session_dir(SESSION));
  let doc = fs::read_to_string(&meta).unwrap();
  fs::remove_dir_all(&dir).unwrap();
  open(home.path()).0.copy_state_files().unwrap();
  assert_eq!(fs::read_to_string(&meta).unwrap(), doc);
  fs::remove_file(&meta).unwrap();
  fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
  let outcome = open(home.path()).0.copy_state_files();
  fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
  let outcome = outcome.unwrap();
  assert_eq!((outcome.failed, outcome.lines.len()), (1, 1), "{outcome:?}");
}

#[test]
fn a_log_damaged_from_outside_is_reported_once_and_loses_no_row() {
  let (home, store) = deciding();
  append(&store, user("n")).wait().unwrap();
  store.drain_state_notes_through(&store);
  let path = store.chat_events_path(SESSION);
  let log = fs::read(&path).unwrap();
  fs::write(&path, &log[..log.len() / 2]).unwrap();
  let messages =
    || StateReader::open(db_path(home.path())).unwrap().session_messages(SESSION).unwrap();
  let before = messages();

  let (after, mut received) = open(home.path());
  after.repair_state_at_start().unwrap();
  assert_eq!(reports(&mut received).len(), 1);
  after.repair_state_at_start().unwrap();
  assert_eq!(reports(&mut received), Vec::<String>::new());
  assert_eq!(messages(), before);
  assert_eq!(fs::read(&path).unwrap(), log[..log.len() / 2]);
}

#[test]
fn at_number_one_a_missing_owed_line_returns_and_any_other_is_reported() {
  let (home, store) = deciding();
  let path = store.chat_events_path(SESSION);
  let hold = hold_append_syncs(&store, &path);
  let first = append(&store, user("held"));
  let second = append(&store, user("gone"));
  store.state_db().unwrap().write(|_| Ok(())).unwrap();
  let copy = copy_home(home.path());
  drop(hold);
  first.wait().unwrap();
  second.wait().unwrap();

  let conn = rusqlite::Connection::open(db_path(copy.path())).unwrap();
  conn.pragma_update(None, "user_version", 1).unwrap();
  let (after, mut received) = open(copy.path());
  let copied = after.chat_events_path(SESSION);
  let whole = fs::read_to_string(&copied).unwrap();
  let without_last = whole.trim_end().rsplit_once('\n').unwrap().0.to_string() + "\n";
  fs::write(&copied, &without_last).unwrap();
  after.repair_state_at_start().unwrap();
  assert_eq!(fs::read_to_string(&copied).unwrap(), whole);
  assert_eq!(reports(&mut received).len(), 1);
  assert!(charliebot_state_db::owed_lines(&db_path(copy.path())).unwrap().is_empty());
}

#[test]
fn with_the_switch_off_a_start_changes_nothing() {
  let (home, store) = make_test_store();
  write_manager_session(&store, SESSION);
  store.sync_state(|| false).unwrap();
  let files = [db_path(home.path()), store.metadata_path(SESSION)];
  fs::write(&files[1], fs::read_to_string(&files[1]).unwrap() + " ").unwrap();
  let read = || files.each_ref().map(|path| fs::read(path).unwrap());
  let before = read();
  let after = TestStoreBuilder::new(home.path()).build().unwrap();
  after.repair_state_at_start().unwrap();
  assert_eq!(read(), before);
}

/// A power cut between a new run record's write and its commit can leave the record empty, with no row.
#[test]
fn an_empty_run_record_with_no_row_does_not_stop_the_repair() {
  let (home, store) = deciding();
  let path = store.run_metadata_path(SESSION, "r1");
  fs::create_dir_all(path.parent().unwrap()).unwrap();
  fs::write(&path, b"").unwrap();
  append(&store, user("n")).wait().unwrap();
  store.state_db().unwrap().write(|_| Ok(())).unwrap();
  let (after, _) = open(home.path());
  let outcome = after.copy_state_files().unwrap();
  assert_eq!((outcome.failed, outcome.lines), (0, Vec::new()));
  assert!(charliebot_state_db::owed_lines(&db_path(home.path())).unwrap().is_empty());
  assert!(after.find_repairs().unwrap().sessions.is_empty());
  assert!(after.check_state().unwrap());
}

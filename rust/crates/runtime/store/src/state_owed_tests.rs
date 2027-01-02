//! The owed lines and documents against the log and the files, with syncs held back.

use std::fs;
use std::fs::File;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use charliebot_core::fsutil::{hold_background_syncs, skip_merge_wait, wait_for_background_syncs};
use charliebot_state_db::{FileMark, StateReader};
use serde_json::{Value, json};

use super::DocKey;
use crate::Store;
use crate::append_sync::SyncTicket;
use crate::chat_history_append::Stamp;
use crate::state_messages::work;
use crate::store::test_support::{make_test_store, write_manager_session};
use crate::test_doubles::blank_run_record;
use crate::write_faults::{SyncHold, enable_database_authority, hold_append_syncs, hold_doc_jobs};

const SESSION: &str = "s";

/// A session whose rows are derived and whose caches are warm, with the database deciding.
fn deciding(messages: usize, runs: usize) -> (tempfile::TempDir, Store) {
  skip_merge_wait();
  let (home, store) = seeded(messages, runs);
  // The rows come from version 1, with the log's mark.
  enable_database_authority(&store);
  (home, store)
}

/// [`deciding`] with the switch off.
fn seeded(messages: usize, runs: usize) -> (tempfile::TempDir, Store) {
  let (home, store) = make_test_store();
  write_manager_session(&store, SESSION);
  let log = store.chat_events_path(SESSION);
  fs::create_dir_all(log.parent().unwrap()).unwrap();
  let line = |id: String, kind: &str| {
    format!(
      r#"{{"id":"{id}","type":"{kind}","actor":"user","content":"made up","timestamp":"2020-01-01T00:00:00Z"}}"#
    )
  };
  let mut lines = vec![line("tc".to_string(), "task_created")];
  lines.extend((0..messages).map(|n| line(format!("m{n}"), "user")));
  fs::write(&log, lines.join("\n") + "\n").unwrap();
  for run in 0..runs {
    let mut record = blank_run_record(SESSION, &format!("r{run}"));
    if run == 0 {
      record.input_event_ids = vec!["m0".to_string()];
    }
    let path = store.run_metadata_path(SESSION, &record.id);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, crate::run_records::run_record_text(&record)).unwrap();
  }
  let _ = store.get_session_cached_or_read_sync(SESSION).unwrap();
  let _ = store.load_chat_events_sync(SESSION).unwrap();
  let _ = store.node_state(SESSION).unwrap();
  store.sync_state(|| false).unwrap();
  store.drain_state_notes_through(&store);
  (home, store)
}

/// Append without waiting for the sync.
fn append(store: &Store, mut event: Value) -> SyncTicket {
  let appended = store.append_chat_event_checked(SESSION, &mut event, Stamp::Now, |_| Ok(true));
  appended.unwrap().unwrap().1
}

fn user(id: &str) -> Value {
  json!({"id": id, "type": "user", "actor": "user", "content": "made up"})
}

/// The owed rows are exactly what a power cut would take from the log.
fn assert_owes_the_cut(store: &Store, lines: usize) {
  let (owed, cut) = store.owed_against_cut_for_test(SESSION);
  assert_eq!(owed, cut);
  assert_eq!(cut.len(), lines, "{cut:?}");
}

/// Open the gate, sync, settle, and compare everything with the files.
fn assert_settles(store: &Store, hold: SyncHold, tickets: Vec<SyncTicket>) {
  drop(hold);
  for ticket in tickets {
    ticket.wait().unwrap();
  }
  wait_for_background_syncs();
  store.drain_state_notes_through(store);
  assert_eq!(store.unsettled_for_test(SESSION), Vec::<String>::new());
  assert!(store.check_state().unwrap());
}

#[test]
fn held_lines_stay_owed_until_their_sync() {
  let (_home, store) = deciding(1, 0);
  let hold = hold_append_syncs(&store, &store.chat_events_path(SESSION));
  let tickets = vec![
    append(&store, user("n")),
    // Chat content is owed to no one.
    append(&store, json!({"type": "assistant", "content": "made up"})),
    append(&store, json!({"type": "task_closed", "actor": "system"})),
    append(&store, json!({"type": "task_reopened", "actor": "system"})),
    append(&store, json!({"type": "listener_moved", "input_ids": ["n"]})),
    // A returned message under its old id is a second entry of the same row.
    append(&store, user("n")),
  ];
  store.drain_state_notes_through(&store);
  assert_owes_the_cut(&store, 5);
  assert_settles(&store, hold, tickets);
}

#[test]
fn a_line_appended_during_a_sync_stays_owed_after_its_settle_step() {
  let (_home, store) = deciding(0, 0);
  let path = store.chat_events_path(SESSION);
  let hold = hold_append_syncs(&store, &path);
  let first = append(&store, user("a"));
  while !hold.reached() {
    std::thread::yield_now();
  }
  let second = append(&store, user("b"));
  let next = hold_append_syncs(&store, &path);
  drop(hold);
  first.wait().unwrap();
  while !next.reached() {
    std::thread::yield_now();
  }
  store.owed.flush();
  assert_owes_the_cut(&store, 1);
  assert_settles(&store, next, vec![second]);
}

/// A lines job that falls back owes the session's derived columns to the pass its note asks for. The row says so
/// durably — no `msg_sig` — so the start's walk derives them again even when the pass never ran, as a kill leaves it.
#[test]
fn a_fallback_marks_the_session_for_the_walk_to_derive() {
  let (_home, store) = deciding(1, 0);
  // The pass never runs: its note waits, as a kill would leave it.
  let ticket =
    append(&store, json!({"type": "task_closed", "actor": "system", "outcome": "completed"}));
  ticket.wait().unwrap();
  store.owed.flush();
  store.state_db().unwrap().write(|_| Ok(())).unwrap();
  // The rows still hold the state from before the boundary; the walk owes them the derivation.
  assert!(!store.check_state().unwrap());
  store.sync_state(|| false).unwrap();
  assert!(store.check_state().unwrap());
}

#[test]
fn an_append_with_no_cached_events_or_no_session_row_is_owed() {
  let (_home, store) = deciding(1, 0);
  let hold = hold_append_syncs(&store, &store.chat_events_path(SESSION));
  store.evict_recovery_history(SESSION);
  let cold = append(&store, user("cold"));
  assert_owes_the_cut(&store, 1);
  store.state_db().unwrap().write(|tx| tx.delete_session(SESSION)).unwrap();
  let rowless = append(&store, json!({"id": "x", "type": "run_finished", "run_id": "none"}));
  let (owed, cut) = store.owed_against_cut_for_test(SESSION);
  // The delete took the first line's entry with the session; the line after it is held.
  assert_eq!(owed, cut[1..]);
  assert_settles(&store, hold, vec![cold, rowless]);
}

/// A sync of the first text that finishes after the second write's job leaves the mark due.
#[test]
fn a_late_sync_of_an_older_record_leaves_the_mark_due() {
  let (home, store) = deciding(0, 1);
  let mut record = blank_run_record(SESSION, "r0");
  record.backend = Some("first".to_string());
  let path = store.run_metadata_path(SESSION, "r0");
  let held = hold_background_syncs();
  store.write_run_record(SESSION, &record).unwrap();
  let first = File::open(&path).unwrap();
  record.backend = Some("second".to_string());
  store.write_run_record(SESSION, &record).unwrap();
  let observer = store.owed.doc_observer(DocKey::Run(SESSION.into(), "r0".into())).unwrap();
  observer(&path, &first, &first.metadata().unwrap());
  store.owed.flush();
  store.state_db().unwrap().write(|_| Ok(())).unwrap();
  let mark = || {
    let reader = StateReader::open(home.path().join("state.sqlite3")).unwrap();
    reader.get_run(SESSION, "r0").unwrap().unwrap().file_sig.unwrap()
  };
  assert!(mark().copy_due);
  drop(held);
  wait_for_background_syncs();
  store.drain_state_notes_through(&store);
  assert_eq!(Some(mark()), FileMark::of(&path).unwrap());
}

/// The two documents whose marks a settle step moves.
#[derive(Clone, Copy, Debug)]
enum Doc {
  Run,
  Meta,
}

const DOCS: [Doc; 2] = [Doc::Run, Doc::Meta];

impl Doc {
  fn path(self, store: &Store) -> PathBuf {
    match self {
      Self::Run => store.run_metadata_path(SESSION, "r0"),
      Self::Meta => store.metadata_path(SESSION),
    }
  }

  /// Write the document; equal `text` gives equal bytes.
  fn write(self, store: &Store, text: &str) {
    match self {
      Self::Run => {
        let mut record = blank_run_record(SESSION, "r0");
        record.backend = Some(text.to_string());
        store.write_run_record(SESSION, &record).unwrap();
      }
      Self::Meta => {
        let mut meta = store.read_metadata_fresh(SESSION).unwrap().unwrap();
        meta.name = text.to_string();
        store.save_metadata_locked(&mut meta, true).unwrap();
      }
    }
  }

  /// [`Doc::write`] with the file's time set `second`s into a past minute, so that two writes never share a mark.
  fn write_at(self, store: &Store, text: &str, second: u64) {
    self.write(store, text);
    let file = File::options().write(true).open(self.path(store)).unwrap();
    file
      .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000 + second))
      .unwrap();
  }

  /// What the sync thread does once the file it opened is on disk, with the settle step queued at once.
  fn synced(self, store: &Store, file: &File) {
    let key = match self {
      Self::Run => DocKey::Run(SESSION.into(), "r0".into()),
      Self::Meta => DocKey::Meta(SESSION.into()),
    };
    let observer = store.owed.doc_observer(key).unwrap();
    observer(&self.path(store), file, &file.metadata().unwrap());
    store.owed.flush();
  }
}

/// Let every held and waiting sync run, then require every mark to equal its file and nothing to be due.
fn assert_marks_follow(store: &Store, doc: Doc, case: &str) {
  wait_for_background_syncs();
  store.drain_state_notes_through(store);
  assert_eq!(store.unsettled_for_test(SESSION), Vec::<String>::new(), "{doc:?} {case}");
}

/// The sync of the first of two writes of one text settles the row to the first file's mark; the sync of the second
/// moves it on.
#[test]
fn the_same_text_written_twice_ends_with_the_newer_mark() {
  for doc in DOCS {
    let (_home, store) = deciding(0, 1);
    let held = hold_background_syncs();
    doc.write_at(&store, "a", 1);
    let first = File::open(doc.path(&store)).unwrap();
    doc.write_at(&store, "a", 2);
    doc.synced(&store, &first);
    drop(held);
    assert_marks_follow(&store, doc, "same text");
  }
}

/// A sync that ends before its write has queued its job leaves the settle step for after that job, for a new text and
/// for the row's own text.
#[test]
fn a_sync_that_ends_before_its_job_still_settles_the_mark() {
  for doc in DOCS {
    let (_home, store) = deciding(0, 1);
    doc.write(&store, "a");
    assert_marks_follow(&store, doc, "first write");
    for text in ["b", "b"] {
      let gate = hold_doc_jobs(&store);
      std::thread::scope(|scope| {
        scope.spawn(|| doc.write(&store, text));
        while !gate.reached() {
          std::thread::yield_now();
        }
        wait_for_background_syncs();
        store.owed.flush();
        drop(gate);
      });
      assert_marks_follow(&store, doc, text);
    }
  }
}

/// A, B, A with the sync of each of the first two writes absent, ended before the next write or ended after it, and the
/// first one's also ended after both later writes, which leaves the one sync thread no turn for the second. The last
/// write's sync is the sync thread's own.
#[test]
fn a_text_written_back_ends_with_the_last_files_mark_in_every_sync_order() {
  for doc in DOCS {
    let (_home, store) = deciding(0, 1);
    let mut second = 0;
    for (a, b) in (0..3).flat_map(|a| (0..3).map(move |b| (a, b))).chain([(3, 0)]) {
      let held = hold_background_syncs();
      let mut late = None;
      for (write, (text, sync)) in [("a", a), ("b", b), ("a", 0)].into_iter().enumerate() {
        second += 1;
        doc.write_at(&store, text, second);
        if let Some((_, file)) = late.take_if(|(due, _)| *due == write) {
          doc.synced(&store, &file);
        }
        let open = || File::open(doc.path(&store)).unwrap();
        match sync {
          1 => doc.synced(&store, &open()),
          // The write after which this sync ends.
          2 | 3 => late = Some((write + sync - 1, open())),
          _ => {}
        }
      }
      drop(held);
      assert_marks_follow(&store, doc, &format!("syncs {a} {b}"));
    }
  }
}

#[test]
fn a_metadata_write_is_due_until_its_sync() {
  let (home, store) = deciding(0, 0);
  let held = hold_background_syncs();
  let mut meta = store.read_metadata_fresh(SESSION).unwrap().unwrap();
  meta.name = "renamed".to_string();
  store.save_metadata_locked(&mut meta, true).unwrap();
  // The pass, which reads the files, leaves the due mark.
  store.note_state_session(SESSION);
  store.drain_state_notes_through(&store);
  let reader = StateReader::open(home.path().join("state.sqlite3")).unwrap();
  assert!(reader.get_session(SESSION).unwrap().unwrap().meta_sig.unwrap().copy_due);
  assert!(store.check_state().unwrap());
  drop(held);
  wait_for_background_syncs();
  store.drain_state_notes_through(&store);
  assert_eq!(store.unsettled_for_test(SESSION), Vec::<String>::new());
}

#[test]
fn the_open_keeps_version_two_only_when_the_database_decides() {
  for decides in [true, false] {
    let (home, store) = make_test_store();
    if decides {
      enable_database_authority(&store);
    }
    let path = home.path().join("state.sqlite3");
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.pragma_update(None, "user_version", 2).unwrap();
    drop(conn);
    store.state_db().unwrap();
    let version = charliebot_state_db::user_version(&path).unwrap();
    assert_eq!(version, Some(if decides { 2 } else { 1 }));
  }
}

/// With the switch off, one append, one record write and one metadata write each commit one job and owe nothing:
/// no text, no due mark, no settle step.
#[tokio::test]
async fn with_the_switch_off_nothing_is_owed() {
  let (_home, store) = seeded(0, 1);
  let db = store.state_db().unwrap();
  // One job commits once, and the barrier behind it commits once more.
  let assert_one_job = |before: u64| {
    while db.commits() == before {
      std::thread::yield_now();
    }
    db.write(|_| Ok(())).unwrap();
    assert_eq!(db.commits() - before, 2);
    assert!(!store.state_live.has_notes() && !store.owed.has_steps());
  };
  let before = db.commits();
  store.append_chat_event(SESSION, user("m")).await.unwrap();
  assert_one_job(before);
  let before = db.commits();
  let mut record = blank_run_record(SESSION, "r0");
  record.backend = Some("test-backend".to_string());
  store.write_run_record(SESSION, &record).unwrap();
  assert_one_job(before);
  let before = db.commits();
  let mut meta = store.read_metadata_fresh(SESSION).unwrap().unwrap();
  meta.name = "renamed".to_string();
  store.save_metadata_locked(&mut meta, true).unwrap();
  assert_one_job(before);
  assert_eq!(store.unsettled_for_test(SESSION), Vec::<String>::new());
}

/// The counted work of a lines job and its settle step does not grow with the session's messages or runs.
#[tokio::test]
async fn a_lines_job_and_its_settle_step_work_the_same_at_any_size() {
  let mut measured = Vec::new();
  for (messages, runs) in [(20, 2), (200, 20)] {
    let (_home, store) = deciding(messages, runs);
    let take = || store.state_db().unwrap().write(|_| Ok(work::take())).unwrap();
    let _ = take();
    store
      .append_chat_event(
        SESSION,
        json!({"type": "run_finished", "run_id": "r0", "outcome": "success", "input_event_ids": ["m0"]}),
      )
      .await
      .unwrap();
    // The answer rests on the commit; the settle step exists only once the log's sync has run.
    store.append_syncs.settle(&store.chat_events_path(SESSION));
    store.owed.flush();
    measured.push(take());
    assert_eq!(store.unsettled_for_test(SESSION), Vec::<String>::new());
  }
  assert_eq!(measured[0], measured[1]);
}

#[path = "commit_wait_tests.rs"]
mod commit_wait;

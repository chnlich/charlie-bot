//! Acceptance tests for `charliebot-state-db`: durability under SIGKILL, write batching, reads during a held write
//! transaction, a database a later version touched, generated columns, and the store's own document forms.

use std::env;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use charliebot_state_db::{
  Error, FileMark, OpenOptions, RunRow, SessionRow, StateDb, StateReader, USER_VERSION,
  owed_run_docs, owed_session_docs, user_version,
};

fn temp_db(name: &str) -> (tempfile::TempDir, PathBuf) {
  let dir = tempfile::tempdir().unwrap();
  let path = dir.path().join(name);
  (dir, path)
}

fn open(path: &Path) -> StateDb {
  StateDb::open(path, OpenOptions::default()).unwrap()
}

// ---- the documents the SIGKILL child commits and the parent verifies ----

fn session_doc(sid: &str, seq: u64) -> String {
  serde_json::json!({
    "id": sid,
    "seq": seq,
    "created_at": format!("2026-01-01T00:00:{:02}.000Z", seq % 60),
    "updated_at": format!("2026-01-01T00:01:{:02}.000Z", seq % 60),
    "status": if seq.is_multiple_of(7) { "archived" } else { "active" },
    "profile": if seq.is_multiple_of(3) { "manager" } else { "worker" },
    "task_parent_id": format!("parent-{}", seq % 5),
    "group": format!("g{}", seq % 4),
    "starred": seq.is_multiple_of(2),
    "scheduled_task": null,
    "parent_session_id": null,
    "successor_session_id": null,
    "subtree_prompt_ref": format!("ref-{seq}"),
    "origin_ref": {"session_id": format!("origin-{seq}"), "event_id": format!("oe-{seq}")},
    "created_by_event": {"session_id": format!("creator-{seq}"), "event_id": format!("ce-{seq}")},
    "pad": sid.repeat(3),
  })
  .to_string()
}

fn session_facts(seq: u64) -> String {
  serde_json::json!({
    "state": if seq.is_multiple_of(11) { "closed" } else { "open" },
    "seq": seq,
    "deleting": seq.is_multiple_of(13),
    "page_handed_over": seq.is_multiple_of(17),
    "user_spoke_after_page": seq.is_multiple_of(19),
  })
  .to_string()
}

fn run_doc(sid: &str, rid: &str, seq: u64) -> String {
  let mut doc = serde_json::json!({
    "id": rid,
    "session_id": sid,
    "kind": "work",
    "seq": seq,
    "pid": 1000 + seq as i64,
    "pid_start": format!("pidstart-{seq}"),
    "started_at": format!("2026-01-01T00:00:{:02}.000Z", seq % 60),
    "pad": rid.repeat(2),
  });
  doc["ended_at"] = if seq.is_multiple_of(3) {
    serde_json::Value::Null
  } else {
    serde_json::Value::String(format!("2026-01-01T00:10:{:02}.000Z", seq % 60))
  };
  doc["retry_of_run_id"] = if seq.is_multiple_of(5) {
    serde_json::Value::String(format!("r{}-{}", seq / 5, seq % 5))
  } else {
    serde_json::Value::Null
  };
  doc.to_string()
}

fn run_facts(seq: u64) -> String {
  match seq % 3 {
    0 => serde_json::json!({"outcome": "failed", "finish_seq": seq, "withheld": "refused", "stop_requests": [null]}),
    1 => serde_json::json!({"outcome": "success", "finish_seq": seq, "withheld": "", "stop_requests": []}),
    _ => serde_json::json!({}),
  }
  .to_string()
}

// ---- opening ----

#[test]
fn a_write_open_creates_and_a_read_only_open_reads_beside_it() {
  let (_dir, path) = temp_db("state.sqlite3");
  let db = open(&path);
  db.write(|tx| {
    tx.upsert_session(&SessionRow::new(
      "s1",
      r#"{"id":"s1","status":"active"}"#,
      r#"{"state":"open"}"#,
    ))?;
    Ok(())
  })
  .unwrap();
  // The read-only open changes nothing and works while the writer is open.
  let reader = StateReader::open(&path).unwrap();
  assert_eq!(reader.get_session("s1").unwrap().unwrap().status.as_deref(), Some("active"));
  assert!(reader.quick_check().is_ok());
  assert_eq!(reader.user_version().unwrap(), 0);
  db.close().unwrap();
}

#[test]
fn a_missing_file_fails_the_read_only_open_clearly() {
  let dir = tempfile::tempdir().unwrap();
  let missing = dir.path().join("state.sqlite3");
  let error = StateReader::open(&missing).unwrap_err();
  assert!(matches!(error, Error::Failure(_)), "{error:?}");
}

#[test]
fn a_file_that_cannot_be_opened_is_unusable() {
  let dir = tempfile::tempdir().unwrap();
  let path = dir.path().join("state.sqlite3");
  fs::write(&path, vec![0xAB; 8192]).unwrap();
  let error = StateDb::open(&path, OpenOptions::default()).unwrap_err();
  assert!(matches!(error, Error::Unusable(_)), "{error:?}");
  // A path that is a directory cannot be opened either.
  assert!(StateDb::open(dir.path(), OpenOptions::default()).is_err());
}

// ---- user_version ----

#[test]
fn user_version_starts_at_zero_and_rises_only_through_the_call() {
  let (_dir, path) = temp_db("state.sqlite3");
  let db = open(&path);
  assert_eq!(db.user_version().unwrap(), 0, "a fresh file's import is not complete");
  db.set_user_version(USER_VERSION).unwrap();
  assert_eq!(db.user_version().unwrap(), USER_VERSION);
  assert!(db.set_user_version(0).is_err());
  assert!(db.set_user_version(USER_VERSION + 1).is_err());
  db.close().unwrap();
}

#[test]
fn a_database_a_later_version_touched_keeps_its_extras() {
  let (_dir, path) = temp_db("state.sqlite3");
  {
    let db = open(&path);
    db.write(|tx| {
      tx.upsert_session(&SessionRow::new("s1", r#"{"id":"s1","status":"active"}"#, "{}"))?;
      Ok(())
    })
    .unwrap();
    db.close().unwrap();
  }
  // A later version's edits, written by hand: an extra column, an extra table, and user_version 2.
  {
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn
      .execute_batch(
        "ALTER TABLE session ADD COLUMN future_col TEXT;
         UPDATE session SET future_col = 'keep-me' WHERE id = 's1';
         CREATE TABLE future_table (x TEXT);
         INSERT INTO future_table VALUES ('why-not');
         PRAGMA user_version = 2;",
      )
      .unwrap();
  }
  let db = open(&path);
  assert_eq!(db.user_version().unwrap(), 1, "the higher number read as this build's own");
  // A row update through the crate keeps the unknown column's content.
  db.write(|tx| {
    tx.upsert_session(&SessionRow::new(
      "s1",
      r#"{"id":"s1","status":"archived","future_key":7}"#,
      "{}",
    ))?;
    Ok(())
  })
  .unwrap();
  let row = db.reader().get_session("s1").unwrap().unwrap();
  assert_eq!(row.doc, r#"{"id":"s1","status":"archived","future_key":7}"#);
  assert_eq!(row.status.as_deref(), Some("archived"));
  {
    let conn = rusqlite::Connection::open(&path).unwrap();
    let future: String = conn
      .query_row("SELECT future_col FROM session WHERE id = 's1'", [], |row| row.get(0))
      .unwrap();
    assert_eq!(future, "keep-me");
    let x: String = conn.query_row("SELECT x FROM future_table", [], |row| row.get(0)).unwrap();
    assert_eq!(x, "why-not");
    let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0)).unwrap();
    assert_eq!(version, 1);
  }
  db.close().unwrap();
}

#[test]
fn an_update_that_changes_only_doc_moves_the_generated_columns() {
  let (_dir, path) = temp_db("state.sqlite3");
  let db = open(&path);
  db.write(|tx| {
    tx.upsert_session(&SessionRow::new(
      "s1",
      r#"{"id":"s1","task_parent_id":"p1","status":"active","created_at":"t1","starred":true}"#,
      r#"{"state":"open"}"#,
    ))?;
    Ok(())
  })
  .unwrap();
  db.write(|tx| {
    tx.upsert_session(&SessionRow::new(
      "s1",
      r#"{"id":"s1","task_parent_id":"p2","status":"archived","created_at":"t2","starred":false}"#,
      r#"{"state":"open"}"#,
    ))?;
    Ok(())
  })
  .unwrap();
  let row = db.reader().get_session("s1").unwrap().unwrap();
  assert_eq!(row.task_parent_id.as_deref(), Some("p2"));
  assert_eq!(row.status.as_deref(), Some("archived"));
  assert_eq!(row.created_at.as_deref(), Some("t2"));
  assert_eq!(row.starred, Some(false));
  assert_eq!(row.state.as_deref(), Some("open"), "facts-derived columns do not move");
  db.close().unwrap();
}

// ---- the writer ----

#[test]
fn sixty_four_callers_share_fewer_commits_and_one_failure_stays_alone() {
  let (_dir, path) = temp_db("state.sqlite3");
  let db = open(&path);
  // A blocker job holds the writer's transaction so the 64 callers queue behind it.
  let (started_tx, started_rx) = channel();
  let (release_tx, release_rx) = channel();
  db.submit(move |_tx| {
    started_tx.send(()).unwrap();
    release_rx.recv().unwrap();
    Ok(())
  })
  .unwrap();
  started_rx.recv().unwrap();

  let db = &db;
  let ready = &std::sync::Barrier::new(65);
  let results = thread::scope(|scope| {
    let handles: Vec<_> = (0..64)
      .map(|i| {
        scope.spawn(move || {
          ready.wait();
          db.write(move |tx| {
            let id = format!("batch-{i}");
            tx.upsert_session(&SessionRow::new(id.as_str(), format!(r#"{{"id":"{id}"}}"#), "{}"))?;
            if i == 63 {
              return Err(Error::failure("caller 63 fails"));
            }
            Ok(i)
          })
        })
      })
      .collect();
    ready.wait();
    release_tx.send(()).unwrap();
    handles.into_iter().map(|handle| handle.join().unwrap()).collect::<Vec<_>>()
  });

  assert!(db.commits() < 64, "64 requests must share commits, got {}", db.commits());
  for (i, result) in results.iter().enumerate() {
    if i == 63 {
      assert!(result.as_ref().unwrap_err().to_string().contains("caller 63 fails"));
    } else {
      assert_eq!(result.as_ref().unwrap(), &i);
    }
  }
  let reader = db.reader();
  for i in 0..63 {
    assert!(reader.get_session(&format!("batch-{i}")).unwrap().is_some(), "batch-{i}");
  }
  assert!(reader.get_session("batch-63").unwrap().is_none(), "the failed piece was undone alone");
  db.close().unwrap();
}

#[test]
fn a_reader_answers_while_a_write_transaction_is_held() {
  let (_dir, path) = temp_db("state.sqlite3");
  let db = open(&path);
  db.write(|tx| {
    tx.upsert_session(&SessionRow::new("before", r#"{"id":"before"}"#, "{}"))?;
    Ok(())
  })
  .unwrap();
  let (started_tx, started_rx) = channel();
  let (release_tx, release_rx) = channel();
  let watchdog_tx = release_tx.clone();
  thread::spawn(move || {
    // A watchdog so a broken reader can never hang the test: it releases the writer after 20 s.
    thread::sleep(Duration::from_secs(20));
    let _ = watchdog_tx.send(());
  });
  db.submit(move |tx| {
    tx.upsert_session(&SessionRow::new("blocked", r#"{"id":"blocked"}"#, "{}"))?;
    started_tx.send(()).unwrap();
    release_rx.recv().unwrap();
    Ok(())
  })
  .unwrap();
  started_rx.recv().unwrap();

  let start = Instant::now();
  let row = db.reader().get_session("before").unwrap().unwrap();
  let elapsed = start.elapsed();
  assert!(elapsed < Duration::from_secs(10), "a read waited {elapsed:?} on the writer");
  assert_eq!(row.id, "before");
  assert!(
    db.reader().get_session("blocked").unwrap().is_none(),
    "the held transaction's row is not visible"
  );

  release_tx.send(()).unwrap();
  db.write(|_tx| Ok(())).unwrap(); // Queues behind the held group; returns after its commit.
  assert!(db.reader().get_session("blocked").unwrap().is_some());
  db.close().unwrap();
}

#[test]
fn close_finishes_handed_in_work() {
  let (_dir, path) = temp_db("state.sqlite3");
  let db = open(&path);
  for i in 0..50 {
    db.submit(move |tx| {
      tx.upsert_session(&SessionRow::new(format!("s{i}"), format!(r#"{{"id":"s{i}"}}"#), "{}"))?;
      Ok(())
    })
    .unwrap();
  }
  db.close().unwrap();
  assert!(matches!(db.write(|_tx| Ok(1)).unwrap_err(), Error::Closed));
  let db = open(&path);
  for i in 0..50 {
    assert!(db.reader().get_session(&format!("s{i}")).unwrap().is_some(), "s{i}");
  }
  db.close().unwrap();
}

// ---- the store's document forms ----

/// The `(kind, session id, run id)` a fixture `metadata.json` path names, or `None` for a path that is not one.
fn fixture_doc_id(path: &str) -> Option<(bool, String, Option<String>)> {
  let parts: Vec<&str> = path.split('/').collect();
  let sessions = parts.iter().rposition(|part| *part == "sessions")?;
  let session_id = parts.get(sessions + 1)?.to_string();
  match (parts.get(sessions + 2), parts.get(sessions + 3), parts.get(sessions + 4)) {
    (Some(&"data"), Some(&"runs"), Some(run_id))
      if parts.get(sessions + 5) == Some(&"metadata.json") =>
    {
      Some((true, session_id, Some((*run_id).to_string())))
    }
    (Some(&"metadata.json"), _, _) => Some((false, session_id, None)),
    _ => None,
  }
}

#[test]
#[ignore = "integration"]
fn the_store_tests_documents_go_in_and_come_out_byte_for_byte() {
  let fixture_path =
    concat!(env!("CARGO_MANIFEST_DIR"), "/../store/tests/fixtures/store_ops_golden.json");
  let fixture: serde_json::Value =
    serde_json::from_str(&fs::read_to_string(fixture_path).unwrap()).unwrap();
  let (_dir, path) = temp_db("state.sqlite3");
  let db = open(&path);
  let mut count = 0usize;
  for (call_index, call) in fixture["calls"].as_array().unwrap().iter().enumerate() {
    for file in call["files"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
      let file_path = file["path"].as_str().unwrap();
      if !file_path.ends_with("metadata.json") {
        continue;
      }
      let Some((is_run, session_id, run_id)) = fixture_doc_id(file_path) else {
        continue;
      };
      let content = file["content"].as_str().unwrap().to_string();
      let facts = format!(r#"{{"fixture_call":{call_index}}}"#);
      db.write({
        let session_id = session_id.clone();
        let run_id = run_id.clone();
        let content = content.clone();
        let facts = facts.clone();
        move |tx| {
          if is_run {
            tx.upsert_run(&RunRow::new(run_id.unwrap(), session_id, content, facts))?;
          } else {
            tx.upsert_session(&SessionRow::new(session_id, content, facts))?;
          }
          Ok(())
        }
      })
      .unwrap();
      count += 1;
      // Read back immediately: this form went in and came out byte for byte.
      let reader = db.reader();
      if is_run {
        let row = reader
          .get_run(&session_id, run_id.as_deref().unwrap())
          .unwrap()
          .unwrap_or_else(|| panic!("{file_path} did not come back"));
        assert_eq!(row.doc, content, "{file_path}");
        assert_eq!(row.facts, facts, "{file_path}");
      } else {
        let row = reader
          .get_session(&session_id)
          .unwrap()
          .unwrap_or_else(|| panic!("{file_path} did not come back"));
        assert_eq!(row.doc, content, "{file_path}");
        assert_eq!(row.facts, facts, "{file_path}");
      }
    }
  }
  assert!(count > 400, "the fixture's document forms were found: {count}");
  db.close().unwrap();
}

// ---- SIGKILL durability ----

fn parse_ack(line: &str) -> Option<(u32, u64)> {
  let rest = line.strip_prefix("ACK ")?;
  let mut parts = rest.split_whitespace();
  let thread = parts.next()?.parse::<u32>().ok()?;
  let seq = parts.next()?.parse::<u64>().ok()?;
  parts.next().is_none().then_some((thread, seq))
}

/// The child half of the SIGKILL test: commit session+run rows forever, acknowledging each answered commit.
fn crash_child() -> ! {
  let path = env::var("STATE_DB_CRASH_PATH").unwrap();
  let db = Arc::new(StateDb::open(&path, OpenOptions::default()).unwrap());
  // libtest's `test NAME ... ` banner has no newline, so this marker can share its line; the parent matches a suffix.
  println!("STATE_DB_CHILD_READY");
  let mut handles = Vec::new();
  for thread in 0..4u32 {
    let db = Arc::clone(&db);
    handles.push(thread::spawn(move || {
      let mut seq = 0u64;
      loop {
        let sid = format!("s{thread}-{seq}");
        let rid = format!("r{thread}-{seq}");
        let sdoc = session_doc(&sid, seq);
        let sfacts = session_facts(seq);
        let rdoc = run_doc(&sid, &rid, seq);
        let rfacts = run_facts(seq);
        db.write(move |tx| {
          tx.upsert_session(&SessionRow::new(sid.clone(), sdoc, sfacts))?;
          tx.upsert_run(&RunRow::new(rid, sid, rdoc, rfacts))?;
          Ok(())
        })
        .unwrap();
        println!("ACK {thread} {seq}");
        seq += 1;
      }
    }));
  }
  for handle in handles {
    let _ = handle.join();
  }
  unreachable!("the commit loop never ends")
}

/// A child process that is killed when the guard drops, however the test ends.
struct KillOnDrop(Child);

impl Drop for KillOnDrop {
  fn drop(&mut self) {
    let _ = self.0.kill();
    let _ = self.0.wait();
  }
}

#[test]
#[ignore = "integration"]
fn sigkill_during_commits_loses_nothing_answered() {
  if env::var_os("STATE_DB_CRASH_CHILD").is_some() {
    crash_child();
  }
  let exe = env::current_exe().unwrap();
  let dir = tempfile::tempdir().unwrap();
  let mut total_acks = 0usize;
  for kill in 0..30u32 {
    let path = dir.path().join(format!("state-{kill}.sqlite3"));
    let mut child = KillOnDrop(
      Command::new(&exe)
        .arg("sigkill_during_commits_loses_nothing_answered")
        .arg("--exact")
        .arg("--include-ignored")
        .arg("--nocapture")
        .arg("--test-threads=1")
        .env("STATE_DB_CRASH_CHILD", "1")
        .env("STATE_DB_CRASH_PATH", &path)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap(),
    );
    let mut child_stdout = child.0.stdout.take().unwrap();
    let (line_tx, line_rx) = channel::<String>();
    thread::spawn(move || {
      let reader = BufReader::new(&mut child_stdout);
      for line in reader.lines() {
        if line_tx.send(line.unwrap_or_default()).is_err() {
          break;
        }
      }
    });

    // Wait for the child to finish opening, then kill it at a random moment of its commit loop.
    let mut acks = Vec::new();
    let ready_deadline = Instant::now() + Duration::from_secs(30);
    loop {
      match line_rx.recv_timeout(Duration::from_secs(30)) {
        Ok(line) if line.ends_with("STATE_DB_CHILD_READY") => break,
        Ok(line) => {
          if let Some(ack) = parse_ack(&line) {
            acks.push(ack);
          }
        }
        Err(_) => panic!("kill {kill}: the child never opened the database"),
      }
      assert!(Instant::now() < ready_deadline, "kill {kill}: READY never came");
    }
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().subsec_nanos() as u64;
    let delay =
      Duration::from_millis(30 + (nanos ^ u64::from(kill).wrapping_mul(0x9E37_79B9)) % 770);
    let deadline = Instant::now() + delay;
    loop {
      let now = Instant::now();
      if now >= deadline {
        break;
      }
      match line_rx.recv_timeout(deadline - now) {
        Ok(line) => {
          if let Some(ack) = parse_ack(&line) {
            acks.push(ack);
          }
        }
        Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => break,
      }
    }
    drop(child); // KillOnDrop sends SIGKILL and reaps; the stdout reader then ends and drops its sender.
    // Drain every line the child flushed before dying.
    loop {
      match line_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(line) => {
          if let Some(ack) = parse_ack(&line) {
            acks.push(ack);
          }
        }
        Err(RecvTimeoutError::Timeout) => panic!("kill {kill}: the child's stdout reader stalled"),
        Err(RecvTimeoutError::Disconnected) => break,
      }
    }
    total_acks += acks.len();

    // Every row whose commit was answered is there, byte for byte, and the file passes quick_check.
    let db = StateDb::open(&path, OpenOptions::default())
      .unwrap_or_else(|error| panic!("kill {kill}: reopen failed: {error}"));
    let reader = db.reader();
    reader.quick_check().unwrap_or_else(|error| panic!("kill {kill}: quick_check failed: {error}"));
    for (thread, seq) in &acks {
      let sid = format!("s{thread}-{seq}");
      let rid = format!("r{thread}-{seq}");
      let session = reader
        .get_session(&sid)
        .unwrap()
        .unwrap_or_else(|| panic!("kill {kill}: answered session {sid} is missing"));
      assert_eq!(session.doc, session_doc(&sid, *seq), "kill {kill}: {sid} doc");
      assert_eq!(session.facts, session_facts(*seq), "kill {kill}: {sid} facts");
      let run = reader
        .get_run(&sid, &rid)
        .unwrap()
        .unwrap_or_else(|| panic!("kill {kill}: answered run {rid} is missing"));
      assert_eq!(run.doc, run_doc(&sid, &rid, *seq), "kill {kill}: {rid} doc");
      assert_eq!(run.facts, run_facts(*seq), "kill {kill}: {rid} facts");
    }
    db.close().unwrap();
  }
  assert!(total_acks > 0, "no commit was ever answered");
}

// ---- owed copy marks ----

#[test]
fn owed_marks_are_found_without_a_scan_and_settle_by_their_expected_value() {
  let (_dir, path) = temp_db("state.sqlite3");
  let db = open(&path);
  db.write(|tx| {
    tx.upsert_session(&SessionRow::new("s1", r#"{"id":"s1"}"#, "{}"))?;
    tx.upsert_session(&SessionRow::new("s2", r#"{"id":"s2"}"#, "{}"))?;
    tx.upsert_run(&RunRow::new("r1", "s1", r#"{"id":"r1"}"#, "{}"))?;
    tx.upsert_run(&RunRow::new("r2", "s1", r#"{"id":"r2"}"#, "{}"))?;
    Ok(())
  })
  .unwrap();
  // The marks a later version's commit leaves, set by hand: two owed, one agreed, one absent.
  {
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn
      .execute_batch(
        "UPDATE session SET meta_sig = 'due:11:22' WHERE id = 's1';
         UPDATE session SET meta_sig = '33:44' WHERE id = 's2';
         UPDATE run SET file_sig = 'due:55:66' WHERE id = 'r1' AND session_id = 's1';
         UPDATE run SET file_sig = '77:88' WHERE id = 'r2' AND session_id = 's1';",
      )
      .unwrap();
  }
  assert_eq!(owed_session_docs(&path).unwrap(), vec![("s1".to_string(), FileMark::due(11, 22))]);
  assert_eq!(
    owed_run_docs(&path).unwrap(),
    vec![("s1".to_string(), "r1".to_string(), FileMark::due(55, 66))]
  );
  // The owed lookups read the partial indexes, never the document columns.
  {
    let conn = rusqlite::Connection::open(&path).unwrap();
    for sql in [
      "SELECT id, meta_sig FROM session WHERE meta_sig LIKE 'due:%'",
      "SELECT session_id, id, file_sig FROM run WHERE file_sig LIKE 'due:%'",
    ] {
      let plan: Vec<String> = conn
        .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .unwrap()
        .query_map([], |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
      assert!(plan.iter().any(|line| line.contains("_doc_due")), "{sql}: {plan:?}");
    }
  }
  // A settle lands only while the column still holds the expected mark.
  assert!(
    db.write(|tx| tx.settle_session_meta("s1", FileMark::due(11, 22), FileMark::agreed(99, 100)))
      .unwrap()
  );
  assert!(
    !db
      .write(|tx| tx.settle_session_meta("s1", FileMark::due(11, 22), FileMark::agreed(1, 1)))
      .unwrap(),
    "a moved mark keeps its own"
  );
  assert!(
    db.write(|tx| tx.settle_run_file("s1", "r1", FileMark::due(55, 66), FileMark::agreed(7, 8)))
      .unwrap()
  );
  assert!(owed_session_docs(&path).unwrap().is_empty());
  assert!(owed_run_docs(&path).unwrap().is_empty());
  db.close().unwrap();
}

#[test]
fn the_version_probe_reads_without_opening_the_pool() {
  let dir = tempfile::tempdir().unwrap();
  let missing = dir.path().join("state.sqlite3");
  assert_eq!(user_version(&missing).unwrap(), None);
  let db = open(&missing);
  db.close().unwrap();
  assert_eq!(user_version(&missing).unwrap(), Some(0));
  {
    let conn = rusqlite::Connection::open(&missing).unwrap();
    conn.pragma_update(None, "user_version", 7).unwrap();
  }
  assert_eq!(user_version(&missing).unwrap(), Some(7));
}

use super::*;
use crate::store::test_support::make_test_store;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::mpsc::error::TryRecvError;

/// The next report on `receiver`, within ten seconds of polling.
fn recv_within(receiver: &mut UnboundedReceiver<String>, what: &str) -> String {
  let deadline = Instant::now() + Duration::from_secs(10);
  loop {
    match receiver.try_recv() {
      Ok(text) => return text,
      Err(TryRecvError::Empty) => {
        assert!(Instant::now() < deadline, "no {what} arrived");
        std::thread::sleep(Duration::from_millis(1));
      }
      Err(error) => panic!("the channel closed: {error}"),
    }
  }
}

#[test]
fn a_queued_snapshot_cannot_replace_a_newer_commit() -> Result<()> {
  let home = tempfile::tempdir()?;
  let db = StateDb::open(home.path().join("state.sqlite3"), Default::default())?;
  let mut pending = vec![Update {
    id: "s".into(),
    previous: Rows::default(),
    current: Rows {
      session: Some(SessionRow::new("s", r#"{"name":"old"}"#, "{}")),
      ..Default::default()
    },
  }];
  db.write(|tx| tx.upsert_session(&SessionRow::new("s", r#"{"name":"new"}"#, "{}")))?;
  assert!(flush(&db, &mut pending)?[0].1.is_none());
  assert_eq!(db.reader().get_session("s")?.unwrap().doc, r#"{"name":"new"}"#);
  Ok(())
}

#[test]
fn a_replaced_record_keeps_its_own_mark_and_converges_on_restart() -> Result<()> {
  let (home, store) = make_test_store();
  let path = store.metadata_path("busy");
  fs::create_dir_all(path.parent().unwrap())?;
  let docs: Vec<_> =
    (1..=30).map(|i| format!(r#"{{"name":"{}","profile":"manager"}}"#, "x".repeat(i))).collect();
  fs::write(&path, &docs[0])?;
  std::thread::scope(|scope| -> Result<()> {
    let writer = scope.spawn(|| -> Result<()> {
      for doc in &docs[1..] {
        let pending = path.with_extension("pending");
        fs::write(&pending, doc)?;
        fs::rename(pending, &path)?;
        std::thread::sleep(Duration::from_millis(1));
      }
      Ok(())
    });
    store.sync_state(|| false)?;
    writer.join().unwrap()
  })?;
  let reader = StateReader::open(home.path().join("state.sqlite3"))?;
  let row = reader.get_session("busy")?.unwrap();
  assert_eq!(row.meta_sig.unwrap().size, row.doc.len() as u64);
  store.sync_state(|| false)?;
  assert_eq!(&reader.get_session("busy")?.unwrap().doc, docs.last().unwrap());
  Ok(())
}

#[test]
fn a_live_rename_during_startup_keeps_the_offline_run_repair() -> Result<()> {
  let (_home, store) = make_test_store();
  let store = Arc::new(store);
  let run = store.run_metadata_path("s", "r");
  fs::create_dir_all(run.parent().unwrap())?;
  fs::write(store.metadata_path("s"), r#"{"name":"before","profile":"manager"}"#)?;
  store.sync_state(|| false)?;
  let db = store.state_db()?;
  fs::write(run, r#"{"id":"r","session_id":"s"}"#)?;
  let mut batch = vec![Update {
    id: "s".into(),
    previous: Rows { session: db.reader().get_session("s")?, ..Rows::default() },
    current: store.file_rows("s", &store.state_marks("s")?, true)?,
  }];
  fs::write(store.metadata_path("s"), r#"{"name":"after","profile":"manager"}"#)?;
  let mut renamed = db.reader().get_session("s")?.unwrap();
  renamed.doc = fs::read_to_string(store.metadata_path("s"))?;
  db.write(move |tx| tx.upsert_session(&renamed))?;
  store.flush_state(&db, &mut batch)?;
  store.start_state_live();
  store.stop_state_live();
  assert!(store.check_state()?);
  Ok(())
}

#[test]
fn a_delete_before_the_first_insert_cannot_leave_a_session_behind() -> Result<()> {
  let (_home, store) = make_test_store();
  let store = Arc::new(store);
  store.sync_state(|| false)?;
  let db = store.state_db()?;
  let path = store.metadata_path("s");
  fs::create_dir_all(path.parent().unwrap())?;
  fs::write(path, r#"{"name":"temporary","profile":"manager"}"#)?;
  let mut batch = vec![Update {
    id: "s".into(),
    previous: Rows::default(),
    current: store.file_rows("s", &store.state_marks("s")?, true)?,
  }];
  fs::remove_dir_all(store.session_dir("s"))?;
  store.flush_state(&db, &mut batch)?;
  store.start_state_live();
  store.stop_state_live();
  assert!(store.check_state()?);
  Ok(())
}

#[test]
fn offline_changes_are_visible_until_the_next_start() -> Result<()> {
  let (home, store) = make_test_store();
  let reader_path = home.path().join("state.sqlite3");
  for id in ["gone", "closed", "reopened"] {
    let path = store.metadata_path(id);
    fs::create_dir_all(store.chat_events_path(id).parent().unwrap())?;
    fs::write(path, r#"{"name":"before","profile":"worker"}"#)?;
  }
  store.sync_state(|| false)?;
  fs::remove_dir_all(store.session_dir("gone"))?;
  let new = store.metadata_path("new");
  fs::create_dir_all(new.parent().unwrap())?;
  fs::write(new, r#"{"name":"new","profile":"manager"}"#)?;
  let close = r#"{"id":"c","type":"task_closed","outcome":"completed"}"#;
  let archive = store.chat_events_path("closed").parent().unwrap().join("archives");
  fs::create_dir_all(&archive)?;
  fs::write(archive.join("chat_events.2026-W44.jsonl"), format!("{close}\n"))?;
  fs::write(
    store.metadata_path("closed"),
    r#"{"name":"before","profile":"worker","archive_offset":1}"#,
  )?;
  fs::write(
    store.chat_events_path("reopened"),
    format!("{close}\n{{\"id\":\"r\",\"type\":\"task_reopened\"}}\n"),
  )?;
  let reader = StateReader::open(reader_path)?;
  let report = store.walk_state(&reader, None, || false)?;
  for id in ["gone", "new", "closed"] {
    assert!(report.differences.iter().any(|s| s.starts_with(&format!("session {id} "))));
  }
  store.sync_state(|| false)?;
  assert!(store.check_state()?);
  for (id, state) in [("closed", "completed"), ("reopened", "open")] {
    let row = reader.get_session(id)?.unwrap();
    assert_eq!(serde_json::from_str::<Value>(&row.facts)?["state"], state);
  }
  Ok(())
}

#[test]
fn restart_repairs_file_changes_and_check_leaves_them_alone() -> Result<()> {
  let (home, store) = make_test_store();
  let path = store.metadata_path("synthetic");
  let run = store.run_metadata_path("synthetic", "r");
  fs::create_dir_all(run.parent().unwrap())?;
  let original = r#"{"name":"a", "profile":"manager"}"#;
  fs::write(&path, original)?;
  fs::write(&run, r#"{"id":"r","session_id":"synthetic"}"#)?;
  let retry = store.run_metadata_path("synthetic", "retry");
  fs::create_dir_all(retry.parent().unwrap())?;
  fs::write(&retry, r#"{"id":"retry","session_id":"synthetic","retry_of_run_id":"r"}"#)?;
  let log = store.chat_events_path("synthetic");
  fs::write(
    &log,
    concat!(
      r#"{"id":"a","type":"run_launch_withheld","run_id":"r","reason":"closed task"}"#,
      "\n",
      r#"{"id":"b","type":"run_stop_requested","run_id":"r","request_id":"stop"}"#,
      "\n"
    ),
  )?;
  assert!(store.check_state().is_err());
  let db_path = home.path().join("state.sqlite3");
  let db = StateDb::open(&db_path, Default::default())?;
  assert!(store.check_state().is_err());
  db.close()?;
  store.sync_state(|| true)?;
  assert_eq!(StateReader::open(&db_path)?.user_version()?, 0);
  store.sync_state(|| false)?;
  assert!(store.check_state()?);
  assert!(!store.fact_checkpoint_path("synthetic").exists());
  let reader = StateReader::open(&db_path)?;
  assert_eq!(reader.user_version()?, 1);
  let retry_row = reader.get_run("synthetic", "retry")?.unwrap();
  assert_eq!(retry_row.retry_of_run_id.as_deref(), Some("r"));
  let row = reader.get_run("synthetic", "r")?.unwrap();
  let facts: Value = serde_json::from_str(&row.facts)?;
  assert_eq!(facts["withheld"], "closed task");
  assert_eq!(facts["stop_requests"], json!(["stop"]));
  fs::write(&path, format!("{original}\n"))?;
  fs::write(
    &log,
    "{\"id\":\"c\",\"type\":\"run_finished\",\"run_id\":\"r\",\"outcome\":\"success\"}\n",
  )?;
  assert!(!store.check_state()?);
  assert_eq!(reader.get_session("synthetic")?.unwrap().doc, original);
  store.sync_state(|| false)?;
  assert!(store.check_state()?);
  let active = reader.unended_runs()?;
  assert_eq!(active.len(), 1);
  assert_eq!(active[0].id, "retry");
  fs::write(&path, "bad")?;
  store.sync_state(|| false)?;
  assert!(!store.check_state()?);
  assert!(reader.session_ids()?.is_empty());
  fs::remove_file(path)?;
  assert!(store.check_state()?);
  Ok(())
}

#[test]
fn set_aside_names_match_only_stamped_copies() {
  for name in [
    "state.sqlite3.20270101T123456Z",
    "state.sqlite3-wal.20270101T123456Z",
    "state.sqlite3-shm.20270101T123456Z",
  ] {
    assert!(is_state_db_set_aside(name), "{name}");
  }
  for name in [
    "state.sqlite3",
    "state.sqlite3-wal",
    "state.sqlite3-shm",
    "state.sqlite3.20270101T123456", // no Z
    "state.sqlite3.20270101T12345Z", // short stamp
    "state.sqlite3.notes",
    "state.backup.sqlite3",
    "other.sqlite3.20270101T123456Z",
  ] {
    assert!(!is_state_db_set_aside(name), "{name}");
  }
}

#[test]
fn a_damaged_database_is_set_aside_rebuilt_and_reported_once() -> Result<()> {
  let home = tempfile::tempdir()?;
  let store = crate::store::test_support::TestStoreBuilder::new(home.path()).build()?;
  let meta = store.metadata_path("s");
  fs::create_dir_all(meta.parent().unwrap())?;
  fs::write(&meta, r#"{"name":"synthetic","profile":"manager"}"#)?;
  store.sync_state(|| false)?;
  drop(store);
  let db_path = home.path().join("state.sqlite3");
  // An older set-aside from a previous rebuild goes when the new one lands.
  fs::write(home.path().join("state.sqlite3.20200101T000000Z"), b"old")?;
  fs::write(home.path().join("state.sqlite3-wal.20200101T000000Z"), b"old")?;
  // Random bytes: SQLite calls the file not a database. The `-wal`/`-shm` a live writer leaves shadow the
  // main file's pages, so they go first — the damage must be what SQLite reads.
  for suffix in ["-wal", "-shm"] {
    let sidecar = home.path().join(format!("state.sqlite3{suffix}"));
    match fs::remove_file(&sidecar) {
      Ok(()) => {}
      Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
      Err(error) => return Err(error.into()),
    }
  }
  fs::write(&db_path, vec![0xAB; 8192])?;
  let store = crate::store::test_support::TestStoreBuilder::new(home.path()).build()?;
  store.sync_state(|| false)?;
  assert!(store.check_state()?);
  assert_eq!(store.state_db_version()?, Some(1));
  // The set-aside names that remain are this rebuild's stamp set; the older pair was pruned.
  let asides: Vec<String> = fs::read_dir(home.path())?
    .filter_map(|entry| entry.ok())
    .map(|entry| entry.file_name().to_string_lossy().into_owned())
    .filter(|name| is_state_db_set_aside(name))
    .collect();
  assert!(!asides.is_empty(), "{asides:?}");
  let mains: Vec<&String> =
    asides.iter().filter(|name| name.starts_with("state.sqlite3.")).collect();
  assert_eq!(mains.len(), 1, "{asides:?}");
  let all: Vec<String> = fs::read_dir(home.path())?
    .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
    .collect();
  assert!(!home.path().join("state.sqlite3.20200101T000000Z").exists(), "{all:?}");
  assert!(!home.path().join("state.sqlite3-wal.20200101T000000Z").exists(), "{all:?}");
  // The operator hears once, through the rebuild channel, as the file was set aside — not through the fault
  // path, which a rebuild does not touch.
  let mut rebuilds = store.take_state_rebuild_receiver().expect("the rebuild channel");
  let message = rebuilds.blocking_recv().expect("the rebuild report");
  assert!(message.contains("damaged"), "{message}");
  assert!(message.contains("being filled again from the session files"), "{message}");
  assert!(message.contains("no session file changed"), "{message}");
  assert!(message.contains(mains[0].as_str()), "{message}");
  assert!(!message.contains("filled in"), "{message}");
  let mut faults = store.take_state_fault_receiver().expect("the fault channel");
  assert!(faults.try_recv().is_err(), "a rebuild reports no fault");
  Ok(())
}

#[test]
fn a_copy_open_never_rebuilds_a_damaged_database() -> Result<()> {
  let home = tempfile::tempdir()?;
  let store = crate::store::test_support::TestStoreBuilder::new(home.path()).build()?;
  let db_path = home.path().join("state.sqlite3");
  fs::write(&db_path, vec![0xAB; 8192])?;
  let error = store.state_db_open(Opener::Copy).unwrap_err();
  assert!(error.to_string().contains("damaged"), "{error}");
  assert_eq!(fs::read(&db_path)?, vec![0xAB; 8192], "the file stays in place");
  assert!(!fs::read_dir(home.path())?.any(|entry| {
    entry.is_ok_and(|entry| is_state_db_set_aside(&entry.file_name().to_string_lossy()))
  }));
  Ok(())
}

#[test]
fn a_read_only_database_is_no_damage_and_stays_in_place() -> Result<()> {
  let home = tempfile::tempdir()?;
  let store = crate::store::test_support::TestStoreBuilder::new(home.path()).build()?;
  let meta = store.metadata_path("s");
  fs::create_dir_all(meta.parent().unwrap())?;
  fs::write(&meta, r#"{"name":"synthetic","profile":"manager"}"#)?;
  store.sync_state(|| false)?;
  drop(store);
  let db_path = home.path().join("state.sqlite3");
  use std::os::unix::fs::PermissionsExt;
  fs::set_permissions(&db_path, fs::Permissions::from_mode(0o444))?;
  let store = crate::store::test_support::TestStoreBuilder::new(home.path()).build()?;
  assert!(store.state_db().is_err(), "a permission refusal is no damage");
  assert!(fs::read_dir(home.path())?.all(|entry| {
    !entry.is_ok_and(|entry| is_state_db_set_aside(&entry.file_name().to_string_lossy()))
  }));
  fs::set_permissions(&db_path, fs::Permissions::from_mode(0o644))?;
  Ok(())
}

#[test]
fn a_stop_during_the_import_keeps_the_report_and_the_next_start_fills() -> Result<()> {
  let home = tempfile::tempdir()?;
  let store = crate::store::test_support::TestStoreBuilder::new(home.path()).build()?;
  let meta = store.metadata_path("s");
  fs::create_dir_all(meta.parent().unwrap())?;
  fs::write(&meta, r#"{"name":"synthetic","profile":"manager"}"#)?;
  fs::write(home.path().join("state.sqlite3"), vec![0xAB; 8192])?;
  // The server stops as the import begins: the set-aside and its report already happened.
  store.sync_state(|| true)?;
  let mut rebuilds = store.take_state_rebuild_receiver().expect("the rebuild channel");
  let message = rebuilds.blocking_recv().expect("the rebuild report");
  assert!(message.contains("being filled again from the session files"), "{message}");
  assert!(message.contains("no session file changed"), "{message}");
  assert!(rebuilds.try_recv().is_err(), "the report is sent once");
  // The new database is still empty: the stopped walk never filled it.
  assert_eq!(store.state_db_version()?, Some(0));
  drop(store);
  // The next start finds the version-0 file and runs the full import.
  let store = crate::store::test_support::TestStoreBuilder::new(home.path()).build()?;
  store.sync_state(|| false)?;
  assert!(store.check_state()?);
  assert_eq!(store.state_db_version()?, Some(1));
  Ok(())
}

#[test]
fn a_failed_import_after_a_rebuild_reports_both() -> Result<()> {
  let home = tempfile::tempdir()?;
  let store = crate::store::test_support::TestStoreBuilder::new(home.path()).build()?;
  let sessions = store.config().sessions_dir();
  fs::create_dir_all(&sessions)?;
  fs::write(home.path().join("state.sqlite3"), vec![0xAB; 8192])?;
  use std::os::unix::fs::PermissionsExt;
  fs::set_permissions(&sessions, fs::Permissions::from_mode(0o000))?;
  let result = store.sync_state(|| false);
  fs::set_permissions(&sessions, fs::Permissions::from_mode(0o755))?;
  assert!(result.is_err(), "the unreadable sessions directory fails the import");
  // The rebuild report went out at the set-aside; the failed import reports through the fault path after it.
  let mut rebuilds = store.take_state_rebuild_receiver().expect("the rebuild channel");
  let message = rebuilds.blocking_recv().expect("the rebuild report");
  assert!(message.contains("being filled again from the session files"), "{message}");
  let mut faults = store.take_state_fault_receiver().expect("the fault channel");
  let fault = faults.blocking_recv().expect("the import fault");
  assert!(fault.contains("startup comparison failed"), "{fault}");
  Ok(())
}

#[test]
fn a_live_open_before_the_comparison_rebuilds_and_the_import_follows() -> Result<()> {
  let home = tempfile::tempdir()?;
  let store = Arc::new(crate::store::test_support::TestStoreBuilder::new(home.path()).build()?);
  let meta = store.metadata_path("s");
  fs::create_dir_all(meta.parent().unwrap())?;
  fs::write(&meta, r#"{"name":"synthetic","profile":"manager"}"#)?;
  fs::write(home.path().join("state.sqlite3"), vec![0xAB; 8192])?;
  // A fault marker of an earlier run stands: it hides no rebuild report.
  let marker = &store.state_live.faults.marker;
  fs::create_dir_all(marker.parent().unwrap())?;
  fs::write(marker, b"")?;
  let mut rebuilds = store.take_state_rebuild_receiver().expect("the rebuild channel");
  store.start_state_live();
  store.note_state_session("s");
  assert!(recv_within(&mut rebuilds, "rebuild report").contains("damaged"));
  store.sync_state(|| false)?;
  assert!(store.check_state()?);
  assert_eq!(store.state_db_version()?, Some(1));
  assert!(rebuilds.try_recv().is_err(), "the report is sent once");
  store.stop_state_live();
  Ok(())
}

#[test]
fn a_failed_comparison_open_leaves_a_later_live_damage_to_the_next_start() -> Result<()> {
  let home = tempfile::tempdir()?;
  // The comparison's open fails on a refusal that is no damage — the name is a directory — so nothing is set
  // aside and the file stays for a later look.
  fs::create_dir(home.path().join("state.sqlite3"))?;
  let store = Arc::new(crate::store::test_support::TestStoreBuilder::new(home.path()).build()?);
  assert!(store.sync_state(|| false).is_err());
  // Now the name is a damaged file: the live writer's open finds it, stops writes and leaves the rebuild to
  // the next start's comparison.
  fs::remove_dir(home.path().join("state.sqlite3"))?;
  let db_path = home.path().join("state.sqlite3");
  fs::write(&db_path, vec![0xAB; 8192])?;
  let mut faults = store.take_state_fault_receiver().expect("the fault channel");
  let mut rebuilds = store.take_state_rebuild_receiver().expect("the rebuild channel");
  store.start_state_live();
  store.note_state_session("s");
  // The comparison's fault stands, so the damage halt's own report is suppressed; writes still stop.
  let fault = recv_within(&mut faults, "the comparison fault");
  assert!(fault.contains("startup comparison failed"), "{fault}");
  let deadline = Instant::now() + Duration::from_secs(10);
  while !store.state_live.db_halted() {
    assert!(Instant::now() < deadline, "the live writer did not stop the writes");
    std::thread::sleep(Duration::from_millis(1));
  }
  assert!(rebuilds.try_recv().is_err(), "the live writer sends no rebuild report");
  assert_eq!(fs::read(&db_path)?, vec![0xAB; 8192], "the damaged file stays in place");
  store.stop_state_live();
  drop(store);
  // The next start's comparison rebuilds — and its report is not hidden by the standing fault marker.
  let store = crate::store::test_support::TestStoreBuilder::new(home.path()).build()?;
  store.sync_state(|| false)?;
  assert!(store.check_state()?);
  assert_eq!(store.state_db_version()?, Some(1));
  let mut rebuilds = store.take_state_rebuild_receiver().expect("the rebuild channel");
  assert!(rebuilds.blocking_recv().expect("the rebuild report").contains("damaged"));
  Ok(())
}

/// Write session `id`'s files as a settled server leaves them: the metadata doc, one chat event
/// per line, and each run's record doc.
fn seed_message_session(
  store: &Store,
  id: &str,
  doc: &str,
  events: &[&str],
  runs: &[(&str, &str)],
) -> Result<()> {
  fs::create_dir_all(store.chat_events_path(id).parent().unwrap())?;
  fs::write(store.metadata_path(id), doc)?;
  fs::write(store.chat_events_path(id), format!("{}\n", events.join("\n")))?;
  for (run, doc) in runs {
    let path = store.run_metadata_path(id, run);
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(path, doc)?;
  }
  Ok(())
}

/// The session's message rows by event id.
fn message_map(reader: &StateReader, id: &str) -> BTreeMap<String, MessageRow> {
  reader
    .session_messages(id)
    .expect("the message rows read")
    .into_iter()
    .map(|row| (row.id.clone(), row))
    .collect()
}

#[test]
fn message_rows_state_the_log() -> Result<()> {
  let (home, store) = make_test_store();
  seed_message_session(
    &store,
    "s",
    r#"{"name":"synthetic","profile":"manager"}"#,
    &[
      r#"{"id":"tc","type":"task_created","actor":"user","timestamp":"2020-01-01T00:00:00Z"}"#,
      r#"{"id":"m1","type":"user","content":"first","actor":"user","timestamp":"2020-01-01T00:00:01Z","request_id":"send-1"}"#,
      r#"{"id":"m2","type":"user","content":"second","actor":"user","timestamp":"2020-01-01T00:00:02Z","no_wake":true}"#,
      r#"{"id":"halt","type":"run_stop_requested","run_id":"B","request_id":"stop-b","timestamp":"2020-01-01T00:00:03Z"}"#,
      r#"{"id":"rf","type":"run_finished","run_id":"A","outcome":"success","input_event_ids":["m1"],"timestamp":"2020-01-01T00:01:00Z"}"#,
    ],
    &[
      (
        "A",
        r#"{"id":"A","session_id":"s","input_event_ids":["m1"],"pid":100,"started_at":"2020-01-01T00:00:30Z","ended_at":"2020-01-01T00:01:00Z"}"#,
      ),
      (
        "B",
        r#"{"id":"B","session_id":"s","input_event_ids":["m2"],"retry_of_run_id":"A","claimed_at":"2020-01-01T00:00:20Z"}"#,
      ),
    ],
  )?;
  store.sync_state(|| false)?;
  let reader = StateReader::open(home.path().join("state.sqlite3"))?;
  let rows = reader.session_messages("s")?;
  let by_id = message_map(&reader, "s");
  // The task fact and the run's own finish are no message and no request: neither gets a row.
  assert!(!by_id.contains_key("tc"), "{by_id:?}");
  assert!(!by_id.contains_key("rf"), "{by_id:?}");
  assert_eq!(rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(), ["m1", "m2", "halt"]);
  // m1: A's success confirmed it, and A still holds it, so the row is done and names A.
  let m1 = &by_id["m1"];
  assert_eq!(m1.seq, 1);
  assert_eq!((m1.kind.as_str(), m1.state.as_str()), ("user", "done"));
  assert_eq!(m1.run_id.as_deref(), Some("A"));
  assert_eq!(m1.request_id.as_deref(), Some("send-1"));
  assert_eq!(m1.no_wake, None);
  assert!(m1.text.is_empty());
  assert!(!m1.digest.is_empty() && !m1.data.is_empty(), "{m1:?}");
  // m2: still a candidate and unconfirmed, so waiting; B claimed it but its stop before launch
  // released it, so no run holds it and the row is the pending read's answer.
  let m2 = &by_id["m2"];
  assert_eq!((m2.kind.as_str(), m2.state.as_str()), ("user", "waiting"));
  assert_eq!(m2.run_id, None);
  assert_eq!(m2.no_wake, Some(true));
  // The stop request is a row of its own, done, naming its run and request.
  let halt = &by_id["halt"];
  assert_eq!((halt.kind.as_str(), halt.state.as_str()), ("stop", "done"));
  assert_eq!(halt.run_id.as_deref(), Some("B"));
  assert_eq!(halt.request_id.as_deref(), Some("stop-b"));
  assert!(store.check_state()?);
  Ok(())
}

/// Run A fails with a message, its retry B takes it, and B is stopped before its launch: A still
/// holds the message, so the row names A and the message does not return to waiting-unheld.
#[test]
fn a_failed_run_keeps_its_claim_and_the_stopped_retry_names_it() -> Result<()> {
  let (home, store) = make_test_store();
  seed_message_session(
    &store,
    "s",
    r#"{"name":"synthetic","profile":"manager"}"#,
    &[
      r#"{"id":"tc","type":"task_created","actor":"user","timestamp":"2020-01-01T00:00:00Z"}"#,
      r#"{"id":"m1","type":"user","content":"the message","actor":"user","timestamp":"2020-01-01T00:00:01Z"}"#,
      r#"{"id":"rf-a","type":"run_finished","run_id":"A","outcome":"failed","input_event_ids":["m1"],"timestamp":"2020-01-01T00:01:00Z"}"#,
      r#"{"id":"stop-b","type":"run_stop_requested","run_id":"B","request_id":"halt-b","timestamp":"2020-01-01T00:02:00Z"}"#,
    ],
    &[
      (
        "A",
        r#"{"id":"A","session_id":"s","input_event_ids":["m1"],"pid":100,"started_at":"2020-01-01T00:00:30Z","ended_at":"2020-01-01T00:01:00Z"}"#,
      ),
      (
        "B",
        r#"{"id":"B","session_id":"s","input_event_ids":["m1"],"retry_of_run_id":"A","claimed_at":"2020-01-01T00:01:30Z"}"#,
      ),
    ],
  )?;
  store.sync_state(|| false)?;
  let reader = StateReader::open(home.path().join("state.sqlite3"))?;
  let m1 = message_map(&reader, "s").remove("m1").expect("the message's row");
  // The failure confirmed nothing, so the message still waits; A's claim outlives B's release.
  assert_eq!((m1.state.as_str(), m1.run_id.as_deref()), ("waiting", Some("A")), "{m1:?}");
  assert!(store.check_state()?);
  Ok(())
}

/// A run stopped before its launch releases the message it claimed: with no other holder the row
/// is waiting and names no run — the pending read's answer.
#[test]
fn a_stop_before_launch_releases_its_message() -> Result<()> {
  let (home, store) = make_test_store();
  seed_message_session(
    &store,
    "s",
    r#"{"name":"synthetic","profile":"manager"}"#,
    &[
      r#"{"id":"tc","type":"task_created","actor":"user","timestamp":"2020-01-01T00:00:00Z"}"#,
      r#"{"id":"m1","type":"user","content":"the message","actor":"user","timestamp":"2020-01-01T00:00:01Z"}"#,
      r#"{"id":"stop-c","type":"run_stop_requested","run_id":"C","request_id":"halt-c","timestamp":"2020-01-01T00:00:02Z"}"#,
    ],
    &[(
      "C",
      r#"{"id":"C","session_id":"s","input_event_ids":["m1"],"claimed_at":"2020-01-01T00:00:01Z"}"#,
    )],
  )?;
  store.sync_state(|| false)?;
  let reader = StateReader::open(home.path().join("state.sqlite3"))?;
  let m1 = message_map(&reader, "s").remove("m1").expect("the message's row");
  assert_eq!((m1.state.as_str(), m1.run_id.as_deref()), ("waiting", None), "{m1:?}");
  assert!(store.check_state()?);
  Ok(())
}

/// A close passes every waiting message over and a message that arrives while the task is closed
/// starts passed over; a reopen admits the next ones again.
#[test]
fn a_close_passes_waiting_messages_over_and_a_reopen_takes_new_ones() -> Result<()> {
  let (home, store) = make_test_store();
  seed_message_session(
    &store,
    "s",
    r#"{"name":"synthetic","profile":"manager"}"#,
    &[
      r#"{"id":"tc","type":"task_created","actor":"user","timestamp":"2020-01-01T00:00:00Z"}"#,
      r#"{"id":"m1","type":"user","content":"before","actor":"user","timestamp":"2020-01-01T00:00:01Z"}"#,
      r#"{"id":"close","type":"task_closed","outcome":"completed","request_id":"close-1","timestamp":"2020-01-01T00:00:02Z"}"#,
      r#"{"id":"m2","type":"user","content":"while closed","actor":"user","timestamp":"2020-01-01T00:00:03Z"}"#,
      r#"{"id":"reopen","type":"task_reopened","request_id":"reopen-1","timestamp":"2020-01-01T00:00:04Z"}"#,
      r#"{"id":"m3","type":"user","content":"after","actor":"user","timestamp":"2020-01-01T00:00:05Z"}"#,
    ],
    &[],
  )?;
  store.sync_state(|| false)?;
  let reader = StateReader::open(home.path().join("state.sqlite3"))?;
  let rows = message_map(&reader, "s");
  for id in ["m1", "m2"] {
    assert_eq!(rows[id].state, "passed_over", "{id}: {:?}", rows[id]);
  }
  assert_eq!(rows["m3"].state, "waiting", "{:?}", rows["m3"]);
  assert_eq!((rows["close"].kind.as_str(), rows["close"].state.as_str()), ("close", "done"));
  assert_eq!(
    (rows["reopen"].kind.as_str(), rows["reopen"].request_id.as_deref()),
    ("reopen", Some("reopen-1"))
  );
  assert!(store.check_state()?);
  Ok(())
}

/// A deleted session's message rows go with it, and the check finds nothing.
#[test]
fn message_rows_follow_a_session_delete() -> Result<()> {
  let (home, store) = make_test_store();
  seed_message_session(
    &store,
    "s",
    r#"{"name":"synthetic","profile":"manager"}"#,
    &[
      r#"{"id":"tc","type":"task_created","actor":"user","timestamp":"2020-01-01T00:00:00Z"}"#,
      r#"{"id":"m1","type":"user","content":"the message","actor":"user","timestamp":"2020-01-01T00:00:01Z"}"#,
    ],
    &[],
  )?;
  store.sync_state(|| false)?;
  let reader = StateReader::open(home.path().join("state.sqlite3"))?;
  assert!(!reader.session_messages("s")?.is_empty());
  fs::remove_dir_all(store.session_dir("s"))?;
  store.sync_state(|| false)?;
  assert!(reader.session_messages("s")?.is_empty());
  assert!(store.check_state()?);
  Ok(())
}

/// A database written before message rows existed fills them per session: the sessions whose
/// `msg_sig` does not match owe a derivation, and a later start finishes what an earlier one began.
#[test]
fn a_version_one_database_gains_message_rows_per_session() -> Result<()> {
  let (home, store) = make_test_store();
  for id in ["owed", "kept"] {
    seed_message_session(
      &store,
      id,
      r#"{"name":"synthetic","profile":"manager"}"#,
      &[
        r#"{"id":"tc","type":"task_created","actor":"user","timestamp":"2020-01-01T00:00:00Z"}"#,
        &format!(
          r#"{{"id":"m-{id}","type":"user","content":"the message","actor":"user","timestamp":"2020-01-01T00:00:01Z"}}"#
        ),
      ],
      &[],
    )?;
  }
  store.sync_state(|| false)?;
  // What a version-1 file looks like after the schema step: the mark column exists but is empty and
  // the message table holds nothing.
  let (kept_sig, kept_rows) = {
    let reader = StateReader::open(home.path().join("state.sqlite3"))?;
    (reader.get_session("kept")?.and_then(|row| row.msg_sig), reader.session_messages("kept")?)
  };
  {
    let conn = rusqlite::Connection::open(home.path().join("state.sqlite3"))?;
    conn.execute("UPDATE session SET msg_sig = NULL", [])?;
    conn.execute("DELETE FROM message", [])?;
  }
  // A first start fills one session before it is cut; the next start owes only the other.
  let db = store.state_db()?;
  db.write(move |tx| {
    let mut session = tx.get_session("kept")?.expect("the session's row");
    session.msg_sig = kept_sig;
    tx.upsert_session(&session)?;
    for row in &kept_rows {
      tx.upsert_message(row)?;
    }
    Ok(())
  })?;
  store.sync_state(|| false)?;
  let reader = StateReader::open(home.path().join("state.sqlite3"))?;
  for id in ["owed", "kept"] {
    assert_eq!(reader.session_messages(id)?.len(), 1, "{id}");
  }
  assert!(store.check_state()?);
  Ok(())
}

/// A first import cut before its finish leaves complete sessions behind: the next start verifies
/// their stored message rows with the rest and completes the import.
#[test]
fn an_import_cut_after_message_rows_landed_completes_at_the_next_start() -> Result<()> {
  let (home, store) = make_test_store();
  seed_message_session(
    &store,
    "s",
    r#"{"name":"synthetic","profile":"manager"}"#,
    &[
      r#"{"id":"tc","type":"task_created","actor":"user","timestamp":"2020-01-01T00:00:00Z"}"#,
      r#"{"id":"m1","type":"user","content":"the message","actor":"user","timestamp":"2020-01-01T00:00:01Z"}"#,
    ],
    &[],
  )?;
  store.sync_state(|| false)?;
  rusqlite::Connection::open(home.path().join("state.sqlite3"))?
    .execute_batch("PRAGMA user_version = 0")?;
  store.sync_state(|| false)?;
  assert_eq!(store.state_db_version()?, Some(1));
  assert!(store.check_state()?);
  Ok(())
}

/// An older release that knows session and run rows but not message rows rewrites the session's
/// marks and adds a run claim; the newer release's next comparison restores the message rows.
#[test]
fn an_older_release_write_is_repaired_by_the_next_comparison() -> Result<()> {
  let (home, store) = make_test_store();
  seed_message_session(
    &store,
    "s",
    r#"{"name":"synthetic","profile":"manager"}"#,
    &[
      r#"{"id":"tc","type":"task_created","actor":"user","timestamp":"2020-01-01T00:00:00Z"}"#,
      r#"{"id":"m1","type":"user","content":"the message","actor":"user","timestamp":"2020-01-01T00:00:01Z"}"#,
    ],
    &[],
  )?;
  store.sync_state(|| false)?;
  // The older release's world: a run claims the waiting message and a second message arrives; its
  // writer settles the session's and run's marks but knows nothing of `msg_sig` or `message`.
  fs::write(
    store.chat_events_path("s"),
    concat!(
      r#"{"id":"tc","type":"task_created","actor":"user","timestamp":"2020-01-01T00:00:00Z"}"#,
      "\n",
      r#"{"id":"m1","type":"user","content":"the message","actor":"user","timestamp":"2020-01-01T00:00:01Z"}"#,
      "\n",
      r#"{"id":"m2","type":"user","content":"the next","actor":"user","timestamp":"2020-01-01T00:00:02Z"}"#,
      "\n"
    ),
  )?;
  let run = store.run_metadata_path("s", "R");
  fs::create_dir_all(run.parent().unwrap())?;
  fs::write(
    &run,
    r#"{"id":"R","session_id":"s","input_event_ids":["m1"],"pid":50,"started_at":"2020-01-01T00:00:30Z"}"#,
  )?;
  {
    let marks = store.state_marks("s")?;
    let conn = rusqlite::Connection::open(home.path().join("state.sqlite3"))?;
    conn.execute(
      "UPDATE session SET meta_sig = ?1, log_sig = ?2, runs_sig = ?3 WHERE id = 's'",
      rusqlite::params![
        marks.meta.map(|m| m.to_string()),
        marks.log.map(|m| m.to_string()),
        marks.dir.map(|m| m.to_string()),
      ],
    )?;
    conn.execute(
      "INSERT INTO run (id, session_id, doc, facts, file_sig) VALUES ('R', 's', ?1, '{}', ?2) \
       ON CONFLICT(id, session_id) DO UPDATE SET doc = excluded.doc, facts = excluded.facts, file_sig = excluded.file_sig",
      rusqlite::params![
        r#"{"id":"R","session_id":"s","input_event_ids":["m1"],"pid":50,"started_at":"2020-01-01T00:00:30Z"}"#,
        marks.runs.get("R").map(|m| m.to_string()),
      ],
    )?;
  }
  // The message rows still show the older release's world: `msg_sig` lags, so the next comparison
  // owes the session a derivation and `state check` says so rather than failing.
  let reader = StateReader::open(home.path().join("state.sqlite3"))?;
  let report = store.walk_state(&reader, None, || false)?;
  assert!(report.differences.is_empty(), "{:?}", report.differences);
  assert!(
    report.pending.iter().any(|line| line.contains("messages incomplete")),
    "{:?}",
    report.pending
  );
  store.sync_state(|| false)?;
  let rows = message_map(&reader, "s");
  assert_eq!(rows["m1"].run_id.as_deref(), Some("R"), "{:?}", rows["m1"]);
  assert_eq!(rows["m1"].state, "waiting", "{:?}", rows["m1"]);
  assert_eq!(rows["m2"].state, "waiting", "{:?}", rows["m2"]);
  assert!(store.check_state()?);
  Ok(())
}

/// A message row the database lost is a difference `state check` names on a `message ` line.
#[test]
fn a_planted_message_fault_is_named_by_the_check() -> Result<()> {
  let (home, store) = make_test_store();
  seed_message_session(
    &store,
    "s",
    r#"{"name":"synthetic","profile":"manager"}"#,
    &[
      r#"{"id":"tc","type":"task_created","actor":"user","timestamp":"2020-01-01T00:00:00Z"}"#,
      r#"{"id":"m1","type":"user","content":"the message","actor":"user","timestamp":"2020-01-01T00:00:01Z"}"#,
    ],
    &[],
  )?;
  store.sync_state(|| false)?;
  let db = store.state_db()?;
  db.write(|tx| tx.delete_message("s", "m1"))?;
  let reader = StateReader::open(home.path().join("state.sqlite3"))?;
  let report = store.walk_state(&reader, None, || false)?;
  assert!(
    report.differences.iter().any(|line| line.starts_with("message m1 ")),
    "{:?}",
    report.differences
  );
  assert!(!store.check_state()?);
  Ok(())
}

/// A message no live write reached is a difference the check names: `msg_sig` matches the stored marks, so
/// the stored rows count as complete.
#[test]
fn a_message_no_live_write_reached_is_a_difference() -> Result<()> {
  let (home, store) = make_test_store();
  seed_message_session(
    &store,
    "s",
    r#"{"name":"synthetic","profile":"manager"}"#,
    &[r#"{"id":"tc","type":"task_created","actor":"user","timestamp":"2020-01-01T00:00:00Z"}"#],
    &[],
  )?;
  store.sync_state(|| false)?;
  let mut log = fs::read_to_string(store.chat_events_path("s"))?;
  log.push_str(
    r#"{"id":"m1","type":"user","content":"new","actor":"user","timestamp":"2020-01-01T00:00:01Z"}"#,
  );
  log.push('\n');
  fs::write(store.chat_events_path("s"), log)?;
  let reader = StateReader::open(home.path().join("state.sqlite3"))?;
  let report = store.walk_state(&reader, None, || false)?;
  assert!(report.pending.is_empty(), "{:?}", report.pending);
  assert_eq!(report.differences, ["message m1 row=false file=true"]);
  Ok(())
}

/// A launch withheld for good keeps its inputs claimed, the way the pending read answers: the stop
/// request that settles the withhold names the run, so its message row stays held by it.
#[test]
fn a_withheld_launch_keeps_its_message() -> Result<()> {
  let (home, store) = make_test_store();
  seed_message_session(
    &store,
    "s",
    r#"{"name":"synthetic","profile":"manager"}"#,
    &[
      r#"{"id":"tc","type":"task_created","actor":"user","timestamp":"2020-01-01T00:00:00Z"}"#,
      r#"{"id":"m1","type":"user","content":"the message","actor":"user","timestamp":"2020-01-01T00:00:01Z"}"#,
      r#"{"id":"wh","type":"run_launch_withheld","run_id":"W","reason":"closed task","timestamp":"2020-01-01T00:00:02Z"}"#,
      r#"{"id":"stop-w","type":"run_stop_requested","run_id":"W","request_id":"launch-withheld:W","timestamp":"2020-01-01T00:00:03Z"}"#,
    ],
    &[(
      "W",
      r#"{"id":"W","session_id":"s","input_event_ids":["m1"],"claimed_at":"2020-01-01T00:00:01Z"}"#,
    )],
  )?;
  store.sync_state(|| false)?;
  let reader = StateReader::open(home.path().join("state.sqlite3"))?;
  let rows = message_map(&reader, "s");
  let m1 = &rows["m1"];
  assert_eq!((m1.state.as_str(), m1.run_id.as_deref()), ("waiting", Some("W")), "{m1:?}");
  let stop = &rows["stop-w"];
  assert_eq!(
    (stop.kind.as_str(), stop.request_id.as_deref(), stop.run_id.as_deref()),
    ("stop", Some("launch-withheld:W"), Some("W")),
    "{stop:?}"
  );
  assert!(store.check_state()?);
  Ok(())
}

/// A clone's start is a request row like any other the log carried.
#[test]
fn a_clone_start_is_a_row() -> Result<()> {
  let (home, store) = make_test_store();
  seed_message_session(
    &store,
    "s",
    r#"{"name":"synthetic","profile":"manager"}"#,
    &[
      r#"{"id":"tc","type":"task_created","actor":"user","timestamp":"2020-01-01T00:00:00Z"}"#,
      r#"{"id":"cl","type":"clone_start","request_id":"clone-req","parent_session_id":"p","timestamp":"2020-01-01T00:00:01Z"}"#,
    ],
    &[],
  )?;
  store.sync_state(|| false)?;
  let reader = StateReader::open(home.path().join("state.sqlite3"))?;
  let cl = message_map(&reader, "s").remove("cl").expect("the clone's row");
  assert_eq!(
    (cl.kind.as_str(), cl.state.as_str(), cl.request_id.as_deref()),
    ("clone_start", "done", Some("clone-req")),
    "{cl:?}"
  );
  assert!(store.check_state()?);
  Ok(())
}

/// Two events that share a request id each get a row; the digest tells their content apart.
#[test]
fn a_repeated_request_id_gives_each_event_a_row() -> Result<()> {
  let (home, store) = make_test_store();
  seed_message_session(
    &store,
    "s",
    r#"{"name":"synthetic","profile":"manager"}"#,
    &[
      r#"{"id":"tc","type":"task_created","actor":"user","timestamp":"2020-01-01T00:00:00Z"}"#,
      r#"{"id":"m1","type":"user","content":"one","actor":"user","request_id":"dup","timestamp":"2020-01-01T00:00:01Z"}"#,
      r#"{"id":"m2","type":"user","content":"two","actor":"user","request_id":"dup","timestamp":"2020-01-01T00:00:02Z"}"#,
    ],
    &[],
  )?;
  store.sync_state(|| false)?;
  let reader = StateReader::open(home.path().join("state.sqlite3"))?;
  let rows = message_map(&reader, "s");
  for id in ["m1", "m2"] {
    assert_eq!(rows[id].request_id.as_deref(), Some("dup"), "{id}: {:?}", rows[id]);
  }
  assert_ne!(rows["m1"].digest, rows["m2"].digest);
  assert!(store.check_state()?);
  Ok(())
}

/// A database whose `msg_sig` is an older version's owes the session one more derivation: the rows
/// the older writer stored for chat content — which the scan never derives — go, and a second start
/// derives nothing.
#[test]
fn an_m2_signature_owes_a_derivation_that_drops_surplus_rows() -> Result<()> {
  let (home, store) = make_test_store();
  seed_message_session(
    &store,
    "s",
    r#"{"name":"synthetic","profile":"manager"}"#,
    &[
      r#"{"id":"tc","type":"task_created","actor":"user","timestamp":"2020-01-01T00:00:00Z"}"#,
      r#"{"id":"a1","type":"assistant","content":"made up","request_id":"req_a1","timestamp":"2020-01-01T00:00:01Z"}"#,
      r#"{"id":"m1","type":"user","content":"the message","actor":"user","timestamp":"2020-01-01T00:00:02Z"}"#,
    ],
    &[],
  )?;
  store.sync_state(|| false)?;
  // The older release's world: an `m2` signature over the same position and marks, and the
  // assistant's row its live writer stored.
  {
    let reader = StateReader::open(home.path().join("state.sqlite3"))?;
    let session = reader.get_session("s")?.expect("the session's row");
    let sig = session.msg_sig.as_deref().expect("a signature");
    let (_, rest) = sig.split_once(':').expect("a versioned signature");
    let m2 = format!("m2:{rest}");
    let mut row = MessageRow::new("s", "a1");
    row.seq = 1;
    row.kind = "assistant".to_string();
    row.request_id = Some("req_a1".to_string());
    row.state = "done".to_string();
    row.digest = "stale".to_string();
    row.data = "{}".to_string();
    let db = store.state_db()?;
    db.write(move |tx| {
      let mut session = tx.get_session("s")?.expect("the session's row");
      session.msg_sig = Some(m2);
      tx.upsert_session(&session)?;
      tx.upsert_message(&row)?;
      Ok(())
    })?;
  }
  store.sync_state(|| false)?;
  let reader = StateReader::open(home.path().join("state.sqlite3"))?;
  let rows = message_map(&reader, "s");
  assert!(!rows.contains_key("a1"), "{rows:?}");
  assert!(rows.contains_key("m1"), "{rows:?}");
  assert!(store.check_state()?);
  // The repair stamped a fitting signature: the next start derives nothing.
  crate::state_messages::work::take();
  store.sync_state(|| false)?;
  assert_eq!(crate::state_messages::work::take().rows_built, 0);
  assert!(store.check_state()?);
  Ok(())
}

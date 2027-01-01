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
    current: store.file_rows("s", &store.state_marks("s")?)?,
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
    current: store.file_rows("s", &store.state_marks("s")?)?,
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

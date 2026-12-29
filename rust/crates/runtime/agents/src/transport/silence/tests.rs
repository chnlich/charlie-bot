use super::*;
use crate::transport::kill::GroupOwner;
use charliebot_services::backend::ServeTurn;
use futures_util::future::BoxFuture;
use serde_json::Value;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const HOUR: Duration = Duration::from_secs(3600);

struct TestServeTransport(Arc<AtomicUsize>);

impl ServeTransport for TestServeTransport {
  fn take_turn(&self, _command: &[String]) -> anyhow::Result<Box<dyn ServeTurn>> {
    anyhow::bail!("the silence supervisor test does not take a backend turn")
  }

  fn finish_active_turn(&self, _pid: u32) -> BoxFuture<'static, anyhow::Result<()>> {
    let finishes = Arc::clone(&self.0);
    Box::pin(async move {
      finishes.fetch_add(1, Ordering::SeqCst);
      Ok(())
    })
  }

  fn reject_event(&self, _event: &Value) -> anyhow::Result<()> {
    Ok(())
  }
}

fn raw_log_at(directory: &Path, modified: SystemTime) -> PathBuf {
  let raw = directory.join("agent.raw.ndjson");
  fs::write(&raw, b"{\"type\":\"assistant\"}\n").unwrap();
  File::options().write(true).open(&raw).unwrap().set_modified(modified).unwrap();
  raw
}

#[test]
fn a_raw_log_silent_for_the_limit_ends_the_turn() {
  let root = tempfile::tempdir().unwrap();
  let now = SystemTime::now();
  let raw = raw_log_at(root.path(), now - HOUR - Duration::from_secs(1));
  let watch = SilenceWatch::new(ProgressSource::RawLog(raw), now - 2 * HOUR, TURN_SILENCE_LIMIT);
  let message = watch.judge(now).expect("61 minutes of silence ends the turn");
  assert!(message.contains("silence limit"), "{message}");
  assert!(message.contains("last progress at"), "{message}");
}

#[test]
fn a_raw_log_moved_within_the_limit_keeps_the_turn() {
  let root = tempfile::tempdir().unwrap();
  let now = SystemTime::now();
  let raw = raw_log_at(root.path(), now - HOUR + Duration::from_secs(60));
  let watch = SilenceWatch::new(ProgressSource::RawLog(raw), now - 2 * HOUR, TURN_SILENCE_LIMIT);
  assert!(watch.judge(now).is_none(), "59 minutes of silence keeps the turn");
}

#[test]
fn a_reattached_turn_keeps_the_silence_already_on_disk() {
  // The last progress was 30 minutes before the restart, so the limit ends the turn 30 minutes later, not 60.
  let root = tempfile::tempdir().unwrap();
  let progress = SystemTime::now() - Duration::from_secs(30 * 60);
  let raw = raw_log_at(root.path(), progress);
  let watch = SilenceWatch::new(ProgressSource::RawLog(raw), progress - HOUR, TURN_SILENCE_LIMIT);
  assert!(watch.judge(progress + HOUR - Duration::from_secs(1)).is_none());
  assert!(watch.judge(progress + HOUR + Duration::from_secs(1)).is_some());
}

#[test]
fn final_silence_confirmation_clears_an_end_when_new_bytes_arrive() {
  let root = tempfile::tempdir().unwrap();
  let now = SystemTime::now();
  let progress = now - 2 * HOUR;
  let raw = raw_log_at(root.path(), progress);
  let watch = SilenceWatch::new(ProgressSource::RawLog(raw.clone()), progress, HOUR);

  assert!(!watch.judge_now(true));
  assert!(watch.end().message().is_some());
  OpenOptions::new().append(true).open(&raw).unwrap().write_all(b"partial line").unwrap();
  File::options().write(true).open(&raw).unwrap().set_modified(now).unwrap();
  assert!(watch.confirm_end().is_none());
  assert!(watch.judge_now(true));
}

#[test]
fn a_missing_raw_log_surfaces_the_read_error() {
  let root = tempfile::tempdir().unwrap();
  let now = SystemTime::now();
  let watch = SilenceWatch::new(
    ProgressSource::RawLog(root.path().join("absent.ndjson")),
    now - HOUR - Duration::from_secs(1),
    TURN_SILENCE_LIMIT,
  );
  assert!(watch.judge(now).unwrap().starts_with("silence check failed:"));
}

#[test]
fn a_clock_behind_the_progress_surfaces_an_error() {
  let root = tempfile::tempdir().unwrap();
  let progress = SystemTime::now();
  let raw = raw_log_at(root.path(), progress);
  let watch = SilenceWatch::new(ProgressSource::RawLog(raw), progress - HOUR, TURN_SILENCE_LIMIT);
  let message =
    watch.judge(progress - Duration::from_secs(600)).expect("a backward clock jump is an error");
  assert!(message.starts_with("silence check failed:"), "{message}");
}

#[test]
fn a_progress_write_during_the_judgment_is_not_later_than_its_clock_reading() {
  // A child writes its output while the judgment runs. The write lands after the progress read, so the judgment reads
  // the earlier progress and the write waits for the next judgment; it does not end the turn with a clock error.
  let root = tempfile::tempdir().unwrap();
  let base = SystemTime::now();
  let raw = raw_log_at(root.path(), base - Duration::from_secs(10));
  let watch =
    SilenceWatch::new(ProgressSource::RawLog(raw.clone()), base - 2 * HOUR, TURN_SILENCE_LIMIT);
  let judged = watch.limit_message(|| {
    File::options()
      .write(true)
      .open(&raw)
      .unwrap()
      .set_modified(base + Duration::from_millis(1))
      .unwrap();
    base
  });
  assert!(judged.unwrap().is_none(), "ten seconds of silence keeps the turn");
}

fn session_store(directory: &Path) -> PathBuf {
  let database = directory.join("sessions.db");
  let connection = Connection::open(&database).unwrap();
  connection
    .execute_batch(
      "CREATE TABLE sessions (id TEXT PRIMARY KEY, working_directory TEXT NOT NULL, model TEXT NOT NULL,
           created_at INTEGER NOT NULL);
         CREATE TABLE message_nodes (row_id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL,
           node_id INTEGER NOT NULL, created_at INTEGER NOT NULL);
         CREATE TABLE live_row_times (session_id TEXT NOT NULL, row_key TEXT NOT NULL, started_at TEXT NOT NULL,
           PRIMARY KEY (session_id, row_key));",
    )
    .unwrap();
  database
}

#[test]
fn a_session_store_takes_the_latest_step_boundary_of_the_session() {
  let root = tempfile::tempdir().unwrap();
  let database = session_store(root.path());
  let connection = Connection::open(&database).unwrap();
  connection
    .execute(
      "INSERT INTO sessions (id, working_directory, model, created_at) VALUES ('luck-sunstone', '/work', 'm', 900)",
      [],
    )
    .unwrap();
  connection
    .execute("INSERT INTO message_nodes (session_id, node_id, created_at) VALUES ('luck-sunstone', 1, 1000)", [])
    .unwrap();
  connection
    .execute(
      "INSERT INTO live_row_times (session_id, row_key, started_at) VALUES
           ('luck-sunstone', 'a', '1970-01-01T00:50:00.000000001+00:00'),
           ('other-session', 'b', '1970-01-01T09:00:00+00:00')",
      [],
    )
    .unwrap();
  let session = DevinSession {
    database: database.clone(),
    native_session_id: Some("luck-sunstone".into()),
    new_session: None,
  };
  let progress = session_store_progress(&session).unwrap();
  assert_eq!(progress, Some(UNIX_EPOCH + Duration::from_secs(3000) + Duration::from_nanos(1)));
  let missing = DevinSession {
    database: database.clone(),
    native_session_id: Some("no-such-session".into()),
    new_session: None,
  };
  assert_eq!(
    session_store_progress(&missing).unwrap(),
    None,
    "a session row Devin has not created holds no progress"
  );
}

#[test]
fn a_session_store_step_boundary_every_59_minutes_keeps_a_devin_turn() {
  // A Devin-shaped turn: the raw log stays empty; the store gains a step boundary every 59 minutes for 61 minutes.
  let root = tempfile::tempdir().unwrap();
  let database = session_store(root.path());
  let start = UNIX_EPOCH + Duration::from_secs(1_000_000);
  let connection = Connection::open(&database).unwrap();
  connection
    .execute("INSERT INTO sessions (id, working_directory, model, created_at) VALUES ('s', '/work', 'm', 1000000)", [])
    .unwrap();
  connection
    .execute(
      "INSERT INTO message_nodes (session_id, node_id, created_at) VALUES ('s', 1, 1000000)",
      [],
    )
    .unwrap();
  let watch = SilenceWatch::new(
    ProgressSource::SessionStore(DevinSession {
      database: database.clone(),
      native_session_id: Some("s".to_string()),
      new_session: None,
    }),
    start,
    TURN_SILENCE_LIMIT,
  );
  let boundary = start + Duration::from_secs(59 * 60);
  connection
    .execute(
      "UPDATE message_nodes SET created_at = ?1 WHERE session_id = 's'",
      [i64::try_from(boundary.duration_since(UNIX_EPOCH).unwrap().as_secs()).unwrap()],
    )
    .unwrap();
  assert!(
    watch.judge(start + Duration::from_secs(61 * 60)).is_none(),
    "a boundary at minute 59 keeps the turn"
  );
  assert!(
    watch.judge(boundary + HOUR + Duration::from_secs(1)).is_some(),
    "no boundary for 61 minutes ends it"
  );
}

#[test]
fn a_turn_is_watched_on_the_source_its_transport_writes() {
  let root = tempfile::tempdir().unwrap();
  let raw = root.path().join("agent.raw.ndjson");
  let store = Some(session_store(root.path()));
  let now = SystemTime::now();
  assert!(
    turn_watch(TurnWatchSpec {
      transport: TransportKind::RawLog,
      raw_log: &raw,
      store: None,
      native_session_id: None,
      working_directory: Path::new("/work"),
      model: None,
      started_at: now,
      snapshot_existing: true
    })
    .unwrap()
    .is_some()
  );
  assert!(
    turn_watch(TurnWatchSpec {
      transport: TransportKind::Serve,
      raw_log: &raw,
      store: None,
      native_session_id: None,
      working_directory: Path::new("/work"),
      model: None,
      started_at: now,
      snapshot_existing: true
    })
    .unwrap()
    .is_some()
  );
  assert!(
    turn_watch(TurnWatchSpec {
      transport: TransportKind::FinalStdout,
      raw_log: &raw,
      store: store.clone(),
      native_session_id: None,
      working_directory: Path::new("/work"),
      model: Some("m"),
      started_at: now,
      snapshot_existing: true
    })
    .unwrap()
    .is_some(),
    "a new Devin session is watched by its store identity"
  );
  assert!(
    turn_watch(TurnWatchSpec {
      transport: TransportKind::FinalStdout,
      raw_log: &raw,
      store,
      native_session_id: Some("luck-sunstone"),
      working_directory: Path::new("/work"),
      model: None,
      started_at: now,
      snapshot_existing: true
    })
    .unwrap()
    .is_some()
  );
}

#[test]
fn a_new_devin_session_is_resolved_then_progress_is_read_fresh() {
  let root = tempfile::tempdir().unwrap();
  let database = session_store(root.path());
  let start = UNIX_EPOCH + Duration::from_secs(1_000_000);
  let watch = turn_watch(TurnWatchSpec {
    transport: TransportKind::FinalStdout,
    raw_log: &root.path().join("empty.raw"),
    store: Some(database.clone()),
    native_session_id: None,
    working_directory: Path::new("/work"),
    model: Some("m"),
    started_at: start,
    snapshot_existing: true,
  })
  .unwrap()
  .unwrap();
  let connection = Connection::open(&database).unwrap();
  connection
    .execute(
      "INSERT INTO sessions (id, working_directory, model, created_at) VALUES ('new-session', '/work', 'm', 1000001)",
      [],
    )
    .unwrap();
  connection
    .execute("INSERT INTO message_nodes (session_id, node_id, created_at) VALUES ('new-session', 1, 1000030)", [])
    .unwrap();
  assert_eq!(watch.source.last_progress().unwrap(), Some(start + Duration::from_secs(30)));
  connection
    .execute(
      "INSERT INTO live_row_times (session_id, row_key, started_at) VALUES
           ('new-session', 'step-2', '1970-01-12T14:03:20+00:00')",
      [],
    )
    .unwrap();
  assert_eq!(watch.source.last_progress().unwrap(), Some(start + Duration::from_secs(1000)));
}

#[test]
fn a_reattached_devin_turn_resolves_the_session_created_before_restart() {
  let root = tempfile::tempdir().unwrap();
  let database = session_store(root.path());
  let start = UNIX_EPOCH + Duration::from_secs(1_000_000);
  let connection = Connection::open(&database).unwrap();
  connection
      .execute(
        "INSERT INTO sessions (id, working_directory, model, created_at) VALUES ('resume-session', '/work', 'm', 1000020)",
        [],
      )
      .unwrap();
  connection
    .execute("INSERT INTO message_nodes (session_id, node_id, created_at) VALUES ('resume-session', 1, 1000030)", [])
    .unwrap();

  let watch = turn_watch(TurnWatchSpec {
    transport: TransportKind::FinalStdout,
    raw_log: &root.path().join("empty.raw"),
    store: Some(database),
    native_session_id: None,
    working_directory: Path::new("/work"),
    model: Some("m"),
    started_at: start,
    snapshot_existing: false,
  })
  .unwrap()
  .unwrap();

  assert_eq!(watch.source.last_progress().unwrap(), Some(start + Duration::from_secs(30)));
}

#[test]
fn new_devin_session_lookup_excludes_sessions_present_at_launch() {
  let root = tempfile::tempdir().unwrap();
  let database = session_store(root.path());
  let start = UNIX_EPOCH + Duration::from_secs(1_000_000);
  let connection = Connection::open(&database).unwrap();
  connection
    .execute(
      "INSERT INTO sessions (id, working_directory, model, created_at) VALUES ('old', '/work', 'm', 1000001)",
      [],
    )
    .unwrap();
  let watch = turn_watch(TurnWatchSpec {
    transport: TransportKind::FinalStdout,
    raw_log: &root.path().join("empty.raw"),
    store: Some(database.clone()),
    native_session_id: None,
    working_directory: Path::new("/work"),
    model: Some("m"),
    started_at: start,
    snapshot_existing: true,
  })
  .unwrap()
  .unwrap();
  connection
    .execute(
      "INSERT INTO sessions (id, working_directory, model, created_at) VALUES ('new', '/work', 'm', 1000002)",
      [],
    )
    .unwrap();
  connection
    .execute(
      "INSERT INTO message_nodes (session_id, node_id, created_at) VALUES ('old', 1, 1000500)",
      [],
    )
    .unwrap();
  connection
    .execute(
      "INSERT INTO message_nodes (session_id, node_id, created_at) VALUES ('new', 1, 1000030)",
      [],
    )
    .unwrap();

  assert_eq!(watch.source.last_progress().unwrap(), Some(start + Duration::from_secs(30)));
}

#[test]
fn an_unreadable_session_store_ends_the_turn_with_the_read_error() {
  let root = tempfile::tempdir().unwrap();
  let database = root.path().join("unreadable.db");
  fs::write(&database, "not a SQLite database").unwrap();
  let watch = SilenceWatch::new(
    ProgressSource::SessionStore(DevinSession {
      database,
      native_session_id: Some("s".to_string()),
      new_session: None,
    }),
    SystemTime::now(),
    TURN_SILENCE_LIMIT,
  );
  let message = watch.judge(SystemTime::now()).expect("a failed read ends the turn");
  assert!(message.starts_with("silence check failed:"), "{message}");
}

#[test]
fn a_progress_read_error_stays_failed_through_final_confirmation() {
  let root = tempfile::tempdir().unwrap();
  let database = root.path().join("unreadable.db");
  fs::write(&database, "not a SQLite database").unwrap();
  let watch = SilenceWatch::new(
    ProgressSource::SessionStore(DevinSession {
      database,
      native_session_id: Some("s".to_string()),
      new_session: None,
    }),
    SystemTime::now(),
    TURN_SILENCE_LIMIT,
  );
  assert!(!watch.judge_now(true));

  let confirmed = watch.confirm_end().expect("a failed progress read remains an ending");
  assert!(confirmed.starts_with("silence check failed:"), "{confirmed}");
}

#[test]
fn the_liveness_ends_a_silent_turn_once_and_keeps_the_first_message() {
  let root = tempfile::tempdir().unwrap();
  let raw = raw_log_at(root.path(), SystemTime::now() - 2 * HOUR);
  let watch = Arc::new(SilenceWatch::new(
    ProgressSource::RawLog(raw),
    SystemTime::now() - 2 * HOUR,
    TURN_SILENCE_LIMIT,
  ));
  let end = watch.end();
  let alive = Arc::new(AtomicBool::new(true));
  let probe = Arc::clone(&alive);
  let guarded = judged_alive(Some(Arc::clone(&watch)), move || probe.load(Ordering::SeqCst));
  assert!(!guarded(), "a turn silent for two hours is ended at the first judgment");
  let first = end.message().expect("the ending is set").to_string();
  assert!(!guarded(), "the ending stays set");
  assert_eq!(end.message().as_deref(), Some(first.as_str()));
  alive.store(false, Ordering::SeqCst);
  assert!(!guarded(), "a process that already exited is not judged");
}

#[test]
fn new_raw_log_progress_clears_a_pending_silence_end() {
  let root = tempfile::tempdir().unwrap();
  let started_at = SystemTime::now() - 2 * HOUR;
  let raw = raw_log_at(root.path(), started_at);
  let watch =
    SilenceWatch::new(ProgressSource::RawLog(raw.clone()), started_at, TURN_SILENCE_LIMIT);
  assert!(!watch.judge_now(true));
  assert!(watch.end().message().is_some());

  std::fs::write(raw, b"new bytes").unwrap();

  assert!(watch.keeps_running(true), "a final progress read must clear a stale silence judgment");
  assert!(watch.end().message().is_none());
}

#[tokio::test]
async fn a_serve_turn_is_not_finished_when_the_pinned_process_identity_is_stale() {
  let finishes = Arc::new(AtomicUsize::new(0));
  let serve = TestServeTransport(Arc::clone(&finishes));
  let identity =
    ProcessIdentity { pid: std::process::id(), pid_start: Some("stale-start-tick".to_string()) };

  assert!(
    terminate_silent_turn(&identity, GroupOwner::Spawned, || true, Some(&serve)).await.is_err()
  );
  assert_eq!(finishes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_completed_serve_turn_wins_a_silence_judgment() {
  let root = tempfile::tempdir().unwrap();
  let raw = raw_log_at(root.path(), SystemTime::now() - HOUR - Duration::from_secs(1));
  let watch = raw_log_watch(&raw, SystemTime::now() - 2 * HOUR);
  let finishes = Arc::new(AtomicUsize::new(0));
  let serve = Arc::new(TestServeTransport(Arc::clone(&finishes)));
  let identity = ProcessIdentity { pid: std::process::id(), pid_start: None };

  let (result, silence_message) = supervise_serve_turn(
    async { "finished" },
    watch,
    identity,
    GroupOwner::Spawned,
    serve,
    || true,
    || false,
  )
  .await
  .unwrap();

  assert_eq!(result, "finished");
  assert_eq!(silence_message, None);
  assert_eq!(finishes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
#[ignore = "integration"]
async fn a_silent_process_ignoring_sigterm_is_killed_after_five_seconds() {
  let root = tempfile::tempdir().unwrap();
  let ready = root.path().join("ready");
  let mut command = Command::new("/bin/sh");
  command
    .arg("-c")
    .arg("trap '' TERM; : > \"$READY\"; while :; do sleep 1; done")
    .env("READY", &ready);
  // SAFETY: setsid changes only the child process's session before exec and touches no memory.
  unsafe {
    command.pre_exec(|| {
      if libc::setsid() == -1 {
        return Err(std::io::Error::last_os_error());
      }
      Ok(())
    });
  }
  let mut child = command.spawn().unwrap();
  tokio::time::timeout(Duration::from_secs(5), async {
    while !ready.exists() {
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
  })
  .await
  .unwrap();
  let identity = super::super::identity::pin_process_identity(child.id());
  let started = Instant::now();
  let ended = terminate_silent_turn(
    &identity,
    GroupOwner::Spawned,
    || child.try_wait().unwrap().is_none(),
    None,
  )
  .await
  .unwrap();

  assert!(ended);
  assert!(started.elapsed() >= super::super::kill::KILL_ESCALATION_GRACE);
  assert!(child.wait().unwrap().signal().is_some());
}

#[tokio::test]
#[ignore = "integration"]
async fn a_serve_timeout_finishes_its_turn_and_kills_only_the_private_relay_group() {
  let root = tempfile::tempdir().unwrap();
  let ready = root.path().join("ready");
  let mut command = Command::new("/bin/sh");
  command
    .arg("-c")
    .arg("trap '' TERM; : > \"$READY\"; while :; do sleep 1; done")
    .env("READY", &ready);
  // SAFETY: setsid changes only the child process's session before exec and touches no memory.
  unsafe {
    command.pre_exec(|| {
      if libc::setsid() == -1 {
        return Err(std::io::Error::last_os_error());
      }
      Ok(())
    });
  }
  let child = Arc::new(Mutex::new(command.spawn().unwrap()));
  let pid = child.lock().unwrap().id();
  let identity = super::super::identity::pin_process_identity(pid);
  let deadline = Instant::now() + Duration::from_secs(5);
  while !ready.exists() && Instant::now() < deadline {
    std::thread::sleep(Duration::from_millis(5));
  }
  assert!(ready.exists(), "the relay installed its SIGTERM handler");

  let now = SystemTime::now();
  let raw = raw_log_at(root.path(), now - 2 * HOUR);
  let watch = Arc::new(SilenceWatch::new(ProgressSource::RawLog(raw), now - 2 * HOUR, HOUR));
  assert!(!watch.judge_now(true));
  let finishes = Arc::new(AtomicUsize::new(0));
  let serve: Arc<dyn ServeTransport> = Arc::new(TestServeTransport(Arc::clone(&finishes)));
  let child_for_wait = Arc::clone(&child);
  let run = async move {
    loop {
      if let Some(status) = child_for_wait.lock().unwrap().try_wait().unwrap() {
        return status;
      }
      tokio::time::sleep(Duration::from_millis(20)).await;
    }
  };
  let child_for_probe = Arc::clone(&child);
  let (status, message) = supervise_serve_turn(
    run,
    watch,
    identity,
    GroupOwner::Spawned,
    serve,
    move || child_for_probe.lock().unwrap().try_wait().unwrap().is_none(),
    || false,
  )
  .await
  .unwrap();

  assert!(message.unwrap().contains("silence limit"));
  assert_eq!(status.signal(), Some(libc::SIGKILL));
  assert_eq!(finishes.load(Ordering::SeqCst), 1);
}

#[test]
fn a_session_store_devin_has_not_created_holds_no_progress() {
  let root = tempfile::tempdir().unwrap();
  let session = DevinSession {
    database: root.path().join("sessions.db"),
    native_session_id: Some("luck-sunstone".into()),
    new_session: None,
  };
  assert_eq!(session_store_progress(&session).unwrap(), None);
}

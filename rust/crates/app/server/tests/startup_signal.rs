use std::fmt::Write;
use std::io::{self, BufRead, BufReader, Write as _};
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use charliebot_core::inherited_listener::USE_INHERITED_LISTENER_ENV;
use charliebot_core::{event_types, logline};
use charliebot_shell_harness::copy_file;
use nix::sched::{CpuSet, sched_getaffinity, sched_setaffinity};
use nix::sys::signal::{self, Signal};
use nix::unistd::Pid;

const RECOVERY_GATE_MS: &str = "30000";
const BOOT_STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// Whether a server log line is a record of `event`. A line that is not a log line is no record.
fn is_event(line: &str, event: &str) -> bool {
  logline::parse(line).is_some_and(|row| row.event == event)
}

/// The value of one field of a server log line, when the line is a log line that has the field.
fn field_of(line: &str, key: &str) -> Option<String> {
  logline::parse(line)?.field(key).map(str::to_string)
}

struct ServerChild(Child);

impl Drop for ServerChild {
  fn drop(&mut self) {
    if self.0.try_wait().expect("the server child status can be read").is_none() {
      let _ = self.0.kill();
      let _ = self.0.wait();
    }
  }
}

fn config_text(port: u16) -> String {
  format!(
    "server:\n  host: 127.0.0.1\n  port: {port}\n  session_memory_max_mb: 0\n  session_swap_max_mb: 0\n  session_tasks_max: 0\n  min_free_disk_gib: 0\n  enable_local_work_guard: false\nbackends:\n  options:\n    - id: claude-synthetic\n      label: Synthetic\n      type: cc-claude\n      model: claude-fable-5-1\n    - id: claude-opus\n      label: Synthetic Opus\n      type: cc-claude\n      model: claude-opus-5\n    - id: claude-fable\n      label: Synthetic Fable\n      type: cc-claude\n      model: claude-fable-5-1\n  calls:\n    new_session: claude-synthetic\n"
  )
}

/// `config_text` with its `claude-fable` option removed, so a default cron entry names a backend the config lacks.
fn config_text_without_fable(port: u16) -> String {
  let fable =
    "    - id: claude-fable\n      label: Synthetic Fable\n      type: cc-claude\n      model: claude-fable-5-1\n";
  let text = config_text(port).replace(fable, "");
  assert!(!text.contains("id: claude-fable"), "the fable option is removed: {text}");
  text
}

fn prepare_home(root: &Path, port: u16) -> PathBuf {
  prepare_home_with_config(root, &config_text(port))
}

fn prepare_home_with_config(root: &Path, config: &str) -> PathBuf {
  let home = root.join("home");
  std::fs::create_dir_all(&home).expect("the synthetic home is created");
  std::fs::write(home.join("config.yaml"), config).expect("the synthetic config is written");
  std::fs::write(home.join("credentials.yaml"), "").expect("the synthetic credentials file is written");
  home
}

fn test_server_binary(root: &Path) -> PathBuf {
  let directory = root.join("server-bin");
  std::fs::create_dir_all(&directory).expect("the synthetic server directory is created");
  let server = directory.join("charliebot-server");
  if !server.exists() {
    copy_file(Path::new(env!("CARGO_BIN_EXE_charliebot-server")), &server);
  }
  let cli = directory.join("charliebot");
  if !cli.exists() {
    std::fs::write(&cli, "test fixture; this file is not run\n").expect("the fake CLI file is written");
    let mut permissions = std::fs::metadata(&cli).expect("the fake CLI metadata is read").permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&cli, permissions).expect("the fake CLI is executable");
  }
  server
}

/// The CPUs a test server may run on.
#[derive(Clone, Copy)]
enum Cpus {
  All,
  /// The first CPU the test itself may run on. The walk then runs every batch on its own thread, so its length follows
  /// the fixture and not the host's core count.
  One,
}

/// Restricts the command's process to one CPU the test may run on.
fn pin_to_one_cpu(command: &mut Command) {
  let allowed = sched_getaffinity(Pid::from_raw(0)).expect("the test reads its CPU affinity");
  let cpu = (0..CpuSet::count())
    .find(|&cpu| allowed.is_set(cpu).expect("the CPU index is within the set"))
    .expect("the test may run on at least one CPU");
  let mut one = CpuSet::new();
  one.set(cpu).expect("the CPU index is within the set");
  // SAFETY: the hook makes one system call and allocates nothing, so it is safe between fork and exec.
  unsafe {
    command.pre_exec(move || sched_setaffinity(Pid::from_raw(0), &one).map_err(io::Error::from));
  }
}

fn start_server(
  root: &Path,
  home: &Path,
  gate_recovery: bool,
  cpus: Cpus,
) -> (ServerChild, Receiver<io::Result<String>>) {
  spawn_server(root, home, gate_recovery, cpus, None)
}

/// Starts the server with `listener` handed over on stdin, under `USE_INHERITED_LISTENER=1`.
fn start_server_on_handed_listener(
  root: &Path,
  home: &Path,
  listener: std::net::TcpListener,
) -> (ServerChild, Receiver<io::Result<String>>) {
  spawn_server(root, home, false, Cpus::All, Some(listener))
}

fn spawn_server(
  root: &Path,
  home: &Path,
  gate_recovery: bool,
  cpus: Cpus,
  handed: Option<std::net::TcpListener>,
) -> (ServerChild, Receiver<io::Result<String>>) {
  let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../..");
  let mut command = Command::new(test_server_binary(root));
  command
    .current_dir(&repo_root)
    .env_clear()
    .env("PATH", "/usr/bin:/bin")
    .env("HOME", root)
    .env("CHARLIEBOT_HOME", home)
    .env("CHARLIEBOT_REPO_ROOT", &repo_root)
    .stdout(Stdio::piped())
    .stderr(Stdio::null());
  match handed {
    Some(listener) => {
      command.env(USE_INHERITED_LISTENER_ENV, "1").stdin(Stdio::from(OwnedFd::from(listener)));
    }
    None => {
      command.stdin(Stdio::null());
    }
  }
  if gate_recovery {
    command.env("CHARLIEBOT_TEST_TASK_RECOVERY_DELAY_MS", RECOVERY_GATE_MS);
  }
  if let Cpus::One = cpus {
    pin_to_one_cpu(&mut command);
  }
  let mut child = ServerChild(command.spawn().expect("the server process starts"));
  let stdout = child.0.stdout.take().expect("the server stdout is piped");
  let (sender, receiver) = mpsc::channel();
  thread::spawn(move || {
    for line in BufReader::new(stdout).lines() {
      if sender.send(line).is_err() {
        break;
      }
    }
  });
  (child, receiver)
}

fn wait_for_event(
  child: &mut ServerChild,
  receiver: &Receiver<io::Result<String>>,
  event: &str,
  timeout: Duration,
) -> Vec<String> {
  let deadline = Instant::now() + timeout;
  let mut lines = Vec::new();
  loop {
    let remaining = deadline.saturating_duration_since(Instant::now());
    assert!(!remaining.is_zero(), "the server did not log {event}; output: {lines:?}");
    match receiver.recv_timeout(remaining) {
      Ok(Ok(line)) => {
        let matched = is_event(&line, event);
        lines.push(line);
        if matched {
          return lines;
        }
      }
      Ok(Err(error)) => panic!("reading the server log failed: {error}"),
      Err(mpsc::RecvTimeoutError::Timeout) => {
        let status = child.0.try_wait().expect("the server child status can be read");
        panic!("the server did not log {event} within {timeout:?}; status: {status:?}; output: {lines:?}");
      }
      Err(mpsc::RecvTimeoutError::Disconnected) => {
        let status = child.0.try_wait().expect("the server child status can be read");
        panic!("the server log closed before {event}; status: {status:?}; output: {lines:?}");
      }
    }
  }
}

fn send_signal(child: &ServerChild, signal_to_send: Signal) {
  signal::kill(Pid::from_raw(child.0.id() as i32), signal_to_send).expect("the signal reaches the server process");
}

fn collect_available(receiver: &Receiver<io::Result<String>>, lines: &mut Vec<String>) {
  loop {
    match receiver.try_recv() {
      Ok(Ok(line)) => lines.push(line),
      Ok(Err(error)) => panic!("reading the server log failed: {error}"),
      Err(mpsc::TryRecvError::Empty | mpsc::TryRecvError::Disconnected) => return,
    }
  }
}

fn wait_for_exit(
  child: &mut ServerChild,
  receiver: &Receiver<io::Result<String>>,
  lines: &mut Vec<String>,
  timeout: Duration,
) -> (ExitStatus, Duration) {
  let started = Instant::now();
  let deadline = started + timeout;
  loop {
    collect_available(receiver, lines);
    if let Some(status) = child.0.try_wait().expect("the server child status can be read") {
      return (status, started.elapsed());
    }
    assert!(Instant::now() < deadline, "the server did not exit within {timeout:?}; output: {lines:?}");
    thread::sleep(Duration::from_millis(10));
  }
}

fn drain_logs(receiver: &Receiver<io::Result<String>>, lines: &mut Vec<String>) {
  loop {
    match receiver.recv_timeout(Duration::from_secs(2)) {
      Ok(Ok(line)) => lines.push(line),
      Ok(Err(error)) => panic!("reading the server log failed: {error}"),
      Err(mpsc::RecvTimeoutError::Disconnected) => return,
      Err(mpsc::RecvTimeoutError::Timeout) => panic!("the server log reader did not close after process exit"),
    }
  }
}

#[cfg(debug_assertions)]
fn assert_boot_signal(signal_to_send: Signal) {
  let temporary = tempfile::tempdir().expect("the synthetic home tempdir is created");
  let home = prepare_home(temporary.path(), 0);
  let (mut server, receiver) = start_server(temporary.path(), &home, true, Cpus::All);
  let mut lines = wait_for_event(&mut server, &receiver, "task_tree_recovery_test_gate", Duration::from_secs(20));
  assert!(
    lines.iter().any(|line| field_of(line, "delay_ms").as_deref() == Some(RECOVERY_GATE_MS)),
    "the test recovery delay is 30 seconds: {lines:?}"
  );
  assert!(!lines.iter().any(|line| is_event(line, "server_ready")));

  send_signal(&server, signal_to_send);
  let (status, elapsed) = wait_for_exit(&mut server, &receiver, &mut lines, BOOT_STOP_TIMEOUT);
  drain_logs(&receiver, &mut lines);
  println!("{signal_to_send:?} during task recovery exited in {:.3}s", elapsed.as_secs_f64());
  assert!(elapsed < BOOT_STOP_TIMEOUT, "the process took {elapsed:?} to stop");
  assert!(!lines.iter().any(|line| is_event(line, "server_ready")), "{lines:?}");
  let shutdowns: Vec<&String> = lines.iter().filter(|line| is_event(line, "charliebot_shutdown")).collect();
  assert_eq!(shutdowns.len(), 1, "the boot stop logs one shutdown line: {lines:?}");
  assert_eq!(
    field_of(shutdowns[0], "boot").as_deref(),
    Some("true"),
    "the shutdown line marks a boot stop: {shutdowns:?}"
  );
  match signal_to_send {
    Signal::SIGTERM => assert_eq!(status.signal(), Some(Signal::SIGTERM as i32), "{status:?}"),
    Signal::SIGINT => assert_eq!(status.code(), Some(0), "{status:?}"),
    signal => panic!("unexpected test signal {signal}"),
  }

  let (mut restarted, restarted_receiver) = start_server(temporary.path(), &home, false, Cpus::All);
  let mut restarted_lines =
    wait_for_event(&mut restarted, &restarted_receiver, "server_ready", Duration::from_secs(30));
  assert!(
    !restarted_lines.iter().any(|line| is_event(line, "task_recovery_node_failed")),
    "the restarted home recovers without a failed node: {restarted_lines:?}"
  );
  send_signal(&restarted, Signal::SIGTERM);
  let (status, elapsed) = wait_for_exit(&mut restarted, &restarted_receiver, &mut restarted_lines, BOOT_STOP_TIMEOUT);
  drain_logs(&restarted_receiver, &mut restarted_lines);
  assert_eq!(status.signal(), Some(Signal::SIGTERM as i32), "{status:?}");
  assert!(elapsed < BOOT_STOP_TIMEOUT, "the restarted server took {elapsed:?} to stop");
}

// The delay gate `wait_test_recovery_gate` exists only in debug builds, so a release build has no gate to stop in.
#[cfg(debug_assertions)]
#[test]
#[ignore = "integration"]
fn sigterm_stops_task_recovery_during_boot() {
  assert_boot_signal(Signal::SIGTERM);
}

// The delay gate `wait_test_recovery_gate` exists only in debug builds, so a release build has no gate to stop in.
#[cfg(debug_assertions)]
#[test]
#[ignore = "integration"]
fn sigint_stops_task_recovery_during_boot() {
  assert_boot_signal(Signal::SIGINT);
}

/// A start into an empty home seeds each default task's host file, the proactive agent's included.
#[test]
#[ignore = "integration"]
fn startup_seeds_the_missing_default_cron_files() {
  let temporary = tempfile::tempdir().expect("the synthetic home tempdir is created");
  let home = prepare_home(temporary.path(), 0);
  let (mut server, receiver) = start_server(temporary.path(), &home, false, Cpus::All);
  let mut lines = wait_for_event(&mut server, &receiver, "server_ready", Duration::from_secs(30));
  assert!(
    lines.iter().any(|line| {
      is_event(line, "cron_default_task_seeded") && field_of(line, "task").as_deref() == Some("proactive-agent")
    }),
    "the start seeds the proactive-agent host file: {lines:?}"
  );
  assert!(home.join("config.d/cron.d/proactive-agent.yaml").is_file());

  send_signal(&server, Signal::SIGTERM);
  let (status, elapsed) = wait_for_exit(&mut server, &receiver, &mut lines, BOOT_STOP_TIMEOUT);
  drain_logs(&receiver, &mut lines);
  assert_eq!(status.signal(), Some(Signal::SIGTERM as i32), "{status:?}");
  assert!(elapsed < BOOT_STOP_TIMEOUT, "the server took {elapsed:?} to stop");

  let (mut restarted, restarted_receiver) = start_server(temporary.path(), &home, false, Cpus::All);
  let mut restarted_lines =
    wait_for_event(&mut restarted, &restarted_receiver, "server_ready", Duration::from_secs(30));
  assert!(
    !restarted_lines.iter().any(|line| is_event(line, "cron_default_task_seeded")),
    "the restart finds all default files and seeds none: {restarted_lines:?}"
  );
  send_signal(&restarted, Signal::SIGTERM);
  let (status, elapsed) = wait_for_exit(&mut restarted, &restarted_receiver, &mut restarted_lines, BOOT_STOP_TIMEOUT);
  drain_logs(&restarted_receiver, &mut restarted_lines);
  assert_eq!(status.signal(), Some(Signal::SIGTERM as i32), "{status:?}");
  assert!(elapsed < BOOT_STOP_TIMEOUT, "the restarted server took {elapsed:?} to stop");
}

/// A fresh home whose config lacks the backend that the memory-curator default names starts: the entry is skipped with
/// one warning that names it and the backend, the other default files are seeded, and the next boot starts too.
#[test]
#[ignore = "integration"]
fn a_default_cron_entry_naming_a_missing_backend_does_not_stop_the_start() {
  let temporary = tempfile::tempdir().expect("the synthetic home tempdir is created");
  let home = prepare_home_with_config(temporary.path(), &config_text_without_fable(0));
  let (mut server, receiver) = start_server(temporary.path(), &home, false, Cpus::All);
  let mut lines = wait_for_event(&mut server, &receiver, "server_ready", Duration::from_secs(30));
  assert!(
    lines.iter().any(|line| {
      is_event(line, "cron_default_task_skipped_missing_backend")
        && field_of(line, "task").as_deref() == Some("memory-curator")
        && field_of(line, "backends").as_deref() == Some("claude-fable")
    }),
    "the start skips memory-curator and names its missing backend: {lines:?}"
  );
  assert!(!home.join("config.d/cron.d/memory-curator.yaml").exists(), "memory-curator is not seeded");
  assert!(home.join("config.d/cron.d/proactive-agent.yaml").is_file());

  send_signal(&server, Signal::SIGTERM);
  let (status, elapsed) = wait_for_exit(&mut server, &receiver, &mut lines, BOOT_STOP_TIMEOUT);
  drain_logs(&receiver, &mut lines);
  assert_eq!(status.signal(), Some(Signal::SIGTERM as i32), "{status:?}");
  assert!(elapsed < BOOT_STOP_TIMEOUT, "the server took {elapsed:?} to stop");

  let (mut restarted, restarted_receiver) = start_server(temporary.path(), &home, false, Cpus::All);
  let mut restarted_lines =
    wait_for_event(&mut restarted, &restarted_receiver, "server_ready", Duration::from_secs(30));
  send_signal(&restarted, Signal::SIGTERM);
  let (status, elapsed) = wait_for_exit(&mut restarted, &restarted_receiver, &mut restarted_lines, BOOT_STOP_TIMEOUT);
  drain_logs(&restarted_receiver, &mut restarted_lines);
  assert_eq!(status.signal(), Some(Signal::SIGTERM as i32), "{status:?}");
  assert!(elapsed < BOOT_STOP_TIMEOUT, "the restarted server took {elapsed:?} to stop");
}

/// A port another listener holds: the bind fails before `server_ready` is logged, so the server logs `bind_failed` as
/// an error line that carries the address, logs no `server_ready`, and exits with the config status.
#[test]
#[ignore = "integration"]
fn a_failed_bind_logs_an_error_line_and_exits_with_the_config_status() {
  let temporary = tempfile::tempdir().expect("the synthetic home tempdir is created");
  let occupied = std::net::TcpListener::bind("127.0.0.1:0").expect("a port to occupy");
  let port = occupied.local_addr().expect("the occupied address").port();
  let home = prepare_home(temporary.path(), port);

  let (mut server, receiver) = start_server(temporary.path(), &home, false, Cpus::All);
  let mut lines = wait_for_event(&mut server, &receiver, "bind_failed", Duration::from_secs(30));
  assert!(
    !lines.iter().any(|line| is_event(line, "server_ready")),
    "server_ready is logged only after the bind succeeds: {lines:?}"
  );
  let line = lines.last().expect("the bind failure line");
  let row = logline::parse(line).expect("the bind failure line is a log line");
  assert_eq!(row.event, "bind_failed");
  assert!(row.location.starts_with("server/main.rs:"), "the location names the call in main.rs: {line}");
  assert!(
    field_of(line, "error").is_some_and(|error| error.contains(&format!("127.0.0.1:{port}"))),
    "the bind error names the address: {line}"
  );
  let (status, _) = wait_for_exit(&mut server, &receiver, &mut lines, BOOT_STOP_TIMEOUT);
  assert_eq!(status.code(), Some(1), "{status:?}");
}

/// The ready boot logs one `memory_accounting` reading after `server_ready`, carrying each field the readback names.
#[test]
#[ignore = "integration"]
fn the_ready_boot_logs_one_memory_accounting_reading() {
  let temporary = tempfile::tempdir().expect("the synthetic home tempdir is created");
  let home = prepare_home(temporary.path(), 0);
  let (mut server, receiver) = start_server(temporary.path(), &home, false, Cpus::All);
  let mut lines = wait_for_event(&mut server, &receiver, "memory_accounting", Duration::from_secs(30));
  let ready = lines.iter().position(|line| is_event(line, "server_ready")).expect("the reading follows server_ready");
  let reading = lines.last().expect("the reading line");
  assert!(ready < lines.len() - 1, "the reading follows server_ready: {lines:?}");
  let mut fields = vec![
    "events_cache_sessions",
    "events_cache_events",
    "metadata_cache_entries",
    "task_state_tail_cache_entries",
    "activity_cache_entries",
    "run_facts_by_session_entries",
    "aggregators_entries",
    "node_facts_cache_entries",
    "vm_rss_kb",
    "vm_hwm_kb",
  ];
  if cfg!(feature = "use-mimalloc") {
    fields.extend(["mi_current_commit_bytes", "mi_peak_commit_bytes", "mi_current_rss_bytes", "mi_peak_rss_bytes"]);
  }
  for field in fields {
    assert!(
      field_of(reading, field).is_some_and(|value| value.parse::<u64>().is_ok()),
      "{field} is a number in the reading: {reading}"
    );
  }

  send_signal(&server, Signal::SIGTERM);
  let (status, _) = wait_for_exit(&mut server, &receiver, &mut lines, BOOT_STOP_TIMEOUT);
  assert_eq!(status.signal(), Some(Signal::SIGTERM as i32), "{status:?}");
}

/// A listener the test binds and hands to the server on stdin: the server serves that socket and logs `server_ready`.
/// The configured port is the handed socket's own port, so a server that binds it again fails with `bind_failed`.
#[test]
#[ignore = "integration"]
fn a_handed_listener_serves_the_configured_port_without_binding_it_again() {
  let temporary = tempfile::tempdir().expect("the synthetic home tempdir is created");
  let handed = std::net::TcpListener::bind("127.0.0.1:0").expect("a port to hand over");
  let port = handed.local_addr().expect("the handed address").port();
  let home = prepare_home(temporary.path(), port);

  let (mut server, receiver) = start_server_on_handed_listener(temporary.path(), &home, handed);
  wait_for_event(&mut server, &receiver, "server_ready", Duration::from_secs(30));
}

/// The idle-compaction startup segment's limit. The log counts whole milliseconds, so a start that takes under one
/// millisecond reads 0; the limit leaves room for a loaded host, and is far below the 25-40 second boot the scan held.
const IDLE_COMPACTION_START_LIMIT_MS: u64 = 100;

/// The status line of the server's answer to a GET of `/` on `port`.
fn first_status_line(port: u16) -> String {
  let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).expect("the server port accepts a connection");
  stream.set_read_timeout(Some(Duration::from_secs(30))).expect("the read timeout is set");
  stream.write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n").expect("the request is sent");
  let mut line = String::new();
  BufReader::new(stream).read_line(&mut line).expect("the server answers the request");
  line.trim_end().to_string()
}

/// The idle-compaction startup service starts its scan in the background, so its start segment stays short and the
/// first request is answered at once after `server_ready`.
#[test]
#[ignore = "integration"]
fn the_idle_compaction_startup_does_not_delay_the_first_answered_request() {
  let temporary = tempfile::tempdir().expect("the synthetic home tempdir is created");
  let handed = std::net::TcpListener::bind("127.0.0.1:0").expect("a port to hand over");
  let port = handed.local_addr().expect("the handed address").port();
  let home = prepare_home(temporary.path(), port);

  let started = Instant::now();
  let (mut server, receiver) = start_server_on_handed_listener(temporary.path(), &home, handed);
  let mut lines = wait_for_event(&mut server, &receiver, "server_ready", Duration::from_secs(30));
  let status_line = first_status_line(port);
  println!("the first request was answered {:?} after the server process started", started.elapsed());

  assert!(status_line.starts_with("HTTP/1.1 "), "the first request is answered: {status_line:?}");
  let segment = lines
    .iter()
    .find(|line| {
      is_event(line, "startup_segment")
        && field_of(line, "segment").as_deref() == Some("service:idle_compaction_startup")
    })
    .expect("the start logs the idle-compaction service's segment");
  let service_ms: u64 = field_of(segment, "elapsed_ms")
    .expect("the segment has elapsed_ms")
    .parse()
    .expect("elapsed_ms is a whole number of milliseconds");
  println!("the idle-compaction service start took {service_ms} ms");
  assert!(service_ms < IDLE_COMPACTION_START_LIMIT_MS, "the service start waits for its scan: {segment}");
  assert!(!lines.iter().any(|line| is_event(line, "idle_compaction_startup_failed")), "{lines:?}");

  send_signal(&server, Signal::SIGTERM);
  let (status, elapsed) = wait_for_exit(&mut server, &receiver, &mut lines, BOOT_STOP_TIMEOUT);
  drain_logs(&receiver, &mut lines);
  assert_eq!(status.signal(), Some(Signal::SIGTERM as i32), "{status:?}");
  assert!(elapsed < BOOT_STOP_TIMEOUT, "the server took {elapsed:?} to stop");
}

/// Task-tree nodes the boot pass walks, and the chat events each node carries. On one CPU the walk takes at least
/// `WALK_MIN_MS`, so the signal lands between nodes. Each node's events are inert: the store names their type and every
/// fold ignores it, which lengthens the walk without a directory per node. A type the store does not name logs a
/// `store_fold_unnamed_type` error line from each fold for each event, millions of lines whose writing, not the walk,
/// would set the boot's length. A release build walks an event about six times faster than a debug build, so its nodes
/// carry five times the events.
const WALK_SESSIONS: usize = 200;
const WALK_EVENTS: usize = if cfg!(debug_assertions) { 4_800 } else { 24_000 };
const WALK_MIN_MS: u64 = 2_000;

/// Writes task-tree nodes: a profiled session whose chat events open with a creation boundary. A session without a
/// profile is a v1 session, and the startup check refuses a home that holds one.
fn write_sessions(home: &Path, count: usize) {
  let sessions = home.join("sessions");
  for index in 0..count {
    let id = format!("synthetic-session-{index:05}");
    let data = sessions.join(&id).join("data");
    std::fs::create_dir_all(&data).expect("the synthetic session data directory is created");
    let metadata = serde_json::json!({"id": id, "name": id, "profile": "manager"});
    std::fs::write(sessions.join(&id).join("metadata.json"), metadata.to_string())
      .expect("the synthetic session metadata is written");
    let mut events = format!("{}\n", serde_json::json!({"id": format!("{id}-created"), "type": "task_created"}));
    for event in 0..WALK_EVENTS {
      let inert = serde_json::json!({"id": format!("{id}-event-{event:05}"), "type": event_types::RATE_LIMIT_EVENT});
      writeln!(events, "{inert}").expect("the synthetic chat events are formatted");
    }
    std::fs::write(data.join("chat_events.jsonl"), events).expect("the synthetic chat events are written");
  }
}

fn recovery_elapsed_ms(lines: &[String]) -> u64 {
  let line = lines
    .iter()
    .find(|line| is_event(line, "task_tree_recovery_done"))
    .expect("the boot pass logs task_tree_recovery_done");
  field_of(line, "elapsed_ms")
    .expect("the done line has elapsed_ms")
    .parse()
    .expect("elapsed_ms is a whole number of milliseconds")
}

/// The `startup_segment` lines of one start, as (segment, elapsed_ms), must sum to its `ready_in_ms` and name the
/// task-tree walk, because the startup rewrite ranks its work by these segments.
fn assert_segments_cover_ready(lines: &[String]) {
  let ready_line = lines.iter().find(|line| is_event(line, "server_ready")).expect("the start logs server_ready");
  let ready_in_ms: u64 = field_of(ready_line, "ready_in_ms")
    .expect("server_ready has ready_in_ms")
    .parse()
    .expect("ready_in_ms is a whole number of milliseconds");
  let segments: Vec<(String, u64)> = lines
    .iter()
    .filter(|line| is_event(line, "startup_segment"))
    .map(|line| {
      let name = field_of(line, "segment").expect("a segment line names its segment");
      let elapsed_ms = field_of(line, "elapsed_ms")
        .expect("a segment line has elapsed_ms")
        .parse()
        .expect("elapsed_ms is a whole number of milliseconds");
      (name, elapsed_ms)
    })
    .collect();
  let total: u64 = segments.iter().map(|(_, elapsed_ms)| elapsed_ms).sum();
  assert_eq!(total, ready_in_ms, "the segments do not sum to ready_in_ms: {segments:?}");
  assert!(
    segments.iter().any(|(name, _)| name == "recovery:task_recovery"),
    "no segment covers the task-tree walk: {segments:?}"
  );
}

/// SIGTERM during a real node walk. Neither boot sets the delay gate, so the walk's own stop checks end it. Both boots
/// run on one CPU, where the walk's length follows the fixture; on many cores its parallel reads end it in a fraction of
/// `WALK_MIN_MS`.
#[test]
#[ignore = "integration"]
fn sigterm_stops_the_node_walk_without_the_delay_gate() {
  let temporary = tempfile::tempdir().expect("the synthetic home tempdir is created");
  let home = prepare_home(temporary.path(), 0);
  write_sessions(&home, WALK_SESSIONS);

  let (mut server, receiver) = start_server(temporary.path(), &home, false, Cpus::One);
  let mut lines = wait_for_event(&mut server, &receiver, "task_tree_recovery_walk_started", Duration::from_secs(20));
  send_signal(&server, Signal::SIGTERM);
  let (status, elapsed) = wait_for_exit(&mut server, &receiver, &mut lines, BOOT_STOP_TIMEOUT);
  drain_logs(&receiver, &mut lines);
  println!("SIGTERM during the node walk exited in {:.3}s", elapsed.as_secs_f64());
  assert!(elapsed < BOOT_STOP_TIMEOUT, "the process took {elapsed:?} to stop");
  // A full walk takes at least WALK_MIN_MS, so an exit sooner than that means the stop ended the walk.
  assert!(elapsed < Duration::from_millis(WALK_MIN_MS), "the stop took {elapsed:?}; the walk ran to its end");
  assert_eq!(status.signal(), Some(Signal::SIGTERM as i32), "{status:?}");
  assert!(
    !lines.iter().any(|line| is_event(line, "task_tree_recovery_done")),
    "the walk finished before the stop reached it: {lines:?}"
  );
  assert!(!lines.iter().any(|line| is_event(line, "server_ready")), "{lines:?}");
  let shutdowns: Vec<&String> = lines.iter().filter(|line| is_event(line, "charliebot_shutdown")).collect();
  assert_eq!(shutdowns.len(), 1, "the boot stop logs one shutdown line: {lines:?}");
  assert_eq!(
    field_of(shutdowns[0], "boot").as_deref(),
    Some("true"),
    "the shutdown line marks a boot stop: {shutdowns:?}"
  );

  let (mut restarted, restarted_receiver) = start_server(temporary.path(), &home, false, Cpus::One);
  let mut restarted_lines =
    wait_for_event(&mut restarted, &restarted_receiver, "server_ready", Duration::from_secs(60));
  let walk_ms = recovery_elapsed_ms(&restarted_lines);
  println!("the node walk over {WALK_SESSIONS} sessions took {walk_ms} ms");
  assert!(walk_ms >= WALK_MIN_MS, "the node walk took {walk_ms} ms, under the {WALK_MIN_MS} ms the test needs");
  assert_segments_cover_ready(&restarted_lines);
  assert!(
    !restarted_lines.iter().any(|line| is_event(line, "task_recovery_node_failed")),
    "the restarted home walks every node without a failure: {restarted_lines:?}"
  );
  send_signal(&restarted, Signal::SIGTERM);
  let (status, elapsed) = wait_for_exit(&mut restarted, &restarted_receiver, &mut restarted_lines, BOOT_STOP_TIMEOUT);
  drain_logs(&restarted_receiver, &mut restarted_lines);
  assert_eq!(status.signal(), Some(Signal::SIGTERM as i32), "{status:?}");
  assert!(elapsed < BOOT_STOP_TIMEOUT, "the restarted server took {elapsed:?} to stop");
}

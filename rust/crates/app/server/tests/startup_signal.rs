use std::fmt::Write;
use std::fs::Permissions;
use std::io::{self, BufRead, BufReader, Write as _};
use std::net::{TcpListener, TcpStream};
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use charliebot_core::inherited_listener::USE_INHERITED_LISTENER_ENV;
use charliebot_core::{event_types, logline};
use charliebot_session_api::api::WEB_PROTOCOL;
use charliebot_shell_harness::{copy_file, write_executable};
use charliebot_store::Store;
use charliebot_store::layout::is_fact_checkpoint_file_name;
use charliebot_store::v1_session_conversion::V1_SESSION_CONVERSION_GUIDANCE;
use nix::sched::{CpuSet, sched_getaffinity, sched_setaffinity};
use nix::sys::signal::{self, Signal};
use nix::unistd::Pid;
use rusqlite::{Connection, OpenFlags};

const RECOVERY_GATE_ENV: &str = "CHARLIEBOT_TEST_TASK_RECOVERY_DELAY_MS";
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

/// `config_text` with its `claude-fable` option removed, so a default cron entry names a backend
/// the config lacks.
fn config_text_without_fable(port: u16) -> String {
  let fable = "    - id: claude-fable\n      label: Synthetic Fable\n      type: cc-claude\n      model: claude-fable-5-1\n";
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
  std::fs::write(home.join("credentials.yaml"), "")
    .expect("the synthetic credentials file is written");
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
    std::fs::write(&cli, "test fixture; this file is not run\n")
      .expect("the fake CLI file is written");
    let mut permissions =
      std::fs::metadata(&cli).expect("the fake CLI metadata is read").permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&cli, permissions).expect("the fake CLI is executable");
  }
  server
}

/// The CPUs a test server may run on.
#[derive(Clone, Copy)]
enum Cpus {
  All,
  /// The first CPU the test itself may run on. The walk then runs every batch on its own thread, so
  /// its length follows the fixture and not the host's core count.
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
  // SAFETY: the hook makes one system call and allocates nothing, so it is safe between fork and
  // exec.
  unsafe {
    command.pre_exec(move || sched_setaffinity(Pid::from_raw(0), &one).map_err(io::Error::from));
  }
}

/// The `PATH` the test server runs with: the system directories only, so no agent CLI is found.
const DEFAULT_PATH: &str = "/usr/bin:/bin";

/// The checkout this crate builds from.
fn real_repo_root() -> PathBuf {
  PathBuf::from(env!("CARGO_MANIFEST_DIR"))
    .join("../../../..")
    .canonicalize()
    .expect("the checkout root exists")
}

fn start_server(
  root: &Path,
  home: &Path,
  gate_recovery: bool,
  cpus: Cpus,
) -> (ServerChild, Receiver<io::Result<String>>) {
  let extra_env: &[(&'static str, &'static str)] =
    if gate_recovery { &[(RECOVERY_GATE_ENV, RECOVERY_GATE_MS)] } else { &[] };
  spawn_server(root, home, cpus, None, DEFAULT_PATH, &real_repo_root(), extra_env)
}

/// Starts the server with `listener` handed over on stdin, under `USE_INHERITED_LISTENER=1`.
fn start_server_on_handed_listener(
  root: &Path,
  home: &Path,
  listener: TcpListener,
) -> (ServerChild, Receiver<io::Result<String>>) {
  spawn_server(root, home, Cpus::All, Some(listener), DEFAULT_PATH, &real_repo_root(), &[])
}

fn spawn_server(
  root: &Path,
  home: &Path,
  cpus: Cpus,
  handed: Option<TcpListener>,
  path: &str,
  repo_root: &Path,
  extra_env: &[(&'static str, &'static str)],
) -> (ServerChild, Receiver<io::Result<String>>) {
  let mut command = Command::new(test_server_binary(root));
  command
    .current_dir(repo_root)
    .env_clear()
    .env("PATH", path)
    .env("HOME", root)
    .env("CHARLIEBOT_HOME", home)
    .env("CHARLIEBOT_REPO_ROOT", repo_root)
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
  for (key, value) in extra_env {
    command.env(key, value);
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
  wait_for_events(child, receiver, &[event], timeout)
}

/// Reads the server log until every named event has been logged, in whatever order they come, and
/// returns the lines read. Two events logged by tasks that race after the port opens need this,
/// since either may come first.
fn wait_for_events(
  child: &mut ServerChild,
  receiver: &Receiver<io::Result<String>>,
  events: &[&str],
  timeout: Duration,
) -> Vec<String> {
  let deadline = Instant::now() + timeout;
  let mut lines = Vec::new();
  let mut missing: Vec<&str> = events.to_vec();
  loop {
    let remaining = deadline.saturating_duration_since(Instant::now());
    assert!(!remaining.is_zero(), "the server did not log {missing:?}; output: {lines:?}");
    match receiver.recv_timeout(remaining) {
      Ok(Ok(line)) => {
        missing.retain(|event| !is_event(&line, event));
        lines.push(line);
        if missing.is_empty() {
          return lines;
        }
      }
      Ok(Err(error)) => panic!("reading the server log failed: {error}"),
      Err(RecvTimeoutError::Timeout) => {
        let status = child.0.try_wait().expect("the server child status can be read");
        panic!(
          "the server did not log {missing:?} within {timeout:?}; status: {status:?}; output: {lines:?}"
        );
      }
      Err(RecvTimeoutError::Disconnected) => {
        let status = child.0.try_wait().expect("the server child status can be read");
        panic!("the server log closed before {missing:?}; status: {status:?}; output: {lines:?}");
      }
    }
  }
}

fn send_signal(child: &ServerChild, signal_to_send: Signal) {
  signal::kill(Pid::from_raw(child.0.id() as i32), signal_to_send)
    .expect("the signal reaches the server process");
}

fn collect_available(receiver: &Receiver<io::Result<String>>, lines: &mut Vec<String>) {
  loop {
    match receiver.try_recv() {
      Ok(Ok(line)) => lines.push(line),
      Ok(Err(error)) => panic!("reading the server log failed: {error}"),
      Err(TryRecvError::Empty | TryRecvError::Disconnected) => return,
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
    assert!(
      Instant::now() < deadline,
      "the server did not exit within {timeout:?}; output: {lines:?}"
    );
    thread::sleep(Duration::from_millis(10));
  }
}

fn drain_logs(receiver: &Receiver<io::Result<String>>, lines: &mut Vec<String>) {
  loop {
    match receiver.recv_timeout(Duration::from_secs(2)) {
      Ok(Ok(line)) => lines.push(line),
      Ok(Err(error)) => panic!("reading the server log failed: {error}"),
      Err(RecvTimeoutError::Disconnected) => return,
      Err(RecvTimeoutError::Timeout) => {
        panic!("the server log reader did not close after process exit")
      }
    }
  }
}

#[cfg(debug_assertions)]
fn assert_boot_signal(signal_to_send: Signal) {
  let temporary = tempfile::tempdir().expect("the synthetic home tempdir is created");
  let home = prepare_home(temporary.path(), 0);
  let (mut server, receiver) = start_server(temporary.path(), &home, true, Cpus::All);
  let mut lines =
    wait_for_event(&mut server, &receiver, "task_tree_recovery_test_gate", Duration::from_secs(20));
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
  let shutdowns: Vec<&String> =
    lines.iter().filter(|line| is_event(line, "charliebot_shutdown")).collect();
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
  let (status, elapsed) =
    wait_for_exit(&mut restarted, &restarted_receiver, &mut restarted_lines, BOOT_STOP_TIMEOUT);
  drain_logs(&restarted_receiver, &mut restarted_lines);
  assert_eq!(status.signal(), Some(Signal::SIGTERM as i32), "{status:?}");
  assert!(elapsed < BOOT_STOP_TIMEOUT, "the restarted server took {elapsed:?} to stop");
}

// The delay gate `wait_test_recovery_gate` exists only in debug builds, so a release build has no
// gate to stop in.
#[cfg(debug_assertions)]
#[test]
#[ignore = "integration"]
fn sigterm_stops_task_recovery_during_boot() {
  assert_boot_signal(Signal::SIGTERM);
}

// The delay gate `wait_test_recovery_gate` exists only in debug builds, so a release build has no
// gate to stop in.
#[cfg(debug_assertions)]
#[test]
#[ignore = "integration"]
fn sigint_stops_task_recovery_during_boot() {
  assert_boot_signal(Signal::SIGINT);
}

/// A start into an empty home seeds each default task's host file.
#[test]
#[ignore = "integration"]
fn startup_seeds_the_missing_default_cron_files() {
  let temporary = tempfile::tempdir().expect("the synthetic home tempdir is created");
  let home = prepare_home(temporary.path(), 0);
  let (mut server, receiver) = start_server(temporary.path(), &home, false, Cpus::All);
  let mut lines = wait_for_event(&mut server, &receiver, "server_ready", Duration::from_secs(30));
  assert!(
    lines.iter().any(|line| {
      is_event(line, "cron_default_task_seeded")
        && field_of(line, "task").as_deref() == Some("memory-curator")
    }),
    "the start seeds the memory-curator host file: {lines:?}"
  );
  let curator = std::fs::read_to_string(home.join("config.d/cron.d/memory-curator.yaml"))
    .expect("the seeded host file is read");
  assert!(curator.contains("session_id:"), "the start binds the unbound built-in task: {curator}");

  send_signal(&server, Signal::SIGTERM);
  let (status, elapsed) = wait_for_exit(&mut server, &receiver, &mut lines, BOOT_STOP_TIMEOUT);
  drain_logs(&receiver, &mut lines);
  assert_eq!(status.signal(), Some(Signal::SIGTERM as i32), "{status:?}");
  assert!(elapsed < BOOT_STOP_TIMEOUT, "the server took {elapsed:?} to stop");

  let (mut restarted, restarted_receiver) = start_server(temporary.path(), &home, false, Cpus::All);
  // No request is sent: the index builds by itself at the scheduler's start stage, so its line can
  // land on either side of server_ready.
  let mut restarted_lines = wait_for_events(
    &mut restarted,
    &restarted_receiver,
    &["server_ready", "task_tree_index_rebuilt"],
    Duration::from_secs(30),
  );
  let builds =
    restarted_lines.iter().filter(|line| is_event(line, "task_tree_index_rebuilt")).count();
  assert_eq!(builds, 1, "startup builds the index once, beside the port open: {restarted_lines:?}");
  assert!(
    !restarted_lines.iter().any(|line| is_event(line, "cron_default_task_seeded")),
    "the restart finds all default files and seeds none: {restarted_lines:?}"
  );
  send_signal(&restarted, Signal::SIGTERM);
  let (status, elapsed) =
    wait_for_exit(&mut restarted, &restarted_receiver, &mut restarted_lines, BOOT_STOP_TIMEOUT);
  drain_logs(&restarted_receiver, &mut restarted_lines);
  assert_eq!(status.signal(), Some(Signal::SIGTERM as i32), "{status:?}");
  assert!(elapsed < BOOT_STOP_TIMEOUT, "the restarted server took {elapsed:?} to stop");
}

/// A fresh home whose config lacks the backend that the memory-curator default names starts: the
/// entry is skipped with one warning that names it and the backend, the defaults that need no
/// backend still seed, and the next boot starts too.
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
  assert!(
    !home.join("config.d/cron.d/memory-curator.yaml").exists(),
    "memory-curator is not seeded"
  );
  assert!(
    !home.join("config.d/cron.d/host-auth-login-check.yaml").exists(),
    "the login check needs a login the config lacks"
  );

  send_signal(&server, Signal::SIGTERM);
  let (status, elapsed) = wait_for_exit(&mut server, &receiver, &mut lines, BOOT_STOP_TIMEOUT);
  drain_logs(&receiver, &mut lines);
  assert_eq!(status.signal(), Some(Signal::SIGTERM as i32), "{status:?}");
  assert!(elapsed < BOOT_STOP_TIMEOUT, "the server took {elapsed:?} to stop");

  let (mut restarted, restarted_receiver) = start_server(temporary.path(), &home, false, Cpus::All);
  let mut restarted_lines =
    wait_for_event(&mut restarted, &restarted_receiver, "server_ready", Duration::from_secs(30));
  send_signal(&restarted, Signal::SIGTERM);
  let (status, elapsed) =
    wait_for_exit(&mut restarted, &restarted_receiver, &mut restarted_lines, BOOT_STOP_TIMEOUT);
  drain_logs(&restarted_receiver, &mut restarted_lines);
  assert_eq!(status.signal(), Some(Signal::SIGTERM as i32), "{status:?}");
  assert!(elapsed < BOOT_STOP_TIMEOUT, "the restarted server took {elapsed:?} to stop");
}

/// A port another listener holds: the bind fails before `server_ready` is logged, so the server
/// logs `bind_failed` as an error line that carries the address, logs no `server_ready`, and exits
/// with the config status.
#[test]
#[ignore = "integration"]
fn a_failed_bind_logs_an_error_line_and_exits_with_the_config_status() {
  let temporary = tempfile::tempdir().expect("the synthetic home tempdir is created");
  let occupied = TcpListener::bind("127.0.0.1:0").expect("a port to occupy");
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
  assert!(
    row.location.starts_with("server/main.rs:"),
    "the location names the call in main.rs: {line}"
  );
  assert!(
    field_of(line, "error").is_some_and(|error| error.contains(&format!("127.0.0.1:{port}"))),
    "the bind error names the address: {line}"
  );
  let (status, _) = wait_for_exit(&mut server, &receiver, &mut lines, BOOT_STOP_TIMEOUT);
  assert_eq!(status.code(), Some(1), "{status:?}");
}

/// The ready boot logs one `memory_accounting` reading after `server_ready`, carrying each field
/// the readback names.
#[test]
#[ignore = "integration"]
fn the_ready_boot_logs_one_memory_accounting_reading() {
  let temporary = tempfile::tempdir().expect("the synthetic home tempdir is created");
  let home = prepare_home(temporary.path(), 0);
  let (mut server, receiver) = start_server(temporary.path(), &home, false, Cpus::All);
  let mut lines =
    wait_for_event(&mut server, &receiver, "memory_accounting", Duration::from_secs(30));
  let ready = lines
    .iter()
    .position(|line| is_event(line, "server_ready"))
    .expect("the reading follows server_ready");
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
    fields.extend([
      "mi_current_commit_bytes",
      "mi_peak_commit_bytes",
      "mi_current_rss_bytes",
      "mi_peak_rss_bytes",
    ]);
  }
  for field in fields {
    assert!(
      field_of(reading, field).is_some_and(|value| value.parse::<u64>().is_ok()),
      "{field} is a number in the reading: {reading}"
    );
  }

  let reads = lines
    .iter()
    .find(|line| is_event(line, "read_accounting"))
    .expect("the read line is logged beside the memory reading");
  for field in ["own_read_bytes", "other_read_bytes"] {
    assert!(
      field_of(reads, field).is_some_and(|value| value.parse::<u64>().is_ok()),
      "{field} is a number in the read line: {reads}"
    );
  }

  send_signal(&server, Signal::SIGTERM);
  let (status, _) = wait_for_exit(&mut server, &receiver, &mut lines, BOOT_STOP_TIMEOUT);
  assert_eq!(status.signal(), Some(Signal::SIGTERM as i32), "{status:?}");
}

/// A listener the test binds and hands to the server on stdin: the server serves that socket and
/// logs `server_ready`. The configured port is the handed socket's own port, so a server that binds
/// it again fails with `bind_failed`.
#[test]
#[ignore = "integration"]
fn a_handed_listener_serves_the_configured_port_without_binding_it_again() {
  let temporary = tempfile::tempdir().expect("the synthetic home tempdir is created");
  let handed = TcpListener::bind("127.0.0.1:0").expect("a port to hand over");
  let port = handed.local_addr().expect("the handed address").port();
  let home = prepare_home(temporary.path(), port);

  let (mut server, receiver) = start_server_on_handed_listener(temporary.path(), &home, handed);
  wait_for_event(&mut server, &receiver, "server_ready", Duration::from_secs(30));
}

/// The idle-compaction startup segment's limit. The log counts whole milliseconds, so a start that
/// takes under one millisecond reads 0; the limit leaves room for a loaded host, and is far below
/// the 25-40 second boot the scan held.
const IDLE_COMPACTION_START_LIMIT_MS: u64 = 100;

/// The status line of the server's answer to a GET of `path` on `port`.
fn status_line_of(port: u16, path: &str) -> String {
  let mut stream =
    TcpStream::connect(("127.0.0.1", port)).expect("the server port accepts a connection");
  stream.set_read_timeout(Some(Duration::from_secs(90))).expect("the read timeout is set");
  stream
    .write_all(
      format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n").as_bytes(),
    )
    .expect("the request is sent");
  let mut line = String::new();
  BufReader::new(stream).read_line(&mut line).expect("the server answers the request");
  line.trim_end().to_string()
}

/// The status line of the server's answer to a GET of `/` on `port`.
fn first_status_line(port: u16) -> String {
  status_line_of(port, "/")
}

/// The idle-compaction startup service starts its scan in the background, so its start segment
/// stays short and the first request is answered at once after `server_ready`.
#[test]
#[ignore = "integration"]
fn the_idle_compaction_startup_does_not_delay_the_first_answered_request() {
  let temporary = tempfile::tempdir().expect("the synthetic home tempdir is created");
  let handed = TcpListener::bind("127.0.0.1:0").expect("a port to hand over");
  let port = handed.local_addr().expect("the handed address").port();
  let home = prepare_home(temporary.path(), port);

  let started = Instant::now();
  let (mut server, receiver) = start_server_on_handed_listener(temporary.path(), &home, handed);
  let mut lines = wait_for_event(&mut server, &receiver, "server_ready", Duration::from_secs(30));
  let status_line = first_status_line(port);
  println!(
    "the first request was answered {:?} after the server process started",
    started.elapsed()
  );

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
  assert!(
    service_ms < IDLE_COMPACTION_START_LIMIT_MS,
    "the service start waits for its scan: {segment}"
  );
  assert!(!lines.iter().any(|line| is_event(line, "idle_compaction_startup_failed")), "{lines:?}");

  send_signal(&server, Signal::SIGTERM);
  let (status, elapsed) = wait_for_exit(&mut server, &receiver, &mut lines, BOOT_STOP_TIMEOUT);
  drain_logs(&receiver, &mut lines);
  assert_eq!(status.signal(), Some(Signal::SIGTERM as i32), "{status:?}");
  assert!(elapsed < BOOT_STOP_TIMEOUT, "the server took {elapsed:?} to stop");
}

/// The debug-only hold every index build takes, so the test sees the port open while a build runs.
#[cfg(debug_assertions)]
const INDEX_BUILD_DELAY_ENV: &str = "CHARLIEBOT_TEST_TREE_INDEX_BUILD_DELAY_MS";
#[cfg(debug_assertions)]
const INDEX_BUILD_DELAY_MS: &str = "30000";

/// The index build starts at the scheduler's start stage on a thread of its own: on a restart the
/// port opens without waiting for it, and the first request joins that same build.
#[cfg(debug_assertions)]
#[test]
#[ignore = "integration"]
fn the_index_build_runs_beside_the_port_open_and_the_first_request_joins_it() {
  let temporary = tempfile::tempdir().expect("the synthetic home tempdir is created");
  let handed = TcpListener::bind("127.0.0.1:0").expect("a port to hand over");
  let port = handed.local_addr().expect("the handed address").port();
  let home = prepare_home(temporary.path(), port);
  write_sessions(&home, 1);

  // The first boot binds every built-in task, so the restart's reconcile lists no old sessions.
  let (mut server, receiver) = spawn_server(
    temporary.path(),
    &home,
    Cpus::All,
    Some(handed),
    DEFAULT_PATH,
    &real_repo_root(),
    &[],
  );
  let mut lines = wait_for_event(&mut server, &receiver, "server_ready", Duration::from_secs(60));
  send_signal(&server, Signal::SIGTERM);
  let (status, _) = wait_for_exit(&mut server, &receiver, &mut lines, BOOT_STOP_TIMEOUT);
  assert_eq!(status.signal(), Some(Signal::SIGTERM as i32), "{status:?}");

  let started = Instant::now();
  let (mut server, receiver) = spawn_server(
    temporary.path(),
    &home,
    Cpus::All,
    None,
    DEFAULT_PATH,
    &real_repo_root(),
    &[(INDEX_BUILD_DELAY_ENV, INDEX_BUILD_DELAY_MS)],
  );
  let ready_lines = wait_for_event(&mut server, &receiver, "server_ready", Duration::from_secs(30));
  assert!(
    started.elapsed() < Duration::from_secs(25),
    "the port waited for the {INDEX_BUILD_DELAY_MS} ms build: {ready_lines:?}"
  );
  assert!(
    !ready_lines.iter().any(|line| is_event(line, "task_tree_index_rebuilt")),
    "the build still ran when the port opened: {ready_lines:?}"
  );

  let requested = Instant::now();
  let status_line = status_line_of(port, "/api/sessions/tree");
  let waited = requested.elapsed();
  assert!(
    status_line.starts_with("HTTP/1.1 200"),
    "the first task-tree request is answered: {status_line:?}"
  );
  assert!(
    waited > Duration::from_secs(5),
    "the request answered without waiting for the held build: {waited:?}"
  );

  let mut lines =
    wait_for_event(&mut server, &receiver, "task_tree_index_rebuilt", Duration::from_secs(30));
  let builds: Vec<&String> =
    lines.iter().filter(|line| is_event(line, "task_tree_index_rebuilt")).collect();
  assert_eq!(builds.len(), 1, "the request joined the startup build: {builds:?}");
  let waiters = field_of(builds[0], "waiters").and_then(|value| value.parse::<u64>().ok());
  assert!(
    waiters.is_some_and(|waiters| waiters >= 1),
    "a caller waited on the startup build: {}",
    builds[0]
  );

  send_signal(&server, Signal::SIGTERM);
  let (status, elapsed) = wait_for_exit(&mut server, &receiver, &mut lines, BOOT_STOP_TIMEOUT);
  drain_logs(&receiver, &mut lines);
  assert_eq!(status.signal(), Some(Signal::SIGTERM as i32), "{status:?}");
  assert!(elapsed < BOOT_STOP_TIMEOUT, "the server took {elapsed:?} to stop");
}

/// Task-tree nodes the boot pass walks, and the chat events each node carries. The stop has to land
/// inside two stretches of work: the move repair, whose fact scans grow with the events, and the node
/// walk after it, which grows with the nodes. Each node's events are inert: the store names their type
/// and every fold ignores it, which lengthens the scan without a directory per node. A type the store
/// does not name logs a `store_fold_unnamed_type` error line from each fold for each event, millions
/// of lines whose writing, not the scan, would set the boot's length. A release build scans an event
/// about six times faster than a debug build, so its nodes carry five times the events.
const WALK_SESSIONS: usize = 2_000;
const WALK_EVENTS: usize = if cfg!(debug_assertions) { 480 } else { 2_400 };

/// Writes task-tree nodes: a profiled session whose chat events open with a creation boundary.
fn write_sessions(home: &Path, count: usize) {
  let sessions = home.join("sessions");
  for index in 0..count {
    let id = format!("synthetic-session-{index:05}");
    let data = sessions.join(&id).join("data");
    std::fs::create_dir_all(&data).expect("the synthetic session data directory is created");
    let metadata = serde_json::json!({"id": id, "name": id, "profile": "manager"});
    std::fs::write(sessions.join(&id).join("metadata.json"), metadata.to_string())
      .expect("the synthetic session metadata is written");
    let mut events =
      format!("{}\n", serde_json::json!({"id": format!("{id}-created"), "type": "task_created"}));
    for event in 0..WALK_EVENTS {
      let inert = serde_json::json!({"id": format!("{id}-event-{event:05}"), "type": event_types::RATE_LIMIT_EVENT});
      writeln!(events, "{inert}").expect("the synthetic chat events are formatted");
    }
    std::fs::write(data.join("chat_events.jsonl"), events)
      .expect("the synthetic chat events are written");
  }
}

#[test]
#[ignore = "integration"]
fn a_home_with_a_v1_session_starts_and_logs_its_count_and_the_conversion_guidance() {
  let temporary = tempfile::tempdir().expect("the synthetic home tempdir is created");
  let home = prepare_home(temporary.path(), 0);
  write_sessions(&home, 1);
  let legacy = home.join("sessions/legacy");
  std::fs::create_dir_all(&legacy).expect("the v1 session directory is created");
  std::fs::write(legacy.join("metadata.json"), r#"{"id":"legacy","name":"legacy"}"#)
    .expect("the v1 metadata is written");

  let (mut server, receiver) = start_server(temporary.path(), &home, false, Cpus::All);
  let mut lines = wait_for_events(
    &mut server,
    &receiver,
    &["server_ready", "v1_sessions_found"],
    Duration::from_secs(60),
  );
  let error =
    lines.iter().find(|line| is_event(line, "v1_sessions_found")).expect("the error line");
  assert!(error.contains("holds 1 v1 session"), "{error}");
  assert!(error.contains(V1_SESSION_CONVERSION_GUIDANCE), "{error}");

  send_signal(&server, Signal::SIGTERM);
  wait_for_exit(&mut server, &receiver, &mut lines, BOOT_STOP_TIMEOUT);
}

/// The `startup_segment` lines of one start, as (segment, elapsed_ms), must sum to its
/// `ready_in_ms` and name the task-tree walk, because the startup rewrite ranks its work by these
/// segments.
fn assert_segments_cover_ready(lines: &[String]) {
  let ready_line =
    lines.iter().find(|line| is_event(line, "server_ready")).expect("the start logs server_ready");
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

/// The sessions of `home` that hold a fact checkpoint, which each full fact scan leaves behind.
fn scanned_sessions(home: &Path) -> usize {
  std::fs::read_dir(home.join("sessions"))
    .expect("the sessions directory is listed")
    .filter(|session| {
      let session = session.as_ref().expect("the session entry is read");
      std::fs::read_dir(session.path().join("data"))
        .expect("the session data directory is listed")
        .any(|file| {
          let name = file.expect("the data entry is read").file_name();
          name.to_str().is_some_and(is_fact_checkpoint_file_name)
        })
    })
    .count()
}

/// Sends SIGTERM to a starting server and returns its whole log, once it exited by that signal with
/// one boot-stop line and before its walk or its start ended.
fn stop_the_boot(
  server: &mut ServerChild,
  receiver: &Receiver<io::Result<String>>,
  mut lines: Vec<String>,
) -> Vec<String> {
  send_signal(server, Signal::SIGTERM);
  let (status, elapsed) = wait_for_exit(server, receiver, &mut lines, BOOT_STOP_TIMEOUT);
  drain_logs(receiver, &mut lines);
  println!("SIGTERM during the boot exited in {:.3}s", elapsed.as_secs_f64());
  assert!(elapsed < BOOT_STOP_TIMEOUT, "the process took {elapsed:?} to stop");
  assert_eq!(status.signal(), Some(Signal::SIGTERM as i32), "{status:?}");
  for event in ["task_tree_recovery_phases", "task_tree_recovery_done", "server_ready"] {
    assert!(
      !lines.iter().any(|line| is_event(line, event)),
      "{event} came before the stop: {lines:?}"
    );
  }
  let shutdowns: Vec<&String> =
    lines.iter().filter(|line| is_event(line, "charliebot_shutdown")).collect();
  assert_eq!(shutdowns.len(), 1, "the boot stop logs one shutdown line: {lines:?}");
  assert_eq!(
    field_of(shutdowns[0], "boot").as_deref(),
    Some("true"),
    "the shutdown line marks a boot stop: {shutdowns:?}"
  );
  lines
}

/// SIGTERM during the move repair and, on the next start, during the node walk after it. Neither boot
/// sets the delay gate, so each stretch's own stop checks end it. The boots run on one CPU, where the
/// length of each stretch follows the fixture; on many cores its parallel reads end it in a fraction
/// of that. The repair's cut shows in the sessions it left unscanned, the walk's in the phase line it
/// never logged.
#[test]
#[ignore = "integration"]
fn sigterm_stops_the_node_walk_without_the_delay_gate() {
  let temporary = tempfile::tempdir().expect("the synthetic home tempdir is created");
  let home = prepare_home(temporary.path(), 0);
  write_sessions(&home, WALK_SESSIONS);

  let (mut server, receiver) = start_server(temporary.path(), &home, false, Cpus::One);
  let deadline = Instant::now() + Duration::from_secs(20);
  while scanned_sessions(&home) == 0 {
    assert!(Instant::now() < deadline, "the move repair scanned no session");
    thread::sleep(Duration::from_millis(5));
  }
  let lines = stop_the_boot(&mut server, &receiver, Vec::new());
  let scanned = scanned_sessions(&home);
  println!("the stop came with {scanned} of {WALK_SESSIONS} sessions scanned by the move repair");
  assert!(scanned < WALK_SESSIONS, "the move repair scanned every session before it stopped");
  assert!(
    !lines.iter().any(|line| is_event(line, "task_tree_recovery_walk_started")),
    "the stopped repair went on to the walk: {lines:?}"
  );

  let (mut server, receiver) = start_server(temporary.path(), &home, false, Cpus::One);
  let lines = wait_for_event(
    &mut server,
    &receiver,
    "task_tree_recovery_walk_started",
    Duration::from_secs(60),
  );
  stop_the_boot(&mut server, &receiver, lines);

  let (mut restarted, restarted_receiver) = start_server(temporary.path(), &home, false, Cpus::One);
  // The launches of the pass run after the port opens, so the done line may come after
  // server_ready.
  let mut restarted_lines = wait_for_events(
    &mut restarted,
    &restarted_receiver,
    &["server_ready", "task_tree_recovery_done"],
    Duration::from_secs(60),
  );
  assert_segments_cover_ready(&restarted_lines);
  assert!(
    !restarted_lines.iter().any(|line| is_event(line, "task_recovery_node_failed")),
    "the restarted home walks every node without a failure: {restarted_lines:?}"
  );
  send_signal(&restarted, Signal::SIGTERM);
  let (status, elapsed) =
    wait_for_exit(&mut restarted, &restarted_receiver, &mut restarted_lines, BOOT_STOP_TIMEOUT);
  drain_logs(&restarted_receiver, &mut restarted_lines);
  assert_eq!(status.signal(), Some(Signal::SIGTERM as i32), "{status:?}");
  assert!(elapsed < BOOT_STOP_TIMEOUT, "the restarted server took {elapsed:?} to stop");
}

/// The bound a stop meets, from the SIGTERM to the process exit.
const STOP_BOUND: Duration = Duration::from_secs(10);
/// How long the test waits for a stop before it counts the stop as hung.
const STOP_WAIT: Duration = Duration::from_secs(60);
/// The session event streams the stop reproduction holds open.
const OPEN_STREAMS: usize = 4;
/// The access key of the stop reproduction's credentials file.
const STOP_ACCESS_KEY: &str = "synthetic-key";
/// The remote runner's sweep in the stop reproduction: a sweep that is still running when the stop
/// begins.
const SLOW_SWEEP_BODY: &str = "#!/bin/sh\nsleep 120\n";
/// The stop's log events that the reproduction prints, in the order they are logged.
const STOP_EVENTS: [&str; 8] = [
  "server_stop_started",
  "ext_usage_poller_stopped",
  "host_auth_poller_stopped",
  "scheduled_handler_runs_aborted",
  "scheduler_stopped",
  "stop_step_slow",
  "service_stop_timed_out",
  "charliebot_shutdown",
];

/// A repository root for the test server: the checkout's entries, except that the remote runner is
/// a stub whose sweep runs `sweep_body`.
fn stub_repo_root(root: &Path, sweep_body: &str) -> PathBuf {
  let checkout = real_repo_root();
  let repo = root.join("repo");
  link_entries(&checkout, &repo, "dev");
  let dev = repo.join("dev");
  link_entries(&checkout.join("dev"), &dev, "remote-run");
  let runner = dev.join("remote-run");
  std::fs::create_dir_all(&runner).expect("the stub remote runner directory is created");
  write_executable(&runner.join("run.sh"), sweep_body);
  repo
}

/// Links every entry of `from` into `to`, except the entry named `skip`.
fn link_entries(from: &Path, to: &Path, skip: &str) {
  std::fs::create_dir_all(to).expect("the stub directory is created");
  for entry in std::fs::read_dir(from).expect("the checkout directory is read") {
    let entry = entry.expect("the checkout entry is read");
    if entry.file_name().to_str() != Some(skip) {
      std::os::unix::fs::symlink(entry.path(), to.join(entry.file_name()))
        .expect("the checkout entry is linked");
    }
  }
}

/// Opens a session's event stream on `port` through the WebSocket upgrade and holds it open: the
/// caller reads no frame.
fn open_session_stream(port: u16, session_id: &str) -> TcpStream {
  let mut stream =
    TcpStream::connect(("127.0.0.1", port)).expect("the server port accepts a connection");
  stream.set_read_timeout(Some(Duration::from_secs(30))).expect("the read timeout is set");
  let request = format!(
    "GET /ws/sessions/{session_id}?cursor=0&protocol={WEB_PROTOCOL}&token={STOP_ACCESS_KEY} HTTP/1.1\r\n\
     Host: 127.0.0.1\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\
     Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
  );
  stream.write_all(request.as_bytes()).expect("the upgrade request is sent");
  let mut reader = BufReader::new(stream);
  let mut status = String::new();
  reader.read_line(&mut status).expect("the upgrade answer is read");
  assert!(status.starts_with("HTTP/1.1 101"), "the stream upgrades: {status}");
  loop {
    let mut header = String::new();
    reader.read_line(&mut header).expect("the upgrade headers are read");
    if header == "\r\n" {
      break;
    }
  }
  reader.into_inner()
}

/// Starts a POST to `path` whose body is still arriving: the server keeps the request in flight,
/// and the caller holds the connection until the test ends.
fn hold_unfinished_post(port: u16, path: &str) -> TcpStream {
  let mut stream =
    TcpStream::connect(("127.0.0.1", port)).expect("the server port accepts a connection");
  let head = format!(
    "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {STOP_ACCESS_KEY}\r\n\
     Content-Type: application/json\r\nContent-Length: 100\r\n\r\n{{\"partial\":"
  );
  stream.write_all(head.as_bytes()).expect("the unfinished request is sent");
  stream
}

/// SIGTERM while a live run, a scheduled sweep, open event streams and an unfinished request are
/// all in flight. The stop must end within `STOP_BOUND`, the live run's agent must outlive it, and
/// the next server on the same home must resume that run and stop within `STOP_BOUND` as well.
#[test]
#[ignore = "integration"]
fn sigterm_with_a_live_run_and_a_running_sweep_stops_within_the_bound() {
  let temporary = tempfile::tempdir().expect("the synthetic home tempdir is created");
  let bin = temporary.path().join("bin");
  std::fs::create_dir_all(&bin).expect("the stub bin directory is created");
  write_executable(&bin.join("claude"), "#!/bin/sh\nsleep 120\n");
  std::fs::create_dir_all(temporary.path().join("workspace"))
    .expect("the run workspace under HOME is created");
  let repo = stub_repo_root(temporary.path(), SLOW_SWEEP_BODY);
  let listener = TcpListener::bind("127.0.0.1:0").expect("a port for the server");
  let port = listener.local_addr().expect("the server address").port();
  let home = prepare_home(temporary.path(), port);
  std::fs::write(
    home.join("credentials.yaml"),
    format!("charliebot:\n  access_key: {STOP_ACCESS_KEY}\n"),
  )
  .expect("the access key is written");
  write_sessions(&home, 1);
  let cron_dir = home.join("config.d/cron.d");
  std::fs::create_dir_all(&cron_dir).expect("the cron directory is created");
  // The prompt lives in the synthetic home, outside the symlinked checkout, so the stop probe
  // is not tied to the PR checkout's freshness against origin/main.
  let stop_prompt = home.join("stop-probe.md");
  std::fs::write(&stop_prompt, "Run the stop probe.\n").expect("the live-run prompt is written");
  std::fs::write(
    cron_dir.join("stop-probe.yaml"),
    format!("cron: \"* * * * *\"\nprompt_file: \"{}\"\nmode: worker\n", stop_prompt.display()),
  )
  .expect("the live-run task is written");
  std::fs::write(
    cron_dir.join("remote-tree-sweep.yaml"),
    "cron: \"* * * * *\"\nhandler: remote_tree_sweep\n",
  )
  .expect("the sweep task is written");
  let path = format!("{}:{DEFAULT_PATH}", bin.display());

  let (mut server, receiver) =
    spawn_server(temporary.path(), &home, Cpus::All, Some(listener), &path, &repo, &[]);
  let mut lines = wait_for_event(&mut server, &receiver, "server_ready", Duration::from_secs(60));
  lines.extend(wait_for_event(
    &mut server,
    &receiver,
    "master_cc_spawned",
    Duration::from_secs(90),
  ));
  // The sweep starts in the same tick as the live run; a second lets its runner process start.
  thread::sleep(Duration::from_secs(1));
  let streams: Vec<TcpStream> =
    (0..OPEN_STREAMS).map(|_| open_session_stream(port, "synthetic-session-00000")).collect();
  let unfinished = hold_unfinished_post(port, "/api/cron/tasks/stop-probe/run");
  send_signal(&server, Signal::SIGTERM);
  let stop_started = Instant::now();
  let (status, elapsed) = wait_for_exit(&mut server, &receiver, &mut lines, STOP_WAIT);
  drain_logs(&receiver, &mut lines);
  drop((streams, unfinished));
  println!(
    "STOP_REPRO SIGTERM with a live run, a sweep, {OPEN_STREAMS} streams and an unfinished POST exited in {:.3}s",
    elapsed.as_secs_f64()
  );
  for line in lines.iter().filter(|line| STOP_EVENTS.iter().any(|event| line.contains(event))) {
    println!("STOP_LOG {line}");
  }
  assert!(
    elapsed < STOP_BOUND,
    "the stop took {elapsed:?} (started {stop_started:?}): {status:?}; output: {lines:?}"
  );
  assert!(
    lines.iter().any(|line| line.contains("server_stop_started")),
    "the stop logs its start: {lines:?}"
  );
  // The live run's agent process outlives the server, so the next server reattaches it.
  let run = Pid::from_raw(spawned_pid(&lines));
  assert!(signal::kill(run, None).is_ok(), "the live run's process {run} is alive after the stop");

  let (mut next, next_receiver) =
    spawn_server(temporary.path(), &home, Cpus::All, None, &path, &repo, &[]);
  let mut next_lines =
    wait_for_event(&mut next, &next_receiver, "task_recovery_resume", Duration::from_secs(90));
  // The next server's own cron firing may spawn an agent of its own; the test ends each one it
  // logged.
  for pid in spawned_pids(&next_lines) {
    signal::kill(Pid::from_raw(pid), Signal::SIGKILL)
      .expect("the test ends the agent the next server spawned");
  }
  signal::kill(run, Signal::SIGKILL).expect("the test ends its live run");
  send_signal(&next, Signal::SIGTERM);
  let next_stop_started = Instant::now();
  let (next_status, next_elapsed) =
    wait_for_exit(&mut next, &next_receiver, &mut next_lines, STOP_WAIT);
  drain_logs(&next_receiver, &mut next_lines);
  println!(
    "STOP_REPRO the next start resumed the live run; its SIGTERM stop exited in {:.3}s",
    next_elapsed.as_secs_f64()
  );
  assert!(
    next_elapsed < STOP_BOUND,
    "the next server's stop took {next_elapsed:?} (started {next_stop_started:?}): {next_status:?}; output: {next_lines:?}"
  );
}

/// The process ids of the agent processes that `master_cc_spawned` logged, in log order.
fn spawned_pids(lines: &[String]) -> Vec<i32> {
  lines
    .iter()
    .filter(|line| line.contains("master_cc_spawned"))
    .map(|line| {
      let digits = line.split("pid=").nth(1).expect("the spawn line names the pid");
      digits
        .split(|character: char| !character.is_ascii_digit())
        .next()
        .expect("the pid has digits")
        .parse::<i32>()
        .expect("the pid is a number")
    })
    .collect()
}

/// The process id of the agent process that `master_cc_spawned` logged first.
fn spawned_pid(lines: &[String]) -> i32 {
  *spawned_pids(lines).first().expect("the live run spawned")
}

/// Whether `name` is the set-aside state database file: `state.sqlite3.` and a UTC stamp.
fn is_set_aside_state_db(name: &str) -> bool {
  let Some(stamp) = name.strip_prefix("state.sqlite3.") else { return false };
  stamp.len() == 16
    && stamp.ends_with('Z')
    && stamp.as_bytes()[..15].iter().all(|byte| byte.is_ascii_digit() || *byte == b'T')
}

#[test]
#[ignore = "integration"]
fn state_faults_leave_http_available_and_trigger_one_report_attempt() {
  for directory in [false, true] {
    let root = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let home = prepare_home(root.path(), port);
    let db = home.join("state.sqlite3");
    if directory {
      std::fs::create_dir(&db).unwrap();
      std::fs::set_permissions(&db, Permissions::from_mode(0o555)).unwrap();
    } else {
      std::fs::write(&db, b"garbage").unwrap();
    }
    let (mut server, rx) = start_server_on_handed_listener(root.path(), &home, listener);
    // A directory where the database belongs fails the open and takes the fault report; the file's
    // bytes are damage the start sets aside and rebuilds, and that rebuild reports on its own channel.
    let events: &[&str] = if directory {
      &["server_ready", "state_sync_failed", "state_sync_report_failed"]
    } else {
      &["server_ready", "state_sync_complete", "state_db_rebuild_report_failed"]
    };
    let mut lines = wait_for_events(&mut server, &rx, events, Duration::from_secs(30));
    assert!(first_status_line(port).starts_with("HTTP/1.1 "));
    send_signal(&server, Signal::SIGTERM);
    wait_for_exit(&mut server, &rx, &mut lines, BOOT_STOP_TIMEOUT);
    drain_logs(&rx, &mut lines);
    let reports = |event: &str| lines.iter().filter(|line| is_event(line, event)).count();
    if directory {
      assert_eq!(reports("state_sync_report_failed"), 1);
    } else {
      assert_eq!(reports("state_db_rebuild_report_failed"), 1);
      assert_eq!(reports("state_sync_report_failed"), 0);
    }
    if directory {
      assert!(db.is_dir());
    } else {
      // The damaged file moved aside whole; the database at its name is the rebuild's.
      let aside = std::fs::read_dir(&home)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .find(|name| is_set_aside_state_db(name))
        .expect("the damaged database was set aside");
      assert_eq!(std::fs::read(home.join(aside)).unwrap(), b"garbage");
      let rebuilt = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("the rebuilt state database opens");
      let check: String =
        rebuilt.query_row("PRAGMA quick_check", [], |row| row.get(0)).expect("quick_check answers");
      assert_eq!(check, "ok", "the rebuilt state database is intact");
    }
  }
}

fn check_import(home: &Path) {
  let hooks = charliebot_wiring::hooks().unwrap();
  let config = hooks.load_config(home).unwrap();
  let store = Store::new(config, hooks.metadata_slots(), hooks.store_hooks()).unwrap();
  let started = Instant::now();
  assert!(store.check_state().unwrap());
  println!("check {:?}", started.elapsed());
}

#[test]
#[ignore = "integration"]
fn state_import_recovers_from_ten_kills() {
  let root = tempfile::tempdir().unwrap();
  let home = prepare_home(root.path(), 0);
  write_sessions(&home, 2048);
  for _ in 0..10 {
    let (mut server, rx) = start_server(root.path(), &home, false, Cpus::All);
    wait_for_event(&mut server, &rx, "server_ready", Duration::from_secs(30));
    let deadline = Instant::now() + Duration::from_secs(10);
    while !home.join("state.sqlite3-wal").exists() {
      assert!(Instant::now() < deadline);
      thread::sleep(Duration::from_millis(1));
    }
    let nanos = SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
    thread::sleep(Duration::from_millis(nanos.subsec_nanos() as u64 % 25));
    send_signal(&server, Signal::SIGKILL);
    assert_eq!(server.0.wait().unwrap().signal(), Some(Signal::SIGKILL as i32));
  }
  let (mut server, rx) = start_server(root.path(), &home, false, Cpus::All);
  let mut lines = wait_for_event(&mut server, &rx, "state_sync_complete", Duration::from_secs(90));
  send_signal(&server, Signal::SIGTERM);
  wait_for_exit(&mut server, &rx, &mut lines, BOOT_STOP_TIMEOUT);
  check_import(&home);
}

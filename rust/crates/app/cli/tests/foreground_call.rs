//! The foreground call entry on a real host: a call cgroup under a real session cgroup, or under the user's cgroup base
//! when the launch names none, a real guard unit started by `systemd-run --user`, and the 895 s deadline injected as
//! 15 s. Each test that runs a real guard needs `systemd --user` and cgroup v2, so they are ignored by default. The
//! guard-start report test needs neither: its guard fails to start under any environment. Run the ignored tests on such
//! a host from a user scope, as a round runs:
//! `systemd-run --user --scope -- cargo test -p charliebot-cli --test foreground_call -- --ignored`.
//! A process outside the user manager's cgroup tree, such as an ssh session scope under
//! `user-<uid>.slice`, gets no write to the common ancestor that the entry moves its child through.
//!
//! The entry runs under the agent's environment. The session bus is disabled, and the runtime directory holds the user
//! bus socket but no route to the manager's private socket, so the disabled address reaches the manager nowhere. Only
//! the default bus address reaches it, which is the route the entry takes for its guard. The test process runs in the
//! user manager's cgroup tree, as the server does (`systemd-run --user --scope` puts it there), because the entry moves
//! its child between cgroups under that tree.

use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use charliebot_agents::foreground::call::call_id_from_cgroup;
use charliebot_agents::foreground::{SESSION_CGROUP_ENV, deadline_error_text, encode_hex};
use charliebot_agents::transport::cgroup::{SessionCgroupConfig, ensure_session_cgroup};
use charliebot_core::cgroup::system_cgroup_base_dir;
use nix::sys::signal::Signal;
use nix::unistd::Pid;
use serde_json::Value;
use tempfile::TempDir;

const DEADLINE_SECS: &str = "15";
const STOP_SECS: &str = "5";

/// A session cgroup for one test, created under the host's agents slice and removed on drop.
struct TestSession {
  dir: PathBuf,
  /// A process that stays in the session cgroup, as an agent does in production. A server's startup sweep removes every
  /// empty session cgroup, and between two calls the test has no other process there.
  holder: Child,
  /// The runtime directory the entry runs with, as an agent's `XDG_RUNTIME_DIR`.
  runtime: PathBuf,
  /// Scratch files the test writes. A cgroup directory holds no regular files.
  scratch: TempDir,
}

/// The runtime directory of an agent under `scratch`: a link to this uid's user bus socket, and no other socket.
fn agent_runtime_dir(scratch: &Path) -> PathBuf {
  let runtime = scratch.join("runtime");
  fs::create_dir(&runtime).unwrap();
  let bus = PathBuf::from(format!("/run/user/{}/bus", nix::unistd::getuid()));
  std::os::unix::fs::symlink(bus, runtime.join("bus")).unwrap();
  runtime
}

/// Create the session cgroup and move `holder` into it. A sweep can remove the cgroup before the move, so a failed
/// attempt creates it again.
fn occupy_session_cgroup(config: &SessionCgroupConfig, session_id: &str, holder: u32) -> PathBuf {
  let until = Instant::now() + Duration::from_secs(10);
  loop {
    let attempt = ensure_session_cgroup(config, session_id)
      .and_then(|dir| fs::write(dir.join("cgroup.procs"), holder.to_string()).map(|()| dir));
    match attempt {
      Ok(dir) => return dir,
      Err(error) if Instant::now() >= until => {
        panic!("the agents slice holds a test session cgroup: {error}")
      }
      Err(_) => thread::sleep(Duration::from_millis(1)),
    }
  }
}

impl TestSession {
  fn new(name: &str) -> Self {
    // A session cgroup is named by the first eight characters of its session id, so the tag that opens the id must differ
    // between the tests of this process.
    let tag = name
      .bytes()
      .fold(std::process::id(), |acc, byte| acc.wrapping_mul(31).wrapping_add(u32::from(byte)));
    let session_id = format!("{tag:08x}-fgtest-{name}");
    let config = SessionCgroupConfig {
      base_dir: system_cgroup_base_dir(),
      memory_max_mb: 80,
      swap_max_mb: 0,
      tasks_max: 64,
      enable_cpu_weight: false,
      enable_io_weight: false,
    };
    // `cat` ends when its stdin closes, so it does not outlive a test process that dies before the drop.
    let holder =
      Command::new("cat").stdin(Stdio::piped()).stdout(Stdio::null()).spawn().expect("cat starts");
    let dir = occupy_session_cgroup(&config, &session_id, holder.id());
    let scratch = tempfile::tempdir().unwrap();
    let runtime = agent_runtime_dir(scratch.path());
    Self { dir, holder, runtime, scratch }
  }

  /// The call directories the entry created and has not removed yet.
  fn call_dirs(&self) -> Vec<PathBuf> {
    self.try_call_dirs().unwrap()
  }

  fn try_call_dirs(&self) -> io::Result<Vec<PathBuf>> {
    let mut calls = Vec::new();
    for entry in fs::read_dir(&self.dir)? {
      let entry = entry?;
      if entry.file_name().to_string_lossy().starts_with("call-") {
        calls.push(entry.path());
      }
    }
    Ok(calls)
  }
}

impl Drop for TestSession {
  fn drop(&mut self) {
    // Kill the holder and what a failed test left behind, wait for it to leave, then remove the call and session
    // directories. No step here may panic: a second panic while a test unwinds aborts the test process.
    for call in self.try_call_dirs().unwrap_or_default() {
      let _ = fs::write(call.join("cgroup.kill"), "1");
    }
    let _ = fs::write(self.dir.join("cgroup.kill"), "1");
    let _ = self.holder.kill();
    let _ = self.holder.wait();
    let until = Instant::now() + Duration::from_secs(10);
    while Instant::now() < until && !self.dir_is_empty() {
      thread::sleep(Duration::from_millis(100));
    }
    for call in self.try_call_dirs().unwrap_or_default() {
      let _ = fs::remove_dir(&call);
    }
    let _ = fs::remove_dir(&self.dir);
  }
}

impl TestSession {
  fn dir_is_empty(&self) -> bool {
    let procs = fs::read_to_string(self.dir.join("cgroup.procs")).unwrap_or_default();
    self
      .try_call_dirs()
      .unwrap_or_default()
      .iter()
      .all(|call| fs::read_to_string(call.join("cgroup.procs")).unwrap_or_default().is_empty())
      && procs.is_empty()
  }
}

/// Run `command` through the call entry with the injected 15 s deadline, under `session`.
fn run_call(session: &TestSession, command: &str) -> Output {
  Command::new(env!("CARGO_BIN_EXE_charliebot"))
    .args([
      "foreground-call",
      "--cmd-hex",
      &encode_hex(command),
      "--deadline-secs",
      DEADLINE_SECS,
      "--stop-secs",
      STOP_SECS,
    ])
    .env(SESSION_CGROUP_ENV, &session.dir)
    .env("DBUS_SESSION_BUS_ADDRESS", "disabled:")
    .env("XDG_RUNTIME_DIR", &session.runtime)
    .output()
    .expect("the charliebot binary runs")
}

/// `run_call` under a profile home and extra environment, so a test controls the mask's sources.
fn run_call_home(
  session: &TestSession,
  command: &str,
  home: &Path,
  envs: &[(&str, &str)],
) -> Output {
  let mut call = Command::new(env!("CARGO_BIN_EXE_charliebot"));
  call
    .args([
      "foreground-call",
      "--cmd-hex",
      &encode_hex(command),
      "--deadline-secs",
      DEADLINE_SECS,
      "--stop-secs",
      STOP_SECS,
    ])
    .env(SESSION_CGROUP_ENV, &session.dir)
    .env("DBUS_SESSION_BUS_ADDRESS", "disabled:")
    .env("XDG_RUNTIME_DIR", &session.runtime)
    .env("CHARLIEBOT_HOME", home);
  for (name, value) in envs {
    call.env(name, value);
  }
  call.output().expect("the charliebot binary runs")
}

fn stdout(output: &Output) -> String {
  String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
  String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Poll `condition` every 100 ms until it holds or `limit` passes.
fn wait_until(condition: impl Fn() -> bool, limit: Duration) {
  let until = Instant::now() + limit;
  while Instant::now() < until && !condition() {
    thread::sleep(Duration::from_millis(100));
  }
}

/// Whether `dir`'s cgroup.procs lists a process.
fn cgroup_populated(dir: &Path) -> bool {
  fs::read_to_string(dir.join("cgroup.procs")).is_ok_and(|procs| !procs.trim().is_empty())
}

/// Whether the guard unit `unit` still runs, asked the way the call entry asks the user manager through `runtime`.
fn guard_unit_active(unit: &str, runtime: &Path) -> bool {
  Command::new("systemctl")
    .args(["--user", "is-active", "--quiet", unit])
    .env_remove("DBUS_SESSION_BUS_ADDRESS")
    .env("XDG_RUNTIME_DIR", runtime)
    .status()
    .is_ok_and(|status| status.success())
}

/// The deadline error text, with the injected limit.
fn deadline_text() -> String {
  deadline_error_text(DEADLINE_SECS.parse().unwrap())
}

#[test]
#[ignore = "integration"]
fn a_command_past_the_deadline_returns_its_partial_output_and_the_error_text() {
  let session = TestSession::new("partial");
  let started = Instant::now();
  let output = run_call(&session, "echo BEFORE; sleep 25; echo AFTER");
  let elapsed = started.elapsed();
  assert_eq!(output.status.code(), Some(143), "stderr: {}", stderr(&output));
  assert_eq!(stdout(&output), "BEFORE\n");
  assert!(!stdout(&output).contains("AFTER"));
  assert_eq!(stderr(&output).trim_end(), deadline_text());
  assert!(
    elapsed >= Duration::from_secs(14) && elapsed < Duration::from_secs(20),
    "elapsed {elapsed:?}"
  );
}

#[test]
#[ignore = "integration"]
fn a_child_that_ignores_sigterm_ends_by_cgroup_kill() {
  let session = TestSession::new("sigterm");
  let started = Instant::now();
  let output = run_call(&session, "trap '' TERM; sleep 60");
  let elapsed = started.elapsed();
  assert_eq!(output.status.code(), Some(143), "stderr: {}", stderr(&output));
  assert_eq!(stderr(&output).trim_end(), deadline_text());
  assert!(
    elapsed >= Duration::from_secs(14) && elapsed < Duration::from_secs(25),
    "elapsed {elapsed:?}"
  );
  // The entry returns when its child dies, which `cgroup.kill` causes; the guard then removes the call cgroup.
  wait_until(|| session.call_dirs().is_empty(), Duration::from_secs(10));
  assert!(session.call_dirs().is_empty(), "the guard removes the call cgroup after cgroup.kill");
}

#[test]
#[ignore = "integration"]
fn the_deadline_holds_after_the_starting_process_is_killed() {
  let session = TestSession::new("starter-dies");
  let marker = session.scratch.path().join("never-created");
  let command = format!("sleep 60; touch {}", marker.display());
  let mut starter: Child = Command::new(env!("CARGO_BIN_EXE_charliebot"))
    .args([
      "foreground-call",
      "--cmd-hex",
      &encode_hex(&command),
      "--deadline-secs",
      DEADLINE_SECS,
      "--stop-secs",
      STOP_SECS,
    ])
    .env(SESSION_CGROUP_ENV, &session.dir)
    .env("DBUS_SESSION_BUS_ADDRESS", "disabled:")
    .env("XDG_RUNTIME_DIR", &session.runtime)
    .spawn()
    .expect("the charliebot binary starts");
  let started = Instant::now();
  while session.call_dirs().is_empty() && started.elapsed() < Duration::from_secs(10) {
    thread::sleep(Duration::from_millis(50));
  }
  let calls = session.call_dirs();
  assert_eq!(calls.len(), 1, "the entry created one call cgroup");
  starter.kill().unwrap();
  starter.wait().unwrap();
  let until = Instant::now() + Duration::from_secs(40);
  while Instant::now() < until && !session.call_dirs().is_empty() {
    thread::sleep(Duration::from_millis(100));
  }
  let elapsed = started.elapsed();
  assert!(
    session.call_dirs().is_empty(),
    "the guard ends and removes the call after its starter died"
  );
  assert!(
    elapsed >= Duration::from_secs(14) && elapsed < Duration::from_secs(30),
    "elapsed {elapsed:?}"
  );
  assert!(!marker.exists(), "the command was ended before it reached its last step");
}

/// A call whose process and command are killed leaves nothing behind: once the call cgroup has held a process and
/// emptied, its guard ends within a few seconds and removes the cgroup directory itself.
#[test]
#[ignore = "integration"]
fn a_killed_call_leaves_no_guard_or_cgroup_directory() {
  let session = TestSession::new("killed-call");
  let mut starter: Child = Command::new(env!("CARGO_BIN_EXE_charliebot"))
    .args([
      "foreground-call",
      "--cmd-hex",
      &encode_hex("sleep 60"),
      "--deadline-secs",
      DEADLINE_SECS,
      "--stop-secs",
      STOP_SECS,
    ])
    .env(SESSION_CGROUP_ENV, &session.dir)
    .env("DBUS_SESSION_BUS_ADDRESS", "disabled:")
    .env("XDG_RUNTIME_DIR", &session.runtime)
    .spawn()
    .expect("the charliebot binary starts");
  // Wait until the command holds the call cgroup, so the guard has seen it populated.
  let until = Instant::now() + Duration::from_secs(10);
  while Instant::now() < until && !session.call_dirs().iter().any(|dir| cgroup_populated(dir)) {
    thread::sleep(Duration::from_millis(50));
  }
  let calls = session.call_dirs();
  assert_eq!(calls.len(), 1, "the entry created one call cgroup");
  let call = calls[0].clone();
  // Let the guard's poll see the populated cgroup, so its early exit is the held-then-empty path.
  thread::sleep(Duration::from_secs(1));
  starter.kill().unwrap();
  starter.wait().unwrap();
  // Kill the command too: the cgroup empties and only the guard is left to end the call.
  fs::write(call.join("cgroup.kill"), "1").unwrap();
  let unit = format!("charliebot-fg-{}", call_id_from_cgroup(&call).unwrap());
  let cleared = || session.call_dirs().is_empty() && !guard_unit_active(&unit, &session.runtime);
  wait_until(cleared, Duration::from_secs(10));
  assert!(cleared(), "the guard and the call cgroup are gone within seconds");
}

/// A call that ends normally keeps its exit status and stderr when its guard ends at the same moment: the guard
/// sees the emptied cgroup and finishes before `finish_idle` stops it and removes the directory.
#[test]
#[ignore = "integration"]
fn a_call_keeps_its_status_when_its_guard_ends_first() {
  let session = TestSession::new("guard-first");
  for _ in 0..3 {
    let output = run_call(&session, "sleep 1; exit 3");
    assert_eq!(output.status.code(), Some(3), "stderr: {}", stderr(&output));
    assert!(stderr(&output).is_empty(), "stderr: {}", stderr(&output));
  }
  wait_until(|| session.call_dirs().is_empty(), Duration::from_secs(10));
  assert!(session.call_dirs().is_empty(), "finished calls leave no call cgroup");
}

#[test]
#[ignore = "integration"]
fn a_call_over_the_session_memory_cap_is_killed_with_rc_137() {
  let session = TestSession::new("memcap");
  // 200 MiB touched page by page, against the 80 MiB session cap.
  let command = "python3 -I -c 'x=bytearray(200<<20)\nx[::4096]=b\"\\x01\"*len(x[::4096])\nprint(\"COMMITTED\")'";
  let output = run_call(&session, command);
  assert_eq!(
    output.status.code(),
    Some(137),
    "stdout: {} stderr: {}",
    stdout(&output),
    stderr(&output)
  );
  assert!(!stdout(&output).contains("COMMITTED"));
}

#[test]
#[ignore = "integration"]
fn a_call_child_processes_stay_under_the_session_pids_cap() {
  let session = TestSession::new("pidcap");
  let count_file = session.scratch.path().join("fork-count");
  let command = format!(
    "python3 -c 'import os,time; started=0; refused=0\nwhile started+refused<100:\n try:\n  pid=os.fork()\n except OSError:\n  refused+=1\n  continue\n if pid==0:\n  time.sleep(60); os._exit(0)\n started+=1\nopen(\"{}\",\"w\").write(str(started)+\" \"+str(refused)+\"\\n\")\ntime.sleep(60)'",
    count_file.display()
  );
  let output = run_call(&session, &command);
  assert_eq!(output.status.code(), Some(143), "stderr: {}", stderr(&output));
  let counts =
    fs::read_to_string(count_file).expect("the command records its fork attempts before waiting");
  let mut counts = counts.split_whitespace().map(|count| count.parse::<usize>().unwrap());
  let started = counts.next().unwrap();
  let refused = counts.next().unwrap();
  assert!(started < 100, "the session pids.max allows fewer than 100 children, got {started}");
  assert!(refused > 0, "the session pids.max refuses forks after reaching its limit");
}

#[test]
#[ignore = "integration"]
fn a_job_moved_into_the_session_cgroup_survives_the_deadline() {
  let session = TestSession::new("detach");
  let pid_file = session.scratch.path().join("job.pid");
  // The job's output goes to a file: a job that kept the call's stdout would hold the pipe this test reads to the end.
  let command = format!(
    "sleep 300 >/dev/null 2>&1 & echo $! > {pid}; echo $! > \"${env}/cgroup.procs\"; sleep 25",
    pid = pid_file.display(),
    env = SESSION_CGROUP_ENV
  );
  let output = run_call(&session, &command);
  assert_eq!(output.status.code(), Some(143), "stderr: {}", stderr(&output));
  let pid: u32 = fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
  let proc_cgroup =
    fs::read_to_string(format!("/proc/{pid}/cgroup")).expect("the detached job still runs");
  assert!(
    proc_cgroup.trim_end().ends_with(session.dir.file_name().unwrap().to_str().unwrap()),
    "the detached job stays in the session cgroup, got {proc_cgroup:?}"
  );
  nix::sys::signal::kill(Pid::from_raw(pid as i32), Signal::SIGKILL).unwrap();
}

#[test]
#[ignore = "integration"]
fn a_completed_call_removes_its_cgroup_and_passes_its_status_through() {
  let session = TestSession::new("completed");
  let output = run_call(&session, "echo hi; exit 3");
  assert_eq!(output.status.code(), Some(3), "stderr: {}", stderr(&output));
  assert_eq!(stdout(&output), "hi\n");
  assert!(stderr(&output).is_empty());
  assert!(session.call_dirs().is_empty(), "a finished call leaves no call cgroup");
}

/// A call of `command` that finds the built `charliebot` first on its PATH, with a scratch profile.
fn run_charliebot_call(session: &TestSession, command: &str) -> Output {
  let bin_dir = Path::new(env!("CARGO_BIN_EXE_charliebot")).parent().unwrap();
  let command = format!(
    "export PATH={}:$PATH CHARLIEBOT_HOME={} CHARLIEBOT_SESSION_ID=s1; {command}",
    bin_dir.display(),
    session.scratch.path().display()
  );
  run_call(session, &command)
}

/// The last line of the call's output, both streams.
fn last_line(output: &Output) -> String {
  format!("{}{}", stdout(output), stderr(output)).lines().last().unwrap_or_default().to_string()
}

#[test]
#[ignore = "integration"]
fn a_call_that_hides_a_refusal_names_the_command_in_its_last_line() {
  let session = TestSession::new("refused");
  // A refusal through main, one by the flag parser and one by a direct exit.
  for (command, named) in [
    (
      "charliebot web reply --file missing | tail -1",
      "`charliebot web reply` ended with exit code",
    ),
    (
      "charliebot web status set --bogus; true",
      "`charliebot web status set` ended with exit code 2",
    ),
    ("charliebot config get no_such_key | cat", "`charliebot config get` ended with exit code 2"),
  ] {
    let output = run_charliebot_call(&session, command);
    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    assert!(last_line(&output).contains(named), "{command}: {}", last_line(&output));
  }
  for command in ["charliebot config get no_such_key", "charliebot delegate --bogus; true"] {
    let output = run_charliebot_call(&session, command);
    assert!(!stderr(&output).contains("ended with exit code"), "{command}: {}", stderr(&output));
  }
}

#[test]
#[ignore = "integration"]
fn parallel_calls_name_only_their_own_command() {
  let session = TestSession::new("parallel");
  let (first, second) = thread::scope(|scope| {
    let first =
      scope.spawn(|| run_charliebot_call(&session, "charliebot config get nope; sleep 2; true"));
    let second =
      scope.spawn(|| run_charliebot_call(&session, "charliebot web reply --bogus; sleep 2; true"));
    (first.join().unwrap(), second.join().unwrap())
  });
  assert!(last_line(&first).contains("config get") && !last_line(&first).contains("web reply"));
  assert!(last_line(&second).contains("web reply") && !last_line(&second).contains("config get"));
}

/// The `PreToolUse` answer for one Bash command: the command the agent's shell runs in its place. The hook is the
/// `charliebot foreground-cap` entry, run as an agent run runs it, with the Claude event shape.
fn hook_rewrite(command: &str) -> String {
  let event = serde_json::json!({
    "hook_event_name": "PreToolUse",
    "tool_name": "Bash",
    "tool_input": {"command": command},
  });
  let mut hook = Command::new(env!("CARGO_BIN_EXE_charliebot"))
    .arg("foreground-cap")
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .spawn()
    .expect("the charliebot binary runs");
  hook.stdin.take().unwrap().write_all(event.to_string().as_bytes()).unwrap();
  let output = hook.wait_with_output().unwrap();
  assert!(output.status.success(), "stderr: {}", stderr(&output));
  let answer: Value = serde_json::from_slice(&output.stdout).expect("the hook answers JSON");
  answer["hookSpecificOutput"]["updatedInput"]["command"]
    .as_str()
    .expect("the answer rewrites the command into a string")
    .to_string()
}

/// A round worker's Bash call on a host with no session cgroup, such as the improve host. The launch names no session
/// cgroup, so `CHARLIEBOT_SESSION_CGROUP` is absent; the agent's shell still runs the command the hook rewrote, and the
/// command runs.
#[test]
#[ignore = "integration"]
fn a_hook_rewritten_bash_call_runs_when_the_launch_names_no_session_cgroup() {
  let rewritten = hook_rewrite("echo RAN");
  let bin_dir = Path::new(env!("CARGO_BIN_EXE_charliebot")).parent().unwrap();
  let path = format!("{}:{}", bin_dir.display(), std::env::var("PATH").unwrap_or_default());
  let scratch = tempfile::tempdir().unwrap();
  let runtime = agent_runtime_dir(scratch.path());
  let output = Command::new("sh")
    .arg("-c")
    .arg(&rewritten)
    .env_remove(SESSION_CGROUP_ENV)
    .env("PATH", path)
    .env("DBUS_SESSION_BUS_ADDRESS", "disabled:")
    .env("XDG_RUNTIME_DIR", &runtime)
    .output()
    .unwrap();
  assert_eq!(
    output.status.code(),
    Some(0),
    "stdout: {} stderr: {}",
    stdout(&output),
    stderr(&output)
  );
  assert_eq!(stdout(&output), "RAN\n");
}

/// The same launch with a command past its deadline: the guard, not the session cgroup, ends the call at the deadline.
#[test]
#[ignore = "integration"]
fn a_call_without_the_session_cgroup_variable_ends_at_its_deadline() {
  let started = Instant::now();
  let scratch = tempfile::tempdir().unwrap();
  let runtime = agent_runtime_dir(scratch.path());
  let output = Command::new(env!("CARGO_BIN_EXE_charliebot"))
    .args([
      "foreground-call",
      "--cmd-hex",
      &encode_hex("echo BEFORE; sleep 25; echo AFTER"),
      "--deadline-secs",
      DEADLINE_SECS,
      "--stop-secs",
      STOP_SECS,
    ])
    .env_remove(SESSION_CGROUP_ENV)
    .env("DBUS_SESSION_BUS_ADDRESS", "disabled:")
    .env("XDG_RUNTIME_DIR", &runtime)
    .output()
    .unwrap();
  let elapsed = started.elapsed();
  assert_eq!(output.status.code(), Some(143), "stderr: {}", stderr(&output));
  assert_eq!(stdout(&output), "BEFORE\n");
  assert_eq!(stderr(&output).trim_end(), deadline_text());
  assert!(
    elapsed >= Duration::from_secs(14) && elapsed < Duration::from_secs(25),
    "elapsed {elapsed:?}"
  );
}

#[test]
#[ignore = "integration"]
fn a_call_whose_guard_cannot_start_never_runs() {
  let session = TestSession::new("no-guard");
  let marker = session.scratch.path().join("ran");
  let output = Command::new(env!("CARGO_BIN_EXE_charliebot"))
    .args([
      "foreground-call",
      "--cmd-hex",
      &encode_hex(&format!("touch {}", marker.display())),
      "--deadline-secs",
      DEADLINE_SECS,
      "--stop-secs",
      STOP_SECS,
    ])
    .env(SESSION_CGROUP_ENV, &session.dir)
    .env("XDG_RUNTIME_DIR", Path::new("/nonexistent/charliebot-test-runtime"))
    .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent/charliebot-test-bus")
    .env("CHARLIEBOT_HOME", session.scratch.path())
    .output()
    .unwrap();
  assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr(&output));
  assert!(
    stderr(&output).contains("did not start, so the command did not run"),
    "stderr: {}",
    stderr(&output)
  );
  assert!(!marker.exists());
  assert!(
    session.call_dirs().is_empty(),
    "the call cgroup is removed when its guard does not start"
  );
}

#[test]
#[ignore = "integration"]
fn a_guard_start_failure_is_reported_to_the_server() {
  let scratch = tempfile::tempdir().unwrap();
  let home = scratch.path().join("home");
  fs::create_dir(&home).unwrap();
  let listener = TcpListener::bind("127.0.0.1:0").unwrap();
  let port = listener.local_addr().unwrap().port();
  fs::write(home.join("config.yaml"), format!("server:\n  port: {port}\n")).unwrap();
  let (sender, received) = mpsc::channel();
  thread::spawn(move || {
    let (mut stream, _) = listener.accept().unwrap();
    let request = read_request(&mut stream);
    let reply = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n\
                 {\"ok\":true}";
    stream.write_all(reply.as_bytes()).unwrap();
    sender.send(request).unwrap();
  });
  let output = Command::new(env!("CARGO_BIN_EXE_charliebot"))
    .args([
      "foreground-call",
      "--cmd-hex",
      &encode_hex("true"),
      "--deadline-secs",
      DEADLINE_SECS,
      "--stop-secs",
      STOP_SECS,
    ])
    .env(SESSION_CGROUP_ENV, scratch.path())
    .env("CHARLIEBOT_HOME", &home)
    .env("XDG_RUNTIME_DIR", Path::new("/nonexistent/charliebot-test-runtime"))
    .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent/charliebot-test-bus")
    .output()
    .unwrap();
  assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr(&output));
  let request =
    received.recv_timeout(Duration::from_secs(30)).expect("the server receives the report");
  assert!(
    request.starts_with("POST /api/internal/foreground-guard-start-failure "),
    "request: {request}"
  );
  assert!(request.contains("did not start, so the command did not run"), "request: {request}");
}

/// A run token whose payload names `session_id` and `run_id`, unsigned: the call entry reads the payload without
/// checking its signature, which is all the backend name needs.
fn run_token(session_id: &str, run_id: &str) -> String {
  let payload = format!(r#"{{"session_id":"{session_id}","run_id":"{run_id}","agent":"test"}}"#);
  format!("{}.unsigned", charliebot_core::run_token::b64url_encode(payload.as_bytes()))
}

/// Inside an agent run — the run token is there — a call whose environment lost the wrapper variable is refused
/// before its cgroup or guard exist, naming the backend the run record holds, and its command never runs.
#[test]
#[ignore = "integration"]
fn a_run_call_without_the_wrapper_variable_is_refused_naming_the_backend() {
  let scratch = tempfile::tempdir().unwrap();
  let home = scratch.path().join("home");
  let session_id = "session-no-wrapper";
  let run_id = "run-no-wrapper";
  let run_dir = home.join("sessions").join(session_id).join("data/runs").join(run_id);
  fs::create_dir_all(&run_dir).unwrap();
  fs::write(run_dir.join("metadata.json"), r#"{"backend":"synthetic-backend"}"#).unwrap();
  let marker = scratch.path().join("ran");
  let output = Command::new(env!("CARGO_BIN_EXE_charliebot"))
    .args([
      "foreground-call",
      "--cmd-hex",
      &encode_hex(&format!("touch {}", marker.display())),
      "--deadline-secs",
      DEADLINE_SECS,
      "--stop-secs",
      STOP_SECS,
    ])
    .env("CHARLIEBOT_HOME", &home)
    .env("CHARLIEBOT_RUN_TOKEN", run_token(session_id, run_id))
    .env_remove(charliebot_agents::gh_wrapper::WRAPPER_PATH_VAR)
    .env_remove(SESSION_CGROUP_ENV)
    .env_remove("CHARLIEBOT_SESSION_ID")
    .output()
    .expect("the charliebot binary runs");
  assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr(&output));
  let stderr = stderr(&output);
  assert!(stderr.contains("foreground refused"), "{stderr}");
  assert!(stderr.contains(charliebot_agents::gh_wrapper::WRAPPER_PATH_VAR), "{stderr}");
  assert!(stderr.contains("synthetic-backend"), "{stderr}");
  assert!(!marker.exists(), "the refused call's command ran");
}

/// Outside an agent run the same missing wrapper variable keeps today's pass-through: the command runs with the
/// environment it was given.
#[test]
#[ignore = "integration"]
fn a_call_outside_a_run_without_the_wrapper_variable_runs() {
  let session = TestSession::new("no-wrapper-outside");
  let scratch = tempfile::tempdir().unwrap();
  let output = Command::new(env!("CARGO_BIN_EXE_charliebot"))
    .args([
      "foreground-call",
      "--cmd-hex",
      &encode_hex("echo ok"),
      "--deadline-secs",
      DEADLINE_SECS,
      "--stop-secs",
      STOP_SECS,
    ])
    .env(SESSION_CGROUP_ENV, &session.dir)
    .env("DBUS_SESSION_BUS_ADDRESS", "disabled:")
    .env("XDG_RUNTIME_DIR", &session.runtime)
    .env("CHARLIEBOT_HOME", scratch.path())
    .env_remove(charliebot_agents::gh_wrapper::WRAPPER_PATH_VAR)
    .env_remove("CHARLIEBOT_RUN_TOKEN")
    .env_remove("CHARLIEBOT_SESSION_ID")
    .output()
    .expect("the charliebot binary runs");
  assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
  assert_eq!(stdout(&output), "ok\n");
}

/// A command's output is masked by token shape with no credentials file: a JSON answer's
/// `access_token` becomes one mask text and the JSON around it is unchanged.
#[test]
#[ignore = "integration"]
fn a_token_shaped_value_in_a_commands_output_is_masked() {
  let session = TestSession::new("token-mask");
  let home = tempfile::tempdir().unwrap();
  let run = |ch: char, n: usize| std::iter::repeat_n(ch, n).collect::<String>();
  let jwt = format!("eyJ{}.eyJ{}.{}", run('a', 57), run('b', 811), run('c', 342));
  let command = format!("printf '%s' '{{\"access_token\":\"{jwt}\",\"note\":\"ok\"}}'");
  let output = run_call_home(&session, &command, home.path(), &[]);
  assert_eq!(
    stdout(&output),
    "{\"access_token\":\"<masked: JWT>\",\"note\":\"ok\"}",
    "stderr: {}",
    stderr(&output)
  );
}

/// The run's own token is masked by value while the session id stays readable.
#[test]
#[ignore = "integration"]
fn the_run_token_is_masked_and_the_session_id_stays_readable() {
  let session = TestSession::new("run-token-mask");
  let home = tempfile::tempdir().unwrap();
  let token = "synthetic-run-token-0123456789abcdef";
  let session_id = "6f1c2d3e-0000-4000-8000-000000000000";
  // A call that carries a run token must also carry the agent gh wrapper, ahead of any other `gh`.
  let wrapper_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../runtime/agents/gh_wrapper");
  let wrapper = wrapper_dir.join("gh").display().to_string();
  let path = format!("{}:{}", wrapper_dir.display(), std::env::var("PATH").unwrap());
  let output = run_call_home(
    &session,
    "echo \"$CHARLIEBOT_RUN_TOKEN $CHARLIEBOT_SESSION_ID\"",
    home.path(),
    &[
      ("CHARLIEBOT_RUN_TOKEN", token),
      ("CHARLIEBOT_SESSION_ID", session_id),
      (charliebot_agents::gh_wrapper::WRAPPER_PATH_VAR, &wrapper),
      ("PATH", &path),
    ],
  );
  assert_eq!(
    stdout(&output),
    format!("<masked: run token> {session_id}\n"),
    "stderr: {}",
    stderr(&output)
  );
}

/// An AWS session token in a command's JSON output is masked by shape; the access key id and
/// the expiration stay readable.
#[test]
#[ignore = "integration"]
fn an_aws_session_token_in_a_commands_output_is_masked() {
  let session = TestSession::new("aws-token-mask");
  let home = tempfile::tempdir().unwrap();
  let run = |ch: char, n: usize| std::iter::repeat_n(ch, n).collect::<String>();
  let token = format!("IQoJb3JpZ2lu{}{}{}==", run('a', 80), run('+', 60), run('/', 70));
  let command = format!(
    "printf '%s' '{{\"AccessKeyId\":\"ASIAIOSFODNN7EXAMPLE\",\"SessionToken\":\"{token}\",\"Expiration\":\"2027-01-01T00:00:00Z\"}}'"
  );
  let output = run_call_home(&session, &command, home.path(), &[]);
  assert_eq!(
    stdout(&output),
    "{\"AccessKeyId\":\"ASIAIOSFODNN7EXAMPLE\",\"SessionToken\":\"<masked: AWS session token>\",\"Expiration\":\"2027-01-01T00:00:00Z\"}",
    "stderr: {}",
    stderr(&output)
  );
}

/// A shape's mask text, built at run time so this file holds no mask text literal.
fn mask_text(shape: &str) -> String {
  format!("<masked: {shape}>")
}

/// The escape forms a token can directly follow, as the command's output carries them: the
/// written escapes (`\n` and kin, `\xHH`, `\uHHHH`, the backslash itself escaped), terminal
/// color and erase sequences as the raw ESC byte and in their written forms, and percent
/// escapes.
fn escape_forms() -> Vec<String> {
  vec![
    "\\n".to_string(),
    "\\t".to_string(),
    "\\r".to_string(),
    "\\b".to_string(),
    "\\f".to_string(),
    "\\v".to_string(),
    "\\0".to_string(),
    "\\x20".to_string(),
    "\\u0020".to_string(),
    "\\\\n".to_string(),
    "\\\\x20".to_string(),
    "\u{1b}[32m".to_string(),
    "\u{1b}[2K".to_string(),
    "\\u001b[32m".to_string(),
    "\\x1b[32m".to_string(),
    "\\033[32m".to_string(),
    "\\\\u001b[32m".to_string(),
    "%20".to_string(),
    "%3D".to_string(),
  ]
}

/// The measured token forms, built from repeated characters, and the mask text each becomes.
fn token_forms() -> Vec<(String, String)> {
  let run = |ch: char, n: usize| std::iter::repeat_n(ch, n).collect::<String>();
  let jwt = format!("eyJ{}.eyJ{}.{}", run('a', 57), run('b', 811), run('c', 342));
  let jwe = format!(
    "eyJ{}.eyJ{}.{iv}.{ct}.{tag}",
    run('a', 173),
    run('d', 19),
    iv = run('e', 16),
    ct = run('f', 1914),
    tag = run('g', 22),
  );
  vec![
    (jwt.clone(), mask_text("JWT")),
    (jwe, mask_text("JWE")),
    (format!("dapi{}-1", run('0', 8) + run('a', 24).as_str()), mask_text("Databricks token")),
    (
      format!("github_pat_{}", run('a', 40) + run('_', 20).as_str() + run('b', 22).as_str()),
      mask_text("GitHub token"),
    ),
    (format!("ghp_{}", run('a', 20) + run('B', 16).as_str()), mask_text("GitHub token")),
    (format!("gho_{}", run('c', 36)), mask_text("GitHub token")),
    (format!("ghu_{}", run('d', 36)), mask_text("GitHub token")),
    (format!("ghr_{}", run('e', 36)), mask_text("GitHub token")),
    (format!("ghs_1234567890_{jwt}"), mask_text("GitHub token")),
    (
      format!("ya29.{}.{}.{}", run('a', 20), run('b', 20), run('c', 20)),
      mask_text("Google OAuth token"),
    ),
    (
      format!("IQoJb3JpZ2lu{}{}{}==", run('a', 80), run('+', 60), run('/', 70)),
      mask_text("AWS session token"),
    ),
  ]
}

/// A token that directly follows an escape sequence is masked like one after a space, and the
/// escape text itself reaches the agent unchanged.
#[test]
#[ignore = "integration"]
fn a_token_after_an_escape_sequence_is_masked_and_the_escape_stays() {
  let session = TestSession::new("escape-mask");
  let home = tempfile::tempdir().unwrap();
  // One call per escape form: the command line's hex encoding stays under the argument limit.
  for escape in escape_forms() {
    let mut printed = String::new();
    let mut expected = String::new();
    for (token, mask) in token_forms() {
      printed.push_str(&format!("pre {escape}{token} post\n"));
      expected.push_str(&format!("pre {escape}{mask} post\n"));
    }
    let command = format!("printf '%s' '{printed}'");
    let output = run_call_home(&session, &command, home.path(), &[]);
    assert_eq!(stdout(&output), expected, "escape {escape:?} stderr: {}", stderr(&output));
  }
}

/// A complete token of exactly 8 KiB is masked when its last byte ends a read, whether the
/// stream ends there or more text follows.
#[test]
#[ignore = "integration"]
fn a_token_of_exactly_8kib_at_a_read_boundary_is_masked() {
  let session = TestSession::new("token-8kib");
  let home = tempfile::tempdir().unwrap();
  let token = format!("gho_{}", "a".repeat(8 * 1024 - 4));
  // The stream ends on the token's last byte.
  let output = run_call_home(&session, &format!("printf '%s' 'pre {token}'"), home.path(), &[]);
  assert_eq!(
    stdout(&output),
    format!("pre {}", mask_text("GitHub token")),
    "stderr: {}",
    stderr(&output)
  );
  // The token's last byte ends a pipe read and more text follows. The generated padding plus
  // the token is exactly the pipe's 64 KiB capacity, and the sleep lets the relay block on the
  // empty pipe, so the first read ends on the token's last byte. The padding is spaces: a
  // word byte before the token would make it part of a longer word, not a token.
  let pad = " ".repeat(64 * 1024 - token.len());
  let output = run_call_home(
    &session,
    &format!(
      "sleep 0.2; head -c {} /dev/zero | tr '\\000' ' '; printf '%s' '{token} after'",
      64 * 1024 - token.len()
    ),
    home.path(),
    &[],
  );
  assert_eq!(
    stdout(&output),
    format!("{pad}{} after", mask_text("GitHub token")),
    "stderr: {}",
    stderr(&output)
  );
}

/// The head and the body of the one HTTP request that `stream` carries.
fn read_request(stream: &mut TcpStream) -> String {
  let mut reader = BufReader::new(stream.try_clone().unwrap());
  let mut head = String::new();
  let mut length = 0;
  loop {
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    if let Some((name, value)) = line.split_once(':')
      && name.eq_ignore_ascii_case("content-length")
    {
      length = value.trim().parse().unwrap();
    }
    let blank = line == "\r\n";
    head.push_str(&line);
    if blank {
      break;
    }
  }
  let mut body = vec![0; length];
  reader.read_exact(&mut body).unwrap();
  format!("{head}{}", String::from_utf8_lossy(&body))
}

//! The detached-process launcher: one wrapper per start, on this host or over ssh.
//!
//! A start holds its wrapper at a gate before the command. The gate script reads one line, then `exec`s
//! `bash -lc` on the payload `(CMD); echo $? > EXIT_FILE`, with stdout and stderr going to the launch's log file.
//! The command runs only after `Held::release`, so the caller registers the watched PID first. A local gate ends on
//! end of input; a remote gate exits after the SSH timeout if no release arrives. Either path ends before the command.
//! The watched PID is the local child's PID or the remote shell's `$!` over ssh. The wrapper leads its own session on
//! both paths (`setsid`), so its PID is also the process group that `abort_launch` kills. A local wrapper moves into
//! the session cgroup before exec (see `session_cgroup`); a remote one runs on its own host. Only this CLI starts
//! detached commands.

use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{ChildStdin, Command, ExitStatus, Stdio};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::session_cgroup;
use charliebot_core::proc_identity::read_pid_stat;
use charliebot_core::process_signal;
use charliebot_core::shell_word;
use charliebot_core::ssh::{self, REMOTE_RUNS_DIR};
use charliebot_core::{proc_status, text_repr, timefmt};
use nix::errno::Errno;
use nix::sys::signal::Signal;
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::{Pid, setsid};
use time::OffsetDateTime;

/// The remote home variable that `REMOTE_RUNS_DIR` starts with.
const REMOTE_HOME: &str = "$HOME";

/// The bound on one ssh run: a start, a release, or a remote cleanup.
const SSH_LAUNCH_TIMEOUT_SECONDS: u64 = 30;
const SSH_LAUNCH_TIMEOUT: Duration = Duration::from_secs(SSH_LAUNCH_TIMEOUT_SECONDS);

/// The bytes read from the end of an ended command's log: far more than the answer shows, so the secret mask sees each
/// shown value whole.
const LOG_END_BYTES: u64 = 64 * 1024;

/// The gate script of a local wrapper: one line on stdin releases it, then `exec` runs the payload in `$1`.
const LOCAL_GATE: &str = "read -r release || exit 1\nexec bash -lc \"$1\"";

/// One started wrapper: the watched PID, its start tick, its host (None = local), and the two paths its wake reads.
/// The start tick names the wrapper's process instance, so a cancel signals the group only while the PID still names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Launch {
  pub pid: i32,
  pub pid_start: String,
  pub host: Option<String>,
  pub log: String,
  pub exit_file: String,
}

/// A started wrapper held at its gate, so its command has not begun. The caller registers `launch.pid` first, and
/// `release` then starts the command inside that same wrapper: the watched process is the one that runs CMD.
#[derive(Debug)]
pub struct Held {
  pub launch: Launch,
  gate: Gate,
}

/// How `Held::release` reaches the gate: the write end of a local wrapper's stdin pipe, or the FIFO a remote wrapper
/// reads, written by one ssh run.
#[derive(Debug)]
enum Gate {
  Pipe(ChildStdin),
  Fifo { host: String, path: String },
}

impl Held {
  /// Start the command by writing one line to the gate. A failed local write means the wrapper is gone. A remote
  /// release is one bounded ssh run, and its failure is `Ssh`.
  pub fn release(&mut self) -> Result<(), LaunchError> {
    match &mut self.gate {
      Gate::Pipe(stdin) => {
        stdin.write_all(b"go\n").map_err(|error| LaunchError::Io(error.to_string()))
      }
      Gate::Fifo { host, path } => {
        let command = format!("echo go > {}", shell_word::quoted_if_needed(path));
        ssh_checked(host.as_str(), &[command.as_str()]).map(|_| ())
      }
    }
  }
}

/// A start that did not produce a registrable wrapper.
#[derive(Debug, PartialEq, Eq)]
pub enum LaunchError {
  /// The ssh start failed or its output held no PID: the CLI exits 3 and registers nothing.
  Ssh(String),
  /// A local file, spawn or ssh-setup failure: the CLI exits 1.
  Io(String),
}

/// `mint_launch_id`: `<UTC %Y%m%dT%H%M%S>-<6 hex>`, the last part three random bytes in lowercase hex.
pub fn mint_launch_id(started_at: OffsetDateTime) -> String {
  let mut random = [0u8; 3];
  getrandom::fill(&mut random).expect("the OS random source is available");
  let stamp = timefmt::compact_utc(started_at);
  let hex: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
  format!("{stamp}-{hex}")
}

/// The `bash -lc` payload: CMD in a subshell, then the exit code written to the exit file.
///
/// `exit_word` is the exit file as a shell word. CMD's stdin is /dev/null: a local wrapper's stdin is the gate pipe.
/// The echo stays outside the subshell, so an `exit` inside CMD ends only the subshell and the exit file is still
/// written. The newline before `)` keeps a trailing `# comment` in CMD from swallowing the closing paren.
fn wrapper_command(cmd: &str, exit_word: &str) -> String {
  format!("({cmd}\n) </dev/null; echo $? > {exit_word}")
}

/// Start the wrapper on this host in its own session, inside the session cgroup whose `cgroup.procs` is `procs`, and
/// hold it at its gate. The log is appended to, and its parent directories are created.
///
/// The child moves itself into `procs` before exec, so the whole tree it starts is in the session cgroup from its
/// start. A placement that cannot be written, or a readback that does not list the wrapper while it runs, aborts the
/// wrapper and fails the start.
pub fn launch_local(
  cmd: &str,
  cwd: &Path,
  log_path: &Path,
  exit_file: &Path,
  procs: &Path,
) -> Result<Held, LaunchError> {
  let io = |error: io::Error| LaunchError::Io(error.to_string());
  let dirs = [log_path.parent(), exit_file.parent()].into_iter().flatten();
  for dir in dirs {
    std::fs::create_dir_all(dir).map_err(io)?;
  }
  let log = OpenOptions::new().create(true).append(true).open(log_path).map_err(io)?;
  let payload =
    wrapper_command(cmd, &shell_word::quoted_if_needed(&exit_file.display().to_string()));
  let procs_word = session_cgroup::procs_cstring(procs).map_err(io)?;
  let mut command = Command::new("sh");
  command
    .args(["-c", LOCAL_GATE, "sh", payload.as_str()])
    .current_dir(cwd)
    .stdin(Stdio::piped())
    .stdout(Stdio::from(log.try_clone().map_err(io)?))
    .stderr(Stdio::from(log));
  // SAFETY: the closure runs in the forked child before exec and calls only `setsid`, a `cgroup.procs` write and
  // `close`, which are syscalls; `procs_word` was built before the fork and the closure allocates nothing.
  unsafe {
    command.pre_exec(move || {
      setsid().map_err(io::Error::from)?;
      session_cgroup::move_self_before_exec(&procs_word)
    });
  }
  let mut child = command.spawn().map_err(|error| {
    LaunchError::Io(format!(
      "cannot start the --cmd wrapper in the session cgroup {}: {error}",
      procs.display()
    ))
  })?;
  let pid = i32::try_from(child.id()).expect("a pid fits pid_t");
  let pid_start = read_pid_stat(child.id())
    .ok_or_else(|| {
      LaunchError::Io(format!("cannot read the start tick of the --cmd wrapper {pid}"))
    })?
    .pid_start;
  let gate = child.stdin.take().expect("the wrapper's stdin is piped");
  let held = Held {
    launch: Launch {
      pid,
      pid_start,
      host: None,
      log: log_path.display().to_string(),
      exit_file: exit_file.display().to_string(),
    },
    gate: Gate::Pipe(gate),
  };
  // The pre-exec write succeeded, so the wrapper was placed. A wrapper that is still running must be listed; one that
  // has already ended left the cgroup with its last process and needs no listing.
  let listed = session_cgroup::lists_pid(procs, pid).map_err(io);
  let ended = matches!(child.try_wait(), Ok(Some(_)));
  match listed {
    Ok(true) => Ok(held),
    Ok(false) if ended => Ok(held),
    Ok(false) => {
      abort_launch(&held.launch)?;
      Err(LaunchError::Io(format!(
        "the session cgroup readback does not list the --cmd wrapper {pid} in {}",
        procs.display()
      )))
    }
    Err(error) => {
      abort_launch(&held.launch)?;
      Err(error)
    }
  }
}

/// A remote run path as a shell word. The `$HOME` prefix stays a double-quoted variable, which the shell expands
/// without word splitting; the rest is quoted by `shell_word::quoted_if_needed`.
fn remote_shell_word(remote_path: &str) -> String {
  let rest = remote_path
    .strip_prefix(REMOTE_HOME)
    .expect("a remote run path starts with the remote home variable");
  format!("\"{REMOTE_HOME}\"{}", shell_word::quoted_if_needed(rest))
}

/// A remote run path with the remote home that the launch read back in place of `$HOME`.
fn absolute_remote_path(remote_path: &str, remote_home: &str) -> String {
  let rest = remote_path
    .strip_prefix(REMOTE_HOME)
    .expect("a remote run path starts with the remote home variable");
  format!("{remote_home}{rest}")
}

/// A remote working directory as a shell word. A `~` or `~/` prefix names the ssh login directory: it stays a
/// double-quoted `$HOME`, so the remote shell expands it as it does for the run paths. Other forms, `~user`
/// included, are quoted.
fn remote_dir_word(dir: &str) -> String {
  match dir.strip_prefix('~') {
    Some(rest) if rest.is_empty() || rest.starts_with('/') => {
      remote_shell_word(&format!("{REMOTE_HOME}{rest}"))
    }
    _ => shell_word::quoted_if_needed(dir),
  }
}

/// Stage the wrapper on `host` over ssh: a FIFO gate, and a `setsid` shell held on it. Returns the held wrapper with its
/// remote PID and the absolute paths of its log and exit file.
///
/// Without `cwd` the command runs in the ssh login directory. An ssh failure or an unparseable reply is `Ssh`. The
/// command runs on `host`, so no local cgroup holds it and the local call cgroup's end does not reach it.
pub fn launch_remote(
  host: &str,
  cmd: &str,
  cwd: Option<&str>,
  launch_id: &str,
) -> Result<Held, LaunchError> {
  let remote_dir = format!("{REMOTE_RUNS_DIR}/{launch_id}");
  let remote_log = format!("{remote_dir}/log");
  let remote_exit = format!("{remote_dir}/exit");
  let remote_gate = format!("{remote_dir}/gate");
  let pid_file = remote_shell_word(&format!("{remote_dir}/pid"));
  let gate_word = remote_shell_word(&remote_gate);
  let inner = wrapper_command(cmd, &remote_shell_word(&remote_exit));
  // Opening the FIFO read/write lets Bash start its timed read before a release writer connects. The redirections sit
  // on the `setsid` command, so that shell holds the log and never the ssh
  // channel. ssh returns once the shell that printed the PID exits. Any stream of the started command that stayed on
  // the channel would keep ssh open until the command ends.
  let gated = format!(
    "exec 3<> {gate_word}\nread -r -t {SSH_LAUNCH_TIMEOUT_SECONDS} release <&3 || exit 1\nexec 3>&-\nexec bash -lc {}",
    shell_word::quoted_if_needed(&inner)
  );
  let background = format!(
    "setsid bash -c {} < /dev/null > {} 2>&1 &",
    shell_word::quoted_if_needed(&gated),
    remote_shell_word(&remote_log)
  );
  let cd = cwd.map_or(String::new(), |dir| format!("cd {} && ", remote_dir_word(dir)));
  // The remote shell echoes its home before the PID, so the launch can record absolute paths.
  let wrapper = format!(
    "mkdir -p {} && mkfifo {} && echo \"{REMOTE_HOME}\" && {cd}{{ {background} echo $! > {pid_file} && cat {pid_file} && sed 's/^.*) //' /proc/$(cat {pid_file})/stat | cut -d' ' -f20; }}",
    remote_shell_word(&remote_dir),
    gate_word,
  );
  let quoted = shell_word::quoted_if_needed(&wrapper);
  let captured = ssh_checked(host, &["bash", "-c", quoted.as_str()])?;
  // The last three non-blank lines are the remote home, the PID from `cat` of the PID file after the `$!` write, and
  // the wrapper's start tick (field 22 of its stat file, counted after the command name).
  let lines: Vec<&str> =
    captured.stdout.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
  let parsed = match lines.as_slice() {
    [.., remote_home, pid, pid_start] => match (pid.parse::<i32>(), pid_start.parse::<u64>()) {
      (Ok(pid), Ok(tick)) => Some((*remote_home, pid, tick.to_string())),
      _ => None,
    },
    _ => None,
  };
  let Some((remote_home, pid, pid_start)) = parsed else {
    let stdout = text_repr::str_repr(&captured.stdout);
    return Err(LaunchError::Ssh(format!(
      "failed to parse the remote home, PID and start tick from ssh stdout: {stdout}"
    )));
  };
  Ok(Held {
    launch: Launch {
      pid,
      pid_start,
      host: Some(host.to_string()),
      log: absolute_remote_path(&remote_log, remote_home),
      exit_file: absolute_remote_path(&remote_exit, remote_home),
    },
    gate: Gate::Fifo {
      host: host.to_string(),
      path: absolute_remote_path(&remote_gate, remote_home),
    },
  })
}

/// A released command that has ended: its exit code and the end of its log.
#[derive(Debug, PartialEq, Eq)]
pub struct Ended {
  pub exit_code: i32,
  pub log_end: String,
}

/// Wait up to `limit` for the released command of `launch` to end; `None` when it still runs then, or when its wrapper
/// ended without writing the exit file. The wait ends as soon as the command ends.
pub fn await_end(launch: &Launch, limit: Duration) -> Result<Option<Ended>, LaunchError> {
  match &launch.host {
    None => await_local_end(launch, limit).map_err(|error| LaunchError::Io(error.to_string())),
    Some(host) => await_remote_end(host, launch, limit),
  }
}

fn await_local_end(launch: &Launch, limit: Duration) -> io::Result<Option<Ended>> {
  let started = Instant::now();
  // The wrapper is this process's child, and it writes the exit file before it ends.
  while matches!(
    waitpid(Pid::from_raw(launch.pid), Some(WaitPidFlag::WNOHANG))?,
    WaitStatus::StillAlive
  ) {
    if started.elapsed() >= limit {
      return Ok(None);
    }
    thread::sleep(Duration::from_millis(10));
  }
  let code = match std::fs::read_to_string(&launch.exit_file) {
    Ok(code) => code,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
    Err(error) => return Err(error),
  };
  let exit_code = code.trim().parse().map_err(io::Error::other)?;
  let mut log = File::open(&launch.log)?;
  let length = log.metadata()?.len();
  log.seek(SeekFrom::Start(length.saturating_sub(LOG_END_BYTES)))?;
  let mut bytes = Vec::new();
  log.read_to_end(&mut bytes)?;
  Ok(Some(Ended { exit_code, log_end: String::from_utf8_lossy(&bytes).into_owned() }))
}

/// One ssh run that polls for the exit file on `host`, then prints the exit code and the end of the log.
fn await_remote_end(
  host: &str,
  launch: &Launch,
  limit: Duration,
) -> Result<Option<Ended>, LaunchError> {
  let exit_file = shell_word::quoted_if_needed(&launch.exit_file);
  let log = shell_word::quoted_if_needed(&launch.log);
  let polls = limit.as_millis() / 100;
  let script = format!(
    "for ((i = 0; i < {polls}; i++)); do [ -s {exit_file} ] && break; sleep 0.1; done; \
     if [ -s {exit_file} ]; then cat {exit_file} && tail -c {LOG_END_BYTES} {log}; fi"
  );
  let quoted = shell_word::quoted_if_needed(&script);
  let argv = remote_argv(host, &["bash", "-c", quoted.as_str()]);
  let captured = run_bounded(&argv, limit).map_err(|error| LaunchError::Io(error.to_string()))?;
  if captured.timed_out {
    return Ok(None);
  }
  let captured = check_status(host, captured)?;
  let Some((code, log_end)) = captured.stdout.split_once('\n') else {
    return Ok(None);
  };
  let exit_code = code.trim().parse().map_err(|_| {
    LaunchError::Ssh(format!("the exit file on {host} holds no exit code: {code:?}"))
  })?;
  Ok(Some(Ended { exit_code, log_end: log_end.to_string() }))
}

/// Kill the wrapper's process group and remove its launch directory, the one that holds the log. This undoes a start
/// whose registration did not land or whose release failed: no wrapper keeps running and no directory stays.
///
/// The wrapper leads its group on both paths, so one kill by group id takes the whole tree. A local wrapper is reaped
/// before this returns, so the caller exits only once the PID stops answering. A remote kill or removal that cannot run
/// is warned about on stderr, and the caller's exit code does not change.
pub fn abort_launch(launch: &Launch) -> Result<(), LaunchError> {
  let io = |error: io::Error| LaunchError::Io(error.to_string());
  let dir = Path::new(&launch.log).parent().expect("a launch log path has a launch directory");
  match &launch.host {
    None => {
      let pid = Pid::from_raw(launch.pid);
      process_signal::signal_group(pid, Signal::SIGKILL)
        .map_err(|error| LaunchError::Io(error.to_string()))?;
      // The wrapper is this process's child: reap it. ECHILD means it was already reaped.
      match waitpid(pid, None) {
        Ok(_) | Err(Errno::ECHILD) => {}
        Err(error) => return Err(LaunchError::Io(error.to_string())),
      }
      std::fs::remove_dir_all(dir).map_err(io)
    }
    Some(host) => {
      let kill_command = format!("kill -KILL -- -{}", launch.pid);
      warn_on_cleanup_failure(host, &kill_command, &format!("kill of {host}:{}", launch.pid))?;
      let remove_command =
        format!("rm -rf -- {}", shell_word::quoted_if_needed(&dir.display().to_string()));
      warn_on_cleanup_failure(host, &remove_command, &format!("removal of {}", dir.display()))
    }
  }
}

/// The argv of one bounded ssh run of the launcher. It opens its own connection and names no ControlMaster socket, so
/// the run creates no master that outlives it inside the caller's call cgroup, and it reuses none that another process
/// owns.
fn remote_argv(host: &str, args: &[&str]) -> Vec<String> {
  ssh::fresh_argv(host, args)
}

/// One bounded remote cleanup run. A timeout or a failed run is a warning on stderr that names `what`; a group that
/// is already gone is not a failure.
fn warn_on_cleanup_failure(
  host: &str,
  remote_command: &str,
  what: &str,
) -> Result<(), LaunchError> {
  let io = |error: io::Error| LaunchError::Io(error.to_string());
  let argv = remote_argv(host, &[remote_command]);
  let captured = run_bounded(&argv, SSH_LAUNCH_TIMEOUT).map_err(io)?;
  if captured.timed_out {
    eprintln!("warning: remote {what} timed out after {}s", SSH_LAUNCH_TIMEOUT.as_secs());
  } else if !captured.status.success()
    && !captured.stderr.to_lowercase().contains("no such process")
  {
    let code =
      proc_status::code_of(captured.status).expect("an exit status has a code or a signal");
    let stderr = captured.stderr.trim();
    eprintln!("warning: remote {what} exited {code}: {stderr}");
  }
  Ok(())
}

/// One bounded ssh run on `host` that must succeed. A timeout or a non-zero status is `Ssh`; otherwise the captured
/// output comes back.
fn ssh_checked(host: &str, args: &[&str]) -> Result<Captured, LaunchError> {
  let io = |error: io::Error| LaunchError::Io(error.to_string());
  let argv = remote_argv(host, args);
  let captured = run_bounded(&argv, SSH_LAUNCH_TIMEOUT).map_err(io)?;
  if captured.timed_out {
    let stderr = captured.stderr.trim();
    return Err(LaunchError::Ssh(format!(
      "ssh to {host} timed out after {}s: {stderr}",
      SSH_LAUNCH_TIMEOUT.as_secs()
    )));
  }
  check_status(host, captured)
}

fn check_status(host: &str, captured: Captured) -> Result<Captured, LaunchError> {
  if !captured.status.success() {
    let stderr = captured.stderr.trim();
    let code =
      proc_status::code_of(captured.status).expect("an exit status has a code or a signal");
    return Err(LaunchError::Ssh(format!("ssh to {host} failed (rc={code}): {stderr}")));
  }
  Ok(captured)
}

/// What one bounded ssh run produced. `status` is the run's status when `timed_out` is set.
struct Captured {
  timed_out: bool,
  status: ExitStatus,
  stdout: String,
  stderr: String,
}

/// Run `argv` with stdout and stderr captured, and kill it once it has run for `limit`.
fn run_bounded(argv: &[String], limit: Duration) -> io::Result<Captured> {
  let mut child = Command::new(&argv[0])
    .args(&argv[1..])
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()?;
  let stdout = drain(child.stdout.take().expect("stdout is piped"));
  let stderr = drain(child.stderr.take().expect("stderr is piped"));
  let started = Instant::now();
  let (status, timed_out) = loop {
    if let Some(status) = child.try_wait()? {
      break (status, false);
    }
    if started.elapsed() >= limit {
      child.kill()?;
      break (child.wait()?, true);
    }
    thread::sleep(Duration::from_millis(10));
  };
  Ok(Captured { timed_out, status, stdout: join_text(stdout)?, stderr: join_text(stderr)? })
}

/// Read one pipe to its end on a thread, so a full pipe never stalls the wait loop.
fn drain(mut pipe: impl Read + Send + 'static) -> JoinHandle<io::Result<Vec<u8>>> {
  thread::spawn(move || {
    let mut bytes = Vec::new();
    pipe.read_to_end(&mut bytes)?;
    Ok(bytes)
  })
}

fn join_text(reader: JoinHandle<io::Result<Vec<u8>>>) -> io::Result<String> {
  let bytes = reader.join().expect("the pipe reader does not panic")?;
  Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
  use std::path::PathBuf;

  use nix::sys::signal::kill;
  use nix::sys::wait::{WaitPidFlag, WaitStatus};

  use super::*;

  /// Wait until the wrapper has exited and been reaped, so its PID stops answering `kill 0`. The wrapper writes the exit
  /// file just before it exits: the file's existence alone does not mean its content is written. ECHILD means it is
  /// already reaped.
  fn wait_for_exit(launch: &Launch) {
    let started = Instant::now();
    loop {
      match waitpid(Pid::from_raw(launch.pid), Some(WaitPidFlag::WNOHANG)) {
        Ok(WaitStatus::StillAlive) => {}
        Ok(_) | Err(Errno::ECHILD) => return,
        Err(error) => panic!("waiting for the wrapper failed: {error}"),
      }
      assert!(
        started.elapsed() < Duration::from_secs(5),
        "the wrapper {} never exited",
        launch.pid
      );
      thread::sleep(Duration::from_millis(10));
    }
  }

  fn assert_gone(pid: i32) {
    assert_eq!(kill(Pid::from_raw(pid), None), Err(Errno::ESRCH), "pid {pid} still answers");
  }

  /// A session cgroup stand-in: a regular file, which the placement writes the wrapper's pid into and reads back.
  fn fake_procs(dir: &Path) -> PathBuf {
    let procs = dir.join("cgroup.procs");
    std::fs::write(&procs, "").expect("the fake cgroup.procs is created");
    procs
  }

  /// Start a local wrapper in `dir/launch` and release it: the command runs as an ordinary launch.
  fn local(dir: &Path, cmd: &str) -> Launch {
    let mut held = launch_local(
      cmd,
      dir,
      &dir.join("launch").join("log"),
      &dir.join("launch").join("exit"),
      &fake_procs(dir),
    )
    .expect("the wrapper starts");
    held.release().expect("the release runs");
    held.launch
  }

  #[test]
  #[ignore = "integration"]
  fn await_end_answers_at_the_commands_end_and_gives_up_at_the_limit() {
    // Plain children in place of launched wrappers: a wrapper's login shell alone takes most of the unit-test budget.
    let dir = tempfile::tempdir().expect("a temp dir");
    let spawn = |script: &str| {
      let child = Command::new("/bin/sh").args(["-c", script]).current_dir(dir.path()).spawn();
      let child = child.expect("the child starts");
      let launch = Launch {
        pid: i32::try_from(child.id()).expect("a PID"),
        pid_start: String::new(),
        host: None,
        log: dir.path().join("log").display().to_string(),
        exit_file: dir.path().join("exit").display().to_string(),
      };
      (child, launch)
    };
    let (mut ended_child, ended) = spawn("echo gone > log; echo 3 > exit");
    let answer = await_end(&ended, Duration::from_secs(5)).expect("the wait runs").expect("ended");
    assert_eq!(answer, Ended { exit_code: 3, log_end: "gone\n".to_string() });
    ended_child.wait().expect_err("await_end has reaped the child");
    let (mut running_child, running) = spawn("exec sleep 5");
    assert_eq!(await_end(&running, Duration::from_millis(20)), Ok(None));
    running_child.kill().expect("the child is killed");
    running_child.wait().expect("the child is reaped");
  }

  #[test]
  #[ignore = "integration"]
  fn test_launch_local_exit_code_lands_in_the_exit_file() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let launch = local(dir.path(), "exit 3");
    let exit_file = PathBuf::from(&launch.exit_file);
    wait_for_exit(&launch);
    assert_eq!(std::fs::read_to_string(&exit_file).expect("the exit file reads").trim(), "3");
    assert_gone(launch.pid);
    abort_launch(&launch).expect("the cleanup abort runs");
  }

  #[test]
  #[ignore = "integration"]
  fn test_launch_local_runs_in_cwd_and_logs_output() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let launch = local(dir.path(), "pwd; echo hello");
    wait_for_exit(&launch);
    let out = std::fs::read_to_string(&launch.log).expect("the log reads");
    assert!(out.contains(&dir.path().display().to_string()), "{out}");
    assert!(out.contains("hello"), "{out}");
    assert_eq!(
      std::fs::read_to_string(&launch.exit_file).expect("the exit file reads").trim(),
      "0"
    );
    abort_launch(&launch).expect("the cleanup abort runs");
  }

  #[test]
  #[ignore = "integration"]
  fn test_launch_local_trailing_comment_in_cmd_still_writes_the_exit_file() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let launch = local(dir.path(), "echo hi # trailing comment");
    wait_for_exit(&launch);
    assert_eq!(
      std::fs::read_to_string(&launch.exit_file).expect("the exit file reads").trim(),
      "0"
    );
    assert_eq!(std::fs::read_to_string(&launch.log).expect("the log reads").trim(), "hi");
    abort_launch(&launch).expect("the cleanup abort runs");
  }

  #[test]
  #[ignore = "integration"]
  fn test_launch_local_holds_the_command_until_release() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let marker = dir.path().join("started");
    let mut held = launch_local(
      &format!("touch {}", marker.display()),
      dir.path(),
      &dir.path().join("launch").join("log"),
      &dir.path().join("launch").join("exit"),
      &fake_procs(dir.path()),
    )
    .expect("the wrapper starts");
    thread::sleep(Duration::from_millis(200));
    assert!(!marker.exists(), "the command waits for the release");
    held.release().expect("the release runs");
    wait_for_exit(&held.launch);
    assert!(marker.exists(), "the released command ran");
    assert_eq!(
      std::fs::read_to_string(&held.launch.exit_file).expect("the exit file reads").trim(),
      "0"
    );
    abort_launch(&held.launch).expect("the cleanup abort runs");
  }

  #[test]
  #[ignore = "integration"]
  fn test_launch_local_end_of_input_before_release_starts_nothing() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let marker = dir.path().join("started");
    let held = launch_local(
      &format!("touch {}", marker.display()),
      dir.path(),
      &dir.path().join("launch").join("log"),
      &dir.path().join("launch").join("exit"),
      &fake_procs(dir.path()),
    )
    .expect("the wrapper starts");
    let launch = held.launch.clone();
    // The CLI gone before its release closes the gate's write end: the wrapper ends at the gate.
    drop(held);
    wait_for_exit(&launch);
    assert!(!marker.exists(), "the command never ran");
    assert!(!Path::new(&launch.exit_file).exists(), "no exit file is written");
    abort_launch(&launch).expect("the cleanup abort runs");
  }

  #[test]
  #[ignore = "integration"]
  fn test_abort_launch_local_kills_the_process_group() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let launch = local(dir.path(), "sleep 600");
    assert!(kill(Pid::from_raw(launch.pid), None).is_ok(), "the wrapper runs before the abort");
    abort_launch(&launch).expect("the abort runs");
    assert_gone(launch.pid);
    // The group kill reaches the sleep too: no exit file is ever written, and the launch directory is removed.
    assert!(!Path::new(&launch.exit_file).exists());
    assert!(!dir.path().join("launch").exists());
  }

  #[test]
  #[ignore = "integration"]
  fn test_launch_local_lists_the_wrapper_in_the_session_cgroup() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let procs = fake_procs(dir.path());
    let launch = launch_local(
      "sleep 1",
      dir.path(),
      &dir.path().join("launch").join("log"),
      &dir.path().join("launch").join("exit"),
      &procs,
    )
    .expect("the wrapper starts")
    .launch;
    assert!(session_cgroup::lists_pid(&procs, launch.pid).expect("the procs file reads"));
    abort_launch(&launch).expect("the cleanup abort runs");
  }

  #[test]
  #[ignore = "integration"]
  fn test_launch_local_refused_placement_starts_nothing() {
    let dir = tempfile::tempdir().expect("a temp dir");
    // A directory is no writable `cgroup.procs`: the pre-exec write is refused before the command runs.
    let procs = dir.path().join("cgroup.procs");
    std::fs::create_dir(&procs).expect("the blocking directory is created");
    let marker = dir.path().join("started");
    let result = launch_local(
      &format!("touch {}", marker.display()),
      dir.path(),
      &dir.path().join("log"),
      &dir.path().join("exit"),
      &procs,
    );
    let Err(LaunchError::Io(message)) = result else {
      panic!("the placement is refused: {result:?}")
    };
    assert!(message.contains("session cgroup"), "{message}");
    assert!(!marker.exists(), "the command never ran");
  }

  #[test]
  fn remote_argv_opens_its_own_connection() {
    let argv = remote_argv("host3", &["bash", "-c", "true"]);
    assert!(argv.iter().all(|arg| !arg.contains("Control")), "no ControlMaster option: {argv:?}");
    assert!(
      argv.contains(&"BatchMode=yes".to_string()),
      "the launcher's ssh never prompts: {argv:?}"
    );
    assert_eq!(
      argv.last().map(String::as_str),
      Some("true"),
      "the remote command is last: {argv:?}"
    );
  }
}

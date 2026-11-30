//! The detached-process launcher: one wrapper per start, on this host or over ssh.
//!
//! Every start runs the wrapper `(CMD); echo $? > EXIT_FILE` under `bash -lc`, with stdin from /dev/null and stdout
//! and stderr going to the launch's log file. The watched PID is the wrapper itself: the local child's PID, or the
//! remote shell's `$!` over ssh. The wrapper leads its own session on both paths (`setsid`), so its PID is also the
//! process group that a rejected registration kills. A local wrapper also moves into the session cgroup before exec
//! (see `session_cgroup`); a remote one runs on its own host. Only this CLI starts detached commands.

use std::fs::OpenOptions;
use std::io::{self, Read};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::session_cgroup;
use charliebot_core::ssh::{self, REMOTE_RUNS_DIR};
use charliebot_core::{proc_status, text_repr, timefmt};
use nix::errno::Errno;
use nix::sys::signal::{Signal, killpg};
use nix::sys::wait::waitpid;
use nix::unistd::{Pid, setsid};
use time::OffsetDateTime;

/// The remote home variable that `REMOTE_RUNS_DIR` starts with.
const REMOTE_HOME: &str = "$HOME";

/// The bound on one ssh start and on one remote kill.
const SSH_LAUNCH_TIMEOUT: Duration = Duration::from_secs(30);

/// One started wrapper: the watched PID, its host (None = local), and the two paths its wake reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Launch {
  pub pid: i32,
  pub host: Option<String>,
  pub log: String,
  pub exit_file: String,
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

/// The text unchanged when every character is safe for the shell, else single-quoted.
pub fn shell_quote(text: &str) -> String {
  if text.is_empty() {
    return "''".to_string();
  }
  if text.chars().all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c)) {
    return text.to_string();
  }
  format!("'{}'", text.replace('\'', "'\"'\"'"))
}

/// The `bash -lc` payload: CMD in a subshell, then the exit code written to the exit file.
///
/// `exit_word` is the exit file as a shell word. The echo stays outside the subshell, so an `exit` inside CMD ends only
/// the subshell and the exit file is still written. The newline before `)` keeps a trailing `# comment` in CMD from
/// swallowing the closing paren.
fn wrapper_command(cmd: &str, exit_word: &str) -> String {
  format!("({cmd}\n); echo $? > {exit_word}")
}

/// Start the wrapper on this host in its own session, inside the session cgroup whose `cgroup.procs` is `procs`. The
/// log is appended to, and its parent directories are created.
///
/// The child moves itself into `procs` before exec, so the whole tree it starts is in the session cgroup from its
/// start. A placement that cannot be written, or a readback that does not list the wrapper while it runs, kills the
/// wrapper and fails the start.
pub fn launch_local(
  cmd: &str,
  cwd: &Path,
  log_path: &Path,
  exit_file: &Path,
  procs: &Path,
) -> Result<Launch, LaunchError> {
  let io = |error: io::Error| LaunchError::Io(error.to_string());
  let dirs = [log_path.parent(), exit_file.parent()].into_iter().flatten();
  for dir in dirs {
    std::fs::create_dir_all(dir).map_err(io)?;
  }
  let log = OpenOptions::new().create(true).append(true).open(log_path).map_err(io)?;
  let payload = wrapper_command(cmd, &shell_quote(&exit_file.display().to_string()));
  let procs_word = session_cgroup::procs_cstring(procs).map_err(io)?;
  let mut command = Command::new("bash");
  command
    .args(["-lc", payload.as_str()])
    .current_dir(cwd)
    .stdin(Stdio::null())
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
    LaunchError::Io(format!("cannot start the --cmd wrapper in the session cgroup {}: {error}", procs.display()))
  })?;
  let pid = i32::try_from(child.id()).expect("a pid fits pid_t");
  let launch =
    Launch { pid, host: None, log: log_path.display().to_string(), exit_file: exit_file.display().to_string() };
  // The pre-exec write succeeded, so the wrapper was placed. A wrapper that is still running must be listed; one that
  // has already ended left the cgroup with its last process and needs no listing.
  let listed = session_cgroup::lists_pid(procs, pid).map_err(io);
  let ended = matches!(child.try_wait(), Ok(Some(_)));
  match listed {
    Ok(true) => Ok(launch),
    Ok(false) if ended => Ok(launch),
    Ok(false) => {
      kill_launch(&launch)?;
      Err(LaunchError::Io(format!(
        "the session cgroup readback does not list the --cmd wrapper {pid} in {}",
        procs.display()
      )))
    }
    Err(error) => {
      kill_launch(&launch)?;
      Err(error)
    }
  }
}

/// A remote run path as a shell word. The `$HOME` prefix stays a double-quoted variable, which the shell expands
/// without word splitting; the rest is quoted by `shell_quote`.
fn remote_shell_word(remote_path: &str) -> String {
  let rest = remote_path.strip_prefix(REMOTE_HOME).expect("a remote run path starts with the remote home variable");
  format!("\"{REMOTE_HOME}\"{}", shell_quote(rest))
}

/// A remote run path with the remote home that the launch read back in place of `$HOME`.
fn absolute_remote_path(remote_path: &str, remote_home: &str) -> String {
  let rest = remote_path.strip_prefix(REMOTE_HOME).expect("a remote run path starts with the remote home variable");
  format!("{remote_home}{rest}")
}

/// A remote working directory as a shell word. A `~` or `~/` prefix names the ssh login directory: it stays a
/// double-quoted `$HOME`, so the remote shell expands it as it does for the run paths. Other forms, `~user`
/// included, are quoted.
fn remote_dir_word(dir: &str) -> String {
  match dir.strip_prefix('~') {
    Some(rest) if rest.is_empty() || rest.starts_with('/') => remote_shell_word(&format!("{REMOTE_HOME}{rest}")),
    _ => shell_quote(dir),
  }
}

/// Start the wrapper on `host` over ssh and `setsid`, and return its remote PID with the absolute paths of its log and
/// exit file.
///
/// Without `cwd` the command runs in the ssh login directory. An ssh failure or an unparseable reply is `Ssh`. The
/// command runs on `host`, so no local cgroup holds it and the local call cgroup's end does not reach it.
pub fn launch_remote(host: &str, cmd: &str, cwd: Option<&str>, launch_id: &str) -> Result<Launch, LaunchError> {
  let io = |error: io::Error| LaunchError::Io(error.to_string());
  let remote_dir = format!("{REMOTE_RUNS_DIR}/{launch_id}");
  let remote_log = format!("{remote_dir}/log");
  let remote_exit = format!("{remote_dir}/exit");
  let pid_file = remote_shell_word(&format!("{remote_dir}/pid"));
  let inner = wrapper_command(cmd, &remote_shell_word(&remote_exit));
  // The redirections sit on the `setsid` command, so the backgrounded bash holds the log and never the ssh channel,
  // not even while its login profile runs. ssh returns once the shell that printed the PID exits. Any stream of the
  // started command that stayed on the channel would keep ssh open until the command ends.
  let background =
    format!("setsid bash -lc {} < /dev/null > {} 2>&1 &", shell_quote(&inner), remote_shell_word(&remote_log));
  let cd = cwd.map_or(String::new(), |dir| format!("cd {} && ", remote_dir_word(dir)));
  // The remote shell echoes its home before the PID, so the launch can record absolute paths.
  let wrapper = format!(
    "mkdir -p {} && echo \"{REMOTE_HOME}\" && {cd}{{ {background} echo $! > {pid_file} && cat {pid_file}; }}",
    remote_shell_word(&remote_dir),
  );
  let quoted = shell_quote(&wrapper);
  let argv = ssh::ssh_cmd(host, &["bash", "-c", quoted.as_str()]).map_err(io)?;
  let captured = run_bounded(&argv).map_err(io)?;
  if captured.timed_out {
    let stderr = captured.stderr.trim();
    return Err(LaunchError::Ssh(format!("ssh to {host} timed out after {}s: {stderr}", SSH_LAUNCH_TIMEOUT.as_secs())));
  }
  if !captured.status.success() {
    let stderr = captured.stderr.trim();
    let code = proc_status::code_of(captured.status).expect("an exit status has a code or a signal");
    return Err(LaunchError::Ssh(format!("ssh to {host} failed (rc={code}): {stderr}")));
  }
  // The last two non-blank lines are the remote home and the PID from `cat` of the PID file after the `$!` write.
  let lines: Vec<&str> = captured.stdout.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
  let parsed = match lines.as_slice() {
    [.., remote_home, pid] => pid.parse::<i32>().ok().map(|pid| (*remote_home, pid)),
    _ => None,
  };
  let Some((remote_home, pid)) = parsed else {
    let stdout = text_repr::str_repr(&captured.stdout);
    return Err(LaunchError::Ssh(format!("failed to parse the remote home and PID from ssh stdout: {stdout}")));
  };
  Ok(Launch {
    pid,
    host: Some(host.to_string()),
    log: absolute_remote_path(&remote_log, remote_home),
    exit_file: absolute_remote_path(&remote_exit, remote_home),
  })
}

/// Kill the wrapper's process group after a rejected or unverified registration.
///
/// The wrapper leads its group on both paths, so one kill by group id takes the whole tree. A local wrapper is reaped
/// before this returns, so the caller exits only once the PID stops answering. A remote kill that cannot run is
/// warned about on stderr, and the caller's exit code does not change.
pub fn kill_launch(launch: &Launch) -> Result<(), LaunchError> {
  let io = |error: io::Error| LaunchError::Io(error.to_string());
  match &launch.host {
    None => {
      let pid = Pid::from_raw(launch.pid);
      match killpg(pid, Signal::SIGKILL) {
        Ok(()) | Err(Errno::ESRCH) => {}
        Err(error) => return Err(LaunchError::Io(error.to_string())),
      }
      // The wrapper is this process's child: reap it. ECHILD means it was already reaped.
      match waitpid(pid, None) {
        Ok(_) | Err(Errno::ECHILD) => Ok(()),
        Err(error) => Err(LaunchError::Io(error.to_string())),
      }
    }
    Some(host) => {
      let kill_command = format!("kill -KILL -- -{}", launch.pid);
      let argv = ssh::ssh_cmd(host, &[kill_command.as_str()]).map_err(io)?;
      let captured = run_bounded(&argv).map_err(io)?;
      if captured.timed_out {
        eprintln!("warning: remote kill of {host}:{} timed out; the process group may still run", launch.pid);
      } else if !captured.status.success() && !captured.stderr.to_lowercase().contains("no such process") {
        let code = proc_status::code_of(captured.status).expect("an exit status has a code or a signal");
        let stderr = captured.stderr.trim();
        eprintln!("warning: remote kill of {host}:{} exited {code}: {stderr}", launch.pid);
      }
      Ok(())
    }
  }
}

/// What one bounded ssh run produced. `status` is the kill's status when `timed_out` is set.
struct Captured {
  timed_out: bool,
  status: ExitStatus,
  stdout: String,
  stderr: String,
}

/// Run `argv` with stdout and stderr captured, and kill it once it has run for `SSH_LAUNCH_TIMEOUT`.
fn run_bounded(argv: &[String]) -> io::Result<Captured> {
  let mut child = Command::new(&argv[0]).args(&argv[1..]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
  let stdout = drain(child.stdout.take().expect("stdout is piped"));
  let stderr = drain(child.stderr.take().expect("stderr is piped"));
  let started = Instant::now();
  let (status, timed_out) = loop {
    if let Some(status) = child.try_wait()? {
      break (status, false);
    }
    if started.elapsed() >= SSH_LAUNCH_TIMEOUT {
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
      assert!(started.elapsed() < Duration::from_secs(5), "the wrapper {} never exited", launch.pid);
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

  fn local(dir: &Path, cmd: &str) -> Launch {
    launch_local(cmd, dir, &dir.join("launch").join("log"), &dir.join("launch").join("exit"), &fake_procs(dir))
      .expect("the wrapper starts")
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
    kill_launch(&launch).expect("the cleanup kill runs");
  }

  #[test]
  #[ignore = "integration"]
  fn test_launch_local_runs_in_cwd_and_logs_output() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let launch = launch_local(
      "pwd; echo hello",
      dir.path(),
      &dir.path().join("log"),
      &dir.path().join("exit"),
      &fake_procs(dir.path()),
    )
    .expect("the wrapper starts");
    wait_for_exit(&launch);
    let out = std::fs::read_to_string(&launch.log).expect("the log reads");
    assert!(out.contains(&dir.path().display().to_string()), "{out}");
    assert!(out.contains("hello"), "{out}");
    assert_eq!(std::fs::read_to_string(&launch.exit_file).expect("the exit file reads").trim(), "0");
    kill_launch(&launch).expect("the cleanup kill runs");
  }

  #[test]
  #[ignore = "integration"]
  fn test_launch_local_trailing_comment_in_cmd_still_writes_the_exit_file() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let launch = launch_local(
      "echo hi # trailing comment",
      dir.path(),
      &dir.path().join("log"),
      &dir.path().join("exit"),
      &fake_procs(dir.path()),
    )
    .expect("the wrapper starts");
    wait_for_exit(&launch);
    assert_eq!(std::fs::read_to_string(&launch.exit_file).expect("the exit file reads").trim(), "0");
    assert_eq!(std::fs::read_to_string(&launch.log).expect("the log reads").trim(), "hi");
    kill_launch(&launch).expect("the cleanup kill runs");
  }

  #[test]
  #[ignore = "integration"]
  fn test_kill_launch_local_kills_the_process_group() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let launch = local(dir.path(), "sleep 600");
    assert!(kill(Pid::from_raw(launch.pid), None).is_ok(), "the wrapper runs before the kill");
    kill_launch(&launch).expect("the kill runs");
    assert_gone(launch.pid);
    // The group kill reaches the sleep too: no exit file is ever written.
    assert!(!Path::new(&launch.exit_file).exists());
  }

  #[test]
  #[ignore = "integration"]
  fn test_launch_local_lists_the_wrapper_in_the_session_cgroup() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let procs = fake_procs(dir.path());
    let launch = launch_local("sleep 1", dir.path(), &dir.path().join("log"), &dir.path().join("exit"), &procs)
      .expect("the wrapper starts");
    assert!(session_cgroup::lists_pid(&procs, launch.pid).expect("the procs file reads"));
    kill_launch(&launch).expect("the cleanup kill runs");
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
    let Err(LaunchError::Io(message)) = result else { panic!("the placement is refused: {result:?}") };
    assert!(message.contains("session cgroup"), "{message}");
    assert!(!marker.exists(), "the command never ran");
  }

  #[test]
  fn shell_quote_matches_shlex_quote() {
    assert_eq!(shell_quote("/tmp/run_1.2-x"), "/tmp/run_1.2-x");
    assert_eq!(shell_quote("a=b:c@d%e+f,g"), "a=b:c@d%e+f,g");
    assert_eq!(shell_quote(""), "''");
    assert_eq!(shell_quote("it's"), "'it'\"'\"'s'");
    assert_eq!(shell_quote("echo hi"), "'echo hi'");
  }
}

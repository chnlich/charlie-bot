//! The readback supervisor: the process that runs one readback command under the sandbox and judges each exec and TCP
//! bind the command's tree asks for.
//!
//! The server starts `current_exe --host-auth-readback-supervisor <facts-json> <program> <argv...>` in a process group of
//! its own. The supervisor becomes a child subreaper, so every process the command starts stays in its tree. The command
//! starts on a thread of its own, the only thread that takes the Landlock domain and the gate filter, so the command's tree
//! carries them while the supervisor's other threads (the gate, the output reader, the `ssh -G` runs) do not. The gate
//! thread judges each held call with the rules. A refusal, or a gate failure, ends the tree.
//!
//! The report to the server is one line after `ROUTE_ERROR_PREFIX`: `refused`, the rule, the program and the check text,
//! tab-separated; or the reason the check cannot run. The command's output is buffered, and it reaches the server only when
//! the command ran to its end, so a refused check's output is never shown.

use std::ffi::OsString;
use std::io::{self, PipeReader, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;

use charliebot_core::proc_identity;
use charliebot_core::proc_status;
use charliebot_core::ssh::SSH_PROGRAM;

use crate::process_tree::{self, ROUTE_ERROR_PREFIX, SUPERVISOR_ARG};
use crate::readback_kernel::{
  self as kernel, SYS_BIND, SYS_EXECVE, SYS_EXECVEAT, TargetMemory, Verdict,
};
use crate::readback_rule::{self, Refusal, RuleFacts};

/// The report's word for a refused check, followed by its tab-separated fields.
const REFUSED: &str = "refused\t";
/// The `AT_FDCWD` value an `execveat` names for the current directory.
const AT_FDCWD: i32 = -100;
/// The gate's poll interval. A stop request waits at most this long.
const GATE_POLL_MS: libc::c_int = 100;

/// How a readback ended: its exit code and merged output, the timeout that ended its process tree, the reason it could not
/// run at all, or the sandbox's refusal of one of its execs or binds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Readback {
  Exited { code: i32, output: String },
  TimedOut { after_sec: u64 },
  CannotRun { reason: String },
  Refused(Refusal),
}

/// The text a readback shows once its timeout has ended it.
pub fn timeout_text(after_sec: u64) -> String {
  format!("readback timed out after {after_sec} s; its process tree was ended")
}

/// What a supervised run reports to the server, read back from its report line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Report {
  Refused(Refusal),
  CannotRun(String),
}

/// `parse_report`: the report of an output that starts with the route-error prefix.
pub fn parse_report(output: &str) -> Report {
  let text = output.strip_prefix(ROUTE_ERROR_PREFIX).unwrap_or(output).trim_end();
  if let Some(body) = text.strip_prefix(REFUSED) {
    let mut fields = body.splitn(3, '\t');
    if let (Some(rule), Some(program), Some(what)) = (fields.next(), fields.next(), fields.next())
      && let Some(rule) = readback_rule::rule_named(rule)
    {
      return Report::Refused(Refusal {
        rule,
        what: what.to_string(),
        program: program.to_string(),
      });
    }
  }
  Report::CannotRun(text.to_string())
}

/// The command that runs `argv` under the supervisor with `facts`.
pub fn supervisor_command(facts: &RuleFacts, argv: &[String]) -> io::Result<Command> {
  let facts_json = serde_json::to_string(facts).map_err(io::Error::other)?;
  let mut command = Command::new(supervisor_program()?);
  command.arg(SUPERVISOR_ARG).arg(facts_json).args(argv);
  Ok(command)
}

/// The executable that serves the supervisor entry: the server's own, whose `main` serves it. A test binary has no such
/// `main`, so a test runs the crate's `readback_supervisor` example, which `cargo test` builds into the target directory
/// beside the test binary's `deps` directory.
#[cfg(not(test))]
fn supervisor_program() -> io::Result<PathBuf> {
  std::env::current_exe()
}

#[cfg(test)]
fn supervisor_program() -> io::Result<PathBuf> {
  let test_binary = std::env::current_exe()?;
  let profile_dir = test_binary
    .parent()
    .and_then(|deps| deps.parent())
    .ok_or_else(|| io::Error::other("the test binary is not under a target directory"))?;
  Ok(profile_dir.join("examples").join("readback_supervisor"))
}

/// The helper entry the server uses to run a readback as a child subreaper under the sandbox.
pub fn helper_entry(args: &[OsString]) -> Option<u8> {
  if args.first().is_some_and(|arg| arg == SUPERVISOR_ARG) {
    Some(match supervise(&args[1..]) {
      Ok(code) => code,
      Err(error) => {
        eprintln!("{ROUTE_ERROR_PREFIX}supervisor failed: {error}");
        1
      }
    })
  } else {
    None
  }
}

/// `supervise`: run the command named by `args`, which are the facts and then the program and its arguments, and write
/// its report. The exit code is the command's own; 1 for a refusal, and 2 when the command could not be run.
pub fn supervise(args: &[OsString]) -> io::Result<u8> {
  let Some((facts_text, command)) = args.split_first() else {
    return finish(Outcome::Failed("the supervisor got no readback rule facts".to_string()));
  };
  let facts: RuleFacts = match serde_json::from_str(&facts_text.to_string_lossy()) {
    Ok(facts) => facts,
    Err(error) => {
      return finish(Outcome::Failed(format!(
        "the supervisor could not read its rule facts: {error}"
      )));
    }
  };
  let Some((program, arguments)) = command.split_first() else {
    return finish(Outcome::Failed("readback supervisor needs a command".to_string()));
  };
  // SAFETY: PR_SET_CHILD_SUBREAPER changes only this dedicated supervisor's process state.
  if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } != 0 {
    return Err(io::Error::last_os_error());
  }
  let outcome = run(&facts, &program.to_string_lossy(), arguments);
  finish(outcome)
}

/// What a supervised run came to.
enum Outcome {
  Ran { code: u8, output: Vec<u8> },
  Refused(Refusal),
  Failed(String),
}

/// `finish`: write the outcome as the server reads it, and return the supervisor's exit code.
fn finish(outcome: Outcome) -> io::Result<u8> {
  let mut stdout = io::stdout().lock();
  let code = match outcome {
    Outcome::Ran { code, output } => {
      stdout.write_all(&output)?;
      code
    }
    Outcome::Refused(refusal) => {
      writeln!(
        stdout,
        "{ROUTE_ERROR_PREFIX}{REFUSED}{}\t{}\t{}",
        refusal.rule, refusal.program, refusal.what
      )?;
      1
    }
    Outcome::Failed(reason) => {
      writeln!(stdout, "{ROUTE_ERROR_PREFIX}{reason}")?;
      2
    }
  };
  stdout.flush()?;
  Ok(code)
}

/// The gate's shared record: the first refusal, a failure, and the stop request the supervisor sets once the tree is done.
#[derive(Default)]
struct GateState {
  refusal: Mutex<Option<Refusal>>,
  failure: Mutex<Option<String>>,
  stop: AtomicBool,
}

/// `run`: start the command under the sandbox, judge its held calls, and collect its output and exit.
fn run(facts: &RuleFacts, program: &str, arguments: &[OsString]) -> Outcome {
  let state = Arc::new(GateState::default());
  let (listener_sender, listener_receiver) = mpsc::channel::<OwnedFd>();
  // The gate starts before the command, so the command's first held call finds an answer.
  let gate = {
    let state = Arc::clone(&state);
    let facts = facts.clone();
    thread::spawn(move || {
      let Ok(listener) = listener_receiver.recv() else { return };
      let result = panic::catch_unwind(AssertUnwindSafe(|| run_gate(&listener, &facts, &state)))
        .unwrap_or_else(|_| Err(io::Error::other("the gate panicked")));
      if let Err(error) = result {
        let mut failure = format!("the sandbox gate failed: {error}");
        if let Err(kill) = process_tree::kill_descendants(std::process::id()) {
          failure.push_str(&format!("; ending the check failed too: {kill}"));
        }
        *state.failure.lock().expect("the failure record is never poisoned") = Some(failure);
      }
    })
  };
  let (program, arguments) = (program.to_string(), arguments.to_vec());
  let start = thread::spawn(move || start_sandboxed(&program, &arguments, listener_sender));
  let started = match start.join() {
    Ok(started) => started,
    Err(_) => return Outcome::Failed("the sandbox thread panicked".to_string()),
  };
  let (mut child, mut reader) = match started {
    Ok(started) => started,
    Err(error) => return Outcome::Failed(error.to_string()),
  };
  let output = thread::spawn(move || {
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).map(|_| bytes)
  });
  let status = match child.wait() {
    Ok(status) => status,
    Err(error) => return Outcome::Failed(format!("the readback command did not end: {error}")),
  };
  if let Err(error) = process_tree::reap_orphans(std::process::id()) {
    return Outcome::Failed(format!("the readback command's processes did not end: {error}"));
  }
  state.stop.store(true, Ordering::SeqCst);
  if gate.join().is_err() {
    return Outcome::Failed("the sandbox gate thread stopped unexpectedly".to_string());
  }
  let output = match output.join() {
    Ok(Ok(bytes)) => bytes,
    Ok(Err(error)) => {
      return Outcome::Failed(format!("the readback output could not be read: {error}"));
    }
    Err(_) => return Outcome::Failed("the output reader panicked".to_string()),
  };
  if let Some(refusal) = state.refusal.lock().expect("the refusal record is never poisoned").take()
  {
    return Outcome::Refused(refusal);
  }
  if let Some(failure) = state.failure.lock().expect("the failure record is never poisoned").take()
  {
    return Outcome::Failed(failure);
  }
  let code = proc_status::shell_code_of(status).expect("an exit status has a code or a signal");
  Outcome::Ran { code: code as u8, output }
}

/// `start_sandboxed`: install the Landlock domain and the gate filter on this thread, hand the notification descriptor to
/// the gate, then start the command. Its children inherit the domain and the filter. A kernel without them fails here,
/// loudly, and the command does not run.
fn start_sandboxed(
  program: &str,
  arguments: &[OsString],
  listener: Sender<OwnedFd>,
) -> io::Result<(Child, PipeReader)> {
  let abi = kernel::landlock_abi()
    .map_err(|error| io::Error::new(error.kind(), format!("Landlock is unavailable: {error}")))?;
  kernel::require_net_abi(abi)?;
  kernel::restrict_tcp_bind()?;
  let descriptor = kernel::install_gate()?;
  listener.send(descriptor).map_err(|_| io::Error::other("the sandbox gate is not running"))?;
  let (reader, writer) = std::io::pipe()?;
  let mut command = Command::new(program);
  command.args(arguments).stdin(Stdio::null()).stdout(writer.try_clone()?).stderr(writer);
  // SAFETY: setsid takes no arguments and runs in the child between fork and exec, where it is async-signal-safe.
  unsafe {
    command.pre_exec(|| {
      if libc::setsid() < 0 {
        return Err(io::Error::last_os_error());
      }
      Ok(())
    });
  }
  let child = command.spawn().map_err(|error| {
    io::Error::new(error.kind(), format!("the readback command could not start: {error}"))
  })?;
  Ok((child, reader))
}

/// The gate's loop: each held call is read, judged, and answered until the supervisor stops it. A refusal ends the tree.
fn run_gate(listener: &OwnedFd, facts: &RuleFacts, state: &GateState) -> io::Result<()> {
  let fd = listener.as_raw_fd();
  loop {
    if state.stop.load(Ordering::SeqCst) {
      return Ok(());
    }
    match poll_readable(fd)? {
      Readiness::Idle => continue,
      Readiness::Hangup => return Ok(()),
      Readiness::Ready => {}
    }
    let notif = match kernel::receive(fd) {
      Ok(notif) => notif,
      Err(error) if matches!(error.raw_os_error(), Some(libc::ENOENT | libc::EINTR)) => continue,
      Err(error) => return Err(kernel::named("ioctl SECCOMP_IOCTL_NOTIF_RECV", error)),
    };
    match judge(facts, fd, &notif)? {
      Judged::Gone => {}
      Judged::Allowed => answer_or_gone(fd, notif.id, Verdict::Allow)?,
      Judged::Refused { refusal, errno } => {
        answer_or_gone(fd, notif.id, Verdict::Deny(errno))?;
        state.refusal.lock().expect("the refusal record is never poisoned").get_or_insert(refusal);
        process_tree::kill_descendants(std::process::id())
          .map_err(|error| kernel::named("ending the refused readback's processes", error))?;
        return Ok(());
      }
    }
  }
}

/// What the gate decided about one held call.
enum Judged {
  /// The calling process has gone, so there is nothing to answer.
  Gone,
  Allowed,
  Refused {
    refusal: Refusal,
    errno: i32,
  },
}

/// The gate's verdict on one held call, read from the stopped process. A read that fails because the process has gone is
/// `Gone`; any other read failure is the gate's failure.
fn judge(facts: &RuleFacts, listener: RawFd, notif: &libc::seccomp_notif) -> io::Result<Judged> {
  let pid = notif.pid;
  let call = match read_call(facts, pid, notif) {
    Ok(call) => call,
    Err(error) => {
      return if kernel::still_held(listener, notif.id)? {
        let what = format!("reading the held {} of process {pid}", held_call_name(notif.data.nr));
        Err(kernel::named(what, error))
      } else {
        Ok(Judged::Gone)
      };
    }
  };
  if !kernel::still_held(listener, notif.id)? {
    return Ok(Judged::Gone);
  }
  Ok(match call {
    Call::Allowed => Judged::Allowed,
    Call::Refused(refusal) => Judged::Refused { refusal, errno: libc::EPERM },
    Call::Bind(refusal) => Judged::Refused { refusal, errno: libc::EACCES },
  })
}

/// What one held call asks for, judged.
enum Call {
  Allowed,
  Refused(Refusal),
  Bind(Refusal),
}

/// The arguments of a held call, read from the stopped process, judged by the rules or by the bind rule.
fn read_call(facts: &RuleFacts, pid: u32, notif: &libc::seccomp_notif) -> io::Result<Call> {
  let memory = TargetMemory::open(pid)?;
  let args = notif.data.args;
  let nr = notif.data.nr as u32;
  if nr == SYS_EXECVE {
    let program = absolute_program(pid, None, &memory.cstring(args[0])?)?;
    if !names_a_program(&program) {
      return Ok(Call::Allowed);
    }
    let argv = memory.string_array(args[1])?;
    let env = memory.string_array(args[2])?;
    let cwd = ssh_program(&program).then(|| process_cwd(pid)).transpose()?;
    return Ok(exec_verdict(facts, &program, &argv, &env, cwd.as_deref()));
  }
  if nr == SYS_EXECVEAT {
    let dirfd = args[0] as i32;
    let path = memory.cstring(args[1])?;
    if path.is_empty() {
      return Ok(Call::Refused(refusal(
        "R0",
        "a program named by a descriptor the gate cannot read",
        "execveat",
      )));
    }
    let program = absolute_program(pid, Some(dirfd), &path)?;
    if !names_a_program(&program) {
      return Ok(Call::Allowed);
    }
    let argv = memory.string_array(args[2])?;
    let env = memory.string_array(args[3])?;
    let cwd = ssh_program(&program).then(|| process_cwd(pid)).transpose()?;
    return Ok(exec_verdict(facts, &program, &argv, &env, cwd.as_deref()));
  }
  if nr == SYS_BIND {
    let family = memory.family(args[1])?;
    if !kernel::is_internet_family(family) {
      return Ok(Call::Allowed);
    }
    // A bind to the ephemeral port holds no port that a login chose, so only a TCP bind to a fixed port is refused.
    if memory.port(args[1])? == kernel::EPHEMERAL_PORT {
      return Ok(Call::Allowed);
    }
    let kind = kernel::socket_type(pid, args[0] as i32)?;
    if kind == libc::SOCK_STREAM {
      let program = kernel::executable_of(pid)?.to_string_lossy().into_owned();
      return Ok(Call::Bind(refusal("port", "binds a TCP port", &program)));
    }
  }
  Ok(Call::Allowed)
}

/// Whether `program` is a file the kernel could run. `execvp` asks the kernel for each `PATH` entry in turn, and most
/// entries hold no file of the name, so the gate sees those attempts too. A path that is not an executable file fails
/// the exec itself: the kernel runs nothing, so there is nothing to judge. Only a real program carries a rule.
fn names_a_program(program: &str) -> bool {
  use std::os::unix::fs::PermissionsExt;
  std::fs::metadata(program)
    .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

/// The verdict of the rules on one exec.
fn exec_verdict(
  facts: &RuleFacts,
  program: &str,
  argv: &[String],
  env: &[String],
  cwd: Option<&Path>,
) -> Call {
  let env: Vec<(String, String)> = env
    .iter()
    .filter_map(|entry| {
      entry.split_once('=').map(|(key, value)| (key.to_string(), value.to_string()))
    })
    .collect();
  let args = argv.get(1..).unwrap_or(&[]);
  match readback_rule::judge_exec(facts, program, args, &env, cwd) {
    Ok(()) => Call::Allowed,
    Err(refusal) => Call::Refused(refusal),
  }
}

fn process_cwd(pid: u32) -> io::Result<PathBuf> {
  let process = proc_identity::process_dir(pid);
  proc_identity::read_link_target(&process, proc_identity::CWD_LINK)
    .map_err(|error| kernel::named(format!("read /proc/{pid}/cwd"), error))
}

fn ssh_program(program: &str) -> bool {
  matches!(
    PathBuf::from(program).file_name().and_then(|name| name.to_str()),
    Some(SSH_PROGRAM | "scp" | "sftp")
  )
}

fn refusal(rule: &'static str, what: &str, program: &str) -> Refusal {
  Refusal { rule, what: what.to_string(), program: program.to_string() }
}

/// The program an exec names, as an absolute path: a relative name resolves against the process's working directory or
/// the directory descriptor `execveat` names.
fn absolute_program(pid: u32, dirfd: Option<i32>, path: &str) -> io::Result<String> {
  if path.starts_with('/') {
    return Ok(path.to_string());
  }
  let base = match dirfd {
    None | Some(AT_FDCWD) => process_cwd(pid)?,
    Some(fd) => {
      let fds = proc_identity::process_dir(pid).join(proc_identity::FD_DIR);
      proc_identity::read_link_target(&fds, &fd.to_string())
        .map_err(|error| kernel::named(format!("read /proc/{pid}/fd/{fd}"), error))?
    }
  };
  Ok(base.join(path).to_string_lossy().into_owned())
}

/// The name of a call the filter holds, for the gate's messages.
fn held_call_name(nr: i32) -> &'static str {
  match nr as u32 {
    SYS_EXECVE => "execve",
    SYS_EXECVEAT => "execveat",
    SYS_BIND => "bind",
    _ => "call",
  }
}

/// Answer a held call, unless its process has already gone.
fn answer_or_gone(listener: RawFd, id: u64, verdict: Verdict) -> io::Result<()> {
  match kernel::answer(listener, id, verdict) {
    Err(error) if error.raw_os_error() == Some(libc::ENOENT) => Ok(()),
    other => other.map_err(|error| kernel::named("ioctl SECCOMP_IOCTL_NOTIF_SEND", error)),
  }
}

/// Whether the notification descriptor has a held call waiting, after `GATE_POLL_MS` at most.
enum Readiness {
  Ready,
  Idle,
  Hangup,
}

fn poll_readable(fd: RawFd) -> io::Result<Readiness> {
  let mut entry = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
  // SAFETY: poll reads and writes the one pollfd entry it is given.
  let ready = unsafe { libc::poll(&mut entry, 1, GATE_POLL_MS) };
  if ready < 0 {
    let error = io::Error::last_os_error();
    return if error.raw_os_error() == Some(libc::EINTR) {
      Ok(Readiness::Idle)
    } else {
      Err(kernel::named("poll of the notification descriptor", error))
    };
  }
  if ready == 0 {
    return Ok(Readiness::Idle);
  }
  if entry.revents & libc::POLLIN != 0 {
    return Ok(Readiness::Ready);
  }
  if entry.revents & libc::POLLHUP != 0 {
    return Ok(Readiness::Hangup);
  }
  Ok(Readiness::Idle)
}

#[cfg(test)]
mod tests;

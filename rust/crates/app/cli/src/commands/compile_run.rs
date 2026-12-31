//! `charliebot compile-run -- <command> [args]`: runs one full-workspace compile at a time on a host.
//!
//! The command takes the kernel file lock at `$CHARLIEBOT_HOME/run/full-compile.lock`, checks that the build's file
//! system has the space a full compile needs, then starts `<command>` as its child and waits for it. Unlike
//! `scan-run`, the child gets no descriptor of the lock: test programs leave background servers behind, and an
//! inherited lock would keep every later compile waiting for those servers. The lock is therefore free when the
//! command itself has ended. Output, exit code and signals are the command's own; when `compile-run` is killed, the
//! kernel ends the command through its parent-death signal. Before the start, too little free space first clears
//! the compile output of idle selected-integration slots, then waits, up to the same ten-minute bound as the lock.

use std::ffi::OsString;
use std::io::{self, ErrorKind, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use charliebot_cli_common::args as cli_args;
use charliebot_cli_common::exit::{CliExit, charliebot_home_or_exit};
use charliebot_core::compile_queue::lock::{KernelFileLock, LockFailure, full_compile_lock_path};
use charliebot_core::compile_queue::{self, WAIT_BOUND};
use charliebot_core::run_token::SESSION_ID_ENV;
use charliebot_tasks::compile_slots;
use clap::Parser;

use crate::commands::scan_run::{self, EXIT_BUSY};

/// The pid of the command `compile-run` started, for the signal forwarder. Zero before the start.
static CHILD_PID: AtomicI32 = AtomicI32::new(0);

/// Terminal signals that arrived before the child pid was stored, as one bit per signal number.
static PENDING_SIGNALS: AtomicI32 = AtomicI32::new(0);

/// SIGTERM, SIGINT and SIGHUP reach the command.
const FORWARDED_SIGNALS: [i32; 3] = [libc::SIGTERM, libc::SIGINT, libc::SIGHUP];

/// The environment variable whose byte count replaces the free-space reading in a build with debug assertions. The
/// release build never reads it; the process tests use it because they prove the queue and child behavior, not the
/// host's free space.
#[doc(hidden)]
pub const TEST_FREE_BYTES_ENV: &str = "CHARLIEBOT_TEST_COMPILE_RUN_FREE_BYTES";

#[derive(Parser)]
#[command(
  name = "compile-run",
  about = "Run a full-workspace compile one at a time on this host",
  after_help = "Waits up to 10 minutes for the running compile and for enough free disk space, then exits 75."
)]
struct CompileRunCli {
  /// The command and its arguments, after `--`
  #[arg(last = true, required = true)]
  command: Vec<OsString>,
}

pub fn main(args: &[OsString]) -> Result<(), CliExit> {
  let cli: CompileRunCli = cli_args::parse("charliebot compile-run", args);
  let home = charliebot_home_or_exit()?;
  let text = cli.command.iter().map(|word| word.to_string_lossy()).collect::<Vec<_>>().join(" ");
  let deadline = Instant::now() + WAIT_BOUND;
  let lock = acquire(&home, &text, deadline)?;
  let cwd = std::env::current_dir()
    .map_err(|error| CliExit::error(format!("cannot read the current directory: {error}")))?;
  wait_for_build_space(&home, &cwd, &cli.command, deadline)?;
  let mut child = spawn(&cli.command)?;
  let status = child.wait().map_err(|error| {
    CliExit::error(format!("cannot wait for {}: {error}", cli.command[0].to_string_lossy()))
  })?;
  drop(lock);
  let code = status.code().or_else(|| status.signal().map(|signal| 128 + signal)).unwrap_or(1);
  // The command's code is this command's own answer; no JSON error object accompanies it.
  std::process::exit(code)
}

/// Takes the full-compile lock for `command`. The shared acquisition prints its first notice at once and repeats it
/// about once a minute; the busy answer is exit 75 and names the holder.
fn acquire(home: &Path, command: &str, deadline: Instant) -> Result<KernelFileLock, CliExit> {
  let path = full_compile_lock_path(home);
  let holder = scan_run::holder_line(
    home,
    "compile-run",
    std::env::var(SESSION_ID_ENV).ok().as_deref(),
    command,
  );
  let bound = deadline.saturating_duration_since(Instant::now());
  acquire_lock(&path, &holder, bound, &mut io::stderr())
}

/// The lock acquisition with its path, bound and notice writer given, for the unit tests.
fn acquire_lock(
  path: &Path,
  holder: &str,
  bound: Duration,
  notices: &mut impl Write,
) -> Result<KernelFileLock, CliExit> {
  let fail = |error: io::Error| CliExit::error(format!("compile lock {}: {error}", path.display()));
  compile_queue::acquire_within(path, holder, false, bound, |current| {
    // A notice that cannot be written does not stop the wait.
    let _ = writeln!(notices, "compile-run: waiting for the full compile held by {current}");
  })
  .map_err(|failure| match failure {
    LockFailure::Io(error) => fail(error),
    LockFailure::Busy { holder: current, bound } => {
      let mut busy = CliExit::error(format!(
        "a full compile still runs after {} s; it is held by {current}. Run the command again later.",
        bound.as_secs()
      ));
      busy.code = EXIT_BUSY;
      busy
    }
  })?
  .ok_or_else(|| CliExit::error("compile-run never passes through its own compile lock".to_string()))
}

/// Waits until the build has the free space its reusable output still needs, within the remainder of `deadline`.
fn wait_for_build_space(
  home: &Path,
  cwd: &Path,
  words: &[OsString],
  deadline: Instant,
) -> Result<(), CliExit> {
  let env = |name: &str| std::env::var_os(name);
  let build = compile_queue::build_dir(cwd, words, &env);
  let needed = compile_queue::needed_bytes(compile_queue::reusable_size(cwd, words));
  let slots_root = compile_slots::selected_integration_root(home);
  let free = || free_build_space(&build);
  let clear = || {
    let enough = || free_build_space(&build).map(|free| free >= needed);
    compile_slots::clear_idle_slots_in(&slots_root, enough).map(|_| ())
  };
  wait_for_space_with(needed, deadline, free, clear)
}

/// The free bytes of the build's file system, or the debug-only test reading [`TEST_FREE_BYTES_ENV`] states. A set
/// value that is not a byte count is an error, never a fallback to the real reading.
fn free_build_space(build_dir: &Path) -> io::Result<u64> {
  #[cfg(debug_assertions)]
  if let Some(value) = std::env::var_os(TEST_FREE_BYTES_ENV) {
    let text = value.into_string().map_err(|_| {
      io::Error::new(ErrorKind::InvalidInput, format!("{TEST_FREE_BYTES_ENV} is not Unicode"))
    })?;
    return text.parse::<u64>().map_err(|error| {
      io::Error::new(ErrorKind::InvalidInput, format!("parsing {TEST_FREE_BYTES_ENV}: {error}"))
    });
  }
  compile_queue::free_build_space(build_dir)
}

/// The space wait with its readings and cleanup injected. The production command reads the build's file system and
/// clears idle landing slots; the unit tests give both.
fn wait_for_space_with(
  needed: u64,
  deadline: Instant,
  mut free: impl FnMut() -> io::Result<u64>,
  mut clear_idle_slots: impl FnMut() -> io::Result<()>,
) -> Result<(), CliExit> {
  let mut cleared = false;
  let mut noticed_at: Option<Instant> = None;
  loop {
    let reading = compile_queue::check_space(&mut free, needed).map_err(|error| {
      CliExit::error(format!("cannot read the build directory's free space: {error}"))
    })?;
    let shortage = match reading {
      Ok(()) => return Ok(()),
      Err(shortage) => shortage,
    };
    if !cleared {
      cleared = true;
      clear_idle_slots().map_err(|error| {
        CliExit::error(format!("cannot clear idle selected-integration compile output: {error}"))
      })?;
      continue;
    }
    if Instant::now() >= deadline {
      let mut busy = CliExit::error(format!(
        "compile-run: too little free space after {} s: {}. Clear build outputs or run the command later.",
        WAIT_BOUND.as_secs(),
        shortage.text()
      ));
      busy.code = EXIT_BUSY;
      return Err(busy);
    }
    if noticed_at.is_none_or(|at| at.elapsed() >= compile_queue::lock::NOTICE_EVERY) {
      // A notice that cannot be written does not stop the wait.
      let _ =
        writeln!(io::stderr(), "compile-run: waiting for free disk space ({})", shortage.text());
      noticed_at = Some(Instant::now());
    }
    std::thread::sleep(
      compile_queue::SPACE_POLL.min(deadline.saturating_duration_since(Instant::now())),
    );
  }
}

/// Starts the command as a child whose parent-death signal is SIGKILL. No lock descriptor is passed: the file is
/// opened close-on-exec and stays that way.
fn spawn(words: &[OsString]) -> Result<Child, CliExit> {
  install_signal_forwarding()?;
  let mut command = Command::new(&words[0]);
  command.args(&words[1..]);
  let parent = std::process::id() as libc::pid_t;
  // SAFETY: the closure runs in the forked child immediately before `exec` and calls only prctl, getppid and _exit,
  // which are async-signal-safe.
  unsafe {
    command.pre_exec(move || {
      if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) != 0 {
        return Err(io::Error::last_os_error());
      }
      // The kernel sends the signal only when the parent dies after prctl. A child whose spawning process has
      // already exited was reparented without it, so it leaves now instead of outliving the queue entry.
      if libc::getppid() != parent {
        libc::_exit(1);
      }
      Ok(())
    });
  }
  let child = command.spawn().map_err(|error| {
    let mut failure = CliExit::error(format!("cannot run {}: {error}", words[0].to_string_lossy()));
    failure.code = if error.kind() == ErrorKind::NotFound { 127 } else { 126 };
    failure
  })?;
  let pid = child.id() as i32;
  CHILD_PID.store(pid, Ordering::SeqCst);
  // The child can print its first line before `spawn` returns here, so a fast caller can signal this process before
  // the pid is stored. The handler records such a signal in the pending bits; the drain and the handler forward each
  // bit once, whichever of them clears it.
  let pending = PENDING_SIGNALS.swap(0, Ordering::SeqCst);
  for signal in FORWARDED_SIGNALS {
    if pending & signal_bit(signal) != 0 {
      // SAFETY: `kill` takes two scalars and writes no memory of this process.
      unsafe { libc::kill(pid, signal) };
    }
  }
  Ok(child)
}

/// The pending-signal bit of `signal`. Linux keeps the three forwarded signals below 32.
fn signal_bit(signal: i32) -> i32 {
  1 << (signal - 1)
}

/// Forwards a terminal signal to the command. `compile-run` itself stays alive so the command decides its own end
/// and exit status.
extern "C" fn forward_signal(signal: i32) {
  let bit = signal_bit(signal);
  let mut child = CHILD_PID.load(Ordering::SeqCst);
  if child <= 0 {
    PENDING_SIGNALS.fetch_or(bit, Ordering::SeqCst);
    child = CHILD_PID.load(Ordering::SeqCst);
    if child <= 0 {
      return;
    }
    // The child pid may have been stored after the first read. Only the bit's clearer forwards it, so this cannot
    // duplicate a signal that the spawn path drained at the same time.
    if PENDING_SIGNALS.fetch_and(!bit, Ordering::SeqCst) & bit == 0 {
      return;
    }
  }
  // SAFETY: `kill` takes two scalars and writes no memory of this process.
  unsafe { libc::kill(child, signal) };
}

/// Installs the signal forwarder once. SIGTERM, SIGINT and SIGHUP reach the command; SIGKILL cannot be caught and
/// instead ends the command through the parent-death signal set in `spawn`.
fn install_signal_forwarding() -> Result<(), CliExit> {
  use std::sync::Once;
  static INSTALL: Once = Once::new();
  let mut result = Ok(());
  INSTALL.call_once(|| {
    // SAFETY: a zeroed sigaction is initialized field by field below before it is passed to sigaction.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = forward_signal as *const () as libc::sighandler_t;
    action.sa_flags = libc::SA_RESTART;
    // SAFETY: the mask is valid memory of `action`, and each sigaction call only reads the initialized structure.
    unsafe {
      libc::sigemptyset(&mut action.sa_mask);
      for signal in FORWARDED_SIGNALS {
        if libc::sigaction(signal, &action, std::ptr::null_mut()) != 0 {
          result = Err(io::Error::last_os_error());
          return;
        }
      }
    }
  });
  result.map_err(|error| {
    CliExit::error(format!("cannot install compile-run signal forwarding: {error}"))
  })
}

#[cfg(test)]
mod tests {
  use std::sync::atomic::{AtomicUsize, Ordering};

  use super::*;

  #[test]
  fn a_short_lock_wait_exits_busy_and_names_the_holder() {
    let directory = tempfile::tempdir().expect("the test directory is created");
    let path = directory.path().join("full-compile.lock");
    let mut notices = Vec::new();
    let held = acquire_lock(&path, "session a: compile", Duration::ZERO, &mut notices)
      .expect("the free lock is taken");
    let busy = acquire_lock(&path, "session b: compile", Duration::from_millis(20), &mut notices)
      .expect_err("the held lock is not granted");
    assert_eq!(busy.code, EXIT_BUSY);
    assert!(busy.body["error"].as_str().unwrap().contains("session a: compile"));
    assert!(String::from_utf8(notices).unwrap().contains("session a: compile"));
    drop(held);
    acquire_lock(&path, "session b: compile", Duration::ZERO, &mut Vec::new())
      .expect("the lock is free after the holder drops");
  }

  #[test]
  fn a_space_shortage_clears_idle_slots_once_then_exits_busy_with_both_numbers() {
    let clears = AtomicUsize::new(0);
    let deadline = Instant::now() + Duration::from_millis(20);
    let error = wait_for_space_with(
      18 * compile_queue::space::GIB,
      deadline,
      || Ok(12 * compile_queue::space::GIB),
      || {
        clears.fetch_add(1, Ordering::SeqCst);
        Ok(())
      },
    )
    .expect_err("the space never suffices");
    assert_eq!(error.code, EXIT_BUSY);
    let message = error.body["error"].as_str().unwrap();
    assert!(message.contains("12.0 GiB free"), "{message}");
    assert!(message.contains("18.0 GiB needed"), "{message}");
    assert_eq!(clears.load(Ordering::SeqCst), 1, "the idle slots are tried once");
  }
}

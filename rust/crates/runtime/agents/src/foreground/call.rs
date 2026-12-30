//! The call entry: runs one agent shell command in a call cgroup under its parent cgroup, with a guard unit that
//! ends it at the deadline.
//!
//! The entry stays in its parent cgroup and moves only its child into the call cgroup, so a `cgroup.kill` at the
//! deadline ends the command and leaves the entry alive to report it. The guard starts before the command, and a
//! command that cannot be placed under a guard never runs.

use std::ffi::{CStr, CString};
use std::fmt::{self, Display, Formatter};
use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::time::{Duration, Instant};

use charliebot_core::cgroup::{
  PROCS_FILE_NAME, agents_slice_dir, session_cgroup_path, system_cgroup_base_dir,
};
use charliebot_core::secret_mask::SecretMask;
use charliebot_core::systemd::{CONTROL_BINARY, RUN_BINARY};

use super::deadline::{DEADLINE_EXIT_CODE, deadline_error_text};
use super::exit_notes::{EXIT_NOTES_ENV, ExitNotes};
use super::guard::{CgroupGuardHost, GuardHost};
use super::masked_output::run_masked;

/// The text that opens a launch refusal: the call entry or the hook refused a command before its shell ran it. A tool
/// result that carries this text names a command that never ran.
pub const REFUSAL_MARKER: &str = "charliebot foreground refused: ";

/// The subcommand of the charliebot executable that the guard unit runs: `<executable> foreground-guard --cgroup ...`.
/// The CLI dispatches this name to the guard, so both sides read it from here.
pub const GUARD_SUBCOMMAND: &str = "foreground-guard";

/// The name prefix of each call's cgroup under the session cgroup. Not `charliebot-sess-`, so the session sweep never
/// reads a call directory as a session.
const CALL_DIR_PREFIX: &str = "call-";

/// The name prefix of each call's guard unit.
const GUARD_UNIT_PREFIX: &str = "charliebot-fg-";

/// The session cgroup of the session `session_id` under the delegated cgroup base `base_dir`. The agent runs place
/// their environment variable on this path, and the session cgroup holds it once the spawn creates it.
pub fn session_cgroup_dir(base_dir: &Path, session_id: &str) -> PathBuf {
  session_cgroup_path(&agents_slice_dir(base_dir), session_id)
}

/// The directory a call's cgroup is created in. A launch that names a session cgroup places the call under it, so the
/// session's memory and pids caps hold the call. A launch that names none, such as a round on the improve host, which
/// runs no server, places it under this user's delegated cgroup base, which systemd delegates to the user on every
/// host. The guard ends the call at its deadline in either place.
pub fn call_parent_dir(session_cgroup: Option<PathBuf>) -> PathBuf {
  session_cgroup.unwrap_or_else(system_cgroup_base_dir)
}

/// One foreground call: the command, its deadline, the guard's executable and the parent cgroup that holds the call.
pub struct CallSpec {
  /// The directory the call's cgroup is created in: the session cgroup, or the user's cgroup base when the launch names
  /// none (see [`call_parent_dir`]).
  pub parent: PathBuf,
  /// The shell command, run as `bash -c`.
  pub command: String,
  /// The session this call belongs to, when the caller runs in a session.
  pub session_id: Option<String>,
  /// Seconds until the guard sends SIGTERM.
  pub deadline_secs: u64,
  /// Seconds from SIGTERM to `cgroup.kill`.
  pub stop_secs: u64,
  /// The charliebot executable the guard unit runs as `foreground-guard`.
  pub guard_exe: PathBuf,
  /// The secret values masked out of the command's output.
  pub mask: SecretMask,
}

/// Run the call and return the exit status the agent sees. A command that the deadline ended prints the deadline error
/// text on stderr and returns 143.
pub fn run_call(spec: &CallSpec) -> io::Result<i32> {
  // The clock starts before the guard does: the guard's deadline then never falls before this call's, so a signalled
  // exit past the deadline below is the guard's doing.
  let started = Instant::now();
  let id = call_id()?;
  let call_dir = spec.parent.join(format!("{CALL_DIR_PREFIX}{id}"));
  let unit = format!("{GUARD_UNIT_PREFIX}{id}");
  fs::create_dir(&call_dir).map_err(|error| {
    io::Error::other(format!("cannot create call cgroup {}: {error}", call_dir.display()))
  })?;
  if let Err(error) = start_guard(spec, &unit, &call_dir) {
    return Err(match fs::remove_dir(&call_dir) {
      Ok(()) => error,
      Err(removal) => GuardStartFailure::error(format!(
        "{error}; the call cgroup also could not be removed: {removal}"
      )),
    });
  }
  let mut notes = ExitNotes::open(&id).ok();
  let status = match run_in_call(&spec.command, &call_dir, &spec.mask, notes.as_ref()) {
    Ok(status) => status,
    Err(error) => {
      finish_idle(&unit, &call_dir)?;
      return Err(error);
    }
  };
  let deadline = Duration::from_secs(spec.deadline_secs);
  // The guard signals only after its deadline, which starts after this call's, so a signalled exit past the deadline is
  // the guard's doing.
  if started.elapsed() >= deadline && status.signal().is_some() {
    eprintln!("{}", deadline_error_text(spec.deadline_secs));
    return Ok(DEADLINE_EXIT_CODE);
  }
  finish_idle(&unit, &call_dir)?;
  let code = exit_code(status);
  if code == 0
    && let Some(notes) = notes.as_mut()
    && let Ok(Some(line)) = notes.line()
  {
    // The leading newline keeps the line apart from output that did not end with one.
    eprintln!("\n{line}");
  }
  Ok(code)
}

/// Return the call identifier in a call cgroup directory name.
pub fn call_id_from_cgroup(call_dir: &Path) -> io::Result<&str> {
  call_dir
    .file_name()
    .and_then(|name| name.to_str())
    .and_then(|name| name.strip_prefix(CALL_DIR_PREFIX))
    .filter(|call_id| !call_id.is_empty())
    .ok_or_else(|| io::Error::other(format!("{} does not name a call cgroup", call_dir.display())))
}

/// A random id for one call, as 16 lowercase hex digits.
fn call_id() -> io::Result<String> {
  let mut bytes = [0u8; 8];
  getrandom::fill(&mut bytes)
    .map_err(|error| io::Error::other(format!("cannot draw a call id: {error}")))?;
  Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// A command for `program` that reaches the user manager. Agent processes disable the session bus
/// (`DBUS_SESSION_BUS_ADDRESS=disabled:`). Under that address, `systemd-run --user` and `systemctl --user` fail on the
/// bus and then connect to `$XDG_RUNTIME_DIR/systemd/private` when that socket listens. The call entry is a trusted
/// client: it starts the guard and stops it after the command, so both clients drop the address and reach the manager
/// through its runtime directory. A launch with no runtime directory, such as a round on the improve host, gets the
/// one systemd gives each user, `/run/user/<uid>`; without it `systemd-run --user` finds no bus and the command does
/// not run.
fn user_manager_client(program: &str) -> Command {
  let mut command = Command::new(program);
  command.env_remove("DBUS_SESSION_BUS_ADDRESS");
  if std::env::var_os("XDG_RUNTIME_DIR").is_none_or(|value| value.is_empty()) {
    // SAFETY: getuid reads the process's real user id and cannot fail.
    let uid = unsafe { libc::getuid() };
    command.env("XDG_RUNTIME_DIR", format!("/run/user/{uid}"));
  }
  command
}

/// A guard unit that did not start, so its call did not run. The CLI reports each one to the server, which alerts the
/// host owner after a streak of them.
#[derive(Debug)]
struct GuardStartFailure(String);

impl GuardStartFailure {
  /// The `io::Error` that carries a guard start failure with `message`.
  fn error(message: String) -> io::Error {
    io::Error::other(Self(message))
  }
}

impl Display for GuardStartFailure {
  fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
    formatter.write_str(&self.0)
  }
}

impl std::error::Error for GuardStartFailure {}

/// Whether `error` from [`run_call`] is a guard unit that did not start.
pub fn is_guard_start_failure(error: &io::Error) -> bool {
  error.get_ref().is_some_and(|inner| inner.is::<GuardStartFailure>())
}

/// Start the guard unit that ends the call at its deadline. A unit that does not start is an error, so the command does
/// not run.
fn start_guard(spec: &CallSpec, unit: &str, call_dir: &Path) -> io::Result<()> {
  let mut command = user_manager_client(RUN_BINARY);
  command
    .args(["--user", "--quiet", "--collect"])
    .arg(format!("--unit={unit}"))
    .arg("--")
    .arg(&spec.guard_exe)
    .arg(GUARD_SUBCOMMAND)
    .arg("--cgroup")
    .arg(call_dir)
    .arg("--deadline-secs")
    .arg(spec.deadline_secs.to_string())
    .arg("--stop-secs")
    .arg(spec.stop_secs.to_string());
  if let Some(session_id) = &spec.session_id {
    command.arg("--session-id").arg(session_id);
  }
  let output = command.output().map_err(|error| {
    GuardStartFailure::error(format!(
      "the foreground guard unit {unit} did not start, so the command did not run: {error}"
    ))
  })?;
  if output.status.success() {
    return Ok(());
  }
  Err(GuardStartFailure::error(format!(
    "the foreground guard unit {unit} did not start, so the command did not run: {}",
    String::from_utf8_lossy(&output.stderr).trim()
  )))
}

/// Run `command` as `bash -c` with the child moved into the call cgroup before its exec.
fn run_in_call(
  command: &str,
  call_dir: &Path,
  mask: &SecretMask,
  notes: Option<&ExitNotes>,
) -> io::Result<ExitStatus> {
  let procs = CString::new(call_dir.join(PROCS_FILE_NAME).as_os_str().as_bytes())
    .map_err(|error| io::Error::other(format!("call cgroup path has a NUL byte: {error}")))?;
  let mut child = Command::new("/bin/bash");
  child.arg("-c").arg(command);
  if let Some(notes) = notes {
    child.env(EXIT_NOTES_ENV, notes.env_value());
  } else {
    child.env_remove(EXIT_NOTES_ENV);
  }
  // SAFETY: the closure runs after fork and before exec, and calls only open, write and close on a path that was
  // prepared before the fork.
  unsafe {
    child.pre_exec(move || move_self_into(&procs));
  }
  // The pre-exec move is the step that fails when the caller may not write the common ancestor of its cgroup and the
  // call's; the error names the call cgroup so the refusal says where the command could not go.
  run_masked(child, mask, [libc::STDOUT_FILENO, libc::STDERR_FILENO], |child| {
    child.spawn().map_err(|error| {
      io::Error::new(
        error.kind(),
        format!("cannot start the command in call cgroup {}: {error}", call_dir.display()),
      )
    })
  })
}

/// Write `0` to the calling process's `cgroup.procs`, which moves the caller into that cgroup.
fn move_self_into(procs: &CStr) -> io::Result<()> {
  // SAFETY: `procs` is a valid NUL-terminated path, and the descriptor is closed before the function returns.
  let fd = unsafe { libc::open(procs.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC) };
  if fd < 0 {
    return Err(io::Error::last_os_error());
  }
  // SAFETY: `fd` is open, since the check above returned on a negative value, and `b"0"` is one static byte.
  let written = unsafe { libc::write(fd, b"0".as_ptr().cast(), 1) };
  let error = io::Error::last_os_error();
  // SAFETY: `fd` is the descriptor opened above, and this is its only close, so it is not used afterwards.
  unsafe {
    libc::close(fd);
  }
  if written == 1 { Ok(()) } else { Err(error) }
}

/// After a call that ended before its deadline: when no process is left in the call cgroup, stop the guard and remove the
/// cgroup. A process still in it is a background job the agent did not move out, and the guard ends it at the deadline.
/// The guard ends itself once the cgroup has held a process and emptied, so it may already be gone: a stop that fails
/// on a unit that no longer runs, and a cgroup directory already removed, are not errors.
fn finish_idle(unit: &str, call_dir: &Path) -> io::Result<()> {
  if CgroupGuardHost::new(call_dir).populated()? {
    return Ok(());
  }
  stop_guard(unit)?;
  match fs::remove_dir(call_dir) {
    Ok(()) => Ok(()),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
    Err(error) => Err(error),
  }
}

/// Stop the guard unit of a call that ended before its deadline. A stop that fails while the unit still runs is an
/// error; one that fails on a unit systemd already unloaded is not, because the guard ended on its own.
fn stop_guard(unit: &str) -> io::Result<()> {
  let output = user_manager_client(CONTROL_BINARY).args(["--user", "stop", unit]).output()?;
  if output.status.success() || !guard_active(unit) {
    return Ok(());
  }
  Err(io::Error::other(format!(
    "cannot stop the foreground guard unit {unit}: {}",
    String::from_utf8_lossy(&output.stderr).trim()
  )))
}

/// Whether the guard unit still runs. A unit systemd already unloaded answers no.
fn guard_active(unit: &str) -> bool {
  user_manager_client(CONTROL_BINARY)
    .args(["--user", "is-active", "--quiet", unit])
    .output()
    .is_ok_and(|output| output.status.success())
}

/// The exit status a shell reports: the code, or 128 plus the signal that ended the command.
fn exit_code(status: ExitStatus) -> i32 {
  match (status.code(), status.signal()) {
    (Some(code), _) => code,
    (None, Some(signal)) => 128 + signal,
    (None, None) => 1,
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_call_id_comes_from_the_call_cgroup_name() {
    assert_eq!(
      call_id_from_cgroup(Path::new("/agents/session/call-621454ff068c8756")).unwrap(),
      "621454ff068c8756"
    );
  }
}

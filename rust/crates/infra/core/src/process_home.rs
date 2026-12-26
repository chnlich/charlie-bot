//! Which CharlieBot home a process was started under.
//!
//! A run and the processes it starts inherit `CHARLIEBOT_HOME` from the server that launched them, so the variable a
//! process was started with names its home. A server signals a process only when that variable names the server's own
//! home: a server on a copied or second home then leaves the runs of another home alone. The environment is read from
//! `/proc/<pid>/environ`, which holds the environment at exec, so a live process needs no stored field. A run whose
//! process is gone has no environment to read, so its run record stores the same home path (`RunRecord`'s
//! `charliebot_home`) and [`is_same_home`] compares it. The kernel lays a process's environment out after exec begins,
//! so a live process can read empty, or cut short, for a moment; [`home_owner`] reads it again for a bounded time before
//! it decides.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::home::CHARLIEBOT_HOME_ENV;
use crate::logging::AGENTS_LOG_TARGET;
use crate::proc_identity;

/// How long [`home_owner`] reads again a live process's environment while it is not yet whole. The bound is twice the
/// largest window measured on a build host at eight times its 20 cores: 158 ms, the longest time from a spawn's return
/// to a whole `environ` read of a fresh `sleep`, over 240,000 spawns (three runs gave 117, 148 and 158 ms). At one, two
/// and four times the cores the largest window was 4, 6 and 26 ms.
const EXEC_ENVIRON_WAIT: Duration = Duration::from_millis(320);

/// The pause between two reads of an empty environment within [`EXEC_ENVIRON_WAIT`].
const EXEC_ENVIRON_POLL: Duration = Duration::from_millis(1);

/// The exec-window wait that one sweep over many pids shares. The sweep's total wait is at most [`EXEC_ENVIRON_WAIT`],
/// so a sweep over many unnamed processes does not add the waits up. A pid checked after the window has closed is read
/// once, with no wait.
pub struct ExecWindow {
  deadline: Instant,
}

impl ExecWindow {
  /// A window that closes [`EXEC_ENVIRON_WAIT`] after this call.
  pub fn open() -> Self {
    Self { deadline: Instant::now() + EXEC_ENVIRON_WAIT }
  }
}

/// The home that a process names, relative to the server's own home.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HomeOwner {
  /// The process names the server's home.
  Own,
  /// The process names another home.
  Foreign(PathBuf),
  /// The process names no home: its environment has no `CHARLIEBOT_HOME`, or it stayed unwhole for the window's
  /// [`EXEC_ENVIRON_WAIT`].
  Unnamed,
  /// The process has exited and is not reaped yet. It runs no code, and its pid stays with it until its parent
  /// reaps it, so a signal to it reaches no other process.
  Zombie,
  /// The process no longer exists.
  Gone,
}

impl HomeOwner {
  /// The reason a signal to this process is refused, or `None` when no home refuses it.
  pub fn refusal_reason(&self) -> Option<String> {
    match self {
      Self::Own | Self::Zombie | Self::Gone => None,
      Self::Foreign(home) => Some(format!("started under another home {}", home.display())),
      Self::Unnamed => Some(format!("names no {CHARLIEBOT_HOME_ENV}")),
    }
  }
}

/// Read which home `pid` was started under, comparing against the server's `home`.
///
/// A process that has exited is [`HomeOwner::Gone`], or [`HomeOwner::Zombie`] while it is not
/// reaped: a zombie's environment is empty, so its state is read first. A live process whose
/// environment is not whole may be inside its exec window, so the read repeats until `window`
/// closes; a kernel thread has no environment and is not waited for. Any other read failure is
/// returned, so an unreadable environment is never taken for a process of the server's home.
///
/// A complete environment is taken as final. A read taken just after the spawn can show the parent's environment,
/// which is complete, so that process is named by its parent's environment.
pub fn home_owner(pid: u32, home: &Path, window: &ExecWindow) -> io::Result<HomeOwner> {
  home_owner_reading(pid, home, window, read_proc_environ)
}

/// [`home_owner`] with each read of the environment made by `read_environ`, so a test decides where a read falls.
fn home_owner_reading(
  pid: u32,
  home: &Path,
  window: &ExecWindow,
  mut read_environ: impl FnMut(u32) -> io::Result<Vec<u8>>,
) -> io::Result<HomeOwner> {
  loop {
    let stat = match proc_identity::read_stat_text(pid) {
      Ok(stat) => stat,
      Err(error) if proc_identity::is_process_gone(&error) => return Ok(HomeOwner::Gone),
      Err(error) => return Err(error),
    };
    let fields = proc_identity::parse_stat_fields(&stat)
      .map_err(|error| io::Error::new(ErrorKind::InvalidData, error.to_string()))?;
    if fields.has_ended() {
      return Ok(HomeOwner::Zombie);
    }
    let environ = match read_environ(pid) {
      Ok(environ) => environ,
      Err(error) if proc_identity::is_process_gone(&error) => return Ok(HomeOwner::Gone),
      Err(error) => return Err(error),
    };
    if !is_complete_environ(&environ) {
      if !fields.kernel_thread && Instant::now() < window.deadline {
        std::thread::sleep(EXEC_ENVIRON_POLL);
        continue;
      }
      return Ok(HomeOwner::Unnamed);
    }
    let Some(named) = named_home(&environ) else { return Ok(HomeOwner::Unnamed) };
    return owner_of_named_home(named, home);
  }
}

/// The environment of `pid` as the kernel shows it now.
fn read_proc_environ(pid: u32) -> io::Result<Vec<u8>> {
  fs::read(format!("/proc/{pid}/environ"))
}

/// Whether a read of `/proc/<pid>/environ` is a whole environment. The kernel ends each `NAME=value` entry with a NUL
/// byte, so a read that is empty or ends short of a NUL was taken while the kernel was still laying the environment
/// out.
fn is_complete_environ(environ: &[u8]) -> bool {
  environ.last() == Some(&0)
}

/// The value of `CHARLIEBOT_HOME` in an environment that holds `NAME=value` entries, or `None` when none names it.
fn named_home(environ: &[u8]) -> Option<&[u8]> {
  let prefix = format!("{CHARLIEBOT_HOME_ENV}=");
  environ.split(|byte| *byte == 0).find_map(|entry| entry.strip_prefix(prefix.as_bytes()))
}

/// Compares the home a process names with the server's `home`.
fn owner_of_named_home(named: &[u8], home: &Path) -> io::Result<HomeOwner> {
  let named_home = Path::new(OsStr::from_bytes(named));
  if is_same_home(named_home, home)? {
    Ok(HomeOwner::Own)
  } else {
    Ok(HomeOwner::Foreign(named_home.to_path_buf()))
  }
}

/// Whether `named` and `home` are one directory. Equal paths are one home without a syscall. Otherwise both are resolved
/// through their symlinks, so a home reached through a link and the link's target are the same home. A path that does
/// not exist names no directory: a process that names a removed home is foreign, and so is any process while the
/// server's home is not on disk.
pub fn is_same_home(named: &Path, home: &Path) -> io::Result<bool> {
  if named == home {
    return Ok(true);
  }
  let (Some(named), Some(home)) = (resolve_existing(named)?, resolve_existing(home)?) else {
    return Ok(false);
  };
  Ok(named == home)
}

/// The path with its symlinks resolved, or `None` when nothing exists at the path.
fn resolve_existing(path: &Path) -> io::Result<Option<PathBuf>> {
  match fs::canonicalize(path) {
    Ok(resolved) => Ok(Some(resolved)),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
    Err(error) => Err(error),
  }
}

/// Whether the server may signal `pid`: true only when the process names the server's `home`.
///
/// A process that another home or no home owns is logged once with its pid, the reason and the call site (`site`), and
/// is left running. A zombie is signalled: the signal reaches nothing, and the pid stays listed by its cgroup until the
/// zombie is reaped, so the caller's read-back still reports it. A process that no longer exists is not signalled.
pub fn may_signal(pid: u32, home: &Path, site: &'static str) -> io::Result<bool> {
  may_signal_within(pid, home, site, &ExecWindow::open())
}

/// [`may_signal`] for one pid of a sweep. The wait for an empty environment is taken from `window`, which the sweep
/// opens once for all its pids.
pub fn may_signal_within(
  pid: u32,
  home: &Path,
  site: &'static str,
  window: &ExecWindow,
) -> io::Result<bool> {
  let owner = owner_or_refusal(pid, home, site, window)?;
  Ok(matches!(owner, Some(HomeOwner::Own | HomeOwner::Zombie)))
}

/// Whether `pid` is proven to be of the server's `home`: true only when its environment names it. A caller that acts on
/// more than the pid, such as a sweep that removes the profile a browser names, asks this. A zombie passes
/// [`may_signal`] because a signal to it reaches nothing, but it shows no home, so it proves nothing about what it
/// left behind. A refusal is logged as [`may_signal`] logs it.
pub fn is_proven_own(pid: u32, home: &Path, site: &'static str) -> io::Result<bool> {
  Ok(owner_or_refusal(pid, home, site, &ExecWindow::open())? == Some(HomeOwner::Own))
}

/// The home of `pid`, with each refusal logged. `None` when the environment is unreadable.
fn owner_or_refusal(
  pid: u32,
  home: &Path,
  site: &'static str,
  window: &ExecWindow,
) -> io::Result<Option<HomeOwner>> {
  let owner = match home_owner(pid, home, window) {
    Ok(owner) => owner,
    Err(error) if error.kind() == ErrorKind::PermissionDenied => {
      tracing::warn!(
        target: AGENTS_LOG_TARGET,
        pid,
        site,
        reason = "its environment is unreadable, so its home is not proven",
        "signal_refused_unproven_home"
      );
      return Ok(None);
    }
    Err(error) => return Err(error),
  };
  if let Some(reason) = owner.refusal_reason() {
    tracing::warn!(target: AGENTS_LOG_TARGET, pid, site, reason = %reason, "signal_refused_other_home");
  }
  Ok(Some(owner))
}

#[cfg(test)]
mod tests {
  use std::process::{Child, ChildStdin, Command, Stdio};
  use std::time::{Duration, Instant};

  use super::*;

  /// The owner of `pid` with a window of its own, which is how one check of one process reads it.
  fn owner_of(pid: u32, home: &Path) -> io::Result<HomeOwner> {
    home_owner(pid, home, &ExecWindow::open())
  }

  /// Set on every stand-in, so that a read of its environment shows its exec-time environment.
  const MARK: &str = "CHARLIEBOT_PROCESS_HOME_TEST_STAND";

  /// A stand-in `sleep` that is killed when the test ends, even when an assertion fails first.
  struct Stand(Child);

  impl Drop for Stand {
    fn drop(&mut self) {
      if let Err(error) = self.0.kill() {
        eprintln!("the stand-in process could not be killed: {error}");
      }
      if let Err(error) = self.0.wait() {
        eprintln!("the stand-in process could not be reaped: {error}");
      }
    }
  }

  /// A stand-in started with `home` as its `CHARLIEBOT_HOME`, or with none.
  ///
  /// The kernel lays out a new process's environment after `spawn` returns, so the stand-in is returned only once its
  /// environment shows the marker. A read before that can see the parent's environment.
  fn stand_started_under(home: Option<&Path>) -> io::Result<Stand> {
    let mut command = Command::new("/bin/sleep");
    command.arg("30").env_remove(CHARLIEBOT_HOME_ENV).env(MARK, "1");
    if let Some(home) = home {
      command.env(CHARLIEBOT_HOME_ENV, home);
    }
    let stand = Stand(command.spawn()?);
    wait_for_exec_environment(stand.0.id())?;
    Ok(stand)
  }

  fn wait_for_exec_environment(pid: u32) -> io::Result<()> {
    let marker = format!("{MARK}=1");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
      let environ = fs::read(format!("/proc/{pid}/environ"))?;
      if environ.split(|byte| *byte == 0).any(|entry| entry == marker.as_bytes()) {
        return Ok(());
      }
      if Instant::now() >= deadline {
        return Err(io::Error::new(
          io::ErrorKind::TimedOut,
          format!("pid {pid} never showed its exec environment"),
        ));
      }
      std::thread::sleep(Duration::from_millis(5));
    }
  }

  /// A stand-in that blocks in `read` until its standard input is written; then it execs `env`, which execs `sleep`
  /// with `home` as its `CHARLIEBOT_HOME`. `unset PWD` keeps the `PWD` that `sh` exports out of the `env` stage. A read
  /// taken just after the spawn can show the parent's environment instead of an empty one, so a test that needs an
  /// empty first read injects that read.
  fn stand_awaiting_exec(home: &Path) -> io::Result<(Stand, ChildStdin)> {
    let mut child = Command::new("/bin/sh")
      .arg("-c")
      .arg(r#"read _; unset PWD; exec /usr/bin/env "$0" /bin/sleep 30"#)
      .arg(format!("{CHARLIEBOT_HOME_ENV}={}", home.display()))
      .env_clear()
      .stdin(Stdio::piped())
      .spawn()?;
    let release = child.stdin.take().expect("the stand-in's standard input is piped");
    Ok((Stand(child), release))
  }

  #[test]
  fn a_process_that_names_the_server_home_is_its_own() -> io::Result<()> {
    let home = tempfile::tempdir()?;
    let stand = stand_started_under(Some(home.path()))?;
    let pid = stand.0.id();
    assert_eq!(owner_of(pid, home.path())?, HomeOwner::Own);
    assert!(may_signal(pid, home.path(), "test")?);
    Ok(())
  }

  #[test]
  fn a_process_that_names_another_home_is_foreign_and_not_signalled() -> io::Result<()> {
    let server_home = tempfile::tempdir()?;
    let other_home = tempfile::tempdir()?;
    let stand = stand_started_under(Some(other_home.path()))?;
    let pid = stand.0.id();
    assert_eq!(
      owner_of(pid, server_home.path())?,
      HomeOwner::Foreign(other_home.path().to_path_buf())
    );
    assert!(!may_signal(pid, server_home.path(), "test")?);
    Ok(())
  }

  #[test]
  fn a_process_that_names_no_home_is_not_signalled() -> io::Result<()> {
    let home = tempfile::tempdir()?;
    let stand = stand_started_under(None)?;
    let pid = stand.0.id();
    assert_eq!(owner_of(pid, home.path())?, HomeOwner::Unnamed);
    assert!(!may_signal(pid, home.path(), "test")?);
    Ok(())
  }

  #[test]
  fn an_exited_process_is_gone_and_not_signalled() -> io::Result<()> {
    let home = tempfile::tempdir()?;
    let mut stand = stand_started_under(Some(home.path()))?;
    let pid = stand.0.id();
    stand.0.kill()?;
    stand.0.wait()?;
    assert_eq!(owner_of(pid, home.path())?, HomeOwner::Gone);
    assert!(!may_signal(pid, home.path(), "test")?);
    Ok(())
  }

  #[test]
  fn a_home_named_through_a_symlink_is_the_same_home_as_its_target() -> io::Result<()> {
    let target = tempfile::tempdir()?;
    let links = tempfile::tempdir()?;
    let link = links.path().join("home");
    std::os::unix::fs::symlink(target.path(), &link)?;
    let named_through_link = stand_started_under(Some(link.as_path()))?;
    assert_eq!(owner_of(named_through_link.0.id(), target.path())?, HomeOwner::Own);
    let named_target = stand_started_under(Some(target.path()))?;
    assert_eq!(owner_of(named_target.0.id(), &link)?, HomeOwner::Own);
    Ok(())
  }

  #[test]
  fn a_dangling_symlink_names_no_home_of_this_server() -> io::Result<()> {
    let home = tempfile::tempdir()?;
    let links = tempfile::tempdir()?;
    let dangling = links.path().join("removed-home");
    std::os::unix::fs::symlink(links.path().join("gone"), &dangling)?;
    let stand = stand_started_under(Some(dangling.as_path()))?;
    assert_eq!(owner_of(stand.0.id(), home.path())?, HomeOwner::Foreign(dangling.clone()));
    Ok(())
  }

  /// Waits until `pid` is a zombie: the process has exited and its parent has not reaped it yet.
  fn wait_for_zombie(pid: u32) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
      let stat = proc_identity::read_stat_text(pid)?;
      if proc_identity::parse_stat_fields(&stat).is_ok_and(|fields| fields.state == 'Z') {
        return Ok(());
      }
      if Instant::now() >= deadline {
        return Err(io::Error::new(
          io::ErrorKind::TimedOut,
          format!("pid {pid} never became a zombie"),
        ));
      }
      std::thread::sleep(Duration::from_millis(5));
    }
  }

  #[test]
  fn a_zombie_is_signalled_so_a_cgroup_still_listing_it_reports_it() -> io::Result<()> {
    let home = tempfile::tempdir()?;
    let mut stand = stand_started_under(Some(home.path()))?;
    let pid = stand.0.id();
    stand.0.kill()?;
    wait_for_zombie(pid)?;
    // A zombie's environment is empty, so the owner is read from its state, not from `environ`.
    assert_eq!(owner_of(pid, home.path())?, HomeOwner::Zombie);
    assert!(may_signal(pid, home.path(), "test")?);
    // The drop of `stand` reaps the zombie.
    Ok(())
  }

  #[test]
  fn a_process_whose_environment_reads_empty_in_its_exec_window_is_read_again_until_it_names_its_home()
  -> io::Result<()> {
    let home = tempfile::tempdir()?;
    let stand = stand_started_under(Some(home.path()))?;
    let pid = stand.0.id();
    // The first read stands for a read taken inside the exec window, which reads empty. Every later read is the
    // process's real environment, which names the home. The window is long enough that only its length could end
    // the re-reads early; `a_process_whose_environment_stays_empty_past_the_window_names_no_home` tests that length.
    let window = ExecWindow { deadline: Instant::now() + Duration::from_secs(10) };
    let mut exec_window = true;
    let owner = home_owner_reading(pid, home.path(), &window, |target| {
      if exec_window {
        exec_window = false;
        return Ok(Vec::new());
      }
      read_proc_environ(target)
    })?;
    assert_eq!(owner, HomeOwner::Own);
    assert!(may_signal(pid, home.path(), "test")?);
    Ok(())
  }

  #[test]
  fn a_process_whose_environment_stays_empty_past_the_window_names_no_home() -> io::Result<()> {
    let home = tempfile::tempdir()?;
    // The write end stays open, so the stand-in never execs.
    let (stand, _release) = stand_awaiting_exec(home.path())?;
    let pid = stand.0.id();
    // A short window keeps the test under the unit-time gate. The production window ends the same way, after
    // EXEC_ENVIRON_WAIT.
    let length = Duration::from_millis(30);
    let started = Instant::now();
    let window = ExecWindow { deadline: started + length };
    // Every read is empty, so only the window's end can stop the re-reads.
    let owner = home_owner_reading(pid, home.path(), &window, |_| Ok(Vec::new()))?;
    assert_eq!(owner, HomeOwner::Unnamed);
    assert!(
      started.elapsed() >= length,
      "the empty environment was not read again for the whole window"
    );
    assert!(!may_signal_within(pid, home.path(), "test", &window)?);
    Ok(())
  }
}

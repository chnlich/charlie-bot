//! `charliebot scan-run -- <command> [args]`: runs one heavy scan at a time on a host.
//!
//! A heavy scan reads or walks every session, the home directory or `/`. The command takes a kernel file lock at
//! `$CHARLIEBOT_HOME/run/heavy-scan.lock` and then replaces itself with `<command>`, which inherits the lock's file
//! descriptor. Output, exit code and signals are therefore the command's own, and the kernel frees the lock when the
//! command and every process it left holding the descriptor have ended, however they ended. The lock file's content
//! names the holder for a waiter's message; it is read only while the lock is held. A call that runs inside another
//! `scan-run` command does not wait for itself. `scan-guard` refuses a heavy scan that does not run through here.

use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Read, Seek, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use crate::commands::secret_mask::report_uncovered;
use charliebot_cli_common::args as cli_args;
use charliebot_cli_common::exit::{CliExit, charliebot_home_or_exit};
use charliebot_core::home::RUN_STATE_DIR_NAME;
use charliebot_core::run_token::SESSION_ID_ENV;
use charliebot_core::secret_mask::SecretMask;
use clap::Parser;
use nix::errno::Errno;
use nix::fcntl::{FcntlArg, FdFlag, Flock, FlockArg, fcntl};

/// The exit code of a call that waited [`WAIT_BOUND`] and did not get the lock (`EX_TEMPFAIL`).
pub const EXIT_BUSY: i32 = 75;

/// How long a call waits for the lock.
const WAIT_BOUND: Duration = Duration::from_secs(600);

const POLL: Duration = Duration::from_millis(200);

/// How often a waiting call names the holder again.
const REMINDER: Duration = Duration::from_secs(60);

const LOCK_FILE_NAME: &str = "heavy-scan.lock";

/// Set in the command's environment to the lock path, so a `scan-run` inside it passes.
const HELD_ENV: &str = "CHARLIEBOT_SCAN_LOCK_HELD";

/// The longest command text that the lock file keeps.
const HOLDER_COMMAND_CHARS: usize = 300;

#[derive(Parser)]
#[command(
  name = "scan-run",
  about = "Run a scan of the session store, the home directory or / one at a time on this host",
  after_help = "Waits up to 10 minutes for the running scan, then exits 75."
)]
struct ScanRunCli {
  /// The command and its arguments, after `--`
  #[arg(last = true, required = true)]
  command: Vec<OsString>,
}

pub fn main(args: &[OsString]) -> Result<(), CliExit> {
  let cli: ScanRunCli = cli_args::parse("charliebot scan-run", args);
  let home = charliebot_home_or_exit()?;
  let text = cli.command.iter().map(|word| word.to_string_lossy()).collect::<Vec<_>>().join(" ");
  let lock = acquire(&home, &text)?;
  let mut command = Command::new(&cli.command[0]);
  command.args(&cli.command[1..]).env(HELD_ENV, lock_path(&home));
  if let Some(lock) = &lock {
    // The command keeps the lock: without this the descriptor would close at `exec`.
    fcntl(&**lock, FcntlArg::F_SETFD(FdFlag::empty()))
      .map_err(|error| CliExit::error(format!("cannot pass the scan lock on: {error}")))?;
  }
  let error = command.exec();
  let mut failure =
    CliExit::error(format!("cannot run {}: {error}", cli.command[0].to_string_lossy()));
  failure.code = if error.kind() == ErrorKind::NotFound { 127 } else { 126 };
  Err(failure)
}

/// Takes the host's scan lock for `command`, held until the returned guard drops. `None` when this process already runs
/// inside a `scan-run` that holds it.
pub fn acquire(home: &Path, command: &str) -> Result<Option<Flock<File>>, CliExit> {
  let path = lock_path(home);
  let inside = std::env::var_os(HELD_ENV).is_some_and(|held| held == path.as_os_str());
  let holder = holder_line(home, std::env::var(SESSION_ID_ENV).ok().as_deref(), command);
  acquire_within(&path, &holder, inside, WAIT_BOUND, &mut io::stderr())
}

fn lock_path(home: &Path) -> PathBuf {
  home.join(RUN_STATE_DIR_NAME).join(LOCK_FILE_NAME)
}

/// Who holds the lock, with the stored secret values masked. When the mask cannot load, only the program is named.
fn holder_line(home: &Path, session: Option<&str>, command: &str) -> String {
  let command = match SecretMask::load(home) {
    Ok(mask) => {
      report_uncovered("scan-run", &mask);
      mask.mask_str(command).unwrap_or_else(|| command.to_string())
    }
    Err(_) => command.split_whitespace().next().unwrap_or_default().to_string(),
  };
  let mut command = command.replace('\n', " ");
  if let Some((cut, _)) = command.char_indices().nth(HOLDER_COMMAND_CHARS) {
    command.truncate(cut);
    command.push_str("...");
  }
  format!("session {} (pid {}): {command}", session.unwrap_or("none"), std::process::id())
}

fn acquire_within(
  path: &Path,
  holder: &str,
  inside: bool,
  bound: Duration,
  notices: &mut impl Write,
) -> Result<Option<Flock<File>>, CliExit> {
  let fail = |error: io::Error| CliExit::error(format!("scan lock {}: {error}", path.display()));
  if let Some(parent) = path.parent() {
    std::fs::create_dir_all(parent).map_err(fail)?;
  }
  let mut file = OpenOptions::new()
    .create(true)
    .read(true)
    .write(true)
    .truncate(false)
    .mode(0o600)
    .open(path)
    .map_err(fail)?;
  let started = Instant::now();
  let mut reminded: Option<Instant> = None;
  loop {
    match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
      Ok(mut lock) => {
        lock.set_len(0).map_err(fail)?;
        lock.rewind().map_err(fail)?;
        lock.write_all(holder.as_bytes()).map_err(fail)?;
        return Ok(Some(lock));
      }
      Err((returned, Errno::EWOULDBLOCK)) => file = returned,
      Err((_, errno)) => return Err(fail(errno.into())),
    }
    if inside {
      return Ok(None);
    }
    let mut current = String::new();
    file.rewind().map_err(fail)?;
    file.read_to_string(&mut current).map_err(fail)?;
    if started.elapsed() >= bound {
      let mut busy = CliExit::error(format!(
        "another heavy scan still runs after {} s; it is held by {current}. Run the command again later.",
        bound.as_secs()
      ));
      busy.code = EXIT_BUSY;
      return Err(busy);
    }
    if reminded.is_none_or(|at| at.elapsed() >= REMINDER) {
      // A notice that cannot be written does not stop the wait.
      let _ = writeln!(notices, "scan-run: waiting for the heavy scan held by {current}");
      reminded = Some(Instant::now());
    }
    std::thread::sleep(POLL.min(bound.saturating_sub(started.elapsed())));
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_wait_past_the_bound_exits_busy_and_names_the_holder_and_the_lock_frees_on_drop() {
    let home = tempfile::tempdir().unwrap();
    let path = lock_path(home.path());
    let mut notices = Vec::new();
    let first = acquire_within(&path, "session a: scan", false, Duration::ZERO, &mut notices)
      .unwrap()
      .expect("the free lock is taken at once");

    let bound = Duration::from_millis(20);
    let busy = acquire_within(&path, "session b: scan", false, bound, &mut notices)
      .expect_err("the held lock is not granted");
    assert_eq!(busy.code, EXIT_BUSY);
    assert!(busy.body["error"].as_str().unwrap().contains("session a: scan"));
    assert!(String::from_utf8(notices.clone()).unwrap().contains("session a: scan"));
    let nested = acquire_within(&path, "session a: scan", true, Duration::ZERO, &mut notices);
    assert!(nested.unwrap().is_none(), "a scan inside the holder does not wait for itself");

    drop(first);
    let next = acquire_within(&path, "session b: scan", false, Duration::ZERO, &mut notices);
    assert!(next.unwrap().is_some());
  }

  #[test]
  fn the_holder_line_masks_a_stored_secret() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
      home.path().join("credentials.yaml"),
      "svc:\n  api_key: abcdefghijklmnopqrstuvwx\n",
    )
    .unwrap();
    let line = holder_line(home.path(), Some("s1"), "scan --x=abcdefghijklmnopqrstuvwx");
    assert!(!line.contains("abcdefghijklmnop"), "{line}");
    assert!(line.contains("svc.api_key"), "{line}");
  }
}

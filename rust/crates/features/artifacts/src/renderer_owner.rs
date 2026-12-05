//! The process that owns each headless renderer browser. A renderer's user-data directory is named for its owner's pid
//! and start tick, so the startup orphan sweep ends a renderer only when that owner process is gone.

use std::io::{self, ErrorKind};
use std::path::Path;

use anyhow::Context;
use charliebot_core::proc_identity::{PidStatError, ProcessStat, try_read_pid_stat};

/// The user-data directory prefix of every renderer browser. The owner's pid and start tick follow it, then the random
/// suffix that `tempfile` adds.
pub(crate) const RENDERER_TEMP_PREFIX: &str = "headless-render-";

/// A renderer's owner: the process that launched it, by pid and start tick. The start tick tells the owner from an
/// earlier process that held the same pid.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RendererOwner {
  pub(crate) pid: u32,
  pub(crate) pid_start: String,
}

/// This process, as the owner of the renderers it launches.
pub(crate) fn current_process() -> anyhow::Result<RendererOwner> {
  let pid = std::process::id();
  let stat = try_read_pid_stat(pid).with_context(|| format!("could not read the stat of renderer owner {pid}"))?;
  Ok(RendererOwner { pid, pid_start: stat.pid_start })
}

/// The user-data directory prefix that names `owner`: the renderer prefix, the owner's pid and start tick, and a dash.
pub(crate) fn profile_prefix(owner: &RendererOwner) -> String {
  format!("{RENDERER_TEMP_PREFIX}{}-{}-", owner.pid, owner.pid_start)
}

/// The owner that a renderer profile's directory name holds. `None` when the name holds no owner: it lacks the renderer
/// prefix, or its pid or start tick is not a number.
pub(crate) fn owner_named_by(profile: &Path) -> Option<RendererOwner> {
  let name = profile.file_name()?.to_str()?;
  let (pid, rest) = name.strip_prefix(RENDERER_TEMP_PREFIX)?.split_once('-')?;
  let (pid_start, _random_suffix) = rest.split_once('-')?;
  pid_start.parse::<u64>().ok()?;
  Some(RendererOwner { pid: pid.parse().ok()?, pid_start: pid_start.to_owned() })
}

/// Whether `owner` has ended, so the renderers it named are orphans. Reads the owner's stat file now.
pub(crate) fn is_gone(owner: &RendererOwner) -> anyhow::Result<bool> {
  owner_is_gone_per_read(owner, try_read_pid_stat(owner.pid))
}

/// Whether the owner has ended, given the read of its stat file. It has ended when the file is missing, when the pid
/// holds another start tick (a reused pid), or when the process is a zombie. A refused read leaves the owner unproven,
/// so the owner is not gone and its renderer stays.
fn owner_is_gone_per_read(owner: &RendererOwner, read: Result<ProcessStat, PidStatError>) -> anyhow::Result<bool> {
  match read {
    Ok(stat) => Ok(stat.pid_start != owner.pid_start || matches!(stat.state.as_str(), "Z" | "X")),
    Err(PidStatError::Unreadable(error)) if is_missing_process_error(&error) => Ok(true),
    Err(PidStatError::Unreadable(error)) if error.kind() == ErrorKind::PermissionDenied => {
      tracing::info!(pid = owner.pid, "headless_renderer_owner_unreadable_left_alone");
      Ok(false)
    }
    Err(error) => Err(error).with_context(|| format!("could not read the stat of renderer owner {}", owner.pid)),
  }
}

/// Whether a `/proc` read failed because the process has ended.
pub(crate) fn is_missing_process_error(error: &io::Error) -> bool {
  error.kind() == ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH)
}

#[cfg(test)]
mod tests {
  use std::process::Command;
  use std::thread;
  use std::time::{Duration, Instant};

  use charliebot_core::proc_identity::read_pid_stat;

  use super::*;

  fn owner(pid: u32, pid_start: &str) -> RendererOwner {
    RendererOwner { pid, pid_start: pid_start.to_owned() }
  }

  fn stat(pid_start: &str, state: &str) -> ProcessStat {
    ProcessStat { pid_start: pid_start.to_owned(), state: state.to_owned() }
  }

  /// The owner of a process that the test has started, read while it runs.
  fn owner_of(pid: u32) -> RendererOwner {
    let pid_start = read_pid_stat(pid).expect("the owner process has a stat").pid_start;
    owner(pid, &pid_start)
  }

  #[test]
  fn a_profile_name_holds_its_owners_pid_and_start_tick() {
    let named = owner(4242, "98765");
    let name = format!("{}abc123", profile_prefix(&named));
    assert_eq!(name, "headless-render-4242-98765-abc123");
    assert_eq!(owner_named_by(Path::new(&format!("/tmp/{name}"))), Some(named));
  }

  #[test]
  fn a_name_without_an_owner_holds_none() {
    for name in ["headless-render-abc123", "headless-render-4242-abc-x1", "panel-measure-4242-98765-abc"] {
      assert_eq!(owner_named_by(Path::new(name)), None, "{name}");
    }
  }

  #[test]
  fn an_owner_that_keeps_its_start_tick_and_runs_is_not_gone() {
    assert!(!owner_is_gone_per_read(&owner(7, "100"), Ok(stat("100", "S"))).unwrap());
    assert!(!owner_is_gone_per_read(&owner(7, "100"), Ok(stat("100", "R"))).unwrap());
  }

  #[test]
  fn a_reused_pid_with_another_start_tick_is_gone() {
    assert!(owner_is_gone_per_read(&owner(7, "100"), Ok(stat("101", "S"))).unwrap());
  }

  #[test]
  fn an_exited_owner_not_yet_reaped_is_gone() {
    assert!(owner_is_gone_per_read(&owner(7, "100"), Ok(stat("100", "Z"))).unwrap());
  }

  #[test]
  fn a_missing_owner_stat_is_gone() {
    let missing = PidStatError::Unreadable(io::Error::from(ErrorKind::NotFound));
    assert!(owner_is_gone_per_read(&owner(7, "100"), Err(missing)).unwrap());
  }

  #[test]
  fn a_refused_owner_stat_leaves_the_owner_unproven_and_so_not_gone() {
    let refused = PidStatError::Unreadable(io::Error::from(ErrorKind::PermissionDenied));
    assert!(!owner_is_gone_per_read(&owner(7, "100"), Err(refused)).unwrap());
  }

  #[test]
  #[ignore = "integration"]
  fn the_test_process_owns_a_live_renderer_and_a_reaped_child_does_not() {
    let live = current_process().unwrap();
    assert!(!is_gone(&live).unwrap());
    let mut child = Command::new("sleep").arg("60").spawn().expect("the owner child starts");
    let child_owner = owner_of(child.id());
    assert!(!is_gone(&child_owner).unwrap());
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(is_gone(&child_owner).unwrap(), "a reaped owner is gone");
  }

  #[test]
  #[ignore = "integration"]
  fn a_killed_owner_not_yet_reaped_is_gone() {
    let mut child = Command::new("sleep").arg("60").spawn().expect("the owner child starts");
    let child_owner = owner_of(child.id());
    child.kill().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while try_read_pid_stat(child.id()).is_ok_and(|stat| stat.state != "Z") && Instant::now() < deadline {
      thread::sleep(Duration::from_millis(10));
    }
    assert!(is_gone(&child_owner).unwrap(), "an exited owner is gone before it is reaped");
    child.wait().unwrap();
  }
}

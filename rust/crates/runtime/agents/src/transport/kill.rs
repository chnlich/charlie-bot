//! Process-group shutdown follows a TERM-then-KILL grace period.

use charliebot_core::logging::AGENTS_LOG_TARGET;
use charliebot_core::proc_identity;
use charliebot_core::proc_identity::PidStatError;
use charliebot_core::process_home;
use charliebot_core::runtime_signal;
use std::future::Future;
use std::io;
use std::path::Path;
use std::time::Duration;

use anyhow::Context;
use nix::errno::Errno;
use nix::sys::signal::{self, Signal};
use nix::unistd::{self, Pid};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio::time::error::Elapsed;

use super::identity::{self, ProcessIdentity};

pub use super::spawn::{detach, terminate_child};

pub const KILL_ESCALATION_GRACE: Duration = Duration::from_secs(5);
pub const KILL_ESCALATION_POLL: Duration = Duration::from_millis(200);

/// Signal a process group and log failures without treating an exited group as an error.
pub fn kill_process_group(pid: u32, sig: Signal) -> bool {
  let process = Pid::from_raw(i32::try_from(pid).expect("process id fits pid_t"));
  let group = match unistd::getpgid(Some(process)) {
    Ok(group) => group,
    Err(error)
      if proc_identity::is_process_gone(&io::Error::from(error)) || error == Errno::EPERM =>
    {
      tracing::debug!(target: AGENTS_LOG_TARGET, pid, sig = ?sig, "kill_pg_gone");
      return false;
    }
    Err(error) => {
      tracing::debug!(target: AGENTS_LOG_TARGET, pid, sig = ?sig, error = %error, "kill_pg_failed");
      return false;
    }
  };
  if sig == Signal::SIGTERM {
    runtime_signal::record_sigterm(pid);
  }
  match signal::killpg(group, sig) {
    Ok(()) => true,
    Err(error)
      if proc_identity::is_process_gone(&io::Error::from(error)) || error == Errno::EPERM =>
    {
      tracing::debug!(target: AGENTS_LOG_TARGET, pid, sig = ?sig, "kill_pg_gone");
      false
    }
    Err(error) => {
      tracing::debug!(target: AGENTS_LOG_TARGET, pid, sig = ?sig, error = %error, "kill_pg_failed");
      false
    }
  }
}

/// Signal a process group named by a record, when the process names the server's `home`; see
/// [`process_home::may_signal`]. A process that another home owns is left running.
pub fn kill_owned_process_group(pid: u32, home: &Path, sig: Signal) -> bool {
  match process_home::may_signal(pid, home, "kill_owned_process_group") {
    Ok(true) => kill_process_group(pid, sig),
    Ok(false) => false,
    Err(error) => {
      tracing::error!(target: AGENTS_LOG_TARGET, pid, sig = ?sig, error = %error, "kill_owner_unreadable");
      false
    }
  }
}

/// Verify that the same pinned process still owns a private process group; surface identity-read failures.
pub fn process_group_matches_identity(identity: &ProcessIdentity) -> anyhow::Result<bool> {
  let expected_start =
    identity.pid_start.as_deref().context("process identity has no pinned start time")?;
  let stat = match identity::try_read_pid_stat(identity.pid) {
    Ok(stat) => stat,
    Err(PidStatError::Unreadable(error)) if proc_identity::is_process_gone(&error) => {
      tracing::debug!(target: AGENTS_LOG_TARGET, pid = identity.pid, "kill_pg_identity_gone");
      return Ok(false);
    }
    Err(error) => {
      return Err(
        anyhow::Error::new(error)
          .context(format!("reading process identity for pid {}", identity.pid)),
      );
    }
  };
  if stat.pid_start != expected_start {
    tracing::warn!(target: AGENTS_LOG_TARGET, pid = identity.pid, "kill_pg_identity_changed");
    anyhow::bail!("process identity changed for pid {}", identity.pid);
  }
  if stat.state == "Z" {
    tracing::debug!(target: AGENTS_LOG_TARGET, pid = identity.pid, "kill_pg_identity_gone");
    return Ok(false);
  }
  let process = Pid::from_raw(i32::try_from(identity.pid).expect("process id fits pid_t"));
  match unistd::getpgid(Some(process)) {
    Ok(group) if group == process => Ok(true),
    Ok(_) => anyhow::bail!("pid {} no longer owns its private process group", identity.pid),
    Err(error) if proc_identity::is_process_gone(&io::Error::from(error)) => {
      tracing::debug!(target: AGENTS_LOG_TARGET, pid = identity.pid, "kill_pg_identity_gone");
      Ok(false)
    }
    Err(error) => Err(
      anyhow::Error::from(error).context(format!("reading process group for pid {}", identity.pid)),
    ),
  }
}

/// Signal only the process group of the same pinned, session-leading process that the runner spawned.
pub fn kill_process_group_for_identity(
  identity: &ProcessIdentity,
  sig: Signal,
) -> anyhow::Result<bool> {
  if !process_group_matches_identity(identity)? {
    return Ok(false);
  }
  signal_identified_group(identity, sig)
}

/// Signal the pinned process group of a process record, when the process names the server's `home`. The identity is
/// proved first, then the home; a process another home owns is left running.
pub fn kill_owned_process_group_for_identity(
  identity: &ProcessIdentity,
  home: &Path,
  sig: Signal,
) -> anyhow::Result<bool> {
  if !process_group_matches_identity(identity)?
    || !process_home::may_signal(identity.pid, home, "kill_owned_process_group_for_identity")?
  {
    return Ok(false);
  }
  signal_identified_group(identity, sig)
}

fn signal_identified_group(identity: &ProcessIdentity, sig: Signal) -> anyhow::Result<bool> {
  let group = Pid::from_raw(i32::try_from(identity.pid).expect("process id fits pid_t"));
  if sig == Signal::SIGTERM {
    runtime_signal::record_sigterm(identity.pid);
  }
  match signal::killpg(group, sig) {
    Ok(()) => Ok(true),
    Err(error) if proc_identity::is_process_gone(&io::Error::from(error)) => {
      tracing::debug!(target: AGENTS_LOG_TARGET, pid = identity.pid, sig = ?sig, "kill_pg_gone");
      Ok(false)
    }
    Err(error) => Err(
      anyhow::Error::from(error)
        .context(format!("signalling process group of pid {}", identity.pid)),
    ),
  }
}

/// Whose process a pinned group signal may end: one the server spawned itself, or one a process record names.
#[derive(Clone, Copy)]
pub enum GroupOwner<'a> {
  /// The server spawned the process in this call, so its home is not checked.
  Spawned,
  /// The process was named by a record, and it must name this home.
  Record(&'a Path),
}

/// Signal the pinned process group of `identity`, checking the home first when `owner` is a record.
pub fn kill_group_for_owner(
  identity: &ProcessIdentity,
  owner: GroupOwner<'_>,
  sig: Signal,
) -> anyhow::Result<bool> {
  match owner {
    GroupOwner::Spawned => kill_process_group_for_identity(identity, sig),
    GroupOwner::Record(home) => kill_owned_process_group_for_identity(identity, home, sig),
  }
}

/// Escalate TERM to KILL on the pinned, private process group of a process record, when the process names `home`.
pub async fn kill_owned_group_escalating_for_identity(
  identity: &ProcessIdentity,
  home: &Path,
  mut is_alive: impl FnMut() -> bool,
) -> anyhow::Result<bool> {
  if !is_alive() || !kill_owned_process_group_for_identity(identity, home, Signal::SIGTERM)? {
    return Ok(false);
  }
  let deadline = Instant::now() + KILL_ESCALATION_GRACE;
  while is_alive() && Instant::now() < deadline {
    tokio::time::sleep(KILL_ESCALATION_POLL).await;
  }
  if is_alive() {
    kill_owned_process_group_for_identity(identity, home, Signal::SIGKILL)?;
  }
  Ok(true)
}

/// A SIGTERM to a process record's group when it names `home`, followed by escalation only when the caller's liveness
/// proof still holds after five seconds.
pub async fn kill_owned_group_escalating<F>(pid: u32, home: &Path, mut is_alive: F)
where
  F: FnMut() -> bool,
{
  kill_owned_process_group(pid, home, Signal::SIGTERM);
  let deadline = Instant::now() + KILL_ESCALATION_GRACE;
  while is_alive() && Instant::now() < deadline {
    tokio::time::sleep(KILL_ESCALATION_POLL).await;
  }
  if is_alive() {
    kill_owned_process_group(pid, home, Signal::SIGKILL);
  }
}

/// Await a future and cancel its stderr task on every exit. A timeout kills the process group first.
pub async fn wait_or_kill_group<F, T, U>(
  future: F,
  timeout: Option<Duration>,
  pid: u32,
  stderr_task: JoinHandle<U>,
) -> Result<T, Elapsed>
where
  F: Future<Output = T>,
{
  let result = match timeout {
    Some(limit) => match tokio::time::timeout(limit, future).await {
      Ok(value) => Ok(value),
      Err(error) => {
        kill_process_group(pid, Signal::SIGKILL);
        Err(error)
      }
    },
    None => Ok(future.await),
  };
  stderr_task.abort();
  if let Err(error) = stderr_task.await
    && !error.is_cancelled()
  {
    tracing::warn!(target: AGENTS_LOG_TARGET, pid, error = %error, "backend_stderr_stream_cancel_failed");
  }
  result
}

#[cfg(test)]
mod tests {
  use super::*;

  #[tokio::test]
  async fn wait_without_a_limit_returns_and_cancels_stderr() {
    let stderr = tokio::spawn(async { tokio::time::sleep(Duration::from_secs(60)).await });
    let result = wait_or_kill_group(async { "done" }, None, 1, stderr).await.unwrap();
    assert_eq!(result, "done");
  }

  #[test]
  #[ignore = "integration"]
  fn identity_signal_rejects_stale_and_shared_process_groups() {
    let mut child = std::process::Command::new("/bin/sleep").arg("30").spawn().unwrap();
    let pinned = identity::pin_process_identity(child.id());
    let stale =
      ProcessIdentity { pid: pinned.pid, pid_start: Some("stale-start-tick".to_string()) };
    let stale_result = kill_process_group_for_identity(&stale, Signal::SIGKILL);
    let shared_result = kill_process_group_for_identity(&pinned, Signal::SIGKILL);
    child.kill().unwrap();
    child.wait().unwrap();

    assert!(pinned.pid_start.is_some());
    assert!(stale_result.is_err());
    assert!(shared_result.is_err());
  }
}

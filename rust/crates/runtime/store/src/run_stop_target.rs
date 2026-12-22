//! The check before each signal of a run's stop. A stop signals the run's process only while it is the recorded process
//! and this home owns it, so a process of another home stays running and the run's record stays open.

use std::path::Path;

use charliebot_core::proc_identity;
use charliebot_core::process_home;
use nix::errno::Errno;
use nix::unistd::{Pid, getpgid};

use crate::run_record::RunRecord;
use crate::{StoreError, StoreResult};

/// Where a stop's signal may go, as the run's process stands before the signal.
pub(crate) enum StopTarget {
  /// The process is alive and names this home: it may be signalled.
  Signal,
  /// The process has exited or is a zombie: nothing is signalled, and the run is recorded as interrupted.
  Exited,
  /// The process is alive and another home owns it, or its home cannot be proven: it is left running, and the run's
  /// record stays open.
  Left,
}

/// Checks the run's process before a signal of its stop. The recorded identity is read first. `may_signal` refuses a
/// process of another home and also one that exited after that read, so a refusal reads the identity again to tell an
/// exit from another home's process.
pub(crate) fn stop_target(run: &RunRecord, home: &Path) -> StoreResult<StopTarget> {
  if !validate_stop_identity(run)? {
    return Ok(StopTarget::Exited);
  }
  let pid = run.pid.expect("a launched run has a pid");
  let may_signal = process_home::may_signal(pid, home, "follow_through_stop")
    .map_err(|error| StoreError::new(error.to_string()))?;
  if may_signal {
    return Ok(StopTarget::Signal);
  }
  Ok(if validate_stop_identity(run)? { StopTarget::Left } else { StopTarget::Exited })
}

pub(crate) fn validate_stop_identity(run: &RunRecord) -> StoreResult<bool> {
  let pid = run.pid.expect("a launched run has a pid");
  let Some(stat) = proc_identity::read_pid_stat(pid) else { return Ok(false) };
  if stat.state == "Z" {
    return Ok(false);
  }
  if run.pid_start.as_deref() != Some(stat.pid_start.as_str()) {
    return Err(StoreError::conflict(vec![format!(
      "run {} process identity mismatch: recorded pid_start {:?}, /proc/{pid} reports {:?}",
      run.id, run.pid_start, stat.pid_start
    )]));
  }
  let started_at = run.started_at.ok_or_else(|| {
    StoreError::conflict(vec![format!(
      "run {} has no usable started_at for identity validation",
      run.id
    )])
  })?;
  let boot =
    proc_identity::read_host_boot_time().map_err(|error| StoreError::new(error.to_string()))?;
  if started_at.into_inner() <= boot {
    return Err(StoreError::conflict(vec![format!(
      "run {} started_at predates the current host boot; recorded identity is stale",
      run.id
    )]));
  }
  let raw_pid = i32::try_from(pid).map_err(|error| StoreError::new(error.to_string()))?;
  let process_group = match getpgid(Some(Pid::from_raw(raw_pid))) {
    Ok(process_group) => process_group,
    Err(Errno::ESRCH) => return Ok(false),
    Err(error) => {
      return Err(StoreError::new(format!("reading run {} process group failed: {error}", run.id)));
    }
  };
  if process_group.as_raw() != raw_pid {
    return Err(StoreError::conflict(vec![format!(
      "run {} process group mismatch: run pid {pid}, process group id {}",
      run.id,
      process_group.as_raw()
    )]));
  }
  Ok(true)
}

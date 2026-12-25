//! Verify-on-create for local watch targets. A pid that has ended, is a zombie, or names a launcher would wake its
//! trigger as completed at once, or watch the launcher instead of the job. The check runs before the trigger record is
//! written, so a refused registration leaves no pending file.

use charliebot_core::proc_identity::{self, PidStatError};
use charliebot_store::trigger_files::WatchTarget;

/// The commands that hand their job away and exit or fork from it. A pid named one of these watches the launcher, not
/// the job that it started.
const LAUNCHER_COMMANDS: [&str; 2] = ["setsid", "nohup"];

/// The refusal text for the local watch pids that cannot be watched, or `Ok` when every pid may be watched. Each
/// refusal names its pid and its reason, in the same shape the remote verify uses.
pub(super) fn verify_local_pids(targets: &[WatchTarget]) -> Result<(), String> {
  let bad = targets
    .iter()
    .filter_map(|target| match target {
      WatchTarget::LocalPid { pid, .. } => {
        check_local_pid(*pid).err().map(|reason| format!("{pid} -> {reason}"))
      }
      WatchTarget::RemotePid { .. }
      | WatchTarget::SlurmJob { .. }
      | WatchTarget::Login { .. }
      | WatchTarget::GithubTests { .. } => None,
    })
    .collect::<Vec<_>>();
  if bad.is_empty() {
    Ok(())
  } else {
    Err(format!("verify-on-create failed for local watch target(s): {}", bad.join("; ")))
  }
}

/// The reason one local pid cannot be watched. Every read failure other than a process that has ended is a refusal
/// too, because a target that cannot be inspected cannot be verified.
fn check_local_pid(pid: i64) -> Result<(), String> {
  let pid = u32::try_from(pid).map_err(|_| "invalid pid".to_string())?;
  let stat = match proc_identity::try_read_pid_stat(pid) {
    Ok(stat) => stat,
    Err(PidStatError::Unreadable(error)) if proc_identity::is_process_gone(&error) => {
      return Err("gone".to_string());
    }
    Err(error) => return Err(error.to_string()),
  };
  if stat.state == "Z" {
    return Err("zombie: the process has exited and waits to be reaped".to_string());
  }
  let command = match proc_identity::read_command_name(pid) {
    Ok(command) => command,
    Err(error) if proc_identity::is_process_gone(&error) => return Err("gone".to_string()),
    Err(error) => return Err(format!("the command name cannot be read: {error}")),
  };
  let command = command.trim_end();
  if LAUNCHER_COMMANDS.contains(&command) {
    return Err(format!(
      "launcher: the process is {command}, which hands its job away; watch the job's own pid or start the job with --cmd"
    ));
  }
  Ok(())
}

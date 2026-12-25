//! The end of a cancelled trigger's `--cmd` command.
//!
//! A `--cmd` trigger watches its wrapper, which leads a process group that holds the command. A cancel ends that group,
//! so the command stops with its wake and does not outlive it. The group is signalled only after the PID is checked to
//! still name the wrapper that the trigger recorded: its start tick matches the one taken at launch, its process has not ended,
//! and its command line still carries the launch's exit file. A watch target without an exit file names a process or
//! job that the trigger did not start, so no cancel touches it.
//!
//! The check and the signal are one shell script. `sh` runs it on this host, and the remote shell runs it over ssh.
//!
//! A `--cmd` target whose trigger has no recorded start tick cannot be told apart from another process that took its
//! PID, so nothing is signalled for it. A check that sends no signal decides instead: a wrapper that has ended needs no
//! end, and any other answer refuses the cancel, which then leaves the trigger pending.

use std::fmt::{Display, Formatter};
use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{anyhow, bail};
use charliebot_core::logging::TRIGGERS_LOG_TARGET;
use charliebot_core::proc_identity::ENDED_STATE_LETTERS;
use charliebot_core::shell_word;
use charliebot_store::trigger_files::{PendingTrigger, WatchTarget};

use super::model::{ProbeOutput, SSH_OVERALL_TIMEOUT_SECONDS, SshPurpose, TriggerManager};
use super::probe::run_probe_command;

/// The end check. Its arguments are the wrapper PID, the start tick recorded at launch, and the launch marker. It prints
/// FINISHED when the wrapper has ended, REUSED when the PID now names another process, and KILLED after it
/// signals the wrapper's process group. A failed signal exits non-zero.
static END_COMMAND_SCRIPT: LazyLock<String> = LazyLock::new(|| {
  with_ended_states(
    r#"pid=$1
start=$2
marker=$3
stat=$(sed 's/^.*) //' "/proc/$pid/stat" 2>/dev/null) || { echo FINISHED; exit 0; }
state=$(echo "$stat" | cut -d' ' -f1)
tick=$(echo "$stat" | cut -d' ' -f20)
case $state in [@ENDED@]) echo FINISHED; exit 0;; esac
if [ "$tick" != "$start" ]; then echo REUSED; exit 0; fi
if ! tr '\0' ' ' < "/proc/$pid/cmdline" | grep -q -F -- "$marker"; then echo REUSED; exit 0; fi
kill -s KILL -- "-$pid" && echo KILLED
"#,
  )
});

/// The check of a wrapper that has no recorded start tick. It sends no signal. It prints GONE when the PID has no
/// process or only an ended one, and ALIVE otherwise: a live PID cannot be confirmed as the wrapper without its start tick.
static UNTIMED_WRAPPER_SCRIPT: LazyLock<String> = LazyLock::new(|| {
  with_ended_states(
    r#"pid=$1
stat=$(sed 's/^.*) //' "/proc/$pid/stat" 2>/dev/null) || { echo GONE; exit 0; }
case $(echo "$stat" | cut -d' ' -f1) in [@ENDED@]) echo GONE ;; *) echo ALIVE ;; esac
"#,
  )
});

/// `script` with each `@ENDED@` replaced by [`ENDED_STATE_LETTERS`].
fn with_ended_states(script: &str) -> String {
  script.replace("@ENDED@", ENDED_STATE_LETTERS)
}

/// One `--cmd` wrapper that a cancel ends: its host (None = this host), its PID, the start tick taken at launch, and the
/// launch marker that its command line carries.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct CommandEnd {
  host: Option<String>,
  pid: i64,
  pid_start: String,
  marker: String,
}

/// A `--cmd` wrapper without a recorded start tick is alive, or cannot be checked, so its command cannot be verified.
/// Nothing is signalled for it. The message names the trigger and the wrapper, and why it cannot be verified.
#[derive(Debug)]
pub(super) struct CommandUnverified(String);

impl CommandUnverified {
  fn new(trigger_id: &str, pid: i64, host: Option<&str>, reason: &str) -> Self {
    Self(format!(
      "trigger {trigger_id} watches the --cmd wrapper {pid} on {}, which has no recorded start tick, so its command \
       cannot be verified: {reason}. Nothing was signalled for it.",
      host.unwrap_or("this host")
    ))
  }

  /// The answer to a caller whose cancel was refused before any state change: the trigger stays pending, and the caller
  /// can let the command finish or stop its process.
  pub(super) fn refusal(&self) -> String {
    format!(
      "{} The trigger stays pending and fires when the wrapper ends; let the command finish, or stop that process \
       yourself to fire the trigger now.",
      self.0
    )
  }
}

impl Display for CommandUnverified {
  fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
    f.write_str(&self.0)
  }
}

impl std::error::Error for CommandUnverified {}

/// A cancel whose trigger is cancelled but whose `--cmd` command could not be ended, so the command may still run. The
/// statement names each process that may still run and what the caller can do.
#[derive(Debug)]
pub(super) struct CommandEndFailed(String);

impl CommandEndFailed {
  fn new(trigger_id: &str, failures: &[String]) -> Self {
    Self(format!(
      "trigger {trigger_id} is cancelled, but its --cmd command may still run: {}. Cancel the trigger again to retry the \
       end once the host answers, or stop the process yourself.",
      failures.join("; ")
    ))
  }

  pub(super) fn statement(&self) -> &str {
    &self.0
  }
}

impl Display for CommandEndFailed {
  fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
    f.write_str(&self.0)
  }
}

impl std::error::Error for CommandEndFailed {}

/// The `--cmd` wrapper that a watch target names: its host (None = this host), PID, exit file and start tick.
struct CmdWrapper<'a> {
  host: Option<&'a str>,
  pid: i64,
  exit_file: &'a str,
  pid_start: Option<&'a str>,
}

impl CmdWrapper<'_> {
  fn end(&self, pid_start: &str) -> anyhow::Result<CommandEnd> {
    Ok(CommandEnd {
      host: self.host.map(str::to_string),
      pid: self.pid,
      pid_start: pid_start.to_string(),
      marker: launch_marker(self.exit_file)?,
    })
  }
}

/// The `--cmd` wrappers of a trigger's watch targets, in target order.
fn cmd_wrappers(trigger: &PendingTrigger) -> impl Iterator<Item = CmdWrapper<'_>> {
  trigger.watch_targets.iter().filter_map(|target| match target {
    WatchTarget::LocalPid { pid, exit_file: Some(exit_file), pid_start, .. } => {
      Some(CmdWrapper { host: None, pid: *pid, exit_file, pid_start: pid_start.as_deref() })
    }
    WatchTarget::RemotePid { host, pid, exit_file: Some(exit_file), pid_start, .. } => {
      Some(CmdWrapper { host: Some(host), pid: *pid, exit_file, pid_start: pid_start.as_deref() })
    }
    WatchTarget::LocalPid { .. }
    | WatchTarget::RemotePid { .. }
    | WatchTarget::SlurmJob { .. }
    | WatchTarget::Login { .. }
    | WatchTarget::GithubTests { .. } => None,
  })
}

/// The ends of a trigger's wrappers that carry their start tick. A wrapper without a tick is not in this list.
pub(super) fn timed_command_ends(trigger: &PendingTrigger) -> anyhow::Result<Vec<CommandEnd>> {
  cmd_wrappers(trigger)
    .filter_map(|wrapper| wrapper.pid_start.map(|tick| wrapper.end(tick)))
    .collect()
}

/// The marker of one launch: its launch directory and its exit file name, which the wrapper's command line carries.
fn launch_marker(exit_file: &str) -> anyhow::Result<String> {
  let path = Path::new(exit_file);
  match (path.parent().and_then(Path::file_name), path.file_name()) {
    (Some(dir), Some(file)) => Ok(format!("{}/{}", dir.to_string_lossy(), file.to_string_lossy())),
    _ => bail!("the --cmd exit file {exit_file} names no launch directory"),
  }
}

impl TriggerManager {
  /// The wrappers that a cancel of `trigger` ends. A wrapper without its recorded start tick is not signalled: it needs
  /// no end when the untimed check finds it gone, and otherwise the cancel is refused before any state change.
  pub(super) async fn command_ends(
    &self,
    trigger: &PendingTrigger,
  ) -> anyhow::Result<Vec<CommandEnd>> {
    for wrapper in cmd_wrappers(trigger).filter(|wrapper| wrapper.pid_start.is_none()) {
      self.check_untimed_wrapper(&trigger.id, wrapper.host, wrapper.pid).await?;
    }
    timed_command_ends(trigger)
  }

  /// Checks a wrapper that has no recorded start tick, with no signal. Ok when it has ended. Any other answer, or a
  /// check that fails, is the refusal that the cancel returns.
  async fn check_untimed_wrapper(
    &self,
    trigger_id: &str,
    host: Option<&str>,
    pid: i64,
  ) -> Result<(), CommandUnverified> {
    let answer = match host {
      None => run_local_untimed_check(pid).await,
      Some(host) => {
        self
          .run_remote_ssh(host, &untimed_check_line(pid), trigger_id, SshPurpose::Check)
          .await
          .result
      }
    };
    let reason = match answer {
      Ok(output) => {
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        match (output.status.success(), stdout.as_str()) {
          (true, "GONE") => return Ok(()),
          (true, "ALIVE") => {
            "the process is alive, and without its start tick it is not confirmed as the wrapper"
              .to_string()
          }
          _ => format!("the check answered {stdout:?} and exited with {}", output.status),
        }
      }
      Err(error) => format!("the check failed: {error}"),
    };
    Err(CommandUnverified::new(trigger_id, pid, host, &reason))
  }

  /// Ends each wrapper's process group, one after another. Every wrapper is attempted, so a failure does not leave a later
  /// command running unannounced: the failures are returned together as a `CommandEndFailed` that names each one. Ok
  /// holds whether an end killed a group.
  pub(super) async fn end_command_groups(
    &self,
    trigger_id: &str,
    ends: &[CommandEnd],
  ) -> anyhow::Result<bool> {
    let mut killed = false;
    let mut failures = Vec::new();
    for end in ends {
      let outcome = match &end.host {
        None => run_local_end(end).await,
        Some(host) => self.run_remote_end(host, trigger_id, end).await,
      };
      match outcome {
        Ok(outcome) => {
          killed |= outcome == "killed";
          tracing::info!(
            target: TRIGGERS_LOG_TARGET,
            trigger_id,
            pid = end.pid,
            host = ?end.host,
            outcome,
            "trigger_command_ended"
          );
        }
        Err(error) => {
          let reason = format!("{error:#}");
          tracing::warn!(
            target: TRIGGERS_LOG_TARGET,
            trigger_id,
            pid = end.pid,
            host = ?end.host,
            reason = %reason,
            "trigger_command_end_failed"
          );
          failures.push(reason);
        }
      }
    }
    if failures.is_empty() {
      Ok(killed)
    } else {
      Err(CommandEndFailed::new(trigger_id, &failures).into())
    }
  }

  async fn run_remote_end(
    &self,
    host: &str,
    trigger_id: &str,
    end: &CommandEnd,
  ) -> anyhow::Result<&'static str> {
    let run = self.run_remote_ssh(host, &end_command_line(end), trigger_id, SshPurpose::End).await;
    let output = run
      .result
      .map_err(|error| anyhow!("ssh to {host} failed while ending pid {}: {error}", end.pid))?;
    parse_outcome(end, &output)
  }
}

async fn run_local_end(end: &CommandEnd) -> anyhow::Result<&'static str> {
  let argv = vec![
    "sh".to_string(),
    "-c".to_string(),
    END_COMMAND_SCRIPT.clone(),
    "sh".to_string(),
    end.pid.to_string(),
    end.pid_start.clone(),
    end.marker.clone(),
  ];
  let output =
    run_probe_command(argv, Some(Duration::from_secs(SSH_OVERALL_TIMEOUT_SECONDS)), "sh")
      .await
      .map_err(|error| anyhow!("running the end check for pid {} failed: {error}", end.pid))?;
  parse_outcome(end, &output)
}

/// The check of a wrapper without a start tick, run on this host.
async fn run_local_untimed_check(pid: i64) -> Result<ProbeOutput, String> {
  let argv = vec![
    "sh".to_string(),
    "-c".to_string(),
    UNTIMED_WRAPPER_SCRIPT.clone(),
    "sh".to_string(),
    pid.to_string(),
  ];
  run_probe_command(argv, Some(Duration::from_secs(SSH_OVERALL_TIMEOUT_SECONDS)), "sh").await
}

/// The remote command line of the check of a wrapper without a start tick.
fn untimed_check_line(pid: i64) -> String {
  format!(
    "sh -c {} sh {}",
    shell_word::quoted(&UNTIMED_WRAPPER_SCRIPT),
    shell_word::quoted(&pid.to_string())
  )
}

/// The remote command line of the end check: the script, then its three arguments, each quoted for the remote shell.
pub(super) fn end_command_line(end: &CommandEnd) -> String {
  format!(
    "sh -c {} sh {} {} {}",
    shell_word::quoted(&END_COMMAND_SCRIPT),
    shell_word::quoted(&end.pid.to_string()),
    shell_word::quoted(&end.pid_start),
    shell_word::quoted(&end.marker)
  )
}

/// The outcome word of one end check. Any other answer, or a non-zero exit, is an error that names the wrapper.
fn parse_outcome(end: &CommandEnd, output: &ProbeOutput) -> anyhow::Result<&'static str> {
  let stdout = String::from_utf8_lossy(&output.stdout);
  match (output.status.success(), stdout.trim()) {
    (true, "KILLED") => Ok("killed"),
    (true, "FINISHED") => Ok("finished"),
    (true, "REUSED") => Ok("reused"),
    _ => bail!(
      "ending the --cmd process group of pid {} on {} failed ({}): {}",
      end.pid,
      end.host.as_deref().unwrap_or("this host"),
      output.status,
      String::from_utf8_lossy(&output.stderr).trim()
    ),
  }
}

//! The probes that read a remote target's end: the ssh pid probe, the sacct poll and the remote exit read.

use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime};

use charliebot_core::logging::TRIGGERS_LOG_TARGET;
use charliebot_core::shell_word;
use charliebot_core::ssh::SSH_PROGRAM;
use time::OffsetDateTime;

use super::fire_log::{end_reading_or_warn, seen_gone_only};
use super::model::{
  Finish, LocalPid, PROBE_ALIVE_WORD, PROBE_DEAD_WORD, PidProbeOutcome, ProbeStatus, RemotePid,
  SQUEUE_SECTION_MARKER, SQUEUE_STATUS_PREFIX, SQUEUE_STATUS_SUFFIX, SSH_OVERALL_TIMEOUT_SECONDS,
  SacctReading, SlurmProbe, SshPurpose, SshRun, TriggerManager, failed_watch_end,
};
use super::probe::{
  exit_state_label, pid_readback_command, read_slurm_probe, remote_ssh_argv, run_probe_command,
};
use crate::end_record::{self, EndSource, ExitRead, PidProbeRead, RemoteTargetEnd};

impl TriggerManager {
  pub(super) async fn ssh_probe_pid(
    &self,
    target: &RemotePid,
    trigger_id: &str,
    purpose: SshPurpose,
    remote: &str,
  ) -> PidProbeOutcome {
    self.ssh_probe_pid_with(target, trigger_id, purpose, remote, end_record::pid_probe_read).await
  }

  /// The outcome of one pid ssh: the clock and end lines that the given `read` parser names.
  pub(super) async fn ssh_probe_pid_with(
    &self,
    target: &RemotePid,
    trigger_id: &str,
    purpose: SshPurpose,
    remote: &str,
    read: fn(&str) -> PidProbeRead,
  ) -> PidProbeOutcome {
    let run = self.run_remote_ssh(&target.host, remote, trigger_id, purpose).await;
    let output = match run.result {
      Ok(output) => output,
      Err(error) => return PidProbeOutcome::error(error),
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let raw = format!("{stdout}{stderr}");
    let read = read(&stdout);
    let last_line = stdout.trim().lines().last().unwrap_or_default().trim();
    let status = match last_line {
      PROBE_ALIVE_WORD => ProbeStatus::Alive,
      PROBE_DEAD_WORD => ProbeStatus::Dead,
      _ => {
        let combined = raw.trim();
        let error = if combined.is_empty() {
          format!(
            "ssh exit {}",
            output.status.code().map_or_else(|| "None".to_string(), |code| code.to_string())
          )
        } else {
          combined.to_string()
        };
        return PidProbeOutcome {
          status: ProbeStatus::Error,
          raw: error,
          read,
          local_mid_ns: run.local_mid_ns,
        };
      }
    };
    PidProbeOutcome { status, raw, read, local_mid_ns: run.local_mid_ns }
  }

  /// The confirmation of one pid that the held session reported gone, with the same verdict and end-file read the
  /// fire path takes from an interval probe. The ssh is a readback: the held report is only the trigger for it.
  pub(super) async fn held_readback_pid(
    &self,
    target: &RemotePid,
    trigger_id: &str,
  ) -> PidProbeOutcome {
    // Only a pid-only target has a recorder end file. A `--cmd` target's end is the exit file `remote_finish` reads,
    // so its readback waits for no recorder and stays short.
    let end_file =
      target.exit_file.is_none().then(|| end_record::end_file_word(trigger_id, target.pid));
    let remote = pid_readback_command(target.pid, end_file.as_deref());
    self
      .ssh_probe_pid_with(
        target,
        trigger_id,
        SshPurpose::Readback,
        &remote,
        end_record::pid_readback_read,
      )
      .await
  }

  /// One remote ssh process, run with the `remote_ssh_started` row logged to count ssh processes per wake across
  /// restarts. The local midpoint brackets the whole run, so a readback's offset math measures the same ssh it
  /// reads the remote time from.
  pub(super) async fn run_remote_ssh(
    &self,
    host: &str,
    remote: &str,
    trigger_id: &str,
    purpose: SshPurpose,
  ) -> SshRun {
    let command = match self.ssh_argv(host, remote) {
      Ok(command) => command,
      Err(error) => {
        return SshRun { result: Err(format!("spawn failed: {error}")), local_mid_ns: None };
      }
    };
    tracing::info!(
      target: TRIGGERS_LOG_TARGET,
      trigger_ids = %trigger_id,
      host = %host,
      purpose = %purpose,
      "remote_ssh_started"
    );
    let started = SystemTime::now();
    let result = run_probe_command(
      command,
      Some(Duration::from_secs(SSH_OVERALL_TIMEOUT_SECONDS)),
      SSH_PROGRAM,
    )
    .await;
    let local_mid_ns = end_record::local_midpoint_ns(started, SystemTime::now());
    SshRun { result, local_mid_ns }
  }

  pub(super) fn ssh_argv(&self, host: &str, remote: &str) -> io::Result<Vec<String>> {
    remote_ssh_argv(&self.probe_programs.ssh, self.ssh_control_dir.as_deref(), host, remote)
  }

  /// One Slurm probe's answer, locally or over ssh: the job states and pending reasons it reports. The query
  /// pairs the sacct row that decides a finish with the squeue reason that decides a hold, because sacct reports no
  /// pending reason. The remote ssh also prints the clock and zone lines that convert a terminal row's `End` column.
  /// A remote end readback therefore measures its offset in the ssh that read the end back.
  pub(super) async fn probe_sacct(
    &self,
    job_ids: &[i64],
    trigger_id: &str,
    host: Option<&str>,
    purpose: SshPurpose,
  ) -> SacctReading {
    let ids = job_ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
    let sacct_args =
      format!("-j {ids} -X -n -P --format={}", end_record::SACCT_FORMAT_COLUMNS.join(","));
    let squeue_args = format!("-j {ids} -h -o {}", shell_word::quoted("%A|%T|%r"));
    let script = |sacct: &str, squeue: &str| {
      format!(
        "{sacct} {sacct_args}; s=$?; [ $s -eq 0 ] || exit $s; printf '%s\\n' {marker}; \
         {squeue} {squeue_args}; q=$?; printf '{status_prefix}%s{status_suffix}\\n' \"$q\"; exit 0",
        marker = shell_word::quoted(SQUEUE_SECTION_MARKER),
        status_prefix = SQUEUE_STATUS_PREFIX,
        status_suffix = SQUEUE_STATUS_SUFFIX,
      )
    };
    let (output, local_mid_ns) = match host {
      Some(host) => {
        let remote =
          format!("{}; {}", end_record::SACCT_REMOTE_CLOCK_PREFIX, script("sacct", "squeue"));
        let run = self.run_remote_ssh(host, &remote, trigger_id, purpose).await;
        match run.result {
          Ok(output) => (output, run.local_mid_ns),
          Err(error) => return SacctReading::error(error),
        }
      }
      None => {
        // A local probe resolves squeue beside the configured sacct, so a test or operator path reaches both queries
        // of the one probe.
        let sacct_program = shell_word::quoted(&self.probe_programs.sacct);
        let path_prefix = Path::new(&self.probe_programs.sacct)
          .parent()
          .filter(|dir| !dir.as_os_str().is_empty())
          .map_or_else(String::new, |dir| {
            format!("PATH={}:$PATH; export PATH; ", shell_word::quoted(&dir.to_string_lossy()))
          });
        let command = vec![
          "sh".to_string(),
          "-c".to_string(),
          format!("{path_prefix}{}", script(&sacct_program, "squeue")),
        ];
        match run_probe_command(command, None, "sacct").await {
          Ok(output) => (output, None),
          Err(error) => return SacctReading::error(error),
        }
      }
    };
    if !output.status.success() {
      let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
      tracing::warn!(
        target: TRIGGERS_LOG_TARGET,
        trigger_id,
        host = host.unwrap_or(""),
        returncode = output.status.code().unwrap_or(-1),
        stderr,
        "sacct_probe_nonzero"
      );
      return SacctReading::error(format!(
        "sacct exit {}: {stderr}",
        output.status.code().map_or_else(|| "None".to_string(), |code| code.to_string())
      ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let SlurmProbe { states, reasons } = match read_slurm_probe(&stdout) {
      Ok(parsed) => parsed,
      Err(error) => {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let message = if stderr.is_empty() { error } else { format!("{error}: {stderr}") };
        tracing::warn!(target: TRIGGERS_LOG_TARGET, trigger_id, host = host.unwrap_or(""), %message, "slurm_probe_unreadable");
        return SacctReading::error(message);
      }
    };
    SacctReading {
      states,
      reasons,
      error: None,
      prefix: end_record::sacct_probe_prefix(&stdout),
      local_mid_ns,
    }
  }

  /// One `--cmd` target's exit file read back over ssh: the exit code, the file's mtime as the launch's end
  /// instant, and the date line that measures the offset. A failure is logged and yields no reading. It never
  /// delays or blocks the fire.
  pub(super) async fn remote_exit_read(
    &self,
    target: &RemotePid,
    trigger_id: &str,
  ) -> (ExitRead, Option<i128>) {
    let failed = |read: ExitRead| (read, None);
    let Some(exit_file) = target.exit_file.as_deref() else {
      return failed(ExitRead { code: None, mtime_ns: None, now_ns: None });
    };
    let remote = match end_record::exit_read_command(exit_file) {
      Ok(remote) => remote,
      Err(error) => {
        tracing::debug!(target: TRIGGERS_LOG_TARGET, host = %target.host, error = %error, "ssh_exit_read_failed");
        return failed(ExitRead { code: None, mtime_ns: None, now_ns: None });
      }
    };
    let run = self.run_remote_ssh(&target.host, &remote, trigger_id, SshPurpose::Readback).await;
    let output = match run.result {
      Ok(output) if output.status.success() => output,
      Ok(output) => {
        tracing::debug!(
          target: TRIGGERS_LOG_TARGET,
          host = %target.host,
          returncode = output.status.code().unwrap_or(-1),
          "ssh_exit_read_failed"
        );
        return failed(ExitRead { code: None, mtime_ns: None, now_ns: None });
      }
      Err(error) => {
        tracing::debug!(target: TRIGGERS_LOG_TARGET, host = %target.host, error, "ssh_exit_read_failed");
        return failed(ExitRead { code: None, mtime_ns: None, now_ns: None });
      }
    };
    (end_record::exit_read(&String::from_utf8_lossy(&output.stdout)), run.local_mid_ns)
  }

  /// The label and the end reading one remote target carries once a probe saw it gone. The reading rides the ssh
  /// calls that already exist. A pid-only target's end file is read by the DEAD probe itself, and a `--cmd`
  /// target's mtime by the exit read it pays anyway. A readback failure logs a warning naming the trigger and
  /// leaves the fire untouched.
  pub(super) async fn remote_finish(
    &self,
    target: &RemotePid,
    trigger_id: &str,
    probe: &PidProbeOutcome,
    seen_gone_at: OffsetDateTime,
  ) -> (Finish, RemoteTargetEnd) {
    let base = format!("{}:{}", target.host, target.pid);
    if target.exit_file.is_none() {
      let end = match (probe.read.end_ns, probe.read.now_ns, probe.local_mid_ns) {
        (Some(end_remote_ns), Some(now_ns), Some(local_mid_ns)) => end_reading_or_warn(
          end_remote_ns,
          now_ns,
          local_mid_ns,
          EndSource::EndRecorder,
          seen_gone_at,
          trigger_id,
          &base,
        )
        .unwrap_or_else(|| seen_gone_only(seen_gone_at)),
        (None, _, _) | (_, None, _) | (_, _, None) => {
          tracing::warn!(target: TRIGGERS_LOG_TARGET, trigger_id, target = %base, "remote_end_read_failed");
          seen_gone_only(seen_gone_at)
        }
      };
      return (Finish { label: base, failed: false }, end);
    }
    let (read, local_mid_ns) = self.remote_exit_read(target, trigger_id).await;
    let end = match (read.mtime_ns, read.now_ns, local_mid_ns) {
      (Some(mtime_ns), Some(now_ns), Some(local_mid_ns)) => end_reading_or_warn(
        mtime_ns,
        now_ns,
        local_mid_ns,
        EndSource::ExitFileMtime,
        seen_gone_at,
        trigger_id,
        &base,
      )
      .unwrap_or_else(|| seen_gone_only(seen_gone_at)),
      (None, _, _) | (_, None, _) | (_, _, None) => {
        tracing::warn!(target: TRIGGERS_LOG_TARGET, trigger_id, target = %base, "remote_end_read_failed");
        seen_gone_only(seen_gone_at)
      }
    };
    let failed = failed_watch_end(target.exit_file.as_deref(), read.code.as_deref());
    (
      Finish {
        label: exit_state_label(&base, read.code.as_deref(), target.log.as_deref()),
        failed,
      },
      end,
    )
  }

  pub(super) async fn local_finished_label(
    &self,
    target: &LocalPid,
    gone_at_start: bool,
  ) -> Finish {
    if target.exit_file.is_none() {
      let label = if gone_at_start {
        format!("{} (gone at start)", target.pid)
      } else {
        target.pid.to_string()
      };
      return Finish { label, failed: false };
    }
    let exit_file = target.exit_file.as_deref().expect("an exit file was checked");
    let code = match tokio::fs::read_to_string(exit_file).await {
      Ok(content) => {
        let content = content.trim().to_string();
        (!content.is_empty()).then_some(content)
      }
      Err(error) => {
        tracing::debug!(target: TRIGGERS_LOG_TARGET, exit_file, error = %error, "local_exit_read_failed");
        None
      }
    };
    Finish {
      label: exit_state_label(&target.pid.to_string(), code.as_deref(), target.log.as_deref()),
      failed: failed_watch_end(Some(exit_file), code.as_deref()),
    }
  }
}

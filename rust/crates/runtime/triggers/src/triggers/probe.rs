//! The probes a watched target runs: the ssh and sacct command lines, the SLURM output parser, and the local
//! pidfd and PATH checks.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io;
use std::io::ErrorKind;
use std::os::fd::OwnedFd;
use std::path::Path;
use std::process::Stdio;
#[cfg(test)]
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;

use charliebot_compat::host_auth_page::login_row_id;
use charliebot_core::proc_identity::ENDED_STATE_LETTERS;
use charliebot_core::{ssh, text_repr};
use charliebot_store::trigger_files::WatchTarget;
use tokio::process::Command;
use tokio::time::timeout;

#[cfg(test)]
use super::model::PROGRAM_SEARCHES;
use super::model::{
  PROBE_ALIVE_WORD, PROBE_DEAD_WORD, ProbeOutput, RecorderStart, RemotePid, SQUEUE_SECTION_MARKER,
  SQUEUE_STATUS_PREFIX, SQUEUE_STATUS_SUFFIX, SQUEUE_UNKNOWN_JOB_EXIT, SlurmProbe, SlurmRow,
};
use super::target_labels::{log_suffix, slurm_label};
use crate::end_record::{self};

static PROGRAM_AVAILABILITY: OnceLock<StdMutex<HashMap<String, bool>>> = OnceLock::new();
use crate::held_session::SshArgv;

/// The shell test that a pid has not ended. `kill -0` succeeds for a zombie on Linux, so the state column of `ps`
/// decides too: an ended process's state starts with one of [`ENDED_STATE_LETTERS`]. A missing or unreadable state
/// fails the check.
pub(super) fn not_zombie_test(pid: i64) -> String {
  format!(
    "state=$(ps -o stat= -p {pid} 2>/dev/null) && [ -n \"$state\" ] && [ \"${{state#[{ENDED_STATE_LETTERS}]}}\" = \"$state\" ]"
  )
}

/// The remote command one pid probe runs. The end-recorder start and the end-file readback ride this command, so
/// the probe verdict stays the last stdout line the parser reads and no wake gains an ssh process.
pub(super) fn pid_probe_command(
  target: &RemotePid,
  recorder: Option<&RecorderStart<'_>>,
  end_read: Option<&str>,
) -> String {
  let verdict = format!(
    "kill -0 {pid} 2>&1 && {alive} && echo {PROBE_ALIVE_WORD} || echo {PROBE_DEAD_WORD}",
    pid = target.pid,
    alive = not_zombie_test(target.pid),
  );
  let mut segments = Vec::new();
  if let Some(recorder) = recorder {
    segments.push(end_record::recorder_command(
      target.pid,
      recorder.trigger_id,
      recorder.max_wait_seconds,
    ));
  }
  if let Some(end_file) = end_read {
    segments.push(end_record::probe_read_prefix(end_file));
  }
  segments.push(verdict);
  segments.concat()
}

/// The remote command that reads back a pid the held session reported gone. It carries the same `kill -0` verdict
/// and, for a pid-only target, reads the end file the recorder writes. The recorder polls the pid on its own clock,
/// so the file can trail the held report by about a second. The read waits up to three seconds for it. The two
/// tagged dates bracket that wait, so the offset math keeps the ssh's own midpoint. A `--cmd` target has no recorder
/// file, because its end is the exit file `remote_finish` reads, so its readback carries the verdict alone.
pub(super) fn pid_readback_command(pid: i64, end_file: Option<&str>) -> String {
  let read = end_file.map_or_else(String::new, |end_file| {
    format!(
      "n=0; while [ ! -s {end_file} ] && [ $n -lt 30 ]; do sleep 0.1; n=$((n + 1)); done; \
       cat {end_file} 2>/dev/null; rm -f {end_file}; "
    )
  });
  format!(
    "echo \"{start_tag} $(date +%s.%N)\"; if kill -0 {pid} >/dev/null 2>&1 && {alive}; then echo {PROBE_ALIVE_WORD}; \
     else {read}echo \"{end_tag} $(date +%s.%N)\"; echo {PROBE_DEAD_WORD}; fi",
    start_tag = end_record::READBACK_START_TAG,
    end_tag = end_record::READBACK_END_TAG,
    alive = not_zombie_test(pid),
  )
}

/// The argv of one probe's remote command over the batch-mode ssh that the probes share. The control directory is the
/// process's own unless a test names one.
pub(super) fn remote_ssh_argv(
  program: &str,
  control_dir: Option<&Path>,
  host: &str,
  remote: &str,
) -> io::Result<Vec<String>> {
  let remote_argv = [remote];
  let mut argv = match control_dir {
    Some(directory) => {
      ssh::ensure_control_dir(directory)?;
      ssh::argv(host, &remote_argv, directory)
    }
    None => ssh::ssh_cmd(host, &remote_argv)?,
  };
  argv[0] = program.to_string();
  Ok(argv)
}

/// The argv builder the held sessions use. Each held ssh opens its own connection with `ssh::fresh_argv`, so it depends
/// on no ControlMaster that another process created or owns, and it leaves none for the probes or the CLI to share.
pub(super) fn held_ssh_argv(program: String) -> SshArgv {
  Arc::new(move |host: &str, remote: &str| {
    let mut argv = ssh::fresh_argv(host, &[remote]);
    argv[0] = program.clone();
    Ok(argv)
  })
}

/// Whether a line is a `date +%z` output, `+HHMM` or `-HHMM`. The probe's zone line reads like a signed integer, so
/// the sacct section tells it apart from a job row by this shape alone.
pub(super) fn is_zone_line(line: &str) -> bool {
  let bytes = line.as_bytes();
  bytes.len() == 5 && matches!(bytes[0], b'+' | b'-') && bytes[1..].iter().all(u8::is_ascii_digit)
}

/// The parse of one Slurm probe's output: the sacct rows before the squeue marker, then the squeue rows and the status
/// line that follows them. An unreadable line is an error, not a skipped row, because a dropped pending row would look
/// like a job that simply has not started. An empty section is fine: a query can answer no rows.
pub(super) fn read_slurm_probe(stdout: &str) -> Result<SlurmProbe, String> {
  let mut states = HashMap::new();
  let mut reasons = HashMap::new();
  let mut in_squeue = false;
  let mut status_seen = false;
  for line in stdout.lines() {
    let line = line.trim();
    if line.is_empty() {
      continue;
    }
    if !in_squeue {
      if line == SQUEUE_SECTION_MARKER {
        in_squeue = true;
        continue;
      }
      // A remote probe leads with the epoch line that carries a decimal and the zone line that reads like a signed
      // integer. Neither is a job row, and a job row names four columns.
      if line.split('|').next().is_some_and(|first| first.parse::<i64>().is_err())
        || is_zone_line(line)
      {
        continue;
      }
      let fields = line.split('|').collect::<Vec<_>>();
      let Ok(job_id) = fields[0].parse::<i64>() else {
        continue;
      };
      if fields.len() != end_record::SACCT_FORMAT_COLUMNS.len() {
        return Err(format!(
          "sacct row is not {}: {}",
          end_record::SACCT_FORMAT_COLUMNS.join("|"),
          text_repr::str_repr(line)
        ));
      }
      let end_raw = fields[3].trim();
      let end_raw = (!end_raw.is_empty()).then(|| end_raw.to_string());
      states.insert(
        job_id,
        SlurmRow {
          state: fields[1].trim().to_string(),
          exit_code: fields[2].trim().to_string(),
          end_raw,
        },
      );
      continue;
    }
    if let Some(code) = line
      .strip_prefix(SQUEUE_STATUS_PREFIX)
      .and_then(|rest| rest.strip_suffix(SQUEUE_STATUS_SUFFIX))
    {
      let code = code
        .parse::<i32>()
        .map_err(|_| format!("squeue status is not a number: {}", text_repr::str_repr(line)))?;
      if code != 0 && code != SQUEUE_UNKNOWN_JOB_EXIT {
        return Err(format!("squeue exit {code}"));
      }
      status_seen = true;
      continue;
    }
    if status_seen {
      return Err(format!("squeue row after its status line: {}", text_repr::str_repr(line)));
    }
    let fields = line.split('|').collect::<Vec<_>>();
    let Ok(job_id) = fields[0].parse::<i64>() else {
      return Err(format!("squeue row is not JobID|State|Reason: {}", text_repr::str_repr(line)));
    };
    if fields.len() != 3 {
      return Err(format!("squeue row is not JobID|State|Reason: {}", text_repr::str_repr(line)));
    }
    reasons.insert(job_id, fields[2].trim().to_string());
  }
  if !in_squeue {
    return Err(format!("slurm probe output has no {SQUEUE_SECTION_MARKER} marker"));
  }
  if !status_seen {
    return Err("slurm probe output has no squeue status line".to_string());
  }
  Ok(SlurmProbe { states, reasons })
}

pub(super) async fn run_probe_command(
  argv: Vec<String>,
  deadline: Option<Duration>,
  kind: &str,
) -> Result<ProbeOutput, String> {
  let (program, args) = argv.split_first().expect("probe argv has an executable");
  let mut command = Command::new(program);
  command.args(args).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
  let output = match deadline {
    Some(deadline) => match timeout(deadline, command.output()).await {
      Ok(result) => result.map_err(|error| format!("spawn failed: {error}"))?,
      Err(_) => return Err(format!("{kind} timeout after {}s", deadline.as_secs())),
    },
    None => command.output().await.map_err(|error| format!("spawn failed: {error}"))?,
  };
  Ok(ProbeOutput { stdout: output.stdout, stderr: output.stderr, status: output.status })
}

pub(super) fn program_available(program: &str) -> bool {
  let path = Path::new(program);
  if path.components().count() > 1 {
    return charliebot_core::paths::is_executable(path);
  }
  program_available_on_path(program, charliebot_core::paths::process_path().as_deref())
}

pub(super) fn program_available_on_path(program: &str, paths: Option<&OsStr>) -> bool {
  // The availability answer is a process-wide memo: the first lookup decides it for every later caller.
  let key = program.to_string();
  let cache = PROGRAM_AVAILABILITY.get_or_init(|| StdMutex::new(HashMap::new()));
  let mut cached = cache.lock().expect("program availability cache mutex is not poisoned");
  if let Some(available) = cached.get(&key) {
    return *available;
  }
  #[cfg(test)]
  PROGRAM_SEARCHES.fetch_add(1, Ordering::Relaxed);
  let available =
    paths.is_some_and(|paths| charliebot_core::paths::executable_on_path(program, paths).is_some());
  cached.insert(key, available);
  available
}

pub(super) fn pidfd_available() -> bool {
  open_pidfd(std::process::id() as i64).is_ok()
}

pub(super) fn open_pidfd(pid: i64) -> io::Result<OwnedFd> {
  #[cfg(target_os = "linux")]
  {
    use rustix::process::{Pid, PidfdFlags};
    let raw = libc::pid_t::try_from(pid).map_err(|_| io::Error::from(ErrorKind::InvalidInput))?;
    if raw < 1 {
      // The kernel answers EINVAL for a pid below 1. rustix's `Pid` asserts on a negative pid, so the check comes first.
      return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    let pid = Pid::from_raw(raw).expect("a positive pid is a valid Pid");
    rustix::process::pidfd_open(pid, PidfdFlags::empty()).map_err(io::Error::from)
  }
  #[cfg(not(target_os = "linux"))]
  {
    let _ = pid;
    Err(io::Error::from(ErrorKind::Unsupported))
  }
}

pub(super) fn exit_state_label(pid_label: &str, code: Option<&str>, log: Option<&str>) -> String {
  let state = code.map_or_else(|| "exit file missing".to_string(), |code| format!("exit {code}"));
  format!("{pid_label}: {state}{}", log_suffix(log))
}

/// The still-alive label of one watch target whose group had not answered when a hold ended the wait. The label takes
/// the same shape the wait itself would report for that target.
pub(super) fn target_label(target: &WatchTarget) -> String {
  match target {
    WatchTarget::LocalPid { pid, .. } => pid.to_string(),
    WatchTarget::RemotePid { host, pid, .. } => format!("{host}:{pid}"),
    WatchTarget::SlurmJob { host, job_id } => slurm_label(host.as_deref(), *job_id),
    WatchTarget::Login { name } => login_row_id(name),
    WatchTarget::GithubTests { repo, at } => at.label(repo),
  }
}

/// The targets a held wake does not name as finished or held: their group had not answered, so they still wait.
pub(super) fn unsettled_target_labels(
  targets: &[WatchTarget],
  finished: &[String],
  held: &[String],
) -> Vec<String> {
  let settled = |label: &str| {
    finished.iter().chain(held.iter()).any(|entry| {
      entry
        .strip_prefix(label)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(':') || rest.starts_with(" ("))
    })
  };
  let mut labels = Vec::new();
  for target in targets {
    let label = target_label(target);
    if !settled(&label) && !labels.contains(&label) {
      labels.push(label);
    }
  }
  labels
}

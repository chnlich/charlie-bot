//! The `/proc` scan of the headless renderer's processes: each process's pid, start tick, state, argv and executable
//! name. The orphan sweep and the renderer close read it, so each process is classified from its own `/proc` fields.

use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow};
use charliebot_core::cgroup::CRASHPAD_HANDLER_EXE;
use charliebot_core::proc_identity::{
  CMDLINE_FIELD, PROC_ROOT, is_process_gone, list_process_dirs, parse_stat_fields, process_dir,
  read_cmdline, read_process_executable, read_stat_text,
};

use crate::renderer_owner::RENDERER_TEMP_PREFIX;

/// How long a read waits for a process to leave `execve`.
const EXEC_WAIT: Duration = Duration::from_secs(1);

/// One process the orphan sweep reads from `/proc`.
pub(super) struct ProcessRecord {
  pub(super) pid: u32,
  pub(super) start_time: u64,
  pub(super) state: char,
  /// The executable file name, read when argv names a renderer profile or a crashpad handler. `None` when that read
  /// was refused, and the argv decides the process's role instead.
  pub(super) exe_name: Option<String>,
  pub(super) argv: Vec<String>,
}

/// One pass over `/proc`: the records it read, and the pids whose `/proc` fields refused permission.
pub(super) struct ProcessScan {
  pub(super) records: Vec<ProcessRecord>,
  pub(super) refused: BTreeSet<u32>,
}

/// One read of `/proc/<pid>`.
pub(super) enum ProcessRead {
  /// The process has no command line outside `execve`, or it exited during the read.
  Gone,
  /// A `/proc` field refused permission, so the process cannot be classified from this read.
  Refused,
  Record(ProcessRecord),
}

/// One pass over `/proc`. A process that vanishes mid-scan is skipped, a refused field is recorded, and any other read
/// error stops the scan.
pub(super) fn read_process_scan() -> anyhow::Result<ProcessScan> {
  let entries = list_process_dirs(Path::new(PROC_ROOT)).context("could not list /proc")?;
  let mut scan = ProcessScan { records: Vec::new(), refused: BTreeSet::new() };
  for entry in entries {
    let (pid, _) = entry.context("could not read a /proc directory entry")?;
    match read_process_record(pid) {
      Ok(ProcessRead::Record(process)) => scan.records.push(process),
      Ok(ProcessRead::Gone) => {
        tracing::debug!(pid, "headless_renderer_process_disappeared_during_scan")
      }
      Ok(ProcessRead::Refused) => {
        scan.refused.insert(pid);
      }
      Err(error) => {
        tracing::error!(pid, error = format!("{error:#}"), "headless_renderer_process_read_failed");
        return Err(error).with_context(|| format!("could not inspect process {pid}"));
      }
    }
  }
  Ok(scan)
}

/// The outcome of a failed `/proc/<pid>/<field>` read: a vanished process is gone, a refused field is the caller's
/// to skip, and any other failure is an error.
fn field_read_failure(pid: u32, field: &str, error: std::io::Error) -> anyhow::Result<ProcessRead> {
  if is_process_gone(&error) {
    Ok(ProcessRead::Gone)
  } else if error.kind() == ErrorKind::PermissionDenied {
    Ok(ProcessRead::Refused)
  } else {
    Err(error).with_context(|| format!("could not read /proc/{pid}/{field}"))
  }
}

/// Whether the sweep reads the executable name for this argv: a renderer profile, or a crashpad handler by argv0.
pub(super) fn exe_name_needed(argv: &[String]) -> bool {
  let argv0_name = argv
    .first()
    .and_then(|argument| Path::new(argument).file_name())
    .and_then(|name| name.to_str());
  argv.iter().any(|argument| argument.contains(RENDERER_TEMP_PREFIX))
    || argv0_name == Some(CRASHPAD_HANDLER_EXE)
}

pub(super) fn read_process_record(pid: u32) -> anyhow::Result<ProcessRead> {
  let deadline = Instant::now() + EXEC_WAIT;
  // A process inside `execve` has no command line yet. A read that took it for an ended process would let a close or a
  // sweep pass over a renderer process. The memory size in `stat` can read 0 there too, so the task's flags decide.
  let argv_raw = loop {
    let argv = match read_cmdline(&process_dir(pid)) {
      Ok(argv) => argv,
      Err(error) => return field_read_failure(pid, CMDLINE_FIELD, error),
    };
    if !argv.is_empty() {
      break argv;
    }
    let stat = match read_stat_text(pid) {
      Ok(stat) => stat,
      Err(error) => return field_read_failure(pid, "stat", error),
    };
    let fields = parse_stat_fields(&stat).map_err(|error| anyhow!("/proc/{pid}/stat {error}"))?;
    if fields.has_ended() || fields.exiting || fields.kernel_thread {
      return Ok(ProcessRead::Gone);
    }
    if Instant::now() >= deadline {
      tracing::warn!(pid, "headless_renderer_process_command_line_stayed_empty");
      return Ok(ProcessRead::Gone);
    }
    thread::sleep(Duration::from_millis(1));
  };
  // Chrome rewrites its argv into one space-joined string, so each NUL-separated part splits on spaces too.
  let mut argv = Vec::new();
  for part in argv_raw.split(|byte| *byte == 0) {
    if part.is_empty() {
      continue;
    }
    let argument_text = String::from_utf8_lossy(part);
    let arguments = argument_text.split(' ').filter(|argument| !argument.is_empty());
    for argument in arguments {
      argv.push(argument.to_owned());
    }
  }
  let exe_name = if exe_name_needed(&argv) {
    match read_process_executable(pid) {
      Ok(exe) => Some(
        exe
          .file_name()
          .and_then(|name| name.to_str())
          .ok_or_else(|| anyhow!("/proc/{pid}/exe has no UTF-8 file name"))?
          .to_owned(),
      ),
      // A non-dumpable process, such as a Chrome crashpad handler, refuses this read to a non-root reader. Its argv
      // then decides its role.
      Err(error) if error.kind() == ErrorKind::PermissionDenied => None,
      Err(error) if is_process_gone(&error) => return Ok(ProcessRead::Gone),
      Err(error) => return Err(error).with_context(|| format!("could not read /proc/{pid}/exe")),
    }
  } else {
    None
  };
  let stat = match read_stat_text(pid) {
    Ok(stat) => stat,
    Err(error) => return field_read_failure(pid, "stat", error),
  };
  let fields = parse_stat_fields(&stat).map_err(|error| anyhow!("/proc/{pid}/stat {error}"))?;
  let record =
    ProcessRecord { pid, start_time: fields.start_tick, state: fields.state, exe_name, argv };
  Ok(ProcessRead::Record(record))
}

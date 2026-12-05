use std::collections::{BTreeMap, HashSet};
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use charliebot_core::{paths, proc_identity};

type ProcessPaths = Vec<(u32, Vec<PathBuf>)>;

/// Why the guard cannot inspect a process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unreadable {
  /// Another user's process, whose links the guard never reads.
  OtherUser,
  /// A same-uid process whose link, fd table or map read the kernel's access check denied. `errno` names the first
  /// denial, `EACCES` or `EPERM`, and `comm` is the process's command name.
  Withheld { comm: String, errno: &'static str },
}

/// The processes the guard cannot inspect, by pid.
pub type UnreadableProcesses = BTreeMap<u32, Unreadable>;

/// Paths held by processes the guard can read, plus the processes it cannot inspect: other users' processes and
/// same-uid processes whose links the kernel withholds. Any other read failure is fatal.
pub(crate) fn in_use_paths(
  candidates: &[PathBuf],
  proc_root: &Path,
) -> Result<(HashSet<PathBuf>, UnreadableProcesses)> {
  let (processes, unreadable, failed) = process_paths(proc_root)?;
  if !failed.is_empty() {
    let mut pids: Vec<u32> = failed.into_iter().collect();
    pids.sort_unstable();
    let pids = pids.iter().map(u32::to_string).collect::<Vec<_>>().join(", ");
    bail!("could not read open paths for process ids: {pids}");
  }
  let mut used = HashSet::new();
  for candidate in candidates {
    let resolved_candidate = paths::realpath(candidate);
    if processes
      .iter()
      .flat_map(|(_pid, process_paths)| process_paths)
      .any(|process_path| process_path == &resolved_candidate || process_path.starts_with(&resolved_candidate))
    {
      used.insert(candidate.clone());
    }
  }
  Ok((used, unreadable))
}

fn process_paths(proc_root: &Path) -> Result<(ProcessPaths, UnreadableProcesses, HashSet<u32>)> {
  let process_dirs = proc_identity::list_process_dirs(proc_root)
    .with_context(|| format!("reading process root {}", proc_root.display()))?
    .collect::<std::io::Result<Vec<_>>>()
    .with_context(|| format!("reading process entry in {}", proc_root.display()))?;
  // SAFETY: `getuid` takes no arguments, reads no memory and cannot fail, so no precondition can be violated.
  let own_uid = unsafe { libc::getuid() };
  let mut processes = Vec::new();
  let mut unreadable = UnreadableProcesses::new();
  let mut failed = HashSet::new();
  for (pid, process_dir) in process_dirs {
    let process_uid = match proc_identity::process_dir_uid(&process_dir) {
      Ok(uid) => uid,
      Err(error) if process_gone(&error) => continue,
      Err(_) => {
        failed.insert(pid);
        continue;
      }
    };
    if process_uid != own_uid {
      // The plan accepts that this guard cannot inspect other users' processes.
      unreadable.insert(pid, Unreadable::OtherUser);
      continue;
    }
    let mut failures = ReadFailures::default();
    let mut resolved = Vec::new();
    let mut cwd = None;
    for link in [proc_identity::CWD_LINK, proc_identity::ROOT_LINK, proc_identity::EXE_LINK] {
      match link_path(proc_identity::read_link_target(&process_dir, link)) {
        Ok(Some(target)) => {
          if link == proc_identity::CWD_LINK {
            cwd = Some(target.clone());
          }
          resolved.push(target);
        }
        Ok(None) => {}
        Err(error) => failures.record(&error),
      }
    }
    let fd_targets = match proc_identity::read_fd_targets(&process_dir) {
      Ok(targets) => targets,
      Err(error) if process_gone(&error) => Vec::new(),
      Err(error) => {
        failures.record(&error);
        Vec::new()
      }
    };
    for target in fd_targets {
      match link_path(target) {
        Ok(Some(path)) => resolved.push(path),
        Ok(None) => {}
        Err(error) => failures.record(&error),
      }
    }
    match maps_paths(proc_identity::read_maps(&process_dir)) {
      Ok(paths) => resolved.extend(paths),
      Err(error) => failures.record(&error),
    }
    let cmdline = match proc_identity::read_cmdline(&process_dir) {
      Ok(cmdline) => cmdline,
      Err(error) if process_gone(&error) => Vec::new(),
      Err(_) => {
        // The command line is not one of the withheld reads, so any failure to read it stops the run.
        failures.failed = true;
        Vec::new()
      }
    };
    resolved.extend(cmdline_paths(&cmdline, cwd.as_deref()));
    if failures.failed {
      failed.insert(pid);
    }
    if let Some(errno) = failures.withheld {
      // The kernel withholds this process's links, as it does another user's: it is unreadable, and the paths it still
      // names stay in use. A process that ended after the denial holds nothing and is not named.
      match proc_identity::read_comm(&process_dir) {
        Ok(comm) => {
          let comm = String::from_utf8_lossy(&comm).trim_end().to_string();
          unreadable.insert(pid, Unreadable::Withheld { comm, errno });
        }
        Err(error) if process_gone(&error) => {}
        Err(_) => {
          failed.insert(pid);
        }
      }
    }
    processes.push((pid, resolved));
  }
  Ok((processes, unreadable, failed))
}

/// The path that a kernel-reported target names: the target without the kernel's ` (deleted)` marker, resolved
/// through its symlinks. `None` for a relative target, which names no path without the process's own directory.
fn reported_path(target: &[u8]) -> Option<PathBuf> {
  let path = PathBuf::from(std::ffi::OsString::from_vec(strip_deleted(target).to_vec()));
  path.is_absolute().then(|| paths::realpath(&path))
}

/// `target` without the ` (deleted)` marker that the kernel appends to a proc link and to a mapping pathname once
/// the file is unlinked. An argument in `cmdline` is the raw argv bytes, so it never carries the marker.
fn strip_deleted(target: &[u8]) -> &[u8] {
  target.strip_suffix(b" (deleted)").unwrap_or(target)
}

/// What the failed reads of one same-uid process say about it. Ended-process errors are not recorded.
#[derive(Default)]
struct ReadFailures {
  /// The errno of the first link, fd table or map read that the kernel's access check denied: the process is withheld,
  /// as another user's is.
  withheld: Option<&'static str>,
  /// A read that failed for any other reason: the run stops.
  failed: bool,
}

impl ReadFailures {
  /// Records one failed read that is not a process that has ended.
  fn record(&mut self, error: &io::Error) {
    match access_denial(error) {
      Some(errno) => {
        if self.withheld.is_none() {
          self.withheld = Some(errno);
        }
      }
      None => self.failed = true,
    }
  }
}

/// The name of the errno that the kernel's access check returns for a denied read of a process's links, fd table or
/// maps, or `None` for any other error.
fn access_denial(error: &io::Error) -> Option<&'static str> {
  match error.raw_os_error() {
    Some(libc::EACCES) => Some("EACCES"),
    Some(libc::EPERM) => Some("EPERM"),
    _ => None,
  }
}

/// The path that a link's kernel-reported target names, or `None` once the process has ended or the target names no
/// path. Any other read failure is returned for the caller to record.
fn link_path(target: io::Result<PathBuf>) -> io::Result<Option<PathBuf>> {
  match target {
    Ok(target) => Ok(reported_path(target.as_os_str().as_bytes())),
    Err(error) if process_gone(&error) => Ok(None),
    Err(error) => Err(error),
  }
}

fn maps_paths(contents: io::Result<Vec<u8>>) -> io::Result<Vec<PathBuf>> {
  let contents = match contents {
    Ok(contents) => contents,
    Err(error) if process_gone(&error) => return Ok(Vec::new()),
    Err(error) => return Err(error),
  };
  let mut result = Vec::new();
  for line in String::from_utf8_lossy(&contents).lines() {
    let fields = maps_fields(line.as_bytes());
    let Some(target) = fields else {
      continue;
    };
    if let Some(path) = reported_path(target) {
      result.push(path);
    }
  }
  Ok(result)
}

fn maps_fields(line: &[u8]) -> Option<&[u8]> {
  let mut offset = 0;
  for _ in 0..5 {
    while line.get(offset).is_some_and(u8::is_ascii_whitespace) {
      offset += 1;
    }
    while line.get(offset).is_some_and(|byte| !byte.is_ascii_whitespace()) {
      offset += 1;
    }
  }
  while line.get(offset).is_some_and(u8::is_ascii_whitespace) {
    offset += 1;
  }
  (offset < line.len()).then_some(&line[offset..])
}

fn cmdline_paths(cmdline: &[u8], cwd: Option<&Path>) -> Vec<PathBuf> {
  let mut result = Vec::new();
  let arguments = cmdline.split(|byte| *byte == 0).filter(|argument| !argument.is_empty());
  for argument in arguments {
    let mut values = vec![argument];
    if let Some(index) = argument.iter().position(|byte| *byte == b'=') {
      values.push(&argument[index + 1..]);
    }
    for value in values {
      let value = strip_deleted(value);
      let value = if value.starts_with(b"~") {
        match std::str::from_utf8(value) {
          Ok(value) => std::ffi::OsString::from(paths::expanduser(value)).into_vec(),
          Err(_) => value.to_vec(),
        }
      } else {
        value.to_vec()
      };
      let path = PathBuf::from(std::ffi::OsString::from_vec(value));
      if path.is_absolute() {
        result.push(paths::realpath(&path));
      } else if let Some(cwd) = cwd {
        result.push(paths::realpath(&cwd.join(path)));
      }
    }
  }
  result
}

fn process_gone(error: &std::io::Error) -> bool {
  matches!(error.raw_os_error(), Some(libc::ENOENT) | Some(libc::ESRCH))
}

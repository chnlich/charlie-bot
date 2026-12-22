use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::ffi::OsStr;
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use charliebot_core::{parallel_walk, paths, proc_identity};

use crate::realpath_memo::RealpathMemo;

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

/// One `withheld` row per same-uid process the kernel's access check withheld: its pid, its command name and the errno
/// of its first denial. Other users' processes are not named.
pub fn withheld_lines(unreadable: &UnreadableProcesses) -> Vec<String> {
  unreadable
    .iter()
    .filter_map(|(pid, reason)| match reason {
      Unreadable::Withheld { comm, errno } => {
        let comm = comm.replace(['\t', '\r', '\n'], " ");
        Some(format!("withheld\t{pid}\t{comm}\t{errno}"))
      }
      Unreadable::OtherUser => None,
    })
    .collect()
}

/// Paths held by processes the guard can read, plus the processes it cannot inspect: other users' processes and
/// same-uid processes whose links the kernel withholds. Any other read failure is fatal. Each process's reads run on
/// the available cores, and every path is judged against the processes of this one read, so a candidate is in use
/// exactly when a process holds it at the moment of the read.
pub(crate) fn in_use_paths(
  candidates: &[PathBuf],
  proc_root: &Path,
  memo: &RealpathMemo,
) -> Result<(HashSet<PathBuf>, UnreadableProcesses)> {
  let (held, unreadable) = HeldPaths::read(proc_root, memo)?;
  let used = candidates
    .iter()
    .filter(|candidate| held.holds(&memo.resolve(candidate.as_os_str().as_bytes())))
    .cloned()
    .collect();
  Ok((used, unreadable))
}

/// The paths the processes of one read hold, each with all of its ancestors, so that asking whether a process holds a
/// path or anything under it is one lookup.
pub(crate) struct HeldPaths {
  prefixes: HashSet<Box<[u8]>>,
}

impl HeldPaths {
  /// Reads the process table. A process whose read fails is fatal; one the guard cannot inspect is returned.
  pub(crate) fn read(proc_root: &Path, memo: &RealpathMemo) -> Result<(Self, UnreadableProcesses)> {
    let (processes, unreadable, failed) = process_paths(proc_root, memo)?;
    if !failed.is_empty() {
      let mut pids: Vec<u32> = failed.into_iter().collect();
      pids.sort_unstable();
      let pids = pids.iter().map(u32::to_string).collect::<Vec<_>>().join(", ");
      bail!("could not read open paths for process ids: {pids}");
    }
    Ok((Self::new(processes.iter().flat_map(|(_pid, held)| held)), unreadable))
  }

  fn new<'a>(held: impl IntoIterator<Item = &'a Arc<Path>>) -> Self {
    let mut prefixes = HashSet::new();
    for path in held {
      for ancestor in path.ancestors() {
        let ancestor = ancestor.as_os_str().as_bytes();
        // An ancestor already present has all of its own ancestors present.
        if prefixes.contains(ancestor) {
          break;
        }
        prefixes.insert(ancestor.into());
      }
    }
    Self { prefixes }
  }

  /// Whether a process holds `root` or a path under it. `root` is a normalized absolute path.
  pub(crate) fn holds(&self, root: &Path) -> bool {
    self.prefixes.contains(root.as_os_str().as_bytes())
  }
}

/// The held paths of each same-uid process of one read, in process-table order; the processes the guard cannot read;
/// and the processes whose read failed.
type ProcessPaths = Vec<(u32, Vec<Arc<Path>>)>;

fn process_paths(
  proc_root: &Path,
  memo: &RealpathMemo,
) -> Result<(ProcessPaths, UnreadableProcesses, HashSet<u32>)> {
  let process_dirs = proc_identity::list_process_dirs(proc_root)
    .with_context(|| format!("reading process root {}", proc_root.display()))?
    .collect::<std::io::Result<Vec<_>>>()
    .with_context(|| format!("reading process entry in {}", proc_root.display()))?;
  // SAFETY: `getuid` takes no arguments, reads no memory and cannot fail, so no precondition can be violated.
  let own_uid = unsafe { libc::getuid() };
  let reads = parallel_walk::map(&process_dirs, |(_pid, process_dir)| {
    read_process(process_dir, own_uid, memo)
  });
  let mut processes = Vec::new();
  let mut unreadable = UnreadableProcesses::new();
  let mut failed = HashSet::new();
  let reads_by_process = process_dirs.iter().zip(reads);
  for ((pid, _), read) in reads_by_process {
    match read {
      Probe::Ended => {}
      Probe::Failed => {
        failed.insert(*pid);
      }
      // The plan accepts that this guard cannot inspect other users' processes.
      Probe::OtherUser => {
        unreadable.insert(*pid, Unreadable::OtherUser);
      }
      Probe::Read { held, withheld, failed: read_failed } => {
        if read_failed {
          failed.insert(*pid);
        }
        if let Some(reason) = withheld {
          unreadable.insert(*pid, reason);
        }
        processes.push((*pid, held));
      }
    }
  }
  Ok((processes, unreadable, failed))
}

/// What one process-table read says about one process.
enum Probe {
  /// The process ended before the read reached it.
  Ended,
  /// The process's owner could not be read.
  Failed,
  /// A process of another user.
  OtherUser,
  /// A same-uid process: the paths it holds, the reason it is unreadable when the kernel withholds its links, and
  /// whether one of its reads failed for any other reason.
  Read { held: Vec<Arc<Path>>, withheld: Option<Unreadable>, failed: bool },
}

fn read_process(process_dir: &Path, own_uid: u32, memo: &RealpathMemo) -> Probe {
  let process_uid = match proc_identity::process_dir_uid(process_dir) {
    Ok(uid) => uid,
    Err(error) if proc_identity::is_process_gone(&error) => return Probe::Ended,
    Err(_) => return Probe::Failed,
  };
  if process_uid != own_uid {
    return Probe::OtherUser;
  }
  let mut failures = ReadFailures::default();
  let cwd = link_target(
    proc_identity::read_link_target(process_dir, proc_identity::CWD_LINK),
    &mut failures,
  );
  let root = link_target(
    proc_identity::read_link_target(process_dir, proc_identity::ROOT_LINK),
    &mut failures,
  );
  let exe = link_target(
    proc_identity::read_link_target(process_dir, proc_identity::EXE_LINK),
    &mut failures,
  );
  let fds: Vec<PathBuf> = match proc_identity::read_fd_targets(process_dir) {
    Ok(targets) => {
      targets.into_iter().filter_map(|target| link_target(target, &mut failures)).collect()
    }
    Err(error) if proc_identity::is_process_gone(&error) => Vec::new(),
    Err(error) => {
      failures.record(&error);
      Vec::new()
    }
  };
  let maps = match proc_identity::read_maps(process_dir) {
    Ok(contents) => Some(String::from_utf8_lossy(&contents).into_owned()),
    Err(error) if proc_identity::is_process_gone(&error) => None,
    Err(error) => {
      failures.record(&error);
      None
    }
  };
  let cmdline = match proc_identity::read_cmdline(process_dir) {
    Ok(cmdline) => cmdline,
    Err(error) if proc_identity::is_process_gone(&error) => Vec::new(),
    Err(_) => {
      // The command line is not one of the withheld reads, so any failure to read it stops the run.
      failures.failed = true;
      Vec::new()
    }
  };
  let cwd_resolved = cwd
    .as_deref()
    .and_then(|cwd| absolute_raw(cwd.as_os_str().as_bytes()))
    .map(|raw| memo.resolve(raw));
  let mut reported: Vec<&[u8]> = Vec::new();
  let links = [cwd.as_deref(), root.as_deref(), exe.as_deref()];
  let link_and_fd_targets = links.into_iter().flatten().chain(fds.iter().map(PathBuf::as_path));
  for target in link_and_fd_targets {
    reported.extend(absolute_raw(target.as_os_str().as_bytes()));
  }
  if let Some(text) = &maps {
    reported.extend(
      text.lines().filter_map(|line| maps_fields(line.as_bytes())).filter_map(absolute_raw),
    );
  }
  let mut held: Vec<Arc<Path>> = cwd_resolved.into_iter().collect();
  held.extend(memo.resolve_all(reported.as_slice()));
  held.extend(cmdline_paths(&cmdline, cwd.as_deref(), memo));
  let withheld = match failures.withheld {
    Some(errno) => match proc_identity::read_comm(process_dir) {
      Ok(comm) => Some(Unreadable::Withheld {
        comm: String::from_utf8_lossy(&comm).trim_end().to_string(),
        errno,
      }),
      // A process that ended after the denial holds nothing and is not named.
      Err(error) if proc_identity::is_process_gone(&error) => None,
      Err(_) => {
        failures.failed = true;
        None
      }
    },
    None => None,
  };
  // The kernel withholds this process's links, as it does another user's: it is unreadable, and the paths it still
  // names stay in use.
  Probe::Read { held, withheld, failed: failures.failed }
}

/// The target of one link read, or `None` once the process has ended or the link is gone. Any other read failure is
/// recorded for the process.
fn link_target(target: io::Result<PathBuf>, failures: &mut ReadFailures) -> Option<PathBuf> {
  match target {
    Ok(target) => Some(target),
    Err(error) if proc_identity::is_process_gone(&error) => None,
    Err(error) => {
      failures.record(&error);
      None
    }
  }
}

/// The raw path a kernel report names: the report without its ` (deleted)` marker, when that is absolute. A relative
/// report names no path without the process's own directory, so it is `None`.
fn absolute_raw(report: &[u8]) -> Option<&[u8]> {
  let raw = strip_deleted(report);
  raw.starts_with(b"/").then_some(raw)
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

/// The paths a command line names: each argument, and the value after its first `=`, that is a path. An absolute path
/// is its own raw path; a relative one is joined to the working directory, when the process has one.
fn cmdline_paths(cmdline: &[u8], cwd: Option<&Path>, memo: &RealpathMemo) -> Vec<Arc<Path>> {
  let mut raws: Vec<Cow<[u8]>> = Vec::new();
  let arguments = cmdline.split(|byte| *byte == 0).filter(|argument| !argument.is_empty());
  for argument in arguments {
    let mut values = vec![argument];
    if let Some(index) = argument.iter().position(|byte| *byte == b'=') {
      values.push(&argument[index + 1..]);
    }
    for value in values {
      let value = strip_deleted(value);
      let value: Cow<[u8]> = match std::str::from_utf8(value) {
        Ok(text) if value.starts_with(b"~") => Cow::Owned(paths::expanduser(text).into_bytes()),
        _ => Cow::Borrowed(value),
      };
      let path = Path::new(OsStr::from_bytes(&value));
      if path.is_absolute() {
        raws.push(value);
      } else if let Some(cwd) = cwd {
        raws.push(Cow::Owned(cwd.join(path).into_os_string().into_vec()));
      }
    }
  }
  memo.resolve_all(&raws)
}

#[cfg(test)]
mod tests {
  use std::path::Path;
  use std::sync::Arc;
  use std::time::{Duration, Instant};

  use serde_json::json;

  use super::HeldPaths;
  use crate::mention_index::MentionIndex;

  /// Scanning every record string and held path for each candidate takes far longer than the bound at this size.
  #[test]
  fn test_fifty_thousand_candidates_are_looked_up_without_scanning_the_records_or_held_paths() {
    let records = (0..60).map(|record| {
      let lines: String =
        (0..40).map(|line| format!("cd /srv/jobs/{record}/task-{line} && run\n")).collect();
      json!({"command": lines})
    });
    let held: Vec<Arc<Path>> = (0..20_000)
      .map(|file| Arc::from(Path::new(&format!("/srv/open/{}/file-{file}", file % 350))))
      .collect();

    let started = Instant::now();
    let mentions = MentionIndex::new(records);
    let held = HeldPaths::new(&held);
    let found = (0..50_000)
      .filter(|candidate| {
        let path = format!("/srv/sessions/{}/data/runs/{candidate}/log", candidate % 500);
        let named = mentions.first_naming(std::slice::from_ref(&path)).is_some();
        named || held.holds(Path::new(&path))
      })
      .count();

    assert_eq!(found, 0);
    assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
  }

  #[test]
  fn test_a_path_is_held_by_itself_or_a_descendant_at_a_component_boundary() {
    let holds =
      |held: &str, root: &str| HeldPaths::new(&[Arc::from(Path::new(held))]).holds(Path::new(root));
    assert!(holds("/tmp/old", "/tmp/old"));
    assert!(holds("/tmp/old/inner", "/tmp/old"));
    assert!(!holds("/tmp/older", "/tmp/old"));
    assert!(!holds("/tmp", "/tmp/old"));
    assert!(holds("/tmp/old", "/"));
  }
}

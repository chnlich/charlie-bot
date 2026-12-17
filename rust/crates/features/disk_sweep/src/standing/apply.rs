//! The delete stage of the standing classes. Each selected path gets one outcome. Before the first delete, every path's
//! root and protected checks run, so one bad path stops the run with nothing removed. Then, largest candidates first,
//! the run stops at the deadline, rechecks each path, and removes it. A process-held path, a path with a socket or
//! named pipe, and a path that changed after the scan are kept. A failed delete is recorded and the run goes on. A
//! failed guard read stops the run at that path, and the paths after it are not run.

use std::fs;
use std::fs::Metadata;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use walkdir::WalkDir;

use super::age::TreeScan;
use super::deadline::Deadline;
use super::priority::{self, Planned};
use super::records::{PathOutcome, PathResult};
use super::{ClassSelection, age, guards};
use crate::freed::Ledger;
use crate::process::{self, UnreadableProcesses};
use crate::realpath_memo::RealpathMemo;

/// What the delete stage reads besides the selection: the time the age lines are measured at, the protected paths, the
/// process table, and the run deadline.
pub struct ApplyContext<'a> {
  pub now: DateTime<Utc>,
  pub protected: &'a [PathBuf],
  pub proc_root: &'a Path,
  pub deadline: &'a Deadline,
}

/// The result of the delete stage: one outcome per selected path, the process ids that could not be read, and the
/// reason the run stopped before its last path, if it did.
pub struct ApplyOutcome {
  pub outcomes: Vec<PathOutcome>,
  pub unreadable: UnreadableProcesses,
  pub stopped: Option<String>,
}

/// Removes what `selections` names, in order, using a fresh ledger for this selection.
pub fn apply(selections: &[ClassSelection], ctx: &ApplyContext<'_>) -> ApplyOutcome {
  apply_with_ledger(selections, ctx, &mut Ledger::default())
}

/// Removes what `selections` names, in order, and records completed removals in the run's shared `ledger`.
pub(crate) fn apply_with_ledger(
  selections: &[ClassSelection],
  ctx: &ApplyContext<'_>,
  ledger: &mut Ledger,
) -> ApplyOutcome {
  let planned: Vec<Planned<'_>> = priority::ordered(selections);
  let bad_root = planned.iter().find_map(|item| {
    guards::check_entry(&item.candidate.root, &item.candidate.path, ctx.protected).err()
  });
  if let Some(error) = bad_root {
    return stopped_at(&planned, Vec::new(), UnreadableProcesses::new(), format!("{error:#}"));
  }
  let mut outcomes = Vec::new();
  let mut unreadable = UnreadableProcesses::new();
  // The stage's realpaths: every removal's process check resolves the same raw paths, so the memo lasts the stage.
  let memo = RealpathMemo::default();
  let planned_by_position = planned.iter().enumerate();
  for (position, item) in planned_by_position {
    if ctx.deadline.expired() {
      return stopped_at(&planned[position..], outcomes, unreadable, ctx.deadline.stop_reason());
    }
    match remove(item, ctx, &mut unreadable, ledger, &memo) {
      Ok((result, freed)) => outcomes.push(outcome(item, result, freed)),
      Err(error) => {
        return stopped_at(&planned[position..], outcomes, unreadable, format!("{error:#}"));
      }
    }
  }
  ApplyOutcome { outcomes, unreadable, stopped: None }
}

/// Rechecks one path and removes it, and returns its result with the bytes the removal freed. An error is a failed
/// guard read, which stops the run; a failed delete is a `Failed` result instead, and frees nothing.
fn remove(
  item: &Planned<'_>,
  ctx: &ApplyContext<'_>,
  unreadable: &mut UnreadableProcesses,
  ledger: &mut Ledger,
  memo: &RealpathMemo,
) -> Result<(PathResult, u64)> {
  let path = &item.candidate.path;
  guards::check_entry(&item.candidate.root, path, ctx.protected)?;
  let metadata = match fs::symlink_metadata(path) {
    Ok(metadata) => metadata,
    Err(error) if age::is_gone(&error) => return Ok((PathResult::Gone, 0)),
    Err(error) => return Err(error).with_context(|| format!("inspecting {}", path.display())),
  };
  let (used, unreadable_now) =
    process::in_use_paths(std::slice::from_ref(path), ctx.proc_root, memo)?;
  unreadable.extend(unreadable_now);
  if used.contains(path) {
    return Ok((PathResult::Kept("in-use".to_string()), 0));
  }
  // The tree scan does not follow links, so a link is aged, and checked for IPC entries, as the link itself. A tree
  // that vanished before the walk is gone; one that changed under the walk stays, and is kept as changed.
  let Some(scan) = TreeScan::of(path)? else {
    let result = match fs::symlink_metadata(path) {
      Ok(_) => PathResult::Kept("changed".to_string()),
      Err(error) if age::is_gone(&error) => PathResult::Gone,
      Err(error) => return Err(error).with_context(|| format!("inspecting {}", path.display())),
    };
    return Ok((result, 0));
  };
  if scan.has_socket {
    return Ok((PathResult::Kept("socket".to_string()), 0));
  }
  if scan.has_fifo {
    return Ok((PathResult::Kept("fifo".to_string()), 0));
  }
  // A class with no age line (`pkg_caches`) has no age to recheck; its process and IPC checks still run.
  if item
    .unchanged_hours
    .is_some_and(|hours| !age::unchanged_longer_than(ctx.now, hours, scan.newest_nanos))
  {
    return Ok((PathResult::Kept("changed".to_string()), 0));
  }
  let removed =
    delete(path, &metadata).and_then(|()| prune_empty_parents(&item.candidate.root, path));
  Ok(match removed {
    // A failure after the delete (the prune of empty parents) records no freed bytes and leaves its links in the
    // ledger, so a later removal of a shared inode frees less than the disk gained, never more.
    Ok(()) => (PathResult::Deleted, ledger.remove(&scan.tree)),
    Err(error) => (PathResult::Failed(format!("{error:#}")), 0),
  })
}

/// Removes `path`: a directory tree after its directories are made owner-writable, anything else as one entry. A
/// symbolic link is removed as a link; its target is never followed.
fn delete(path: &Path, metadata: &Metadata) -> Result<()> {
  if metadata.is_dir() {
    make_dirs_owner_writable(path)?;
    fs::remove_dir_all(path).with_context(|| format!("removing {}", path.display()))
  } else {
    fs::remove_file(path).with_context(|| format!("removing {}", path.display()))
  }
}

/// Removes the directories between `removed` and `root` that the removal left empty, nearest first. The root is never
/// removed, and a directory with an entry left in it stops the pruning.
fn prune_empty_parents(root: &Path, removed: &Path) -> Result<()> {
  let mut directory = removed.parent();
  while let Some(parent) = directory.filter(|parent| *parent != root && parent.starts_with(root)) {
    let mut entries =
      fs::read_dir(parent).with_context(|| format!("reading {}", parent.display()))?;
    match entries.next() {
      None => {}
      Some(Ok(_)) => break,
      Some(Err(error)) => {
        return Err(error).with_context(|| format!("reading {}", parent.display()));
      }
    }
    fs::remove_dir(parent)
      .with_context(|| format!("removing empty directory {}", parent.display()))?;
    directory = parent.parent();
  }
  Ok(())
}

/// Gives `u+rwx` to every real directory under `path`, `path` included, so a read-only tree still removes. The walk
/// follows no symlink: a link's target keeps its mode, and file permissions never change.
fn make_dirs_owner_writable(path: &Path) -> Result<()> {
  for entry in WalkDir::new(path).sort_by_file_name() {
    let entry = entry.with_context(|| format!("walking {}", path.display()))?;
    if !entry.file_type().is_dir() {
      continue;
    }
    let mut permissions = entry
      .metadata()
      .with_context(|| format!("inspecting {}", entry.path().display()))?
      .permissions();
    permissions.set_mode(permissions.mode() | 0o700);
    fs::set_permissions(entry.path(), permissions)
      .with_context(|| format!("making {} owner-writable for removal", entry.path().display()))?;
  }
  Ok(())
}

fn outcome(item: &Planned<'_>, result: PathResult, freed: u64) -> PathOutcome {
  PathOutcome {
    class: item.class,
    bytes: item.candidate.bytes,
    freed,
    path: item.candidate.path.clone(),
    result,
  }
}

/// The run stops with `reason`: each path in `rest` is recorded as not run after the outcomes already made.
fn stopped_at(
  rest: &[Planned<'_>],
  mut outcomes: Vec<PathOutcome>,
  unreadable: UnreadableProcesses,
  reason: String,
) -> ApplyOutcome {
  outcomes.extend(rest.iter().map(|item| outcome(item, PathResult::NotRun, 0)));
  ApplyOutcome { outcomes, unreadable, stopped: Some(reason) }
}

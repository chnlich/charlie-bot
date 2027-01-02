//! The delete stage of the standing classes. Each selected path gets one outcome. Before the first delete, every path's
//! root and protected checks run, so one bad path stops the run with nothing removed. Then, largest candidates first,
//! the run stops at the deadline, rechecks each path, and removes it. A process-held path (see `process_snapshot`), a
//! path with a socket or named pipe, a path with an entry that cannot be read, a path that changed after the scan, a tree that holds another user's directory (unless
//! the sweep runs as root), and a path that a guard of the session path removal hook refuses are kept. An unlinked uv
//! cache entry is removed only under the cache's lock, which is never waited for: a held lock keeps the entry, and an entry
//! with a file hard-linked since the scan is kept. A failed delete is recorded and the run goes on. A path whose entries vanish before or during its
//! removal is gone, not failed. A failed guard read stops the run at that path, and the paths after it are not run.
//! A Devin conversation is not a path on disk: `devin` rechecks and deletes it, and it frees no bytes.

use std::fs;
use std::fs::Metadata;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use walkdir::WalkDir;

use charliebot_services::session_path_removal::{SessionPathRemoval, SessionPathRemovalFn};

use super::age::{Scan, TreeScan};
use super::devin::{self, Owners};
use super::priority::{self, Planned};
use super::process_snapshot::ProcessSnapshot;
use super::publish;
use super::records::{PathOutcome, PathResult};
use super::release_logs;
use super::run_files;
use super::types::AgeLine;
use super::uv_lock::{self, Admit};
use super::{ClassSelection, age, guards};
use crate::config::ClassName;
use crate::freed::Ledger;
use crate::process::UnreadableProcesses;
use crate::realpath_memo::RealpathMemo;
use charliebot_core::deadline::Deadline;

/// What the delete stage reads besides the selection: the time the age lines are measured at, the protected paths, the
/// process table, the run deadline, the profile home, the effective uid of the sweep, and the hook that removes a `run_files` path.
pub struct ApplyContext<'a> {
  pub now: DateTime<Utc>,
  pub protected: &'a [PathBuf],
  pub proc_root: &'a Path,
  pub deadline: &'a Deadline,
  pub home: &'a Path,
  pub uid: u32,
  pub session_remove: Option<SessionPathRemovalFn>,
  pub devin_command: &'a str,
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
  // Candidates share parents, which this pass resolves once; `remove` rechecks each path afresh.
  let parents = RealpathMemo::default();
  let bad_root = planned.iter().find_map(|item| check_candidate(item, ctx, Some(&parents)).err());
  if let Some(error) = bad_root {
    return stopped_at(&planned, Vec::new(), UnreadableProcesses::new(), format!("{error:#}"));
  }
  let mut outcomes = Vec::new();
  let mut unreadable = UnreadableProcesses::new();
  // The stage's realpaths: every process-table read resolves the same raw paths, so the memo lasts the stage.
  let memo = RealpathMemo::default();
  let mut processes = ProcessSnapshot::new(ctx.proc_root, &memo);
  let mut owners = Owners::default();
  let planned_by_position = planned.iter().enumerate();
  for (position, item) in planned_by_position {
    if ctx.deadline.expired() {
      return stopped_at(&planned[position..], outcomes, unreadable, ctx.deadline.stop_reason());
    }
    let removed = match &item.candidate.devin_session {
      Some(id) => remove_devin(item, id, ctx, &mut owners).map(|result| (result, 0)),
      None => remove(item, ctx, &mut unreadable, ledger, &mut processes),
    };
    match removed {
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
  processes: &mut ProcessSnapshot<'_>,
) -> Result<(PathResult, u64)> {
  let path = &item.candidate.path;
  check_candidate(item, ctx, None)?;
  let metadata = match fs::symlink_metadata(path) {
    Ok(metadata) => metadata,
    Err(error) if age::is_gone(&error) => return Ok((PathResult::Gone, 0)),
    Err(error) => return Err(error).with_context(|| format!("inspecting {}", path.display())),
  };
  if processes.holds(path, Instant::now(), unreadable)? {
    return Ok((PathResult::Kept("in-use".to_string()), 0));
  }
  // The tree scan does not follow links, so a link is aged, and checked for IPC entries, as the link itself. A tree
  // that vanished before the walk is gone; one that changed under the walk stays, and is kept as changed. One with an
  // entry the walk cannot read is kept, since nothing below can be checked.
  let scan = match TreeScan::of(path)? {
    Scan::Tree(scan) => scan,
    Scan::Unreadable => return Ok((PathResult::Kept("unreadable".to_string()), 0)),
    Scan::Changed => {
      let result = match fs::symlink_metadata(path) {
        Ok(_) => PathResult::Kept("changed".to_string()),
        Err(error) if age::is_gone(&error) => PathResult::Gone,
        Err(error) => return Err(error).with_context(|| format!("inspecting {}", path.display())),
      };
      return Ok((result, 0));
    }
  };
  if scan.has_socket {
    return Ok((PathResult::Kept("socket".to_string()), 0));
  }
  if scan.has_fifo {
    return Ok((PathResult::Kept("fifo".to_string()), 0));
  }
  // A `Closed` line has no recheck here: a session's close time is read once per selection, not per path. A class with
  // no age line (`pkg_caches`) has no age to recheck. The process and IPC checks above run for every class.
  if let AgeLine::Unchanged { hours } = item.age
    && !age::unchanged_longer_than(ctx.now, hours, scan.newest_nanos)
  {
    return Ok((PathResult::Kept("changed".to_string()), 0));
  }
  // Only a directory's owner may change its mode, and a removal can fail inside another user's directory, so such a
  // tree is kept whole: nothing in it is deleted or changes mode. Root (uid 0) has neither limit.
  if ctx.uid != 0 && scan.has_dir_not_owned_by(ctx.uid) {
    return Ok((PathResult::Kept("other-owner".to_string()), 0));
  }
  // The uv cache lock is held from the link recheck through the delete, so no uv process links the file in between.
  let _uv_hold = match &item.candidate.uv_cache {
    None => None,
    Some(cache) => match uv_lock::admit(cache, path)? {
      Admit::Admitted(hold) => Some(hold),
      Admit::LockHeld => return Ok((PathResult::Kept("uv-lock-held".to_string()), 0)),
      Admit::Linked => return Ok((PathResult::Kept("linked".to_string()), 0)),
      Admit::Gone => return Ok((PathResult::Gone, 0)),
      Admit::Unreadable => return Ok((PathResult::Kept("unreadable".to_string()), 0)),
    },
  };
  let removal = if item.class.uses_session_remover() {
    // A `run_files` path goes through the session path removal hook. A selection that names one without the hook
    // fails the run here, before anything of that class is removed.
    let remove = ctx
      .session_remove
      .context("a session class selected a path with no session path removal hook registered")?;
    match remove(ctx.home, path) {
      Ok(SessionPathRemoval::Kept(guard)) => {
        return Ok((PathResult::Kept(guard.code().to_string()), 0));
      }
      Ok(SessionPathRemoval::Removed) => Ok(Removal::Removed),
      Err(error) => Err(error),
    }
  } else {
    delete(path, &metadata)
  }
  .and_then(|removal| prune_empty_parents(&item.candidate.root, path).map(|()| removal));
  Ok(match removal {
    Ok(Removal::Removed) => (PathResult::Deleted, ledger.remove(&scan.tree)),
    // A gone path frees nothing here, and its links stay in the ledger, as a failure after the delete leaves them.
    Ok(Removal::Gone) => (PathResult::Gone, 0),
    // A failure after the delete (the prune of empty parents) records no freed bytes and leaves its links in the
    // ledger, so a later removal of a shared inode frees less than the disk gained, never more.
    Err(error) => (PathResult::Failed(format!("{error:#}")), 0),
  })
}

/// The delete of a Devin conversation, which is not a path on disk: its checks and its command are `devin`'s.
fn remove_devin(
  item: &Planned<'_>,
  id: &str,
  ctx: &ApplyContext<'_>,
  owners: &mut Owners,
) -> Result<PathResult> {
  check_candidate(item, ctx, None)?;
  let AgeLine::Unchanged { hours } = item.age else {
    anyhow::bail!("class {} has no idle age for a Devin conversation", item.class.as_str());
  };
  let removal = devin::Removal {
    class: item.class,
    now: ctx.now,
    hours,
    home: ctx.home,
    command: ctx.devin_command,
    deadline: ctx.deadline,
  };
  devin::remove(&item.candidate.root, id, &removal, owners)
}

/// The entry check of a selected path, by the class that selected it: a `run_files` entry, a release log and a `publish`
/// entry have their own guards, and every other entry the two-way protected check.
fn check_candidate(
  item: &Planned<'_>,
  ctx: &ApplyContext<'_>,
  parents: Option<&RealpathMemo>,
) -> Result<PathBuf> {
  let root = &item.candidate.root;
  let path = &item.candidate.path;
  match item.class {
    ClassName::RunFiles => run_files::check_entry(root, path, ctx.protected, parents),
    ClassName::ReleaseLogs => {
      release_logs::check_entry(root, path, ctx.protected, ctx.home, parents)
    }
    ClassName::Publish => publish::check_entry(root, path, ctx.protected, parents),
    _ => guards::check_entry(root, path, ctx.protected, parents),
  }
}

/// What a removal did to its path: it removed the path, or an entry of the path vanished before or during the removal,
/// so the path is gone.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Removal {
  Removed,
  Gone,
}

/// Removes `path`: a directory tree after its directories are made owner-writable, anything else as one entry. A
/// symbolic link is removed as a link; its target is never followed. An entry that vanishes during the walk or the
/// removal makes the result `Gone`; any other error fails.
pub(super) fn delete(path: &Path, metadata: &Metadata) -> Result<Removal> {
  if metadata.is_dir() {
    let vanished = make_dirs_owner_writable(path)?;
    let removal = removal_result(fs::remove_dir_all(path), path)?;
    // The walk went on past a vanished entry, and the rest of the tree was removed; the path is gone either way.
    Ok(if vanished { Removal::Gone } else { removal })
  } else {
    removal_result(fs::remove_file(path), path)
  }
}

/// The result of removing `path`. A `NotFound` error is `Gone` only when nothing is at `path` now: a removal that finds
/// its own tree absent has nothing left to remove. Any other error fails.
fn removal_result(result: io::Result<()>, path: &Path) -> Result<Removal> {
  let error = match result {
    Ok(()) => return Ok(Removal::Removed),
    Err(error) => error,
  };
  if age::is_gone(&error)
    && absent(path).with_context(|| format!("inspecting {}", path.display()))?
  {
    return Ok(Removal::Gone);
  }
  Err(error).with_context(|| format!("removing {}", path.display()))
}

/// Whether nothing is at `path` now.
fn absent(path: &Path) -> io::Result<bool> {
  match fs::symlink_metadata(path) {
    Ok(_) => Ok(false),
    Err(error) if age::is_gone(&error) => Ok(true),
    Err(error) => Err(error),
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
/// follows no symlink: a link's target keeps its mode, and file permissions never change. Returns whether an entry
/// vanished during the walk. The walk goes on past a vanished entry, so the directories still there stay removable.
fn make_dirs_owner_writable(path: &Path) -> Result<bool> {
  let mut vanished = false;
  for entry in WalkDir::new(path).sort_by_file_name() {
    let entry = match entry {
      Ok(entry) => entry,
      Err(error) if error.io_error().is_some_and(age::is_gone) => {
        vanished = true;
        continue;
      }
      Err(error) => return Err(error).with_context(|| format!("walking {}", path.display())),
    };
    #[cfg(test)]
    age::vanish_if_armed(entry.path());
    if !entry.file_type().is_dir() {
      continue;
    }
    let mut permissions = match entry.metadata() {
      Ok(metadata) => metadata.permissions(),
      Err(error) if error.io_error().is_some_and(age::is_gone) => {
        vanished = true;
        continue;
      }
      Err(error) => {
        return Err(error).with_context(|| format!("inspecting {}", entry.path().display()));
      }
    };
    permissions.set_mode(permissions.mode() | 0o700);
    match fs::set_permissions(entry.path(), permissions) {
      Ok(()) => {}
      Err(error) if age::is_gone(&error) => vanished = true,
      Err(error) => {
        return Err(error).with_context(|| {
          format!("making {} owner-writable for removal", entry.path().display())
        });
      }
    }
  }
  Ok(vanished)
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

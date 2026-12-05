//! Standing classes: the kinds of path the daily sweep selects, named in the `disk_sweep.classes` config section.
//!
//! `select` runs each enabled standing class over its roots. It admits the children the class names, runs the guards on
//! each admitted entry, and keeps the entries whose trees have been unchanged past the class's age line. It removes
//! nothing; `apply` removes what a selection names, after it rechecks each path. A guard that cannot run, an entry that
//! resolves outside its root or overlaps a protected path, or a configured class that lacks a required key fails the
//! whole selection, so the caller uses no part of it.

mod age;
mod apply;
pub mod deadline;
mod evidence;
mod guards;
pub mod records;
mod scripts_dirs;
pub(crate) mod summary;
#[cfg(test)]
mod tests;
mod tmp;

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use charliebot_core::paths;
use chrono::{DateTime, Utc};

pub use apply::{ApplyContext, ApplyOutcome, apply};

use crate::config::{ClassConfig, ClassName, DiskSweepConfig};
use deadline::Deadline;

/// What a selection reads besides the config: the time the age lines are measured at, and the uid whose `tmp` entries
/// it admits. The caller passes the real values; a test passes its own.
#[derive(Clone, Copy, Debug)]
pub struct Inputs {
  pub now: DateTime<Utc>,
  pub uid: u32,
}

/// An entry of a class root that the class admits and the guards and the age line keep.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
  /// The entry's own path: its root's resolved path, then its name. A symbolic link is named by its link.
  pub path: PathBuf,
  /// The allocated bytes of the entry's tree.
  pub bytes: u64,
  /// The class root the entry was admitted under, resolved.
  pub root: PathBuf,
}

/// The selection of one class that ran: its candidates in path order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClassSelection {
  pub class: ClassName,
  pub unchanged_hours: u64,
  pub candidates: Vec<Candidate>,
}

/// The selection of every enabled standing class. `expired` is set when the run deadline passed during the scan: the
/// classes then hold what was scanned before the stop, and the caller removes nothing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Selection {
  pub classes: Vec<ClassSelection>,
  pub expired: bool,
}

/// The protected paths of `config`, resolved. A configured class with no `protected` list fails the selection.
pub fn protected_paths(config: &DiskSweepConfig) -> Result<Vec<PathBuf>> {
  let protected = config.protected.as_ref().context("disk_sweep.protected is missing: a configured class needs it")?;
  Ok(protected.iter().map(|path| paths::realpath(&expanded(path))).collect())
}

/// The selection of every enabled standing class in `config`. A class that is not listed, or is listed with
/// `enabled: false`, does not run. The `task_worktrees` class is not selected here: its run records are read by the
/// sweep that owns them.
pub fn select(config: &DiskSweepConfig, inputs: Inputs, deadline: &Deadline) -> Result<Selection> {
  if config.classes.is_empty() {
    return Ok(Selection::default());
  }
  let protected = protected_paths(config)?;
  if config.run_deadline_seconds.is_none() {
    bail!("disk_sweep.run_deadline_seconds is missing: a configured class needs it");
  }
  // Every configured key is checked before any path is looked at, so a bad key stops the run before the scan.
  let mut plan = Vec::new();
  for (&class, settings) in &config.classes {
    if class == ClassName::TaskWorktrees {
      check_worktree_keys(settings)?;
    } else if settings.enabled {
      plan.push((class, standing_keys(class, settings)?));
    }
  }
  let mut classes = Vec::new();
  for (class, (roots, unchanged_hours)) in plan {
    if deadline.expired() {
      return Ok(Selection { classes, expired: true });
    }
    let scan = select_class(class, &roots, unchanged_hours, &protected, inputs, deadline)?;
    classes.push(ClassSelection { class, unchanged_hours, candidates: scan.candidates });
    if scan.expired {
      return Ok(Selection { classes, expired: true });
    }
  }
  Ok(Selection { classes, expired: false })
}

/// The effective uid of this process: the owner a `tmp` entry must have.
pub fn current_uid() -> u32 {
  // SAFETY: geteuid has no preconditions.
  unsafe { libc::geteuid() }
}

/// The lines `disk-sweep list` prints for the standing classes. Each class that ran has a `class` line with its count
/// and bytes, then one row per candidate. Nothing here is removed.
pub fn list_lines(selections: &[ClassSelection]) -> Vec<String> {
  let mut lines = Vec::new();
  for selection in selections {
    let name = selection.class.as_str();
    let age = format!("unchanged-{}h", selection.unchanged_hours);
    let bytes: u64 = selection.candidates.iter().map(|candidate| candidate.bytes).sum();
    lines.push(format!("class\t{name}\t{}\t{bytes}\t{age}", selection.candidates.len()));
    for candidate in &selection.candidates {
      lines.push(format!("{name}\t{}\t{}\tcandidate\t{age}", paths::display(&candidate.path), candidate.bytes));
    }
  }
  lines
}

/// The roots and age line of an enabled standing class. Both keys are required: no default stands in for either.
fn standing_keys(class: ClassName, settings: &ClassConfig) -> Result<(Vec<PathBuf>, u64)> {
  let name = class.as_str();
  let roots = settings.roots.clone().with_context(|| format!("disk_sweep.classes.{name}.roots is missing"))?;
  let unchanged_hours =
    settings.unchanged_hours.with_context(|| format!("disk_sweep.classes.{name}.unchanged_hours is missing"))?;
  Ok((roots, unchanged_hours))
}

/// The `task_worktrees` entry takes only its switch: its roots and age come from the worktree and run records.
fn check_worktree_keys(settings: &ClassConfig) -> Result<()> {
  if settings.roots.is_some() || settings.unchanged_hours.is_some() {
    bail!("disk_sweep.classes.task_worktrees takes no roots or unchanged_hours");
  }
  Ok(())
}

/// What one class's scan produced: its candidates, and whether the deadline stopped it before its last entry.
struct ClassScan {
  candidates: Vec<Candidate>,
  expired: bool,
}

fn select_class(
  class: ClassName,
  roots: &[PathBuf],
  unchanged_hours: u64,
  protected: &[PathBuf],
  inputs: Inputs,
  deadline: &Deadline,
) -> Result<ClassScan> {
  let mut candidates = Vec::new();
  let mut expired = false;
  'roots: for root in roots {
    let root = expanded(root);
    let Some(children) = children_of(&root)? else {
      continue;
    };
    let real_root = paths::realpath(&root);
    for child in children {
      if deadline.expired() {
        expired = true;
        break 'roots;
      }
      if !admits(class, &child.metadata, inputs.uid) {
        continue;
      }
      let own = guards::check_entry(&real_root, &child.path, protected)?;
      let Some(scan) = age::TreeScan::of(&own)? else {
        continue;
      };
      if scan.has_socket || !age::unchanged_longer_than(inputs.now, unchanged_hours, scan.newest_nanos) {
        continue;
      }
      candidates.push(Candidate { path: own, bytes: scan.bytes, root: real_root.clone() });
    }
  }
  candidates.sort_by(|left, right| left.path.cmp(&right.path));
  Ok(ClassScan { candidates, expired })
}

fn admits(class: ClassName, metadata: &fs::Metadata, uid: u32) -> bool {
  match class {
    ClassName::Tmp => tmp::admits(metadata, uid),
    ClassName::ScriptsDirs => scripts_dirs::admits(metadata),
    ClassName::ImproveEvidence => evidence::admits(metadata),
    ClassName::TaskWorktrees => unreachable!("task_worktrees is selected by the sweep, not a root's children"),
  }
}

/// A direct child of a class root, with its own metadata: a symbolic link's metadata describes the link.
struct Child {
  path: PathBuf,
  metadata: fs::Metadata,
}

/// The direct children of `root`, or `None` when the root does not exist, so the class has nothing to select there.
/// A root that exists but is not a directory fails the run.
fn children_of(root: &Path) -> Result<Option<Vec<Child>>> {
  match fs::metadata(root) {
    Ok(metadata) if !metadata.is_dir() => bail!("standing class root {} is not a directory", root.display()),
    Ok(_) => {}
    Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
    Err(error) => {
      return Err(error).with_context(|| format!("inspecting standing class root {}", root.display()));
    }
  }
  let entries = fs::read_dir(root).with_context(|| format!("reading standing class root {}", root.display()))?;
  let mut children = Vec::new();
  for entry in entries {
    let entry = entry.with_context(|| format!("reading standing class root {}", root.display()))?;
    match entry.metadata() {
      Ok(metadata) => children.push(Child { path: entry.path(), metadata }),
      // An entry that vanished after the listing is gone; there is nothing to select.
      Err(error) if age::is_gone(&error) => {}
      Err(error) => return Err(error).with_context(|| format!("inspecting {}", entry.path().display())),
    }
  }
  Ok(Some(children))
}

/// The path with a leading `~` replaced by the home directory.
fn expanded(path: &Path) -> PathBuf {
  PathBuf::from(paths::expanduser(&path.to_string_lossy()))
}

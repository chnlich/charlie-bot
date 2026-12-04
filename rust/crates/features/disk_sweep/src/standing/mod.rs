//! Standing classes: the kinds of path the daily sweep selects, named in the `disk_sweep.classes` config section.
//!
//! `select` runs each enabled class over its roots. It admits the children the class names, runs the guards on each
//! admitted child, and keeps the children whose trees have been unchanged past the class's age line. It removes
//! nothing. A guard that cannot run, a child that resolves outside its root or overlaps a protected path, or a
//! configured class that lacks a required key fails the whole selection, so the caller uses no part of it.

mod age;
mod evidence;
mod guards;
mod scripts_dirs;
#[cfg(test)]
mod tests;
mod tmp;

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use charliebot_core::paths;
use chrono::{DateTime, Utc};

use crate::config::{ClassConfig, ClassName, DiskSweepConfig};

/// What a selection reads besides the config: the time the age lines are measured at, and the uid whose `tmp` entries
/// it admits. The caller passes the real values; a test passes its own.
#[derive(Clone, Copy, Debug)]
pub struct Inputs {
  pub now: DateTime<Utc>,
  pub uid: u32,
}

/// A child of a class root that the class admits and the guards and the age line keep.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
  pub path: PathBuf,
  /// The allocated bytes of the candidate's tree.
  pub bytes: u64,
}

/// The selection of one class that ran: its candidates in path order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClassSelection {
  pub class: ClassName,
  pub unchanged_hours: u64,
  pub candidates: Vec<Candidate>,
}

/// The selection of every enabled class in `config`. A class that is not listed, or is listed with `enabled: false`,
/// does not run and has no entry in the result.
pub fn select(config: &DiskSweepConfig, inputs: Inputs) -> Result<Vec<ClassSelection>> {
  if config.classes.is_empty() {
    return Ok(Vec::new());
  }
  let protected = config.protected.as_ref().context("disk_sweep.protected is missing: a configured class needs it")?;
  if config.run_deadline_seconds.is_none() {
    bail!("disk_sweep.run_deadline_seconds is missing: a configured class needs it");
  }
  let protected: Vec<PathBuf> = protected.iter().map(|path| paths::realpath(&expanded(path))).collect();
  let mut selections = Vec::new();
  for (&class, settings) in &config.classes {
    if !settings.enabled {
      continue;
    }
    let candidates = select_class(class, settings, &protected, inputs)?;
    selections.push(ClassSelection { class, unchanged_hours: settings.unchanged_hours, candidates });
  }
  Ok(selections)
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

fn select_class(
  class: ClassName,
  settings: &ClassConfig,
  protected: &[PathBuf],
  inputs: Inputs,
) -> Result<Vec<Candidate>> {
  let mut candidates = Vec::new();
  for root in &settings.roots {
    let root = expanded(root);
    let Some(children) = children_of(&root)? else {
      continue;
    };
    let real_root = paths::realpath(&root);
    for child in children {
      if !admits(class, &child.metadata, inputs.uid) {
        continue;
      }
      guards::check_child(&real_root, &child.path, protected)?;
      // A symbolic link inside its root is not a tree the class owns, so the class leaves it alone.
      if child.metadata.file_type().is_symlink() {
        continue;
      }
      let Some(scan) = age::TreeScan::of(&child.path)? else {
        continue;
      };
      if scan.has_socket || !age::unchanged_longer_than(inputs.now, settings.unchanged_hours, scan.newest_nanos) {
        continue;
      }
      candidates.push(Candidate { path: child.path, bytes: scan.bytes });
    }
  }
  candidates.sort_by(|left, right| left.path.cmp(&right.path));
  Ok(candidates)
}

fn admits(class: ClassName, metadata: &fs::Metadata, uid: u32) -> bool {
  match class {
    ClassName::Tmp => tmp::admits(metadata, uid),
    ClassName::ScriptsDirs => scripts_dirs::admits(metadata),
    ClassName::ImproveEvidence => evidence::admits(metadata),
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

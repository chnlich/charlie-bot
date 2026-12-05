//! Standing classes: the kinds of path the daily sweep selects, named in the `disk_sweep.classes` config section.
//!
//! `select` runs each enabled class over its roots and keeps the paths the class can prove it may select. It removes
//! nothing. A guard that cannot run, a path that resolves outside its root or overlaps a protected path, or a configured
//! class that lacks a key it reads or sets a key it does not read fails the whole selection, so the caller uses no part
//! of it.

mod age;
mod cover;
mod evidence;
mod guards;
mod keys;
mod pkg_caches;
mod rebuildable;
mod release_logs;
mod roots;
mod scripts_dirs;
#[cfg(test)]
mod tests;
mod tmp;

use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use charliebot_core::paths;
use chrono::{DateTime, Utc};

use crate::config::{ClassConfig, ClassName, DiskSweepConfig};
use roots::{children_of, expanded};

/// What a selection reads besides the config: the time the age lines are measured at, and the uid whose `tmp` entries
/// it admits. The caller passes the real values; a test passes its own.
#[derive(Clone, Copy, Debug)]
pub struct Inputs {
  pub now: DateTime<Utc>,
  pub uid: u32,
}

/// A path that a class admits and whose guards, age line and proof keep.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
  pub path: PathBuf,
  /// The allocated bytes of the candidate's tree.
  pub bytes: u64,
}

/// The selection of one class that ran: its candidates in path order. `unchanged_hours` is `None` for a class with no
/// age line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClassSelection {
  pub class: ClassName,
  pub unchanged_hours: Option<u64>,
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
    keys::reject_unread(class, settings)?;
    if !settings.enabled {
      continue;
    }
    let mut candidates = select_class(class, settings, &protected, inputs)?;
    candidates.sort_by(|left, right| left.path.cmp(&right.path));
    selections.push(ClassSelection { class, unchanged_hours: settings.unchanged_hours, candidates });
  }
  cover::drop_covered_rebuildables(&mut selections);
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
    let age = age_label(selection.unchanged_hours);
    let bytes: u64 = selection.candidates.iter().map(|candidate| candidate.bytes).sum();
    lines.push(format!("class\t{name}\t{}\t{bytes}\t{age}", selection.candidates.len()));
    for candidate in &selection.candidates {
      lines.push(format!("{name}\t{}\t{}\tcandidate\t{age}", paths::display(&candidate.path), candidate.bytes));
    }
  }
  lines
}

fn age_label(unchanged_hours: Option<u64>) -> String {
  match unchanged_hours {
    Some(hours) => format!("unchanged-{hours}h"),
    None => "no-age-line".to_string(),
  }
}

fn select_class(
  class: ClassName,
  settings: &ClassConfig,
  protected: &[PathBuf],
  inputs: Inputs,
) -> Result<Vec<Candidate>> {
  match class {
    ClassName::Tmp => {
      children_candidates(class, settings, protected, inputs, |metadata| tmp::admits(metadata, inputs.uid))
    }
    ClassName::ScriptsDirs => children_candidates(class, settings, protected, inputs, scripts_dirs::admits),
    ClassName::ImproveEvidence => children_candidates(class, settings, protected, inputs, evidence::admits),
    ClassName::ScriptsRebuildable => rebuildable::select(settings, protected, inputs),
    ClassName::PkgCaches => pkg_caches::select(settings, protected),
    ClassName::ReleaseLogs => release_logs::select(settings, protected, inputs),
  }
}

/// The candidates of a class whose candidates are the children of its roots: each child the class admits, once its
/// guards pass and its tree is unchanged past the age line.
fn children_candidates(
  class: ClassName,
  settings: &ClassConfig,
  protected: &[PathBuf],
  inputs: Inputs,
  admits: impl Fn(&fs::Metadata) -> bool,
) -> Result<Vec<Candidate>> {
  let unchanged_hours = keys::unchanged_hours(class, settings)?;
  let mut candidates = Vec::new();
  for root in &settings.roots {
    let root = expanded(root);
    let Some(children) = children_of(&root)? else {
      continue;
    };
    let real_root = paths::realpath(&root);
    for child in children {
      if !admits(&child.metadata) {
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
      if scan.has_socket || !age::unchanged_longer_than(inputs.now, unchanged_hours, scan.newest_nanos) {
        continue;
      }
      candidates.push(Candidate { path: child.path, bytes: scan.bytes });
    }
  }
  Ok(candidates)
}

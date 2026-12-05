//! The `release_logs` class: the entries of its log roots, such as `~/charliebot-release-logs`. A log is named
//! `<release>-<stamp>`, and its release is the name before the last `-`. The class keeps the logs of the `current`
//! release and of its rollback, and the `keep_newest` newest entries of each root whatever their age. The rollback is
//! the release just older than `current` in the newest-first order of the release root. The class reads the release
//! root and never changes it: release builds belong to the release program.
//!
//! Any other log whose tree has been unchanged past the age line is a candidate.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use charliebot_core::paths;

use super::age::{self, TreeScan};
use super::roots::{Child, children_of, expanded};
use super::types::{Candidate, Inputs};
use super::{guards, keys};
use crate::config::{ClassConfig, ClassName};

const CLASS: ClassName = ClassName::ReleaseLogs;

/// The candidates of the class: each log of each root that is not kept by rank or by release, and is unchanged past
/// the age line.
pub(super) fn select(settings: &ClassConfig, protected: &[PathBuf], inputs: Inputs) -> Result<Vec<Candidate>> {
  let unchanged_hours = keys::unchanged_hours(CLASS, settings)?;
  let keep_newest = keys::keep_newest(CLASS, settings)?;
  let releases = expanded(keys::releases_dir(CLASS, settings)?);
  let (current, rollback) = current_and_rollback(&releases)?;
  let mut candidates = Vec::new();
  for root in &settings.roots {
    let root = expanded(root);
    let Some(children) = children_of(&root)? else {
      continue;
    };
    let real_root = paths::realpath(&root);
    let logs = logs_newest_first(children, &real_root, protected)?;
    for (rank, log) in logs.into_iter().enumerate() {
      if rank < keep_newest {
        continue;
      }
      let release = release_of(&log.name);
      if release == current || rollback.as_deref() == Some(release) {
        continue;
      }
      if log.scan.has_socket || !age::unchanged_longer_than(inputs.now, unchanged_hours, log.scan.newest_nanos) {
        continue;
      }
      candidates.push(Candidate { path: log.path, bytes: log.scan.bytes });
    }
  }
  Ok(candidates)
}

/// One entry of a log root: its name, its path, and its tree's scan.
struct Log {
  name: String,
  path: PathBuf,
  scan: TreeScan,
}

/// The entries of a log root, newest first by their trees' newest change. Each child's guards run first, so a path
/// that resolves outside the root fails the run. A symbolic link is not a log and is left out.
fn logs_newest_first(children: Vec<Child>, real_root: &Path, protected: &[PathBuf]) -> Result<Vec<Log>> {
  let mut logs = Vec::new();
  for child in children {
    guards::check_child(real_root, &child.path, protected)?;
    if child.metadata.file_type().is_symlink() {
      continue;
    }
    let Some(scan) = TreeScan::of(&child.path)? else {
      continue;
    };
    let name = child
      .path
      .file_name()
      .and_then(|name| name.to_str())
      .with_context(|| format!("release log {} has no UTF-8 name", child.path.display()))?
      .to_string();
    logs.push(Log { name, path: child.path, scan });
  }
  logs.sort_by(|left, right| {
    right.scan.newest_nanos.cmp(&left.scan.newest_nanos).then_with(|| left.name.cmp(&right.name))
  });
  Ok(logs)
}

/// The release that `current` links to, and the release just older than it. Both come from the release root, which
/// must exist and hold a `current` link.
fn current_and_rollback(releases: &Path) -> Result<(String, Option<String>)> {
  let link = releases.join("current");
  let current_dir = fs::canonicalize(&link).with_context(|| format!("resolving {}", link.display()))?;
  let current = release_name(&current_dir)?;
  let children = children_of(releases)?.with_context(|| format!("release root {} is missing", releases.display()))?;
  let mut by_newest = Vec::new();
  for child in children {
    if !child.metadata.is_dir() {
      continue;
    }
    by_newest.push((age::mtime_nanos(&child.metadata), release_name(&child.path)?));
  }
  by_newest.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
  let rollback = by_newest
    .iter()
    .position(|(_, name)| *name == current)
    .and_then(|index| by_newest.get(index + 1))
    .map(|(_, name)| name.clone());
  Ok((current, rollback))
}

/// The name of a release directory.
fn release_name(path: &Path) -> Result<String> {
  let name = path
    .file_name()
    .and_then(|name| name.to_str())
    .with_context(|| format!("release {} has no UTF-8 name", path.display()))?;
  Ok(name.to_string())
}

/// The release a log belongs to: its name without the last `-` and what follows it.
fn release_of(log: &str) -> &str {
  log.rsplit_once('-').map_or(log, |(release, _)| release)
}

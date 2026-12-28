//! The `release_logs` class: the entries of its log roots, such as `$CHARLIEBOT_HOME/logs/release`. A log is named
//! `<release>-<stamp>`, and its release is the name before the last `-`. The class keeps the logs of the `current`
//! release and of its rollback, and the `keep_newest` newest entries of each root whatever their age. The rollback is
//! the release just older than `current` in the newest-first order of the installed releases in the release root. The class reads the release
//! root and never changes it: release builds belong to the release program.
//!
//! Any other log whose tree has been unchanged past the age line is a candidate.
//!
//! The profile home holds its own log root, so a protected path that is the home itself does not refuse a log there.
//! Every other protected path still refuses an entry it overlaps.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use charliebot_core::home::release_logs_dir;
use charliebot_core::paths;

use super::age::{self, Scan, TreeScan};
use super::deadline::Deadline;
use super::observed;
use super::roots::{Child, Vanished, children_of, expanded};
use super::types::{Candidate, ClassScan, Inputs};
use super::{guards, keys};
use crate::config::{ClassConfig, ClassName};
use crate::realpath_memo::RealpathMemo;

const CLASS: ClassName = ClassName::ReleaseLogs;

/// The binary that an installed release holds. The release program removes it from an old version whose text files it
/// keeps, so a release directory without it is no release.
const SERVER_BINARY: &str = "charliebot-server";

/// The candidates of the class: each log of each root that is not kept by rank or by release, and is unchanged past
/// the age line.
pub(super) fn select(
  settings: &ClassConfig,
  protected: &[PathBuf],
  inputs: &Inputs,
  deadline: &Deadline,
) -> Result<ClassScan> {
  let unchanged_hours = keys::unchanged_hours(CLASS, settings)?;
  let keep_newest = keys::keep_newest(CLASS, settings)?;
  let releases = expanded(keys::releases_dir(CLASS, settings)?);
  let (current, rollback) = current_and_rollback(&releases)?;
  let mut candidates = Vec::new();
  for root in keys::roots(CLASS, settings)? {
    let root = expanded(root);
    let Some(children) = children_of(&root, Vanished::Skip)? else {
      continue;
    };
    let real_root = paths::realpath(&root);
    let Some(logs) = logs_newest_first(children, &real_root, protected, &inputs.home, deadline)?
    else {
      return Ok(ClassScan { candidates, kept: Vec::new(), skipped: Vec::new(), expired: true });
    };
    let ranked_logs = logs.into_iter().enumerate();
    for (rank, log) in ranked_logs {
      if rank < keep_newest {
        continue;
      }
      let release = release_of(&log.name);
      if release == current || rollback.as_deref() == Some(release) {
        continue;
      }
      if log.scan.has_ipc_entry()
        || !age::unchanged_longer_than(inputs.now, unchanged_hours, log.scan.newest_nanos)
      {
        continue;
      }
      candidates.push(Candidate {
        path: log.path,
        bytes: log.scan.bytes,
        root: real_root.clone(),
        uv_cache: None,
        devin_session: None,
      });
    }
  }
  Ok(ClassScan { candidates, kept: Vec::new(), skipped: Vec::new(), expired: false })
}

/// One entry of a log root: its name, its path, and its tree's scan.
struct Log {
  name: String,
  path: PathBuf,
  scan: TreeScan,
}

/// The entry check of a release log, used by the selection and by the delete stage. For the log root of the profile
/// home `home`, the home's own path is left out of the protected paths the entry is checked against.
pub(super) fn check_entry(
  real_root: &Path,
  entry: &Path,
  protected: &[PathBuf],
  home: &Path,
  parents: Option<&RealpathMemo>,
) -> Result<PathBuf> {
  let real_home = paths::realpath(&expanded(home));
  let is_home_logs = real_root == paths::realpath(&release_logs_dir(&real_home));
  let applying = protected.iter().filter(|path| !(is_home_logs && **path == real_home));
  guards::check_entry(real_root, entry, applying, parents)
}

/// The entries of a log root, newest first by their trees' newest change. Each entry's guards run first, so an entry
/// that resolves outside the root fails the run. A symbolic link is not a log and is left out. `None` when the deadline
/// passed before the last entry.
fn logs_newest_first(
  children: Vec<Child>,
  real_root: &Path,
  protected: &[PathBuf],
  home: &Path,
  deadline: &Deadline,
) -> Result<Option<Vec<Log>>> {
  let mut logs = Vec::new();
  for child in children {
    if deadline.expired() {
      return Ok(None);
    }
    let own = check_entry(real_root, &child.path, protected, home, None)?;
    if child.metadata.file_type().is_symlink() {
      continue;
    }
    let Scan::Tree(scan) = TreeScan::of(&own)? else {
      continue;
    };
    let name = own
      .file_name()
      .and_then(|name| name.to_str())
      .with_context(|| format!("release log {} has no UTF-8 name", own.display()))?
      .to_string();
    logs.push(Log { name, path: own, scan });
  }
  logs.sort_by(|left, right| {
    right.scan.newest_nanos.cmp(&left.scan.newest_nanos).then_with(|| left.name.cmp(&right.name))
  });
  Ok(Some(logs))
}

/// The release that `current` links to, and the release just older than it. Both come from the release root, which
/// must exist and hold a `current` link.
fn current_and_rollback(releases: &Path) -> Result<(String, Option<String>)> {
  let link = releases.join("current");
  let current_dir =
    fs::canonicalize(&link).with_context(|| format!("resolving {}", link.display()))?;
  #[cfg(test)]
  super::age::vanish_if_armed(&current_dir);
  let current = release_name(&current_dir)?;
  // The rollback is the release after `current` in this order, so a release that vanished after the listing would
  // move it to an older release and unprotect that release's logs. The listing must be complete.
  let children = children_of(releases, Vanished::Fail)?
    .with_context(|| format!("release root {} is missing", releases.display()))?;
  let mut by_newest = Vec::new();
  for child in children {
    if !child.metadata.is_dir() || !holds_server_binary(&child.path)? {
      continue;
    }
    by_newest.push((age::mtime_nanos(&child.metadata), release_name(&child.path)?));
  }
  by_newest.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
  let rollback = match by_newest.iter().position(|(_, name)| *name == current) {
    Some(index) => by_newest.get(index + 1).map(|(_, name)| name.clone()),
    // A current release outside the releases root names no rollback. One the look found and the listing missed
    // vanished between them, and that fails the run.
    None => {
      observed::require(&current_dir)?;
      None
    }
  };
  Ok((current, rollback))
}

/// Whether the release directory `dir`, which the listing named, is an installed release.
fn holds_server_binary(dir: &Path) -> Result<bool> {
  let binary = dir.join(SERVER_BINARY);
  match fs::symlink_metadata(&binary) {
    Ok(metadata) => Ok(metadata.is_file()),
    Err(error) if error.kind() == ErrorKind::NotFound => {
      observed::require(dir)?;
      Ok(false)
    }
    Err(error) => Err(error).with_context(|| format!("inspecting {}", binary.display())),
  }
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

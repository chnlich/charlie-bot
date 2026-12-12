//! The keys a class reads from its `classes:` entry. A class fails the run when it lacks a key it reads, and the run
//! refuses a key that a class does not read, so a setting that would do nothing never passes silently. The refusal
//! applies to every configured class, enabled or not.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::config::{ClassConfig, ClassName, Marker};

/// The keys a class reads: its roots (every class but `task_worktrees`, which reads its run records), the age line
/// (every class but `pkg_caches` and `task_worktrees`), the markers (`scripts_rebuildable`), and the keep count
/// with the releases root (`release_logs`).
struct Reads {
  roots: bool,
  unchanged_hours: bool,
  markers: bool,
  release: bool,
}

impl Reads {
  fn of(class: ClassName) -> Self {
    let (roots, unchanged_hours, markers, release) = match class {
      ClassName::Tmp
      | ClassName::ScriptsDirs
      | ClassName::Transcripts
      | ClassName::ImproveEvidence => (true, true, false, false),
      ClassName::ScriptsRebuildable => (true, true, true, false),
      ClassName::PkgCaches => (true, false, false, false),
      ClassName::ReleaseLogs => (true, true, false, true),
      ClassName::TaskWorktrees => (false, false, false, false),
    };
    Self { roots, unchanged_hours, markers, release }
  }
}

/// Fails when `settings` sets a key that `class` does not read.
pub(super) fn reject_unread(class: ClassName, settings: &ClassConfig) -> Result<()> {
  let reads = Reads::of(class);
  let unread = [
    ("roots", settings.roots.is_some() && !reads.roots),
    ("unchanged_hours", settings.unchanged_hours.is_some() && !reads.unchanged_hours),
    ("markers", settings.markers.is_some() && !reads.markers),
    ("keep_newest", settings.keep_newest.is_some() && !reads.release),
    ("releases_dir", settings.releases_dir.is_some() && !reads.release),
  ];
  match unread.iter().find(|(_, is_unread)| *is_unread) {
    Some((key, _)) => {
      bail!("disk_sweep.classes.{}.{key} is set, but the class does not read it", class.as_str())
    }
    None => Ok(()),
  }
}

/// Fails when an enabled standing class lacks a key it reads. The selection runs this for every such class before it
/// scans any path, so a missing key stops the run before the scan.
pub(super) fn check_required(class: ClassName, settings: &ClassConfig) -> Result<()> {
  let reads = Reads::of(class);
  roots(class, settings)?;
  if reads.unchanged_hours {
    unchanged_hours(class, settings)?;
  }
  if reads.markers {
    markers(class, settings)?;
  }
  if reads.release {
    keep_newest(class, settings)?;
    releases_dir(class, settings)?;
  }
  Ok(())
}

/// The roots a class reads its candidates from.
pub(super) fn roots(class: ClassName, settings: &ClassConfig) -> Result<&[PathBuf]> {
  settings.roots.as_deref().with_context(|| missing(class, "roots"))
}

/// The age line in hours.
pub(super) fn unchanged_hours(class: ClassName, settings: &ClassConfig) -> Result<u64> {
  settings.unchanged_hours.with_context(|| missing(class, "unchanged_hours"))
}

/// The markers `scripts_rebuildable` reads.
pub(super) fn markers(class: ClassName, settings: &ClassConfig) -> Result<&[Marker]> {
  settings.markers.as_deref().with_context(|| missing(class, "markers"))
}

/// How many of the newest entries of each `release_logs` root are kept.
pub(super) fn keep_newest(class: ClassName, settings: &ClassConfig) -> Result<usize> {
  settings.keep_newest.with_context(|| missing(class, "keep_newest"))
}

/// The release root that `release_logs` reads its `current` and rollback releases from.
pub(super) fn releases_dir(class: ClassName, settings: &ClassConfig) -> Result<&Path> {
  settings.releases_dir.as_deref().with_context(|| missing(class, "releases_dir"))
}

fn missing(class: ClassName, key: &str) -> String {
  format!("disk_sweep.classes.{}.{key} is missing: the class reads it", class.as_str())
}

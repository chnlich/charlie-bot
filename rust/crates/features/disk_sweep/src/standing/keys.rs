//! The keys a class reads from its `classes:` entry. A class fails the run when it lacks a key it reads, and the run
//! refuses a key that a class does not read, so a setting that would do nothing never passes silently. The refusal
//! applies to every configured class, enabled or not.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::config::{ClassConfig, ClassName, Marker};

/// The keys a class reads: its roots (every class but `task_worktrees` and `run_files`), the age line in hours (the
/// classes that age by `unchanged_hours`), the age in days (the classes that age by `days`), the markers
/// (`scripts_rebuildable`), the keep count with the releases root (`release_logs`), and the two cache paths
/// (`rebuildable`).
struct Reads {
  roots: bool,
  unchanged_hours: bool,
  days: bool,
  markers: bool,
  release: bool,
  caches: bool,
}

impl Reads {
  fn of(class: ClassName) -> Self {
    let none = Self {
      roots: false,
      unchanged_hours: false,
      days: false,
      markers: false,
      release: false,
      caches: false,
    };
    match class {
      ClassName::Tmp
      | ClassName::ScriptsDirs
      | ClassName::Transcripts
      | ClassName::ImproveEvidence => Self { roots: true, unchanged_hours: true, ..none },
      ClassName::ScriptsRebuildable => {
        Self { roots: true, unchanged_hours: true, markers: true, ..none }
      }
      ClassName::PkgCaches => Self { roots: true, ..none },
      ClassName::ReleaseLogs => Self { roots: true, unchanged_hours: true, release: true, ..none },
      ClassName::TaskWorktrees => none,
      ClassName::RunFiles => Self { days: true, ..none },
      ClassName::ClosedTranscripts | ClassName::Publish => Self { roots: true, days: true, ..none },
      ClassName::Rebuildable => Self { roots: true, days: true, caches: true, ..none },
    }
  }
}

/// Fails when `settings` sets a key that `class` does not read.
pub(super) fn reject_unread(class: ClassName, settings: &ClassConfig) -> Result<()> {
  let reads = Reads::of(class);
  let unread = [
    ("roots", settings.roots.is_some() && !reads.roots),
    ("unchanged_hours", settings.unchanged_hours.is_some() && !reads.unchanged_hours),
    ("days", settings.days.is_some() && !reads.days),
    ("markers", settings.markers.is_some() && !reads.markers),
    ("keep_newest", settings.keep_newest.is_some() && !reads.release),
    ("releases_dir", settings.releases_dir.is_some() && !reads.release),
    ("uv_cache", settings.uv_cache.is_some() && !reads.caches),
    ("chrome_cache", settings.chrome_cache.is_some() && !reads.caches),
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
  if reads.roots {
    roots(class, settings)?;
  }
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
  if reads.caches {
    uv_cache(class, settings)?;
    chrome_cache(class, settings)?;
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

/// The idle age in hours that a class's candidates must exceed: the line in `unchanged_hours`, or, for a class that ages
/// by `days`, its days in hours.
pub(super) fn idle_hours(class: ClassName, settings: &ClassConfig) -> Result<u64> {
  match class {
    ClassName::ClosedTranscripts | ClassName::Rebuildable | ClassName::Publish => {
      let days = days(class, settings)?;
      days
        .checked_mul(24)
        .with_context(|| format!("disk_sweep.classes.{}.days {days} is too large", class.as_str()))
    }
    _ => unchanged_hours(class, settings),
  }
}

/// The age in days of a class that ages by `days`: the config's value, or the class's default when the config sets
/// none.
pub(super) fn days(class: ClassName, settings: &ClassConfig) -> Result<u64> {
  settings
    .days
    .or(class.default_days())
    .with_context(|| format!("disk_sweep.classes.{} has no default age in days", class.as_str()))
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

/// The uv cache directory that `rebuildable` selects its unlinked files from.
pub(super) fn uv_cache(class: ClassName, settings: &ClassConfig) -> Result<&Path> {
  settings.uv_cache.as_deref().with_context(|| missing(class, "uv_cache"))
}

/// The headless Chrome cache directory that `rebuildable` selects its profile directories from.
pub(super) fn chrome_cache(class: ClassName, settings: &ClassConfig) -> Result<&Path> {
  settings.chrome_cache.as_deref().with_context(|| missing(class, "chrome_cache"))
}

fn missing(class: ClassName, key: &str) -> String {
  format!("disk_sweep.classes.{}.{key} is missing: the class reads it", class.as_str())
}

//! The per-path record of an apply run. Each run that considers a path writes one line for it into `<UTC>.tsv` in the
//! disk-sweep directory: the class, the bytes its removal freed (zero unless it was deleted), the path, and what became
//! of it. The file records what the run did; the sweep never reads it back.

use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use charliebot_core::paths;
use chrono::{DateTime, Utc};

use crate::config::ClassName;

/// The directory under the profile home that holds the record files.
pub const DIR_NAME: &str = "disk-sweep";

/// The record directory of the profile home `home`.
pub fn dir_in(home: &Path) -> PathBuf {
  home.join(DIR_NAME)
}

/// What an apply run did with one path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PathResult {
  Deleted,
  /// The path stayed, for the reason named: `in-use`, `socket`, `fifo`, `changed`, `unreadable`, `other-owner`, a session path removal
  /// guard's code, or a worktree skip reason.
  Kept(String),
  /// The path was gone before the run reached it.
  Gone,
  /// The path could not be removed; the run goes on and the run is a failure.
  Failed(String),
  /// The run stopped before it reached the path.
  NotRun,
}

impl PathResult {
  fn record_text(&self) -> String {
    match self {
      Self::Deleted => "deleted".to_string(),
      Self::Kept(reason) => format!("kept:{reason}"),
      Self::Gone => "gone".to_string(),
      Self::Failed(reason) => format!("failed:{reason}"),
      Self::NotRun => "not-run".to_string(),
    }
  }
}

/// One path an apply run considered: its listed bytes, the bytes its removal freed, and what became of it. `freed` is
/// zero unless the path was deleted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathOutcome {
  pub class: ClassName,
  pub bytes: u64,
  pub freed: u64,
  pub path: PathBuf,
  pub result: PathResult,
}

/// Writes `outcomes` into a new record file in `dir`, named for `now`, and returns its path. An existing file of that
/// name is an error: a run never overwrites another run's record.
pub(crate) fn write(dir: &Path, now: DateTime<Utc>, outcomes: &[PathOutcome]) -> Result<PathBuf> {
  fs::create_dir_all(dir)
    .with_context(|| format!("creating disk sweep records directory {}", dir.display()))?;
  let path = dir.join(format!("{}.tsv", now.format("%Y%m%dT%H%M%SZ")));
  let mut file = OpenOptions::new()
    .write(true)
    .create_new(true)
    .open(&path)
    .with_context(|| format!("creating disk sweep record {}", path.display()))?;
  let mut text = String::new();
  for outcome in outcomes {
    let fields = [
      outcome.class.as_str().to_string(),
      outcome.freed.to_string(),
      paths::display(&outcome.path),
      outcome.result.record_text(),
    ];
    let line = fields
      .iter()
      .map(|field| field.replace(['\t', '\r', '\n'], " "))
      .collect::<Vec<_>>()
      .join("\t");
    text.push_str(&line);
    text.push('\n');
  }
  file
    .write_all(text.as_bytes())
    .with_context(|| format!("writing disk sweep record {}", path.display()))?;
  Ok(path)
}

/// The bytes available to unprivileged writers on the file system that holds `path`.
pub fn free_bytes(path: &Path) -> Result<u64> {
  let name = CString::new(path.as_os_str().as_bytes())
    .with_context(|| format!("path {} holds a NUL byte", path.display()))?;
  // SAFETY: a zeroed `statvfs` is a valid out-parameter, and `name` is a NUL-terminated path that outlives the call.
  let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
  // SAFETY: as above; the call writes only into `stat`.
  let status = unsafe { libc::statvfs(name.as_ptr(), &mut stat) };
  if status != 0 {
    return Err(std::io::Error::last_os_error())
      .with_context(|| format!("reading free space of {}", path.display()));
  }
  Ok(stat.f_bavail.saturating_mul(stat.f_frsize))
}

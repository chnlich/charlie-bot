//! The `run_files` class: the files of the runs of closed and archived sessions, aged from the session's close, and each
//! such session's pre-land checkout (`<session>/pre-land-tree`), which is selected as soon as the session is closed.
//! Each run directory's entries are candidates, except the files a closed session keeps: the run record, and the run's
//! conclusion (`report.md`, `findings.md`, `conclusion.md`). A session's chat, metadata, memo and every other file
//! outside `data/runs/` and the checkout are never candidates. Each candidate is removed through the session path removal
//! hook; its tree is not rechecked against its age at removal, because the close time is read once per session per
//! selection. A removed checkout leaves its registration in the repository until the next pre-land check there makes a
//! checkout: it runs `git worktree prune` first.
//!
//! The session store is this class's own root, so a protected path that is the store itself does not refuse the
//! class's entries, which lie under it. Every other protected path still refuses an entry it overlaps, and an entry
//! must lie in a run directory of a session in the store, or be such a session's checkout.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use charliebot_core::config::sessions_dir_in;
use charliebot_core::paths;
use charliebot_store::layout;
use charliebot_store::run_conclusion::{
  CONCLUSION_FILE_NAME, FINDINGS_FILE_NAME, REPORT_FILE_NAME,
};
use charliebot_store::run_records::RUN_METADATA_NAME;
use chrono::{DateTime, TimeDelta, Utc};

use super::age::{Scan, TreeScan};
use super::closed;
use super::roots::{Vanished, children_of};
use super::types::{Candidate, ClassScan, Inputs};
use super::{guards, keys};
use crate::config::{ClassConfig, ClassName};
use crate::realpath_memo::RealpathMemo;
use charliebot_core::deadline::Deadline;

/// The run files a closed or archived session keeps: the run record, the report and findings the review path reads, and
/// the kept conclusion. The names of the last three are the store's run-conclusion constants.
const KEPT_RUN_FILE_NAMES: [&str; 4] =
  [RUN_METADATA_NAME, REPORT_FILE_NAME, FINDINGS_FILE_NAME, CONCLUSION_FILE_NAME];

/// The candidates of the closed sessions: each one's pre-land checkout, and, once it is closed more than the class's
/// days, each entry of each run directory except the kept run files. A tree with a socket or named pipe is no candidate.
/// The deadline is checked before each session and each entry.
pub(super) fn select(
  settings: &ClassConfig,
  protected: &[PathBuf],
  inputs: &Inputs,
  deadline: &Deadline,
) -> Result<ClassScan> {
  let days = keys::days(ClassName::RunFiles, settings)?;
  let sessions = sessions_dir_in(&inputs.home);
  let Some(children) = children_of(&sessions, Vanished::Skip)? else {
    return Ok(scanned(Vec::new(), false));
  };
  let real_root = paths::realpath(&sessions);
  // The entries of a run share their parent, which is resolved once; the delete stage rechecks each entry afresh.
  let parents = RealpathMemo::default();
  let mut candidates = Vec::new();
  for session in children.into_iter().filter(|child| child.metadata.is_dir()) {
    if deadline.expired() {
      return Ok(scanned(candidates, true));
    }
    // The checkout and the runs are listed before the close time is read, so a session with neither costs no chat-log
    // read.
    let tree = layout::pre_land_tree_dir(&session.path);
    let has_tree = fs::symlink_metadata(&tree).is_ok_and(|metadata| metadata.is_dir());
    let mut runs =
      children_of(&layout::runs_dir(&session.path), Vanished::Skip)?.unwrap_or_default();
    runs.retain(|run| run.metadata.is_dir());
    if runs.is_empty() && !has_tree {
      continue;
    }
    let Some(closed) = closed::close_time(&session.path)? else {
      continue;
    };
    if has_tree {
      candidates.extend(candidate(&real_root, &tree, protected, &parents)?);
    }
    if !closed_longer_than(inputs.now, days, closed)? {
      continue;
    }
    for run in runs {
      let Some(entries) = children_of(&run.path, Vanished::Skip)? else {
        continue;
      };
      for entry in entries {
        if deadline.expired() {
          return Ok(scanned(candidates, true));
        }
        if !is_kept(&entry.path) {
          candidates.extend(candidate(&real_root, &entry.path, protected, &parents)?);
        }
      }
    }
  }
  Ok(scanned(candidates, false))
}

fn scanned(candidates: Vec<Candidate>, expired: bool) -> ClassScan {
  ClassScan { candidates, kept: Vec::new(), skipped: Vec::new(), expired }
}

/// The candidate at `entry` once it passes the entry check, or None when its tree vanished, cannot be read, or has a
/// socket or named pipe.
fn candidate(
  real_root: &Path,
  entry: &Path,
  protected: &[PathBuf],
  parents: &RealpathMemo,
) -> Result<Option<Candidate>> {
  let own = check_entry(real_root, entry, protected, Some(parents))?;
  let Scan::Tree(scan) = TreeScan::of(&own)? else {
    return Ok(None);
  };
  if scan.has_ipc_entry() {
    return Ok(None);
  }
  Ok(Some(Candidate {
    path: own,
    bytes: scan.bytes,
    root: real_root.to_path_buf(),
    uv_cache: None,
    devin_session: None,
  }))
}

/// The entry check of a `run_files` entry, used by the selection and by the delete stage. The store's own path is left
/// out of the protected paths the entry is checked against, since the entry lies under it; every other protected path
/// still applies. The entry must be the pre-land checkout of a session directly under `real_root`, or lie directly in
/// `<session>/data/runs/<run>/` of one and not be a file a closed session keeps.
pub(super) fn check_entry(
  real_root: &Path,
  entry: &Path,
  protected: &[PathBuf],
  parents: Option<&RealpathMemo>,
) -> Result<PathBuf> {
  let outside_store = protected.iter().filter(|path| path.as_path() != real_root);
  let own = guards::check_entry(real_root, entry, outside_store, parents)?;
  let is_checkout = own.parent().is_some_and(|session| {
    session.parent() == Some(real_root) && layout::pre_land_tree_dir(session) == own
  });
  if is_checkout {
    return Ok(own);
  }
  let in_a_run = own
    .parent()
    .and_then(layout::session_dir_of_run)
    .is_some_and(|session| session.parent() == Some(real_root));
  if !in_a_run {
    bail!(
      "run_files entry {} is not inside a run directory of a session in {}",
      entry.display(),
      real_root.display()
    );
  }
  if is_kept(&own) {
    bail!("run_files entry {} is a file a closed session keeps", entry.display());
  }
  Ok(own)
}

/// Whether a run entry is one a closed session keeps.
fn is_kept(path: &Path) -> bool {
  path
    .file_name()
    .and_then(|name| name.to_str())
    .is_some_and(|name| KEPT_RUN_FILE_NAMES.contains(&name))
}

/// Whether `closed` lies more than `days` days before `now`. The boundary is strict: a session closed exactly `days`
/// days ago keeps its run files.
fn closed_longer_than(now: DateTime<Utc>, days: u64, closed: DateTime<Utc>) -> Result<bool> {
  let days = i64::try_from(days)
    .with_context(|| format!("disk_sweep run_files days {days} is too large"))?;
  let age = TimeDelta::try_days(days)
    .with_context(|| format!("disk_sweep run_files days {days} is out of range"))?;
  Ok(now - closed > age)
}

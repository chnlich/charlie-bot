//! The `run_files` class: the files of the runs of closed and archived sessions, aged from the session's close. Each
//! run directory's entries are candidates, except the files a closed session keeps: the run record, and the run's
//! conclusion (`report.md`, `findings.md`, `conclusion.md`). A session's chat, metadata and memo lie outside
//! `data/runs/` and are never candidates. Each candidate is removed through the session path removal hook; its tree is
//! not rechecked against its age at removal, because the close time is read once per session per selection.
//!
//! The session store is this class's own root, so a protected path that is the store itself does not refuse the
//! class's entries, which lie under it. Every other protected path still refuses an entry it overlaps, and an entry
//! must lie in a run directory of a session in the store.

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
use super::deadline::Deadline;
use super::roots::{Vanished, children_of};
use super::types::{Candidate, ClassScan, Inputs};
use super::{guards, keys};
use crate::config::{ClassConfig, ClassName};
use crate::realpath_memo::RealpathMemo;

/// The run files a closed or archived session keeps: the run record, the report and findings the review path reads, and
/// the kept conclusion. The names of the last three are the store's run-conclusion constants.
const KEPT_RUN_FILE_NAMES: [&str; 4] =
  [RUN_METADATA_NAME, REPORT_FILE_NAME, FINDINGS_FILE_NAME, CONCLUSION_FILE_NAME];

/// The candidates of the sessions closed more than the class's days ago: each entry of each run directory, except the
/// kept run files, whose tree has no socket or named pipe. The deadline is checked before each session and each entry.
pub(super) fn select(
  settings: &ClassConfig,
  protected: &[PathBuf],
  inputs: &Inputs,
  deadline: &Deadline,
) -> Result<ClassScan> {
  let days = keys::days(ClassName::RunFiles, settings)?;
  let sessions = sessions_dir_in(&inputs.home);
  let Some(children) = children_of(&sessions, Vanished::Skip)? else {
    return Ok(ClassScan {
      candidates: Vec::new(),
      kept: Vec::new(),
      skipped: Vec::new(),
      expired: false,
    });
  };
  let real_root = paths::realpath(&sessions);
  // The entries of a run share their parent, which is resolved once; the delete stage rechecks each entry afresh.
  let parents = RealpathMemo::default();
  let mut candidates = Vec::new();
  for session in children.into_iter().filter(|child| child.metadata.is_dir()) {
    if deadline.expired() {
      return Ok(ClassScan { candidates, kept: Vec::new(), skipped: Vec::new(), expired: true });
    }
    // The runs are listed before the close time is read, so a session with no runs costs no chat-log read.
    let Some(runs) = children_of(&layout::runs_dir(&session.path), Vanished::Skip)? else {
      continue;
    };
    let runs: Vec<_> = runs.into_iter().filter(|run| run.metadata.is_dir()).collect();
    if runs.is_empty() {
      continue;
    }
    let Some(closed) = closed::close_time(&session.path)? else {
      continue;
    };
    if !closed_longer_than(inputs.now, days, closed)? {
      continue;
    }
    for run in runs {
      let Some(entries) = children_of(&run.path, Vanished::Skip)? else {
        continue;
      };
      for entry in entries {
        if deadline.expired() {
          return Ok(ClassScan {
            candidates,
            kept: Vec::new(),
            skipped: Vec::new(),
            expired: true,
          });
        }
        if is_kept(&entry.path) {
          continue;
        }
        let own = check_entry(&real_root, &entry.path, protected, Some(&parents))?;
        let Scan::Tree(scan) = TreeScan::of(&own)? else {
          continue;
        };
        if scan.has_ipc_entry() {
          continue;
        }
        candidates.push(Candidate {
          path: own,
          bytes: scan.bytes,
          root: real_root.clone(),
          uv_cache: None,
          devin_session: None,
        });
      }
    }
  }
  Ok(ClassScan { candidates, kept: Vec::new(), skipped: Vec::new(), expired: false })
}

/// The entry check of a `run_files` entry, used by the selection and by the delete stage. The store's own path is left
/// out of the protected paths the entry is checked against, since the entry lies under it; every other protected path
/// still applies. The entry must lie directly in `<session>/data/runs/<run>/` for a session directly under `real_root`,
/// and must not be a file a closed session keeps.
pub(super) fn check_entry(
  real_root: &Path,
  entry: &Path,
  protected: &[PathBuf],
  parents: Option<&RealpathMemo>,
) -> Result<PathBuf> {
  let outside_store = protected.iter().filter(|path| path.as_path() != real_root);
  let own = guards::check_entry(real_root, entry, outside_store, parents)?;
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

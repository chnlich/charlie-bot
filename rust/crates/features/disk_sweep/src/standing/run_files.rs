//! The `run_files` class: the files of the runs of closed and archived sessions, aged from the session's close. Each
//! run directory's entries are candidates, except the files a closed session keeps: the run record, and the run's
//! conclusion (`report.md`, `findings.md`, `conclusion.md`). A session's chat, metadata and memo lie outside
//! `data/runs/` and are never candidates. Each candidate is removed through the session path removal hook; its tree is
//! not rechecked against its age at removal, because the close time is read once per session per selection.

use std::path::PathBuf;

use anyhow::{Context, Result};
use charliebot_core::config::sessions_dir_in;
use charliebot_core::paths;
use charliebot_store::layout;
use charliebot_store::run_records::RUN_METADATA_NAME;
use charliebot_tasks::review::{FINDINGS_FILE_NAME, REPORT_FILE_NAME};
use chrono::{DateTime, TimeDelta, Utc};

use super::closed;
use super::deadline::Deadline;
use super::roots::{Vanished, children_of};
use super::types::{Candidate, ClassScan, Inputs};
use super::{age, guards, keys};
use crate::config::{ClassConfig, ClassName};

/// The run files a closed or archived session keeps: the run record, the report and findings the review path reads, and
/// the conclusion file. The report and findings names are the review module's constants. No constant names the
/// conclusion file yet, so its name is spelled here.
const KEPT_RUN_FILE_NAMES: [&str; 4] =
  [RUN_METADATA_NAME, REPORT_FILE_NAME, FINDINGS_FILE_NAME, "conclusion.md"];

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
    return Ok(ClassScan { candidates: Vec::new(), kept: Vec::new(), expired: false });
  };
  let real_root = paths::realpath(&sessions);
  let mut candidates = Vec::new();
  for session in children.into_iter().filter(|child| child.metadata.is_dir()) {
    if deadline.expired() {
      return Ok(ClassScan { candidates, kept: Vec::new(), expired: true });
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
          return Ok(ClassScan { candidates, kept: Vec::new(), expired: true });
        }
        if is_kept(&entry.path) {
          continue;
        }
        let own = guards::check_entry(&real_root, &entry.path, protected)?;
        let Some(scan) = age::TreeScan::of(&own)? else {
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
        });
      }
    }
  }
  Ok(ClassScan { candidates, kept: Vec::new(), expired: false })
}

/// Whether a run entry is one a closed session keeps.
fn is_kept(path: &std::path::Path) -> bool {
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

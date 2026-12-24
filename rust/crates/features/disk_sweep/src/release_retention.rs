//! The release program's use of the standing `release_logs` class: it selects and removes the logs of the installed
//! releases' log root past the retention line, through the class's own selector, guards and age check.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Result, bail};
use charliebot_core::home::release_logs_dir;
use charliebot_core::paths;
use chrono::{DateTime, Utc};

use crate::config::{ClassConfig, ClassName, DiskSweepConfig};
use crate::process::UnreadableProcesses;
use crate::standing::deadline::{Deadline, SystemClock};
use crate::standing::{
  ApplyContext, ApplyOutcome, ClassSelection, HostServices, Inputs, apply, current_uid,
  protected_paths, select, split_in_use,
};

/// Release logs older than this many days are eligible for cleanup.
pub const RELEASE_LOG_RETENTION_DAYS: u64 = 7;
/// The five newest logs stay regardless of age.
pub const RELEASE_LOG_KEEP_NEWEST: usize = 5;
/// Maximum time a release log cleanup may spend scanning and deleting.
pub const RELEASE_LOG_RUN_DEADLINE_SECONDS: u64 = 600;

/// Inputs for the release program's use of the existing `release_logs` class.
pub struct RetentionRequest<'a> {
  pub log_root: PathBuf,
  pub releases_dir: PathBuf,
  pub home: PathBuf,
  pub services: HostServices,
  pub protected: Vec<PathBuf>,
  pub now: DateTime<Utc>,
  pub proc_root: &'a Path,
}

/// What one selection of release logs found: the candidates the class selected, and the processes the guard could not
/// read. A process the guard cannot read does not stop the selection, as in `disk-sweep list`.
#[derive(Debug)]
pub struct ReleaseSelection {
  pub classes: Vec<ClassSelection>,
  pub unreadable: UnreadableProcesses,
}

/// Selects release logs with the standing class's selector, reference guards, and process checks. A real read error of
/// the process table, or a selection the run deadline cut short, is an error.
pub fn select_for_release(request: &RetentionRequest<'_>) -> Result<ReleaseSelection> {
  let config = retention_config(request);
  let deadline = Deadline::start(Arc::new(SystemClock), Some(RELEASE_LOG_RUN_DEADLINE_SECONDS));
  let inputs = Inputs {
    now: request.now,
    uid: current_uid(),
    home: request.home.clone(),
    services: request.services.clone(),
    session_remove: None,
    codex_homes: Vec::new(),
  };
  let selection = select(&config, inputs, &deadline)?;
  if selection.expired {
    bail!("the release log scan exceeded its {RELEASE_LOG_RUN_DEADLINE_SECONDS} second deadline");
  }
  let mut classes = selection.classes;
  let unreadable = split_in_use(&mut classes, request.proc_root)?;
  Ok(ReleaseSelection { classes, unreadable })
}

/// Applies a selection from [`select_for_release`] with the standing class's final guards and age check.
pub fn apply_for_release(
  selections: &[ClassSelection],
  request: &RetentionRequest<'_>,
) -> Result<ApplyOutcome> {
  let config = retention_config(request);
  let protected = protected_paths(&config)?;
  let deadline = Deadline::start(Arc::new(SystemClock), Some(RELEASE_LOG_RUN_DEADLINE_SECONDS));
  Ok(apply(
    selections,
    &ApplyContext {
      now: request.now,
      protected: &protected,
      proc_root: request.proc_root,
      deadline: &deadline,
      home: &request.home,
      uid: current_uid(),
      session_remove: None,
    },
  ))
}

fn retention_config(request: &RetentionRequest<'_>) -> DiskSweepConfig {
  let real_home = paths::realpath(&expanded(&request.home));
  let canonical_log_root = paths::realpath(&release_logs_dir(&real_home));
  let real_log_root = paths::realpath(&expanded(&request.log_root));
  let protected = if real_log_root == canonical_log_root {
    request
      .protected
      .iter()
      .filter(|path| paths::realpath(&expanded(path)) != real_home)
      .cloned()
      .collect()
  } else {
    request.protected.clone()
  };
  let settings = ClassConfig {
    enabled: true,
    roots: Some(vec![request.log_root.clone()]),
    unchanged_hours: Some(RELEASE_LOG_RETENTION_DAYS * 24),
    days: None,
    uv_cache: None,
    chrome_cache: None,
    markers: None,
    keep_newest: Some(RELEASE_LOG_KEEP_NEWEST),
    releases_dir: Some(request.releases_dir.clone()),
  };
  DiskSweepConfig {
    reference_command: None,
    classes: BTreeMap::from([(ClassName::ReleaseLogs, settings)]),
    protected: Some(protected),
    run_deadline_seconds: Some(RELEASE_LOG_RUN_DEADLINE_SECONDS),
  }
}

fn expanded(path: &Path) -> PathBuf {
  PathBuf::from(paths::expanduser(&path.to_string_lossy()))
}

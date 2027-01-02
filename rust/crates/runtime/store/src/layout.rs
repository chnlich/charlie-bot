//! The layout of one session directory, `sessions/<id>/`: the paths the store builds inside it.
//!
//! Each function takes the session directory, so a caller holding only the sessions root joins the session id first.
//! The exceptions take a run directory: `session_dir_of_run` returns the session directory above it, and
//! `run_metadata_path` returns the run's record file. This module owns the directory names. `run_records` re-exports
//! `THREADS_DIR_NAME`. The metadata file name is owned by
//! `charliebot_core::metadata_slot`.

use std::path::{Path, PathBuf};

use charliebot_core::metadata_slot::METADATA_FILE_NAME;

pub const DATA_DIR_NAME: &str = "data";
pub const MASTER_RUNS_DIR_NAME: &str = "master_runs";
pub const THREADS_DIR_NAME: &str = "threads";
pub const RUNS_DIR_NAME: &str = "runs";
pub const TRIGGERS_DIR_NAME: &str = "triggers";
pub const LAUNCHES_DIR_NAME: &str = "launches";
pub const ARCHIVES_DIR_NAME: &str = "archives";
/// The directory of the session's artifact pages, beside its `data` directory.
pub const ARTIFACTS_DIR_NAME: &str = "artifacts";
pub const CHAT_EVENTS_FILE_NAME: &str = "chat_events.jsonl";
/// The format version of the fact checkpoint ([`crate::fact_checkpoint`]). Its file name carries the version, so a
/// release reads only the checkpoints its own version wrote.
pub const FACT_CHECKPOINT_VERSION: u64 = 11;
/// The name a fact checkpoint had before the names carried a version. No release reads it.
pub const LEGACY_FACT_CHECKPOINT_FILE_NAME: &str = "fact_checkpoint.json";
const FACT_CHECKPOINT_FILE_PREFIX: &str = "fact_checkpoint.v";
const FACT_CHECKPOINT_FILE_SUFFIX: &str = ".json";
pub const MEMO_FILE_NAME: &str = "memo.md";
/// The checkout that the pre-land check of a task's landing tests, in the task session's directory. The landing and
/// the disk sweep remove it, and its users hold [`PRE_LAND_LOCK_FILE_NAME`] while they do.
pub const PRE_LAND_TREE_DIR_NAME: &str = "pre-land-tree";
/// The file lock of the pre-land checkout, beside it.
pub const PRE_LAND_LOCK_FILE_NAME: &str = "pre-land.lock";

/// The session's metadata file.
pub fn metadata_path(session_dir: &Path) -> PathBuf {
  session_dir.join(METADATA_FILE_NAME)
}

/// The session's `data` directory: its live chat events, archives, runs and legacy master runs.
pub fn data_dir(session_dir: &Path) -> PathBuf {
  session_dir.join(DATA_DIR_NAME)
}

/// The directory that holds each run of the session.
pub fn runs_dir(session_dir: &Path) -> PathBuf {
  data_dir(session_dir).join(RUNS_DIR_NAME)
}

/// The directory of one run of the session.
pub fn run_dir(session_dir: &Path, run_id: &str) -> PathBuf {
  runs_dir(session_dir).join(run_id)
}

/// The record file of the run whose directory is `run_dir`.
pub fn run_metadata_path(run_dir: &Path) -> PathBuf {
  run_dir.join(METADATA_FILE_NAME)
}

/// The session directory that holds `run_dir`, which has the shape `<session>/data/runs/<run>`. `None` when the
/// path has another shape.
pub fn session_dir_of_run(run_dir: &Path) -> Option<&Path> {
  let runs =
    run_dir.parent().filter(|path| path.file_name().is_some_and(|name| name == RUNS_DIR_NAME))?;
  let data =
    runs.parent().filter(|path| path.file_name().is_some_and(|name| name == DATA_DIR_NAME))?;
  data.parent()
}

/// The directory of the session's legacy master runs.
pub fn master_runs_dir(session_dir: &Path) -> PathBuf {
  data_dir(session_dir).join(MASTER_RUNS_DIR_NAME)
}

/// The directory of the session's archived chat-event files.
pub fn archives_dir(session_dir: &Path) -> PathBuf {
  data_dir(session_dir).join(ARCHIVES_DIR_NAME)
}

/// The live chat-event log of the session.
pub fn chat_events_path(session_dir: &Path) -> PathBuf {
  data_dir(session_dir).join(CHAT_EVENTS_FILE_NAME)
}

/// The persistent fact checkpoint of the session's history at the current format version
/// ([`crate::fact_checkpoint`]).
pub fn fact_checkpoint_path(session_dir: &Path) -> PathBuf {
  data_dir(session_dir).join(fact_checkpoint_file_name(FACT_CHECKPOINT_VERSION))
}

/// The file name of the fact checkpoint of format `version`: one file per version.
pub fn fact_checkpoint_file_name(version: u64) -> String {
  format!("{FACT_CHECKPOINT_FILE_PREFIX}{version}{FACT_CHECKPOINT_FILE_SUFFIX}")
}

/// The format version that a fact checkpoint file name carries. `None` for any other name, the legacy name included.
pub fn fact_checkpoint_version_of(file_name: &str) -> Option<u64> {
  file_name
    .strip_prefix(FACT_CHECKPOINT_FILE_PREFIX)?
    .strip_suffix(FACT_CHECKPOINT_FILE_SUFFIX)?
    .parse()
    .ok()
}

/// Whether `file_name` is a fact checkpoint file name, legacy or versioned.
pub fn is_fact_checkpoint_file_name(file_name: &str) -> bool {
  file_name == LEGACY_FACT_CHECKPOINT_FILE_NAME || fact_checkpoint_version_of(file_name).is_some()
}

/// The session's pre-land checkout.
pub fn pre_land_tree_dir(session_dir: &Path) -> PathBuf {
  session_dir.join(PRE_LAND_TREE_DIR_NAME)
}

/// The lock file of the session's pre-land checkout.
pub fn pre_land_lock_path(session_dir: &Path) -> PathBuf {
  session_dir.join(PRE_LAND_LOCK_FILE_NAME)
}

/// The directory of the session's artifact pages.
pub fn artifacts_dir(session_dir: &Path) -> PathBuf {
  session_dir.join(ARTIFACTS_DIR_NAME)
}

/// The session's memo file: the agent-owned record of the agreements and facts this session holds. A manager session
/// keeps one, and the agent reads its whole text after each context reorganization.
pub fn memo_path(session_dir: &Path) -> PathBuf {
  session_dir.join(MEMO_FILE_NAME)
}

/// The directory of the session's legacy threads.
pub fn threads_dir(session_dir: &Path) -> PathBuf {
  session_dir.join(THREADS_DIR_NAME)
}

/// The directory of the session's delayed triggers.
pub fn triggers_dir(session_dir: &Path) -> PathBuf {
  session_dir.join(TRIGGERS_DIR_NAME)
}

/// The directory of the session's `--cmd` launch records: one `<launch_id>/metadata.json` per launch.
pub fn launches_dir(session_dir: &Path) -> PathBuf {
  session_dir.join(LAUNCHES_DIR_NAME)
}

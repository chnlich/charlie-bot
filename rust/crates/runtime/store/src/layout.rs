//! The layout of one session directory, `sessions/<id>/`: the paths the store builds inside it.
//!
//! Each function takes the session directory, so a caller holding only the sessions root joins the session id first.
//! The one exception is `session_dir_of_run`, which takes a run directory and returns the session directory above it.
//! This module owns the directory names. `run_records` re-exports the ones it uses. The metadata file name is owned by
//! `charliebot_core::metadata_slot`.

use std::path::{Path, PathBuf};

use charliebot_core::metadata_slot::METADATA_FILE_NAME;

pub const DATA_DIR_NAME: &str = "data";
pub const MASTER_RUNS_DIR_NAME: &str = "master_runs";
pub const THREADS_DIR_NAME: &str = "threads";
pub const RUNS_DIR_NAME: &str = "runs";
pub const TRIGGERS_DIR_NAME: &str = "triggers";
pub const ARCHIVES_DIR_NAME: &str = "archives";
pub const CHAT_EVENTS_FILE_NAME: &str = "chat_events.jsonl";
pub const FACT_CHECKPOINT_FILE_NAME: &str = "fact_checkpoint.json";
pub const MEMO_FILE_NAME: &str = "memo.md";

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

/// The session directory that holds `run_dir`, which has the shape `<session>/data/runs/<run>`. `None` when the
/// path has another shape.
pub fn session_dir_of_run(run_dir: &Path) -> Option<&Path> {
  let runs = run_dir.parent().filter(|path| path.file_name().is_some_and(|name| name == RUNS_DIR_NAME))?;
  let data = runs.parent().filter(|path| path.file_name().is_some_and(|name| name == DATA_DIR_NAME))?;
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

/// The startup-only fact checkpoint of the session's history ([`crate::fact_checkpoint`]).
pub fn fact_checkpoint_path(session_dir: &Path) -> PathBuf {
  data_dir(session_dir).join(FACT_CHECKPOINT_FILE_NAME)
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

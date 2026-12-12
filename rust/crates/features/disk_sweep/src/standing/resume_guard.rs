//! The resume guard: the ids the sessions still resume. A session's `cc_session_id` and each of its run records'
//! `native_session_id` name a transcript that the session continues, so a transcript path that names one is kept. A
//! record that cannot be read fails the whole run, so no transcript is selected from a partial list.

use std::collections::HashMap;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use charliebot_store::layout;
use charliebot_store::metadata::{CC_SESSION_ID_FIELD, MetadataReadError, read_metadata_object};
use charliebot_store::run_records::{RUN_METADATA_NAME, read_run_record_file};
use serde_json::{Map, Value};

/// The length of a UUID as its text form, the id a codex rollout file name ends in.
const UUID_LEN: usize = 36;
/// The suffixes a transcript file or sidecar name carries.
const TRANSCRIPT_SUFFIXES: [&str; 3] = [".jsonl", ".json", ".d"];

/// The ids the sessions under `sessions` resume, each with the record file that names it: a session's `cc_session_id`
/// names its metadata file, and a run record's `native_session_id` names the run's record file. The first record that
/// names an id is the one kept. A session or run without a record names nothing; a missing sessions directory, a record
/// that is not a JSON object or a run record that does not decode is an error.
pub(super) fn load(sessions: &Path) -> Result<HashMap<String, PathBuf>> {
  let mut ids = HashMap::new();
  for session in directories(sessions)
    .with_context(|| format!("reading sessions directory {}", sessions.display()))?
  {
    let metadata = layout::metadata_path(&session);
    if let Some(object) = session_object(&metadata)?
      && let Some(id) = cc_session_id(&object, &metadata)?
    {
      ids.entry(id).or_insert_with(|| metadata.clone());
    }
    for run in run_directories(&layout::runs_dir(&session))? {
      let record_path = run.join(RUN_METADATA_NAME);
      match read_run_record_file(&record_path) {
        Ok(record) => {
          if let Some(id) = record.native_session_id.filter(|id| !id.is_empty()) {
            ids.entry(id).or_insert_with(|| record_path.clone());
          }
        }
        Err(MetadataReadError::Io(error)) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => {
          return Err(error)
            .with_context(|| format!("reading run record {}", record_path.display()));
        }
      }
    }
  }
  Ok(ids)
}

/// The record file that names a resume id in a transcript path: one of its path components, without its transcript
/// suffix, is an id, or a codex rollout's name ends in one. `None` when no id matches.
pub(super) fn names(ids: &HashMap<String, PathBuf>, path: &Path) -> Option<PathBuf> {
  path.components().filter_map(|component| component.as_os_str().to_str()).find_map(|component| {
    let stem = transcript_stem(component);
    ids.get(stem).or_else(|| trailing_id(stem).and_then(|id| ids.get(id))).cloned()
  })
}

/// A component without its transcript suffix: `<id>.jsonl`, `<id>.json` and `<id>.d` each name `<id>`.
fn transcript_stem(component: &str) -> &str {
  TRANSCRIPT_SUFFIXES.iter().find_map(|suffix| component.strip_suffix(suffix)).unwrap_or(component)
}

/// The UUID that ends a codex rollout's stem, `rollout-<time>-<id>`: the last 36 characters, when a `-` precedes them.
fn trailing_id(stem: &str) -> Option<&str> {
  let start = stem.len().checked_sub(UUID_LEN)?;
  let before = stem.get(..start)?;
  let id = stem.get(start..)?;
  before.ends_with('-').then_some(id)
}

/// The metadata object of the session at `path`, or `None` when the session has no metadata file.
fn session_object(path: &Path) -> Result<Option<Map<String, Value>>> {
  match read_metadata_object(path) {
    Ok(Some(object)) => Ok(Some(object)),
    Ok(None) => bail!("session metadata {} is not a JSON object", path.display()),
    Err(MetadataReadError::Io(error)) if error.kind() == ErrorKind::NotFound => Ok(None),
    Err(error) => {
      Err(error).with_context(|| format!("reading session metadata {}", path.display()))
    }
  }
}

/// The session's `cc_session_id`, or `None` when it is unset or empty. A value that is not a string is an error.
fn cc_session_id(object: &Map<String, Value>, path: &Path) -> Result<Option<String>> {
  match object.get(CC_SESSION_ID_FIELD) {
    None | Some(Value::Null) => Ok(None),
    Some(Value::String(id)) => Ok(Some(id.clone()).filter(|id| !id.is_empty())),
    Some(_) => bail!("{CC_SESSION_ID_FIELD} in {} is not a string", path.display()),
  }
}

/// The directories directly under `dir`, as the entries themselves: a symbolic link to a directory is not one.
fn directories(dir: &Path) -> io::Result<Vec<PathBuf>> {
  let mut found = Vec::new();
  for entry in fs::read_dir(dir)? {
    let entry = entry?;
    if entry.file_type()?.is_dir() {
      found.push(entry.path());
    }
  }
  found.sort();
  Ok(found)
}

/// The run directories of a session. A session without any run has no runs directory.
fn run_directories(runs: &Path) -> Result<Vec<PathBuf>> {
  match directories(runs) {
    Ok(found) => Ok(found),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
    Err(error) => Err(error).with_context(|| format!("reading runs directory {}", runs.display())),
  }
}

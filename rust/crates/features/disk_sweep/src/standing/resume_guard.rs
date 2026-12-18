//! The resume guard: the ids the sessions still resume. A session's `cc_session_id` and each of its run records'
//! `native_session_id` name a transcript that the session continues, so a transcript path that names one is kept. Each
//! id keeps every session that names it, so the closed-transcripts class can tell whether all its owners have closed. A
//! record that cannot be read fails the whole run, so no transcript is selected from a partial list. A session or run
//! directory that the load lists and then finds gone fails the run too: its records may have been read from a tree
//! that was changing under the load.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use charliebot_store::layout;
use charliebot_store::metadata::{CC_SESSION_ID_FIELD, read_metadata_object};
use charliebot_store::run_records::{RUN_METADATA_NAME, read_run_record_file};
use serde_json::{Map, Value};

use super::observed;

/// The length of a UUID as its text form, the id a codex rollout file name ends in.
const UUID_LEN: usize = 36;
/// The suffixes a transcript file or sidecar name carries.
const TRANSCRIPT_SUFFIXES: [&str; 3] = [".jsonl", ".json", ".d"];

/// A session that names a resume id, with the record file that names it.
pub(super) struct Named {
  /// The metadata file or run record file that names the id.
  pub(super) record: PathBuf,
  /// The session directory the record belongs to.
  pub(super) session: PathBuf,
}

/// Every resume id the sessions name, each with every session that names it, in the order the sessions are listed.
pub(super) type Ids = HashMap<String, Vec<Named>>;

/// The ids the sessions under `sessions` resume: a session's `cc_session_id` names its metadata file, and a run record's
/// `native_session_id` names the run's record file. A session or run without a record names nothing; a missing sessions
/// directory, a record that is not a JSON object or a run record that does not decode is an error, and so is a listed
/// session or run directory that is gone when the load is done with it.
pub(super) fn load(sessions: &Path) -> Result<Ids> {
  let mut ids: Ids = HashMap::new();
  for session in directories(sessions)
    .with_context(|| format!("reading sessions directory {}", sessions.display()))?
  {
    let metadata = layout::metadata_path(&session);
    if let Some(object) = session_object(&metadata)?
      && let Some(id) = cc_session_id(&object, &metadata)?
    {
      ids.entry(id).or_default().push(Named { record: metadata.clone(), session: session.clone() });
    }
    for run in run_directories(&layout::runs_dir(&session))? {
      let record_path = run.join(RUN_METADATA_NAME);
      if let Some(record) = observed::read_if_present(&record_path, read_run_record_file)?
        && let Some(id) = record.native_session_id.filter(|id| !id.is_empty())
      {
        ids
          .entry(id)
          .or_default()
          .push(Named { record: record_path.clone(), session: session.clone() });
      }
      observed::require(&run)?;
    }
    observed::require(&session)?;
  }
  Ok(ids)
}

/// The names a transcript path carries: each of its path components, without its transcript suffix, that is an id, and
/// a codex rollout's name, whose trailing UUID is an id. The names come in path order, and none is empty.
pub(super) fn named<'a>(ids: &'a Ids, path: &Path) -> Vec<&'a Named> {
  path
    .components()
    .filter_map(|component| component.as_os_str().to_str())
    .flat_map(|component| {
      let stem = transcript_stem(component);
      let direct = ids.get(stem);
      let trailing = trailing_id(stem).and_then(|id| ids.get(id));
      direct.into_iter().chain(trailing).flatten()
    })
    .collect()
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
pub(super) fn session_object(path: &Path) -> Result<Option<Map<String, Value>>> {
  match observed::read_if_present(path, read_metadata_object)? {
    None => Ok(None),
    Some(None) => bail!("session metadata {} is not a JSON object", path.display()),
    Some(Some(object)) => Ok(Some(object)),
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
  if !observed::present(runs)? {
    return Ok(Vec::new());
  }
  directories(runs).with_context(|| format!("reading runs directory {}", runs.display()))
}

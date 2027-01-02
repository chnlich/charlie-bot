//! The close time of a session. A session closes at its latest `task_closed` event. An archived session with no close
//! event closed at its `updated_at`; `run_files` ages from that time. `latest_closed_at` and `ClosedSessions` count
//! only a task close, so an archived session's transcripts stay: it can resume by itself. A session whose latest
//! lifecycle event reopens it has no close time. The lifecycle read itself lives in `charliebot_store::session_lifecycle`;
//! `ClosedSessions` keeps each session's answer for the selection's later units.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use charliebot_core::event_types;
use charliebot_store::layout;
use charliebot_store::metadata::{STATUS_FIELD, SessionStatus, UPDATED_AT_FIELD};
use charliebot_store::session_lifecycle::{
  closed_timestamp, event_kind, latest_lifecycle, parse_timestamp,
};
use chrono::{DateTime, Utc};
use serde_json::Value;

use charliebot_store::metadata::UtcDateTime;

use super::resume_guard::session_object;

/// The close time of the session at `session_dir` when the session closed at a `task_closed` event: its latest lifecycle
/// event is that close. `None` for every other session, so a task that was never closed is never aged from its close.
pub(crate) fn latest_closed_at(session_dir: &Path) -> Result<Option<DateTime<Utc>>> {
  charliebot_store::session_lifecycle::latest_closed_at(session_dir).map(|closed| closed.map(utc))
}

/// The close time of the session at `session_dir`: its latest `task_closed` time, or for an archived session whose latest
/// lifecycle event is not a reopen, its `updated_at`. `None` for an open session and for a session that reopened last.
pub(crate) fn close_time(session_dir: &Path) -> Result<Option<DateTime<Utc>>> {
  let latest = latest_lifecycle(session_dir)?;
  match latest.as_ref().and_then(event_kind) {
    Some(event_types::TASK_CLOSED) => {
      latest.as_ref().map(closed_timestamp).transpose().map(|closed| closed.map(utc))
    }
    Some(event_types::TASK_REOPENED) => Ok(None),
    _ => archived_updated_at(session_dir),
  }
}

/// The sessions a selection has judged, each read once: whether their task has closed.
#[derive(Default)]
pub(super) struct ClosedSessions {
  closed: HashMap<PathBuf, bool>,
}

impl ClosedSessions {
  /// Whether the session at `session_dir` has closed its task. An archived session is not closed by its archive: an
  /// archived session can resume by itself, so its transcript stays.
  pub(super) fn is_closed(&mut self, session_dir: &Path) -> Result<bool> {
    if let Some(&known) = self.closed.get(session_dir) {
      return Ok(known);
    }
    let closed = latest_closed_at(session_dir)?.is_some();
    self.closed.insert(session_dir.to_path_buf(), closed);
    Ok(closed)
  }
}

/// The `updated_at` of the session at `session_dir` when its metadata says it is archived, or `None` when it is not.
fn archived_updated_at(session_dir: &Path) -> Result<Option<DateTime<Utc>>> {
  let metadata_path = layout::metadata_path(session_dir);
  let Some(object) = session_object(&metadata_path)? else {
    return Ok(None);
  };
  if object.get(STATUS_FIELD).and_then(Value::as_str) != Some(SessionStatus::Archived.as_str()) {
    return Ok(None);
  }
  let updated = object.get(UPDATED_AT_FIELD).and_then(Value::as_str).with_context(|| {
    format!("archived session metadata {} has no updated_at", metadata_path.display())
  })?;
  parse_timestamp(updated).map(|time| Some(utc(time)))
}

/// A store timestamp as the sweep's chrono time.
fn utc(value: UtcDateTime) -> DateTime<Utc> {
  let inner = value.into_inner();
  DateTime::from_timestamp(inner.unix_timestamp(), inner.nanosecond())
    .expect("a stored timestamp fits chrono's range")
}

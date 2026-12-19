//! The close time of a session. A session closes at its latest `task_closed` event. An archived session with no close
//! event closed at its `updated_at`; `run_files` ages from that time. `latest_closed_at` and `ClosedSessions` count
//! only a task close, so an archived session's transcripts stay: it can resume by itself. A session whose latest
//! lifecycle event reopens it has no close time. The chat log is read through its archives and live log in full, so
//! each session costs one read per selection; `ClosedSessions` keeps the answer for the selection's later units.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use charliebot_core::event_types;
use charliebot_store::chat_events::{self, LineRule, LogReadError};
use charliebot_store::layout;
use charliebot_store::metadata::{STATUS_FIELD, SessionStatus, UPDATED_AT_FIELD};
use chrono::{DateTime, Utc};
use serde_json::Value;

use super::resume_guard::session_object;

/// The close time of the session at `session_dir` when the session closed at a `task_closed` event: its latest lifecycle
/// event is that close. `None` for every other session, so a task that was never closed is never aged from its close.
pub(crate) fn latest_closed_at(session_dir: &Path) -> Result<Option<DateTime<Utc>>> {
  match latest_lifecycle(session_dir)? {
    Some(event) if event_kind(&event) == Some(event_types::TASK_CLOSED) => {
      closed_timestamp(&event).map(Some)
    }
    _ => Ok(None),
  }
}

/// The close time of the session at `session_dir`: its latest `task_closed` time, or for an archived session whose latest
/// lifecycle event is not a reopen, its `updated_at`. `None` for an open session and for a session that reopened last.
pub(crate) fn close_time(session_dir: &Path) -> Result<Option<DateTime<Utc>>> {
  let latest = latest_lifecycle(session_dir)?;
  match latest.as_ref().and_then(event_kind) {
    Some(event_types::TASK_CLOSED) => latest.as_ref().map(closed_timestamp).transpose(),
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

/// The latest lifecycle event of the session at `session_dir`, read through its archives and live log. A line that is
/// not JSON is reported as `disk_sweep_chat_event_skipped` and skipped, so one torn line does not stop the scan of the
/// lines after it. A line that decodes to something other than an object still fails the scan.
fn latest_lifecycle(session_dir: &Path) -> Result<Option<Value>> {
  let event_paths = chat_events::session_log_paths(session_dir).with_context(|| {
    format!("reading directory {}", layout::archives_dir(session_dir).display())
  })?;
  let mut latest = None;
  for event_path in event_paths {
    let lines = chat_events::read_chat_lines(&event_path, LineRule::PerLine)
      .with_context(|| format!("reading chat events {}", event_path.display()))?;
    for line in lines {
      let line = match line {
        Ok(line) => line,
        Err(LogReadError::Line { number, error, .. }) => {
          return Err(error).with_context(|| format!("reading {}:{number}", event_path.display()));
        }
        Err(error) => return Err(error.into()),
      };
      let event: Value = match line.decode() {
        Ok(event) => event,
        Err(error) => {
          tracing::warn!(
            path = %event_path.display(),
            line = line.number,
            error = %error,
            "disk_sweep_chat_event_skipped"
          );
          continue;
        }
      };
      event.as_object().with_context(|| {
        format!("chat event at {}:{} is not an object", event_path.display(), line.number)
      })?;
      if [event_types::CLONE_START, event_types::TASK_CLOSED, event_types::TASK_REOPENED]
        .contains(&event_kind(&event).unwrap_or_default())
      {
        latest = Some(event);
      }
    }
  }
  Ok(latest)
}

/// The `type` of a chat event, or `None` when it has none.
fn event_kind(event: &Value) -> Option<&str> {
  event.get("type").and_then(Value::as_str)
}

/// The time a `task_closed` event records.
fn closed_timestamp(event: &Value) -> Result<DateTime<Utc>> {
  let timestamp = event
    .get("timestamp")
    .and_then(Value::as_str)
    .with_context(|| "task_closed event has no timestamp")?;
  parse_timestamp(timestamp)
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
  parse_timestamp(updated).map(Some)
}

fn parse_timestamp(timestamp: &str) -> Result<DateTime<Utc>> {
  Ok(
    DateTime::parse_from_rfc3339(timestamp)
      .with_context(|| format!("invalid session timestamp: {timestamp}"))?
      .with_timezone(&Utc),
  )
}

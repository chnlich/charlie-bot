//! The local readback of a request whose reply was lost. A sent-but-lost archive, cancel or reparent asks the session's
//! own chat log whether the request's fact was written. A missing log proves nothing, and a read error stops the
//! readback, naming the file and the physical line: a readback that skipped the line could report the wrong answer.

use std::io::ErrorKind;
use std::path::Path;

use charliebot_cli_common::exit::CliExit;
use charliebot_core::{config, event_types, text_repr};
use charliebot_store::chat_events::{self, LineRule, LogLine, LogLines, LogReadError};
use charliebot_store::handed_page::links_page;
use charliebot_store::metadata::{
  TASK_PARENT_ID_FIELD, TASK_STATE, UtcDateTime, read_session_metadata,
};
use charliebot_store::{CALLER_SESSION_ID_FIELD, control_events, layout};
use charliebot_tasks::completion::CLOSED_EVENT_ID_FIELD;
use charliebot_tasks::session_archive::stored_mode_of;
use charliebot_tasks::user_finished::{USER_FINISHED_FIELD, pending_archive_answer};
use serde_json::{Map, Value, json};

/// `find_local_task_close`: the close fact THIS request's own identity binds to — the event whose
/// id derives from (task id, request id) via `stable_close_event_id`. A missing file proves nothing (`None`), never a
/// borrowed answer; a read error or a line that is not a JSON object stops the readback, naming the file and line,
/// because a skipped line could be this request's own fact. The closed fact outranks the
/// deferral. A deferral answers as the server's archive answer does, which names the approver from
/// the session's metadata; metadata that does not decode fails loud rather than choosing an approver.
pub(super) fn find_local_task_close(
  home: &Path,
  task_id: &str,
  request_id: &str,
) -> Result<Option<Value>, CliExit> {
  let session_dir = config::sessions_dir_in(home).join(task_id);
  match scan_task_close(&layout::chat_events_path(&session_dir), task_id, request_id)? {
    Some(LocalClose::Closed(closed)) => Ok(Some(closed)),
    Some(LocalClose::Requested { user_finished }) => {
      let metadata_path = layout::metadata_path(&session_dir);
      let meta = read_session_metadata(&metadata_path).map_err(|error| {
        CliExit::error(format!(
          "cannot read the task's approver from {}: {error}",
          metadata_path.display()
        ))
      })?;
      let page_handed_over = scan_page_handed_over(&session_dir)?;
      let mode = meta
        .as_ref()
        .map(stored_mode_of)
        .transpose()
        .map_err(|error| CliExit::error(error.to_string()))?;
      let session = meta.as_ref().zip(mode);
      let answer =
        pending_archive_answer(session, page_handed_over, user_finished, task_id, request_id);
      Ok(Some(answer))
    }
    None => Ok(None),
  }
}

/// What a session's chat events record for one request: its closed fact, or only its deferral.
enum LocalClose {
  Closed(Value),
  Requested { user_finished: bool },
}

/// Scan the events in file order. A closed fact returns at once, so it outranks a deferral written
/// before or after it, and a line after it is never read.
fn scan_task_close(
  events_path: &Path,
  task_id: &str,
  request_id: &str,
) -> Result<Option<LocalClose>, CliExit> {
  let closed_id = control_events::stable_close_event_id(task_id, request_id);
  let mut requested = None;
  let Some(lines) = open_live_log(events_path)? else { return Ok(None) };
  for line in lines {
    let object = log_object(events_path, line)?;
    let event_type = object.get("type").and_then(Value::as_str);
    if event_type == Some(event_types::TASK_CLOSED)
      && object.get("id").and_then(Value::as_str) == Some(closed_id.as_str())
    {
      let outcome = object
        .get("outcome")
        .filter(|outcome| text_repr::is_truthy(outcome))
        .map(text_repr::value_str)
        .unwrap_or_else(|| "completed".to_string());
      return Ok(Some(LocalClose::Closed(json!({
        "session_id": task_id,
        TASK_STATE: outcome,
        CLOSED_EVENT_ID_FIELD: closed_id,
      }))));
    }
    if event_type == Some(event_types::TASK_CLOSE_REQUESTED)
      && object.get(event_types::REQUEST_ID).and_then(Value::as_str) == Some(request_id)
    {
      requested = Some(object.get(USER_FINISHED_FIELD) == Some(&Value::Bool(true)));
    }
  }
  Ok(requested.map(|user_finished| LocalClose::Requested { user_finished }))
}

/// Whether a web reply of the session handed over a page or document, as the server's task fold records it. It reads
/// the archived logs too.
fn scan_page_handed_over(session_dir: &Path) -> Result<bool, CliExit> {
  let paths = chat_events::session_log_paths(session_dir)
    .map_err(|error| CliExit::error(format!("list {}: {error}", session_dir.display())))?;
  let mut handed_over = false;
  for path in paths {
    let Some(lines) = open_live_log(&path)? else { continue };
    for line in lines {
      let object = log_object(&path, line)?;
      match object.get("type").and_then(Value::as_str) {
        Some(event_types::CLONE_START) => handed_over = false,
        Some(event_types::WEB_REPLY) => {
          handed_over |= object.get("content").and_then(Value::as_str).is_some_and(links_page);
        }
        _ => {}
      }
    }
  }
  Ok(handed_over)
}

/// The `task_reparented` fact THIS request wrote: the same caller session (`None` for an operator
/// caller), the same new parent, and a timestamp no earlier than the send. A parent that already
/// sat there proves nothing, so the readback reads the fact and never the metadata. A missing file
/// proves nothing (`None`); a read error or a line that is not a JSON object stops the readback, naming the file and
/// line, as [`find_local_task_close`] does.
pub(super) fn find_local_task_reparent(
  home: &Path,
  task_id: &str,
  parent_id: &str,
  caller_session_id: Option<&str>,
  sent_at: UtcDateTime,
) -> Result<Option<Value>, CliExit> {
  let session_dir = config::sessions_dir_in(home).join(task_id);
  let events_path = layout::chat_events_path(&session_dir);
  let Some(lines) = open_live_log(&events_path)? else { return Ok(None) };
  for line in lines {
    let object = log_object(&events_path, line)?;
    let written_after_send = object
      .get("timestamp")
      .and_then(Value::as_str)
      .and_then(|timestamp| UtcDateTime::parse(timestamp).ok())
      .is_some_and(|timestamp| timestamp >= sent_at);
    if object.get("type").and_then(Value::as_str) == Some(event_types::TASK_REPARENTED)
      && object.get(TASK_PARENT_ID_FIELD).and_then(Value::as_str) == Some(parent_id)
      && object.get(CALLER_SESSION_ID_FIELD).and_then(Value::as_str) == caller_session_id
      && written_after_send
    {
      let event_id = object.get("id").cloned().unwrap_or(Value::Null);
      return Ok(Some(
        json!({ "session_id": task_id, (TASK_PARENT_ID_FIELD): parent_id, "reparented_event_id": event_id }),
      ));
    }
  }
  Ok(None)
}

/// The lines of a session's live chat log, read line by line for a readback. A missing log has no lines. Any other read
/// error stops the readback, naming the file.
fn open_live_log(events_path: &Path) -> Result<Option<LogLines>, CliExit> {
  match chat_events::read_chat_lines(events_path, LineRule::PerLine) {
    Ok(lines) => Ok(Some(lines)),
    Err(LogReadError::Io(error)) if error.kind() == ErrorKind::NotFound => Ok(None),
    Err(LogReadError::Io(error)) => {
      Err(CliExit::error(format!("read {}: {error}", events_path.display())))
    }
    Err(error @ LogReadError::Line { .. }) => Err(CliExit::error(error.to_string())),
  }
}

/// One line of a session's live chat log as a JSON object. A line that cannot be read, or is not a JSON object, stops
/// the readback, naming the file and the physical line.
fn log_object(
  events_path: &Path,
  line: Result<LogLine, LogReadError>,
) -> Result<Map<String, Value>, CliExit> {
  let line = line.map_err(|error| CliExit::error(error.to_string()))?;
  match line.decode() {
    Ok(Value::Object(object)) => Ok(object),
    Ok(_) => Err(CliExit::error(format!(
      "{}: line {} is not a JSON object",
      events_path.display(),
      line.number
    ))),
    Err(error) => Err(CliExit::error(format!(
      "{}: line {} is not a JSON object: {error}",
      events_path.display(),
      line.number
    ))),
  }
}

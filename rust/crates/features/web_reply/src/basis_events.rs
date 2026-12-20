//! The event citations of the text-basis checks: an `event <session>/<event>` token must name one real event of one
//! session. The session is a complete 36-character id or a prefix that matches exactly one session directory. The event
//! is a 0-based physical line index of the session's log, or an event-id prefix that matches exactly one event.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use charliebot_store::chat_events::{self, LineRule};
use serde_json::Value;

/// A session id's length: a complete id joins its directory directly, a shorter token must prefix-match one.
const SESSION_ID_LEN: usize = 36;

/// Check one event citation: the session resolves, and the event index or id prefix names one real event.
pub(crate) fn check_event_ref(
  sessions_dir: &Path,
  session: &str,
  event: &str,
) -> Result<(), String> {
  let shown = format!("event {session}/{event}");
  let session_dir = resolve_session_dir(sessions_dir, session)
    .map_err(|reason| format!("{shown}: {reason}"))?
    .ok_or_else(|| format!("{shown}: no session matches {session:?}"))?;
  match event_exists(&session_dir, event) {
    Ok(true) => Ok(()),
    Ok(false) => Err(format!("{shown}: the session holds no such event")),
    Err(reason) => Err(format!("{shown}: {reason}")),
  }
}

/// The session directory `token` names: a complete id joins directly, a shorter token must prefix exactly one
/// non-hidden session directory.
fn resolve_session_dir(sessions_dir: &Path, token: &str) -> Result<Option<PathBuf>, String> {
  if token.len() == SESSION_ID_LEN {
    let dir = sessions_dir.join(token);
    return match fs::metadata(&dir) {
      Ok(metadata) if metadata.is_dir() => Ok(Some(dir)),
      Ok(_) => Ok(None),
      Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
      Err(error) => Err(format!("cannot inspect the session directory ({:?})", error.kind())),
    };
  }
  let entries = match fs::read_dir(sessions_dir) {
    Ok(entries) => entries,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
    Err(error) => return Err(format!("cannot read the sessions directory ({:?})", error.kind())),
  };
  let mut matched = None;
  for entry in entries {
    let entry = entry
      .map_err(|error| format!("cannot read a session directory entry ({:?})", error.kind()))?;
    let name = entry.file_name();
    let name = name.to_string_lossy();
    if name.starts_with('.') || !name.starts_with(token) {
      continue;
    }
    let is_dir = entry
      .file_type()
      .map_err(|error| format!("cannot inspect a session directory entry ({:?})", error.kind()))?
      .is_dir();
    if !is_dir {
      continue;
    }
    if matched.is_some() {
      return Err(format!("the session prefix {token:?} matches more than one session"));
    }
    matched = Some(entry.path());
  }
  Ok(matched)
}

/// Whether `token` names one event in the session's logs. An all-digit token can be a 0-based physical line index or an
/// event-id prefix. Blank and malformed lines consume an index but name no event. An event-id prefix must match exactly
/// one event's `id`, ignoring ASCII case.
fn event_exists(session_dir: &Path, token: &str) -> Result<bool, String> {
  let digits_only = token.bytes().all(|byte| byte.is_ascii_digit());
  let index = if digits_only { token.parse::<usize>().ok() } else { None };
  let paths = chat_events::session_log_paths(session_dir)
    .map_err(|error| format!("the session log is unreadable: {error}"))?;
  let mut event_index = 0usize;
  let mut prefix_hits = 0usize;
  for path in &paths {
    let lines = chat_events::read_lines(path, LineRule::PerLine)
      .map_err(|error| format!("the session log is unreadable ({:?})", error.kind()))?;
    for line in lines {
      let line =
        line.map_err(|error| format!("the session log is unreadable ({:?})", error.kind()))?;
      let line_index = event_index;
      event_index += 1;
      if chat_events::is_blank_line(&line.text) {
        continue;
      }
      let Ok(value) = chat_events::decode_line(line.text.as_bytes()) else { continue };
      if !value.is_object() {
        continue;
      }
      if index == Some(line_index) {
        return Ok(true);
      }
      if event_id_has_prefix(&value, token) {
        prefix_hits += 1;
      }
    }
  }
  if prefix_hits == 1 {
    return Ok(true);
  }
  if prefix_hits > 1 {
    return Err(format!("the event id prefix {token:?} matches more than one event"));
  }
  if digits_only && index.is_none() && prefix_hits == 0 {
    return Err(format!("the event index {token} is too large and no event id has that prefix"));
  }
  Ok(false)
}

/// Whether the event's `id` starts with `prefix`, ignoring ASCII case.
fn event_id_has_prefix(event: &Value, prefix: &str) -> bool {
  event
    .get("id")
    .and_then(Value::as_str)
    .is_some_and(|id| id.get(..prefix.len()).is_some_and(|head| head.eq_ignore_ascii_case(prefix)))
}

#[cfg(test)]
mod tests {
  use super::*;

  fn session_with_events(sessions: &Path, id: &str, lines: &[&str]) {
    let data = sessions.join(id).join("data");
    fs::create_dir_all(&data).expect("a session data directory");
    fs::write(data.join("chat_events.jsonl"), lines.join("\n")).expect("the session log");
  }

  #[test]
  fn an_event_resolves_by_physical_index_and_by_id_prefix() {
    let temp = tempfile::tempdir().expect("a temp dir");
    let sessions = temp.path();
    let id = "0c9f3a2e-5d1b-4e7a-9f00-1234567890ab";
    session_with_events(sessions, id, &[r#"{"id":"abcd1234ef"}"#, "", r#"{"id":"zz99887766"}"#]);
    assert!(check_event_ref(sessions, id, "0").is_ok());
    assert!(check_event_ref(sessions, id, "2").is_ok());
    assert!(check_event_ref(sessions, id, "a").is_ok());
    assert!(check_event_ref(sessions, id, "abcd").is_ok());
    assert!(check_event_ref(sessions, "0c9f", "zz99").is_ok());
    assert!(check_event_ref(sessions, id, "1").is_err(), "a blank line names no event");
    assert!(check_event_ref(sessions, id, "9").is_err());
    assert!(check_event_ref(sessions, "ffff", "0").is_err(), "no session matches");
  }

  #[test]
  fn a_numeric_event_id_prefix_can_resolve_when_it_is_not_a_line_index() {
    let temp = tempfile::tempdir().expect("a temp dir");
    let id = "0c9f3a2e-5d1b-4e7a-9f00-1234567890ab";
    session_with_events(temp.path(), id, &[r#"{"id":"12345678-abcd"}"#]);
    assert!(check_event_ref(temp.path(), id, "1234").is_ok());
  }

  #[test]
  fn an_event_id_prefix_must_identify_one_event() {
    let temp = tempfile::tempdir().expect("a temp dir");
    let id = "0c9f3a2e-5d1b-4e7a-9f00-1234567890ab";
    session_with_events(temp.path(), id, &[r#"{"id":"abcd1234"}"#, r#"{"id":"abef5678"}"#]);
    let error = check_event_ref(temp.path(), id, "ab").expect_err("the prefix is ambiguous");
    assert!(error.contains("more than one event"), "{error}");
  }

  #[test]
  fn an_oversized_event_index_is_reported_with_its_text() {
    let temp = tempfile::tempdir().expect("a temp dir");
    let id = "0c9f3a2e-5d1b-4e7a-9f00-1234567890ab";
    session_with_events(temp.path(), id, &[r#"{"id":"abcd1234"}"#]);
    let oversized = "99999999999999999999999999999999";
    let error = check_event_ref(temp.path(), id, oversized).expect_err("the index overflows");
    assert!(error.contains(oversized), "{error}");
  }
}

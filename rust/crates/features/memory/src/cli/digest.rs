//! `charliebot memory user-digest`: the memory curator's cross-session user-message digest.
//!
//! One line per user message from the last 7 days: `<YYYY-MM-DD> <session-short-id> [NEW] <text>`,
//! `NEW` marking messages from the last 24 hours. Read-only, capped at 200K characters with the
//! oldest lines dropped first.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use charliebot_cli_common::exit::{CliExit, charliebot_home_or_exit};
use charliebot_core::config;
use charliebot_core::event_types;
use charliebot_store::chat_events::{self, LineRule, LogReadError};
use charliebot_store::layout;
use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, TimeZone};
use serde_json::Value;

const WINDOW_S: f64 = 7.0 * 86400.0;
const NEW_S: f64 = 86400.0;
const TEXT_CAP: usize = 400;
const TOTAL_CAP: usize = 200_000;

struct Digest {
  text: String,
  invalid_utf8: Vec<InvalidUtf8Lines>,
}

struct InvalidUtf8Lines {
  path: PathBuf,
  count: usize,
  first_line: usize,
}

impl InvalidUtf8Lines {
  fn new(path: &Path, first_line: usize) -> InvalidUtf8Lines {
    InvalidUtf8Lines { path: path.to_path_buf(), count: 0, first_line }
  }

  fn warning(&self) -> String {
    let noun = if self.count == 1 { "line" } else { "lines" };
    format!(
      "warning: skipped {} invalid UTF-8 {} in {} (first line {})",
      self.count,
      noun,
      self.path.display(),
      self.first_line
    )
  }
}

/// Print the digest of the live sessions.
pub fn run() -> Result<(), CliExit> {
  let home_dir = charliebot_home_or_exit()?;
  let now = SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .map(|elapsed| elapsed.as_secs_f64())
    .map_err(|error| CliExit::error(error.to_string()))?;
  let output = digest(&home_dir, now)?;
  for skipped in &output.invalid_utf8 {
    eprintln!("{}", skipped.warning());
  }
  print!("{}", output.text);
  Ok(())
}

/// The digest text: one line per user message, ending with a newline, plus the log lines skipped as invalid UTF-8.
fn digest(home_dir: &Path, now: f64) -> Result<Digest, CliExit> {
  let sessions = config::sessions_dir_in(home_dir);
  let entries = match fs::read_dir(&sessions) {
    Ok(entries) => entries,
    Err(error) if error.kind() == ErrorKind::NotFound => {
      return Ok(Digest { text: "\n".to_string(), invalid_utf8: Vec::new() });
    }
    Err(error) => return Err(CliExit::error(format!("read {}: {error}", sessions.display()))),
  };
  let mut rows: Vec<(f64, String, String)> = Vec::new();
  let mut invalid_utf8_files = Vec::new();
  for entry in entries {
    let entry =
      entry.map_err(|error| CliExit::error(format!("read {}: {error}", sessions.display())))?;
    let session_dir = entry.path();
    if !session_dir.is_dir() {
      continue;
    }
    let events_path = layout::chat_events_path(&session_dir);
    let metadata = match fs::metadata(&events_path) {
      Ok(metadata) => metadata,
      Err(error) if error.kind() == ErrorKind::NotFound => continue,
      Err(error) => return Err(CliExit::error(format!("read {}: {error}", events_path.display()))),
    };
    let modified = metadata
      .modified()
      .map_err(|error| CliExit::error(format!("read {}: {error}", events_path.display())))?;
    if now - system_time_seconds(modified) > WINDOW_S {
      continue;
    }
    let session_id: String = entry.file_name().to_string_lossy().chars().take(8).collect();
    let lines = match chat_events::read_chat_lines(&events_path, LineRule::PerLine) {
      Ok(lines) => lines,
      Err(error) if error.kind() == ErrorKind::NotFound => continue,
      Err(error) => return Err(CliExit::error(format!("read {}: {error}", events_path.display()))),
    };
    let mut invalid_utf8 = None;
    for line in lines {
      let line = match line {
        Ok(line) => line,
        Err(LogReadError::Line { number, error, .. }) if error.kind() == ErrorKind::InvalidData => {
          invalid_utf8.get_or_insert_with(|| InvalidUtf8Lines::new(&events_path, number)).count +=
            1;
          continue;
        }
        Err(error) => {
          return Err(CliExit::error(format!("read {}: {error}", events_path.display())));
        }
      };
      let Ok(Value::Object(mut event)) = line.decode() else {
        continue;
      };
      if (matches!(event.get("type"), None | Some(Value::Null))
        || event.get("type").and_then(Value::as_str) == Some(""))
        && let Some(kind) = event.remove("event_type")
      {
        event.insert("type".into(), kind);
      }
      let event = Value::Object(event);
      let Some(content) = event_types::operator_message_text(&event) else {
        continue;
      };
      if content.trim().is_empty() || content.starts_with('/') {
        continue;
      }
      let timestamp =
        event.get("timestamp").and_then(Value::as_str).unwrap_or("").replace('Z', "+00:00");
      let Some(at) = parse_timestamp(&timestamp) else {
        continue;
      };
      if now - at > WINDOW_S {
        continue;
      }
      rows.push((at, session_id.clone(), cap_text(content)));
    }
    if let Some(skipped) = invalid_utf8 {
      invalid_utf8_files.push(skipped);
    }
  }
  rows.sort_by(|left, right| {
    left.0.total_cmp(&right.0).then_with(|| left.1.cmp(&right.1)).then_with(|| left.2.cmp(&right.2))
  });
  let mut out: Vec<String> = rows
    .iter()
    .map(|(at, session_id, text)| {
      let new = if now - at <= NEW_S { "NEW " } else { "" };
      format!("{} {session_id} {new}{text}", local_date(*at))
    })
    .collect();
  while out.iter().map(|line| line.chars().count() + 1).sum::<usize>() > TOTAL_CAP {
    out.remove(0);
  }
  Ok(Digest { text: out.join("\n") + "\n", invalid_utf8: invalid_utf8_files })
}

fn cap_text(content: &str) -> String {
  content.chars().take(TEXT_CAP).collect::<String>().replace('\n', " ")
}

/// `datetime.fromtimestamp(t)` in the process's local timezone, formatted as `%Y-%m-%d`.
fn local_date(at: f64) -> String {
  Local
    .timestamp_opt(at.floor() as i64, 0)
    .single()
    .map(|moment| moment.format("%Y-%m-%d").to_string())
    .unwrap_or_default()
}

fn system_time_seconds(time: SystemTime) -> f64 {
  match time.duration_since(UNIX_EPOCH) {
    Ok(elapsed) => elapsed.as_secs_f64(),
    Err(error) => -(error.duration().as_secs_f64()),
  }
}

/// An ISO timestamp with an offset parses as RFC 3339. A value without an offset reads as
/// local time.
fn parse_timestamp(text: &str) -> Option<f64> {
  if let Ok(moment) = DateTime::parse_from_rfc3339(text) {
    return Some(moment.timestamp_micros() as f64 / 1_000_000.0);
  }
  for format in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f"] {
    if let Ok(naive) = NaiveDateTime::parse_from_str(text, format) {
      return Local
        .from_local_datetime(&naive)
        .earliest()
        .map(|moment| moment.timestamp_micros() as f64 / 1_000_000.0);
    }
  }
  let date = NaiveDate::parse_from_str(text, "%Y-%m-%d").ok()?;
  let naive = date.and_hms_opt(0, 0, 0)?;
  Local
    .from_local_datetime(&naive)
    .earliest()
    .map(|moment| moment.timestamp_micros() as f64 / 1_000_000.0)
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::fs::OpenOptions;
  use std::path::PathBuf;
  use std::time::Duration;
  use tempfile::TempDir;

  /// The fixed "now" every test reads: 2026-10-28T12:00:00Z.
  fn now() -> f64 {
    DateTime::parse_from_rfc3339("2026-10-28T12:00:00Z").unwrap().timestamp() as f64
  }

  struct Fixture {
    home: TempDir,
  }

  impl Fixture {
    fn new() -> Fixture {
      Fixture { home: tempfile::tempdir().unwrap() }
    }

    fn session(&self, name: &str, events: &[Value]) -> PathBuf {
      let session_dir = self.home.path().join("sessions").join(name);
      let path = layout::chat_events_path(&session_dir);
      std::fs::create_dir_all(path.parent().unwrap()).unwrap();
      let text: String = events.iter().map(|event| format!("{event}\n")).collect();
      std::fs::write(&path, text).unwrap();
      session_dir
    }

    fn digest(&self) -> String {
      self.digest_output().text
    }

    fn digest_output(&self) -> Digest {
      digest(self.home.path(), now()).unwrap()
    }
  }

  fn user_event(content: &str, timestamp: &str) -> Value {
    serde_json::json!({"type": "user", "content": content, "timestamp": timestamp})
  }

  #[test]
  fn one_line_per_user_message_with_the_new_marker() {
    let fixture = Fixture::new();
    fixture.session(
      "12345678-session-id",
      &[
        user_event("recent message", "2026-10-28T06:00:00+00:00"),
        user_event("older message", "2026-10-24T06:00:00+00:00"),
      ],
    );

    let output = fixture.digest();
    let lines: Vec<&str> = output.lines().collect();

    assert_eq!(lines.len(), 2);
    assert!(lines[0].ends_with("12345678 older message"), "{output}");
    assert!(lines[1].ends_with("12345678 NEW recent message"), "{output}");
    assert!(lines[0].starts_with("2026-10-"), "{output}");
    assert!(output.ends_with('\n'));
  }

  #[test]
  fn non_user_slash_blank_and_malformed_events_are_skipped() {
    let fixture = Fixture::new();
    let lines = [
      serde_json::json!({
        "type": "agent_message", "feishu": {"sender_role": "operator"},
        "timestamp": "2026-10-28T06:00:00Z",
        "content": format!("{}A: old\n\nchoice", event_types::SUMMON_BACKLOG_PREFIX)
      }),
      user_event(" [AI auto reply] yes", "2026-10-28T06:00:00Z"),
      serde_json::json!({"type": "assistant", "content": "assistant text", "timestamp": "2026-10-28T06:00:00Z"}),
      serde_json::json!({"event_type": "user", "content": "/command", "timestamp": "2026-10-28T06:00:00Z"}),
      serde_json::json!({"type": "user", "content": "   ", "timestamp": "2026-10-28T06:00:00Z"}),
      serde_json::json!({"type": "user", "content": "no timestamp", "timestamp": "not-a-time"}),
      serde_json::json!({"type": "user", "content": "kept", "timestamp": "2026-10-28T06:00:00Z"}),
      serde_json::json!({"event_type": "user", "content": "kept by event_type", "timestamp": "2026-10-28T06:00:00Z"}),
    ];
    let session_dir = fixture.home.path().join("sessions").join("87654321-session-id");
    let path = layout::chat_events_path(&session_dir);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
    std::fs::write(&path, format!("{text}not json\n")).unwrap();

    let output = fixture.digest();
    let kept: Vec<&str> = output.lines().collect();

    assert_eq!(kept.len(), 3, "{output}");
    assert!(kept[0].ends_with("choice"), "{output}");
    assert!(kept[1].ends_with("kept"), "{output}");
    assert!(kept[2].ends_with("kept by event_type"), "{output}");
  }

  #[test]
  fn invalid_utf8_lines_are_skipped_and_reported() {
    let fixture = Fixture::new();
    let session_dir = fixture.home.path().join("sessions").join("12345678-session-id");
    let path = layout::chat_events_path(&session_dir);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let before = user_event("before corruption", "2026-10-28T05:00:00Z");
    let after = user_event("after corruption", "2026-10-28T07:00:00Z");
    let mut bytes = format!("{before}\n").into_bytes();
    bytes.extend_from_slice(b"{\"type\": \"user\", \"content\": \"truncated ");
    bytes.extend_from_slice(&[0xE4, 0xBD]);
    bytes.extend_from_slice(
      b"{\"type\": \"user\", \"content\": \"fused\", \"timestamp\": \"2026-10-28T06:00:00Z\"}",
    );
    bytes.push(b'\n');
    bytes.extend_from_slice(format!("{after}\n").as_bytes());
    std::fs::write(&path, bytes).unwrap();
    fixture.session("99999999-session-id", &[user_event("other session", "2026-10-28T08:00:00Z")]);

    let output = fixture.digest_output();

    assert!(output.text.contains("before corruption"), "{}", output.text);
    assert!(output.text.contains("after corruption"), "{}", output.text);
    assert!(output.text.contains("other session"), "{}", output.text);
    assert!(!output.text.contains("fused"), "{}", output.text);
    assert!(!output.text.contains("truncated"), "{}", output.text);
    assert_eq!(output.invalid_utf8.len(), 1);
    let skipped = &output.invalid_utf8[0];
    assert_eq!(skipped.path, path);
    assert_eq!(skipped.count, 1);
    assert_eq!(skipped.first_line, 2);
    assert!(skipped.warning().contains(path.to_str().unwrap()));
    assert!(skipped.warning().contains("line 2"));
  }

  #[test]
  fn messages_older_than_the_window_and_stale_files_are_skipped() {
    let fixture = Fixture::new();
    fixture
      .session("11111111-session-id", &[user_event("outside the window", "2026-10-01T06:00:00Z")]);
    let stale =
      fixture.session("22222222-session-id", &[user_event("stale file", "2026-10-28T06:00:00Z")]);
    let stale_path = layout::chat_events_path(&stale);
    let file = OpenOptions::new().write(true).open(&stale_path).unwrap();
    let old = UNIX_EPOCH + Duration::from_secs_f64(now() - 8.0 * 86400.0);
    file.set_modified(old).unwrap();

    assert_eq!(fixture.digest(), "\n");
  }

  #[test]
  fn text_is_capped_at_four_hundred_characters_and_newlines_become_spaces() {
    let fixture = Fixture::new();
    let content = format!("{}\nsecond line", "word ".repeat(100));
    fixture.session("33333333-session-id", &[user_event(&content, "2026-10-28T06:00:00Z")]);

    let output = fixture.digest();
    let text = output.lines().next().unwrap().split_once("NEW ").unwrap().1;

    assert_eq!(text.chars().count(), TEXT_CAP);
    assert!(!text.contains('\n'));
  }

  #[test]
  fn the_total_cap_drops_the_oldest_lines() {
    let fixture = Fixture::new();
    let events: Vec<Value> = (0..600)
      .map(|index| {
        let at = DateTime::from_timestamp((now() - (600 - index) as f64 * 60.0) as i64, 0).unwrap();
        user_event(&format!("{index:03} {}", "x".repeat(1000)), &at.to_rfc3339())
      })
      .collect();
    fixture.session("44444444-session-id", &events);

    let output = fixture.digest();
    let total: usize = output.lines().map(|line| line.chars().count() + 1).sum();

    assert!(total <= TOTAL_CAP, "{total}");
    assert!(output.contains("599 "), "the newest line survives");
    assert!(!output.lines().any(|line| line.contains(" 000 ")), "the oldest line is dropped");
  }
}

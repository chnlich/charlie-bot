//! The error text that a finished run writes on its run record: the error that ended the run, or, for a worker process
//! that exited non-zero with no error of its own, the failure its events and stderr name.

use std::io::ErrorKind;
use std::path::Path;

use anyhow::Context;
use charliebot_agents::runs::select_run_error;
use charliebot_store::run_records::{
  EventReadError, RUN_EVENTS_NAME, STDERR_LOG_NAME, parse_event_line, read_event_lines_lossy,
};
use serde_json::Value;

use crate::run_support::read_stderr_tail;

/// The most characters of error text a run record keeps.
const RUN_ERROR_MAX_CHARS: usize = 2000;

/// The error text of a worker run that ended with `process_error` and `exit_code`. The error that raised the end is
/// the text; otherwise a non-zero exit takes the failure its events and stderr name. A clean exit records none.
pub(crate) async fn worker_error_text(
  run_dir: &Path,
  process_error: &str,
  exit_code: i32,
) -> anyhow::Result<Option<String>> {
  if !process_error.is_empty() {
    return Ok(Some(clip(process_error)));
  }
  if exit_code == 0 {
    return Ok(None);
  }
  let events_path = run_dir.join(RUN_EVENTS_NAME);
  let stderr_path = run_dir.join(STDERR_LOG_NAME);
  let events =
    tokio::task::spawn_blocking(move || run_events(&events_path)).await.context("joining run events reader")??;
  let stderr = read_stderr_tail(&stderr_path).await?;
  Ok(select_run_error(&events, &stderr).map(|message| clip(&message)))
}

/// The run's events, one JSON value per line, under the store's skip contract: a line that is not one JSON value is
/// dropped, as a final partial line may be. A run that wrote no events log has none.
fn run_events(path: &Path) -> anyhow::Result<Vec<Value>> {
  let lines = match read_event_lines_lossy(path) {
    Ok(lines) => lines,
    Err(EventReadError::Io(error)) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
    Err(error) => return Err(anyhow::anyhow!("{}: {error}", path.display())),
  };
  Ok(lines.iter().filter_map(|line| parse_event_line(line.as_bytes())).collect())
}

fn clip(text: &str) -> String {
  text.chars().take(RUN_ERROR_MAX_CHARS).collect()
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;

  /// A partial final line, as a killed writer leaves, does not fail the read and does not hide the events before it.
  #[test]
  fn run_events_skips_a_partial_line_and_keeps_the_rest() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let path = directory.path().join(RUN_EVENTS_NAME);
    std::fs::write(&path, b"{\"type\":\"error\",\"message\":\"boom\"}\n{\"type\":\"resu").unwrap();
    let events = run_events(&path).expect("a partial line does not fail the read");
    assert_eq!(events, [json!({"type": "error", "message": "boom"})]);
  }

  #[test]
  fn run_events_of_a_missing_log_are_empty() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    assert!(run_events(&directory.path().join(RUN_EVENTS_NAME)).unwrap().is_empty());
  }
}

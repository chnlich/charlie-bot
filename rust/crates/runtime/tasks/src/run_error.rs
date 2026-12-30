//! The error text that a finished run writes on its run record: the error that ended the run, or, for a worker process
//! that exited non-zero with no error of its own, the failure its events and stderr name. A run that ended while no
//! server watched it, and left no outcome, says so.

use std::io::ErrorKind;
use std::path::Path;

use anyhow::Context;
use charliebot_agents::runs::{failure_messages, select_error_hint, select_run_error};
use charliebot_agents::transport::{final_stdout, recovery};
use charliebot_core::{event_types, timefmt};
use charliebot_store::run_event_scan::parse_event_line;
use charliebot_store::run_records::{
  EventReadError, RAW_LOG_NAME, RUN_EVENTS_NAME, STDERR_LOG_NAME, read_event_lines_lossy,
};
use serde_json::Value;

use crate::run_support::read_stderr_tail;

/// The most characters of error text a run record keeps.
const RUN_ERROR_MAX_CHARS: usize = 2000;

/// The opening of the error that `unwatched_end_error` writes, re-exported from the store that
/// classifies run records by it. A reader tells by it that the text states how the run was found,
/// not why its process ended.
pub use charliebot_store::run_records::UNWATCHED_END;

/// The error text of a worker run that ended with `process_error` and `exit_code`. The error that raised the end is
/// the text; otherwise a non-zero exit takes the failure its events and stderr name. A clean exit records none. A
/// `drained` run, one whose process a recovery pass found already dead, may take `unwatched_end_error` instead.
pub(crate) async fn worker_error_text(
  run_dir: &Path,
  process_error: &str,
  exit_code: i32,
  drained: bool,
) -> anyhow::Result<Option<String>> {
  if !process_error.is_empty() {
    return Ok(Some(clip(process_error)));
  }
  if exit_code == 0 {
    return Ok(None);
  }
  let events_path = run_dir.join(RUN_EVENTS_NAME);
  let stderr_path = run_dir.join(STDERR_LOG_NAME);
  let events = tokio::task::spawn_blocking(move || run_events(&events_path))
    .await
    .context("joining run events reader")??;
  let stderr = read_stderr_tail(&stderr_path).await?;
  if drained && let Some(message) = unwatched_end_error(run_dir, &events, &stderr)? {
    return Ok(Some(message));
  }
  Ok(select_run_error(&events, &stderr).map(|message| clip(&message)))
}

/// The error text of a drained run that left no exit status, no result event and no structured failure message: the
/// process ended unseen, followed by the stderr hint. `None` when the run left any of the three.
pub(crate) fn unwatched_end_error(
  run_dir: &Path,
  events: &[Value],
  stderr: &str,
) -> anyhow::Result<Option<String>> {
  let has_result = events
    .iter()
    .any(|event| event.get("type").and_then(Value::as_str) == Some(event_types::RESULT));
  if has_result
    || !failure_messages(events).is_empty()
    || final_stdout::exit_status(run_dir, None)?.is_some()
  {
    return Ok(None);
  }
  let last_output = match recovery::raw_completion_time(&run_dir.join(RAW_LOG_NAME)) {
    Some(moment) => format!("it last wrote output at {}", timefmt::isoformat(moment)),
    None => "it left no output to date its end".to_string(),
  };
  let sentence = format!("{UNWATCHED_END}, so its exit status is unknown; {last_output}.");
  Ok(Some(clip(&match select_error_hint(&[], stderr) {
    Some(hint) => format!("{sentence} {hint}"),
    None => sentence,
  })))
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

  /// A launch that exits 1 with no error of its own: its stderr opens with progress lines longer than the hint's
  /// window, and the failure is the last line before the launch's exit line. The record names that failure.
  #[tokio::test]
  async fn a_run_that_exits_nonzero_records_the_failure_printed_last_in_stderr() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let progress: String = (1..=12)
      .map(|index| {
        format!(
          "inflight-files: dropped worktree /work/line-{index} (branch code-health/void-tags)\n"
        )
      })
      .collect();
    let failure = "improve runner: the round stops before any build: free space on /work/target-cache \
                   is 61214MiB, below the floor of 64790MiB, after every cache that may be trimmed is removed";
    let exit_line = "improve launch: exited 1 during the round end";
    std::fs::write(
      directory.path().join(STDERR_LOG_NAME),
      format!("{progress}{failure}\n{exit_line}\n"),
    )
    .expect("the stderr log is writable");
    let error = worker_error_text(directory.path(), "", 1, false)
      .await
      .expect("the run record reads its stderr")
      .expect("a non-zero exit records its failure");
    assert!(error.contains(failure), "the record lost the failure: {error}");
    assert!(error.ends_with(exit_line), "the record does not end at the exit line: {error}");
  }

  /// A failure line longer than the hint's window, followed by the launch's exit line: the window ends inside the
  /// failure line, and the record keeps that line's end rather than dropping the line for being cut.
  #[tokio::test]
  async fn a_run_that_exits_nonzero_keeps_the_end_of_a_failure_line_longer_than_the_window() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let failure = format!(
      "improve runner: the round stops before any build: {}, below the floor of 64790MiB",
      "x".repeat(600)
    );
    let exit_line = "improve launch: exited 1 during the round end";
    std::fs::write(directory.path().join(STDERR_LOG_NAME), format!("{failure}\n{exit_line}\n"))
      .expect("the stderr log is writable");
    let error = worker_error_text(directory.path(), "", 1, false)
      .await
      .expect("the run record reads its stderr")
      .expect("a non-zero exit records its failure");
    assert!(error.contains("below the floor of 64790MiB"), "the record lost the failure: {error}");
    assert!(error.ends_with(exit_line), "the record does not end at the exit line: {error}");
  }
}

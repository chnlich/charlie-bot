//! A run's conclusion: the text `charliebot session conclusion` prints for it. A worker's conclusion is its report, else
//! its findings, else the newest result or assistant text in its events log. Each run that ends keeps that text in
//! `conclusion.md`, so the conclusion stays readable after the run's events log and report are deleted.

use std::io::ErrorKind;
use std::path::Path;

use anyhow::Context;
use charliebot_core::event_types::{ASSISTANT, MESSAGE_CONTENT_POINTER, RESULT};
use charliebot_core::fsutil;
use serde_json::Value;

use crate::run_event_scan::visit_events_from_end;
use crate::run_logs::{self, RUN_EVENTS_NAME};

/// The file a worker writes its conclusion to, read before [`FINDINGS_FILE_NAME`].
pub const REPORT_FILE_NAME: &str = "report.md";
/// The file a worker writes its conclusion to when it wrote no report.
pub const FINDINGS_FILE_NAME: &str = "findings.md";
/// The kept copy of a run's conclusion, written when the run ends and kept when its run files are deleted.
pub const CONCLUSION_FILE_NAME: &str = "conclusion.md";

/// The conclusion of a run: the first report or findings file in its run directory that holds text, else the newest
/// worker summary in its events log, else the kept `conclusion.md` once the events log is gone. `None` when none of
/// them holds text.
pub fn read_run_conclusion(run_dir: &Path) -> anyhow::Result<Option<String>> {
  for name in [REPORT_FILE_NAME, FINDINGS_FILE_NAME] {
    let path = run_dir.join(name);
    if path.is_file() {
      let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
      if !text.trim().is_empty() {
        return Ok(Some(text));
      }
    }
  }
  read_worker_summary_file(&run_dir.join(RUN_EVENTS_NAME))
}

/// The newest worker summary of the events log at `events_path`, parsing only result and assistant events. When the
/// events log is gone, the run's kept `conclusion.md` answers instead.
pub fn read_worker_summary_file(events_path: &Path) -> anyhow::Result<Option<String>> {
  if run_logs::existing_path(events_path).is_none() {
    return read_kept_conclusion(
      events_path.parent().expect("an events log lives in a run directory"),
    );
  }
  let (summary, _) = visit_events_from_end(events_path, &[RESULT, ASSISTANT], |event| {
    worker_summary_from_events_log(std::slice::from_ref(&event))
  })
  .with_context(|| format!("reading {}", events_path.display()))?;
  Ok(summary)
}

/// Write the run's conclusion to `conclusion.md` in its run directory. A run with no conclusion writes an empty file, so
/// the file's presence means the conclusion was kept.
pub fn write_run_conclusion(run_dir: &Path) -> anyhow::Result<()> {
  let text = read_run_conclusion(run_dir)?.unwrap_or_default();
  let path = run_dir.join(CONCLUSION_FILE_NAME);
  fsutil::atomic_write_text(&path, &text).with_context(|| format!("writing {}", path.display()))
}

/// Return the newest non-empty result or assistant text from parsed worker events.
pub fn worker_summary_from_events_log(events: &[Value]) -> Option<String> {
  for event in events.iter().rev() {
    match event.get("type").and_then(Value::as_str) {
      Some(RESULT) => {
        if let Some(result) =
          event.get("result").and_then(Value::as_str).map(str::trim).filter(|text| !text.is_empty())
        {
          return Some(result.to_string());
        }
      }
      Some(ASSISTANT) => {
        if let Some(text) = assistant_event_text(event)
          .map(|text| text.trim().to_string())
          .filter(|text| !text.is_empty())
        {
          return Some(text);
        }
      }
      _ => {}
    }
  }
  None
}

fn assistant_event_text(event: &Value) -> Option<String> {
  let blocks = event.pointer(MESSAGE_CONTENT_POINTER)?.as_array()?;
  Some(
    blocks
      .iter()
      .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
      .filter_map(|block| block.get("text").and_then(Value::as_str))
      .collect(),
  )
}

/// The kept conclusion of a run, `None` when the run kept none or kept an empty one.
fn read_kept_conclusion(run_dir: &Path) -> anyhow::Result<Option<String>> {
  let path = run_dir.join(CONCLUSION_FILE_NAME);
  match std::fs::read_to_string(&path) {
    Ok(text) => Ok(Some(text).filter(|text| !text.trim().is_empty())),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
    Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
  }
}

#[cfg(test)]
mod tests {
  use std::fs;

  use serde_json::json;

  use super::*;

  #[test]
  fn a_conclusion_kept_at_the_run_end_answers_after_the_events_log_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let run_dir = dir.path();
    let assistant = json!({"type": ASSISTANT, "message": {"content": [{"type": "text", "text": "Fixed 3 files."}]}});
    fs::write(run_dir.join(RUN_EVENTS_NAME), format!("{assistant}\n")).unwrap();
    write_run_conclusion(run_dir).unwrap();
    assert_eq!(fs::read_to_string(run_dir.join(CONCLUSION_FILE_NAME)).unwrap(), "Fixed 3 files.");
    fs::remove_file(run_dir.join(RUN_EVENTS_NAME)).unwrap();
    assert_eq!(read_run_conclusion(run_dir).unwrap().as_deref(), Some("Fixed 3 files."));
  }

  #[test]
  fn a_run_without_a_conclusion_keeps_an_empty_file_that_reads_as_none() {
    let dir = tempfile::tempdir().unwrap();
    let run_dir = dir.path();
    write_run_conclusion(run_dir).unwrap();
    assert!(run_dir.join(CONCLUSION_FILE_NAME).is_file());
    assert_eq!(read_run_conclusion(run_dir).unwrap(), None);
  }
}

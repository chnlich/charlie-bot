//! The reads that a review run's record shows the review made, in the Claude format: each `Read` call whose result was
//! not an error. `check_review_reads` takes the reads of a record from here.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::Context;
use charliebot_core::event_types::{
  IS_ERROR, MESSAGE_CONTENT_POINTER, READ_TOOL, TOOL_INPUT_FILE_PATH, TOOL_RESULT, TOOL_USE, TOOL_USE_ID,
};
use serde_json::Value;

/// The paths, as `comparable_path` holds them, that a review record shows the review read: each `Read` call whose result
/// was not an error. The record is the raw event stream of a Claude run. Its assistant events carry the `tool_use`
/// blocks, and its user events carry the `tool_result` block that answers each one by its `tool_use_id`
/// (`review_read_paths`).
pub(super) fn review_read_paths(record: &Path) -> anyhow::Result<BTreeSet<PathBuf>> {
  let text =
    std::fs::read_to_string(record).with_context(|| format!("cannot read the review record {}", record.display()))?;
  let mut reads: Vec<(String, PathBuf)> = Vec::new();
  let mut succeeded: BTreeSet<String> = BTreeSet::new();
  let non_blank_lines = text.lines().enumerate().filter(|(_, line)| !line.trim().is_empty());
  for (index, line) in non_blank_lines {
    let event: Value = serde_json::from_str(line)
      .with_context(|| format!("line {} of the review record {} is not JSON", index + 1, record.display()))?;
    let Some(blocks) = event.pointer(MESSAGE_CONTENT_POINTER).and_then(Value::as_array) else {
      continue;
    };
    for block in blocks {
      match block.get("type").and_then(Value::as_str) {
        Some(TOOL_USE) if block.get("name").and_then(Value::as_str) == Some(READ_TOOL) => {
          let id = block.get("id").and_then(Value::as_str);
          let file = block.get("input").and_then(|input| input.get(TOOL_INPUT_FILE_PATH)).and_then(Value::as_str);
          if let (Some(id), Some(file)) = (id, file) {
            reads.push((id.to_string(), comparable_path(Path::new(file))));
          }
        }
        Some(TOOL_RESULT) if block.get(IS_ERROR).and_then(Value::as_bool) != Some(true) => {
          if let Some(id) = block.get(TOOL_USE_ID).and_then(Value::as_str) {
            succeeded.insert(id.to_string());
          }
        }
        _ => {}
      }
    }
  }
  Ok(reads.into_iter().filter(|(id, _)| succeeded.contains(id)).map(|(_, path)| path).collect())
}

/// A path as the read comparison holds it: canonical when the file exists, otherwise as written.
pub(super) fn comparable_path(path: &Path) -> PathBuf {
  std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

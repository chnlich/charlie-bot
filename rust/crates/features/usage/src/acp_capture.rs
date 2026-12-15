//! Usage totals from the ACP responses in one run log, including its rotated segments.

use std::collections::HashSet;
use std::path::Path;

use anyhow::Context;
use charliebot_services::acp_usage::{Usage, response_id};
use charliebot_store::run_logs as run_log_files;
use charliebot_store::run_records::RAW_LOG_NAME;
use serde_json::Value;

use crate::count::Count;
use crate::ndjson;

type Counts = (Count, Count, Count, Count);

pub(crate) fn counts(objects: &[Value]) -> Option<Counts> {
  let mut usage = Usage::default();
  let mut seen = HashSet::new();
  let mut has_usage = false;
  for raw in objects {
    if raw.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
      continue;
    }
    if let Some(id) = response_id(raw)
      && seen.insert(id)
    {
      has_usage |= usage.add_response(raw);
    }
  }
  has_usage.then_some((
    Count::Int(usage.input),
    Count::Int(usage.cache_creation),
    Count::Int(usage.cache_read),
    Count::Int(usage.output),
  ))
}

fn add_counts(left: Counts, right: Counts) -> anyhow::Result<Counts> {
  Ok((
    left.0.add(right.0, "ACP input tokens")?,
    left.1.add(right.1, "ACP cache writes")?,
    left.2.add(right.2, "ACP cache reads")?,
    left.3.add(right.3, "ACP output tokens")?,
  ))
}

/// The run's ACP usage. Every rotated raw segment counts its own response ids, because each fresh process starts
/// its JSON-RPC id sequence over.
pub(crate) fn run_counts(path: &Path, objects: &[Value]) -> anyhow::Result<Option<Counts>> {
  let mut totals = counts(objects);
  for index in 1.. {
    let rotated = path.with_file_name(format!("{RAW_LOG_NAME}.{index}"));
    if run_log_files::stored_metadata(&rotated)
      .with_context(|| format!("statting {}", rotated.display()))?
      .is_none()
    {
      break;
    }
    let segment = ndjson::parse_marker_lines(&rotated, &[b"\"id\""])?;
    if let Some(part) = counts(&segment) {
      totals = Some(match totals {
        Some(current) => add_counts(current, part)?,
        None => part,
      });
    }
  }
  Ok(totals)
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;

  #[test]
  fn sums_successful_responses_once_and_does_not_add_thought_tokens() {
    let responses = vec![
      json!({"jsonrpc": "2.0", "id": 2, "result": {"usage": {"inputTokens": 1000}}}),
      json!({"jsonrpc": "2.0", "id": 4, "result": {"usage": {"inputTokens": 10, "outputTokens": 5,
        "cachedReadTokens": 20, "cachedWriteTokens": 3, "thoughtTokens": 2}}}),
      json!({"jsonrpc": "2.0", "id": 4, "result": {"usage": {"inputTokens": 10}}}),
      json!({"jsonrpc": "2.0", "id": 5, "error": {"message": "failed"}}),
      json!({"jsonrpc": "2.0", "id": 5, "result": {"usage": {"inputTokens": 1000}}}),
      json!({"jsonrpc": "2.0", "id": 6, "result": {"usage": {"inputTokens": 7, "outputTokens": 2}}}),
    ];
    assert_eq!(
      counts(&responses),
      Some((Count::Int(17), Count::Int(3), Count::Int(20), Count::Int(7)))
    );
  }
}

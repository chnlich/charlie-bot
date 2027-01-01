//! Usage totals from the ACP responses in one run log, including its rotated segments.

use std::collections::HashSet;
use std::path::Path;

use anyhow::Context;
use charliebot_agents::acp::session_update;
use charliebot_services::acp_update::USAGE_UPDATE;
use charliebot_services::acp_usage::{InferenceUpdates, Usage, response_id};
use charliebot_store::run_logs::{self as run_log_files, RunLogKind};
use serde_json::Value;

use crate::count::Count;
use crate::ndjson;

type Counts = (Count, Count, Count, Count, Option<i64>);

fn counts(objects: &[Value], per_inference: bool) -> Option<Counts> {
  let mut updates = InferenceUpdates::default();
  let mut usage = Usage::default();
  let mut seen = HashSet::new();
  let mut has_usage = false;
  let mut calls = 0;
  for raw in objects {
    if raw.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
      continue;
    }
    if per_inference {
      // The prompt response repeats the last inference and may be missing on interruption.
      if let Some(update) = session_update(raw)
        && let Some(mut delta) = updates.observe(update)
      {
        delta.input -= delta.cache_read;
        usage.add(&delta);
        calls += 1;
        has_usage = true;
      }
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
    per_inference.then_some(calls),
  ))
}

fn add_counts(left: Counts, right: Counts) -> anyhow::Result<Counts> {
  Ok((
    left.0.add(right.0, "ACP input tokens")?,
    left.1.add(right.1, "ACP cache writes")?,
    left.2.add(right.2, "ACP cache reads")?,
    left.3.add(right.3, "ACP output tokens")?,
    left.4.zip(right.4).map(|(a, b)| a + b),
  ))
}

/// The run's ACP usage. Every rotated raw segment counts its own response ids, because each fresh process starts
/// its JSON-RPC id sequence over.
pub(crate) fn run_counts(
  path: &Path,
  objects: &[Value],
  per_inference: bool,
) -> anyhow::Result<Option<Counts>> {
  let mut totals = counts(objects, per_inference);
  for index in 1.. {
    let rotated = path.with_file_name(RunLogKind::RawRotated(index).file_name());
    if run_log_files::stored_metadata(&rotated)
      .with_context(|| format!("statting {}", rotated.display()))?
      .is_none()
    {
      break;
    }
    let usage_marker = format!("\"{USAGE_UPDATE}\"");
    let segment =
      ndjson::parse_marker_lines(&rotated, &[b"\"id\"".as_slice(), usage_marker.as_bytes()])?;
    if let Some(part) = counts(&segment, per_inference) {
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
      counts(&responses, false),
      Some((Count::Int(17), Count::Int(3), Count::Int(20), Count::Int(7), None))
    );
  }

  #[test]
  fn paired_inferences_survive_a_cut_and_rotation_without_the_final_response_charge() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent.raw.ndjson");
    let row = json!({"jsonrpc":"2.0","method":"session/update","params":{"update":{
      "sessionUpdate":"usage_update","_meta":{"cognition.ai/inputTokens":177799,
      "cognition.ai/cachedReadTokens":177408,"cognition.ai/outputTokens":596}}}});
    let pair = vec![row.clone(), row.clone()];
    assert_eq!(
      run_counts(&path, &pair, true).unwrap(),
      Some((Count::Int(391), Count::Int(0), Count::Int(177408), Count::Int(596), Some(1)))
    );
    std::fs::write(path.with_file_name("agent.raw.ndjson.1"), format!("{row}\n{row}\n")).unwrap();
    let mut live = pair;
    live.push(json!({"jsonrpc":"2.0","id":4,"result":{"usage":{"outputTokens":596}}}));
    assert_eq!(
      run_counts(&path, &live, true).unwrap(),
      Some((Count::Int(782), Count::Int(0), Count::Int(354816), Count::Int(1192), Some(2)))
    );
    assert_eq!(run_counts(&path, &live, false).unwrap().unwrap().3, Count::Int(596));
  }
}

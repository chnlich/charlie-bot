//! Fixtures that the fact-scan and prewarm tests share: the event-log writers, the checkpoint version rewrite, the two
//! legs of a history that a boot appends to, and the comparable values of a scan's facts.

use std::io::Write;
use std::path::Path;

use serde_json::json;

use crate::Store;
use crate::run_facts::RunFacts;
use crate::scanned_facts::ScannedLiveFacts;
use crate::waiting_clicks::{ClickRecord, clicked_value};

pub(crate) fn sorted_strings(values: &std::collections::HashSet<String>) -> Vec<String> {
  let mut list: Vec<String> = values.iter().cloned().collect();
  list.sort();
  list
}

/// The task facts as one comparable value. Objects compare by their members, so the collections' iteration order
/// does not matter.
pub(crate) fn task_value(task: &crate::task_tree_state::TaskFacts) -> serde_json::Value {
  let events: Vec<serde_json::Value> =
    task.events_by_id.values().map(|event| event.to_value()).collect();
  let input_candidates: Vec<serde_json::Value> =
    task.input_candidates.iter().map(|event| event.to_value()).collect();
  let close_events: Vec<serde_json::Value> =
    task.close_events.iter().map(|event| event.to_value()).collect();
  let close_requests: Vec<serde_json::Value> =
    task.close_requests.iter().map(|event| event.to_value()).collect();
  let first_close: Vec<serde_json::Value> = {
    let mut pairs: Vec<(&String, serde_json::Value)> =
      task.first_close_by_request.iter().map(|(id, event)| (id, event.to_value())).collect();
    pairs.sort_by(|left, right| left.0.cmp(right.0));
    pairs.into_iter().map(|(id, event)| json!([id, event])).collect()
  };
  let mut delivered: Vec<Vec<String>> = task
    .delivered_reports
    .iter()
    .map(|(child, event)| vec![child.clone(), event.clone()])
    .collect();
  delivered.sort();
  json!({
    "task_state": task.task_state,
    "run_outcomes": task.run_outcomes,
    "run_outcome_string_none_ids": sorted_strings(&task.run_outcome_string_none_ids),
    "run_finish_positions": task.run_finish_positions,
    "confirmed_input_ids": sorted_strings(&task.confirmed_input_ids),
    "input_candidates": input_candidates,
    "imported_pending_ids": sorted_strings(&task.imported_pending_ids),
    "boundary_index": task.boundary_index,
    "boundary_open": task.boundary_open,
    "close_events": close_events,
    "close_requests": close_requests,
    "page_handed_over": task.page_handed_over,
    "user_spoke_after_page": task.user_spoke_after_page,
    "close_request_ids": sorted_strings(&task.close_request_ids),
    "first_close_by_request": first_close,
    "delivered_reports": delivered,
    "clicked": clicked_value(&task.clicked),
    "events": events,
    "covered": task.covered,
  })
}

/// The run facts as one comparable value.
pub(crate) fn runs_value(runs: &RunFacts) -> serde_json::Value {
  let stop_requests: std::collections::BTreeMap<&String, Vec<Option<String>>> = runs
    .stop_requests
    .iter()
    .map(|(run, ids)| {
      let mut ids: Vec<Option<String>> = ids.iter().cloned().collect();
      ids.sort();
      (run, ids)
    })
    .collect();
  json!({"outcomes": runs.outcomes, "stop_requests": stop_requests})
}

/// The facts a scan produced: the task facts, the run facts, the newest prompt fact of each scope and the history
/// they cover.
pub(crate) fn scanned_value(scan: &ScannedLiveFacts) -> serde_json::Value {
  json!({
    "task": task_value(scan.facts.task().expect("the test histories fold")),
    "runs": runs_value(&scan.runs),
    "subtree": scan.prompt_changes.subtree.as_ref().map(|event| event.to_value()),
    "node": scan.prompt_changes.node.as_ref().map(|event| event.to_value()),
    "covered": scan.covered,
    "archived": scan.archived,
  })
}

/// A user input and its successful run completion, enough to compare the resumed facts with a whole-log scan.
pub(crate) fn event_lines(events: impl IntoIterator<Item = serde_json::Value>) -> Vec<u8> {
  let mut lines = Vec::new();
  for event in events {
    serde_json::to_writer(&mut lines, &event).unwrap();
    lines.push(b'\n');
  }
  lines
}

pub(crate) fn write_events(
  store: &Store,
  events: impl IntoIterator<Item = serde_json::Value>,
) -> u64 {
  let path = store.chat_events_path("synthetic");
  std::fs::create_dir_all(path.parent().unwrap()).unwrap();
  std::fs::write(&path, event_lines(events)).unwrap();
  std::fs::metadata(path).unwrap().len()
}

pub(crate) fn append_events(store: &Store, events: impl IntoIterator<Item = serde_json::Value>) {
  let path = store.chat_events_path("synthetic");
  let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
  file.write_all(&event_lines(events)).unwrap();
}

/// The click record of a done click whose fixture message carries no time.
pub(crate) fn done_click(item_id: &str) -> ClickRecord {
  ClickRecord { item_id: item_id.to_string(), label: "Done".to_string(), at: None }
}

pub(crate) fn set_checkpoint_version(path: &Path, version: u64) {
  let bytes = std::fs::read(path).unwrap();
  let header_end = bytes.iter().position(|byte| *byte == b'\n').unwrap();
  let mut header: serde_json::Value = serde_json::from_slice(&bytes[..header_end]).unwrap();
  header["version"] = json!(version);
  let mut rewritten = serde_json::to_vec(&header).unwrap();
  rewritten.push(b'\n');
  rewritten.extend_from_slice(&bytes[header_end + 1..]);
  std::fs::write(path, rewritten).unwrap();
}

pub(crate) fn append_first_leg(store: &Store) -> u64 {
  write_events(
    store,
    [
      json!({"id": "created", "type": "task_created", "actor": "user"}),
      json!({"id": "ask", "type": "user", "content": "do the work"}),
      json!({"id": "said", "type": "assistant", "run_id": "run-1", "content": "working"}),
      json!({"id": "tool-out", "type": "user", "content": [{"type": "tool_result", "content": "done"}]}),
      json!({"id": "finish-1", "type": "run_finished", "run_id": "run-1", "outcome": "success",
             "input_event_ids": ["ask"]}),
      json!({"id": "report", "type": "child_report", "child_session_id": "child", "child_event_id": "close-1"}),
      json!({"id": "subtree-prompt", "type": "prompt_changed", "scope": "subtree", "new_ref": "prompt-a"}),
      json!({"id": "close-ask", "type": "task_close_requested", "request_id": "close-1", "owner_run_id": "run-1"}),
      json!({"id": "close-1", "type": "task_closed", "request_id": "close-1", "outcome": "completed"}),
    ],
  )
}

/// The events a later boot appends past the checkpoint.
pub(crate) fn append_second_leg(store: &Store) {
  append_events(
    store,
    [
      json!({"id": "reopen-1", "type": "task_reopened"}),
      json!({"id": "ask-2", "type": "user", "content": "carry on"}),
      json!({"id": "slip", "type": "assistant", "run_id": "run-2", "content": "more"}),
      json!({"id": "finish-2", "type": "run_finished", "run_id": "run-2", "outcome": "failed"}),
      json!({"id": "node-prompt", "type": "prompt_changed", "scope": "node", "new_ref": "prompt-b"}),
    ],
  );
}

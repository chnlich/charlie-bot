use crate::store::test_support::frames_of;
use crate::test_doubles::extend_streamed;
use std::collections::HashMap;
use std::sync::Arc;

use super::*;
use crate::hooks::EventRenderer;
use crate::store::test_support::{
  assistant_event, assistant_text_event, assistant_text_tool_use_event,
};
use charliebot_core::test_support::LogCapture;

fn parity_renderers() -> EventRenderers {
  let slack: Arc<dyn EventRenderer> = Arc::new(|event: &Value| {
    let content = event.get("content").cloned().unwrap_or_else(|| json!(""));
    Ok(Some(
      json!({"role": "system", "content": format!("Posted to Slack: {}", event_str(&content))}),
    ))
  });
  let discord: Arc<dyn EventRenderer> = Arc::new(|event: &Value| {
    let content = event.get("content").cloned().unwrap_or_else(|| json!(""));
    Ok(Some(
      json!({"role": "system", "content": format!("Posted to Discord: {}", event_str(&content))}),
    ))
  });
  let web_reply: Arc<dyn EventRenderer> = Arc::new(|event: &Value| {
    Ok(Some(
      json!({"role": "web_reply", "content": event.get("content").cloned().unwrap_or_else(|| json!(""))}),
    ))
  });
  let web_reply_notice: Arc<dyn EventRenderer> = Arc::new(|event: &Value| {
    Ok(Some(
      json!({"role": "web_reply_notice", "content": event.get("content").cloned().unwrap_or_else(|| json!(""))}),
    ))
  });
  let web_status: Arc<dyn EventRenderer> = Arc::new(|event: &Value| {
    Ok(Some(json!({
      "role": "web_status",
      "content": event.get("content").cloned().unwrap_or_else(|| json!("")),
      "web_status": event.get("web_status").cloned().unwrap_or(Value::Null),
    })))
  });
  let scheduled_run_skipped: Arc<dyn EventRenderer> = Arc::new(|event: &Value| {
    let value = |key: &str| event_str(event.get(key).unwrap_or(&json!("")));
    Ok(Some(json!({
      "role": "system",
      "content": format!("Scheduled run of '{}' skipped at {}: {}", value("task"), value("skipped_at"), value("reason")),
    })))
  });
  let claude_account_login_required: Arc<dyn EventRenderer> = Arc::new(|_event: &Value| {
    Ok(Some(json!({
      "role": "system",
      "kind": "claude_account_login_required",
      "content": "One account in the Claude pool needs a new login; see the usage panel.",
    })))
  });
  EventRenderers {
    by_type: HashMap::from([
      ("slack_reply".to_string(), slack),
      ("discord_reply".to_string(), discord),
      ("web_reply".to_string(), web_reply),
      ("web_reply_notice".to_string(), web_reply_notice),
      ("web_status".to_string(), web_status),
      ("scheduled_run_skipped".to_string(), scheduled_run_skipped),
      ("claude_account_login_required".to_string(), claude_account_login_required),
    ]),
    ..Default::default()
  }
}

/// The fixture's stream frames are whole-draft snapshots, which is the wire form of the Python aggregator
/// they were recorded from. The live feed carries only new text, so the appends are accumulated here and the
/// draft at each frame must equal that frame's snapshot. Every other frame must match exactly.
fn assert_parity_frames(actual: Vec<Value>, expected: &[Value], case: &str) {
  let expected = without_repeated_snapshots(expected);
  let mut actual = actual.into_iter();
  let mut content = String::new();
  let mut thinking = String::new();
  let mut tools = Value::Null;
  let indexed_frames = expected.iter().enumerate();
  for (index, expected_frame) in indexed_frames {
    let Some(frame) = actual.next() else {
      panic!("{case}: the feed ended before frame {index}; expected {expected_frame:?}");
    };
    if expected_frame["type"] != "stream" {
      assert_eq!(&frame, expected_frame, "{case}: frame {index} differs from the fixture");
      content.clear();
      thinking.clear();
      tools = Value::Null;
      continue;
    }
    assert_eq!(frame["type"], "stream", "{case}: frame {index} is not a stream frame: {frame:?}");
    if let Some(append) = frame["append"].as_str() {
      content = extend_streamed(&content, append, frame["length"].as_u64());
    }
    if let Some(append) = frame["thinking_append"].as_str() {
      thinking = extend_streamed(&thinking, append, frame["thinking_length"].as_u64());
    }
    if let Some(frame_tools) = frame.get("tools") {
      // A live frame carries the rows from `tools_from` on. The page keeps the rows before it.
      tools = match frame["tools_from"].as_u64() {
        Some(from) => {
          let mut held = tools.as_array().cloned().unwrap_or_default();
          held.truncate(from as usize);
          held.extend(frame_tools.as_array().cloned().unwrap_or_default());
          Value::Array(held)
        }
        None => frame_tools.clone(),
      };
    }
    let snapshot = &expected_frame["message"];
    assert_eq!(
      content,
      snapshot["content"].as_str().unwrap_or(""),
      "{case}: draft text at frame {index}"
    );
    assert_eq!(
      thinking,
      snapshot.get("thinking").and_then(Value::as_str).unwrap_or(""),
      "{case}: draft thinking at frame {index}"
    );
    if let Some(snapshot_tools) = snapshot.get("tools") {
      assert_eq!(&tools, snapshot_tools, "{case}: draft tools at frame {index}");
    }
  }
  assert!(actual.next().is_none(), "{case}: the feed sent frames the fixture does not have");
}

/// Drop the snapshots that repeat their predecessor: the append feed sends nothing when a draft is unchanged.
fn without_repeated_snapshots(frames: &[Value]) -> Vec<Value> {
  let mut kept = Vec::new();
  let mut previous: Option<Value> = None;
  for frame in frames {
    if frame["type"] != "stream" {
      previous = None;
      kept.push(frame.clone());
      continue;
    }
    let snapshot = &frame["message"];
    let state = json!([snapshot["content"], snapshot.get("thinking"), snapshot.get("tools"),]);
    if previous.as_ref() == Some(&state) {
      continue;
    }
    previous = Some(state);
    kept.push(frame.clone());
  }
  kept
}

#[test]
fn parity_fixture_matches_frames_for_chat_logs_and_synthetic_sequences() {
  // Every delegation card in the parity fixture includes the nullable route.
  let fixture: Value =
    serde_json::from_str(include_str!("../tests/fixtures/message_aggregator.json")).unwrap();
  let renderers = parity_renderers();

  for case in fixture["parity_chat_logs"].as_array().unwrap() {
    let session = case["session"].as_str().unwrap();
    let mut aggregator =
      MessageAggregator::with_renderers(0, true, renderers.clone(), BackendsConfig::default());
    let mut actual = Vec::new();
    for event in case["events"].as_array().unwrap() {
      actual.extend(aggregator.feed(event).unwrap());
    }
    assert_parity_frames(actual, case["frames"].as_array().unwrap(), &format!("session {session}"));
  }

  for case in fixture["synthetic_sequences"].as_array().unwrap() {
    let name = case["name"].as_str().unwrap();
    let offset = case["event_index_offset"].as_u64().unwrap() as usize;
    let mut aggregator =
      MessageAggregator::with_renderers(offset, true, renderers.clone(), BackendsConfig::default());
    let mut actual = Vec::new();
    for event in case["events"].as_array().unwrap() {
      actual.extend(aggregator.feed(event).unwrap());
    }
    assert_parity_frames(actual, case["frames"].as_array().unwrap(), name);
  }
}

const PARALLEL_STREAM: &str =
  include_str!("../tests/fixtures/subagents/s_parallel_guard.stream.ndjson");
const NESTED_STREAM: &str = include_str!("../tests/fixtures/subagents/s_nest.stream.ndjson");

/// The chat events of a sample stream. Each line wraps one event in its `e` field.
fn probe_events(stream: &str) -> Vec<Value> {
  stream.lines().map(|line| serde_json::from_str::<Value>(line).unwrap()["e"].clone()).collect()
}

/// The tool rows of the last message frame that carries rows.
fn last_tool_rows(frames: &[Value]) -> Vec<Value> {
  frames
    .iter()
    .rev()
    .find_map(|frame| frame["message"]["tools"].as_array().cloned())
    .expect("a message has rows")
}

#[test]
fn parallel_subagents_hang_under_their_own_agent_rows() {
  let frames = frames_of(&probe_events(PARALLEL_STREAM));
  let rows = last_tool_rows(&frames);
  let ids: Vec<&str> = rows.iter().map(|row| row["id"].as_str().unwrap()).collect();
  assert_eq!(
    ids,
    [
      "toolu_000000000000000000000001",
      "toolu_000000000000000000000002",
      "toolu_000000000000000000000003",
      "toolu_000000000000000000000005",
    ],
    "the parent's rows are its four Agent calls, and the subagent events add none"
  );
  for row in &rows {
    assert_eq!(row["name"], "Agent");
    assert_eq!(row["subagent"]["type"], "general-purpose");
    assert_eq!(row["subagent"]["status"], "completed");
    assert_eq!(row["subagent"]["tool_uses"], 1);
    assert_eq!(
      row["subagent"]["tools"].as_array().unwrap().len(),
      1,
      "a subagent keeps its own rows"
    );
    assert!(
      row["output"].as_str().unwrap().contains("[Subagent hand-back]"),
      "the Agent row shows its report"
    );
  }
  // task_progress rewrites the description that task_started gave.
  assert_eq!(rows[0]["subagent"]["description"], "Running Print color Red");
  assert_eq!(rows[0]["subagent"]["tools"][0]["output"], "Red");
  assert_eq!(rows[1]["subagent"]["tools"][0]["output"], "Gold");
  assert_eq!(rows[2]["subagent"]["tools"][0]["output"], "Blue");
  let guarded = &rows[3]["subagent"]["tools"][0];
  assert_eq!(guarded["is_error"], true);
  assert!(
    guarded["output"].as_str().unwrap().contains("hook error"),
    "the wait guard's refusal lands in the fourth row"
  );
  assert_eq!(frames.last().unwrap()["message"]["role"], "assistant");
}

#[test]
fn nested_subagents_hang_under_the_agent_row_inside_their_parent() {
  let frames = frames_of(&probe_events(NESTED_STREAM));
  let rows = last_tool_rows(&frames);
  assert_eq!(rows.len(), 1);
  assert_eq!(rows[0]["id"], "toolu_000000000000000000000001");
  assert_eq!(rows[0]["subagent"]["description"], "Read color");
  let inner_rows = rows[0]["subagent"]["tools"].as_array().unwrap();
  assert_eq!(inner_rows.len(), 1, "the inner Agent call is the outer subagent's only row");
  let inner = &inner_rows[0];
  assert_eq!(inner["name"], "Agent");
  assert_eq!(inner["id"], "toolu_000000000000000000000002");
  assert_eq!(inner["subagent"]["description"], "Read color");
  assert_eq!(inner["subagent"]["status"], "completed");
  assert_eq!(inner["subagent"]["tool_uses"], 0);
  assert!(inner["output"].as_str().unwrap().contains("[Subagent hand-back]"));
  assert!(!rows[0]["output"].as_str().unwrap().is_empty(), "the outer Agent row shows its report");
  assert_eq!(frames.last().unwrap()["message"]["content"], "AMBER");
}

#[test]
fn a_run_that_ends_before_task_notification_marks_its_subagents_stopped() {
  let mut events = probe_events(PARALLEL_STREAM);
  let first_notification =
    events.iter().position(|event| event["subtype"] == "task_notification").unwrap();
  events.truncate(first_notification);
  events.push(json!({"type": "master_done", "id": "md", "timestamp": "2026-11-03T00:00:00Z"}));
  let frames = frames_of(&events);
  let rows = last_tool_rows(&frames);
  assert_eq!(rows.len(), 4);
  for row in &rows {
    assert_eq!(row["subagent"]["status"], "stopped");
  }
}

#[test]
fn a_late_subagent_event_updates_the_committed_draft_by_its_message_id() {
  let events = vec![
    json!({"type": "assistant", "id": "a1", "timestamp": "2026-11-03T02:00:00Z", "message": {"content": [
      {"type": "text", "text": "Starting"},
      {"type": "tool_use", "id": "toolu_late", "name": "Agent",
        "input": {"description": "Check", "prompt": "look", "subagent_type": "general-purpose"}},
    ]}}),
    // A user message while the subagent runs commits the draft that holds the Agent row.
    json!({"type": "user", "id": "u2", "content": "one more thing", "timestamp": "2026-11-03T02:00:01Z"}),
    json!({"type": "system", "subtype": "task_started", "tool_use_id": "toolu_late", "description": "Check",
      "subagent_type": "general-purpose", "prompt": "look"}),
    json!({"type": "assistant", "parent_tool_use_id": "toolu_late", "message": {"content": [
      {"type": "tool_use", "id": "toolu_b", "name": "Bash", "input": {"command": "ls"}},
    ]}}),
    json!({"type": "system", "subtype": "task_progress", "tool_use_id": "toolu_late", "description": "Checking",
      "usage": {"tool_uses": 1, "duration_ms": 900, "total_tokens": 500}}),
    json!({"type": "user", "parent_tool_use_id": "toolu_late", "message": {"content": [
      {"type": "tool_result", "tool_use_id": "toolu_b", "content": "x"},
    ]}}),
    json!({"type": "system", "subtype": "task_notification", "tool_use_id": "toolu_late", "status": "completed",
      "usage": {"tool_uses": 1, "duration_ms": 1200, "total_tokens": 600}}),
    json!({"type": "user", "message": {"content": [
      {"type": "tool_result", "tool_use_id": "toolu_late", "content": "report"},
    ]}}),
  ];
  let frames = frames_of(&events);
  assert_eq!(frames[0]["message"]["id"], "a1");
  assert!(
    frames[0]["message"]["tools"][0].get("subagent").is_none(),
    "the commit predates the subagent"
  );
  let updates: Vec<&Value> =
    frames.iter().filter(|frame| frame["type"] == "message_update").collect();
  assert_eq!(updates.len(), 6, "one update per subagent event after the commit");
  assert!(
    updates.iter().all(|update| update["message"]["id"] == "a1"),
    "every update names the committed message"
  );
  let row = |update: &Value| update["message"]["tools"][0].clone();
  assert_eq!(row(updates[0])["subagent"]["status"], "running");
  assert_eq!(row(updates[0])["id"], "toolu_late");
  assert_eq!(row(updates[1])["subagent"]["tools"][0]["name"], "Bash");
  assert_eq!(row(updates[2])["subagent"]["tool_uses"], 1);
  assert_eq!(row(updates[3])["subagent"]["tools"][0]["output"], "x");
  assert_eq!(row(updates[4])["subagent"]["status"], "completed");
  assert_eq!(row(updates[4])["subagent"]["duration_ms"], 1200);
  assert_eq!(row(updates[5])["output"], "report");
}

#[test]
fn a_run_end_stops_a_subagent_of_a_committed_draft_before_the_separator() {
  let events = vec![
    json!({"type": "assistant", "id": "a1", "message": {"content": [
      {"type": "tool_use", "id": "toolu_late", "name": "Agent", "input": {"prompt": "look"}},
    ]}}),
    json!({"type": "user", "id": "u2", "content": "one more thing"}),
    json!({"type": "system", "subtype": "task_started", "tool_use_id": "toolu_late", "description": "Check",
      "subagent_type": "general-purpose", "prompt": "look"}),
    json!({"type": "master_done", "id": "md"}),
  ];
  let frames = frames_of(&events);
  let stopped = frames
    .iter()
    .position(|frame| {
      frame["type"] == "message_update"
        && frame["message"]["tools"][0]["subagent"]["status"] == "stopped"
    })
    .expect("the run end updates the committed draft");
  let separator = frames.iter().rposition(|frame| frame["type"] == "message").unwrap();
  assert!(stopped < separator, "the update comes before the run's separator");
  assert_eq!(frames.iter().filter(|frame| frame["type"] == "message_update").count(), 2);
}

#[test]
fn user_input_and_assistant_draft_match_the_rendered_shapes() {
  let mut aggregator = MessageAggregator::new(0, true, BackendsConfig::default());
  let deltas = aggregator
    .feed(&json!({
      "type": "user",
      "content": "hello",
      "timestamp": "2026-04-29T00:00:00Z",
    }))
    .unwrap();
  assert_eq!(
    deltas,
    vec![json!({
      "type": "message",
      "message": {
        "role": "user",
        "content": "hello",
        "uploaded_files": [],
        "input_mode": null,
        "event_index": 0,
        "id": "legacy:0",
        "timestamp": "2026-04-29T00:00:00Z",
      }
    })]
  );
  let stream = aggregator
    .feed(&json!({
      "type": "assistant",
      "message": {"content": [{"type": "text", "text": "answer"}]},
      "timestamp": "t1",
    }))
    .unwrap();
  assert_eq!(stream[0]["type"], "stream");
  assert_eq!(stream[0]["append"], "answer");
  assert_eq!(stream[0]["length"], 6);
}

#[test]
fn master_done_commits_the_draft_before_its_separator() {
  let mut aggregator = MessageAggregator::new(10, true, BackendsConfig::default());
  aggregator
    .feed(&json!({
      "type": "assistant",
      "id": "a",
      "message": {"content": [{"type": "text", "text": "Hi"}]},
      "timestamp": "t1",
    }))
    .unwrap();
  let deltas = aggregator
    .feed(&json!({
      "type": "master_done",
      "id": "done",
      "thinking_seconds": 3,
      "timestamp": "t2",
    }))
    .unwrap();
  assert_eq!(deltas[0]["message"]["event_index"], 10);
  assert_eq!(deltas[0]["message"]["id"], "a");
  assert_eq!(deltas[1]["message"]["event_index"], 11);
  assert_eq!(deltas[1]["message"]["role"], "separator");
  assert!(aggregator.pending_draft_message().is_none());
}

#[test]
fn each_committed_assistant_text_carries_its_own_event_index() {
  let events = vec![
    json!({"type": "assistant", "id": "a1", "event_index": 4, "timestamp": "t1",
      "message": {"content": [{"type": "text", "text": "first"}]}}),
    json!({"type": "assistant", "id": "a2", "event_index": 9, "timestamp": "t2",
      "message": {"content": [{"type": "text", "text": "second"}]}}),
  ];
  let messages: Vec<Value> = frames_of(&events)
    .into_iter()
    .filter(|frame| frame["type"] == "message")
    .map(|frame| frame["message"].clone())
    .collect();
  assert_eq!(
    messages,
    vec![
      json!({"role": "assistant", "content": "first", "event_index": 4, "id": "a1", "timestamp": "t1"}),
      json!({"role": "assistant", "content": "second", "event_index": 9, "id": "a2", "timestamp": "t2"}),
    ]
  );
}

#[test]
fn a_result_marks_the_assistant_message_that_ends_its_answer() {
  let events = vec![
    json!({"type": "user", "id": "u1", "content": "question"}),
    assistant_event("the answer", "a1"),
    json!({"type": "result", "id": "r1", "result": "the answer"}),
    assistant_event("-", "a2"),
    json!({"type": "result", "id": "r2", "result": "-"}),
    json!({"type": "master_done", "id": "d1"}),
  ];
  let messages: Vec<Value> = frames_of(&events)
    .into_iter()
    .filter(|frame| frame["type"] == "message")
    .map(|frame| frame["message"].clone())
    .collect();
  assert_eq!(messages[1]["answer"], "the answer");
  assert_eq!(messages[2]["answer"], "-");
  assert!(messages[3].get("answer").is_none(), "the separator carries no mark");
}

#[test]
fn a_result_marks_an_answer_that_a_later_input_already_committed() {
  let events = vec![
    json!({"type": "user", "id": "u1", "content": "question"}),
    assistant_event("the answer", "a1"),
    json!({"type": "user", "id": "u2", "content": "another line"}),
    json!({"type": "result", "id": "r1", "result": "the answer"}),
    assistant_event("-", "a2"),
    json!({"type": "result", "id": "r2", "result": "-"}),
    json!({"type": "master_done", "id": "d1"}),
  ];
  let frames = frames_of(&events);
  let update = frames
    .iter()
    .find(|frame| frame["type"] == "message_update")
    .expect("the committed answer gets a mark update");
  assert_eq!(update["message"]["id"], "a1");
  assert_eq!(update["message"]["answer"], "the answer");
  let last = frames
    .iter()
    .rev()
    .find(|frame| frame["type"] == "message" && frame["message"]["role"] == "assistant")
    .unwrap();
  assert_eq!(last["message"]["content"], "-");
  assert_eq!(last["message"]["answer"], "-");
}

#[test]
fn a_result_without_text_or_of_a_subagent_marks_nothing() {
  let events = vec![
    json!({"type": "user", "id": "u1", "content": "question"}),
    assistant_event("the answer", "a1"),
    json!({"type": "result", "id": "r0"}),
    json!({"type": "result", "id": "r1", "parent_tool_use_id": "toolu_x", "result": "sub"}),
    json!({"type": "result", "id": "r2", "result": "the answer"}),
    json!({"type": "master_done", "id": "d1"}),
  ];
  let messages: Vec<Value> = frames_of(&events)
    .into_iter()
    .filter(|frame| frame["type"] == "message")
    .map(|frame| frame["message"].clone())
    .collect();
  assert_eq!(messages[1]["answer"], "the answer");
}

#[test]
fn an_unnamed_event_type_is_skipped_and_the_replay_goes_on() {
  let assistant = json!({
    "type": "assistant",
    "id": "a",
    "message": {"content": [{"type": "text", "text": "Hi"}]},
    "timestamp": "t1",
  });
  let done = json!({"type": "master_done", "id": "done", "thinking_seconds": 3, "timestamp": "t2"});
  let unnamed = json!({"type": "a_writer_added_later", "id": "later", "timestamp": "t1b"});
  let mut replayed = MessageAggregator::new(0, false, BackendsConfig::default());
  let mut deltas = replayed.feed(&assistant).unwrap();
  deltas.extend(replayed.feed(&unnamed).unwrap());
  deltas.extend(replayed.feed(&done).unwrap());
  let mut expected = MessageAggregator::new(0, false, BackendsConfig::default());
  let mut without = expected.feed(&assistant).unwrap();
  without.extend(expected.feed(&done).unwrap());
  assert_eq!(deltas.len(), without.len());
  assert_eq!(deltas[0]["message"]["content"], without[0]["message"]["content"]);
  assert_eq!(deltas[1]["message"]["role"], "separator");
}

#[test]
fn many_records_of_one_unnamed_type_log_one_line_per_replay_pass() {
  let records: Vec<Value> = (0..1000)
    .map(|index| json!({"type": "a_writer_added_later", "id": format!("r{index}")}))
    .collect();
  let indexed: Vec<(usize, &Value, Feed)> =
    records.iter().enumerate().map(|(index, record)| (index, record, Feed::Whole)).collect();
  let log = LogCapture::default();
  let _capture = log.install();
  let mut replayed = MessageAggregator::new(0, false, BackendsConfig::default());
  replayed.feed_indexed(&indexed).unwrap();
  let text = log.text();
  assert_eq!(text.matches("store_fold_unnamed_type").count(), 1, "{text}");
  assert!(text.contains("count=1000") && text.contains("a_writer_added_later"), "{text}");
}

/// A `system` subtype that a constant names is ignored by name: the record of a refused turn that has no fallback
/// writes one, and neither feed entry point logs it as an unnamed subtype.
#[test]
fn a_named_system_subtype_logs_no_unnamed_type_line() {
  let event = json!({
    "type": "system",
    "subtype": event_types::MODEL_REFUSAL_NO_FALLBACK,
    "api_refusal_category": "frontier_llm",
  });
  let log = LogCapture::default();
  let _capture = log.install();
  let mut aggregator = MessageAggregator::new(0, false, BackendsConfig::default());
  aggregator.feed_at_absolute(&event, 0).unwrap();
  let indexed = [(0usize, &event, Feed::Whole)];
  aggregator.feed_indexed(&indexed).unwrap();
  let text = log.text();
  assert_eq!(text.matches("store_fold_unnamed_type").count(), 0, "{text}");
}

/// A `subtype` value that no name covers still logs once per pass, on each feed entry point.
#[test]
fn an_unnamed_system_subtype_logs_one_line_per_fold_pass() {
  let event = json!({"type": "system", "subtype": "a_subtype_a_newer_writer_added"});
  let log = LogCapture::default();
  let _capture = log.install();
  let mut aggregator = MessageAggregator::new(0, false, BackendsConfig::default());
  aggregator.feed_at_absolute(&event, 0).unwrap();
  let indexed = [(0usize, &event, Feed::Whole)];
  aggregator.feed_indexed(&indexed).unwrap();
  let text = log.text();
  assert_eq!(text.matches("store_fold_unnamed_type").count(), 2, "{text}");
  assert!(text.contains("fold=\"MessageAggregator::feed_at_absolute\""), "{text}");
  assert!(text.contains("fold=\"MessageAggregator::feed_indexed\""), "{text}");
  assert!(text.contains("a_subtype_a_newer_writer_added"), "{text}");
}

#[test]
fn tool_result_text_is_attached_and_bounded_before_streaming() {
  let mut aggregator = MessageAggregator::new(0, true, BackendsConfig::default());
  aggregator
    .feed(&json!({"type": "tool_use", "name": "Bash", "input": {"command": "ls"}}))
    .unwrap();
  aggregator.feed(&json!({"type": "tool_result", "content": "z".repeat(10_000)})).unwrap();
  let draft = aggregator.pending_draft_message().unwrap();
  assert_eq!(draft["tools"][0]["output"].as_str().unwrap().len(), TOOL_PREVIEW_CHARS);
  assert_eq!(draft["tools"][0]["output_truncated"], true);
}

#[test]
fn internal_tool_result_updates_the_draft_without_a_user_message() {
  let mut aggregator = MessageAggregator::new(0, true, BackendsConfig::default());
  aggregator
    .feed(&json!({"type": "tool_use", "name": "Read", "input": {"file_path": "/a"}}))
    .unwrap();
  let deltas = aggregator
    .feed(&json!({
      "type": "user",
      "message": {"content": [{"type": "tool_result", "content": [{"type": "text", "text": "read"}]}]},
    }))
    .unwrap();
  assert_eq!(deltas.len(), 1);
  assert_eq!(deltas[0]["type"], "stream");
  assert_eq!(deltas[0]["tools_from"], 0);
  assert_eq!(deltas[0]["tools"][0]["output"], "read");
  assert!(deltas[0].get("append").is_none(), "the draft text did not change");
}

/// The stream frames of these events, as the live feed sends them.
fn live_stream_frames(events: &[Value]) -> Vec<Value> {
  let mut aggregator = MessageAggregator::new(0, true, BackendsConfig::default());
  let mut frames = Vec::new();
  for event in events {
    frames.extend(aggregator.feed(event).unwrap());
  }
  frames.into_iter().filter(|frame| frame["type"] == "stream").collect()
}

fn tool_use_event(id: &str, command: &str) -> Value {
  json!({"type": "tool_use", "tool_use_id": id, "name": "Bash", "input": {"command": command}, "timestamp": "t"})
}

#[test]
fn tool_row_frames_carry_the_suffix_from_the_first_changed_row() {
  let mut events =
    vec![tool_use_event("r1", "one"), tool_use_event("r2", "two"), tool_use_event("r3", "three")];
  let frames = live_stream_frames(&events);
  let starts: Vec<u64> = frames.iter().map(|frame| frame["tools_from"].as_u64().unwrap()).collect();
  let widths: Vec<usize> =
    frames.iter().map(|frame| frame["tools"].as_array().unwrap().len()).collect();
  // Each new row appends one row: the suffix starts at the new row and holds it alone.
  assert_eq!(starts, [0, 1, 2]);
  assert_eq!(widths, [1, 1, 1]);
  assert_eq!(frames[0]["tools"][0]["input"]["command"], "one");
  assert_eq!(frames[2]["tools"][0]["input"]["command"], "three");

  // A result on the last row resends that row only, with its output.
  events
    .push(json!({"type": "tool_result", "tool_use_id": "r3", "content": "done", "timestamp": "t"}));
  // A change to an earlier row starts the suffix there: the subagent hangs under the second row.
  events.push(json!({
    "type": "system", "subtype": "task_started", "tool_use_id": "r2",
    "subagent_type": "general-purpose", "description": "Check", "prompt": "look",
  }));
  let frames = live_stream_frames(&events);
  let result_frame = &frames[3];
  assert_eq!(result_frame["tools_from"], 2);
  assert_eq!(result_frame["tools"].as_array().unwrap().len(), 1);
  assert_eq!(result_frame["tools"][0]["output"], "done");
  let subagent_frame = &frames[4];
  assert_eq!(subagent_frame["tools_from"], 1);
  let suffix = subagent_frame["tools"].as_array().unwrap();
  assert_eq!(suffix.len(), 2, "the suffix reaches the end of the draft's rows");
  assert_eq!(suffix[0]["id"], "r2");
  assert_eq!(suffix[0]["subagent"]["status"], "running");
  assert_eq!(suffix[1]["input"]["command"], "three");
}

#[test]
fn the_first_tool_frame_after_a_commit_starts_the_suffix_at_zero() {
  let mut events = vec![tool_use_event("r1", "one")];
  let frames = live_stream_frames(&events);
  assert_eq!(frames[0]["tools_from"], 0);
  assert_eq!(frames[0]["tools"].as_array().unwrap().len(), 1);

  // The commit closes the draft, so the next draft's rows stream from zero again.
  events.push(json!({"type": "master_done", "timestamp": "t"}));
  events.push(tool_use_event("r2", "two"));
  let frames = live_stream_frames(&events);
  assert_eq!(frames.last().unwrap()["tools_from"], 0);
  assert_eq!(frames.last().unwrap()["tools"].as_array().unwrap().len(), 1);
}

#[test]
fn a_run_end_that_stops_a_row_streams_the_suffix_from_that_row() {
  let events = vec![
    tool_use_event("r1", "one"),
    json!({
      "type": "system", "subtype": "task_started", "tool_use_id": "r1",
      "subagent_type": "general-purpose", "description": "Check", "prompt": "look",
    }),
    json!({"type": "master_done", "timestamp": "t"}),
  ];
  let mut aggregator = MessageAggregator::new(0, true, BackendsConfig::default());
  let mut deltas = Vec::new();
  for event in &events {
    deltas.extend(aggregator.feed(event).unwrap());
  }
  // The stop streams before the commit closes the draft.
  let stop = deltas
    .iter()
    .position(|frame| {
      frame["type"] == "stream" && frame["tools"][0]["subagent"]["status"] == "stopped"
    })
    .expect("the run end streams the stopped row");
  let commit = deltas.iter().position(|frame| frame["type"] == "message").unwrap();
  assert!(stop < commit, "the suffix frame precedes the commit");
  assert_eq!(deltas[stop]["tools_from"], 0);
}

#[test]
fn custom_event_renderer_output_gets_the_raw_event_index() {
  let renderers = EventRenderers {
    by_type: HashMap::from([(
      "feature_event".to_string(),
      Arc::new(|_event: &Value| Ok(Some(json!({"role": "system", "content": "feature"}))))
        as Arc<dyn EventRenderer>,
    )]),
    ..Default::default()
  };
  let mut aggregator =
    MessageAggregator::with_renderers(4, false, renderers, BackendsConfig::default());
  let deltas = aggregator.feed(&json!({"type": "feature_event", "timestamp": "t"})).unwrap();
  assert_eq!(
    deltas,
    vec![json!({
      "type": "message",
      "message": {
        "role": "system",
        "content": "feature",
        "timestamp": "t",
        "event_index": 4,
        "id": "legacy:4",
      }
    })]
  );
}

#[test]
fn user_event_with_an_input_mode_renders_a_message_that_carries_it() {
  let mut aggregator = MessageAggregator::new(0, true, BackendsConfig::default());
  let deltas = aggregator
    .feed(&json!({
      "type": "user",
      "content": "hello",
      "input_mode": "voice",
      "timestamp": "2026-04-29T00:00:00Z",
    }))
    .unwrap();
  let modes: Vec<Value> =
    deltas.iter().map(|delta| delta["message"]["input_mode"].clone()).collect();
  assert_eq!(modes, vec![json!("voice")]);
}

#[test]
fn user_event_delta_carries_request_id() {
  let mut aggregator = MessageAggregator::new(0, true, BackendsConfig::default());
  let deltas = aggregator
    .feed(&json!({
      "type": "user",
      "content": "hello",
      "request_id": "browser-send-1",
    }))
    .unwrap();

  assert_eq!(deltas[0]["message"]["request_id"], "browser-send-1");
}

#[test]
fn assistant_text_then_master_done_commits_message() {
  let mut aggregator = MessageAggregator::new(0, true, BackendsConfig::default());
  aggregator
    .feed(&json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "Hi"}]}, "timestamp": "t1"}))
    .unwrap();
  let deltas = aggregator
    .feed(&json!({"type": "master_done", "thinking_seconds": 3, "timestamp": "t2"}))
    .unwrap();
  assert_eq!(
    deltas,
    vec![
      json!({
        "type": "message",
        "message": {"role": "assistant", "content": "Hi", "event_index": 0, "id": "legacy:0", "timestamp": "t1"},
      }),
      json!({
        "type": "message",
        "message": {
          "role": "separator",
          "thinking_seconds": 3,
          "event_index": 1,
          "id": "legacy:1",
          "timestamp": "t2",
        },
      }),
    ]
  );
  assert!(aggregator.pending_draft_message().is_none());
}

#[test]
fn still_thinking_master_done_yields_separator_without_seconds() {
  let mut aggregator = MessageAggregator::new(0, true, BackendsConfig::default());
  let deltas = aggregator
    .feed(&json!({"type": "master_done", "still_thinking": true, "timestamp": "t1"}))
    .unwrap();
  assert_eq!(
    deltas,
    vec![json!({
      "type": "message",
      "message": {
        "role": "separator",
        "thinking_seconds": null,
        "event_index": 0,
        "id": "legacy:0",
        "timestamp": "t1",
      },
    })]
  );
}

#[test]
fn task_delegated_message_exposes_metadata_without_full_description_body() {
  // The event route rides the delegation card. The pool lists the delegated member, so the card names it.
  let backends = BackendsConfig {
    entries: Default::default(),
    pools: vec![charliebot_core::config::PoolConfig {
      id: "human-communication".to_string(),
      label: "Human communication".to_string(),
      members: vec![charliebot_core::config::PoolMember { backend: "codex-o3".to_string() }],
      visible: true,
    }],
    routing: None,
    options: Vec::new(),
    calls: charliebot_core::config::CallsConfig::default(),
  };
  let mut aggregator = MessageAggregator::new(0, true, backends.clone());
  let long_description = "## Goal\nDo a long task spec that belongs in Workers.";
  let invocation = json!({
    "task_type": "implement",
    "repo_path": "/tmp/repo",
    "base_branch": "main",
    "task_spec_file": "/tmp/task.md",
    "reviewer_context_file": "/tmp/reviewer.md",
    "keep_worktree": false,
    "backend": "codex-o3",
  });
  let deltas = aggregator
    .feed(&json!({
      "type": "task_delegated",
      "thread_id": "thread-id",
      "description": long_description,
      "timestamp": "2026-07-01T12:00:00Z",
      "backend": "codex-o3",
      "pool": "human-communication",
      "model": "o3",
      "route": {"backends": ["codex-o3"], "reason": "design"},
      "delegate_invocation": invocation,
    }))
    .unwrap();
  assert_eq!(
    deltas,
    vec![json!({
      "type": "message",
      "message": {
        "role": "task_delegated",
        "content": "Task delegated",
        "thread_id": "thread-id",
        "child_session_id": "",
        "delegate_invocation": invocation,
        "backend": "codex-o3",
        "pool": "human-communication",
        "model": "o3",
        "route": {"backends": ["codex-o3"], "reason": "design"},
        "event_index": 0,
        "id": "legacy:0",
        "timestamp": "2026-07-01T12:00:00Z",
      },
    })]
  );
  assert!(!deltas[0]["message"]["content"].as_str().unwrap().contains(long_description));
  assert!(deltas[0]["message"].get("description").is_none());

  // A member the pool does not list shows no member; the pool name still shows.
  let mut outside = MessageAggregator::new(0, true, backends);
  let outside_deltas = outside
    .feed(&json!({
      "type": "task_delegated",
      "thread_id": "thread-id",
      "description": long_description,
      "timestamp": "2026-07-01T12:00:00Z",
      "backend": "retired-o1",
      "pool": "human-communication",
      "model": "o3",
      "route": {"backends": ["retired-o1"], "reason": "design"},
      "delegate_invocation": invocation,
    }))
    .unwrap();
  assert_eq!(outside_deltas[0]["message"]["backend"], Value::Null);
  assert_eq!(outside_deltas[0]["message"]["pool"], "human-communication");
}

#[test]
fn quota_failover_renders_the_backend_and_recovery_time() {
  // The recovery line names the backend and the time it recovers.
  let mut aggregator = MessageAggregator::new(0, true, BackendsConfig::default());
  let deltas = aggregator
    .feed(&json!({
      "type": "quota_failover",
      "from": "fake",
      "to": "strong",
      "recovers_at": "2030-01-02T03:04+00:00",
    }))
    .unwrap();
  assert_eq!(
    deltas[0]["message"],
    json!({
      "role": "system",
      "content": "Quota exhausted on fake: switched to strong; fake recovers at 2030-01-02T03:04+00:00",
      "event_index": 0,
      "id": "legacy:0",
      "timestamp": null,
    })
  );
}

#[test]
fn a_switch_recorded_for_a_refusal_or_a_timeout_names_its_own_reason() {
  for (reason, head) in [
    (event_types::QUOTA_REASON_ACCESS_REFUSED, "Access refused on fake: switched to strong"),
    (event_types::QUOTA_REASON_TIMEOUT, "Timeout on fake: switched to strong"),
    (event_types::QUOTA_REASON_ITERATION_FAILURE, "Iteration failed on fake: switched to strong"),
  ] {
    let mut aggregator = MessageAggregator::new(0, true, BackendsConfig::default());
    let deltas = aggregator
      .feed(&json!({
        "type": "quota_failover",
        "from": "fake",
        "to": "strong",
        "reason": reason,
        "recovers_at": "2030-01-02T03:04+00:00",
      }))
      .unwrap();
    assert_eq!(
      deltas[0]["message"]["content"],
      format!("{head}; fake recovers at 2030-01-02T03:04+00:00"),
      "{reason}"
    );
  }
}

#[test]
fn a_pooled_quota_failover_names_the_pool_members_and_keeps_each_raw_id() {
  use charliebot_core::config::{BackendOption, CallsConfig, PoolConfig, PoolMember};
  let option = |id: &str, label: &str| BackendOption {
    id: id.to_string(),
    label: label.to_string(),
    model: "synthetic-model".to_string(),
    prompt_overlay: None,
    billing: None,
    backend_type: "synthetic".to_string(),
    type_fields: Default::default(),
    visible: true,
    manager_turns_only: false,
  };
  let backends = BackendsConfig {
    entries: Default::default(),
    routing: None,
    options: vec![option("member-a", "CC · Member A"), option("member-b", "CC · Member B")],
    pools: vec![PoolConfig {
      id: "pool-a".to_string(),
      label: "Pool A".to_string(),
      members: vec![
        PoolMember { backend: "member-a".to_string() },
        PoolMember { backend: "member-b".to_string() },
      ],
      visible: true,
    }],
    calls: CallsConfig::default(),
  };
  let mut aggregator = MessageAggregator::new(0, true, backends.clone());
  let deltas = aggregator
    .feed(&json!({
      "type": "quota_failover",
      "set": "pool-a",
      "from": "member-a",
      "to": "member-b",
      "reason": event_types::QUOTA_REASON_SUBSCRIPTION_RESET,
      "recovers_at": "2030-01-02T03:04+00:00",
    }))
    .unwrap();
  let content = deltas[0]["message"]["content"].as_str().unwrap();
  assert_eq!(
    content,
    "Subscription quota reset: switched from CC · Member A (member-a) to Pool A → CC · Member B (member-b); \
       CC · Member A recovers at 2030-01-02T03:04+00:00"
  );
  // A reader that searches the dialog for either raw id still finds the line.
  assert!(content.contains("member-a") && content.contains("member-b"));

  // The other reasons label each side too.
  let mut aggregator = MessageAggregator::new(0, true, backends);
  let deltas = aggregator
    .feed(&json!({
      "type": "quota_failover",
      "set": "pool-a",
      "from": "member-a",
      "to": "member-b",
      "reason": event_types::QUOTA_REASON_TIMEOUT,
    }))
    .unwrap();
  assert_eq!(
    deltas[0]["message"]["content"],
    "Timeout on CC · Member A (member-a): switched to Pool A → CC · Member B (member-b)"
  );
}

/// A pool switch between two options of different models commits as the fallback notice: it names each
/// option's label, and `content` keeps the sentence the system line shows.
#[test]
fn a_pool_switch_between_models_commits_the_fallback_notice() {
  let mut aggregator =
    MessageAggregator::new(0, true, crate::store::test_support::pool_failover_backends());
  let deltas = aggregator
    .feed(&json!({
      "type": "quota_failover",
      "set": "mixed",
      "from": "opus",
      "to": "swe",
      "reason": event_types::QUOTA_REASON_QUOTA_ERROR,
      "recovers_at": "2030-01-02T03:04+00:00",
    }))
    .unwrap();
  let arrow = char::from_u32(0x2192).unwrap();
  assert_eq!(
    deltas[0]["message"],
    json!({
      "role": event_types::MODEL_FALLBACK_NOTICE,
      "configured_model": "CC · Opus · product",
      "served_models": ["Devin · SWE-2.1 (xhigh)"],
      "content": format!(
        "Quota exhausted on CC · Opus · product (opus): switched to Mixed {arrow} Devin · SWE-2.1 (xhigh) (swe); \
         CC · Opus · product recovers at 2030-01-02T03:04+00:00"
      ),
      "event_index": 0,
      "id": "legacy:0",
      "timestamp": null,
    })
  );
}

/// The return to the first model is a model switch too, under any reason the event names.
#[test]
fn a_pool_switch_back_to_the_first_model_is_a_notice_under_each_reason() {
  for reason in [
    event_types::QUOTA_REASON_NEAR_EXHAUSTION,
    event_types::QUOTA_REASON_SUBSCRIPTION_RESET,
    event_types::QUOTA_REASON_ACCESS_REFUSED,
    event_types::QUOTA_REASON_TIMEOUT,
    event_types::QUOTA_REASON_ITERATION_FAILURE,
    event_types::QUOTA_REASON_QUOTA_ERROR,
  ] {
    let mut aggregator =
      MessageAggregator::new(0, true, crate::store::test_support::pool_failover_backends());
    let deltas = aggregator
      .feed(&json!({
        "type": "quota_failover",
        "set": "mixed",
        "from": "swe",
        "to": "opus",
        "reason": reason,
      }))
      .unwrap();
    let message = &deltas[0]["message"];
    assert_eq!(message["role"], event_types::MODEL_FALLBACK_NOTICE, "{reason}");
    assert_eq!(message["configured_model"], "Devin · SWE-2.1 (xhigh)", "{reason}");
    assert_eq!(message["served_models"], json!(["CC · Opus · product"]), "{reason}");
    assert!(
      message["content"].as_str().unwrap().contains("switched"),
      "{reason} keeps its sentence as the notice's content"
    );
  }
}

/// A switch between options of one model — another login — and a switch to or from a member no option holds, or one
/// that names no model, stays the grey system line.
#[test]
fn a_pool_switch_that_is_not_a_model_change_stays_the_system_line() {
  for (from, to) in [
    ("swe", "swe-high"), // another login of the same model
    ("opus", "ghost"),   // the target is no configured option
    ("ghost", "opus"),   // the source is no configured option
    ("opus", "nomodel"), // the target names no model
    ("nomodel", "opus"), // the source names no model
  ] {
    let mut aggregator =
      MessageAggregator::new(0, true, crate::store::test_support::pool_failover_backends());
    let deltas = aggregator
      .feed(&json!({
        "type": "quota_failover",
        "set": "mixed",
        "from": from,
        "to": to,
        "recovers_at": "2030-01-02T03:04+00:00",
      }))
      .unwrap();
    assert_eq!(deltas[0]["message"]["role"], "system", "{from} -> {to}");
    assert!(deltas[0]["message"].get("configured_model").is_none(), "{from} -> {to}");
  }
}

#[test]
fn quota_failover_states_an_unavailable_handoff_summary() {
  let mut aggregator = MessageAggregator::new(0, true, BackendsConfig::default());
  let deltas = aggregator
    .feed(&json!({
      "type": "quota_failover",
      "from": "fake",
      "to": "strong",
      "recovers_at": "2030-01-02T03:04+00:00",
      "reason": "quota_error",
      "set": "pool",
      "summary": "unavailable: the run's events log is missing",
    }))
    .unwrap();
  assert_eq!(
    deltas[0]["message"]["content"],
    "Quota exhausted on fake: switched to strong; fake recovers at 2030-01-02T03:04+00:00; handoff summary \
       unavailable: the run's events log is missing"
  );
}

#[test]
fn tool_use_attaches_to_buffer_then_tool_result_updates_output() {
  let mut aggregator = MessageAggregator::new(0, true, BackendsConfig::default());
  aggregator
    .feed(&assistant_text_tool_use_event("Running", "Bash", json!({"command": "ls"}), "t1"))
    .unwrap();
  aggregator
    .feed(&json!({
      "type": "user",
      "message": {"content": [{"type": "tool_result", "content": "file1\nfile2", "is_error": false}]},
    }))
    .unwrap();
  let draft = aggregator.pending_draft_message().unwrap();
  assert_eq!(draft["content"], "Running");
  assert_eq!(
    draft["tools"],
    json!([{
      "name": "Bash",
      "input": {"command": "ls"},
      "output": "file1\nfile2",
      "is_error": false,
    }])
  );
}

#[test]
fn run_tool_counts_match_rows_and_keep_standalone_exit_plan_mode() {
  let long_command = "x".repeat(TOOL_PREVIEW_CHARS + 50);
  let events = vec![
    json!({
      "type": "assistant",
      "message": {"content": [
        {"type": "tool_use", "name": "Bash", "input": {"command": long_command}},
        {"type": "tool_use", "name": "ExitPlanMode", "input": {"plan": "done"}},
      ]},
      "timestamp": "assistant-time",
    }),
    json!({"type": "tool_use", "name": "Read", "input": {"file_path": "/tmp/file"}, "timestamp": "tool-time"}),
    json!({
      "type": "tool_use",
      "name": "ExitPlanMode",
      "input": {"plan": "standalone event"},
      "timestamp": "standalone-plan-time",
    }),
    json!({
      "type": "assistant",
      "message": {"content": [{"type": "tool_use", "name": "ExitPlanMode", "input": {"plan": "done"}}]},
      "timestamp": "plan-time",
    }),
  ];
  let mut aggregator = MessageAggregator::new(0, false, BackendsConfig::default());
  let mut messages = Vec::new();
  for event in &events {
    messages.extend(
      aggregator
        .feed(event)
        .unwrap()
        .into_iter()
        .filter(|delta| delta["type"] == "message")
        .map(|delta| delta["message"].clone()),
    );
  }
  messages.extend(aggregator.flush_pending().into_iter().map(|delta| delta["message"].clone()));
  let rendered_tool_rows = messages
    .iter()
    .map(|message| message.get("tools").and_then(Value::as_array).map_or(0, Vec::len))
    .sum::<usize>();

  assert_eq!(run_tool_call_count(&events.iter().collect::<Vec<_>>()), rendered_tool_rows);
  assert_eq!(rendered_tool_rows, 3);
  assert_eq!(
    run_last_tool(&events.iter().collect::<Vec<_>>()),
    Some(
      json!({"name": "ExitPlanMode", "input": {"plan": "standalone event"}, "timestamp": "standalone-plan-time"})
    )
  );
  let last_bash = run_last_tool(&events[..1].iter().collect::<Vec<_>>()).unwrap();
  assert_eq!(last_bash["name"], "Bash");
  assert_eq!(last_bash["input"]["command"].as_str().unwrap().chars().count(), TOOL_PREVIEW_CHARS);
}

#[test]
fn run_cause_uses_message_before_content_and_falls_back_to_newest_text() {
  let events = [
    json!({"type": "error", "content": "usable older stderr", "timestamp": "older"}),
    json!({"type": "error", "content": "  ", "timestamp": "empty"}),
    json!({"type": "error", "timestamp": "newest-empty"}),
  ];
  assert_eq!(
    run_cause(&events.iter().collect::<Vec<_>>()),
    Some((
      "usable older stderr".to_string(),
      "usable older stderr".to_string(),
      0,
      "older".to_string()
    ))
  );

  let events = [
    json!({"type": "error", "message": "older message", "timestamp": "older"}),
    json!({"type": "error", "message": "newest message", "content": "newer content", "timestamp": "newest"}),
  ];
  assert_eq!(run_cause(&events.iter().collect::<Vec<_>>()).unwrap().0, "newest message");
}

#[test]
fn thinking_is_flushed_with_assistant_draft() {
  let mut aggregator = MessageAggregator::new(0, true, BackendsConfig::default());
  aggregator
    .feed(&json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "Hi"}]}, "timestamp": "t1"}))
    .unwrap();
  aggregator.feed(&json!({"type": "thinking", "content": "planning", "timestamp": "t2"})).unwrap();
  let deltas = aggregator
    .feed(&json!({"type": "master_done", "thinking_seconds": 1, "timestamp": "t3"}))
    .unwrap();
  assert_eq!(deltas[0]["message"]["role"], "assistant");
  assert_eq!(deltas[0]["message"]["content"], "Hi");
  assert_eq!(deltas[0]["message"]["thinking"], "planning");
  assert_eq!(deltas[1]["message"]["role"], "separator");
}

#[test]
fn stream_deltas_stay_bounded_after_a_giant_tool_result() {
  let mut aggregator = MessageAggregator::new(0, true, BackendsConfig::default());
  aggregator
    .feed(&json!({"type": "tool_use", "name": "Bash", "input": {"cmd": "cat big.log"}}))
    .unwrap();
  aggregator
    .feed(&json!({"type": "tool_result", "tool_name": "Bash", "content": "z".repeat(10_000_000)}))
    .unwrap();
  let mut serialized = Vec::new();
  for i in 0..20 {
    aggregator.feed(&assistant_text_event(&format!("delta {i}"))).unwrap();
    let draft = aggregator.pending_draft_message().unwrap();
    serialized.push(serde_json::to_string(&draft).unwrap().len());
  }
  assert!(serialized.iter().all(|len| *len < 100_000));
}

#[test]
fn task_delegated_timestamp_falls_back_to_created_at_then_null() {
  let cases = [
    (json!({"type": "task_delegated", "thread_id": "t"}), Value::Null),
    (json!({"type": "task_delegated", "timestamp": "", "created_at": ""}), json!("")),
    (json!({"type": "task_delegated", "timestamp": "", "created_at": "c"}), json!("c")),
    (json!({"type": "task_delegated", "timestamp": "t", "created_at": "c"}), json!("t")),
  ];
  for (event, expected) in cases {
    let deltas = MessageAggregator::new(0, false, BackendsConfig::default()).feed(&event).unwrap();
    assert_eq!(deltas[0]["message"]["timestamp"], expected, "event {event}");
  }
}

#[test]
fn a_system_event_without_a_message_leaves_the_draft_open() {
  let mut aggregator = MessageAggregator::new(0, true, BackendsConfig::default());
  aggregator.feed(&assistant_text_event("draft")).unwrap();
  let deltas = aggregator.feed(&json!({"type": "system", "subtype": "status"})).unwrap();
  assert!(deltas.is_empty());
  assert_eq!(aggregator.pending_draft_message().unwrap()["content"], "draft");
}

#[test]
fn a_feature_renderer_that_renders_nothing_still_commits_the_draft() {
  let renderers = EventRenderers {
    by_type: HashMap::from([(
      "quiet_event".to_string(),
      Arc::new(|_: &Value| Ok(None)) as Arc<dyn EventRenderer>,
    )]),
    ..Default::default()
  };
  let mut aggregator =
    MessageAggregator::with_renderers(0, true, renderers, BackendsConfig::default());
  aggregator.feed(&assistant_text_event("draft")).unwrap();
  let deltas = aggregator.feed(&json!({"type": "quiet_event"})).unwrap();
  assert_eq!(deltas.len(), 1);
  assert_eq!(deltas[0]["type"], "message");
  assert_eq!(deltas[0]["message"]["content"], "draft");
  assert!(aggregator.pending_draft_message().is_none());
}

#[test]
fn task_reopened_without_a_reason_drops_the_trailing_space() {
  let deltas = MessageAggregator::new(0, false, BackendsConfig::default())
    .feed(&json!({"type": "task_reopened"}))
    .unwrap();
  assert_eq!(deltas[0]["message"]["content"], "Task reopened:");
}

#[test]
fn model_note_names_the_model_family() {
  for (model, note) in [
    ("claude", "by Claude"),
    ("claude-opus-5", "by Opus"),
    ("Sonnet-X", "by Sonnet"),
    ("CLAUDE-haiku-5", "by Haiku"),
  ] {
    assert_eq!(model_note(&json!({"model": model})), note, "model {model}");
  }
}

#[test]
fn the_last_text_of_a_run_joins_a_continued_row() {
  let events = [
    json!({"type": "assistant", "timestamp": "t1", "message": {"content": [{"type": "text", "text": "First sentence."}]}}),
    json!({"type": "user", "content": "meanwhile"}),
    json!({"type": "assistant", "timestamp": "t2", "continues_text": true,
      "message": {"content": [{"type": "text", "text": " The rest."}]}}),
  ];
  let refs: Vec<&Value> = events.iter().collect();
  let expected = json!({"text": "First sentence. The rest.", "timestamp": "t2"});
  assert_eq!(run_last_assistant_text(&refs).unwrap(), Some(expected.clone()));
  assert_eq!(run_last_text(&refs).unwrap(), Some(expected));
}

#[test]
fn a_model_fallback_message_passes_on_the_stored_fields_of_each_shape() {
  let events = vec![
    json!({"type": "model_fallback_notice", "id": "refusal", "configured_model": "old", "served_models": ["new"],
      "reason": "safeguard refusal (cyber)"}),
    json!({"type": "model_fallback_notice", "id": "subagent", "configured_model": "old", "served_models": ["new"],
      "subagent": true}),
    json!({"type": "model_fallback_notice", "id": "quota", "content": "A is out. B answers.",
      "configured_model": "A", "served_models": ["B"]}),
    json!({"type": "model_fallback_notice", "id": "text-only", "content": "Both are out."}),
  ];
  let messages: Vec<Value> = frames_of(&events)
    .into_iter()
    .map(|frame| {
      let mut message = frame["message"].clone();
      for key in ["id", "timestamp", "event_index"] {
        message.as_object_mut().expect("a message is an object").remove(key);
      }
      message
    })
    .collect();
  let role = event_types::MODEL_FALLBACK_NOTICE;
  assert_eq!(
    messages,
    [
      json!({"role": role, "configured_model": "old", "served_models": ["new"],
        "reason": "safeguard refusal (cyber)", "subagent": false, "content":
        "Answered by new instead of old until this turn ends. Reason: safeguard refusal (cyber)."}),
      json!({"role": role, "configured_model": "old", "served_models": ["new"], "subagent": true,
        "content": "A subagent was answered by new instead of old. Reason: not reported."}),
      json!({"role": role, "configured_model": "A", "served_models": ["B"], "content": "A is out. B answers."}),
      json!({"role": role, "content": "Both are out."}),
    ]
  );
}

/// For you pairs a stale-thread refusal with its reply by the thread the row names.
#[test]
fn a_refusal_row_keeps_the_thread_its_record_names() {
  let refusal =
    |id: &str| json!({"type": "assistant_error", "id": id, "content": "stale_thread: unread"});
  let mut named = refusal("new");
  named["thread"] = json!("1700000000.000100");
  let frames = frames_of(&[named, refusal("old")]);
  let threads: Vec<&Value> = frames.iter().map(|frame| &frame["message"]["thread"]).collect();
  assert_eq!(threads, [&json!("1700000000.000100"), &Value::Null]);
}

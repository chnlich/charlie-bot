use charliebot_services::usage::RecordKind;
use rusqlite::types::Value as SqlValue;
use serde_json::{Value, json};

use super::{CALL_PREFIX, RunFacts, RunTotals, split_calls};
use crate::run_fields::CHARLIE_BOT_SOURCE;

const STARTED: &str = "2026-01-10T08:00:00+00:00";

fn facts() -> RunFacts<'static> {
  RunFacts {
    run_id: "r1",
    account: "acct-a",
    started_at: SqlValue::Text(STARTED.to_string()),
    sessions: vec!["s-a".to_string()],
  }
}

fn facts_started(started: &str) -> RunFacts<'static> {
  RunFacts { started_at: SqlValue::Text(started.to_string()), ..facts() }
}

fn totals(input: i64, cache_write: i64, cache_read: i64, output: i64) -> RunTotals {
  RunTotals { input, cache_write, cache_read, output }
}

fn assistant(
  id: &str,
  model: &str,
  input: i64,
  cache_write: i64,
  cache_read: i64,
  output: i64,
) -> Value {
  json!({
    "type": "assistant",
    "message": {
      "id": id,
      "model": model,
      "usage": {
        "input_tokens": input,
        "cache_creation_input_tokens": cache_write,
        "cache_read_input_tokens": cache_read,
        "output_tokens": output,
      },
    },
  })
}

#[test]
fn a_run_splits_into_one_call_per_message_sharing_the_unstreamed_output_and_the_last_call_takes_the_rest()
 {
  let objects = [
    assistant("m1", "claude-haiku-5-5", 10, 0, 5, 4),
    assistant("m2", "claude-haiku-5-5", 20, 0, 5, 6),
    assistant("m3", "claude-haiku-5-5", 0, 0, 0, 0),
  ];
  // The result's output is 20 and the streamed output 10, so 10 is shared: 3 each, and the last call takes the 1 left
  // over.
  let records = split_calls(&facts(), &objects, &totals(30, 0, 10, 20)).unwrap().unwrap();
  let ids: Vec<&str> = records.iter().map(|record| record.record_id.as_str()).collect();
  assert_eq!(ids, ["call:r1/m1", "call:r1/m2", "call:r1/m3"]);
  let outputs: Vec<i64> = records.iter().map(|record| record.output.int()).collect();
  assert_eq!(outputs, [7, 9, 4]);
  assert_eq!(records.iter().map(|record| record.output.int()).sum::<i64>(), 20);
  let inputs: Vec<i64> = records.iter().map(|record| record.in_fresh.int()).collect();
  assert_eq!(inputs, [10, 20, 0]);
  for record in &records {
    assert!(matches!(record.kind, RecordKind::Fallback));
    assert_eq!(record.source, CHARLIE_BOT_SOURCE);
    assert_eq!(record.account, "acct-a");
    assert_eq!(record.sessions, ["s-a"]);
    assert!(record.record_id.starts_with(CALL_PREFIX));
  }
}

#[test]
fn a_split_whose_sums_differ_from_the_result_fails_and_names_the_run() {
  let objects = [assistant("m1", "claude-haiku-5-5", 10, 0, 0, 4)];
  let error = split_calls(&facts(), &objects, &totals(31, 0, 0, 4)).unwrap_err();
  let text = format!("{error:#}");
  assert!(text.contains("run r1 does not split"), "{text}");
  assert!(text.contains("its result to 31"), "{text}");
}

#[test]
fn a_repeated_message_id_counts_once_with_its_last_copy() {
  // A message streams in several copies that repeat its usage. Summing the copies would count the input twice.
  let objects = [
    assistant("m1", "claude-haiku-5-5", 10, 0, 0, 4),
    assistant("m1", "claude-haiku-5-5", 10, 0, 0, 9),
  ];
  let records = split_calls(&facts(), &objects, &totals(10, 0, 0, 9)).unwrap().unwrap();
  assert_eq!(records.len(), 1);
  assert_eq!(records[0].output.int(), 9);
}

#[test]
fn a_synthetic_or_usage_free_message_is_not_a_call() {
  let user = json!({"type": "user", "message": {"id": "u1", "model": "claude-haiku-5-5"}});
  let no_usage = json!({"type": "assistant", "message": {"id": "m2", "model": "claude-haiku-5-5"}});
  let synthetic = assistant("m3", "<synthetic>", 99, 0, 0, 99);
  let objects = [user.clone(), no_usage.clone(), synthetic.clone()];
  assert!(split_calls(&facts(), &objects, &totals(0, 0, 0, 0)).unwrap().is_none());

  let real = assistant("m1", "claude-haiku-5-5", 10, 0, 0, 4);
  let objects = [user, real, no_usage, synthetic];
  let records = split_calls(&facts(), &objects, &totals(10, 0, 0, 4)).unwrap().unwrap();
  assert_eq!(
    records.iter().map(|record| record.record_id.as_str()).collect::<Vec<_>>(),
    ["call:r1/m1"]
  );
}

#[test]
fn streamed_output_above_the_result_output_fails_and_names_the_run() {
  let objects = [assistant("m1", "claude-haiku-5-5", 10, 0, 0, 10)];
  let error = split_calls(&facts(), &objects, &totals(10, 0, 0, 5)).unwrap_err();
  assert!(
    format!("{error:#}").contains("run r1: its streamed output 10 exceeds the result's output 5")
  );
}

#[test]
fn each_call_keeps_its_one_hour_part_from_its_own_cache_creation_split() {
  let split = json!({
    "type": "assistant",
    "message": {
      "id": "m1",
      "model": "claude-haiku-5-5",
      "usage": {
        "input_tokens": 1,
        "cache_creation_input_tokens": 1000,
        "cache_read_input_tokens": 0,
        "output_tokens": 1,
        "cache_creation": {"ephemeral_5m_input_tokens": 600, "ephemeral_1h_input_tokens": 400},
      },
    },
  });
  let objects = [split, assistant("m2", "claude-haiku-5-5", 1, 0, 0, 1)];
  let records = split_calls(&facts(), &objects, &totals(2, 1000, 0, 2)).unwrap().unwrap();
  assert_eq!(records[0].cache_write_1h, Some(400));
  assert_eq!(records[1].cache_write_1h, Some(0));
}

#[test]
fn a_cache_write_without_a_split_leaves_its_one_hour_part_unknown() {
  let objects = [assistant("m1", "claude-haiku-5-5", 1, 1000, 0, 1)];
  let records = split_calls(&facts(), &objects, &totals(1, 1000, 0, 1)).unwrap().unwrap();
  assert_eq!(records[0].cache_write_1h, None);
}

#[test]
fn a_one_hour_split_that_does_not_add_up_fails_and_names_the_run() {
  let split = json!({
    "type": "assistant",
    "message": {
      "id": "m1",
      "model": "claude-haiku-5-5",
      "usage": {
        "input_tokens": 1,
        "cache_creation_input_tokens": 1000,
        "output_tokens": 1,
        "cache_creation": {"ephemeral_5m_input_tokens": 600, "ephemeral_1h_input_tokens": 300},
      },
    },
  });
  let error = split_calls(&facts(), &[split], &totals(1, 1000, 0, 1)).unwrap_err();
  assert!(format!("{error:#}").contains("run r1 does not split"), "{error:#}");
}

#[test]
fn a_run_whose_start_time_is_not_text_fails_and_names_the_run() {
  let objects = [assistant("m1", "claude-haiku-5-5", 10, 0, 5, 4)];
  let facts = RunFacts { started_at: SqlValue::Integer(1), ..facts() };
  let error = split_calls(&facts, &objects, &totals(10, 0, 5, 4)).unwrap_err();
  assert!(format!("{error:#}").contains("run r1 has a start time that is not text"), "{error:#}");
}

#[test]
fn a_gemini_4_message_keeps_its_logged_counts_even_from_the_cutover() {
  // Gemini 4 runs stay whole in run_split and never reach this split, so the cutover's cache-write rule does not
  // apply here: a message whose counts reach this split keeps them as logged, from the cutover too.
  let started = "2027-01-12T00:00:00Z";
  let objects = [assistant("m1", "gemini-4-neon", 1000, 0, 3096, 4)];
  let records =
    split_calls(&facts_started(started), &objects, &totals(1000, 0, 3096, 4)).unwrap().unwrap();
  assert_eq!(records[0].in_fresh.int(), 1000);
  assert_eq!(records[0].cache_write.int(), 0);
  assert_eq!(records[0].cache_read.int(), 3096);
}

use std::path::Path;

use charliebot_services::usage::{RecordKind, UsageRecord};
use rusqlite::Connection;
use rusqlite::types::Value as SqlValue;
use serde_json::{Value, json};

use super::{
  CLAUDE_CODE_SOURCE, KeepWhole, mark_gone_transcript_splits, mark_keep_whole, record_run_file,
  restore_runs, retire_whole_run, splits_per_call,
};
use crate::ledger::{StoredRecord, UsageLedger};
use crate::run_calls::{RunFacts, RunTotals, split_calls};
use crate::run_fields::CHARLIE_BOT_SOURCE;

const HOST: &str = "host-a";
const PATH: &str = "/logs/run.ndjson";
const TS: &str = "2026-01-10T08:00:00+00:00";
const STAMP: &str = "2026-12-10T00:00:00+00:00";

/// A whole Claude Code run row: 100 fresh input, 10 cache-read and 20 output tokens, read from `sessions`.
fn run_record(run: &str, sessions: &[&str]) -> UsageRecord {
  UsageRecord {
    record_id: format!("run:{run}"),
    kind: RecordKind::Fallback,
    source: CHARLIE_BOT_SOURCE.to_string(),
    model: "claude-haiku-5-5".to_string(),
    account: "acct-a".to_string(),
    ts: TS.to_string(),
    in_fresh: 100,
    cache_write: 0,
    cache_write_1h: None,
    cache_read: 10,
    in_unsplit: 0,
    output: 20,
    sessions: sessions.iter().map(|session| (*session).to_string()).collect(),
  }
}

/// The run's two calls, split from the same totals as `run_record`: 60 and 40 input, 4 and 6 cache-read, and 20
/// output, of which 11 streamed.
fn split_run(run: &str, sessions: &[&str]) -> Vec<StoredRecord> {
  let objects = [
    json!({"type": "assistant", "message": {"id": "m1", "model": "claude-haiku-5-5", "usage": {
      "input_tokens": 60, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 4, "output_tokens": 5}}}),
    json!({"type": "assistant", "message": {"id": "m2", "model": "claude-haiku-5-5", "usage": {
      "input_tokens": 40, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 6, "output_tokens": 6}}}),
  ];
  let facts = RunFacts {
    run_id: run,
    account: "acct-a",
    started_at: SqlValue::Text(TS.to_string()),
    sessions: sessions.iter().map(|session| (*session).to_string()).collect(),
  };
  let totals = RunTotals { input: 100, cache_write: 0, cache_read: 10, output: 20 };
  split_calls(&facts, &objects, &totals).unwrap().unwrap()
}

fn table_rows(conn: &Connection, query: &str) -> Vec<Vec<SqlValue>> {
  let mut statement = conn.prepare(query).unwrap();
  let width = statement.column_count();
  let mapped = statement
    .query_map([], |row| {
      (0..width)
        .map(|index| row.get::<_, SqlValue>(index))
        .collect::<rusqlite::Result<Vec<SqlValue>>>()
    })
    .unwrap();
  mapped.collect::<rusqlite::Result<Vec<_>>>().unwrap()
}

/// Every row of the usage table and of the fallback sessions, in a fixed order.
fn dump(conn: &Connection) -> (Vec<Vec<SqlValue>>, Vec<Vec<SqlValue>>) {
  (
    table_rows(conn, "SELECT * FROM usage ORDER BY record_id, host"),
    table_rows(conn, "SELECT * FROM fallback_sessions ORDER BY record_id, session"),
  )
}

fn backups(conn: &Connection) -> i64 {
  conn.query_row("SELECT COUNT(*) FROM run_row_backup", [], |row| row.get(0)).unwrap()
}

/// A Claude Code transcript row with 20 cache-write tokens and the given 1-hour part.
fn claude_write(record_id: &str, cache_write_1h: Option<i64>) -> UsageRecord {
  UsageRecord {
    record_id: record_id.to_string(),
    kind: RecordKind::Native,
    source: CLAUDE_CODE_SOURCE.to_string(),
    model: "claude-opus-5-5".to_string(),
    account: "acct-a".to_string(),
    ts: TS.to_string(),
    in_fresh: 10,
    cache_write: 20,
    cache_write_1h,
    cache_read: 0,
    output: 5,
    in_unsplit: 0,
    sessions: Vec::new(),
  }
}

#[test]
fn a_gone_transcripts_zero_one_hour_part_becomes_unknown_and_a_present_or_nonzero_one_is_kept() {
  let mut ledger = UsageLedger::in_memory().unwrap();
  let gone = [claude_write("gone-zero", Some(0)), claude_write("gone-split", Some(7))];
  ledger.record_file(HOST, "/gone.jsonl", "sig-gone", &gone).unwrap();
  ledger
    .record_file(HOST, "/present.jsonl", "sig-present", &[claude_write("present-zero", Some(0))])
    .unwrap();
  let split = |ledger: &UsageLedger, record_id: &str| -> Option<i64> {
    ledger
      .connection()
      .query_row("SELECT cache_write_1h FROM usage WHERE record_id = ?1", [record_id], |row| {
        row.get(0)
      })
      .unwrap()
  };

  let marked =
    mark_gone_transcript_splits(ledger.connection(), |origin| origin == "/present.jsonl").unwrap();

  assert_eq!(marked, 1);
  assert_eq!(
    split(&ledger, "gone-zero"),
    None,
    "a gone transcript cannot say whether its 0 is a split"
  );
  assert_eq!(split(&ledger, "gone-split"), Some(7), "a split already stored is kept");
  assert_eq!(split(&ledger, "present-zero"), Some(0), "a present transcript's 0 is its split");
}

#[test]
fn a_split_run_restores_its_row_its_sessions_and_the_aggregate_exactly() {
  let mut ledger = UsageLedger::in_memory().unwrap();
  ledger.record_file(HOST, PATH, "sig-1", &[run_record("r1", &["s-a"])]).unwrap();
  let before = (dump(ledger.connection()), ledger.model_rows().unwrap());

  assert!(retire_whole_run(ledger.connection(), "r1", STAMP).unwrap());
  ledger.write_records(HOST, PATH, &split_run("r1", &["s-a"]), STAMP).unwrap();
  let split = dump(ledger.connection());
  assert_eq!(split.0.len(), 2, "the run row is replaced by its two calls");
  assert_ne!(split, before.0, "the split changes the rows");

  assert_eq!(restore_runs(&ledger).unwrap(), 1);
  assert_eq!(dump(ledger.connection()), before.0);
  assert_eq!(ledger.model_rows().unwrap(), before.1);
  assert_eq!(backups(ledger.connection()), 0);
}

#[test]
fn a_failed_restore_changes_nothing_and_keeps_the_backup() {
  let mut ledger = UsageLedger::in_memory().unwrap();
  ledger.record_file(HOST, PATH, "sig-1", &[run_record("r1", &["s-a"])]).unwrap();
  retire_whole_run(ledger.connection(), "r1", STAMP).unwrap();
  ledger.write_records(HOST, PATH, &split_run("r1", &["s-a"]), STAMP).unwrap();
  ledger
    .connection()
    .execute("UPDATE run_row_backup SET fallback_json = 'not a list'", [])
    .unwrap();
  let before = (dump(ledger.connection()), ledger.model_rows().unwrap());

  let error = restore_runs(&ledger).unwrap_err();
  assert!(format!("{error:#}").contains("backup of run r1 has no session list"), "{error:#}");
  assert_eq!((dump(ledger.connection()), ledger.model_rows().unwrap()), before);
  assert_eq!(backups(ledger.connection()), 1);
}

/// The capture path retires a whole row and writes its calls in one savepoint. A call row that fails to write rolls the
/// retirement back: the run row, its sessions and the backup are as they were before the capture.
#[test]
fn a_capture_that_fails_while_it_splits_a_run_leaves_its_row_sessions_and_backup_as_they_were() {
  let mut ledger = UsageLedger::in_memory().unwrap();
  ledger.record_file(HOST, PATH, "sig-1", &[run_record("r1", &["s-a"])]).unwrap();
  let before = (dump(ledger.connection()), ledger.model_rows().unwrap());
  ledger
    .connection()
    .execute_batch(
      "CREATE TRIGGER fail_second_call BEFORE INSERT ON usage WHEN NEW.record_id = 'call:r1/m2' \
       BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
    )
    .unwrap();
  let run_path = "/logs/r1/agent.raw.ndjson";
  let error = record_run_file(
    &mut ledger,
    HOST,
    Path::new(run_path),
    run_path,
    "sig-2",
    &split_run("r1", &["s-a"]),
    STAMP,
  )
  .unwrap_err();
  assert!(format!("{error:#}").contains("injected failure"), "{error:#}");
  assert_eq!((dump(ledger.connection()), ledger.model_rows().unwrap()), before);
  assert_eq!(backups(ledger.connection()), 0);
}

#[test]
fn retiring_a_run_without_a_row_replaces_nothing() {
  let ledger = UsageLedger::in_memory().unwrap();
  assert!(!retire_whole_run(ledger.connection(), "missing", STAMP).unwrap());
  assert_eq!(backups(ledger.connection()), 0);
}

#[test]
fn a_marked_run_and_a_named_run_stay_whole_and_no_other_does() {
  let ledger = UsageLedger::in_memory().unwrap();
  mark_keep_whole(&ledger, &["r1".to_string()]).unwrap();
  let marked = KeepWhole { ledger: &ledger, named: &[] };
  assert!(marked.keeps("r1").unwrap());
  assert!(!marked.keeps("r2").unwrap());
  let named = KeepWhole { ledger: &ledger, named: &["r2".to_string()] };
  assert!(named.keeps("r2").unwrap());
}

#[test]
fn the_backup_holds_the_run_row_as_it_was_stored() {
  let mut ledger = UsageLedger::in_memory().unwrap();
  ledger.record_file(HOST, PATH, "sig-1", &[run_record("r1", &["s-a"])]).unwrap();
  retire_whole_run(ledger.connection(), "r1", STAMP).unwrap();
  let usage: String = ledger
    .connection()
    .query_row("SELECT usage_json FROM run_row_backup WHERE run_id = 'r1'", [], |row| row.get(0))
    .unwrap();
  let usage: Value = serde_json::from_str(&usage).unwrap();
  assert_eq!(usage["record_id"], "run:r1");
  assert_eq!(usage["kind"], "fallback");
  assert_eq!(usage["cache_write_1h"], Value::Null);
}

#[test]
fn only_a_claude_model_run_splits_per_call_and_a_gemini_4_run_stays_whole() {
  assert!(splits_per_call("claude-haiku-5-5"));
  assert!(!splits_per_call("gemini-4-neon"));
  assert!(!splits_per_call("gemini-4-hydrogen"));
}

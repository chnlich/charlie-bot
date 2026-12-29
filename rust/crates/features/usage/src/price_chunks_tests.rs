use charliebot_services::usage::{RecordKind, UsageRecord};

use super::*;
use crate::ledger::UsageLedger;

fn record(id: &str, kind: RecordKind, output: i64, session: &str) -> UsageRecord {
  UsageRecord {
    record_id: id.to_string(),
    kind,
    source: "Claude Code".to_string(),
    model: "claude-sonnet-5".to_string(),
    account: "acct-a".to_string(),
    ts: "2026-01-10T08:00:00+00:00".to_string(),
    in_fresh: 1,
    cache_write: 0,
    cache_read: 0,
    in_unsplit: 0,
    output,
    cache_write_1h: Some(0),
    sessions: vec![session.to_string()],
  }
}

fn outputs(conn: &Connection) -> Vec<i64> {
  let mut outputs = Vec::new();
  for_each(conn, |row| outputs.push(row.output)).expect("the rows read");
  outputs
}

#[test]
fn a_stored_chunk_never_answers_for_rows_that_changed() {
  let mut ledger = UsageLedger::in_memory().expect("a ledger");
  let write = |ledger: &mut UsageLedger, record: UsageRecord| {
    ledger.record_file("host-a", &record.record_id.clone(), "sig", &[record]).expect("writes");
  };
  write(&mut ledger, record("claude:a", RecordKind::Native, 2, "s1"));
  write(&mut ledger, record("run:b", RecordKind::Fallback, 3, "s2"));
  let steps: [(&str, &str, &[i64]); 4] = [
    ("a changed count", "UPDATE usage SET output = 5 WHERE record_id = 'claude:a'", &[5, 3]),
    ("a session that retires a fallback", "INSERT INTO native_sessions VALUES ('s2', 'x')", &[5]),
    ("a deleted row", "DELETE FROM usage WHERE record_id = 'claude:a'", &[]),
    ("a session that leaves", "DELETE FROM native_sessions", &[3]),
  ];
  for (step, change, expected) in steps {
    fill(ledger.connection()).expect("the chunks store");
    ledger.connection().execute_batch(change).expect("the change writes");
    assert_eq!(outputs(ledger.connection()), expected, "{step}");
  }
}

/// A plan that scans the table reads more than a GB of a full ledger from disk.
#[test]
fn the_capture_stamps_are_read_along_their_index() {
  let ledger = UsageLedger::in_memory().expect("a ledger");
  for query in [sql::LAST_CAPTURE_SQL.to_string(), sql::first_capture_sql()] {
    let mut statement =
      ledger.connection().prepare(&format!("EXPLAIN QUERY PLAN {query}")).expect("the query plans");
    let host = vec!["host-a"; statement.parameter_count()];
    let plan = statement
      .query_map(rusqlite::params_from_iter(host), |row| row.get::<_, String>(3))
      .expect("the plan reads")
      .collect::<rusqlite::Result<Vec<_>>>()
      .expect("the plan reads");
    assert!(!plan.iter().any(|step| step.contains("TEMP B-TREE")), "{plan:?}");
  }
}

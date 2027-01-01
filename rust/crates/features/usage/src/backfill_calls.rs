use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use charliebot_core::config::CharlieBotConfig;
use charliebot_services::RuntimeHooks;
use charliebot_store::run_logs;
use rusqlite::params;
use serde::Serialize;

use super::{ConversationRuns, master_records, run_record, thread_records};
use crate::ledger::UsageLedger;
use crate::ndjson;
use crate::record_id::{MASTER_PREFIX, RUN_PREFIX, THREAD_PREFIX};
use crate::run_fields::{LiveSessions, run_markers, run_metadata};

#[derive(Default, Serialize)]
pub struct Report {
  filled: usize,
  calls: i64,
  left_null: usize,
}

pub fn backfill_calls(
  ledger: &UsageLedger,
  config: &CharlieBotConfig,
  registry: &RuntimeHooks,
) -> anyhow::Result<BTreeMap<String, Report>> {
  let conn = ledger.connection();
  let mut report = BTreeMap::<String, Report>::new();
  let sessions = config.sessions_dir();
  let mut conversations = ConversationRuns::new(&sessions);
  let mut live = LiveSessions::default();
  let mut query = conn.prepare(&format!(
    "SELECT record_id, account, origin, calls IS NULL FROM usage WHERE
      (record_id GLOB '{RUN_PREFIX}*' OR record_id GLOB '{MASTER_PREFIX}*'
       OR record_id GLOB '{THREAD_PREFIX}*') ORDER BY origin"
  ))?;
  let mut rows = Vec::new();
  {
    let mut selected = query.query([])?;
    while let Some(row) = selected.next()? {
      let account: String = row.get(1)?;
      let totals = report.entry(account.clone()).or_default();
      if row.get::<_, bool>(3)? {
        totals.left_null += 1;
        rows.push((row.get::<_, String>(0)?, account, row.get::<_, String>(2)?));
      }
    }
  }
  let mut previous = String::new();
  let mut records = HashMap::new();
  for batch in rows.chunks(64) {
    let mut writes = Vec::new();
    for (id, account, origin) in batch {
      let path = Path::new(origin);
      if origin != &previous {
        previous.clone_from(origin);
        records.clear();
        if run_logs::resolve(path).is_none() {
          continue;
        }
        let read = (|| -> anyhow::Result<Vec<_>> {
          if id.starts_with(THREAD_PREFIX) {
            // The backfill neither compares nor writes the 1-hour split, so a log whose split does not add up still
            // gives its calls.
            return thread_records(path, config, registry, &mut live, false);
          }
          if id.starts_with(MASTER_PREFIX) {
            return master_records(path, config, registry);
          }
          let objects = ndjson::parse_marker_lines(path, &run_markers())?;
          let metadata = run_metadata(path)?;
          let state = (&mut live, &mut conversations);
          let record = run_record(&objects, &metadata, config, registry, account, path, state)?;
          Ok(record.into_iter().collect())
        })();
        // A log that no longer reads keeps its rows at NULL; the logs after it are still filled.
        let found = match read {
          Ok(found) => found,
          Err(error) => {
            eprintln!("{id}: log not read, skipped: {error:#}");
            continue;
          }
        };
        for row in found {
          if row.calls.is_some() {
            records.insert(row.record_id.clone(), row);
          }
        }
      }
      if let Some(row) = records.remove(id) {
        writes.push((account, origin, row));
      }
    }
    if writes.is_empty() {
      continue;
    }
    let tx = conn.unchecked_transaction()?;
    for (account, origin, row) in writes {
      let calls = row.calls.expect("only known counts queued");
      let updated = tx
        .prepare_cached(
          "UPDATE usage SET calls=? WHERE record_id=? AND calls IS NULL AND account=? AND origin=?
         AND in_fresh=? AND cache_write=? AND cache_read=? AND in_unsplit=? AND output=?",
        )?
        .execute(params![
          calls,
          row.record_id,
          account,
          origin,
          row.in_fresh,
          row.cache_write,
          row.cache_read,
          row.in_unsplit,
          row.output
        ])?;
      if updated == 1 {
        let totals = report.get_mut(account).expect("account counted above");
        totals.filled += 1;
        totals.calls += calls;
        totals.left_null -= 1;
      } else {
        eprintln!("{}: tokens or row changed, skipped", row.record_id);
      }
    }
    tx.commit()?;
  }
  Ok(report)
}

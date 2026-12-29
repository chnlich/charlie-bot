use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use charliebot_core::event_types::INPUT_EVENT_IDS;
use charliebot_core::list_price::TokenCounts;
use charliebot_core::run_kind::RunKind;
use charliebot_store::layout;
use charliebot_store::metadata::{
  CREATED_AT_FIELD, EXIT_CODE_FIELD, SCHEDULE_CRON, SCHEDULED_TASK, TASK_PARENT_ID_FIELD,
  TASK_SCHEDULE_SLOTS, TASK_TYPE_FIELD, read_metadata_value,
};
use charliebot_store::run_records::{
  ENDED_AT_FIELD, NATIVE_SESSION_ID_FIELD, RETRY_OF_RUN_ID_FIELD, REVIEW_OF_RUN_ID_FIELD,
  RUN_METADATA_NAME, STARTED_AT_FIELD, read_run_metadata,
};
use jiff::Timestamp;
use rusqlite::{OptionalExtension, params};
use serde_json::Value;

use crate::UsageLedger;
use crate::calendar::Week;
use crate::capture::subdirs;
use crate::record_id;

use super::attribution::{Attributor, call_id_of};
use super::types::{ExtractedData, RunMeta, SessionMeta, UsageCall, Window, price_parts};

pub(crate) fn extract(home: &Path, window: &Window) -> anyhow::Result<ExtractedData> {
  let sessions = read_sessions(home)?;
  let runs = read_runs(home, &sessions)?;
  let calls = read_usage(home, window, &runs, &sessions)?;
  Ok(ExtractedData { calls, runs, sessions })
}

fn read_sessions(home: &Path) -> anyhow::Result<BTreeMap<String, SessionMeta>> {
  let root = charliebot_core::config::sessions_dir_in(home);
  let directories =
    subdirs(&root)?.with_context(|| format!("no sessions directory {}", root.display()))?;
  let mut sessions = BTreeMap::new();
  for directory in directories {
    let path = layout::metadata_path(&directory);
    if !path.is_file() {
      continue;
    }
    let value =
      read_metadata_value(&path).with_context(|| format!("reading {}", path.display()))?;
    let scheduled_task = value[SCHEDULED_TASK].as_str();
    let folder = directory.file_name().unwrap_or_default().to_string_lossy();
    let id = value["id"].as_str().unwrap_or(&folder).to_string();
    let session = SessionMeta {
      id: id.clone(),
      parent_id: text(&value, TASK_PARENT_ID_FIELD),
      profile: text(&value, "profile").unwrap_or_default(),
      task_type: text(&value["task"], TASK_TYPE_FIELD),
      scheduled: scheduled_task.is_some() || value[SCHEDULE_CRON].is_string(),
      job_name: job_name_of(&value, scheduled_task),
      created_at: timestamp_field(&value, CREATED_AT_FIELD, &path)?,
    };
    sessions.insert(id, session);
  }
  Ok(sessions)
}

/// The jobs that a session serves are the keys of its schedule slots. A session without a slot
/// can still name its job in the scheduled task string.
fn job_name_of(session: &Value, scheduled_task: Option<&str>) -> Option<String> {
  let mut names: Vec<&str> = session
    .get(TASK_SCHEDULE_SLOTS)
    .and_then(Value::as_object)
    .into_iter()
    .flat_map(|slots| slots.keys().map(String::as_str))
    .collect();
  if names.is_empty() {
    return scheduled_task.map(str::to_owned);
  }
  names.sort_unstable();
  Some(names.join(", "))
}

/// Reads the run metadata of every session. No file is skipped by its modification time: a run
/// that started before the window can still own a call in it, and an active session does not
/// rewrite its metadata on each turn.
fn read_runs(
  home: &Path,
  sessions: &BTreeMap<String, SessionMeta>,
) -> anyhow::Result<BTreeMap<String, RunMeta>> {
  let root = charliebot_core::config::sessions_dir_in(home);
  let mut runs = BTreeMap::new();
  for session in sessions.values() {
    let run_root = layout::runs_dir(&root.join(&session.id));
    for directory in subdirs(&run_root)?.unwrap_or_default() {
      let path = directory.join(RUN_METADATA_NAME);
      let value = match read_run_metadata(&path) {
        Err(error) if error.kind() == ErrorKind::NotFound => continue,
        read => read.with_context(|| format!("reading {}", path.display()))?,
      };
      let run = parse_run(&value, &path, directory)?;
      if runs.insert(run.id.clone(), run).is_some() {
        bail!("run metadata contains a duplicate run id in {}", run_root.display());
      }
    }
  }
  Ok(runs)
}

fn parse_run(value: &Value, path: &Path, directory: PathBuf) -> anyhow::Result<RunMeta> {
  let required =
    |key| text(value, key).with_context(|| format!("{} has no string {key}", path.display()));
  let kind_name = value["kind"].as_str().unwrap_or("work");
  Ok(RunMeta {
    id: required("id")?,
    session_id: required("session_id")?,
    kind: RunKind::parse(kind_name)
      .with_context(|| format!("{} has unknown run kind {kind_name:?}", path.display()))?,
    input_count: value[INPUT_EVENT_IDS].as_array().map_or(0, Vec::len),
    started_at: timestamp_field(value, STARTED_AT_FIELD, path)?,
    ended_at: timestamp_field(value, ENDED_AT_FIELD, path)?,
    exit_code: value[EXIT_CODE_FIELD].as_i64().map(|code| code as i32),
    retry_of: text(value, RETRY_OF_RUN_ID_FIELD),
    review_of: text(value, REVIEW_OF_RUN_ID_FIELD),
    native_session_id: text(value, NATIVE_SESSION_ID_FIELD),
    directory,
  })
}

fn read_usage(
  home: &Path,
  window: &Window,
  runs: &BTreeMap<String, RunMeta>,
  sessions: &BTreeMap<String, SessionMeta>,
) -> anyhow::Result<Vec<UsageCall>> {
  let path = crate::default_ledger_path(home);
  let ledger = UsageLedger::open_read_only(&path)?;
  let conn = ledger.connection();
  let agg_ready = conn
    .query_row("SELECT value FROM ledger_meta WHERE key = 'agg_backfilled'", [], |row| {
      row.get::<_, String>(0)
    })
    .optional()?;
  if agg_ready.as_deref() != Some("1") {
    bail!("usage ledger aggregates are not ready; capture usage before scanning");
  }
  // The outer CROSS JOIN side names each group, so each group reads its own range of `usage_group_cover`.
  let mut statement = conn.prepare(&format!(
    "SELECT u.record_id, u.model, u.ts, u.origin, u.in_unsplit, \
     u.in_fresh, u.cache_read, u.cache_write, u.cache_write_1h, u.output \
     FROM (SELECT DISTINCT kind, source, model, account FROM usage_agg WHERE day >= ?1 AND day <= ?2) g \
     CROSS JOIN usage u ON u.kind = g.kind AND u.source = g.source AND u.model = g.model AND u.account = g.account \
     WHERE u.ts >= ?3 AND u.ts < ?4 AND {}",
    crate::sql::COUNTED_ROW
  ))?;
  let mut rows = statement.query(params![
    Week::utc_day(window.lookback_start),
    Week::utc_day(window.end),
    Week::utc_text(window.lookback_start),
    Week::utc_text(window.end)
  ])?;
  let attributor = Attributor::new(runs, sessions);
  let mut calls = Vec::new();
  while let Some(row) = rows.next()? {
    let record_id: String = row.get(0)?;
    let model: String = row.get(1)?;
    let stamp: String = row.get(2)?;
    let timestamp: Timestamp =
      stamp.parse().with_context(|| format!("parsing usage timestamp {stamp:?}"))?;
    let counts = TokenCounts {
      input: row.get(5)?,
      cache_read: row.get(6)?,
      cache_write: row.get(7)?,
      cache_write_1h: row.get::<_, Option<f64>>(8)?.unwrap_or(0.0),
      output: row.get(9)?,
    };
    let in_unsplit = row.get(4)?;
    let (parts, priced) = price_parts(&model, counts, in_unsplit, record_id::is_whole(&record_id))
      .with_context(|| format!("pricing usage record {record_id}"))?;
    let attribution = attributor.attribute(&record_id, &row.get::<_, String>(3)?, timestamp);
    calls.push(UsageCall {
      call_id: call_id_of(&record_id),
      record_id,
      model,
      timestamp,
      day: crate::calendar::day_of_ts(&stamp)?,
      counts,
      in_unsplit,
      parts,
      priced,
      run_id: attribution.run_id,
      session_id: attribution.session_id,
      role: attribution.role,
    });
  }
  calls.sort_by(|left, right| {
    left.timestamp.cmp(&right.timestamp).then(left.record_id.cmp(&right.record_id))
  });
  Ok(calls)
}

fn text(value: &Value, key: &str) -> Option<String> {
  value[key].as_str().map(str::to_string)
}

fn timestamp_field(value: &Value, key: &str, path: &Path) -> anyhow::Result<Option<Timestamp>> {
  value[key]
    .as_str()
    .map(|text| text.parse().with_context(|| format!("parsing {key} in {}", path.display())))
    .transpose()
}

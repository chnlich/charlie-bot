use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, anyhow, bail};
use charliebot_core::list_price::TokenCounts;
use charliebot_core::run_kind::RunKind;
use charliebot_store::layout::{DATA_DIR_NAME, RUNS_DIR_NAME};
use charliebot_store::metadata::{
  SCHEDULE_CRON, SCHEDULED_TASK, TASK_PARENT_ID_FIELD, TASK_TYPE_FIELD, read_metadata_value,
};
use charliebot_store::run_records::{
  NATIVE_SESSION_ID_FIELD, RETRY_OF_RUN_ID_FIELD, REVIEW_OF_RUN_ID_FIELD, RUN_METADATA_NAME,
  read_run_metadata,
};
use jiff::Timestamp;
use rusqlite::{OptionalExtension, params};
use serde_json::Value;

use super::types::{ExtractedData, RunMeta, SessionMeta, UsageCall, Window, price_parts};

pub(crate) fn extract(home: &Path, window: &Window) -> anyhow::Result<ExtractedData> {
  let sessions = read_sessions(home)?;
  let runs = read_runs(home, window, &sessions)?;
  let calls = read_usage(home, window, &runs, &sessions)?;
  Ok(ExtractedData { calls, runs, sessions })
}

fn read_sessions(home: &Path) -> anyhow::Result<BTreeMap<String, SessionMeta>> {
  let root = charliebot_core::config::sessions_dir_in(home);
  let mut sessions = BTreeMap::new();
  for entry in
    fs::read_dir(&root).with_context(|| format!("listing sessions in {}", root.display()))?
  {
    let entry = entry.with_context(|| format!("reading an entry in {}", root.display()))?;
    if !entry.file_type()?.is_dir() {
      continue;
    }
    let directory = entry.path();
    let metadata_path = directory.join(charliebot_core::metadata_slot::METADATA_FILE_NAME);
    if !metadata_path.is_file() {
      continue;
    }
    let value = read_metadata_value(&metadata_path)
      .with_context(|| format!("reading {}", metadata_path.display()))?;
    let folder_id = entry
      .file_name()
      .into_string()
      .map_err(|_| anyhow!("session directory name is not UTF-8"))?;
    let id = string_field(&value, "id").unwrap_or(folder_id.as_str()).to_string();
    let profile = string_field(&value, "profile").unwrap_or("").to_string();
    let task_type =
      value.get("task").and_then(|task| string_field(task, TASK_TYPE_FIELD)).map(str::to_string);
    let scheduled = value.get(SCHEDULED_TASK).and_then(Value::as_str).is_some()
      || value.get(SCHEDULE_CRON).and_then(Value::as_str).is_some();
    let parent_id = string_field(&value, TASK_PARENT_ID_FIELD).map(str::to_string);
    sessions.insert(id.clone(), SessionMeta { id, parent_id, profile, task_type, scheduled });
  }
  Ok(sessions)
}

fn read_runs(
  home: &Path,
  window: &Window,
  sessions: &BTreeMap<String, SessionMeta>,
) -> anyhow::Result<BTreeMap<String, RunMeta>> {
  let root = charliebot_core::config::sessions_dir_in(home);
  let cutoff = system_time(window.lookback_start)?;
  let dir_cutoff = cutoff.checked_sub(Duration::from_secs(24 * 3_600)).unwrap_or(cutoff);
  let mut runs = BTreeMap::new();
  for session in sessions.values() {
    let run_root = root.join(&session.id).join(DATA_DIR_NAME).join(RUNS_DIR_NAME);
    let Some(run_root_modified) = modified_at(&run_root)? else { continue };
    if run_root_modified < dir_cutoff {
      continue;
    }
    for entry in
      fs::read_dir(&run_root).with_context(|| format!("listing {}", run_root.display()))?
    {
      let entry = entry.with_context(|| format!("reading an entry in {}", run_root.display()))?;
      if !entry.file_type()?.is_dir() {
        continue;
      }
      let directory = entry.path();
      let metadata_path = directory.join(RUN_METADATA_NAME);
      let Some(modified) = modified_at(&metadata_path)? else { continue };
      if modified < cutoff {
        continue;
      }
      let value = read_run_metadata(&metadata_path)
        .with_context(|| format!("reading {}", metadata_path.display()))?;
      let run = parse_run(&value, &metadata_path, directory)?;
      if !overlaps_window(&run, window) {
        continue;
      }
      if runs.insert(run.id.clone(), run).is_some() {
        bail!("run metadata contains a duplicate run id in {}", run_root.display());
      }
    }
  }
  Ok(runs)
}

fn parse_run(value: &Value, path: &Path, directory: PathBuf) -> anyhow::Result<RunMeta> {
  let id = required_string(value, "id", path)?;
  let session_id = required_string(value, "session_id", path)?;
  let kind_name = string_field(value, "kind").unwrap_or("work");
  let kind = RunKind::parse(kind_name)
    .ok_or_else(|| anyhow!("{} has unknown run kind {kind_name:?}", path.display()))?;
  Ok(RunMeta {
    id,
    session_id,
    kind,
    started_at: timestamp_field(value, "started_at", path)?,
    ended_at: timestamp_field(value, "ended_at", path)?,
    exit_code: value.get("exit_code").and_then(Value::as_i64).map(|code| code as i32),
    retry_of: string_field(value, RETRY_OF_RUN_ID_FIELD).map(str::to_string),
    review_of: string_field(value, REVIEW_OF_RUN_ID_FIELD).map(str::to_string),
    native_session_id: string_field(value, NATIVE_SESSION_ID_FIELD).map(str::to_string),
    directory,
  })
}

fn overlaps_window(run: &RunMeta, window: &Window) -> bool {
  let Some(started_at) = run.started_at.or(run.ended_at) else { return false };
  let ended_at = run.ended_at.unwrap_or(window.end);
  started_at < window.end && ended_at >= window.lookback_start
}

fn read_usage(
  home: &Path,
  window: &Window,
  runs: &BTreeMap<String, RunMeta>,
  sessions: &BTreeMap<String, SessionMeta>,
) -> anyhow::Result<Vec<UsageCall>> {
  let path = crate::default_ledger_path(home);
  let ledger = crate::UsageLedger::open_read_only(&path)?;
  let conn = ledger.connection();
  let agg_ready = conn
    .query_row("SELECT value FROM ledger_meta WHERE key = 'agg_backfilled'", [], |row| {
      row.get::<_, String>(0)
    })
    .optional()?;
  if agg_ready.as_deref() != Some("1") {
    bail!("usage ledger aggregates are not ready; capture usage before scanning");
  }
  let first_utc_day = crate::pacific::Week::utc_day(window.lookback_start);
  let last_utc_day = crate::pacific::Week::utc_day(window.end);
  let mut groups_statement = conn.prepare(
    "SELECT DISTINCT source, model, account, kind FROM usage_agg WHERE day >= ?1 AND day <= ?2 ORDER BY kind, source, model, account",
  )?;
  let groups = groups_statement
    .query_map(params![first_utc_day, last_utc_day], |row| {
      Ok((
        row.get::<_, String>(0)?,
        row.get::<_, String>(1)?,
        row.get::<_, String>(2)?,
        row.get::<_, String>(3)?,
      ))
    })?
    .collect::<rusqlite::Result<Vec<_>>>()?;
  drop(groups_statement);
  let query = format!(
    "SELECT u.record_id, u.ts, u.in_fresh, u.cache_write, u.cache_write_1h, u.cache_read, u.in_unsplit, u.output, u.origin \
     FROM usage u WHERE u.kind = ?1 AND u.source = ?2 AND u.model = ?3 AND u.account = ?4 \
     AND u.ts >= ?5 AND u.ts < ?6 AND {} ORDER BY u.ts, u.record_id",
    crate::sql::COUNTED_ROW
  );
  let mut calls = Vec::new();
  for (source, model, account, kind) in groups {
    let mut statement = conn.prepare(&query)?;
    let rows = statement.query_map(
      params![kind, source, model, account, window.lookback_utc(), window.end_utc()],
      |row| {
        Ok((
          row.get::<_, String>(0)?,
          row.get::<_, String>(1)?,
          row.get::<_, f64>(2)?,
          row.get::<_, f64>(3)?,
          row.get::<_, Option<f64>>(4)?,
          row.get::<_, f64>(5)?,
          row.get::<_, f64>(6)?,
          row.get::<_, f64>(7)?,
          row.get::<_, String>(8)?,
        ))
      },
    )?;
    for row in rows {
      let (
        record_id,
        stamp,
        fresh,
        cache_write,
        cache_write_1h,
        cache_read,
        in_unsplit,
        output,
        origin,
      ) = row?;
      let timestamp: Timestamp =
        stamp.parse().with_context(|| format!("parsing usage timestamp {stamp:?}"))?;
      let (parts, priced) = price_parts(
        &model,
        TokenCounts {
          input: fresh,
          cache_read,
          cache_write,
          cache_write_1h: cache_write_1h.unwrap_or(0.0),
          output,
        },
        in_unsplit,
        record_id.starts_with("run:") || record_id.starts_with("thread:"),
      )
      .with_context(|| format!("pricing usage record {record_id}"))?;
      let (origin_session, origin_run) = ids_from_origin(&origin);
      let run_id = record_id
        .strip_prefix("run:")
        .map(|suffix| suffix.split('/').next().unwrap_or(suffix).to_string())
        .or(origin_run)
        .filter(|id| runs.contains_key(id));
      let session_id = run_id
        .as_ref()
        .and_then(|id| runs.get(id).map(|run| run.session_id.clone()))
        .or(origin_session)
        .filter(|id| sessions.contains_key(id));
      let call_id =
        record_id.strip_prefix("call:").map(|id| id.split('/').next().unwrap_or(id).to_string());
      calls.push(UsageCall {
        record_id,
        call_id,
        model: model.clone(),
        timestamp,
        day: crate::pacific::day_of_ts(&stamp)?,
        counts: TokenCounts {
          input: fresh,
          cache_read,
          cache_write,
          cache_write_1h: cache_write_1h.unwrap_or(0.0),
          output,
        },
        in_unsplit,
        parts,
        priced,
        run_id,
        session_id,
        role: String::new(),
      });
    }
  }
  ledger.close()?;
  calls.sort_by(|left, right| {
    left.timestamp.cmp(&right.timestamp).then(left.record_id.cmp(&right.record_id))
  });
  Ok(calls)
}

fn ids_from_origin(origin: &str) -> (Option<String>, Option<String>) {
  let components = Path::new(origin)
    .components()
    .filter_map(|component| component.as_os_str().to_str())
    .collect::<Vec<_>>();
  let Some(index) = components.iter().position(|part| *part == "sessions") else {
    return (None, None);
  };
  let Some(session) = components.get(index + 1) else { return (None, None) };
  let run = (index + 4 < components.len()
    && components[index + 2] == DATA_DIR_NAME
    && components[index + 3] == RUNS_DIR_NAME)
    .then(|| components[index + 4].to_string());
  (Some((*session).to_string()), run)
}

fn string_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
  value.get(key).and_then(Value::as_str)
}

fn required_string(value: &Value, key: &str, path: &Path) -> anyhow::Result<String> {
  string_field(value, key)
    .map(str::to_string)
    .ok_or_else(|| anyhow!("{} has no string {key}", path.display()))
}

fn timestamp_field(value: &Value, key: &str, path: &Path) -> anyhow::Result<Option<Timestamp>> {
  value
    .get(key)
    .and_then(Value::as_str)
    .map(|text| text.parse().with_context(|| format!("parsing {key} in {}", path.display())))
    .transpose()
}

fn modified_at(path: &Path) -> anyhow::Result<Option<SystemTime>> {
  match fs::metadata(path) {
    Ok(metadata) => {
      Ok(Some(metadata.modified().with_context(|| format!("reading mtime of {}", path.display()))?))
    }
    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
    Err(error) => Err(error).with_context(|| format!("stating {}", path.display())),
  }
}

fn system_time(timestamp: Timestamp) -> anyhow::Result<SystemTime> {
  let seconds =
    u64::try_from(timestamp.as_second()).context("scan window predates the Unix epoch")?;
  UNIX_EPOCH
    .checked_add(Duration::from_secs(seconds))
    .ok_or_else(|| anyhow!("scan window timestamp is out of range"))
}

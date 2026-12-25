//! The per-call split of Claude Code runs whose transcript the ledger does not hold. A run that splits is written as
//! one `call:` row per assistant message, in place of its `run:` row. Each replaced `run:` row and its sessions are
//! backed up in `run_row_backup` in the same transaction, so `restore-runs` puts them back. Kept runs stay whole: a run
//! named with `--keep-whole`, which the ledger marks, and a run with no assistant usage.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, anyhow, bail};
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::model_id;
use charliebot_services::RuntimeHooks;
use charliebot_services::usage::CLAUDE_CODE_SOURCE;
use charliebot_store::run_records::{ENDED_AT_FIELD, STARTED_AT_FIELD};
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use serde_json::{Map, Value, json};

use crate::count::Count;
use crate::ledger::{StoredRecord, UsageLedger, clock_stamp};
use crate::ndjson;
use crate::record_id::{CALL_PREFIX, RUN_PREFIX};
use crate::run_calls::{self, RunFacts, RunTotals};
use crate::run_fields::{
  backend_source, result_objects, run_id, run_markers, run_metadata, run_session_ids, session_text,
  sorted_ids, text_value, thread_row_model, usage_counts, usage_object,
};
use crate::run_parts;
use crate::sql::{self, KEEP_WHOLE_PREFIX};

/// The ledger key that marks a run kept whole.
fn keep_key(run_id: &str) -> String {
  format!("{KEEP_WHOLE_PREFIX}{run_id}")
}

/// The runs a split keeps whole: those named by the caller, and those the ledger marks.
pub(crate) struct KeepWhole<'a> {
  pub ledger: &'a UsageLedger,
  pub named: &'a [String],
}

impl KeepWhole<'_> {
  fn keeps(&self, run_id: &str) -> anyhow::Result<bool> {
    if self.named.iter().any(|named| named == run_id) {
      return Ok(true);
    }
    let marked = self
      .ledger
      .connection()
      .query_row("SELECT 1 FROM ledger_meta WHERE key = ?", [keep_key(run_id)], |_| Ok(()))
      .optional()?;
    Ok(marked.is_some())
  }
}

/// Marks each run kept whole. A marked run stays whole through every later capture and rebuild.
pub fn mark_keep_whole(ledger: &UsageLedger, run_ids: &[String]) -> anyhow::Result<()> {
  mark_keep_whole_at(ledger.connection(), run_ids, &clock_stamp())
}

fn mark_keep_whole_at(conn: &Connection, run_ids: &[String], stamp: &str) -> anyhow::Result<()> {
  for run_id in run_ids {
    conn.execute(sql::LEDGER_META_UPSERT_SQL, params![keep_key(run_id), stamp])?;
  }
  Ok(())
}

/// What a run's log turns its row into.
pub(crate) enum RunSplit {
  /// One record per API call.
  Calls(Vec<StoredRecord>),
  /// Named by `--keep-whole` or marked in the ledger: the row stays whole and the report lists it.
  KeptWhole,
  /// The log holds no API call: the row stays whole at 0 USD, and the report lists it.
  NoCalls,
  /// The row is not a split candidate: another source, a run whose sessions a native transcript holds (the page
  /// does not count it), or a result with counts that are not integers.
  Other,
}

/// Whether a run of this model splits per call: the page prices Claude models per call, and no other model's log is
/// split here, so its row stays whole.
pub(crate) fn splits_per_call(model: &str) -> bool {
  model_id::is_claude(model)
}

/// The per-call records of one run whose source is Claude Code, as a `RunSplit`. A split that does not add up fails,
/// naming the run.
pub(crate) fn claude_run_records(
  keep: &KeepWhole,
  path: &Path,
  objects: &[Value],
  metadata: &Map<String, Value>,
  backend: &str,
  config: &CharlieBotConfig,
  registry: &RuntimeHooks,
) -> anyhow::Result<RunSplit> {
  let Some(source) = backend_source(backend, config, registry)? else {
    return Ok(RunSplit::Other);
  };
  if source.name != CLAUDE_CODE_SOURCE {
    return Ok(RunSplit::Other);
  }
  // The split covers the Claude models the page prices per call. A run of another model that a Claude Code backend
  // routes (DeepSeek, GLM, Gemini) keeps its row whole: its log's per-call counts do not add up to its result (checked
  // for Gemini 4), and the page prices its row without a per-call split. Gemini 4's cache-write rule from 2027-01-12
  // applies to its native call rows at capture, not to these whole rows.
  if !splits_per_call(&thread_row_model(metadata, config, registry, backend)?) {
    return Ok(RunSplit::Other);
  }
  let id = run_id(path)?;
  if keep.keeps(id)? {
    return Ok(RunSplit::KeptWhole);
  }
  let results = result_objects(objects)?;
  let totals = if results.is_empty() {
    if session_text(metadata, ENDED_AT_FIELD).is_none() {
      return Ok(RunSplit::Other);
    }
    None
  } else {
    let (input, cache_write, cache_read, output) = summed_result_counts(&results)?;
    let Some(totals) = whole_totals(input, cache_write, cache_read, output) else {
      return Ok(RunSplit::Other);
    };
    Some(totals)
  };
  let sessions = sorted_ids(&run_session_ids(objects, metadata)?);
  if sessions.is_empty() || any_native_session(keep.ledger, &sessions)? {
    return Ok(RunSplit::Other);
  }
  let facts = RunFacts {
    run_id: id,
    account: backend,
    started_at: text_value(metadata, STARTED_AT_FIELD)?,
    sessions,
  };
  Ok(match run_calls::split_calls(&facts, objects, totals.as_ref())? {
    Some(records) => RunSplit::Calls(records),
    None => RunSplit::NoCalls,
  })
}

/// The counts of a run's result lines, summed. Claude Code writes one result per turn, and each holds only that turn's
/// counts: a multi-turn run's totals are the sum, not the last result.
fn summed_result_counts(
  results: &[&Map<String, Value>],
) -> anyhow::Result<(Count, Count, Count, Count)> {
  let zero = Count::Int(0);
  let mut sums = (zero, zero, zero, zero);
  for result in results {
    let (input, cache_write, cache_read, output) =
      usage_counts(usage_object(result.get("usage"))?)?;
    sums = (
      sums.0.add(input, "run input counts")?,
      sums.1.add(cache_write, "run cache write counts")?,
      sums.2.add(cache_read, "run cache read counts")?,
      sums.3.add(output, "run output counts")?,
    );
  }
  Ok(sums)
}

/// The run's counts as integers. A count that is not an integer returns `None`: such a run stays whole, in the shape
/// the capture records it.
fn whole_totals(
  input: Count,
  cache_write: Count,
  cache_read: Count,
  output: Count,
) -> Option<RunTotals> {
  match (input, cache_write, cache_read, output) {
    (Count::Int(input), Count::Int(cache_write), Count::Int(cache_read), Count::Int(output)) => {
      Some(RunTotals { input, cache_write, cache_read, output })
    }
    _ => None,
  }
}

fn any_native_session(ledger: &UsageLedger, sessions: &[String]) -> anyhow::Result<bool> {
  for session in sessions {
    let native = ledger
      .connection()
      .query_row("SELECT 1 FROM native_sessions WHERE session = ?", [session], |_| Ok(()))
      .optional()?;
    if native.is_some() {
      return Ok(true);
    }
  }
  Ok(false)
}

/// The per-call records of a Claude Code run, read whole with its rotated parts. A run that splits gives one record per
/// call; `None` gives the caller the run's own row. A run with a `keep_whole` mark in the ledger stays one row.
pub(crate) fn claude_call_records(
  ledger: &UsageLedger,
  path: &Path,
  objects: &[Value],
  metadata: &Map<String, Value>,
  backend: &str,
  config: &CharlieBotConfig,
  registry: &RuntimeHooks,
) -> anyhow::Result<Option<Vec<StoredRecord>>> {
  let keep = KeepWhole { ledger, named: &[] };
  let whole = run_parts::whole_run(path, objects, &run_markers())?;
  Ok(match claude_run_records(&keep, path, &whole, metadata, backend, config, registry)? {
    RunSplit::Calls(records) => Some(records),
    RunSplit::KeptWhole | RunSplit::NoCalls | RunSplit::Other => None,
  })
}

/// Writes one run file's records. A whole `run:` row that the records replace is retired in the same savepoint as
/// their writes, so its backup and its replacement commit or roll back together.
pub(crate) fn record_run_file(
  ledger: &mut UsageLedger,
  host: &str,
  path: &Path,
  path_text: &str,
  sig: &str,
  records: &[StoredRecord],
  captured_at: &str,
) -> anyhow::Result<usize> {
  ledger.connection().execute_batch("SAVEPOINT retire_run")?;
  let result = (|| -> anyhow::Result<usize> {
    if !records.is_empty() {
      retire_whole_run(ledger.connection(), run_id(path)?, captured_at)?;
    }
    ledger.record_stored_file(host, path_text, sig, records, captured_at)
  })();
  match result {
    Ok(written) => {
      ledger.connection().execute_batch("RELEASE retire_run")?;
      Ok(written)
    }
    Err(error) => {
      ledger.connection().execute_batch("ROLLBACK TO retire_run")?;
      ledger.connection().execute_batch("RELEASE retire_run")?;
      Err(error)
    }
  }
}

/// Replaces a whole `run:` row with the rows it held: its usage row goes first, so the aggregate trigger subtracts it
/// while its sessions still name it, then its sessions. The row and its sessions are backed up first. Returns whether
/// a row was replaced. The caller holds the transaction.
pub(crate) fn retire_whole_run(
  conn: &Connection,
  run_id: &str,
  backed_up_at: &str,
) -> anyhow::Result<bool> {
  let record_id = format!("{RUN_PREFIX}{run_id}");
  let Some(usage) = usage_row_json(conn, &record_id)? else {
    return Ok(false);
  };
  let mut statement =
    conn.prepare("SELECT session FROM fallback_sessions WHERE record_id = ? ORDER BY session")?;
  let sessions = statement
    .query_map([&record_id], |row| row.get::<_, String>(0))?
    .collect::<rusqlite::Result<Vec<_>>>()?;
  conn.execute(
    "INSERT OR IGNORE INTO run_row_backup (run_id, backed_up_at, usage_json, fallback_json) VALUES (?, ?, ?, ?)",
    params![run_id, backed_up_at, Value::Object(usage).to_string(), json!(sessions).to_string()],
  )?;
  conn.execute("DELETE FROM usage WHERE record_id = ?", [&record_id])?;
  conn.execute("DELETE FROM fallback_sessions WHERE record_id = ?", [&record_id])?;
  Ok(true)
}

/// One row of the usage table as a JSON object keyed by column name, or `None` when the record id names no row.
fn usage_row_json(
  conn: &Connection,
  record_id: &str,
) -> anyhow::Result<Option<Map<String, Value>>> {
  let mut statement = conn.prepare("SELECT * FROM usage WHERE record_id = ?")?;
  let names: Vec<String> = statement.column_names().iter().map(|name| name.to_string()).collect();
  let mut rows = statement.query([record_id])?;
  let Some(row) = rows.next()? else {
    return Ok(None);
  };
  let mut object = Map::new();
  for (index, name) in names.into_iter().enumerate() {
    let value = match row.get::<_, SqlValue>(index)? {
      SqlValue::Null => Value::Null,
      SqlValue::Integer(number) => json!(number),
      SqlValue::Real(number) => json!(number),
      SqlValue::Text(text) => json!(text),
      SqlValue::Blob(_) => bail!("usage column {name} holds a blob, which no run row does"),
    };
    object.insert(name, value);
  }
  Ok(Some(object))
}

/// What a rebuild did: the runs it split, the runs it kept whole in each of the two kinds, and the backups the ledger
/// holds. A run kept whole by `--keep-whole` (named now or marked earlier) is listed in `kept_whole`; a run with no
/// API call, at 0 USD, in `zero_calls`.
#[derive(Debug, Default)]
pub struct SplitReport {
  pub split: Vec<String>,
  pub kept_whole: Vec<String>,
  pub zero_calls: Vec<String>,
  pub backups: i64,
}

/// Rebuilds the per-call rows of every Claude Code run the ledger counts whole. Every run is read and checked before
/// the ledger is written: a run that does not add up fails the whole rebuild, which names each such run. The caller
/// holds the transaction the writes join.
pub fn split_claude_runs(
  ledger: &UsageLedger,
  host: &str,
  config: &CharlieBotConfig,
  registry: &RuntimeHooks,
  named: &[String],
) -> anyhow::Result<SplitReport> {
  let candidates = {
    let mut statement = ledger.connection().prepare(&format!(
      "SELECT record_id, origin, account FROM usage WHERE host = ?1 AND kind = 'fallback' \
       AND record_id LIKE '{RUN_PREFIX}%' ORDER BY record_id",
    ))?;
    statement
      .query_map([host], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))
      })?
      .collect::<rusqlite::Result<Vec<_>>>()?
  };
  let keep = KeepWhole { ledger, named };
  let mut replacements = Vec::new();
  let mut kept_whole = Vec::new();
  let mut zero_calls = Vec::new();
  let mut errors = Vec::new();
  for (record_id, origin, account) in candidates {
    let run = record_id.trim_start_matches(RUN_PREFIX).to_string();
    let source = backend_source(&account, config, registry)?;
    if source.map(|source| source.name) != Some(CLAUDE_CODE_SOURCE) {
      continue;
    }
    match read_run(&keep, &origin, &account, config, registry) {
      Ok(RunSplit::Calls(records)) => replacements.push((run, origin, records)),
      Ok(RunSplit::KeptWhole) => kept_whole.push(run),
      Ok(RunSplit::NoCalls) => zero_calls.push(run),
      Ok(RunSplit::Other) => {}
      Err(error) => errors.push(format!("{error:#}")),
    }
  }
  if !errors.is_empty() {
    bail!("{} run(s) do not split:\n{}", errors.len(), errors.join("\n"));
  }
  let stamp = clock_stamp();
  let conn = ledger.connection();
  mark_keep_whole_at(conn, named, &stamp)?;
  for (run, origin, records) in &replacements {
    retire_whole_run(conn, run, &stamp)?;
    ledger.write_records(host, origin, records, &stamp)?;
  }
  Ok(SplitReport {
    split: replacements.into_iter().map(|(run, _, _)| run).collect(),
    kept_whole,
    zero_calls,
    backups: conn.query_row("SELECT COUNT(*) FROM run_row_backup", [], |row| row.get(0))?,
  })
}

fn read_run(
  keep: &KeepWhole,
  origin: &str,
  account: &str,
  config: &CharlieBotConfig,
  registry: &RuntimeHooks,
) -> anyhow::Result<RunSplit> {
  let path = PathBuf::from(origin);
  let live = ndjson::parse_marker_lines(&path, &run_markers())
    .with_context(|| format!("reading {origin}"))?;
  let objects = run_parts::whole_run(&path, &live, &run_markers())?.into_owned();
  let metadata = run_metadata(&path)?;
  claude_run_records(keep, &path, &objects, &metadata, account, config, registry)
}

/// Puts back every run row the backup holds: the replacement rows and their sessions go, the `run:` row and its
/// sessions return from the backup, and the backup row goes. The restore runs in one transaction. With no backup it
/// changes nothing. Returns the number of runs restored.
pub fn restore_runs(ledger: &UsageLedger) -> anyhow::Result<usize> {
  let conn = ledger.connection();
  let backups = {
    let mut statement = conn
      .prepare("SELECT run_id, usage_json, fallback_json FROM run_row_backup ORDER BY run_id")?;
    statement
      .query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))
      })?
      .collect::<rusqlite::Result<Vec<_>>>()?
  };
  conn.execute_batch("BEGIN IMMEDIATE")?;
  let restored = (|| -> anyhow::Result<()> {
    for (run, usage_json, fallback_json) in &backups {
      let prefix = format!("{CALL_PREFIX}{run}/");
      let whole = format!("{RUN_PREFIX}{run}");
      conn.execute("DELETE FROM usage WHERE record_id = ?", [&whole])?;
      conn.execute("DELETE FROM fallback_sessions WHERE record_id = ?", [&whole])?;
      let calls = {
        let mut statement = conn
          .prepare("SELECT record_id FROM usage WHERE substr(record_id, 1, length(?1)) = ?1")?;
        statement
          .query_map([&prefix], |row| row.get::<_, String>(0))?
          .collect::<rusqlite::Result<Vec<_>>>()?
      };
      for call in &calls {
        conn.execute("DELETE FROM usage WHERE record_id = ?", [call])?;
        conn.execute("DELETE FROM fallback_sessions WHERE record_id = ?", [call])?;
      }
      let usage: Map<String, Value> = serde_json::from_str(usage_json)
        .with_context(|| format!("backup of run {run} is not a row"))?;
      insert_usage_row(conn, &usage)?;
      let sessions: Vec<String> = serde_json::from_str(fallback_json)
        .with_context(|| format!("backup of run {run} has no session list"))?;
      for session in &sessions {
        conn.execute(
          "INSERT OR IGNORE INTO fallback_sessions (record_id, session) VALUES (?, ?)",
          params![whole, session],
        )?;
      }
      conn.execute("DELETE FROM run_row_backup WHERE run_id = ?", [run])?;
    }
    Ok(())
  })();
  if let Err(error) = restored {
    conn.execute_batch("ROLLBACK")?;
    return Err(error);
  }
  conn.execute_batch("COMMIT")?;
  Ok(backups.len())
}

/// Inserts one usage row from its JSON object. The columns are the table's own names, from a row this module wrote.
fn insert_usage_row(conn: &Connection, row: &Map<String, Value>) -> anyhow::Result<()> {
  let columns: Vec<&str> = row.keys().map(String::as_str).collect();
  let placeholders = vec!["?"; columns.len()].join(", ");
  let values: Vec<SqlValue> = row.values().map(json_to_sql).collect::<anyhow::Result<_>>()?;
  conn
    .execute(
      &format!("INSERT INTO usage ({}) VALUES ({placeholders})", columns.join(", ")),
      params_from_iter(values),
    )
    .map_err(|error| anyhow!("restoring a usage row: {error}"))?;
  Ok(())
}

fn json_to_sql(value: &Value) -> anyhow::Result<SqlValue> {
  Ok(match value {
    Value::Null => SqlValue::Null,
    Value::Number(number) => match number.as_i64() {
      Some(integer) => SqlValue::Integer(integer),
      None => SqlValue::Real(
        number.as_f64().ok_or_else(|| anyhow!("usage number {number} is not a real"))?,
      ),
    },
    Value::String(text) => SqlValue::Text(text.clone()),
    other => bail!("usage backup holds a {other} value, which no usage column does"),
  })
}

/// What a backfill filled and what it still could not.
#[derive(Default)]
pub struct BackfillReport {
  pub updated: usize,
  pub missing_transcripts: usize,
  pub marked_unknown: usize,
  pub unknown_by_model: Vec<(String, i64)>,
}

/// Fills `cache_write_1h` of the Claude Code transcript rows whose 1-hour split is unknown. Each transcript is read by
/// the Claude Code usage source, the same reader that captures it, so the split matches the capture's. A transcript
/// that is gone leaves its rows unknown, and the report counts them by model. A row already stored as 0 whose transcript
/// is gone is marked unknown as well: see `mark_gone_transcript_splits`.
pub fn backfill_cache_write_1h(
  ledger: &UsageLedger,
  registry: &RuntimeHooks,
) -> anyhow::Result<BackfillReport> {
  let conn = ledger.connection();
  let targets = {
    let mut statement = conn.prepare(
      "SELECT record_id, origin, account FROM usage WHERE kind = 'native' AND source = ?1 AND cache_write > 0 \
       AND cache_write_1h IS NULL ORDER BY origin, record_id",
    )?;
    statement
      .query_map([CLAUDE_CODE_SOURCE], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))
      })?
      .collect::<rusqlite::Result<Vec<_>>>()?
  };
  let source = registry
    .usage_sources()
    .find(|source| source.name == CLAUDE_CODE_SOURCE)
    .ok_or_else(|| anyhow!("no {CLAUDE_CODE_SOURCE} usage source is registered"))?;
  let implementation = source
    .implementation
    .as_ref()
    .ok_or_else(|| anyhow!("the {CLAUDE_CODE_SOURCE} usage source reads no logs"))?;
  let mut by_transcript: BTreeMap<(String, String), HashSet<String>> = BTreeMap::new();
  for (record_id, origin, account) in targets {
    by_transcript.entry((origin, account)).or_default().insert(record_id);
  }
  let mut updated = 0;
  let mut missing_transcripts = 0;
  let mut marked_unknown = 0;
  conn.execute_batch("BEGIN IMMEDIATE")?;
  let filled = (|| -> anyhow::Result<()> {
    for ((origin, account), ids) in &by_transcript {
      let path = Path::new(origin);
      if !path.exists() {
        missing_transcripts += 1;
        continue;
      }
      let (_, records) = implementation
        .read(path, account, None)
        .with_context(|| format!("reading the transcript {origin} for its 1-hour split"))?;
      for record in records {
        let Some(one_hour) = record.cache_write_1h else {
          continue;
        };
        if ids.contains(&record.record_id) {
          conn.execute(
            "UPDATE usage SET cache_write_1h = ? WHERE record_id = ?",
            params![one_hour, record.record_id],
          )?;
          updated += 1;
        }
      }
    }
    marked_unknown = mark_gone_transcript_splits(conn, |origin| Path::new(origin).exists())?;
    Ok(())
  })();
  if let Err(error) = filled {
    conn.execute_batch("ROLLBACK")?;
    return Err(error);
  }
  conn.execute_batch("COMMIT")?;
  let unknown_by_model = {
    let mut statement = conn.prepare(
      "SELECT model, COUNT(*) FROM usage WHERE kind = 'native' AND source = ?1 AND cache_write > 0 \
       AND cache_write_1h IS NULL GROUP BY model ORDER BY model",
    )?;
    statement
      .query_map([CLAUDE_CODE_SOURCE], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))?
      .collect::<rusqlite::Result<Vec<_>>>()?
  };
  Ok(BackfillReport { updated, missing_transcripts, marked_unknown, unknown_by_model })
}

/// Marks as unknown (NULL) each Claude Code cache write whose transcript is gone and whose stored 1-hour part is 0.
/// The migration that added the column stored 0 on every row it already held, so when no transcript remains, a 0 is
/// not a split any transcript gave. Rows whose transcript is present keep the split the backfill read from it. Returns
/// the number of rows marked.
fn mark_gone_transcript_splits(
  conn: &Connection,
  present: impl Fn(&str) -> bool,
) -> anyhow::Result<usize> {
  let origins = {
    let mut statement = conn.prepare(
      "SELECT DISTINCT origin FROM usage WHERE kind = 'native' AND source = ?1 AND cache_write > 0 \
       AND cache_write_1h = 0",
    )?;
    statement
      .query_map([CLAUDE_CODE_SOURCE], |row| row.get::<_, String>(0))?
      .collect::<rusqlite::Result<Vec<_>>>()?
  };
  // One update over the table: a statement per transcript would scan every row once per transcript.
  conn.execute_batch("CREATE TEMP TABLE gone_origins (origin TEXT PRIMARY KEY)")?;
  let mut insert = conn.prepare("INSERT INTO temp.gone_origins (origin) VALUES (?1)")?;
  for origin in origins.iter().filter(|origin| !present(origin.as_str())) {
    insert.execute(params![origin])?;
  }
  drop(insert);
  let marked = conn.execute(
    "UPDATE usage SET cache_write_1h = NULL WHERE kind = 'native' AND source = ?1 AND cache_write > 0 \
     AND cache_write_1h = 0 AND origin IN (SELECT origin FROM temp.gone_origins)",
    [CLAUDE_CODE_SOURCE],
  )?;
  conn.execute_batch("DROP TABLE temp.gone_origins")?;
  Ok(marked)
}

#[cfg(test)]
#[path = "run_split_tests.rs"]
mod tests;

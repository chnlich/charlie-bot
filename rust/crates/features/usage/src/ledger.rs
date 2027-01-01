use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use charliebot_services::usage::{
  RecordKind, SNAPSHOT_CACHE_READ_TOKENS, SNAPSHOT_CACHE_WRITE_TOKENS, UsageRecord,
};
use rusqlite::types::{Type, Value};
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, Params, Row, params};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::cache_write_1h_column;
use crate::calendar::{self, Week};
use crate::count::Count;
use crate::curves::{Builder, Curves};
use crate::list_usd::{self, WindowUsd};
use crate::record_id::{CALL_PREFIX, RUN_PREFIX};
use crate::sql;

const LOCK_WAIT_SECONDS: u64 = 30;

/// The full weeks before the week before last that the weekly trend reads. With last week, the week before it and this
/// week to date, the trend holds 8 calendar weeks.
const TREND_EARLIER_WEEKS: usize = 5;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LedgerAccount {
  pub unknown_runs: i64,
  pub name: String,
  pub calls: i64,
  pub in_fresh: Count,
  pub cache_write: Count,
  pub cache_read: Count,
  pub in_unsplit: Count,
  pub output: Count,
  pub total: Count,
}

/// What one render of the usage page reads, every part from one read transaction. It holds the all-time rows and the
/// native starts, the last calendar week and the week before it, this week up to the last capture, and the last capture.
#[derive(Clone)]
pub struct PageSnapshot {
  pub rows: Vec<LedgerRow>,
  pub native_starts: BTreeMap<String, String>,
  pub week: Week,
  pub week_rows: Vec<LedgerRow>,
  pub previous_week_rows: Vec<LedgerRow>,
  pub to_date: Week,
  pub to_date_rows: Vec<LedgerRow>,
  /// The output of each full week before `previous`'s, oldest first, for the weekly trend.
  pub earlier_outputs: Vec<Count>,
  /// The output of the span of `week` that matches `to_date`.
  pub same_span_output: Count,
  pub last_capture: Option<OffsetDateTime>,
  pub(crate) usd: WindowUsd,
  /// The curves up to the last capture; `None` with no capture of this host.
  pub(crate) curves: Option<Curves>,
  /// The counted rows the list-price pass read.
  pub(crate) rows_priced: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LedgerRow {
  pub source: String,
  pub model: String,
  pub in_fresh: Count,
  pub cache_write: Count,
  pub cache_read: Count,
  pub in_unsplit: Count,
  pub output: Count,
  pub calls: i64,
  pub total: Count,
  pub first: String,
  pub last: String,
  pub fallback_calls: i64,
  pub fallback_output: Count,
  pub accounts: Vec<LedgerAccount>,
}

/// One usage row as the ledger binds it. The counts and the timestamp keep the SQLite type that the capture binds for
/// them, which `UsageRecord`'s integer and text fields cannot hold.
#[derive(Clone, Debug)]
pub struct StoredRecord {
  pub calls: Option<i64>,
  pub record_id: String,
  pub kind: RecordKind,
  pub source: String,
  pub model: String,
  pub account: String,
  pub ts: Value,
  pub in_fresh: Count,
  pub cache_write: Count,
  /// The 1-hour part of `cache_write`; `None` when the split is unknown or the model has no 1-hour rate.
  pub cache_write_1h: Option<i64>,
  pub cache_read: Count,
  pub output: Count,
  pub in_unsplit: Count,
  pub sessions: Vec<String>,
}

impl From<&UsageRecord> for StoredRecord {
  fn from(record: &UsageRecord) -> Self {
    Self {
      calls: None,
      record_id: record.record_id.clone(),
      kind: record.kind,
      source: record.source.clone(),
      model: record.model.clone(),
      account: record.account.clone(),
      ts: Value::Text(record.ts.clone()),
      in_fresh: Count::Int(record.in_fresh),
      cache_write: Count::Int(record.cache_write),
      cache_write_1h: record.cache_write_1h,
      cache_read: Count::Int(record.cache_read),
      output: Count::Int(record.output),
      in_unsplit: Count::Int(record.in_unsplit),
      sessions: record.sessions.clone(),
    }
  }
}

#[derive(Default)]
struct Sum {
  calls: i64,
  in_fresh: Count,
  cache_write: Count,
  cache_read: Count,
  in_unsplit: Count,
  output: Count,
}

impl Sum {
  fn add(&mut self, row: &GroupRow) -> anyhow::Result<()> {
    self.calls += row.calls;
    self.in_fresh = self.in_fresh.add(row.in_fresh, "usage total")?;
    self.cache_write = self.cache_write.add(row.cache_write, "usage total")?;
    self.cache_read = self.cache_read.add(row.cache_read, "usage total")?;
    self.in_unsplit = self.in_unsplit.add(row.in_unsplit, "usage total")?;
    self.output = self.output.add(row.output, "usage total")?;
    Ok(())
  }

  fn total(&self) -> anyhow::Result<Count> {
    let total = self.in_fresh.add(self.cache_write, "usage total")?;
    let total = total.add(self.cache_read, "usage total")?;
    let total = total.add(self.in_unsplit, "usage total")?;
    total.add(self.output, "usage total")
  }
}

#[derive(Default)]
struct ModelSum {
  sums: Sum,
  fallback_calls: i64,
  fallback_output: Count,
  first: String,
  last: String,
  native_first: String,
  accounts: BTreeMap<String, Sum>,
}

struct GroupRow {
  source: String,
  model: String,
  account: String,
  kind: RecordKind,
  calls: i64,
  in_fresh: Count,
  cache_write: Count,
  cache_read: Count,
  in_unsplit: Count,
  output: Count,
  first: Option<String>,
  last: Option<String>,
}

/// The accumulators of every (source, model) the page reads.
type Accs = BTreeMap<(String, String), ModelSum>;

/// The identity of a group of counted rows: the (source, model, account, kind) the grouped reads key on.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct GroupKey(String, String, String, &'static str);

impl GroupKey {
  fn of(row: &GroupRow) -> Self {
    GroupKey(row.source.clone(), row.model.clone(), row.account.clone(), kind_value(row.kind))
  }
}

impl GroupRow {
  /// A row of `group`'s identity with no rows counted.
  fn zero_of(group: &GroupRow) -> Self {
    GroupRow {
      source: group.source.clone(),
      model: group.model.clone(),
      account: group.account.clone(),
      kind: group.kind,
      calls: 0,
      in_fresh: Count::Int(0),
      cache_write: Count::Int(0),
      cache_read: Count::Int(0),
      in_unsplit: Count::Int(0),
      output: Count::Int(0),
      first: None,
      last: None,
    }
  }

  fn add(&mut self, other: &GroupRow) -> anyhow::Result<()> {
    self.calls += other.calls;
    self.in_fresh = self.in_fresh.add(other.in_fresh, "week total")?;
    self.cache_write = self.cache_write.add(other.cache_write, "week total")?;
    self.cache_read = self.cache_read.add(other.cache_read, "week total")?;
    self.in_unsplit = self.in_unsplit.add(other.in_unsplit, "week total")?;
    self.output = self.output.add(other.output, "week total")?;
    Ok(())
  }

  fn subtract(&mut self, other: &GroupRow) -> anyhow::Result<()> {
    self.calls -= other.calls;
    self.in_fresh = self.in_fresh.sub(other.in_fresh, "week total")?;
    self.cache_write = self.cache_write.sub(other.cache_write, "week total")?;
    self.cache_read = self.cache_read.sub(other.cache_read, "week total")?;
    self.in_unsplit = self.in_unsplit.sub(other.in_unsplit, "week total")?;
    self.output = self.output.sub(other.output, "week total")?;
    Ok(())
  }
}

fn fold_rows(groups: Vec<GroupRow>) -> anyhow::Result<Accs> {
  let mut accs = BTreeMap::new();
  for group in groups {
    fold_grouped_row(&mut accs, group)?;
  }
  Ok(accs)
}

/// The current UTC time as a row's `captured_at` stamp: RFC 3339, as the ledger stores it.
pub(crate) fn clock_stamp() -> String {
  charliebot_core::timefmt::isoformat(OffsetDateTime::now_utc())
}

pub use charliebot_core::home::default_ledger_path;

pub struct UsageLedger {
  path: PathBuf,
  conn: Connection,
}

impl UsageLedger {
  pub fn open(path: impl AsRef<Path>) -> anyhow::Result<Self> {
    let path = path.as_ref().to_path_buf();
    let parent =
      path.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or(Path::new("."));
    fs::create_dir_all(parent)
      .with_context(|| format!("creating ledger directory {}", parent.display()))?;
    let conn = Connection::open(&path)
      .with_context(|| format!("opening usage ledger {}", path.display()))?;
    Self::from_connection(path, conn)
  }

  /// Opens an existing ledger without running migrations, creating tables, or rebuilding aggregates.
  pub fn open_read_only(path: impl AsRef<Path>) -> anyhow::Result<Self> {
    let path = path.as_ref().to_path_buf();
    let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
      .with_context(|| format!("opening usage ledger read-only {}", path.display()))?;
    conn.busy_timeout(Duration::from_secs(LOCK_WAIT_SECONDS))?;
    Ok(Self { path, conn })
  }

  #[cfg(test)]
  pub(crate) fn in_memory() -> anyhow::Result<Self> {
    Self::from_connection(PathBuf::from(":memory:"), Connection::open_in_memory()?)
  }

  fn from_connection(path: PathBuf, conn: Connection) -> anyhow::Result<Self> {
    // The lock wait the ledger gives its writers, set on the connection.
    conn.busy_timeout(Duration::from_secs(LOCK_WAIT_SECONDS))?;
    conn
      .execute_batch(sql::SCHEMA)
      .with_context(|| format!("creating ledger schema at {}", path.display()))?;
    let mut ledger = Self { path, conn };
    ledger.add_cache_write_1h_column()?;
    ledger.add_calls_column()?;
    ledger.refresh_agg_triggers()?;
    // After the column migration, which can rebuild the usage table and drop its triggers with it.
    ledger.conn.execute_batch(&sql::snapshot_trigger_sql())?;
    ledger.conn.execute_batch(&sql::price_chunk_trigger_sql())?;
    ledger.enter_wal()?;
    Ok(ledger)
  }

  /// Puts the ledger in WAL mode, so a reader sees the last commit while a capture writes. The mode change needs
  /// every other connection idle. It does not wait for them, because a page request opens the ledger here: a busy
  /// ledger stays in its present mode, and a later open tries again.
  fn enter_wal(&self) -> anyhow::Result<()> {
    self.conn.busy_timeout(Duration::ZERO)?;
    let mode = self.conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get::<_, String>(0));
    self.conn.busy_timeout(Duration::from_secs(LOCK_WAIT_SECONDS))?;
    match mode {
      // An in-memory ledger has no file to put a log beside.
      Ok(mode) if mode == "wal" || mode == "memory" => {}
      Ok(mode) => {
        tracing::warn!(path = %self.path.display(), mode = %mode, "usage_ledger_wal_not_entered");
      }
      Err(error) if is_busy(&error) => {
        tracing::warn!(path = %self.path.display(), error = %error, "usage_ledger_wal_not_entered");
      }
      Err(error) => return Err(error.into()),
    }
    Ok(())
  }

  /// Gives the usage table a nullable `cache_write_1h` column. Rows a ledger holds before the column keep their split
  /// as the column's migration left it: NULL when the column was added here, and the 1-hour split is unknown until
  /// `usage backfill-1h` reads their transcripts.
  fn add_cache_write_1h_column(&mut self) -> anyhow::Result<()> {
    cache_write_1h_column::ensure_nullable(&self.conn)
  }

  pub fn path(&self) -> &Path {
    &self.path
  }

  pub fn close(self) -> anyhow::Result<()> {
    self.conn.close().map_err(|(_, error)| error.into())
  }

  /// The version of the ledger this connection reads: SQLite's `data_version`, which moves whenever another
  /// connection commits a capture. This connection only reads, so the value names every write the ledger takes.
  pub fn data_version(&self) -> anyhow::Result<i64> {
    Ok(self.conn.query_row("PRAGMA data_version", [], |row| row.get(0))?)
  }

  pub fn captured_sigs(&self, host: &str) -> anyhow::Result<BTreeMap<String, String>> {
    // A scan of the table reads less from disk than the key index and a lookup per row.
    let mut statement =
      self.conn.prepare("SELECT path, sig FROM captured_files NOT INDEXED WHERE host = ?")?;
    let rows = statement.query_map([host], |row| Ok((row.get(0)?, row.get(1)?)))?;
    rows.collect::<rusqlite::Result<BTreeMap<_, _>>>().map_err(Into::into)
  }

  /// The signature the capture recorded for `path` on `host`, or `None` when no capture has recorded the file.
  pub fn captured_sig(&self, host: &str, path: &str) -> anyhow::Result<Option<String>> {
    self
      .conn
      .query_row(
        "SELECT sig FROM captured_files WHERE host = ? AND path = ?",
        params![host, path],
        |row| row.get(0),
      )
      .optional()
      .map_err(Into::into)
  }

  pub(crate) fn run_origins(&self, host: &str) -> anyhow::Result<HashSet<String>> {
    let mut statement = self.conn.prepare(&format!(
      "SELECT DISTINCT origin FROM usage WHERE host = ? AND (record_id LIKE '{RUN_PREFIX}%' OR record_id LIKE '{CALL_PREFIX}%')"
    ))?;
    let rows = statement.query_map([host], |row| row.get(0))?;
    rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
  }

  /// The `(record_id, origin)` of every native run record the host's rows hold, in record order.
  pub fn native_run_origins(&self, host: &str) -> anyhow::Result<Vec<(String, String)>> {
    let mut statement = self.conn.prepare(&format!(
      "SELECT record_id, origin FROM usage WHERE host = ? AND kind = ? AND record_id LIKE '{RUN_PREFIX}%' \
       ORDER BY record_id",
    ))?;
    let rows = statement.query_map(params![host, kind_value(RecordKind::Native)], |row| {
      Ok((row.get(0)?, row.get(1)?))
    })?;
    rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
  }

  /// Records `records` from one file of `host`, stamping each row's `captured_at` with the clock.
  pub fn record_file(
    &mut self,
    host: &str,
    path: &str,
    sig: &str,
    records: &[UsageRecord],
  ) -> anyhow::Result<usize> {
    self.record_file_at(host, path, sig, records, &clock_stamp())
  }

  /// Records `records` from one file of `host`, stamping each row's `captured_at` with `captured_at`, an RFC 3339 UTC
  /// time. A caller that needs the same bytes on every run passes one fixed stamp.
  pub fn record_file_at(
    &mut self,
    host: &str,
    path: &str,
    sig: &str,
    records: &[UsageRecord],
    captured_at: &str,
  ) -> anyhow::Result<usize> {
    let stored = records.iter().map(StoredRecord::from).collect::<Vec<_>>();
    self.record_stored_file(host, path, sig, &stored, captured_at)
  }

  pub(crate) fn record_stored_file(
    &mut self,
    host: &str,
    path: &str,
    sig: &str,
    records: &[StoredRecord],
    captured_at: &str,
  ) -> anyhow::Result<usize> {
    self.conn.execute_batch("SAVEPOINT record_file")?;
    let write_result = (|| -> anyhow::Result<()> {
      self.write_records(host, path, records, captured_at)?;
      self.conn.execute(sql::CAPTURED_FILE_UPSERT_SQL, params![host, path, sig])?;
      Ok(())
    })();
    if let Err(error) = write_result {
      self.conn.execute_batch("ROLLBACK TO record_file")?;
      self.conn.execute_batch("RELEASE record_file")?;
      return Err(error);
    }
    self.conn.execute_batch("RELEASE record_file")?;
    Ok(records.len())
  }

  /// Rewrites the token counts of the row a record names. The row's identity columns and its captured signature are
  /// left as they are, so a rebuild changes only the split.
  pub(crate) fn rewrite_split(&mut self, record: &StoredRecord) -> anyhow::Result<()> {
    let captured_at = charliebot_core::timefmt::isoformat(OffsetDateTime::now_utc());
    let changed = self.conn.execute(
      "UPDATE usage SET in_fresh = ?, cache_write = ?, cache_write_1h = ?, cache_read = ?, in_unsplit = ?, output = ?, captured_at = ? WHERE record_id = ?",
      params![
        record.in_fresh,
        record.cache_write,
        record.cache_write_1h,
        record.cache_read,
        record.in_unsplit,
        record.output,
        captured_at,
        record.record_id,
      ],
    )?;
    if changed != 1 {
      bail!("record {} names {changed} ledger rows, not one", record.record_id);
    }
    Ok(())
  }

  /// Writes each record's sessions and then its usage row, in record order. Sessions come first, so the usage row's
  /// insert trigger sees the sessions that decide whether the row counts. The caller holds the transaction.
  pub(crate) fn write_records(
    &self,
    host: &str,
    path: &str,
    records: &[StoredRecord],
    captured_at: &str,
  ) -> anyhow::Result<()> {
    for record in records {
      match record.kind {
        RecordKind::Native => {
          for session in &record.sessions {
            self.conn.execute(
              "INSERT OR IGNORE INTO native_sessions (session, source) VALUES (?, ?)",
              params![session, record.source],
            )?;
          }
        }
        RecordKind::Fallback => {
          for session in &record.sessions {
            self.conn.execute(
              "INSERT OR IGNORE INTO fallback_sessions (record_id, session) VALUES (?, ?)",
              params![record.record_id, session],
            )?;
          }
        }
      }
      let values = params![
        record.record_id,
        kind_value(record.kind),
        record.source,
        record.model,
        record.account,
        host,
        record.ts,
        record.in_fresh,
        record.cache_write,
        record.cache_write_1h,
        record.cache_read,
        record.in_unsplit,
        record.output,
        path,
        captured_at,
        record.calls,
      ];
      if self.conn.prepare_cached(sql::RESEEN_USAGE_SQL)?.execute(values)? == 0 {
        self.conn.prepare_cached(sql::UPSERT_USAGE_SQL)?.execute(values)?;
      }
    }
    Ok(())
  }

  /// Runs `capture` in one transaction, or in a savepoint of the caller's, and commits it whether `capture` succeeds or
  /// fails, so the writes it made before an error stay in the ledger. A capture that repeats skips the files already
  /// recorded under their signatures, so those rows are not counted twice. The transaction takes the write lock when it
  /// begins: in WAL mode, one that reads first cannot write after another connection commits.
  pub fn batch<T>(
    &mut self,
    capture: impl FnOnce(&mut Self) -> anyhow::Result<T>,
  ) -> anyhow::Result<T> {
    let (begin, end) = if self.conn.is_autocommit() {
      ("BEGIN IMMEDIATE", "COMMIT")
    } else {
      ("SAVEPOINT usage_capture_batch", "RELEASE usage_capture_batch")
    };
    self.conn.execute_batch(begin)?;
    let result = capture(self);
    self.conn.execute_batch(end)?;
    result
  }

  pub fn mark_capture_finished(&mut self, host: &str) -> anyhow::Result<()> {
    self.conn.execute(
      sql::LEDGER_META_UPSERT_SQL,
      params![
        format!("last_capture_at:{host}"),
        charliebot_core::timefmt::isoformat(OffsetDateTime::now_utc())
      ],
    )?;
    Ok(())
  }

  pub fn last_capture_at(&self, host: &str) -> anyhow::Result<Option<OffsetDateTime>> {
    let value = self
      .conn
      .query_row(
        "SELECT value FROM ledger_meta WHERE key = ?",
        [format!("last_capture_at:{host}")],
        |row| row.get::<_, String>(0),
      )
      .optional()?;
    value.map(|value| parse_capture_time(&value)).transpose()
  }

  /// The newest write of a captured row for `host`. Rows a failed scan finished are captured rows too: the page reads
  /// what the ledger holds instead of hiding them behind the last finished scan's stamp.
  fn last_captured_row_at(&self, host: &str) -> anyhow::Result<Option<OffsetDateTime>> {
    self
      .conn
      .query_row(sql::LAST_CAPTURE_SQL, [host], |row| row.get::<_, String>(0))
      .optional()?
      .map(|value| parse_capture_time(&value))
      .transpose()
  }

  pub fn model_rows(&mut self) -> anyhow::Result<Vec<LedgerRow>> {
    self.model_rows_with_native_starts().map(|(rows, _)| rows)
  }

  pub fn model_rows_with_native_starts(
    &mut self,
  ) -> anyhow::Result<(Vec<LedgerRow>, BTreeMap<String, String>)> {
    let aggregate_serves = self.aggregate_ready()?;
    rows_from_accs(self.all_time_accs(aggregate_serves)?)
  }

  /// Everything one usage page render reads, from one read transaction: the caller's, when it holds one, else its
  /// own. It writes nothing, so it never waits for another writer. `this_week` is the calendar week the render falls
  /// in; the last week and the week before it are its predecessors. The aggregate's readiness decides the path of
  /// every read in it: the all-time rows and the weeks both take the aggregate when it serves, and the table
  /// otherwise.
  pub fn read_page(&mut self, this_week: Week, host: &str) -> anyhow::Result<PageSnapshot> {
    if !self.conn.is_autocommit() {
      return self.read_in_snapshot(this_week, host);
    }
    self.conn.execute_batch("BEGIN")?;
    let outcome = self.read_in_snapshot(this_week, host);
    let closed = self.conn.execute_batch(if outcome.is_ok() { "COMMIT" } else { "ROLLBACK" });
    match (outcome, closed) {
      (Ok(snapshot), Ok(())) => Ok(snapshot),
      (Ok(_), Err(error)) => Err(error.into()),
      (Err(error), Ok(())) => Err(error),
      (Err(error), Err(closing)) => {
        Err(error.context(format!("closing the read transaction also failed: {closing}")))
      }
    }
  }

  fn read_in_snapshot(&self, this_week: Week, host: &str) -> anyhow::Result<PageSnapshot> {
    let aggregate_serves = self.aggregate_serves()?;
    let week = this_week.previous()?;
    let previous = week.previous()?;
    let (rows, native_starts) = rows_from_accs(self.all_time_accs(aggregate_serves)?)?;
    // The to-date window ends at the newest captured row the ledger holds, so it reads the rows the ledger holds.
    let last_capture = self.last_captured_row_at(host)?;
    let as_of = last_capture.map(calendar::instant_of).transpose()?;
    let to_date = this_week.to_date(as_of);
    let mut curves = as_of.map(Builder::ending).transpose()?;
    let (mut usd, rows_priced) =
      list_usd::price_page(&self.conn, &week, &previous, &to_date, curves.as_mut())?;
    let mut earlier = previous;
    let mut earlier_outputs = Vec::with_capacity(TREND_EARLIER_WEEKS);
    for _ in 0..TREND_EARLIER_WEEKS {
      earlier = earlier.previous()?;
      earlier_outputs.push(self.window_output(aggregate_serves, earlier)?);
    }
    earlier_outputs.reverse();
    let same_span_output = self.window_output(aggregate_serves, to_date.same_span_before()?)?;
    Ok(PageSnapshot {
      rows: usd.all.apply_calls(rows),
      native_starts,
      week,
      week_rows: usd.week.apply_calls(rows_from_accs(self.week_accs(aggregate_serves, week)?)?.0),
      previous_week_rows: usd
        .previous
        .apply_calls(rows_from_accs(self.week_accs(aggregate_serves, previous)?)?.0),
      to_date,
      to_date_rows: usd
        .to_date
        .apply_calls(rows_from_accs(self.week_accs(aggregate_serves, to_date)?)?.0),
      earlier_outputs,
      same_span_output,
      last_capture,
      usd,
      curves: curves.map(Builder::finish).transpose()?,
      rows_priced,
    })
  }

  /// Brings the aggregate's triggers and the index they search to the present form, in one transaction. A changed
  /// trigger text rebuilds the aggregate, unless the only change is from the scanning native-session trigger, whose
  /// figures are the same. That upgrade does not wait for the write lock, because a page request opens the ledger
  /// here: a busy ledger keeps its working triggers, and a later open tries again.
  fn refresh_agg_triggers(&mut self) -> anyhow::Result<()> {
    let statements = sql::agg_trigger_statements();
    let expected = sql::AGG_SUM_TRIGGER_NAMES
      .iter()
      .zip(statements.iter())
      .map(|(name, statement)| Ok((*name, stored_trigger_sql(statement)?)))
      .collect::<anyhow::Result<Vec<_>>>()?;
    if triggers_match(&self.conn, &expected)? && has_fallback_session_index(&self.conn)? {
      return Ok(());
    }
    let mut scanning = expected.clone();
    for (name, text) in &mut scanning {
      if *name == "usage_agg_after_native_session" {
        *text = stored_trigger_sql(sql::SCANNING_NATIVE_SESSION_TRIGGER)?;
      }
    }
    if triggers_match(&self.conn, &scanning)? {
      self.conn.busy_timeout(Duration::ZERO)?;
      let begun = self.conn.execute_batch("BEGIN IMMEDIATE");
      self.conn.busy_timeout(Duration::from_secs(LOCK_WAIT_SECONDS))?;
      match begun {
        Ok(()) => {}
        Err(error) if is_busy(&error) => {
          tracing::warn!(path = %self.path.display(), error = %error, "usage_ledger_upgrade_deferred");
          return Ok(());
        }
        Err(error) => return Err(error.into()),
      }
    } else {
      self.conn.execute_batch("BEGIN IMMEDIATE")?;
    }
    let refresh_result = (|| -> anyhow::Result<()> {
      self.conn.execute_batch(&format!(
        "CREATE INDEX IF NOT EXISTS {} ON fallback_sessions(session)",
        sql::FALLBACK_SESSION_INDEX
      ))?;
      // Read under the write lock: another connection may have upgraded the ledger since the checks above.
      if triggers_match(&self.conn, &expected)? {
        return Ok(());
      }
      let figures_unchanged = triggers_match(&self.conn, &scanning)?;
      for name in sql::AGG_SUM_TRIGGER_NAMES {
        self.conn.execute_batch(&format!("DROP TRIGGER IF EXISTS {name}"))?;
      }
      for statement in &statements {
        self.conn.execute_batch(statement)?;
      }
      if !figures_unchanged && self.aggregate_backfilled()? {
        self.conn.execute_batch(sql::AGG_WIPE_SQL)?;
        self.conn.execute_batch(sql::AGG_BACKFILL_SQL)?;
      }
      Ok(())
    })();
    if let Err(error) = refresh_result {
      self.conn.execute_batch("ROLLBACK")?;
      return Err(error);
    }
    self.conn.execute_batch("COMMIT")?;
    Ok(())
  }

  /// Whether the aggregate answers reads now. An aggregate that is not ready is backfilled here, and this read takes the
  /// table pass, as the first read after a backfill always has.
  fn aggregate_ready(&mut self) -> anyhow::Result<bool> {
    if self.aggregate_serves()? {
      return Ok(true);
    }
    self.conn.execute_batch("BEGIN IMMEDIATE")?;
    if let Err(error) = self.backfill_agg() {
      self.conn.execute_batch("ROLLBACK")?;
      return Err(error);
    }
    self.conn.execute_batch("COMMIT")?;
    Ok(false)
  }

  fn aggregate_backfilled(&self) -> anyhow::Result<bool> {
    Ok(
      self
        .conn
        .query_row("SELECT 1 FROM ledger_meta WHERE key = 'agg_backfilled'", [], |_| Ok(()))
        .optional()?
        .is_some(),
    )
  }

  fn aggregate_serves(&self) -> anyhow::Result<bool> {
    let aggregate_table_empty =
      self.conn.query_row("SELECT 1 FROM usage_agg LIMIT 1", [], |_| Ok(())).optional()?.is_none();
    let usage_table_nonempty =
      self.conn.query_row("SELECT 1 FROM usage LIMIT 1", [], |_| Ok(())).optional()?.is_some();
    Ok(self.aggregate_backfilled()? && !(aggregate_table_empty && usage_table_nonempty))
  }

  /// Fills the aggregate of a ledger that was never backfilled. The caller holds the write transaction.
  pub(crate) fn backfill_agg(&self) -> anyhow::Result<()> {
    if self.aggregate_backfilled()? {
      return Ok(());
    }
    self.conn.execute_batch(sql::AGG_WIPE_SQL)?;
    self.conn.execute_batch(sql::AGG_BACKFILL_SQL)?;
    self.conn.execute_batch(
      "INSERT INTO ledger_meta (key, value) VALUES ('agg_backfilled', '1') ON CONFLICT(key) DO UPDATE SET value = '1'",
    )?;
    Ok(())
  }

  /// The all-time accumulators: the aggregate with exact edge stamps when it serves, else the table's grouped pass.
  fn all_time_accs(&self, aggregate_serves: bool) -> anyhow::Result<Accs> {
    if !aggregate_serves {
      return fold_rows(self.group_rows(&sql::model_rows_sql(), [])?);
    }
    let edge_sql = sql::group_edge_sql();
    let mut groups = self.group_rows(sql::AGG_ROWS_SQL, [])?;
    for group in &mut groups {
      let (Some(first_day), Some(last_day)) = (group.first.clone(), group.last.clone()) else {
        continue;
      };
      let (first, last) = self.conn.query_row(
        &edge_sql,
        params![
          kind_value(group.kind),
          group.source,
          group.model,
          group.account,
          first_day,
          last_day
        ],
        |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, Option<String>>(1)?)),
      )?;
      group.first = first;
      group.last = last;
    }
    fold_rows(groups)
  }

  /// The counted rows of one calendar week: the table's window scan when the aggregate is not serving, else the
  /// aggregate's whole days plus the two boundary slices.
  fn week_accs(&self, aggregate_serves: bool, week: Week) -> anyhow::Result<Accs> {
    let lo = Week::utc_text(week.start);
    let hi = Week::utc_text(week.end);
    if !aggregate_serves {
      return fold_rows(self.group_rows(&sql::week_rows_sql(), params![lo, hi])?);
    }
    fold_rows(self.agg_week_rows(week)?)
  }

  /// The counted output of one window of a calendar week.
  fn window_output(&self, aggregate_serves: bool, window: Week) -> anyhow::Result<Count> {
    let (rows, _) = rows_from_accs(self.week_accs(aggregate_serves, window)?)?;
    rows.iter().try_fold(Count::Int(0), |sum, row| sum.add(row.output, "window output total"))
  }

  /// A week from the aggregate: the days `[first UTC day, last UTC day)` of the aggregate, minus the slice of the first
  /// day before the week starts. Add the slice of the last day before the week ends. Every group of the aggregate is
  /// visited, so a group that only the last day's slice reaches is counted too.
  fn agg_week_rows(&self, week: Week) -> anyhow::Result<Vec<GroupRow>> {
    let first_day = Week::utc_day(week.start);
    let last_day = Week::utc_day(week.end);
    let mut whole_days: BTreeMap<GroupKey, GroupRow> = self
      .group_rows(sql::AGG_WEEK_SQL, params![first_day, last_day])?
      .into_iter()
      .map(|row| (GroupKey::of(&row), row))
      .collect();
    let slice_sql = sql::group_slice_sql();
    let head = (format!("{first_day}T00:00:00"), Week::utc_text(week.start));
    let tail = (format!("{last_day}T00:00:00"), Week::utc_text(week.end));
    let mut rows = Vec::new();
    for group in self.group_rows(sql::AGG_ROWS_SQL, [])? {
      let key = GroupKey::of(&group);
      let mut row = whole_days.remove(&key).unwrap_or_else(|| GroupRow::zero_of(&group));
      row.subtract(&self.group_slice(&slice_sql, &group, &head)?)?;
      row.add(&self.group_slice(&slice_sql, &group, &tail)?)?;
      if row.calls > 0 {
        rows.push(row);
      }
    }
    Ok(rows)
  }

  fn group_slice(
    &self,
    slice_sql: &str,
    group: &GroupRow,
    bounds: &(String, String),
  ) -> anyhow::Result<GroupRow> {
    Ok(self.conn.query_row(
      slice_sql,
      params![kind_value(group.kind), group.source, group.model, group.account, bounds.0, bounds.1],
      read_group_row,
    )?)
  }

  /// One grouped read's rows.
  fn group_rows(&self, query: &str, params: impl Params) -> anyhow::Result<Vec<GroupRow>> {
    let mut statement = self.conn.prepare(query)?;
    let rows = statement.query_map(params, read_group_row)?;
    rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
  }

  /// The connection this ledger reads and writes. The run split and the tests read through it.
  pub(crate) fn connection(&self) -> &Connection {
    &self.conn
  }
}

pub(crate) fn parse_capture_time(value: &str) -> anyhow::Result<OffsetDateTime> {
  OffsetDateTime::parse(value, &Rfc3339)
    .map_err(|error| anyhow!("invalid ledger timestamp {value:?}: {error}"))
}

fn kind_value(kind: RecordKind) -> &'static str {
  match kind {
    RecordKind::Native => "native",
    RecordKind::Fallback => "fallback",
  }
}

fn is_busy(error: &rusqlite::Error) -> bool {
  matches!(error.sqlite_error_code(), Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked))
}

fn has_fallback_session_index(conn: &Connection) -> anyhow::Result<bool> {
  Ok(
    conn
      .query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = ?",
        [sql::FALLBACK_SESSION_INDEX],
        |_| Ok(()),
      )
      .optional()?
      .is_some(),
  )
}

fn stored_trigger_sql(statement: &str) -> anyhow::Result<String> {
  let body = statement
    .trim()
    .strip_prefix("CREATE TRIGGER IF NOT EXISTS ")
    .ok_or_else(|| anyhow!("aggregate trigger statement has an unexpected prefix"))?;
  Ok(format!("CREATE TRIGGER {body}").trim_end_matches(';').trim_end().to_string())
}

fn triggers_match(conn: &Connection, expected: &[(&str, String)]) -> anyhow::Result<bool> {
  let mut statement = conn.prepare("SELECT name, sql FROM sqlite_master WHERE type = 'trigger'")?;
  let rows =
    statement.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?;
  let stored = rows.collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
  Ok(expected.iter().all(|(name, sql)| stored.get(*name) == Some(sql)))
}

fn read_group_row(row: &Row<'_>) -> rusqlite::Result<GroupRow> {
  let kind_text: String = row.get("kind")?;
  let kind = match kind_text.as_str() {
    "native" => RecordKind::Native,
    "fallback" => RecordKind::Fallback,
    _ => return Err(rusqlite::Error::InvalidColumnType(3, "kind".to_string(), Type::Text)),
  };
  Ok(GroupRow {
    source: row.get("source")?,
    model: row.get("model")?,
    account: row.get("account")?,
    kind,
    calls: row.get("calls")?,
    in_fresh: row.get("in_fresh")?,
    cache_write: row.get(SNAPSHOT_CACHE_WRITE_TOKENS)?,
    cache_read: row.get(SNAPSHOT_CACHE_READ_TOKENS)?,
    in_unsplit: row.get("in_unsplit")?,
    output: row.get("output")?,
    first: row.get("first")?,
    last: row.get("last")?,
  })
}

fn fold_grouped_row(
  accs: &mut BTreeMap<(String, String), ModelSum>,
  row: GroupRow,
) -> anyhow::Result<()> {
  let key = (row.source.clone(), row.model.clone());
  let acc = accs.entry(key).or_default();
  acc.sums.add(&row)?;
  if let Some(first) = row.first.as_deref().filter(|first| !first.is_empty())
    && (acc.first.is_empty() || first < acc.first.as_str())
  {
    acc.first = first.to_string();
  }
  if let Some(last) = row.last.as_deref().filter(|last| !last.is_empty())
    && (acc.last.is_empty() || last > acc.last.as_str())
  {
    acc.last = last.to_string();
  }
  if row.kind == RecordKind::Fallback {
    acc.fallback_calls += row.calls;
    acc.fallback_output = acc.fallback_output.add(row.output, "fallback output total")?;
  }
  if row.kind == RecordKind::Native
    && let Some(first) = row.first.as_deref().filter(|first| !first.is_empty())
    && (acc.native_first.is_empty() || first < acc.native_first.as_str())
  {
    acc.native_first = first.to_string();
  }
  acc.accounts.entry(row.account.clone()).or_default().add(&row)?;
  Ok(())
}

/// The calendar day of a stored stamp, or nothing for a group that has none.
fn zone_day(ts: &str) -> anyhow::Result<String> {
  if ts.is_empty() { Ok(String::new()) } else { Ok(calendar::day_of_ts(ts)?) }
}

fn rows_from_accs(accs: Accs) -> anyhow::Result<(Vec<LedgerRow>, BTreeMap<String, String>)> {
  let mut starts: BTreeMap<String, String> = BTreeMap::new();
  let mut rows = Vec::with_capacity(accs.len());
  for ((source, model), acc) in accs {
    if !acc.native_first.is_empty() {
      let native_day = calendar::day_of_ts(&acc.native_first)?;
      starts
        .entry(source.clone())
        .and_modify(|start: &mut String| {
          if native_day < *start {
            *start = native_day.clone();
          }
        })
        .or_insert(native_day);
    }
    let mut accounts = Vec::with_capacity(acc.accounts.len());
    for (name, sums) in acc.accounts {
      accounts.push(LedgerAccount {
        unknown_runs: 0,
        name,
        calls: sums.calls,
        in_fresh: sums.in_fresh,
        cache_write: sums.cache_write,
        cache_read: sums.cache_read,
        in_unsplit: sums.in_unsplit,
        output: sums.output,
        total: sums.total()?,
      });
    }
    accounts.sort_by(|left, right| {
      right.total.compare(left.total).then_with(|| left.name.cmp(&right.name))
    });
    let (first, last) = (zone_day(&acc.first)?, zone_day(&acc.last)?);
    rows.push(LedgerRow {
      source,
      model,
      in_fresh: acc.sums.in_fresh,
      cache_write: acc.sums.cache_write,
      cache_read: acc.sums.cache_read,
      in_unsplit: acc.sums.in_unsplit,
      output: acc.sums.output,
      calls: acc.sums.calls,
      total: acc.sums.total()?,
      first,
      last,
      fallback_calls: acc.fallback_calls,
      fallback_output: acc.fallback_output,
      accounts,
    });
  }
  rows.sort_by(|left, right| {
    right
      .total
      .compare(left.total)
      .then_with(|| left.source.cmp(&right.source))
      .then_with(|| left.model.cmp(&right.model))
  });
  Ok((rows, starts))
}

#[cfg(test)]
#[path = "ledger_tests.rs"]
mod tests;

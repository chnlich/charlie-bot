//! The stored page snapshot: what `UsageLedger::read_page` returns, kept as one `ledger_meta` row, so a page build reads
//! one row instead of the usage table. The capture stores it in its own transaction, and the server's start stores it
//! when the stored one is missing or out of date. The ledger's triggers (`sql::snapshot_trigger_sql`) drop the row when
//! a writer changes an input of its figures, so a writer that stores none leaves none.
//!
//! The stored value carries `FORMAT` and a fingerprint of the list-price table that priced it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::Instant;

use anyhow::{Context, anyhow, bail};
use charliebot_core::list_price::{self, PriceError};
use charliebot_core::text_repr::sha256_hex;
use jiff::Timestamp;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use time::format_description::well_known::Rfc3339;

use crate::calendar::Week;
use crate::capture_phases::CapturePhases;
use crate::count::Count;
use crate::curves::Curves;
use crate::ledger::{LedgerRow, PageSnapshot, UsageLedger, parse_capture_time};
use crate::list_usd::{Unlisted, UsdFigure, UsdMap, WindowUsd};
use crate::price_chunks;
use crate::sql::{self, PAGE_SNAPSHOT_KEY};

/// The format tag of the stored value. A change to the stored fields, or to how a figure is computed from the rows,
/// takes a new tag, so a value an earlier build stored is computed again.
const FORMAT: &str = "8";

static PRICES: LazyLock<String> = LazyLock::new(|| sha256_hex(&list_price::table_text()));

/// The snapshot the server's start computed and has not stored yet, with its ledger's path. The start holds the lock
/// while it computes, so a page request that finds no stored snapshot waits for that computation and takes its result.
/// The lock is free while the start stores, because a capture can hold the write lock for minutes.
static FLIGHT: Mutex<Option<(PathBuf, Arc<PageSnapshot>)>> = Mutex::new(None);

fn flight() -> MutexGuard<'static, Option<(PathBuf, Arc<PageSnapshot>)>> {
  FLIGHT.lock().expect("the snapshot flight mutex is not poisoned")
}

/// Where the snapshot of one page build came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SnapshotSource {
  Stored,
  Computed,
}

impl SnapshotSource {
  pub(crate) fn name(self) -> &'static str {
    match self {
      SnapshotSource::Stored => "stored",
      SnapshotSource::Computed => "computed",
    }
  }
}

/// The snapshot a page build of `host` renders: the stored one whenever it decodes, whatever its prices and weeks, else
/// one computed now. It writes nothing.
pub(crate) fn for_page(
  ledger: &mut UsageLedger,
  this_week: Week,
  host: &str,
) -> anyhow::Result<(PageSnapshot, SnapshotSource)> {
  if let Some(stored) = load(ledger, host)? {
    return Ok((stored.snapshot, SnapshotSource::Stored));
  }
  let flight = flight();
  if let Some(stored) = load(ledger, host)? {
    return Ok((stored.snapshot, SnapshotSource::Stored));
  }
  if let Some((path, snapshot)) = flight.as_ref()
    && path == ledger.path()
  {
    return Ok((snapshot.as_ref().clone(), SnapshotSource::Computed));
  }
  Ok((compute(ledger, this_week, host, "page_request")?, SnapshotSource::Computed))
}

/// Runs `capture` in the ledger's batch and stores the snapshot of its rows in the same transaction, also when
/// `capture` fails for part of its input. A snapshot that cannot be computed is logged: the captured rows stay, and so
/// does the snapshot the ledger held before the batch.
pub(crate) fn batch_storing_snapshot<T>(
  ledger: &mut UsageLedger,
  host: &str,
  phases: &mut CapturePhases,
  capture: impl FnOnce(&mut UsageLedger, &mut CapturePhases) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
  let result = ledger.batch(|ledger| {
    let earlier = stored_text(ledger)?;
    let result = capture(ledger, phases);
    let stored = Week::containing(Timestamp::now()).and_then(|this_week| {
      let fill = price_chunks::fill(ledger.connection());
      phases.price_fill_ms = phases.lap();
      fill?;
      let snapshot = compute(ledger, this_week, host, "capture")?;
      store(ledger, host, &snapshot)
    });
    if let Err(error) = stored {
      tracing::error!(error = %format!("{error:#}"), "usage_page_snapshot_failed");
      // The rows' triggers dropped the earlier snapshot, so it goes back.
      if let Some(earlier) = earlier {
        let restored = put(ledger, &earlier);
        phases.snapshot_ms += phases.lap();
        restored?;
      }
    }
    phases.snapshot_ms += phases.lap();
    result
  });
  phases.finish_batch();
  result
}

/// Stores the snapshot of the ledger at `path` when it holds none that decodes, or one priced by another list-price
/// table, or one of another calendar week. The computation takes a read transaction. A writer that commits while it
/// runs keeps what it stored.
pub(crate) fn refresh(path: &Path, host: &str) -> anyhow::Result<()> {
  if !path.is_file() {
    return Ok(());
  }
  let mut ledger = UsageLedger::open(path)?;
  let mut flight_slot = flight();
  let this_week = Week::containing(Timestamp::now())?;
  let reason = match load(&ledger, host)? {
    None => "server_start_no_snapshot",
    Some(stored) if stored.prices != *PRICES => "server_start_other_prices",
    Some(stored) if stored.snapshot.week != this_week.previous()? => "server_start_other_week",
    Some(_) => return Ok(()),
  };
  let version = ledger.data_version()?;
  let snapshot = Arc::new(compute(&mut ledger, this_week, host, reason)?);
  *flight_slot = Some((path.to_path_buf(), Arc::clone(&snapshot)));
  drop(flight_slot);
  let stored = store_if_unchanged(&ledger, host, &snapshot, version);
  *flight() = None;
  stored?;
  ledger.close()
}

/// Stores `snapshot` unless another connection committed since `version` was read.
fn store_if_unchanged(
  ledger: &UsageLedger,
  host: &str,
  snapshot: &PageSnapshot,
  version: i64,
) -> anyhow::Result<()> {
  let conn = ledger.connection();
  conn.execute_batch("BEGIN IMMEDIATE")?;
  let stored = (|| -> anyhow::Result<()> {
    if ledger.data_version()? == version {
      store(ledger, host, snapshot)?;
    }
    Ok(())
  })();
  if let Err(error) = stored {
    conn.execute_batch("ROLLBACK")?;
    return Err(error);
  }
  conn.execute_batch("COMMIT")?;
  Ok(())
}

fn compute(
  ledger: &mut UsageLedger,
  this_week: Week,
  host: &str,
  reason: &str,
) -> anyhow::Result<PageSnapshot> {
  let started = Instant::now();
  let snapshot = ledger.read_page(this_week, host)?;
  tracing::info!(
    reason,
    duration_ms = started.elapsed().as_millis() as u64,
    rows_priced = snapshot.rows_priced,
    "usage_page_snapshot_computed"
  );
  Ok(snapshot)
}

/// Writes the snapshot row, and fills an aggregate that was never backfilled. The caller holds the write transaction.
fn store(ledger: &UsageLedger, host: &str, snapshot: &PageSnapshot) -> anyhow::Result<()> {
  ledger.backfill_agg()?;
  put(ledger, &encode(host, snapshot)?)
}

fn put(ledger: &UsageLedger, value: &str) -> anyhow::Result<()> {
  ledger.connection().execute(sql::LEDGER_META_UPSERT_SQL, params![PAGE_SNAPSHOT_KEY, value])?;
  Ok(())
}

fn stored_text(ledger: &UsageLedger) -> anyhow::Result<Option<String>> {
  Ok(
    ledger
      .connection()
      .query_row("SELECT value FROM ledger_meta WHERE key = ?", [PAGE_SNAPSHOT_KEY], |row| {
        row.get(0)
      })
      .optional()?,
  )
}

/// A decoded stored value: the snapshot and the fingerprint of the prices behind its figures.
struct Stored {
  prices: String,
  snapshot: PageSnapshot,
}

/// The ledger's stored snapshot of `host`, or `None` when it holds none that this build reads.
fn load(ledger: &UsageLedger, host: &str) -> anyhow::Result<Option<Stored>> {
  let Some(text) = stored_text(ledger)? else {
    return Ok(None);
  };
  match decode(host, &text) {
    Ok(stored) => Ok(Some(stored)),
    Err(error) => {
      tracing::warn!(error = %format!("{error:#}"), "usage_page_snapshot_unreadable");
      Ok(None)
    }
  }
}

/// The fields every stored value holds, whatever its format.
#[derive(Deserialize)]
struct Header {
  format: String,
}

#[derive(Serialize, Deserialize)]
struct Value {
  format: String,
  prices: String,
  /// The host whose capture stamp the snapshot holds.
  host: String,
  rows: Vec<LedgerRow>,
  native_starts: BTreeMap<String, String>,
  week: WeekValue,
  week_rows: Vec<LedgerRow>,
  previous_week_rows: Vec<LedgerRow>,
  to_date: WeekValue,
  to_date_rows: Vec<LedgerRow>,
  earlier_outputs: Vec<Count>,
  same_span_output: Count,
  last_capture: Option<String>,
  /// The windows' figures: all time, last week, the week before it, and this week to date.
  usd: [UsdValue; 4],
  curves: Option<Curves>,
  rows_priced: u64,
}

#[derive(Serialize, Deserialize)]
struct WeekValue {
  monday: String,
  start: String,
  end: String,
}

impl WeekValue {
  fn of(week: Week) -> WeekValue {
    WeekValue {
      monday: week.monday.to_string(),
      start: week.start.to_string(),
      end: week.end.to_string(),
    }
  }

  fn week(&self) -> anyhow::Result<Week> {
    Ok(Week { monday: self.monday.parse()?, start: self.start.parse()?, end: self.end.parse()? })
  }
}

#[derive(Serialize, Deserialize)]
struct UsdValue {
  figures: Vec<(String, String, String, FigureValue)>,
  unlisted: Unlisted,
}

#[derive(Serialize, Deserialize)]
enum FigureValue {
  Usd(f64),
  NoRow { model: String },
  NoRate { model: String, category: String },
}

impl UsdValue {
  fn of(map: &UsdMap) -> UsdValue {
    let figures = map
      .figures()
      .map(|(source, model, account, figure)| {
        let figure = match figure {
          Ok(usd) => FigureValue::Usd(*usd),
          Err(PriceError::NoRow { model }) => FigureValue::NoRow { model: model.clone() },
          Err(PriceError::NoRate { model, category }) => {
            FigureValue::NoRate { model: model.clone(), category: category.to_string() }
          }
        };
        (source.to_string(), model.to_string(), account.to_string(), figure)
      })
      .collect();
    UsdValue { figures, unlisted: map.unlisted.clone() }
  }

  fn map(self) -> anyhow::Result<UsdMap> {
    let mut map = UsdMap::default();
    for (source, model, account, figure) in self.figures {
      let figure: UsdFigure = match figure {
        FigureValue::Usd(usd) => Ok(usd),
        FigureValue::NoRow { model } => Err(PriceError::NoRow { model }),
        FigureValue::NoRate { model, category } => {
          // The category names are `list_price`'s own static strings.
          let category = ["cache write", "one-hour cache write"]
            .into_iter()
            .find(|known| *known == category)
            .ok_or_else(|| anyhow!("unknown price category {category:?}"))?;
          Err(PriceError::NoRate { model, category })
        }
      };
      *map.slot(&source, &model, &account) = figure;
    }
    map.unlisted = self.unlisted;
    Ok(map)
  }
}

fn encode(host: &str, snapshot: &PageSnapshot) -> anyhow::Result<String> {
  let usd = &snapshot.usd;
  let value = Value {
    format: FORMAT.to_string(),
    prices: PRICES.clone(),
    host: host.to_string(),
    rows: snapshot.rows.clone(),
    native_starts: snapshot.native_starts.clone(),
    week: WeekValue::of(snapshot.week),
    week_rows: snapshot.week_rows.clone(),
    previous_week_rows: snapshot.previous_week_rows.clone(),
    to_date: WeekValue::of(snapshot.to_date),
    to_date_rows: snapshot.to_date_rows.clone(),
    earlier_outputs: snapshot.earlier_outputs.clone(),
    same_span_output: snapshot.same_span_output,
    last_capture: snapshot.last_capture.map(|moment| moment.format(&Rfc3339)).transpose()?,
    usd: [&usd.all, &usd.week, &usd.previous, &usd.to_date].map(UsdValue::of),
    curves: snapshot.curves.clone(),
    rows_priced: snapshot.rows_priced,
  };
  Ok(serde_json::to_string(&value)?)
}

fn decode(host: &str, text: &str) -> anyhow::Result<Stored> {
  let header: Header = serde_json::from_str(text).context("reading the snapshot's format")?;
  if header.format != FORMAT {
    bail!("the snapshot has format {:?}, not {FORMAT:?}", header.format);
  }
  let value: Value = serde_json::from_str(text).context("decoding the snapshot")?;
  if value.host != host {
    bail!("the snapshot is of another host");
  }
  let [all, week, previous, to_date] = value.usd;
  Ok(Stored {
    prices: value.prices,
    snapshot: PageSnapshot {
      rows: value.rows,
      native_starts: value.native_starts,
      week: value.week.week()?,
      week_rows: value.week_rows,
      previous_week_rows: value.previous_week_rows,
      to_date: value.to_date.week()?,
      to_date_rows: value.to_date_rows,
      earlier_outputs: value.earlier_outputs,
      same_span_output: value.same_span_output,
      last_capture: value.last_capture.as_deref().map(parse_capture_time).transpose()?,
      usd: WindowUsd {
        all: all.map()?,
        week: week.map()?,
        previous: previous.map()?,
        to_date: to_date.map()?,
      },
      curves: value.curves,
      rows_priced: value.rows_priced,
    },
  })
}

#[cfg(test)]
mod tests {
  use charliebot_services::usage::{RecordKind, UsageRecord};

  use super::*;

  const HOST: &str = "host-a";

  fn add_row(path: &Path, record_id: &str) {
    let mut ledger = UsageLedger::open(path).expect("the ledger opens");
    let record = UsageRecord {
      record_id: record_id.to_string(),
      kind: RecordKind::Native,
      source: "Claude Code".to_string(),
      model: "claude-sonnet-5".to_string(),
      account: "acct-a".to_string(),
      ts: "2026-01-10T08:00:00+00:00".to_string(),
      in_fresh: 10,
      cache_write: 0,
      cache_read: 0,
      in_unsplit: 0,
      output: 5,
      cache_write_1h: Some(0),
      sessions: Vec::new(),
    };
    ledger.record_file(HOST, record_id, "sig", &[record]).expect("the row writes");
  }

  fn this_week() -> Week {
    Week::containing(Timestamp::now()).expect("the week resolves")
  }

  /// Stores a snapshot and then edits one field of the stored text.
  fn store_edited(path: &Path, field: &str, value: &str) {
    let ledger = UsageLedger::open(path).expect("the ledger opens");
    refresh(path, HOST).expect("the refresh stores");
    let text = stored_text(&ledger).expect("the row reads").expect("a snapshot is stored");
    let mut json: serde_json::Value = serde_json::from_str(&text).expect("the row is JSON");
    json[field] = value.into();
    put(&ledger, &json.to_string()).expect("the row writes");
  }

  fn source(path: &Path) -> SnapshotSource {
    let mut ledger = UsageLedger::open(path).expect("the ledger opens");
    for_page(&mut ledger, this_week(), HOST).expect("the snapshot reads").1
  }

  fn prices(path: &Path) -> String {
    let ledger = UsageLedger::open(path).expect("the ledger opens");
    load(&ledger, HOST).expect("the row reads").expect("a snapshot decodes").prices
  }

  #[test]
  fn another_format_is_computed_again_and_other_prices_are_served_until_the_start_refreshes() {
    let dir = tempfile::tempdir().expect("a directory");
    let path = dir.path().join("ledger.sqlite3");
    add_row(&path, "claude:a");

    // The format of the build before the converted figures.
    store_edited(&path, "format", "6");
    assert_eq!(source(&path), SnapshotSource::Computed);

    store_edited(&path, "prices", "other");
    assert_eq!(source(&path), SnapshotSource::Stored);
    refresh(&path, HOST).expect("the refresh stores");
    assert_eq!(prices(&path), *PRICES);
  }

  #[test]
  fn a_computation_that_a_commit_overtook_is_not_stored() {
    let dir = tempfile::tempdir().expect("a directory");
    let path = dir.path().join("ledger.sqlite3");
    add_row(&path, "claude:a");
    let mut ledger = UsageLedger::open(&path).expect("the ledger opens");
    let version = ledger.data_version().expect("the version reads");
    let snapshot = ledger.read_page(this_week(), HOST).expect("the snapshot computes");
    add_row(&path, "claude:b");
    store_if_unchanged(&ledger, HOST, &snapshot, version).expect("the check runs");
    assert!(stored_text(&ledger).expect("the row reads").is_none());
  }
}

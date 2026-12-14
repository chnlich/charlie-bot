//! The usage ledger that a version 16 home holds: `usage_ledger.sqlite3` at the home's root, beside the sessions. The
//! usage page reads its ledger at `<CHARLIEBOT_HOME>/usage/ledger.sqlite3`, so a trial writes a copy of this ledger
//! there, moved into the last Pacific week (`copy_seed_ledger`). A version 17 home adds the priced calls of the seeded
//! week to the same file (`PRICED_CALLS`). A version 19 home leaves the calls of the unpriced model out of it
//! (`holds`).
//!
//! The rows go through the usage feature's own writer (`UsageLedger::record_file_at`), so they hold the shape the capture
//! writes. The writer takes each row's `captured_at` stamp as an argument, and this module passes `CAPTURED_AT`, so one
//! seed gives the same bytes on every run.
//!
//! The rows name the host `HOST`, a synthetic name rather than a machine's host name. The page's last-capture stamp
//! reads the rows of the serving host, so a seeded ledger shows its totals and no capture stamp.

use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use charliebot_services::usage::{RecordKind, UsageRecord};
use charliebot_usage_page::{UsageLedger, Week};
use chrono::{DateTime, TimeDelta};
use clap::ValueEnum;
use jiff::Timestamp;
use jiff::civil::{Date, date};
use rusqlite::Connection;

use crate::DataVersion;
use crate::manifest::Manifest;

/// The file's name at the home's root. A trial writes a shifted copy to `<CHARLIEBOT_HOME>/usage/ledger.sqlite3`
/// (`copy_seed_ledger`).
pub(crate) const LEDGER_FILE: &str = "usage_ledger.sqlite3";
/// The host every seeded row names.
const HOST: &str = "mock-host";
/// The signature of every seeded file. No capture reads it, since no capture runs for `HOST`.
const SIGNATURE: &str = "synthetic-v16";
/// The `captured_at` stamp of every seeded row.
const CAPTURED_AT: &str = "2026-12-03T00:00:00+00:00";
/// The model with no list price in the seeded calls. The usage page refuses a last week that holds it, so version 19
/// leaves its calls out (`holds`).
pub const UNPRICED_MODEL: &str = "synthetic-model-unpriced";

/// The Monday of the seeded week that holds the priced model's 24 November call, the unpriced model's 26 November call
/// and the version 17 priced calls. A shift of whole weeks moves this Monday to the Monday of the last Pacific week,
/// which puts every call in the usage page's last week.
fn seeded_week_monday() -> Date {
  date(2026, 11, 23)
}

/// The sources the ledger holds, each with the origin file its rows come from. A source's name is one of the usage
/// page's cards.
const SOURCES: [(&str, &str); 2] = [("Claude Code", "synthetic/claude-code.jsonl"), ("Devin", "synthetic/devin.jsonl")];

/// One call's token counts. `ts` is the call's UTC stamp. The model with no list price is `synthetic-model-unpriced`,
/// which the list-price table does not name.
struct Call {
  source: &'static str,
  model: &'static str,
  ts: &'static str,
  in_fresh: i64,
  cache_write: i64,
  cache_read: i64,
  output: i64,
}

/// The version 16 calls. The priced models state a cache-write rate, and no call has an unsplit input, so every call
/// of a priced model prices. The unpriced model's calls carry no cache writes.
const CALLS: [Call; 5] = [
  Call {
    source: "Claude Code",
    model: "claude-haiku-5-5",
    ts: "2026-11-17T15:20:00+00:00",
    in_fresh: 48_210,
    cache_write: 12_500,
    cache_read: 310_400,
    output: 9_120,
  },
  Call {
    source: "Claude Code",
    model: "claude-haiku-5-5",
    ts: "2026-11-18T09:05:00+00:00",
    in_fresh: 36_880,
    cache_write: 8_750,
    cache_read: 275_300,
    output: 6_440,
  },
  Call {
    source: "Claude Code",
    model: "claude-sonnet-5-5",
    ts: "2026-11-24T18:40:00+00:00",
    in_fresh: 21_300,
    cache_write: 4_200,
    cache_read: 150_900,
    output: 7_630,
  },
  Call {
    source: "Claude Code",
    model: "claude-sonnet-5-5",
    ts: "2026-12-01T16:45:00+00:00",
    in_fresh: 15_640,
    cache_write: 3_100,
    cache_read: 98_250,
    output: 4_015,
  },
  Call {
    source: "Devin",
    model: UNPRICED_MODEL,
    ts: "2026-11-26T20:00:00+00:00",
    in_fresh: 60_000,
    cache_write: 0,
    cache_read: 240_000,
    output: 15_000,
  },
];

/// The priced calls that a version 17 home adds after the version 16 calls, all in the seeded week. Each model has a
/// list price. At list price the first and third calls come to a 9-character amount, $1,000.00 to $9,999.99, and the
/// second comes to a 10-character amount, $10,000.00 to $99,999.99.
const PRICED_CALLS: [Call; 3] = [
  Call {
    source: "Claude Code",
    model: "claude-fable-5-2",
    ts: "2026-11-25T18:00:00+00:00",
    in_fresh: 20_000_000,
    cache_write: 2_000_000,
    cache_read: 60_000_000,
    output: 25_000_000,
  },
  Call {
    source: "Claude Code",
    model: "claude-fable-5-1",
    ts: "2026-11-27T15:30:00+00:00",
    in_fresh: 30_000_000,
    cache_write: 4_000_000,
    cache_read: 500_000_000,
    output: 220_000_000,
  },
  Call {
    source: "Claude Code",
    model: "claude-opus-5-5",
    ts: "2026-11-29T09:10:00+00:00",
    in_fresh: 40_000_000,
    cache_write: 0,
    cache_read: 200_000_000,
    output: 100_000_000,
  },
];

/// The calls that a home of `data_version` holds, in record-id order: the version 16 calls, then the priced calls from
/// version 17 on (`seeds_priced_rows`). A call's record id is its position here, so the version 16 ids do not change.
fn calls(data_version: DataVersion) -> impl Iterator<Item = &'static Call> {
  let priced: &'static [Call] = if data_version.seeds_priced_rows() { &PRICED_CALLS } else { &[] };
  CALLS.iter().chain(priced)
}

/// Whether a home of `data_version` holds `call`. Every call is held, except that version 19 leaves out the calls of
/// the model with no list price (`keeps_unpriced_calls`). The filter runs after the record ids are numbered, so the
/// other calls keep their ids.
fn holds(call: &Call, data_version: DataVersion) -> bool {
  data_version.keeps_unpriced_calls() || call.model != UNPRICED_MODEL
}

/// Writes the usage ledger of a home of `data_version` into `home` as `LEDGER_FILE`. The caller passes a fresh staging
/// directory: a ledger that `home` already holds would take the rows too.
pub(crate) fn write(home: &Path, data_version: DataVersion) -> Result<()> {
  write_shifted_to(&home.join(LEDGER_FILE), 0, data_version)
}

/// Writes the seeded ledger of `data_version` to `path` with every call moved `weeks` whole weeks later; zero writes
/// the generated home's ledger. The usage page computes its weeks from the server's clock, so a check that runs in
/// another week moves the calls into the week it reads. A shift keeps each call's weekday and time of day.
pub fn write_shifted_to(path: &Path, weeks: i64, data_version: DataVersion) -> Result<()> {
  let mut ledger = UsageLedger::open(path)?;
  let shift = TimeDelta::weeks(weeks);
  for (source, origin) in SOURCES {
    let records = calls(data_version)
      .enumerate()
      .filter(|(_, call)| call.source == source && holds(call, data_version))
      .map(|(index, call)| {
        Ok(UsageRecord {
          record_id: format!("synthetic-{index}"),
          kind: RecordKind::Native,
          source: call.source.to_string(),
          model: call.model.to_string(),
          account: "synthetic-account".to_string(),
          ts: shifted(call.ts, shift)?,
          in_fresh: call.in_fresh,
          cache_write: call.cache_write,
          cache_read: call.cache_read,
          output: call.output,
          in_unsplit: 0,
          cache_write_1h: Some(0),
          sessions: Vec::new(),
        })
      })
      .collect::<Result<Vec<UsageRecord>>>()?;
    ledger.record_file_at(HOST, origin, SIGNATURE, &records, CAPTURED_AT)?;
  }
  ledger.close()
}

/// Writes to `output` the usage ledger that the seed home `seed` holds, every call moved into the last Pacific week, and
/// returns the weeks moved. The ledger holds the calls of the data version that the seed's manifest names. A seed
/// without the ledger file is an error: a trial copies a ledger only where the seed has one.
pub fn copy_seed_ledger(seed: &Path, output: &Path) -> Result<i64> {
  if !seed.join(LEDGER_FILE).is_file() {
    bail!("the seed home {} holds no usage ledger", seed.display());
  }
  let data_version = seed_data_version(seed)?;
  let weeks = weeks_to_last_pacific_week()?;
  write_shifted_to(output, weeks, data_version)?;
  Ok(weeks)
}

/// Deletes the seeded calls of the model with no list price from the ledger at `path`, and returns how many rows it
/// deleted. The usage page refuses a last week that holds that model, so a check of the page's layout removes them.
pub fn remove_unpriced_calls(path: &Path) -> Result<usize> {
  let conn = Connection::open(path).with_context(|| format!("opening the ledger at {}", path.display()))?;
  conn.execute("DELETE FROM usage WHERE model = ?1", [UNPRICED_MODEL]).context("deleting the unpriced calls")
}

/// The data version that the seed home's manifest names.
fn seed_data_version(seed: &Path) -> Result<DataVersion> {
  let manifest = Manifest::read(seed)?;
  let version =
    manifest.data_version.with_context(|| format!("the seed home {} names no data version", seed.display()))?;
  DataVersion::from_str(&version, false).map_err(|error| anyhow!("the seed home {}: {error}", seed.display()))
}

/// The whole weeks from the seeded Monday to the Monday of the last Pacific week, the week before the one the server's
/// clock is in. The usage page's weeks are Pacific calendar weeks, so this shift puts the seeded calls where the page
/// reads them.
pub fn weeks_to_last_pacific_week() -> Result<i64> {
  let last = Week::last_before(Timestamp::now())?;
  let days = seeded_week_monday()
    .until(last.monday)
    .context("the days from the seeded week to the last Pacific week")?
    .get_days();
  Ok(i64::from(days / 7))
}

/// The call time `ts` moved by `shift`, in the RFC 3339 form the seeded calls use.
fn shifted(ts: &str, shift: TimeDelta) -> Result<String> {
  let moment = DateTime::parse_from_rfc3339(ts).with_context(|| format!("the seeded call time {ts}"))?;
  Ok((moment + shift).to_rfc3339())
}

#[cfg(test)]
mod tests {
  use std::collections::{BTreeMap, BTreeSet};
  use std::fs;

  use charliebot_core::list_price::{self, TokenCounts};
  use charliebot_usage_page::{Count, LedgerRow};
  use chrono::NaiveDate;

  use super::*;
  use crate::generate::generate;
  use crate::{DataVersion, Language, Shape};

  /// Two generations of one seed write the same manifest and the same ledger bytes. The second one writes into the
  /// path that the first one left empty, so the output path is the same both times.
  #[test]
  #[ignore = "integration"]
  fn two_generations_of_one_seed_write_the_same_manifest_and_ledger() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let home = dir.path().join("home");
    let mut written = Vec::new();
    for _ in 0..2 {
      generate(&home, 1, 1, Shape::Default, Language::Mixed, DataVersion::V16).expect("the version 16 home");
      let manifest = fs::read(home.join("manifest.json")).expect("the manifest is read");
      let ledger = fs::read(home.join(LEDGER_FILE)).expect("the ledger is read");
      written.push((manifest, ledger));
      fs::remove_dir_all(&home).expect("the home is removed");
    }
    assert!(written[0] == written[1], "a second generation of one seed writes other manifest or ledger bytes");
  }

  /// A version 16 home's usage reader returns the seeded rows: each (source, model) sums its calls, and the model with
  /// no published list price is among them.
  #[test]
  #[ignore = "integration"]
  fn the_usage_reader_returns_the_seeded_rows_including_one_model_with_no_list_price() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let home = dir.path().join("home");
    generate(&home, 1, 1, Shape::Default, Language::Mixed, DataVersion::V16).expect("the version 16 home");

    let mut ledger = UsageLedger::open(home.join(LEDGER_FILE)).expect("the ledger opens");
    let rows = ledger.model_rows().expect("the reader returns the rows");

    let mut expected: BTreeMap<(&str, &str), (i64, i64, i64, i64)> = BTreeMap::new();
    for call in &CALLS {
      let sum = expected.entry((call.source, call.model)).or_default();
      sum.0 += 1;
      sum.1 += call.in_fresh;
      sum.2 += call.cache_write;
      sum.3 += call.output;
    }
    let read: BTreeMap<(&str, &str), &LedgerRow> =
      rows.iter().map(|row| ((row.source.as_str(), row.model.as_str()), row)).collect();
    assert_eq!(read.len(), expected.len(), "the reader returns one row per source and model");
    for ((source, model), (calls, in_fresh, cache_write, output)) in &expected {
      let row = read.get(&(*source, *model)).unwrap_or_else(|| panic!("the reader lacks {source} {model}"));
      assert_eq!(row.calls, *calls, "{model} calls");
      assert_eq!(row.in_fresh, Count::Int(*in_fresh), "{model} input");
      assert_eq!(row.cache_write, Count::Int(*cache_write), "{model} cache writes");
      assert_eq!(row.output, Count::Int(*output), "{model} output");
    }

    let unpriced: Vec<&str> =
      rows.iter().map(|row| row.model.as_str()).filter(|model| list_price::lookup(model).is_none()).collect();
    assert_eq!(unpriced, ["synthetic-model-unpriced"], "exactly the synthetic model has no list price");
  }

  /// The version 17 priced calls name at least three models with a list price, fall in the seeded week, and come to one
  /// amount in each of the two widths the usage page's last-week table shows.
  #[test]
  fn the_version_17_priced_calls_fall_in_the_seeded_week_and_span_two_amount_widths() {
    let models: BTreeSet<&str> = PRICED_CALLS.iter().map(|call| call.model).collect();
    assert!(models.len() >= 3, "the priced calls name {models:?}, fewer than three models");
    let monday = NaiveDate::from_ymd_opt(2026, 11, 23).expect("a calendar day");
    let sunday = NaiveDate::from_ymd_opt(2026, 11, 29).expect("a calendar day");
    let mut amounts = Vec::new();
    for call in &PRICED_CALLS {
      let day = DateTime::parse_from_rfc3339(call.ts).expect("the call time").date_naive();
      assert!((monday..=sunday).contains(&day), "{} is dated {day}, outside the seeded week", call.model);
      let price = list_price::lookup(call.model).unwrap_or_else(|| panic!("{} has no list price", call.model));
      let usd = price.usd(TokenCounts {
        input: call.in_fresh as f64,
        cache_read: call.cache_read as f64,
        cache_write: call.cache_write as f64,
        cache_write_1h: 0.0,
        output: call.output as f64,
      });
      amounts.push(usd.expect("the priced categories cover the call"));
    }
    assert!(amounts.iter().any(|usd| (1_000.0..=9_999.99).contains(usd)), "no 9-character amount in {amounts:?}");
    assert!(amounts.iter().any(|usd| (10_000.0..=99_999.99).contains(usd)), "no 10-character amount in {amounts:?}");
  }

  /// A version 17 trial copy holds every version 17 row. The copy takes its data version from the seed's manifest, so
  /// it writes the priced calls too.
  #[test]
  #[ignore = "integration"]
  fn a_version_17_trial_copy_holds_every_version_17_row() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let home = dir.path().join("home");
    generate(&home, 1, 1, Shape::Default, Language::Mixed, DataVersion::V17).expect("the version 17 home");
    let copy = dir.path().join("copy.sqlite3");
    copy_seed_ledger(&home, &copy).expect("the trial copy");

    let seed_rows = read_usage_rows(&home.join(LEDGER_FILE));
    assert_eq!(seed_rows.len(), 6, "five Claude Code models and one Devin model");
    assert_eq!(read_usage_rows(&copy), seed_rows, "the trial copy holds other rows than the version 17 home");
  }

  /// A version 19 ledger holds every other call under the record id it has in version 18, and no call of the model with
  /// no list price. The unpriced call is the only one that version 18 numbers 4, so its absence leaves a gap there.
  #[test]
  fn the_version_19_ledger_leaves_out_the_unpriced_model_and_keeps_the_other_record_ids() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let path = dir.path().join("ledger.sqlite3");
    write_shifted_to(&path, 0, DataVersion::V19).expect("the version 19 ledger");

    let connection = rusqlite::Connection::open(&path).expect("the ledger opens");
    let mut statement = connection.prepare("SELECT record_id FROM usage ORDER BY record_id").expect("the ids query");
    let ids: Vec<String> = statement
      .query_map([], |row| row.get(0))
      .expect("the ids are read")
      .collect::<rusqlite::Result<_>>()
      .expect("ids");
    let expected =
      ["synthetic-0", "synthetic-1", "synthetic-2", "synthetic-3", "synthetic-5", "synthetic-6", "synthetic-7"];
    assert_eq!(ids, expected, "version 19 drops only the unpriced call, and the other calls keep their ids");
  }

  /// The token counts of each (source, model) row of the ledger at `path`. A trial moves the dates, so the rows leave
  /// them out.
  fn read_usage_rows(path: &Path) -> Vec<(String, String, i64, Count, Count, Count, Count)> {
    let mut ledger = UsageLedger::open(path).expect("the ledger opens");
    ledger
      .model_rows()
      .expect("the reader returns the rows")
      .into_iter()
      .map(|row| (row.source, row.model, row.calls, row.in_fresh, row.cache_write, row.cache_read, row.output))
      .collect()
  }
}

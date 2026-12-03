//! The usage ledger that a version 16 home holds: `usage_ledger.sqlite3` at the home's root, beside the sessions. The
//! usage page reads its ledger at `<CHARLIEBOT_HOME>/usage/ledger.sqlite3`, so a trial writes a copy of this ledger
//! there, moved into the last Pacific week (`copy_seed_ledger`).
//!
//! The rows go through the usage feature's own writer (`UsageLedger::record_file_at`), so they hold the shape the capture
//! writes. The writer takes each row's `captured_at` stamp as an argument, and this module passes `CAPTURED_AT`, so one
//! seed gives the same bytes on every run.
//!
//! The rows name the host `HOST`, a synthetic name rather than a machine's host name. The page's last-capture stamp
//! reads the rows of the serving host, so a seeded ledger shows its totals and no capture stamp.

use std::path::Path;

use anyhow::{Context, Result, bail};
use charliebot_registry::usage::{RecordKind, UsageRecord};
use charliebot_usage_page::{UsageLedger, Week};
use chrono::{DateTime, TimeDelta};
use jiff::Timestamp;
use jiff::civil::{Date, date};

/// The file's name at the home's root. A trial writes a shifted copy to `<CHARLIEBOT_HOME>/usage/ledger.sqlite3`
/// (`copy_seed_ledger`).
pub(crate) const LEDGER_FILE: &str = "usage_ledger.sqlite3";
/// The host every seeded row names.
const HOST: &str = "mock-host";
/// The signature of each seeded file. No capture reads it, since no capture runs for `HOST`.
const SIGNATURE: &str = "synthetic-v16";
/// The `captured_at` stamp of every seeded row.
const CAPTURED_AT: &str = "2026-12-03T00:00:00+00:00";

/// The Monday of the seeded week that holds the priced model's 24 November call and the unpriced model's 26 November
/// call. A shift of whole weeks moves this Monday to the Monday of the last Pacific week, which puts both calls in the
/// usage page's last week.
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

/// The seeded calls. The priced models state a cache-write rate, and no call has an unsplit input, so every call of a
/// priced model prices. The unpriced model's calls carry no cache writes.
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
    model: "synthetic-model-unpriced",
    ts: "2026-11-26T20:00:00+00:00",
    in_fresh: 60_000,
    cache_write: 0,
    cache_read: 240_000,
    output: 15_000,
  },
];

/// Writes the usage ledger into `home` as `LEDGER_FILE`. The caller passes a fresh staging directory: a ledger that
/// `home` already holds would take the rows too.
pub(crate) fn write(home: &Path) -> Result<()> {
  write_shifted_to(&home.join(LEDGER_FILE), 0)
}

/// Writes the seeded ledger to `path` with every call moved `weeks` whole weeks later; zero writes the generated
/// home's ledger. The usage page computes its weeks from the server's clock, so a check that runs in another week
/// moves the calls into the week it reads. A shift keeps each call's weekday and time of day.
pub fn write_shifted_to(path: &Path, weeks: i64) -> Result<()> {
  let mut ledger = UsageLedger::open(path)?;
  let shift = TimeDelta::weeks(weeks);
  for (source, origin) in SOURCES {
    let records = CALLS
      .iter()
      .enumerate()
      .filter(|(_, call)| call.source == source)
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
          sessions: Vec::new(),
        })
      })
      .collect::<Result<Vec<UsageRecord>>>()?;
    ledger.record_file_at(HOST, origin, SIGNATURE, &records, CAPTURED_AT)?;
  }
  ledger.close()
}

/// Writes to `output` the usage ledger that the seed home `seed` holds, every call moved into the last Pacific week, and
/// returns the weeks moved. A seed without the ledger file is an error: a trial copies a ledger only where the seed has
/// one.
pub fn copy_seed_ledger(seed: &Path, output: &Path) -> Result<i64> {
  if !seed.join(LEDGER_FILE).is_file() {
    bail!("the seed home {} holds no usage ledger", seed.display());
  }
  let weeks = weeks_to_last_pacific_week()?;
  write_shifted_to(output, weeks)?;
  Ok(weeks)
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
  use std::collections::BTreeMap;
  use std::fs;

  use charliebot_core::list_price;
  use charliebot_usage_page::{Count, LedgerRow};

  use super::*;
  use crate::generate::generate;
  use crate::{DataVersion, Language, Shape};

  /// Two generations of one seed write the same manifest and the same ledger bytes. The second one writes into the
  /// path that the first one left empty, so the output path is the same both times.
  #[test]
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
}

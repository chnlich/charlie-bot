//! The usage page's two curves: total tokens and list-price USD per time bucket, over the last 24 hours and 7 days by
//! hour and the last 30 calendar days by day, all ending at the ledger's last capture. `list_usd::price_page` feeds
//! every counted row to the `Builder`, so the curves count and price rows as the page's windows do. A model that the page's cost rule
//! leaves out of a window (no list price, or input that is not split) is out of every cost bucket of that range.

use std::collections::{BTreeMap, HashMap};

use jiff::tz::TimeZone;
use jiff::{Span, Timestamp};
use serde::{Deserialize, Serialize};

use charliebot_core::instance_zone::zone;

use crate::calendar::Week;
use crate::model_name::{canonical_model, model_leaf};
use crate::record_id::{self, MASTER_PREFIX};

pub(crate) const HOUR_SECONDS: i64 = 3600;

/// Switch order, with the key, duration and whether the unit is a day.
pub(crate) const RANGES: [(&str, usize, bool); 3] =
  [("day", 24, false), ("week", 168, false), ("month", 30, true)];

/// One bucket's figures.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Point {
  pub tokens: i64,
  pub output: i64,
  pub usd: f64,
}

/// One range as the snapshot stores it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Curve {
  /// The bucket borders in epoch seconds, one more than the points. The last one is the last capture.
  pub edges: Vec<i64>,
  /// `None` for a bucket that ends before the first record: the ledger does not know it.
  pub points: Vec<Option<Point>>,
  /// The tokens of each model the cost leaves out for want of a list price.
  pub no_price: BTreeMap<String, i64>,
  /// The tokens of each model the cost leaves out because its input is not split.
  pub unsplit: BTreeMap<String, i64>,
  /// The rows the page lists apart from every cost total.
  pub listed_rows: i64,
  /// The tokens of rows that hold a whole run, which sit in the bucket of the run's one stamp.
  pub whole_tokens: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Curves {
  /// Day, week and month.
  pub ranges: Vec<Curve>,
  /// The earliest record and the ledger's first capture, in epoch seconds. Rows stamped before the first capture come
  /// from the logs that still existed then.
  pub first_record: Option<i64>,
  pub first_capture: Option<i64>,
}

/// What a counted row adds to the cost: its figure, nothing because the page lists it apart, or no price at all.
pub(crate) enum Cost {
  Usd(f64),
  Listed,
  NoPrice,
}

/// The fields of a counted row that a curve reads.
pub(crate) struct CurveRow<'a> {
  pub record_id: &'a str,
  pub model: &'a str,
  pub ts: &'a str,
  pub tokens: i64,
  pub output: i64,
  pub unsplit: bool,
}

struct ModelAcc {
  name: String,
  tokens: i64,
  usd: Vec<f64>,
  no_price: bool,
  unsplit: bool,
}

struct RangeAcc {
  edges: Vec<i64>,
  /// The edges as the UTC text a row's `ts` compares against.
  edge_texts: Vec<String>,
  points: Vec<Point>,
  models: HashMap<usize, ModelAcc>,
  listed_rows: i64,
  whole_tokens: i64,
}

pub(crate) struct Builder {
  ranges: Vec<RangeAcc>,
  /// The earliest of the ranges' first edges, so an older row costs one comparison.
  oldest: String,
  /// A number per model spelling, one number for the spellings the page merges into one row.
  spellings: HashMap<String, usize>,
  canonical: HashMap<String, usize>,
  first_record: Option<String>,
  first_capture: Option<String>,
}

impl Builder {
  /// The empty ranges that end at `end`, the ledger's last capture.
  pub(crate) fn ending(end: Timestamp) -> anyhow::Result<Builder> {
    let zone = zone()?;
    let ranges = RANGES
      .iter()
      .map(|(_, count, daily)| {
        let edges = edges(end, &zone, *count, *daily)?;
        let edge_texts = edges
          .iter()
          .map(|edge| Ok(Week::utc_text(Timestamp::from_second(*edge)?)))
          .collect::<anyhow::Result<Vec<_>>>()?;
        Ok(RangeAcc {
          points: vec![Point::default(); edges.len() - 1],
          edges,
          edge_texts,
          models: HashMap::new(),
          listed_rows: 0,
          whole_tokens: 0,
        })
      })
      .collect::<anyhow::Result<Vec<_>>>()?;
    let oldest = ranges.iter().map(|range| &range.edge_texts[0]).min().cloned().unwrap_or_default();
    Ok(Builder {
      ranges,
      oldest,
      spellings: HashMap::new(),
      canonical: HashMap::new(),
      first_record: None,
      first_capture: None,
    })
  }

  pub(crate) fn captured_at(&mut self, stamp: &str) {
    keep_earliest(&mut self.first_capture, stamp);
  }

  pub(crate) fn add(&mut self, row: &CurveRow, cost: &Cost) {
    keep_earliest(&mut self.first_record, row.ts);
    if row.ts < self.oldest.as_str() {
      return;
    }
    let key = match self.spellings.get(row.model) {
      Some(key) => *key,
      None => {
        let next = self.canonical.len();
        let key = *self.canonical.entry(canonical_model(row.model)).or_insert(next);
        self.spellings.insert(row.model.to_string(), key);
        key
      }
    };
    let whole = record_id::is_whole(row.record_id) || row.record_id.starts_with(MASTER_PREFIX);
    for range in &mut self.ranges {
      let count = range.points.len();
      let above = range.edge_texts.partition_point(|edge| edge.as_str() <= row.ts);
      if above == 0 || above > count {
        continue;
      }
      let bucket = above - 1;
      range.points[bucket].tokens += row.tokens;
      range.points[bucket].output += row.output;
      if whole {
        range.whole_tokens += row.tokens;
      }
      let model = range.models.entry(key).or_insert_with(|| ModelAcc {
        name: model_leaf(row.model).to_string(),
        tokens: 0,
        usd: vec![0.0; count],
        no_price: false,
        unsplit: false,
      });
      model.tokens += row.tokens;
      model.unsplit |= row.unsplit;
      match cost {
        Cost::Usd(usd) => model.usd[bucket] += usd,
        Cost::Listed => range.listed_rows += 1,
        Cost::NoPrice => model.no_price = true,
      }
    }
  }

  pub(crate) fn finish(self) -> anyhow::Result<Curves> {
    let first_record = self.first_record.as_deref().map(epoch_of).transpose()?;
    let first_capture = self.first_capture.as_deref().map(epoch_of).transpose()?;
    let ranges = self
      .ranges
      .into_iter()
      .map(|mut range| {
        let mut no_price = BTreeMap::new();
        let mut unsplit = BTreeMap::new();
        for model in range.models.into_values() {
          if model.no_price {
            *no_price.entry(model.name).or_default() += model.tokens;
          } else if model.unsplit {
            *unsplit.entry(model.name).or_default() += model.tokens;
          } else {
            for (point, usd) in range.points.iter_mut().zip(model.usd) {
              point.usd += usd;
            }
          }
        }
        let points = range
          .points
          .into_iter()
          .enumerate()
          .map(|(bucket, point)| {
            first_record.is_some_and(|first| range.edges[bucket + 1] > first).then_some(point)
          })
          .collect();
        Curve {
          edges: range.edges,
          points,
          no_price,
          unsplit,
          listed_rows: range.listed_rows,
          whole_tokens: range.whole_tokens,
        }
      })
      .collect();
    Ok(Curves { ranges, first_record, first_capture })
  }
}

fn keep_earliest(earliest: &mut Option<String>, stamp: &str) {
  // A stamp with no date names no time.
  if stamp.len() >= 19 && earliest.as_deref().is_none_or(|held| stamp < held) {
    *earliest = Some(stamp.to_string());
  }
}

/// The epoch second of a stored UTC stamp.
fn epoch_of(stamp: &str) -> anyhow::Result<i64> {
  let second = stamp.get(..19).ok_or_else(|| anyhow::anyhow!("short ledger stamp {stamp:?}"))?;
  Ok(format!("{second}Z").parse::<Timestamp>()?.as_second())
}

/// The bucket borders up to `end`. An hourly bucket is one elapsed hour counted back from `end`, so each one is whole.
/// A daily bucket is a calendar day of `zone`, so the last one holds the day of `end` so far.
fn edges(end: Timestamp, zone: &TimeZone, count: usize, daily: bool) -> anyhow::Result<Vec<i64>> {
  let second = end.as_second();
  if !daily {
    return Ok((0..=count as i64).rev().map(|back| second - back * HOUR_SECONDS).collect());
  }
  let today = end.to_zoned(zone.clone()).date();
  let mut edges = Vec::with_capacity(count + 1);
  for back in (0..count as i64).rev() {
    let day = today.checked_sub(Span::new().days(back))?;
    edges.push(day.at(0, 0, 0, 0).to_zoned(zone.clone())?.timestamp().as_second());
  }
  edges.push(second);
  Ok(edges)
}

#[cfg(test)]
mod tests {
  use super::*;

  fn at(stamp: &str) -> Timestamp {
    stamp.parse().expect("a stamp")
  }

  /// One row every ten minutes from before the month up to the capture: every whole bucket holds the same tokens.
  fn steady(capture: &str) -> Curves {
    charliebot_core::instance_zone::install("America/Los_Angeles");
    let end = at(capture);
    let mut builder = Builder::ending(end).expect("the ranges");
    for step in 1..=32 * 24 * 6 {
      let ts =
        Week::utc_text(Timestamp::from_second(end.as_second() - step * 600).expect("a time"));
      let row = CurveRow {
        record_id: "claude:steady",
        model: "claude-sonnet-5",
        ts: &ts,
        tokens: 1,
        output: 1,
        unsplit: false,
      };
      builder.add(&row, &Cost::Usd(1.0));
    }
    builder.finish().expect("the curves")
  }

  fn tokens(curve: &Curve) -> Vec<i64> {
    curve.points.iter().map(|point| point.expect("a known bucket").tokens).collect()
  }

  #[test]
  fn each_hour_is_whole_and_only_the_day_of_the_capture_is_partial() {
    // One minute after the hour, on a whole hour and at midnight, in Pacific standard time.
    for (capture, today) in [
      ("2026-12-29T04:01:00Z", 20 * 6),
      ("2026-12-29T04:00:00Z", 20 * 6),
      ("2026-12-29T08:00:00Z", 0),
    ] {
      let curves = steady(capture);
      let [day, week, month] = &curves.ranges[..] else { panic!("three ranges") };
      assert_eq!(tokens(day), vec![6; 24], "{capture}");
      assert_eq!(tokens(week), vec![6; 168], "{capture}");
      let mut days = vec![24 * 6; 29];
      days.push(today);
      assert_eq!(tokens(month), days, "{capture}");
    }
  }

  #[test]
  fn a_daylight_saving_change_keeps_whole_hours_and_calendar_days() {
    // The capture is a week after each change: the clocks fell back on 2026-11-01 and sprang forward on 2027-03-14.
    for (capture, changed_day_hours) in [("2026-11-08T20:01:00Z", 25), ("2027-03-21T20:01:00Z", 23)]
    {
      let curves = steady(capture);
      let [_, week, month] = &curves.ranges[..] else { panic!("three ranges") };
      assert_eq!(tokens(week), vec![6; 168], "{capture}");
      let days = tokens(month);
      assert_eq!(days.len(), 30);
      assert_eq!(days[22], changed_day_hours * 6, "{capture}");
      assert_eq!(days[21], 24 * 6);
      assert_eq!(days[23], 24 * 6);
    }
  }
}

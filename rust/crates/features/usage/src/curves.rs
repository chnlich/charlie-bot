//! The usage page's two charts: total tokens and list-price USD per time bucket, over the last 24 hours and 7 days by
//! hour, and per calendar day, week and month, all ending at the ledger's last capture. `list_usd::price_page` feeds
//! every counted row to the `Builder`, so the charts count and price rows as the page's windows do. A model with no
//! list price, or no rate for a kind of token it used, is out of the cost of the buckets that hold such a row, and only
//! of those. A row the page lists apart, and a row whose input is not split, adds its lowest price that fits to a sum of
//! its own beside the exact cost. Each bucket also says how much of its cost is free or self-hosted use.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Range;

use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{Span, Timestamp};
use serde::{Deserialize, Serialize};

use charliebot_core::instance_zone::zone;
use charliebot_core::list_price;
use charliebot_core::model_name::{canonical_model, model_leaf};

use crate::calendar::Week;
use crate::record_id::{self, MASTER_PREFIX};

pub(crate) const HOUR_SECONDS: i64 = 3600;

/// The length of one bucket. All but the hour are calendar periods of the instance zone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
  Hour,
  Day,
  Week,
  Month,
}

/// Switch order, with the key, bucket and bucket count.
pub(crate) const RANGES: [(&str, Step, usize); 5] = [
  ("day", Step::Hour, 24),
  ("week", Step::Hour, 168),
  ("daily", Step::Day, 30),
  ("weekly", Step::Week, 26),
  ("monthly", Step::Month, 12),
];

/// One bucket's figures.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Point {
  pub tokens: i64,
  pub output: i64,
  pub usd: f64,
  /// The rows the page lists apart or whose input is not split, each at the lowest price that fits. It is beside `usd`,
  /// not part of it.
  pub floor: f64,
  /// The part of `usd` and `floor` that is free or self-hosted use.
  pub converted: f64,
  /// The part of `converted` that is in `floor`.
  pub converted_floor: f64,
}

/// What one reason leaves out of a range's cost.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct LeftOut {
  /// The tokens of each model left out, in the buckets that leave it out.
  pub models: BTreeMap<String, i64>,
  /// The indices of those buckets, in order.
  pub buckets: Vec<usize>,
}

impl LeftOut {
  fn add(&mut self, bucket: usize, model: &str, tokens: i64) {
    *self.models.entry(model.to_string()).or_default() += tokens;
    if self.buckets.last() != Some(&bucket) {
      self.buckets.push(bucket);
    }
  }
}

/// One range as the snapshot stores it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Curve {
  /// The bucket borders in epoch seconds, one more than the points. The last one is the last capture.
  pub edges: Vec<i64>,
  /// `None` for a bucket that ends before the first record: the ledger does not know it.
  pub points: Vec<Option<Point>>,
  /// Left out of the cost for want of a list price.
  pub no_price: LeftOut,
  /// Left out of the cost because a priced model has no rate for a kind of token, by that kind.
  pub no_rate: BTreeMap<String, LeftOut>,
  /// The models whose free or self-hosted use is in the cost.
  pub converted_models: BTreeSet<String>,
  /// The rows in the points' `floor`.
  pub listed_rows: i64,
  /// The tokens of rows that hold a whole run, which sit in the bucket of the run's one stamp.
  pub whole_tokens: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Curves {
  /// One per entry of `RANGES`.
  pub ranges: Vec<Curve>,
  /// The earliest record and the ledger's first capture, in epoch seconds. Rows stamped before the first capture come
  /// from the logs that still existed then.
  pub first_record: Option<i64>,
  pub first_capture: Option<i64>,
}

/// What a counted row adds to the cost: its figure, its lowest price that fits, or nothing for want of a list price or
/// of the rate for one kind of token.
pub(crate) enum Cost {
  Usd(f64),
  Listed(f64),
  NoPrice,
  NoRate(&'static str),
}

/// The fields of a counted row that a chart reads.
pub(crate) struct CurveRow<'a> {
  pub record_id: &'a str,
  pub model: &'a str,
  pub ts: &'a str,
  pub tokens: i64,
  pub output: i64,
}

/// One model's figures in one fine bucket.
#[derive(Clone, Copy, Default)]
struct Cell {
  tokens: i64,
  usd: f64,
  floor: f64,
  converted: f64,
  converted_floor: f64,
  listed_rows: i64,
  no_price: bool,
  no_rate: Option<&'static str>,
}

#[derive(Clone, Copy, Default)]
struct Bucket {
  tokens: i64,
  output: i64,
  whole_tokens: i64,
}

struct Model {
  name: String,
  /// The name of the spelling whose use is converted, when one is.
  converted_name: Option<String>,
  cells: Vec<Cell>,
}

/// The fine buckets that the ranges add up: the hours of the longest hourly range, or the calendar days of the longest
/// calendar range.
struct Fine {
  edges: Vec<i64>,
  /// The edges as the UTC text a row's `ts` compares against.
  edge_texts: Vec<String>,
  buckets: Vec<Bucket>,
  models: HashMap<usize, Model>,
}

impl Fine {
  fn new(edges: Vec<i64>) -> anyhow::Result<Fine> {
    let edge_texts = edges
      .iter()
      .map(|edge| Ok(Week::utc_text(Timestamp::from_second(*edge)?)))
      .collect::<anyhow::Result<Vec<_>>>()?;
    let buckets = vec![Bucket::default(); edges.len() - 1];
    Ok(Fine { edges, edge_texts, buckets, models: HashMap::new() })
  }

  fn add(&mut self, row: &CurveRow, cost: &Cost, key: usize, whole: bool) {
    let count = self.buckets.len();
    let above = self.edge_texts.partition_point(|edge| edge.as_str() <= row.ts);
    if above == 0 || above > count {
      return;
    }
    let bucket = above - 1;
    let sum = &mut self.buckets[bucket];
    sum.tokens += row.tokens;
    sum.output += row.output;
    if whole {
      sum.whole_tokens += row.tokens;
    }
    let model = self.models.entry(key).or_insert_with(|| Model {
      name: model_leaf(row.model).to_string(),
      converted_name: None,
      cells: vec![Cell::default(); count],
    });
    let cell = &mut model.cells[bucket];
    cell.tokens += row.tokens;
    let converted = list_price::is_converted(row.model);
    if converted && model.converted_name.is_none() {
      model.converted_name = Some(model_leaf(row.model).to_string());
    }
    match cost {
      Cost::Usd(usd) => {
        cell.usd += usd;
        if converted {
          cell.converted += usd;
        }
      }
      Cost::Listed(usd) => {
        cell.floor += usd;
        cell.listed_rows += 1;
        if converted {
          cell.converted += usd;
          cell.converted_floor += usd;
        }
      }
      Cost::NoPrice => cell.no_price = true,
      Cost::NoRate(kind) => cell.no_rate = Some(kind),
    }
  }

  /// The fine buckets that start in `[from, to)`.
  fn within(&self, from: i64, to: i64) -> Range<usize> {
    let starts = &self.edges[..self.buckets.len()];
    starts.partition_point(|start| *start < from)..starts.partition_point(|start| *start < to)
  }

  /// The range of the buckets between `edges`, each of which starts a fine bucket or ends the last one.
  fn curve(&self, edges: Vec<i64>, first_record: Option<i64>) -> Curve {
    let mut models = self.models.values().collect::<Vec<_>>();
    models.sort_by(|a, b| a.name.cmp(&b.name));
    let mut curve = Curve {
      points: Vec::with_capacity(edges.len() - 1),
      edges: Vec::new(),
      no_price: LeftOut::default(),
      no_rate: BTreeMap::new(),
      converted_models: BTreeSet::new(),
      listed_rows: 0,
      whole_tokens: 0,
    };
    for (index, pair) in edges.windows(2).enumerate() {
      let within = self.within(pair[0], pair[1]);
      let mut point = Point::default();
      for bucket in &self.buckets[within.clone()] {
        point.tokens += bucket.tokens;
        point.output += bucket.output;
        curve.whole_tokens += bucket.whole_tokens;
      }
      for model in &models {
        let mut sum = Cell::default();
        for cell in &model.cells[within.clone()] {
          sum.tokens += cell.tokens;
          sum.usd += cell.usd;
          sum.floor += cell.floor;
          sum.converted += cell.converted;
          sum.converted_floor += cell.converted_floor;
          sum.listed_rows += cell.listed_rows;
          sum.no_price |= cell.no_price;
          sum.no_rate = sum.no_rate.or(cell.no_rate);
        }
        if sum.no_price {
          curve.no_price.add(index, &model.name, sum.tokens);
        } else if let Some(kind) = sum.no_rate {
          curve.no_rate.entry(kind.to_string()).or_default().add(index, &model.name, sum.tokens);
        } else {
          point.usd += sum.usd;
          point.floor += sum.floor;
          point.converted += sum.converted;
          point.converted_floor += sum.converted_floor;
          if sum.converted > 0.0
            && let Some(name) = &model.converted_name
          {
            curve.converted_models.insert(name.clone());
          }
          curve.listed_rows += sum.listed_rows;
        }
      }
      curve.points.push(first_record.is_some_and(|first| pair[1] > first).then_some(point));
    }
    curve.edges = edges;
    curve
  }
}

pub(crate) struct Builder {
  /// The borders of each range of `RANGES`.
  ranges: Vec<Vec<i64>>,
  hours: Fine,
  days: Fine,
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
      .map(|(_, step, count)| edges(end, &zone, *step, *count))
      .collect::<anyhow::Result<Vec<_>>>()?;
    let longest = |hourly: bool| {
      RANGES
        .iter()
        .zip(&ranges)
        .filter(|((_, step, _), _)| (*step == Step::Hour) == hourly)
        .map(|(_, edges)| edges)
        .min_by_key(|edges| edges[0])
        .expect("RANGES holds hourly and calendar ranges")
    };
    let hours = Fine::new(longest(true).clone())?;
    let start = Timestamp::from_second(longest(false)[0])?.to_zoned(zone.clone()).date();
    let today = end.to_zoned(zone.clone()).date();
    let mut days = Vec::new();
    let mut day = start;
    while day <= today {
      days.push(midnight(day, &zone)?);
      day = day.tomorrow()?;
    }
    days.push(end.as_second());
    Ok(Builder {
      ranges,
      hours,
      days: Fine::new(days)?,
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
    // The days reach further back than the hours, so an older row costs one comparison.
    if row.ts < self.days.edge_texts[0].as_str() {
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
    self.days.add(row, cost, key, whole);
    if row.ts >= self.hours.edge_texts[0].as_str() {
      self.hours.add(row, cost, key, whole);
    }
  }

  pub(crate) fn finish(self) -> anyhow::Result<Curves> {
    let first_record = self.first_record.as_deref().map(epoch_of).transpose()?;
    let first_capture = self.first_capture.as_deref().map(epoch_of).transpose()?;
    let ranges = RANGES
      .iter()
      .zip(self.ranges)
      .map(|((_, step, _), edges)| {
        let fine = if *step == Step::Hour { &self.hours } else { &self.days };
        fine.curve(edges, first_record)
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

fn midnight(day: Date, zone: &TimeZone) -> anyhow::Result<i64> {
  Ok(day.at(0, 0, 0, 0).to_zoned(zone.clone())?.timestamp().as_second())
}

/// The bucket borders up to `end`. An hourly bucket is one elapsed hour counted back from `end`, so each one is whole.
/// Every other bucket is a calendar period of `zone`, so the last one holds the period of `end` so far.
fn edges(end: Timestamp, zone: &TimeZone, step: Step, count: usize) -> anyhow::Result<Vec<i64>> {
  let second = end.as_second();
  let today = end.to_zoned(zone.clone()).date();
  let current = match step {
    Step::Hour => {
      return Ok((0..=count as i64).rev().map(|back| second - back * HOUR_SECONDS).collect());
    }
    Step::Day => today,
    Step::Week => Week::containing(end)?.monday,
    Step::Month => today.first_of_month(),
  };
  let mut edges = Vec::with_capacity(count + 1);
  for back in (0..count as i64).rev() {
    let span = match step {
      Step::Week => Span::new().weeks(back),
      Step::Month => Span::new().months(back),
      _ => Span::new().days(back),
    };
    edges.push(midnight(current.checked_sub(span)?, zone)?);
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
      let [day, week, month, ..] = &curves.ranges[..] else { panic!("five ranges") };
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
      let [_, week, month, ..] = &curves.ranges[..] else { panic!("five ranges") };
      assert_eq!(tokens(week), vec![6; 168], "{capture}");
      let days = tokens(month);
      assert_eq!(days.len(), 30);
      assert_eq!(days[22], changed_day_hours * 6, "{capture}");
      assert_eq!(days[21], 24 * 6);
      assert_eq!(days[23], 24 * 6);
    }
  }

  /// A ledger of one-token, one-dollar rows, each `(ts, model)`.
  fn built(capture: &str, rows: &[(&str, &str)]) -> Curves {
    charliebot_core::instance_zone::install("America/Los_Angeles");
    let mut builder = Builder::ending(at(capture)).expect("the ranges");
    for (ts, model) in rows {
      let row = CurveRow { record_id: "claude:row", model, ts, tokens: 1, output: 1 };
      builder.add(&row, &Cost::Usd(1.0));
    }
    builder.finish().expect("the curves")
  }

  /// The tokens of the periods the ledger knows.
  fn known(curve: &Curve) -> Vec<i64> {
    curve.points.iter().flatten().map(|point| point.tokens).collect()
  }

  #[test]
  fn a_listed_row_adds_to_its_own_sum_and_reads_at_least_from_one_hundredth() {
    charliebot_core::instance_zone::install("America/Los_Angeles");
    let mut builder = Builder::ending(at("2026-10-20T19:00:00Z")).expect("the ranges");
    let mut add = |ts: &str, cost: Cost| {
      let row =
        CurveRow { record_id: "claude:row", model: "claude-opus-5", ts, tokens: 1, output: 1 };
      builder.add(&row, &cost);
    };
    // A month of listed rows only, one that a missing rate takes the model out of, one under a hundredth, and a part month.
    add("2026-07-10T12:00:00", Cost::Listed(5.0));
    add("2026-08-10T12:00:00", Cost::NoRate("cache write"));
    add("2026-08-11T12:00:00", Cost::Listed(7.0));
    add("2026-09-10T12:00:00", Cost::Usd(1000.0));
    add("2026-09-11T12:00:00", Cost::Listed(1.0));
    add("2026-10-10T12:00:00", Cost::Usd(3.0));
    add("2026-10-11T12:00:00", Cost::Listed(1.0));
    let curves = builder.finish().expect("the curves");
    let monthly = &curves.ranges[4];
    let parts =
      monthly.points.iter().flatten().map(|point| (point.usd, point.floor)).collect::<Vec<_>>();
    assert_eq!(parts, [(0.0, 5.0), (0.0, 0.0), (1000.0, 1.0), (3.0, 1.0)]);
    assert_eq!(monthly.listed_rows, 3);
    let context = crate::curves_view::context(&curves).expect("the context builds");
    assert_eq!(context[4]["usd"], serde_json::json!([5.0, 0.0, 1001.0, 4.0]));
    assert_eq!(context[4]["at_least"], serde_json::json!([true, false, false, true]));
    // 7 of the card's 1010 is under one hundredth.
    assert_eq!(context[4]["usd_total"], "$1.01K");
    // A range without such rows carries no second sum.
    assert!(context[0].get("floor").is_none());
  }

  #[test]
  fn records_that_begin_inside_a_period_and_a_capture_at_a_monday_and_month_midnight() {
    // 2027-02-01 is a Monday; the records begin on Wednesday 2026-12-09.
    let curves = built(
      "2027-02-01T08:00:00Z",
      &[("2026-12-09T20:00:00", "claude-opus-5"), ("2027-01-31T20:00:00", "claude-opus-5")],
    );
    let [.., daily, weekly, monthly] = &curves.ranges[..] else { panic!("five ranges") };
    assert_eq!(known(monthly), [1, 1, 0]);
    assert_eq!(known(weekly), [1, 0, 0, 0, 0, 0, 0, 1, 0]);
    assert_eq!((known(daily).len(), known(daily).iter().sum::<i64>()), (30, 1));
    let context = crate::curves_view::context(&curves).expect("the context builds");
    let marks = |range: usize| context[range]["marks"].clone();
    assert_eq!(marks(4), serde_json::json!(["from 9", null, "so far"]));
    assert_eq!(marks(3)[0], "from Dec 9");
    assert_eq!(marks(3)[8], "so far");
  }

  #[test]
  fn a_ledger_of_one_day_draws_one_bar_per_choice() {
    let curves = built("2026-10-20T19:00:00Z", &[("2026-10-20T17:00:00", "claude-opus-5")]);
    let context = crate::curves_view::context(&curves).expect("the context builds");
    for (range, curve) in curves.ranges.iter().enumerate().skip(2) {
      assert_eq!(known(curve), [1]);
      assert_eq!(context[range]["tokens"], serde_json::json!([1]));
      assert_eq!(context[range]["marks"].as_array().map(Vec::len), Some(1));
    }
  }

  #[test]
  fn weeks_across_a_daylight_saving_change_start_at_local_midnight() {
    // The clocks fell back on 2026-11-01 and sprang forward on 2027-03-14.
    for (capture, hours) in [("2026-11-04T20:00:00Z", 169), ("2027-03-17T20:00:00Z", 167)] {
      let curves = steady(capture);
      let weekly = &curves.ranges[3];
      let count = weekly.points.len();
      assert_eq!(weekly.edges[count - 1] - weekly.edges[count - 2], hours * HOUR_SECONDS);
      assert_eq!(weekly.points[count - 2].expect("a known week").tokens, hours * 6);
    }
  }
}

//! The curves as the page's script draws them: per range its stamps, labels, figures and notes, all as finished text
//! but the plotted numbers. `curves` owns the figures.

use std::collections::BTreeMap;

use jiff::civil::Weekday;
use jiff::tz::TimeZone;
use jiff::{Timestamp, Zoned};
use serde_json::{Value, json};

use charliebot_core::instance_zone::zone;

use crate::count::Count;
use crate::curves::{Curve, Curves, HOUR_SECONDS, Point, RANGES};
use crate::first_screen::compact_usd;
use crate::page_rows::compact;

/// One entry per range, in the order of the page's switch.
pub(crate) fn context(curves: &Curves) -> anyhow::Result<Value> {
  let zone = zone()?;
  let ranges = curves
    .ranges
    .iter()
    .zip(RANGES)
    .map(|(curve, (key, _, daily))| range_context(curves, curve, key, daily, &zone))
    .collect::<anyhow::Result<Vec<_>>>()?;
  Ok(Value::Array(ranges))
}

fn range_context(
  curves: &Curves,
  curve: &Curve,
  key: &str,
  daily: bool,
  zone: &TimeZone,
) -> anyhow::Result<Value> {
  let at = |second: i64| -> anyhow::Result<Zoned> {
    Ok(Timestamp::from_second(second)?.to_zoned(zone.clone()))
  };
  let edges = curve.edges.iter().map(|edge| at(*edge)).collect::<anyhow::Result<Vec<_>>>()?;
  let (start, end) = (&edges[0], &edges[edges.len() - 1]);
  // A range with two offsets repeats or skips a wall hour, so its hours name their offset.
  let two_offsets = edges.iter().any(|edge| edge.offset() != start.offset());
  let mut labels = Vec::with_capacity(curve.points.len());
  let mut ticks = Vec::new();
  for (index, pair) in edges.windows(2).enumerate() {
    let (from, to) = (&pair[0], &pair[1]);
    let day = from.strftime("%a %b %-d").to_string();
    labels.push(if daily {
      if index + 1 == curve.points.len() {
        format!("{day}, so far (to {})", clock(to))
      } else {
        day
      }
    } else if from.offset() != to.offset() {
      format!(
        "{day}, {} {} to {} {}",
        clock(from),
        from.strftime("%Z"),
        clock(to),
        to.strftime("%Z")
      )
    } else {
      let mut hours = if from.strftime("%p").to_string() == to.strftime("%p").to_string() {
        format!("{} to {}", clock(from).trim_end_matches([' ', 'A', 'P', 'M']), clock(to))
      } else {
        format!("{} to {}", clock(from), clock(to))
      };
      if two_offsets {
        hours = format!("{hours} {}", from.strftime("%Z"));
      }
      format!("{day}, {hours}")
    });
    if daily {
      if from.weekday() == Weekday::Monday {
        ticks.push(json!([index, from.strftime("%b %-d").to_string()]));
      }
      continue;
    }
    // A tick marks a round wall hour at its place between the points, which each stand at their bucket's start.
    let into_hour = i64::from(from.minute()) * 60 + i64::from(from.second());
    let lead = (HOUR_SECONDS - into_hour) % HOUR_SECONDS;
    let place = index as f64 + lead as f64 / HOUR_SECONDS as f64;
    if place > (curve.points.len() - 1) as f64 {
      continue;
    }
    let mark = at(from.timestamp().as_second() + lead)?;
    let tick = match key {
      "day" => (mark.hour() % 6 == 0).then(|| clock(&mark)),
      _ => (mark.hour() == 0).then(|| mark.strftime("%a %-d").to_string()),
    };
    if let Some(tick) = tick {
      ticks.push(json!([place, tick]));
    }
  }
  let known = || curve.points.iter().flatten();
  let tokens: i64 = known().map(|point| point.tokens).sum();
  let usd: f64 = known().map(|point| point.usd).sum();
  let moment = |time: &Zoned| format!("{}, {}", time.strftime("%b %-d"), clock(time));
  let span = format!(
    "{} to {} {} \u{b7} by {}",
    if daily { start.strftime("%b %-d").to_string() } else { moment(start) },
    moment(end),
    end.strftime("%Z"),
    if daily { "day" } else { "hour" }
  );
  let share = |part: i64| {
    let percent = part as f64 / tokens.max(1) as f64 * 100.0;
    if percent < 0.1 { "under 0.1%".to_string() } else { format!("{percent:.1}%") }
  };
  let left_out = |models: &BTreeMap<String, i64>, why: &str| {
    (!models.is_empty()).then(|| {
      let names = models.keys().map(String::as_str).collect::<Vec<_>>().join(", ");
      let noun = if models.len() == 1 { "model" } else { "models" };
      format!(
        "Not in the cost: {} {noun} {why} ({names}), {} of the tokens.",
        models.len(),
        share(models.values().sum())
      )
    })
  };
  let mut token_notes = Vec::new();
  if curve.whole_tokens > 0 {
    token_notes.push(format!(
      "{} of the tokens are from runs that report one total, counted in the {} of the run\u{2019}s one time stamp.",
      share(curve.whole_tokens),
      if daily { "day" } else { "hour" }
    ));
  }
  if let Some(first) = curves.first_record
    && curve.edges[0] < first
  {
    token_notes.push(format!(
      "No records before {}; the time before it is left blank.",
      moment(&at(first)?)
    ));
  }
  if let Some(capture) = curves.first_capture
    && curve.edges[0] < capture
  {
    token_notes.push(format!(
      "The ledger\u{2019}s first capture was {}. Earlier figures come from the logs that still existed then and may be \
       short.",
      moment(&at(capture)?)
    ));
  }
  let mut cost_notes: Vec<String> = [
    left_out(&curve.no_price, "without a list price"),
    left_out(&curve.unsplit, "with unsplit input"),
  ]
  .into_iter()
  .flatten()
  .collect();
  if curve.listed_rows > 0 {
    cost_notes.push(format!(
      "Also not in the cost: {} rows the page lists as not counted.",
      compact(Count::Int(curve.listed_rows))
    ));
  }
  let series = |value: fn(&Point) -> Value| {
    curve.points.iter().map(|point| point.as_ref().map_or(Value::Null, value)).collect::<Vec<_>>()
  };
  Ok(json!({
    "key": key,
    "span": span,
    "tokens_total": compact(Count::Int(tokens)),
    "usd_total": compact_usd(usd),
    // The last day is still running, so the page draws its segment dashed.
    "partial": daily,
    "labels": labels,
    "ticks": ticks,
    "tokens": series(|point| json!(point.tokens)),
    "output": series(|point| json!(point.output)),
    "usd": series(|point| json!(point.usd)),
    "token_notes": token_notes,
    "cost_notes": cost_notes,
  }))
}

/// A wall time such as `6 PM` or `6:02 PM`.
fn clock(time: &Zoned) -> String {
  let format = if time.minute() == 0 { "%-I %p" } else { "%-I:%M %p" };
  time.strftime(format).to_string()
}

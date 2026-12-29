//! The two charts as the page's script draws them: per range its stamps, labels, figures and notes, all as finished
//! text but the plotted numbers. `curves` owns the figures. An hourly range draws lines; a calendar range draws one bar
//! per period, and drops the periods that end before the first record. A cost is the exact sum and the `floor` sum
//! together.

use jiff::civil::Weekday;
use jiff::tz::TimeZone;
use jiff::{Timestamp, Zoned};
use serde_json::{Value, json};

use charliebot_core::instance_zone::zone;

use crate::count::Count;
use crate::curves::{Curve, Curves, HOUR_SECONDS, LeftOut, Point, RANGES, Step};
use crate::first_screen::compact_usd;
use crate::page_rows::compact;

/// One entry per range, in the order of the page's switch.
pub(crate) fn context(curves: &Curves) -> anyhow::Result<Value> {
  let zone = zone()?;
  let ranges = curves
    .ranges
    .iter()
    .zip(RANGES)
    .map(|(curve, (key, step, _))| range_context(curves, curve, key, step, &zone))
    .collect::<anyhow::Result<Vec<_>>>()?;
  Ok(Value::Array(ranges))
}

fn range_context(
  curves: &Curves,
  curve: &Curve,
  key: &str,
  step: Step,
  zone: &TimeZone,
) -> anyhow::Result<Value> {
  let at = |second: i64| -> anyhow::Result<Zoned> {
    Ok(Timestamp::from_second(second)?.to_zoned(zone.clone()))
  };
  let edges = curve.edges.iter().map(|edge| at(*edge)).collect::<anyhow::Result<Vec<_>>>()?;
  let end = &edges[edges.len() - 1];
  let bars = step != Step::Hour;
  // The first bucket the page shows: a bar chart drops the periods the ledger does not know.
  let shown =
    if bars { curve.points.iter().take_while(|point| point.is_none()).count() } else { 0 };
  let first_record = curves.first_record.map(at).transpose()?;
  let mut labels = Vec::with_capacity(curve.points.len() - shown);
  let mut ticks = Vec::new();
  // The words under a bar whose period is not whole.
  let mut marks: Vec<Option<String>> = Vec::new();
  if bars {
    for (index, pair) in edges.windows(2).enumerate().skip(shown) {
      let (from, to) = (&pair[0], &pair[1]);
      let mut label = match step {
        Step::Week => format!("Week of {}", from.strftime("%b %-d")),
        Step::Month => from.strftime("%B %Y").to_string(),
        _ => from.strftime("%a %b %-d").to_string(),
      };
      let mut mark = Vec::new();
      if let Some(first) = &first_record
        && first.timestamp() > from.timestamp()
        && first.timestamp() < to.timestamp()
      {
        label = format!("{label}, from {}", first.strftime("%b %-d"));
        let format = if step == Step::Month { "%-d" } else { "%b %-d" };
        mark.push(format!("from {}", first.strftime(format)));
      }
      if index + 1 == curve.points.len() {
        let to = match step {
          Step::Week => format!("{} {}", to.strftime("%a"), clock(to)),
          Step::Month => moment(to),
          _ => clock(to),
        };
        label = format!("{label}, so far (to {to})");
        mark.push("so far".to_string());
      }
      let place = index - shown;
      let tick = match step {
        Step::Week => ((curve.points.len() - 1 - index).is_multiple_of(8))
          .then(|| from.strftime("%b %-d").to_string()),
        Step::Month => Some(from.strftime("%b").to_string()),
        _ => (from.weekday() == Weekday::Monday).then(|| from.strftime("%b %-d").to_string()),
      };
      if let Some(tick) = tick {
        ticks.push(json!([place, tick]));
      }
      labels.push(label);
      marks.push((!mark.is_empty()).then(|| mark.join(", ")));
    }
  } else {
    // A range with two offsets repeats or skips a wall hour, so its hours name their offset.
    let two_offsets = edges.iter().any(|edge| edge.offset() != edges[0].offset());
    for (index, pair) in edges.windows(2).enumerate() {
      let (from, to) = (&pair[0], &pair[1]);
      labels.push(hour_label(from, to, two_offsets));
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
  }
  let known = || curve.points.iter().flatten();
  let tokens: i64 = known().map(|point| point.tokens).sum();
  let floor: f64 = known().map(|point| point.floor).sum();
  let usd: f64 = known().map(|point| point.usd).sum::<f64>() + floor;
  // A bar chart starts where its first bar's records do.
  let start = match edges.get(shown) {
    Some(edge) if bars => {
      first_record.as_ref().filter(|first| first.timestamp() > edge.timestamp()).unwrap_or(edge)
    }
    _ => &edges[0],
  };
  let span = format!(
    "{} to {} {} \u{b7} {}",
    if bars { start.strftime("%b %-d").to_string() } else { moment(start) },
    moment(end),
    end.strftime("%Z"),
    match step {
      Step::Hour => "by hour",
      Step::Day => "one bar per day",
      Step::Week => "one bar per week, from Monday",
      Step::Month => "one bar per month",
    }
  );
  let unit = match step {
    Step::Hour => "hour",
    Step::Day => "day",
    Step::Week => "week",
    Step::Month => "month",
  };
  let share = |part: i64, whole: i64| {
    let percent = part as f64 / whole.max(1) as f64 * 100.0;
    if percent < 0.1 { "under 0.1%".to_string() } else { format!("{percent:.1}%") }
  };
  let left_out = |out: &LeftOut, why: &str| -> Option<String> {
    if out.models.is_empty() {
      return None;
    }
    let names = out.models.keys().map(String::as_str).collect::<Vec<_>>().join(", ");
    let noun = if out.models.len() == 1 { "model" } else { "models" };
    let models = format!("{} {noun} {why} ({names})", out.models.len());
    let part: i64 = out.models.values().sum();
    Some(if bars {
      let of: i64 = out.buckets.iter().filter_map(|i| curve.points[*i]).map(|p| p.tokens).sum();
      let owner = if out.buckets.len() == 1 {
        format!("that {unit}\u{2019}s")
      } else {
        format!("those {unit}s\u{2019}")
      };
      format!(
        "Not in the cost of {}: {models}, {} of {owner} tokens.",
        periods(&out.buckets, &edges, step),
        share(part, of)
      )
    } else {
      format!("Not in the cost: {models}, {} of the tokens.", share(part, tokens))
    })
  };
  let mut token_notes = Vec::new();
  if curve.whole_tokens > 0 {
    token_notes.push(format!(
      "{} of the tokens are from runs that report one total, counted in the {unit} of the run\u{2019}s one time stamp.",
      share(curve.whole_tokens, tokens),
    ));
  }
  // A bar chart says where its records begin under that bar.
  if !bars
    && let Some(first) = &first_record
    && edges[0].timestamp() < first.timestamp()
  {
    token_notes
      .push(format!("No records before {}; the time before it is left blank.", moment(first)));
  }
  if let Some(capture) = curves.first_capture
    && curve.edges.get(shown).is_some_and(|edge| *edge < capture)
  {
    token_notes.push(format!(
      "The ledger\u{2019}s first capture was {}. Earlier figures come from the logs that still existed then and may be \
       short.",
      moment(&at(capture)?)
    ));
  }
  let mut cost_notes: Vec<String> =
    left_out(&curve.no_price, "without a list price").into_iter().collect();
  cost_notes.extend(curve.no_rate.iter().filter_map(|(kind, out)| {
    let kind = kind.replace("cache write", "cache-write");
    left_out(out, &format!("without a published {kind} rate"))
  }));
  if !curve.converted_models.is_empty() {
    let converted: f64 = known().map(|point| point.converted).sum();
    let converted_floor: f64 = known().map(|point| point.converted_floor).sum();
    cost_notes.push(format!(
      "{} of the total is free or self-hosted use, converted at the public price of the same model: {}.",
      marked_usd(converted, converted_floor),
      curve.converted_models.iter().map(String::as_str).collect::<Vec<_>>().join(", ")
    ));
  }
  if curve.listed_rows > 0 {
    let calls = if curve.listed_rows == 1 { "call" } else { "calls" };
    cost_notes.push(format!(
      "At least {} of the total is priced at the lowest price that fits: {} {calls} whose record lacks a price detail.",
      compact_usd(floor),
      compact(Count::Int(curve.listed_rows))
    ));
  }
  let series = |value: fn(&Point) -> Value| {
    curve.points[shown..]
      .iter()
      .map(|point| point.as_ref().map_or(Value::Null, value))
      .collect::<Vec<_>>()
  };
  let mut context = json!({
    "key": key,
    "span": span,
    "tokens_total": compact(Count::Int(tokens)),
    "usd_total": marked_usd(usd, floor),
    "bars": bars,
    "marks": marks,
    "labels": labels,
    "ticks": ticks,
    "tokens": series(|point| json!(point.tokens)),
    "output": series(|point| json!(point.output)),
    "usd": series(|point| json!(point.usd + point.floor)),
    "token_notes": token_notes,
    "cost_notes": cost_notes,
  });
  // A range without such rows carries neither key, and the page draws it as exact.
  if curve.listed_rows > 0 {
    context["floor"] = json!(series(|point| json!(point.floor)));
    context["at_least"] =
      json!(series(|point| json!(reads_at_least(point.usd + point.floor, point.floor))));
  }
  if !curve.converted_models.is_empty() {
    context["converted"] = json!(series(|point| json!(point.converted)));
    context["converted_at_least"] =
      json!(series(|point| json!(reads_at_least(point.converted, point.converted_floor))));
  }
  Ok(context)
}

/// Whether a cost of `usd`, `floor` of it at the lowest price that fits, reads as "at least": from one hundredth of it.
fn reads_at_least(usd: f64, floor: f64) -> bool {
  floor > 0.0 && floor * 100.0 >= usd
}

fn marked_usd(usd: f64, floor: f64) -> String {
  let mark = if reads_at_least(usd, floor) { "\u{2265}" } else { "" };
  format!("{mark}{}", compact_usd(usd))
}

/// The hour `[from, to)` of a line chart, naming its offset where the range holds two.
fn hour_label(from: &Zoned, to: &Zoned, two_offsets: bool) -> String {
  let day = from.strftime("%a %b %-d");
  if from.offset() != to.offset() {
    return format!(
      "{day}, {} {} to {} {}",
      clock(from),
      from.strftime("%Z"),
      clock(to),
      to.strftime("%Z")
    );
  }
  let mut hours = if from.strftime("%p").to_string() == to.strftime("%p").to_string() {
    format!("{} to {}", clock(from).trim_end_matches([' ', 'A', 'P', 'M']), clock(to))
  } else {
    format!("{} to {}", clock(from), clock(to))
  };
  if two_offsets {
    hours = format!("{hours} {}", from.strftime("%Z"));
  }
  format!("{day}, {hours}")
}

/// The periods a note names, short however many they are: each of up to three, else their count and both ends.
fn periods(buckets: &[usize], edges: &[Zoned], step: Step) -> String {
  let format = if step == Step::Month { "%b" } else { "%b %-d" };
  let names = buckets.iter().map(|i| edges[*i].strftime(format).to_string()).collect::<Vec<_>>();
  let (unit, weeks) = match step {
    Step::Week => ("weeks", if names.len() == 1 { "the week of " } else { "the weeks of " }),
    Step::Month => ("months", ""),
    _ => ("days", ""),
  };
  match &names[..] {
    [one] => format!("{weeks}{one}"),
    [a, b] => format!("{weeks}{a} and {b}"),
    [a, b, c] => format!("{weeks}{a}, {b} and {c}"),
    [first, .., last] => format!("{} {unit} between {first} and {last}", names.len()),
    [] => String::new(),
  }
}

/// A day and wall time such as `Dec 28, 9 PM`.
fn moment(time: &Zoned) -> String {
  format!("{}, {}", time.strftime("%b %-d"), clock(time))
}

/// A wall time such as `6 PM` or `6:02 PM`.
fn clock(time: &Zoned) -> String {
  let format = if time.minute() == 0 { "%-I %p" } else { "%-I:%M %p" };
  time.strftime(format).to_string()
}

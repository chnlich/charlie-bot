//! The figures of the usage page's first screen: this week's output to date, its change against the same span of last
//! week, the output of the last 8 calendar weeks, and this week's main models. Every figure comes from the same rows as
//! the tables behind the screen.

use anyhow::Context;
use jiff::Span;
use jiff::civil::Date;
use serde_json::{Value, json};

use crate::count::Count;
use crate::page_rows::{PageRow, compact};
use crate::usd;

/// The models that keep their own share bar. The rest merge into one "other" bar.
const TOP_MODELS: usize = 5;

/// What the first screen shows. `weeks` are the outputs of the calendar weeks, oldest first, the last one the week of
/// `monday` so far. `total` is that week's total tokens, `change` its output's percent change from the same span of the
/// week before (null when that span has none), and `models` its merged rows in output order. `captured` is false until the
/// ledger holds a capture from that week.
pub(crate) struct FirstScreen<'a> {
  pub monday: Date,
  pub weeks: Vec<Count>,
  pub total: Count,
  pub change: Value,
  pub captured: bool,
  pub models: &'a [PageRow],
}

/// The `first` block of the page's context.
pub(crate) fn context(screen: FirstScreen) -> anyhow::Result<Value> {
  let output = *screen.weeks.last().context("the trend holds this week")?;
  // A model with no priceable figure adds nothing, as in the sum row of the week's table.
  let usd: f64 = screen.models.iter().filter_map(|row| usd::price_row(row).usd()).sum();
  Ok(json!({
    "output": compact(output),
    "change": screen.change,
    "captured": screen.captured,
    "total": compact(screen.total),
    "usd": compact_usd(usd),
    "trend": trend(screen.monday, &screen.weeks)?,
    "bars": bars(screen.models, output)?,
  }))
}

/// One column per calendar week, oldest first, the last one this week so far. A column's height is its percent of the
/// tallest week, and its label is the week's Monday.
fn trend(this_monday: Date, outputs: &[Count]) -> anyhow::Result<Vec<Value>> {
  let max = outputs.iter().map(|output| output.as_f64()).fold(0.0, f64::max);
  let mut monday = this_monday.checked_sub(Span::new().weeks(outputs.len() as i64 - 1))?;
  let mut columns = Vec::with_capacity(outputs.len());
  for (index, output) in outputs.iter().enumerate() {
    columns.push(json!({
      "week": monday.strftime("%m-%d").to_string(),
      "output": short(*output),
      "height": if max == 0.0 { 0.0 } else { output.as_f64() / max * 100.0 },
      "partial": index + 1 == outputs.len(),
    }));
    monday = monday.checked_add(Span::new().weeks(1))?;
  }
  Ok(columns)
}

/// The share bars of this week's output: the top models, then the rest as one bar.
fn bars(models: &[PageRow], whole: Count) -> anyhow::Result<Vec<Value>> {
  let bar = |name: String, output: Count, other: bool| {
    let share = if whole.as_f64() == 0.0 { 0.0 } else { output.as_f64() / whole.as_f64() * 100.0 };
    json!({"model": name, "output": compact(output), "share": share, "other": other})
  };
  let (top, rest) = models.split_at(models.len().min(TOP_MODELS));
  let mut bars: Vec<Value> =
    top.iter().map(|row| bar(row.model.clone(), row.output, false)).collect();
  if !rest.is_empty() {
    let output = rest
      .iter()
      .try_fold(Count::Int(0), |sum, row| sum.add(row.output, "other models' output"))?;
    let noun = if rest.len() == 1 { "model" } else { "models" };
    bars.push(bar(format!("Other ({} {noun})", rest.len()), output, true));
  }
  Ok(bars)
}

/// A count in at most three significant digits, such as `4.56M`, `45.6M` or `456M`, so a label fits one of 8 columns on
/// a phone.
fn short(count: Count) -> String {
  let value = count.as_f64();
  for (cut, suffix) in [(1e9, "B"), (1e6, "M"), (1e3, "K")] {
    if value >= cut {
      let scaled = value / cut;
      let digits = if scaled >= 100.0 {
        0
      } else if scaled >= 10.0 {
        1
      } else {
        2
      };
      let text = format!("{scaled:.digits$}");
      let text =
        if digits == 0 { text.as_str() } else { text.trim_end_matches('0').trim_end_matches('.') };
      return format!("{text}{suffix}");
    }
  }
  compact(count)
}

/// A dollar figure in compact form, such as `$12` or `$1.23K`.
pub(crate) fn compact_usd(usd: f64) -> String {
  format!("${}", compact(Count::Real(usd)))
}

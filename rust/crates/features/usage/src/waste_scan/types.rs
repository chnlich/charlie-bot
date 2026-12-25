use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::bail;
use charliebot_core::instance_zone::zone;
use charliebot_core::list_price::{self, TokenCounts};
use charliebot_core::run_kind::RunKind;
use jiff::civil::Date;
use jiff::{Span, Timestamp};
use serde_json::Value;

use crate::calendar::Week;

#[derive(Clone, Debug)]
pub struct ScanOptions {
  pub days: u32,
  pub out: Option<PathBuf>,
  pub baseline: Option<PathBuf>,
  /// Flags each day whose Gemini list cost is above this many USD. `None` flags no day.
  pub gemini_daily_alert_usd: Option<f64>,
}

pub enum ScanOutput {
  Markdown(String),
  Pointer(Value),
}

#[derive(Clone, Debug)]
pub(crate) struct Window {
  pub days: u32,
  pub start: Timestamp,
  pub end: Timestamp,
  pub lookback_start: Timestamp,
  pub start_date: Date,
  pub end_date: Date,
  pub last_date: Date,
  pub dates: Vec<String>,
}

impl Window {
  pub(crate) fn ending_today(days: u32, now: Timestamp) -> anyhow::Result<Self> {
    if days == 0 {
      bail!("--days must be at least 1");
    }
    let zone = zone()?;
    let end_date = now.to_zoned(zone.clone()).date();
    let start_date = end_date.checked_sub(Span::new().days(i64::from(days)))?;
    let last_date = end_date.checked_sub(Span::new().days(1))?;
    let start = start_date.at(0, 0, 0, 0).to_zoned(zone.clone())?.timestamp();
    let end = end_date.at(0, 0, 0, 0).to_zoned(zone)?.timestamp();
    let lookback_start = start.checked_sub(Span::new().hours(25))?;
    let dates = (0..days)
      .map(|offset| {
        start_date.checked_add(Span::new().days(i64::from(offset))).map(|date| date.to_string())
      })
      .collect::<Result<Vec<_>, _>>()?;
    Ok(Self { days, start, end, lookback_start, start_date, end_date, last_date, dates })
  }

  pub(crate) fn date_of(&self, timestamp: Timestamp) -> anyhow::Result<String> {
    Ok(timestamp.to_zoned(zone()?).date().to_string())
  }

  pub(crate) fn start_utc(&self) -> String {
    Week::utc_text(self.start)
  }

  pub(crate) fn end_utc(&self) -> String {
    Week::utc_text(self.end)
  }

  pub(crate) fn lookback_utc(&self) -> String {
    Week::utc_text(self.lookback_start)
  }
}

pub(crate) struct Analysis {
  pub totals: Value,
  pub scheduled: Value,
  pub patterns: Value,
  pub rates: Value,
  pub guardrails: Value,
}

#[derive(Clone)]
pub(crate) struct SessionMeta {
  pub id: String,
  pub parent_id: Option<String>,
  pub profile: String,
  pub task_type: Option<String>,
  pub scheduled: bool,
  pub job_name: Option<String>,
  pub created_at: Option<Timestamp>,
}

#[derive(Clone)]
pub(crate) struct RunMeta {
  pub id: String,
  pub session_id: String,
  pub kind: RunKind,
  pub input_count: usize,
  pub started_at: Option<Timestamp>,
  pub ended_at: Option<Timestamp>,
  pub exit_code: Option<i32>,
  pub retry_of: Option<String>,
  pub review_of: Option<String>,
  pub native_session_id: Option<String>,
  pub directory: PathBuf,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct CostParts {
  pub fresh: f64,
  pub cache_read: f64,
  pub cache_write: f64,
  pub output: f64,
}

impl CostParts {
  pub fn total(self) -> f64 {
    self.fresh + self.cache_read + self.cache_write + self.output
  }
}

#[derive(Clone)]
pub(crate) struct UsageCall {
  pub record_id: String,
  pub call_id: Option<String>,
  pub model: String,
  pub timestamp: Timestamp,
  pub day: String,
  pub counts: TokenCounts,
  pub in_unsplit: f64,
  pub parts: CostParts,
  pub priced: bool,
  pub run_id: Option<String>,
  pub session_id: Option<String>,
  pub role: String,
}

impl UsageCall {
  pub fn usd(&self) -> f64 {
    self.parts.total()
  }

  pub fn is_in_window(&self, window: &Window) -> bool {
    self.timestamp >= window.start && self.timestamp < window.end
  }
}

pub(crate) struct ExtractedData {
  pub calls: Vec<UsageCall>,
  pub runs: BTreeMap<String, RunMeta>,
  pub sessions: BTreeMap<String, SessionMeta>,
}

pub(crate) fn price_parts(
  model: &str,
  tokens: TokenCounts,
  in_unsplit: f64,
  whole: bool,
) -> anyhow::Result<(CostParts, bool)> {
  let Some(price) = list_price::lookup(model) else {
    return Ok((CostParts::default(), false));
  };
  if in_unsplit > 0.0 {
    return Ok((CostParts::default(), true));
  }
  let total = if whole { price.base_usd(tokens)? } else { price.usd(tokens)? };
  let tier = if whole {
    None
  } else {
    price
      .long_prompt
      .as_ref()
      .filter(|tier| tokens.input + tokens.cache_read + tokens.cache_write > tier.above_tokens)
  };
  let input_rate = tier.map_or(price.input, |tier| tier.input);
  let cache_read_rate = tier.map_or(price.cache_read, |tier| tier.cache_read);
  let write_5m_rate = tier.and_then(|tier| tier.cache_write).or(price.cache_write).unwrap_or(0.0);
  let write_1h_rate =
    tier.and_then(|tier| tier.cache_write_1h).or(price.cache_write_1h).unwrap_or(0.0);
  let output_rate = tier.map_or(price.output, |tier| tier.output);
  let write_1h = tokens.cache_write_1h;
  let parts = CostParts {
    fresh: tokens.input * input_rate / 1_000_000.0,
    cache_read: tokens.cache_read * cache_read_rate / 1_000_000.0,
    cache_write: ((tokens.cache_write - write_1h) * write_5m_rate + write_1h * write_1h_rate)
      / 1_000_000.0,
    output: tokens.output * output_rate / 1_000_000.0,
  };
  let delta = (parts.total() - total).abs();
  if delta > 0.000_001_f64.max(total.abs() * 1.0e-9) {
    bail!("the token-kind prices for {model} do not sum to the row price");
  }
  Ok((parts, true))
}

pub(crate) fn run_in_window(run: &RunMeta, window: &Window) -> bool {
  run.started_at.or(run.ended_at).is_some_and(|time| time >= window.start && time < window.end)
}

/// Whether a run's span reaches the window, so its run log can hold a call in it.
pub(crate) fn run_overlaps_window(run: &RunMeta, window: &Window) -> bool {
  let Some(started_at) = run.started_at.or(run.ended_at) else { return false };
  let ended_at = run.ended_at.unwrap_or(window.end);
  started_at < window.end && ended_at >= window.lookback_start
}

pub(crate) fn median(values: &[f64]) -> f64 {
  if values.is_empty() {
    return 0.0;
  }
  let mut sorted = values.to_vec();
  sorted.sort_by(f64::total_cmp);
  let middle = sorted.len() / 2;
  if sorted.len().is_multiple_of(2) {
    (sorted[middle - 1] + sorted[middle]) / 2.0
  } else {
    sorted[middle]
  }
}

pub(crate) fn ratio(numerator: f64, denominator: f64) -> Option<f64> {
  (denominator > 0.0).then_some(numerator / denominator)
}

pub(crate) fn ratio_value(numerator: f64, denominator: f64, metric: &str) -> Option<f64> {
  let multiplier = if metric.contains("per 100") { 100.0 } else { 1.0 };
  ratio(numerator * multiplier, denominator)
}

pub(crate) fn percentage(numerator: f64, denominator: f64) -> f64 {
  ratio(numerator * 100.0, denominator).unwrap_or(0.0)
}

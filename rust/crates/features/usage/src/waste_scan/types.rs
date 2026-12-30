use std::collections::BTreeMap;
#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;

use anyhow::bail;
use charliebot_core::instance_zone::zone;
use charliebot_core::list_price::{self, TokenCounts};
use charliebot_core::run_kind::RunKind;
use jiff::civil::Date;
use jiff::{Span, Timestamp};
use serde_json::Value;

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
  pub start: Timestamp,
  pub end: Timestamp,
  pub lookback_start: Timestamp,
  pub end_date: Date,
  /// The window's calendar days in order, never empty.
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
    let start = start_date.to_zoned(zone.clone())?.timestamp();
    let end = end_date.to_zoned(zone)?.timestamp();
    let lookback_start = start.checked_sub(Span::new().hours(25))?;
    let dates = start_date
      .series(Span::new().days(1))
      .take_while(|date| *date < end_date)
      .map(|date| date.to_string())
      .collect();
    Ok(Self { start, end, lookback_start, end_date, dates })
  }

  pub(crate) fn contains(&self, at: Timestamp) -> bool {
    self.start <= at && at < self.end
  }

  pub(crate) fn date_of(&self, timestamp: Timestamp) -> anyhow::Result<String> {
    Ok(timestamp.to_zoned(zone()?).date().to_string())
  }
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

#[cfg(test)]
impl RunMeta {
  /// A manager turn with one input and no recorded times.
  pub fn for_test(directory: &Path) -> Self {
    Self {
      id: "run".to_string(),
      session_id: "session".to_string(),
      kind: RunKind::ManagerTurn,
      input_count: 1,
      started_at: None,
      ended_at: None,
      exit_code: None,
      retry_of: None,
      review_of: None,
      native_session_id: None,
      directory: directory.to_path_buf(),
    }
  }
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
    window.contains(self.timestamp)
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
  let [fresh, cache_read, cache_write, output] = price.usd_by_kind(tokens, whole)?;
  Ok((CostParts { fresh, cache_read, cache_write, output }, true))
}

/// The list cost of the calls under each key. A call without a key counts under none.
pub(crate) fn costs_by<'a>(
  calls: &[&'a UsageCall],
  key: impl Fn(&'a UsageCall) -> Option<&'a str>,
) -> BTreeMap<&'a str, f64> {
  let mut costs = BTreeMap::new();
  for call in calls {
    if let Some(key) = key(call) {
      *costs.entry(key).or_default() += call.usd();
    }
  }
  costs
}

pub(crate) fn run_in_window(run: &RunMeta, window: &Window) -> bool {
  run.started_at.or(run.ended_at).is_some_and(|at| window.contains(at))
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

pub(crate) fn percentage(numerator: f64, denominator: f64) -> f64 {
  ratio(numerator * 100.0, denominator).unwrap_or(0.0)
}

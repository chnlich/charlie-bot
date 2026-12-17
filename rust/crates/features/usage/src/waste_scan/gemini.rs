//! The Gemini block of a scan's totals: each day's list cost and cache hit rate, the window's total, and, when the scan
//! sets a daily alert, the days whose list cost is above it. A Gemini call is one whose model family is `gemini`. Its
//! hit rate is its cache-read tokens over its whole prompt: cache reads, uncached input and cache writes.

use std::collections::BTreeMap;

use charliebot_core::{list_price, model_id};
use serde::{Deserialize, Serialize};

use super::types::{UsageCall, percentage};

#[derive(Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct GeminiTotals {
  pub daily: Vec<GeminiDay>,
  pub total_list_usd: f64,
  pub overall_hit_rate_pct: f64,
  /// The daily alert in USD. Absent when the scan sets none, and then no day is flagged.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub daily_alert_threshold_usd: Option<f64>,
  pub days_over_threshold: Vec<GeminiAlert>,
}

#[derive(Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct GeminiDay {
  pub date: String,
  pub list_usd: f64,
  pub hit_rate_pct: f64,
  pub neon_usd: f64,
  pub hydrogen_usd: f64,
}

#[derive(Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct GeminiAlert {
  pub date: String,
  pub list_usd: f64,
}

/// The daily alert of a scan, in USD: a finite amount that is not negative.
pub fn check_daily_alert_usd(usd: f64) -> Result<f64, String> {
  if usd.is_finite() && usd >= 0.0 {
    Ok(usd)
  } else {
    Err(format!("the daily alert must be a finite USD amount of 0 or more, got {usd}"))
  }
}

/// The value of `--gemini-daily-alert-usd`: a number that `check_daily_alert_usd` accepts.
pub fn parse_daily_alert_usd(text: &str) -> Result<f64, String> {
  let usd = text.parse::<f64>().map_err(|error| format!("'{text}' is not a number: {error}"))?;
  check_daily_alert_usd(usd)
}

#[derive(Default)]
struct Tally {
  list_usd: f64,
  neon_usd: f64,
  hydrogen_usd: f64,
  cache_read: f64,
  prompt: f64,
}

impl Tally {
  fn add(&mut self, call: &UsageCall) {
    let usd = call.usd();
    self.list_usd += usd;
    // A price row's name ends in its tier, such as `neon` or `hydrogen`.
    match list_price::lookup(&call.model).and_then(|price| price.model.rsplit('-').next()) {
      Some("neon") => self.neon_usd += usd,
      Some("hydrogen") => self.hydrogen_usd += usd,
      _ => {}
    }
    self.cache_read += call.counts.cache_read;
    self.prompt += call.counts.input + call.counts.cache_read + call.counts.cache_write;
  }

  fn hit_rate_pct(&self) -> f64 {
    percentage(self.cache_read, self.prompt)
  }
}

/// The Gemini block for the calls in the window, with one entry per date in `dates`. A `daily_alert_usd` flags each
/// day whose list cost is strictly above it; `None` flags no day.
pub(crate) fn totals(
  calls: &[&UsageCall],
  dates: &[String],
  daily_alert_usd: Option<f64>,
) -> GeminiTotals {
  let mut days: BTreeMap<String, Tally> =
    dates.iter().map(|date| (date.clone(), Tally::default())).collect();
  let mut all = Tally::default();
  for call in calls.iter().filter(|call| model_id::family(Some(call.model.as_str())) == "gemini") {
    days.entry(call.day.clone()).or_default().add(call);
    all.add(call);
  }
  let daily: Vec<GeminiDay> = days
    .iter()
    .map(|(date, tally)| GeminiDay {
      date: date.clone(),
      list_usd: tally.list_usd,
      hit_rate_pct: tally.hit_rate_pct(),
      neon_usd: tally.neon_usd,
      hydrogen_usd: tally.hydrogen_usd,
    })
    .collect();
  let days_over_threshold = daily_alert_usd.map_or_else(Vec::new, |usd| {
    daily
      .iter()
      .filter(|day| day.list_usd > usd)
      .map(|day| GeminiAlert { date: day.date.clone(), list_usd: day.list_usd })
      .collect()
  });
  GeminiTotals {
    daily,
    total_list_usd: all.list_usd,
    overall_hit_rate_pct: all.hit_rate_pct(),
    daily_alert_threshold_usd: daily_alert_usd,
    days_over_threshold,
  }
}

/// The Gemini lines of a scan's `## Totals`: the window's total and breakdown, each day, and the daily alert when the
/// scan sets one.
pub(crate) fn markdown_lines(block: &GeminiTotals) -> Vec<String> {
  let neon: f64 = block.daily.iter().map(|day| day.neon_usd).sum();
  let hydrogen: f64 = block.daily.iter().map(|day| day.hydrogen_usd).sum();
  let days = block
    .daily
    .iter()
    .map(|day| format!("{} USD {:.2} at {:.1}%", day.date, day.list_usd, day.hit_rate_pct))
    .collect::<Vec<_>>()
    .join(", ");
  let mut lines = vec![
    format!(
      "- Gemini, {} days: USD {:.2} list (neon USD {neon:.2}, hydrogen USD {hydrogen:.2}), hit rate {:.2}%.",
      block.daily.len(),
      block.total_list_usd,
      block.overall_hit_rate_pct
    ),
    format!("- Gemini per day: {days}."),
  ];
  if let Some(usd) = block.daily_alert_threshold_usd {
    let alert = if block.days_over_threshold.is_empty() {
      "none".to_string()
    } else {
      block
        .days_over_threshold
        .iter()
        .map(|day| format!("{} USD {:.2}", day.date, day.list_usd))
        .collect::<Vec<_>>()
        .join(", ")
    };
    lines.push(format!("- Gemini daily alert (>USD {usd:.2}): {alert}"));
  }
  lines
}

#[cfg(test)]
mod tests {
  use charliebot_core::list_price::TokenCounts;
  use jiff::Timestamp;

  use super::*;
  use crate::waste_scan::types::CostParts;

  const DATES: [&str; 2] = ["2026-12-10", "2026-12-11"];

  fn dates() -> Vec<String> {
    DATES.iter().map(|date| date.to_string()).collect()
  }

  fn call(day: &str, model: &str, counts: TokenCounts, usd: f64) -> UsageCall {
    UsageCall {
      record_id: format!("r-{day}-{model}"),
      call_id: None,
      model: model.to_string(),
      timestamp: "2026-12-10T12:00:00Z".parse::<Timestamp>().unwrap(),
      day: day.to_string(),
      counts,
      in_unsplit: 0.0,
      parts: CostParts { fresh: usd, ..Default::default() },
      priced: true,
      run_id: None,
      session_id: None,
      role: "main".to_string(),
    }
  }

  #[test]
  fn each_day_sums_gemini_list_cost_with_its_neon_and_hydrogen_parts_and_hit_rate() {
    let neon = call(
      "2026-12-10",
      "gemini-4-neon",
      TokenCounts { input: 100.0, cache_read: 300.0, ..Default::default() },
      1.75,
    );
    let hydrogen = call(
      "2026-12-10",
      "gemini-4-hydrogen",
      TokenCounts { input: 100.0, cache_write: 100.0, ..Default::default() },
      2.0,
    );
    let claude =
      call("2026-12-11", "claude-haiku-5-5", TokenCounts { input: 1.0, ..Default::default() }, 5.0);
    let block = totals(&[&neon, &hydrogen, &claude], &dates(), None);
    assert_eq!(block.daily.len(), 2);
    let first = &block.daily[0];
    assert_eq!(
      (first.date.as_str(), first.list_usd, first.neon_usd, first.hydrogen_usd),
      ("2026-12-10", 3.75, 1.75, 2.0)
    );
    // 300 cache-read tokens of a 600-token prompt.
    assert_eq!(first.hit_rate_pct, 50.0);
    // A day with no Gemini call has no cost and no hit rate, and the Claude call stays out.
    let second = &block.daily[1];
    assert_eq!((second.list_usd, second.hit_rate_pct), (0.0, 0.0));
    assert_eq!(block.total_list_usd, 3.75);
    assert_eq!(block.overall_hit_rate_pct, 50.0);
  }

  #[test]
  fn a_day_above_the_alert_is_flagged_and_one_at_it_is_not() {
    let at = call("2026-12-10", "gemini-4-neon", TokenCounts::default(), 100.0);
    let over = call("2026-12-11", "gemini-4-hydrogen", TokenCounts::default(), 250.5);
    let block = totals(&[&at, &over], &dates(), Some(100.0));
    assert_eq!(block.daily_alert_threshold_usd, Some(100.0));
    assert_eq!(
      block.days_over_threshold,
      [GeminiAlert { date: "2026-12-11".into(), list_usd: 250.5 }]
    );
    assert!(markdown_lines(&block)[2].contains("2026-12-11"));
  }

  #[test]
  fn without_an_alert_no_day_is_flagged_and_no_alert_line_is_rendered() {
    let over = call("2026-12-11", "gemini-4-hydrogen", TokenCounts::default(), 900.0);
    let block = totals(&[&over], &dates(), None);
    assert_eq!(block.daily_alert_threshold_usd, None);
    assert!(block.days_over_threshold.is_empty());
    let lines = markdown_lines(&block);
    assert_eq!(lines.len(), 2);
    assert!(lines.iter().all(|line| !line.contains("daily alert")));
    let value = serde_json::to_value(&block).unwrap();
    assert!(value.get("daily_alert_threshold_usd").is_none());
  }

  #[test]
  fn the_block_round_trips_through_json_and_renders_three_lines_with_an_alert() {
    let neon = call(
      "2026-12-10",
      "gemini-4-neon",
      TokenCounts { input: 100.0, cache_read: 300.0, ..Default::default() },
      1.75,
    );
    let block = totals(&[&neon], &dates(), Some(100.0));
    let value = serde_json::to_value(&block).unwrap();
    let back: GeminiTotals = serde_json::from_value(value).unwrap();
    assert_eq!(back, block);
    assert_eq!(markdown_lines(&back).len(), 3);
  }

  #[test]
  fn the_daily_alert_accepts_finite_amounts_of_zero_or_more_only() {
    assert_eq!(check_daily_alert_usd(0.0), Ok(0.0));
    assert_eq!(parse_daily_alert_usd("100"), Ok(100.0));
    assert!(parse_daily_alert_usd("-1").is_err());
    assert!(parse_daily_alert_usd("NaN").is_err());
    assert!(parse_daily_alert_usd("inf").is_err());
    assert!(parse_daily_alert_usd("ten").is_err());
  }
}

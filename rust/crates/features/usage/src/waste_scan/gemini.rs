//! The Gemini block of a scan's totals: each day's list cost and cache hit rate, the window's total, and the days whose
//! list cost is above the daily alert. A Gemini call is one whose model family is `gemini`. Its hit rate is its
//! cache-read tokens over its whole prompt: cache reads, uncached input and cache writes.

use std::collections::BTreeMap;

use charliebot_core::{list_price, model_id};
use serde::{Deserialize, Serialize};

use super::types::{UsageCall, percentage};

/// A day whose Gemini list cost is above this many USD is flagged.
const DAILY_ALERT_USD: f64 = 250.0;

#[derive(Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct GeminiTotals {
  pub daily: Vec<GeminiDay>,
  pub total_list_usd: f64,
  pub overall_hit_rate_pct: f64,
  pub daily_alert_threshold_usd: f64,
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

/// The Gemini block for the calls in the window, with one entry per date in `dates`.
pub(crate) fn totals(calls: &[&UsageCall], dates: &[String]) -> GeminiTotals {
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
  let days_over_threshold = daily
    .iter()
    .filter(|day| day.list_usd > DAILY_ALERT_USD)
    .map(|day| GeminiAlert { date: day.date.clone(), list_usd: day.list_usd })
    .collect();
  GeminiTotals {
    daily,
    total_list_usd: all.list_usd,
    overall_hit_rate_pct: all.hit_rate_pct(),
    daily_alert_threshold_usd: DAILY_ALERT_USD,
    days_over_threshold,
  }
}

/// The three Gemini lines of a scan's `## Totals`: the window's total and breakdown, each day, and the daily alert.
pub(crate) fn markdown_lines(block: &GeminiTotals) -> Vec<String> {
  let neon: f64 = block.daily.iter().map(|day| day.neon_usd).sum();
  let hydrogen: f64 = block.daily.iter().map(|day| day.hydrogen_usd).sum();
  let days = block
    .daily
    .iter()
    .map(|day| format!("{} USD {:.2} at {:.1}%", day.date, day.list_usd, day.hit_rate_pct))
    .collect::<Vec<_>>()
    .join(", ");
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
  vec![
    format!(
      "- Gemini, {} days: USD {:.2} list (neon USD {neon:.2}, hydrogen USD {hydrogen:.2}), hit rate {:.2}%.",
      block.daily.len(),
      block.total_list_usd,
      block.overall_hit_rate_pct
    ),
    format!("- Gemini per day: {days}."),
    format!("- Gemini daily alert (>${DAILY_ALERT_USD:.0}): {alert}"),
  ]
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
    let block = totals(&[&neon, &hydrogen, &claude], &dates());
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
    let at = call("2026-12-10", "gemini-4-neon", TokenCounts::default(), 250.0);
    let over = call("2026-12-11", "gemini-4-hydrogen", TokenCounts::default(), 250.5);
    let block = totals(&[&at, &over], &dates());
    assert_eq!(block.daily_alert_threshold_usd, 250.0);
    assert_eq!(
      block.days_over_threshold,
      [GeminiAlert { date: "2026-12-11".into(), list_usd: 250.5 }]
    );
    assert!(markdown_lines(&block)[2].contains("2026-12-11"));
  }

  #[test]
  fn the_block_round_trips_through_json_and_renders_three_lines() {
    let neon = call(
      "2026-12-10",
      "gemini-4-neon",
      TokenCounts { input: 100.0, cache_read: 300.0, ..Default::default() },
      1.75,
    );
    let block = totals(&[&neon], &dates());
    let value = serde_json::to_value(&block).unwrap();
    let back: GeminiTotals = serde_json::from_value(value).unwrap();
    assert_eq!(back, block);
    assert_eq!(markdown_lines(&back).len(), 3);
  }
}

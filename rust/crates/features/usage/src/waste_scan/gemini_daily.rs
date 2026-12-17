//! The zero-model daily Gemini alert: the prior full day's Gemini list cost in the instance zone, against a configured
//! threshold. It reads the ledger's one-day window and the session metadata that `extract` reads; it runs no model
//! call, no run-log scan and no transcript scan.

use std::path::Path;

use jiff::Timestamp;

use super::types::{UsageCall, Window};
use super::{extract, gemini};

/// The alert text when the prior day's Gemini list cost is above `threshold_usd`, or `None` when it is at or below it.
pub fn daily_alert(
  home: &Path,
  now: Timestamp,
  threshold_usd: f64,
) -> anyhow::Result<Option<String>> {
  let window = Window::ending_today(1, now)?;
  let data = extract::extract(home, &window)?;
  Ok(alert_for(&data.calls, &window, threshold_usd))
}

fn alert_for(calls: &[UsageCall], window: &Window, threshold_usd: f64) -> Option<String> {
  let in_window = calls.iter().filter(|call| call.is_in_window(window)).collect::<Vec<_>>();
  let block = gemini::totals(&in_window, &window.dates, Some(threshold_usd));
  let day = block.daily.first().expect("a one-day window has one day");
  if block.days_over_threshold.is_empty() {
    tracing::info!(
      date = %day.date,
      list_usd = day.list_usd,
      hit_rate_pct = day.hit_rate_pct,
      threshold_usd,
      "gemini_daily_alert_under_threshold"
    );
    return None;
  }
  let zone = charliebot_core::instance_zone::current();
  Some(format!(
    "Gemini list spend for {} ({zone}) was USD {:.2} (neon USD {:.2}, hydrogen USD {:.2}), above the daily alert of \
     USD {threshold_usd:.2}. Cache hit rate {:.1}%.",
    day.date, day.list_usd, day.neon_usd, day.hydrogen_usd, day.hit_rate_pct
  ))
}

#[cfg(test)]
mod tests {
  use charliebot_core::list_price::TokenCounts;

  use super::*;
  use crate::waste_scan::types::CostParts;

  const NOW: &str = "2026-12-16T12:00:00Z";

  fn window() -> Window {
    charliebot_core::instance_zone::install("America/Los_Angeles");
    Window::ending_today(1, NOW.parse().expect("the instant parses")).expect("the window is built")
  }

  fn gemini_call(usd: f64, cache_read: f64) -> UsageCall {
    UsageCall {
      record_id: "r-1".to_string(),
      call_id: None,
      model: "gemini-4-hydrogen".to_string(),
      timestamp: "2026-12-15T12:00:00Z".parse().expect("the instant parses"),
      day: "2026-12-15".to_string(),
      counts: TokenCounts { input: 100.0, cache_read, ..Default::default() },
      in_unsplit: 0.0,
      parts: CostParts { fresh: usd, ..Default::default() },
      priced: true,
      run_id: None,
      session_id: None,
      role: "main".to_string(),
    }
  }

  #[test]
  fn a_day_at_or_below_the_threshold_posts_nothing() {
    let calls = [gemini_call(100.0, 0.0)];
    assert_eq!(alert_for(&calls, &window(), 100.0), None);
    assert_eq!(alert_for(&[], &window(), 100.0), None);
  }

  #[test]
  fn a_day_above_the_threshold_names_the_date_spend_breakdown_hit_rate_and_threshold() {
    let calls = [gemini_call(260.5, 300.0)];
    let alert = alert_for(&calls, &window(), 100.0).expect("the day is over the threshold");
    assert!(alert.contains("2026-12-15 (America/Los_Angeles)"), "{alert}");
    assert!(alert.contains("USD 260.50"), "{alert}");
    assert!(alert.contains("hydrogen USD 260.50"), "{alert}");
    assert!(alert.contains("75.0%"), "{alert}");
    assert!(alert.contains("USD 100.00"), "{alert}");
  }

  #[test]
  fn a_call_outside_the_prior_day_is_not_counted() {
    let mut call = gemini_call(900.0, 0.0);
    call.timestamp = "2026-12-16T12:00:00Z".parse().expect("the instant parses");
    assert_eq!(alert_for(&[call], &window(), 100.0), None);
  }
}

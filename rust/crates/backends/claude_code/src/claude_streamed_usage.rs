//! Converts Claude's streamed rate-limit event into the usage windows shared by the account selector.

use charliebot_core::event_types::{RATE_LIMIT_RESETS_AT, RATE_LIMIT_TYPE};
use charliebot_registry::account_usage::QuotaWindowReading;
use charliebot_registry::usage::{self, FIVE_HOUR_WINDOW_MINUTES, WEEKLY_WINDOW_MINUTES};
use charliebot_store::metadata::UtcDateTime;
use serde_json::Value;

use super::time_stamps;

/// The scope a window without its own one holds: the login's whole account.
const ALL_MODELS: &str = "*";

pub(super) fn event_windows(info: &Value) -> Vec<QuotaWindowReading> {
  let Some(windows) = info.get("unifiedWindows").and_then(Value::as_object) else { return Vec::new() };
  let root_reset = info.get(RATE_LIMIT_RESETS_AT).and_then(streamed_reset);
  let reset_name =
    info.get(RATE_LIMIT_TYPE).and_then(Value::as_str).filter(|name| windows.contains_key(*name)).or_else(|| {
      windows
        .iter()
        .filter_map(|(name, window)| {
          window.get("utilization").and_then(Value::as_f64).map(|value| (name, window, value))
        })
        .max_by(|(_, left, left_util), (_, right, right_util)| {
          left_util
            .total_cmp(right_util)
            .then_with(|| event_window_minutes("", left).cmp(&event_window_minutes("", right)))
        })
        .map(|(name, _, _)| name.as_str())
    });
  windows
    .iter()
    .filter_map(|(name, window)| {
      let utilization = window.get("utilization").and_then(Value::as_f64)?;
      let resets_at = window
        .get("resetsAt")
        .or_else(|| window.get("resets_at"))
        .and_then(streamed_reset)
        .or_else(|| (reset_name == Some(name.as_str())).then_some(root_reset).flatten());
      let scope = window
        .get("scope")
        .or_else(|| window.get(usage::PANEL_SCOPE_LABEL))
        .and_then(Value::as_str)
        .filter(|scope| !scope.is_empty())
        .map_or_else(|| ALL_MODELS.to_string(), str::to_lowercase);
      Some(QuotaWindowReading { utilization, resets_at, window_minutes: event_window_minutes(name, window), scope })
    })
    .collect()
}

fn event_window_minutes(name: &str, window: &Value) -> Option<u32> {
  window
    .get(usage::PANEL_WINDOW_MINUTES)
    .and_then(Value::as_u64)
    .and_then(|minutes| u32::try_from(minutes).ok())
    .or_else(|| match name {
      "five_hour" => Some(u32::try_from(FIVE_HOUR_WINDOW_MINUTES).expect("five-hour window fits")),
      "seven_day" => Some(u32::try_from(WEEKLY_WINDOW_MINUTES).expect("weekly window fits")),
      _ => None,
    })
}

fn streamed_reset(value: &Value) -> Option<UtcDateTime> {
  value
    .as_f64()
    .map(time_stamps::unix_seconds)
    .or_else(|| value.as_str().and_then(|text| UtcDateTime::parse(text).ok()))
}

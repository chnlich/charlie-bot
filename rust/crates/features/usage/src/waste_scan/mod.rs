//! A read-only scan of usage rows and run logs. The window is the last `days` complete calendar dates. Tool-output cost
//! estimates use the measured 0.541 tokens per character and carry those tokens through later calls in one context: the
//! first of those calls writes them to the cache, the others read them.

mod attribution;
mod extract;
mod gemini;
mod gemini_daily;
mod patterns;
mod report;
mod run_logs;
mod scheduled;
mod shell_code;
mod types;

use std::path::Path;

use anyhow::Context;
use charliebot_core::run_token::SESSION_ID_ENV;
use jiff::Timestamp;
use serde_json::Value;

pub use gemini::{check_daily_alert_usd, parse_daily_alert_usd};
pub use gemini_daily::daily_alert as gemini_daily_alert;
use types::Window;
pub use types::{ScanOptions, ScanOutput};

pub fn scan_window(home: &Path, options: &ScanOptions) -> anyhow::Result<ScanOutput> {
  let window = Window::ending_today(options.days, Timestamp::now())?;
  let data = extract::extract(home, &window)?;
  let overlapping =
    data.runs.values().filter(|run| types::run_overlaps_window(run, &window)).collect::<Vec<_>>();
  let logs = run_logs::scan_runs(&overlapping)?;
  let caller_session = std::env::var(SESSION_ID_ENV).ok();
  let mut snapshot = patterns::analyze(
    &data,
    &logs,
    &window,
    caller_session.as_deref(),
    options.gemini_daily_alert_usd,
  )?;
  if let Some(path) = &options.baseline {
    let bytes =
      std::fs::read(path).with_context(|| format!("reading baseline {}", path.display()))?;
    let baseline = serde_json::from_slice::<Value>(&bytes)
      .with_context(|| format!("parsing baseline {}", path.display()))?;
    snapshot["baseline_diff"] =
      report::compare(&baseline, &snapshot["rates"], &snapshot["guardrails"])?;
  }
  let markdown = report::markdown(&snapshot)?;
  match &options.out {
    Some(directory) => {
      std::fs::create_dir_all(directory)
        .with_context(|| format!("creating scan output directory {}", directory.display()))?;
      let date = window.end_date.to_string();
      let json_path = directory.join(format!("scan_{date}.json"));
      let markdown_path = directory.join(format!("scan_{date}.md"));
      let json_bytes = serde_json::to_vec_pretty(&snapshot)?;
      std::fs::write(&json_path, json_bytes)
        .with_context(|| format!("writing {}", json_path.display()))?;
      std::fs::write(&markdown_path, &markdown)
        .with_context(|| format!("writing {}", markdown_path.display()))?;
      Ok(ScanOutput::Pointer(serde_json::json!({
        "window": { "start": window.dates.first(), "end_exclusive": date },
        "json": json_path,
        "markdown": markdown_path,
        "list_usd": snapshot["totals"]["list_usd"],
        "calls": snapshot["totals"]["calls"],
      })))
    }
    None => Ok(ScanOutput::Markdown(markdown)),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn window_contains_full_zone_days_and_uses_dst_boundaries() {
    charliebot_core::instance_zone::install("America/Los_Angeles");
    let now: Timestamp = "2026-03-10T12:00:00Z".parse().expect("the instant parses");
    let window = Window::ending_today(7, now).expect("the window is built");
    assert_eq!(window.dates[0], "2026-03-03");
    assert_eq!(window.end_date.to_string(), "2026-03-10");
    assert_eq!(window.dates.len(), 7);
    assert_eq!(window.end.as_second() - window.start.as_second(), 601_200);
    assert!(Window::ending_today(0, now).is_err());
  }
}

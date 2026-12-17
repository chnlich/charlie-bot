//! The `gemini_daily_alert` scheduled handler: each fire checks the prior full day's Gemini list cost, in the instance
//! zone, against the task's `handler_args.gemini_daily_alert_usd`. It makes no model call. A day at or below the
//! threshold returns an empty summary, which posts nothing to the bound session.

use std::sync::Arc;

use anyhow::{Context, anyhow};
use charliebot_services::hooks::FeatureContext;
use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use jiff::Timestamp;
use serde_json::{Map, Value};

use crate::waste_scan::{check_daily_alert_usd, gemini_daily_alert};

const THRESHOLD_ARG: &str = "gemini_daily_alert_usd";

pub fn run_gemini_daily_alert(
  context: Arc<FeatureContext>,
  args: Map<String, Value>,
) -> BoxFuture<'static, anyhow::Result<String>> {
  async move {
    let threshold_usd = threshold_from_args(&args)?;
    let config = context.config.get()?;
    let home = config.charliebot_home.clone();
    let alert = tokio::task::spawn_blocking(move || {
      gemini_daily_alert(&home, Timestamp::now(), threshold_usd)
    })
    .await??;
    Ok(alert.unwrap_or_default())
  }
  .boxed()
}

fn threshold_from_args(args: &Map<String, Value>) -> anyhow::Result<f64> {
  let value = args.get(THRESHOLD_ARG).with_context(|| {
    format!("gemini_daily_alert needs handler_args.{THRESHOLD_ARG}; the task sets no threshold")
  })?;
  let usd = value
    .as_f64()
    .ok_or_else(|| anyhow!("handler_args.{THRESHOLD_ARG} must be a number of USD, got {value}"))?;
  check_daily_alert_usd(usd).map_err(|reason| anyhow!("handler_args.{THRESHOLD_ARG}: {reason}"))
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;

  #[test]
  fn the_threshold_comes_only_from_the_task_args() {
    let missing = threshold_from_args(&Map::new()).expect_err("no threshold is configured");
    assert!(missing.to_string().contains("handler_args.gemini_daily_alert_usd"), "{missing}");
    let text = json!({THRESHOLD_ARG: "250"}).as_object().unwrap().clone();
    assert!(threshold_from_args(&text).is_err());
    let negative = json!({THRESHOLD_ARG: -1}).as_object().unwrap().clone();
    assert!(threshold_from_args(&negative).is_err());
    let set = json!({THRESHOLD_ARG: 123.5}).as_object().unwrap().clone();
    assert_eq!(threshold_from_args(&set).expect("the threshold parses"), 123.5);
  }
}

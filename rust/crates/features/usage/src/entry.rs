//! The usage package's registrations: the routers, the ext-usage service and its first-paint template global, the home
//! card, the scheduled handlers and the backend ids check.

use std::sync::Arc;

use charliebot_services::hooks::FeatureContext;
use charliebot_services::pages::HomeCard;
use charliebot_services::{HookError, RuntimeHooks};
use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value};

use crate::capture::capture_into_default_ledger;
use crate::page_snapshot_service::PageSnapshotRefresh;
use crate::poller::ExtUsagePoller;
use crate::{api, backend_ids, gemini_daily_alert, initial_strip, page};

/// `register`: the `/api` router of `ext_usage`, the page router, the live `ext_usage_initial` template global, the
/// `ext_usage` and `usage_page_snapshot` services in phase Ready, the home card, the `usage_ledger` and `gemini_daily_alert`
/// scheduled handlers, then the `backend_ids` startup check.
pub fn register(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.router(api::routes, api::matches)?;
  registry.router(page::routes, page::matches)?;
  registry.template_global("ext_usage_initial", initial_strip::ext_usage_initial)?;
  registry.service(Arc::new(ExtUsagePoller::default()))?;
  registry.service(Arc::new(PageSnapshotRefresh))?;
  registry.home_card(HomeCard {
    name: "Token usage by model",
    url: "/token-usage",
    description: "Tokens per model across every agent log on this host.",
  })?;
  registry.scheduled_handler("usage_ledger", run_usage_ledger)?;
  registry.scheduled_handler("gemini_daily_alert", gemini_daily_alert::run_gemini_daily_alert)?;
  registry.startup_check("backend_ids", backend_ids::check_backend_ids)
}

#[cfg(test)]
#[path = "entry_tests.rs"]
mod tests;

fn run_usage_ledger(
  context: Arc<FeatureContext>,
  _args: Map<String, Value>,
) -> BoxFuture<'static, anyhow::Result<String>> {
  async move {
    let context_for_capture = Arc::clone(&context);
    let written = tokio::task::spawn_blocking(move || {
      let config = context_for_capture.config.get()?;
      capture_into_default_ledger(config.as_ref(), context_for_capture.hooks.as_ref())
    })
    .await??;
    let summary = written
      .iter()
      .map(|(source, count)| format!("{source} {count}"))
      .collect::<Vec<_>>()
      .join("; ");
    let sources = written
      .iter()
      .map(|(source, count)| (source.clone(), Value::from(*count)))
      .collect::<Map<_, _>>();
    tracing::info!(sources = ?sources, "usage_ledger_handler_done");
    Ok(summary)
  }
  .boxed()
}

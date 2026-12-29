//! The server reads the operator's decision from the session before the platform compares it with the card.

use std::sync::Arc;

use charliebot_agents::backend_pool::BackendPool;
use charliebot_agents::cli_host::CliHost;
use charliebot_services::FeatureContext;
use charliebot_tasks::cold_read_draft_card::read_decision;
use serde_json::Value;

pub async fn read(
  features: &FeatureContext,
  pool: &Arc<BackendPool>,
  body: &str,
  request: Value,
) -> Result<String, String> {
  let services = &features.services;
  let host = CliHost {
    cfg: (*features.config.get().map_err(|error| error.to_string())?).clone(),
    registry: Arc::clone(&features.hooks),
    repo_root: (*services.repo_root).clone(),
    base_env: (*services.agent_base).clone(),
    pool: Arc::clone(pool),
    startup_stop: services.startup_stop.clone(),
  };
  let body = body.to_string();
  tokio::task::spawn_blocking(move || read_decision(&host, &body, &request))
    .await
    .map_err(|error| format!("the cold read could not run: {error}"))?
}

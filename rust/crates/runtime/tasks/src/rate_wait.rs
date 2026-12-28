//! The cooling of a member whose run waits out a rate limit on its own session. The run goes on, so no failed run
//! records the member out; the wait's log line records it instead, and new runs leave the member alone until the stated
//! reset.

use std::sync::Arc;

use anyhow::Context;
use charliebot_agents::backend_pool::BackendPool;
use charliebot_agents::slot_failure;
use charliebot_core::config::BackendOption;
use charliebot_core::event_types;
use charliebot_services::hooks::FeatureContext;
use charliebot_store::metadata::UtcDateTime;
use serde_json::Value;

/// What a run's waits are recorded with.
pub(crate) type Target = (Arc<FeatureContext>, Arc<BackendPool>, String);

/// The target of a run that has both a pool and a backend option.
pub(crate) fn target(
  features: &Arc<FeatureContext>,
  pool: &Option<Arc<BackendPool>>,
  option: &Option<BackendOption>,
) -> Option<Target> {
  Some((Arc::clone(features), Arc::clone(pool.as_ref()?), option.as_ref()?.id.clone()))
}

/// Records `backend_id` out until the reset that `event` states, when it is the log line of a wait that states one. Any
/// other event changes nothing.
pub(crate) async fn cool(
  features: &FeatureContext,
  pool: &BackendPool,
  session_id: &str,
  backend_id: &str,
  event: &Value,
) -> anyhow::Result<()> {
  let Some(until) = event.get(event_types::COOLS_UNTIL).and_then(Value::as_str) else {
    return Ok(());
  };
  let until = UtcDateTime::parse(until).context("reading the reset of a rate-limit wait")?;
  let meta = features.store.load_task_meta(session_id).await?;
  let cfg = features.config.get()?;
  slot_failure::record_session_failure(
    &pool.selector(&cfg),
    &meta,
    backend_id,
    None,
    event_types::QUOTA_REASON_QUOTA_ERROR,
    event.get("content").and_then(Value::as_str).unwrap_or_default(),
    Some(until),
    UtcDateTime::now(),
  )?;
  Ok(())
}

//! The refusal text of a turn whose session backend resolved to no member.

use charliebot_core::config::CharlieBotConfig;
use charliebot_registry::context::FeatureContext;
use charliebot_store::metadata::UtcDateTime;

use super::member_rejection;
use crate::backend_availability;

/// The refusal text of a turn whose session backend `backend_id` resolved to no member: the resolver's `error`, then for
/// a pool each member with the selector's rejection of it. The resolver reads only the recorded member, so a member the
/// selector keeps is named as selectable, not given a rejection it does not have. A model id keeps the error alone.
pub fn turn_message(
  features: &FeatureContext,
  cfg: &CharlieBotConfig,
  backend_id: &str,
  error: &anyhow::Error,
) -> anyhow::Result<String> {
  let Some(pool) = cfg.backends.pool(backend_id) else { return Ok(format!("{error:#}")) };
  let availability = backend_availability::backend_availability(features)?;
  let now = UtcDateTime::now();
  let mut members = Vec::new();
  for member in &pool.members {
    let state = member_rejection(cfg, &features.registry, &availability, &member.backend, now)?
      .unwrap_or_else(|| "selectable; the resolver reads only the recorded member".to_string());
    members.push(format!("{} [{state}]", member.backend));
  }
  Ok(format!("{error:#}; members not chosen: {}", members.join(", ")))
}

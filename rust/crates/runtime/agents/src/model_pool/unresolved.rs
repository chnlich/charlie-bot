//! The refusal text of a turn whose session backend resolved to no member.

use charliebot_core::config::CharlieBotConfig;
use charliebot_store::metadata::UtcDateTime;

use crate::backend_pool::BackendPool;
use crate::slot_selector::SelectionContext;

/// The refusal text of a turn whose session backend `backend_id` resolved to no member: the resolver's `error`, then for
/// a pool each member with the selector's state of it. The resolver reads only the recorded member, so a member the
/// selector keeps is named as selectable, not given a rejection it does not have. A model id keeps the error alone.
pub fn turn_message(
  backend_pool: &BackendPool,
  cfg: &CharlieBotConfig,
  backend_id: &str,
  error: &anyhow::Error,
) -> anyhow::Result<String> {
  let Some(pool) = cfg.backends.pool(backend_id) else { return Ok(format!("{error:#}")) };
  let selector = backend_pool.selector(cfg);
  let now = UtcDateTime::now();
  let mut members = Vec::new();
  for member in pool.all_members() {
    let state = if selector.peek(&member.backend, &SelectionContext::new(now))?.choice.is_some() {
      "selectable; the resolver reads only the recorded member".to_string()
    } else {
      selector.member_state_reason(&member.backend, &SelectionContext::new(now))?
    };
    members.push(format!("{} [{state}]", member.backend));
  }
  Ok(format!("{error:#}; members not chosen: {}", members.join(", ")))
}

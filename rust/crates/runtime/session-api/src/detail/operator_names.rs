//! The configured name of the operator's chat-platform ids, which a session's bootstrap carries so the page can name a
//! mention of the operator that the session's history does not.

use charliebot_core::config::CharlieBotConfig;
use charliebot_services::RuntimeHooks;
use charliebot_store::mention_names::mention_key;
use charliebot_store::{StoreError, StoreResult};
use serde_json::{Map, Value};

/// The bootstrap's field: `{mention_key: name}`. It is omitted when no id has a certain name.
pub(super) const OPERATOR_MENTION_NAMES_FIELD: &str = "operator_mention_names";

/// `ui.user_name` for each platform whose config lists one operator id. Among several ids, none is known to be the
/// named user's.
pub(super) fn operator_mention_names(
  hooks: &RuntimeHooks,
  cfg: &CharlieBotConfig,
) -> StoreResult<Option<Value>> {
  let Some(name) = cfg.ui.user_name.as_deref() else { return Ok(None) };
  let mut names = Map::new();
  for (platform, hook) in hooks.listener_platforms() {
    let ids = hook.operator_ids().map_err(|error| StoreError::new(error.to_string()))?;
    if let [id] = ids.as_slice() {
      names.insert(mention_key(platform, id), Value::from(name.trim()));
    }
  }
  Ok((!names.is_empty()).then_some(Value::Object(names)))
}

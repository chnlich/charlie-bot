//! The message a `quota_failover` event commits as.

use charliebot_core::config::BackendsConfig;
use charliebot_core::event_types;
use serde_json::{Value, json};

/// A switch between two configured options whose models differ is a model change, so it renders as the fallback
/// notice the page bands, with `content` keeping the sentence the system line shows. A switch between options of one
/// model (another login), to or from a member no option holds, or to one that names no model stays the system line.
pub(super) fn quota_failover_message(
  backends: &BackendsConfig,
  from: &str,
  to: &str,
  content: String,
) -> Value {
  let option = |id: &str| backends.options.iter().find(|option| option.id == id);
  let (Some(from), Some(to)) = (option(from), option(to)) else {
    return json!({"role": "system", "content": content});
  };
  if from.model.is_empty() || to.model.is_empty() || from.model == to.model {
    return json!({"role": "system", "content": content});
  }
  let mut message = json!({
    "role": event_types::MODEL_FALLBACK_NOTICE,
    "content": content,
  });
  message[event_types::CONFIGURED_MODEL] = json!(from.label.as_str());
  message[event_types::SERVED_MODELS] = json!([to.label.as_str()]);
  message
}

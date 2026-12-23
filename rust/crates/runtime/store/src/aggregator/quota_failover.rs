//! The message a `quota_failover` event commits as, and the model-change rule the worker transcript shares.

use charliebot_core::config::{BackendOption, BackendsConfig};
use charliebot_core::event_types;
use serde_json::{Value, json};

/// The two configured options a switch between `from` and `to` names, when the move changes the model: both options
/// exist, name a model, and differ. A switch between options of one model (another login), to or from a member no
/// option holds, or to one that names no model is not a model change.
fn model_change_options<'a>(
  backends: &'a BackendsConfig,
  from: &str,
  to: &str,
) -> Option<(&'a BackendOption, &'a BackendOption)> {
  let option = |id: &str| backends.options.iter().find(|option| option.id == id);
  let (from, to) = (option(from)?, option(to)?);
  if from.model.is_empty() || to.model.is_empty() || from.model == to.model {
    return None;
  }
  Some((from, to))
}

/// Whether a `quota_failover` between the options `from` and `to` names changes the model. The fallback notice and
/// the worker transcript's placed facts share this one rule.
pub fn is_model_switch(backends: &BackendsConfig, from: &str, to: &str) -> bool {
  model_change_options(backends, from, to).is_some()
}

/// A switch between two configured options whose models differ is a model change, so it renders as the fallback
/// notice that names both models, with `content` keeping the sentence the system line shows. Every other switch stays the
/// system line.
pub(super) fn quota_failover_message(
  backends: &BackendsConfig,
  from: &str,
  to: &str,
  content: String,
) -> Value {
  let Some((from, to)) = model_change_options(backends, from, to) else {
    return json!({"role": "system", "content": content});
  };
  let mut message = json!({
    "role": event_types::MODEL_FALLBACK_NOTICE,
    "content": content,
  });
  message[event_types::CONFIGURED_MODEL] = json!(from.label.as_str());
  message[event_types::SERVED_MODELS] = json!([to.label.as_str()]);
  message
}

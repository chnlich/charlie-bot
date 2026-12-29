//! How a platform names its places in the listener files: the file key of a thread origin, the thread id that keys its
//! read point, and the origin a file key names. Each platform supplies these three functions in its `ThreadPlatform`.
//! `listener_hook` looks up the hook that a platform registers for its places.

use std::sync::Arc;

use charliebot_services::FeatureContext;
use charliebot_services::listener::ListenerPlatform;
use serde_json::Value;

use crate::thread_base::ThreadReplyError;

pub use charliebot_services::listener::ListenerPlace;

/// The listener hook registered under the platform `name`.
pub(crate) fn listener_hook(
  features: &FeatureContext,
  name: &str,
) -> Result<Arc<dyn ListenerPlatform>, ThreadReplyError> {
  let mut hooks = features.hooks.listener_platforms();
  let hook = hooks.find(|(platform, _)| *platform == name).map(|(_, hook)| hook);
  hook.ok_or_else(|| ThreadReplyError::failure(format!("no {name} listener hook is registered")))
}

/// The string field `name` of a JSON object, or None when it is absent or not a string.
pub fn str_field(origin: &Value, name: &str) -> Option<String> {
  origin.get(name).and_then(Value::as_str).map(str::to_string)
}

/// Split a thread key into its `count` address fields, or None when it does not have exactly that many.
pub fn split_key(key: &str, count: usize) -> Option<Vec<&str>> {
  let parts: Vec<&str> = key.splitn(count, '-').collect();
  (parts.len() == count && parts.iter().all(|part| !part.is_empty())).then_some(parts)
}

//! How a platform names its places in the listener files: the file key of a thread origin, the thread id that keys its
//! read point, and the origin a file key names. Each platform supplies these three functions in its `ThreadPlatform`.

use serde_json::Value;

pub use charliebot_services::listener::ListenerPlace;

/// The string field `name` of a JSON object, or None when it is absent or not a string.
pub fn str_field(origin: &Value, name: &str) -> Option<String> {
  origin.get(name).and_then(Value::as_str).map(str::to_string)
}

/// Split a thread key into its `count` address fields, or None when it does not have exactly that many.
pub fn split_key(key: &str, count: usize) -> Option<Vec<&str>> {
  let parts: Vec<&str> = key.splitn(count, '-').collect();
  (parts.len() == count && parts.iter().all(|part| !part.is_empty())).then_some(parts)
}

//! The route-pattern filler: it puts a pattern's `{name}` parameters into the request path that a client sends. The
//! session route pattern and the session query of a page URL live here, so the CLI, the session API, the page server
//! and the tasks crate's screenshot check spell and read them once.

use charliebot_compat::urlquote::query_pairs;

/// The session route `GET /api/sessions/{session_id}`, registered by the session API.
pub const SESSION_PATH: &str = "/api/sessions/{session_id}";

/// The value of each `session` parameter in a page's query, decoded, in the order the query names them. The page server
/// opens the last value. The screenshot check refuses a View line that names more than one.
pub fn session_params(query: &str) -> Vec<String> {
  query_pairs(query).filter(|(name, _)| name == "session").map(|(_, value)| value).collect()
}

/// The listener route `PUT`/`DELETE /api/sessions/{session_id}/listener`, registered by the chat-threads listener API.
pub const LISTENER_PATH: &str = "/api/sessions/{session_id}/listener";

/// The route pattern with its `{name}` parameters replaced by `values`, in order. The owner's pattern and the caller's
/// values must agree in count, so a mismatch panics.
pub fn fill(pattern: &str, values: &[&str]) -> String {
  let mut values = values.iter();
  let mut parts = pattern.split('{');
  let mut path = parts.next().unwrap_or_default().to_string();
  for part in parts {
    let (_, literal) = part.split_once('}').expect("a route parameter closes with `}`");
    path.push_str(values.next().expect("a value for each route parameter"));
    path.push_str(literal);
  }
  assert!(values.next().is_none(), "a value for no route parameter in {pattern}");
  path
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn fill_replaces_each_parameter_in_order() {
    assert_eq!(
      fill("/api/sessions/{session_id}/runs/{run_id}/cancel", &["s1", "r1"]),
      "/api/sessions/s1/runs/r1/cancel"
    );
    assert_eq!(fill("/api/sessions/", &[]), "/api/sessions/");
  }

  #[test]
  fn session_params_are_each_session_value_in_query_order() {
    assert_eq!(session_params("tab=status&session=a&session=b"), ["a", "b"]);
    assert_eq!(session_params("%73ession=a+b&other=1"), ["a b"]);
    assert!(session_params("sessionx=a&tab=1").is_empty());
  }
}

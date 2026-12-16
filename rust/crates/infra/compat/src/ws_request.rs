//! The opening request of a WebSocket connection, with the request headers that a server takes in it.

use http::header::{HeaderName, HeaderValue};
use http::{Request, Uri};
use reqwest::Url;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

/// The opening request for `target`, with each `(name, value)` pair of `headers` added. The error text names the part
/// that HTTP cannot carry and never shows a header value.
pub(crate) fn opening_request(
  target: &Url,
  headers: &[(&str, &str)],
) -> Result<Request<()>, String> {
  let uri = target
    .as_str()
    .parse::<Uri>()
    .map_err(|error| format!("{target} isn't a valid URI: {error}"))?;
  let mut request = uri.into_client_request().map_err(|error| error.to_string())?;
  for (name, value) in headers {
    let header_name =
      HeaderName::from_bytes(name.as_bytes()).map_err(|error| format!("header {name}: {error}"))?;
    let header_value =
      HeaderValue::from_str(value).map_err(|error| format!("header {name}: {error}"))?;
    request.headers_mut().insert(header_name, header_value);
  }
  Ok(request)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn headers_reach_the_request_and_a_bad_header_names_itself() {
    let target = Url::parse("ws://127.0.0.1:9/v1/realtime?model=synthetic")
      .expect("parse the synthetic target");
    let request = opening_request(&target, &[("authorization", "Bearer synthetic-token")])
      .expect("build the request");
    assert_eq!(request.headers()["authorization"], "Bearer synthetic-token");
    assert_eq!(request.uri().query(), Some("model=synthetic"));

    let error = opening_request(&target, &[("bad name", "synthetic-token")])
      .expect_err("a space is no header name");
    assert!(error.starts_with("header bad name: "), "{error}");
    assert!(!error.contains("synthetic-token"), "the error never shows the value: {error}");
  }
}

//! The response helpers every route uses: JSON, plain text, HTML, redirect, the error-status
//! rendering, and the 500 body.

use axum::body::Body;
use axum::response::Response;
use bytes::Bytes;
use charliebot_core::event_types::REQUEST_EXCEPTION_EVENT;
use http::{HeaderValue, StatusCode, header};
use percent_encoding::{AsciiSet, utf8_percent_encode};
use serde_json::{Value, json};

use crate::json;
use crate::mimetypes;
use crate::mimetypes_table;
use crate::urlquote::quote_set;

/// The failure behind a 500: the name the `http_request` log line carries in `error`, and the
/// detail logged beside it.
#[derive(Debug, Clone)]
pub struct Failure {
  pub kind: String,
  pub detail: String,
}

impl Failure {
  /// The failure of `kind` with `detail`.
  pub fn new(kind: impl Into<String>, detail: impl Into<String>) -> Self {
    Self { kind: kind.into(), detail: detail.into() }
  }
}

/// The failure class of a request that cannot read the server configuration: the `error` name its 500 logs, the same
/// name `charliebot_core::config::ConfigError` carries.
pub const CONFIG_ERROR_CLASS: &str = "ConfigError";

/// The JSON response: compact separators, raw UTF-8.
pub fn json(status: StatusCode, content: &Value) -> Response {
  bytes_response(
    status,
    mimetypes_table::APPLICATION_JSON,
    Bytes::from(json::starlette_bytes(content)),
  )
}

/// The fast JSON response: `application/json` with the compact serializer's bytes.
pub fn fast_json(status: StatusCode, content: &Value) -> Response {
  bytes_response(
    status,
    mimetypes_table::APPLICATION_JSON,
    Bytes::from(json::fast_json_bytes(content)),
  )
}

/// The fast JSON response over a body its route already serialized, so a rendered page skips the value tree.
pub fn fast_json_rendered(status: StatusCode, body: Vec<u8>) -> Response {
  bytes_response(status, mimetypes_table::APPLICATION_JSON, Bytes::from(body))
}

/// The fast JSON response over a body a memo keeps: a repeat request hands out the one buffer it holds.
pub fn fast_json_shared(status: StatusCode, body: Bytes) -> Response {
  bytes_response(status, mimetypes_table::APPLICATION_JSON, body)
}

/// The error-status rendering: `{"detail": <reason phrase>}`.
pub fn http_exception(status: StatusCode) -> Response {
  http_exception_with_detail(
    status,
    status.canonical_reason().expect("every raised status has a reason phrase"),
  )
}

/// `HTTPException(status, detail=...)`: `{"detail": detail}` at `status`.
pub fn http_exception_with_detail(status: StatusCode, detail: &str) -> Response {
  json(status, &json!({ "detail": detail }))
}

/// The 405 for a route whose path matched and whose methods did not.
pub fn method_not_allowed(allow: &str) -> Response {
  let mut response = http_exception(StatusCode::METHOD_NOT_ALLOWED);
  response
    .headers_mut()
    .insert(header::ALLOW, HeaderValue::from_str(allow).expect("method names are header-safe"));
  response
}

/// The plain-text response.
pub fn plain_text(status: StatusCode, content: &str) -> Response {
  let content_type = mimetypes::with_utf8_charset(mimetypes_table::TEXT_PLAIN);
  bytes_response(status, &content_type, Bytes::from(content.to_string()))
}

/// The HTML response.
pub fn html(content: String) -> Response {
  let content_type = mimetypes::with_utf8_charset(mimetypes_table::TEXT_HTML);
  bytes_response(StatusCode::OK, &content_type, Bytes::from(content))
}

/// The redirect response: 307, empty body, the URL quoted with the redirect-safe set.
pub fn redirect(url: &str) -> Response {
  let location = quote_redirect_url(url);
  Response::builder()
    .status(StatusCode::TEMPORARY_REDIRECT)
    .header(header::CONTENT_LENGTH, "0")
    .header(
      header::LOCATION,
      HeaderValue::from_str(&location).expect("a quoted URL is header-safe"),
    )
    .body(Body::empty())
    .expect("a redirect response builds")
}

/// The answer to a failed request: 500 `Internal Server Error` as plain text.
/// The failure rides the response as an extension so the request log names it.
pub fn internal_error(kind: &str, detail: String) -> Response {
  tracing::error!(error = kind, detail = %detail, "{}", REQUEST_EXCEPTION_EVENT);
  let mut response = plain_text(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error");
  response.extensions_mut().insert(Failure { kind: kind.to_string(), detail });
  response
}

fn bytes_response(status: StatusCode, content_type: &str, body: Bytes) -> Response {
  Response::builder()
    .status(status)
    .header(header::CONTENT_TYPE, content_type)
    .header(header::CONTENT_LENGTH, body.len())
    .body(Body::from(body))
    .expect("a fixed-header response builds")
}

/// The characters a redirect URL keeps unescaped: `:/%#?=@[]!$&'()*+,;`.
static REDIRECT_QUOTE: AsciiSet = quote_set(b":/%#?=@[]!$&'()*+,;");

fn quote_redirect_url(url: &str) -> String {
  utf8_percent_encode(url, &REDIRECT_QUOTE).to_string()
}

/// No document may frame this one. It goes on the pages that take the operator's actions and that the app frames
/// nowhere, so that an artifact page cannot lay one under its own content to catch a click.
pub fn refuse_framing(response: &mut Response) {
  response.headers_mut().insert(
    http::header::CONTENT_SECURITY_POLICY,
    http::HeaderValue::from_static("frame-ancestors 'none'"),
  );
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn redirect_quoting_keeps_url_syntax_and_escapes_the_rest() {
    assert_eq!(
      quote_redirect_url("http://h:1/a b/é?x=1&y=%41"),
      "http://h:1/a%20b/%C3%A9?x=1&y=%41"
    );
  }

  #[test]
  fn redirect_quoting_keeps_the_safe_set_and_unreserved_bytes_and_escapes_controls() {
    assert_eq!(quote_redirect_url("[]!$&'()*+,;:/%#?=@"), "[]!$&'()*+,;:/%#?=@");
    assert_eq!(quote_redirect_url("a~b_c.d-e"), "a~b_c.d-e");
    assert_eq!(quote_redirect_url("\"<>{}|\\^`\n\u{7f}"), "%22%3C%3E%7B%7D%7C%5C%5E%60%0A%7F");
  }

  #[tokio::test]
  async fn an_error_detail_body_is_the_fast_json_of_its_detail() {
    let details = [
      "no browser login named 'nope'",
      r#"quote " and backslash \ in the message"#,
      "control \u{1} tab\t newline\n",
      "non-ASCII é — 中文",
      "</script><b>markup</b>",
    ];
    for detail in details {
      let body = axum::body::to_bytes(
        http_exception_with_detail(StatusCode::CONFLICT, detail).into_body(),
        usize::MAX,
      )
      .await
      .expect("the error body reads");
      let fast = json::fast_json_bytes(&json!({ "detail": detail }));
      assert_eq!(
        serde_json::from_slice::<Value>(&body).expect("the error body is JSON"),
        serde_json::from_slice::<Value>(&fast).expect("the fast body is JSON"),
        "{detail:?}"
      );
      assert_eq!(body.as_ref(), fast.as_slice(), "{detail:?}");
    }
  }
}

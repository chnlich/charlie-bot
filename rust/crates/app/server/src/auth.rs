//! The access-key gate.
//!
//! Every HTTP request passes when no access key is configured, when its decoded path is public
//! (`/api/auth/status`, `/offline-shell-worker.js`, anything under `/static/`), or when it presents the
//! key. The chat page `/` is not public: its session data is rendered into the page, so it takes the
//! key like every other page. The key arrives as an `Authorization: Bearer` header or as the
//! `charliebot_access_key` cookie, which a request with `Origin: null` cannot use. A bearer that is not the key is run-token use: its signature
//! decides, and the cookie is never consulted for it. A refused `GET` whose `Accept` names `text/html`
//! gets the login page; any other refusal gets a JSON 401. A `text/ping` request, which a link's `ping` attribute sends,
//! is refused on every route. Credentials compare in constant time.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;
use charliebot_compat::headers::header_text;
use charliebot_compat::mimetypes;
use charliebot_compat::mimetypes_table::{APPLICATION_JSON, TEXT_HTML};
use charliebot_compat::responses;
use charliebot_compat::urlquote::query_value;
use charliebot_core::run_token;
use charliebot_services::pages::STATIC_URL_PREFIX;
use http::{HeaderMap, Method, StatusCode, header};
use subtle::ConstantTimeEq;

use crate::state::AppState;
use crate::{cookies, request_path};

/// The cookie the login page sets; its served JavaScript spells the same name.
pub const ACCESS_KEY_COOKIE: &str = "charliebot_access_key";

pub const AUTH_STATUS_PATH: &str = "/api/auth/status";

const PUBLIC_PATHS: &[&str] = &[AUTH_STATUS_PATH, OFFLINE_SHELL_WORKER_PATH];
const PUBLIC_PREFIXES: &[&str] = &[STATIC_URL_PREFIX];
/// The offline shell's worker script, served before the key is presented: the browser fetches it on its own.
pub const OFFLINE_SHELL_WORKER_PATH: &str = "/offline-shell-worker.js";

/// The self-contained page an unauthenticated browser navigation receives (`login_page.html`).
const LOGIN_PAGE: &str = include_str!("login_page.html");

/// The JSON 401 body: `{"detail": "Unauthorized"}`.
const UNAUTHORIZED_JSON: &str = r#"{"detail": "Unauthorized"}"#;

/// What the gate does with one request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
  Pass,
  LoginPage,
  JsonUnauthorized,
}

/// A credential the constant-time comparison refuses: non-ASCII text, which fails the request with a 500.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NonAsciiCredential;

/// Constant-time equality of two credentials, refusing non-ASCII text.
pub fn credential_matches(candidate: &str, key: &str) -> Result<bool, NonAsciiCredential> {
  if !candidate.is_ascii() || !key.is_ascii() {
    return Err(NonAsciiCredential);
  }
  Ok(bool::from(candidate.as_bytes().ct_eq(key.as_bytes())))
}

/// The gate's decision for an HTTP request with this method, decoded path and headers.
pub fn decide(
  method: &Method,
  path: &str,
  headers: &HeaderMap,
  key: Option<&str>,
) -> Result<Decision, NonAsciiCredential> {
  // The body of a hyperlink's `ping` attribute. A page's link sends it with the login and no script, and nothing here
  // sends one, so every route refuses it.
  if is_ping(headers) {
    return Ok(Decision::JsonUnauthorized);
  }
  let Some(key) = key else {
    return Ok(Decision::Pass);
  };
  if PUBLIC_PATHS.contains(&path) || PUBLIC_PREFIXES.iter().any(|prefix| path.starts_with(prefix)) {
    return Ok(Decision::Pass);
  }
  if has_access_key(headers, key)? {
    return Ok(Decision::Pass);
  }
  if method == Method::GET && header_text(headers, &header::ACCEPT).contains(TEXT_HTML) {
    return Ok(Decision::LoginPage);
  }
  Ok(Decision::JsonUnauthorized)
}

fn is_ping(headers: &HeaderMap) -> bool {
  let content_type = header_text(headers, &header::CONTENT_TYPE);
  content_type.split(';').next().unwrap_or("").trim().eq_ignore_ascii_case("text/ping")
}

fn has_access_key(headers: &HeaderMap, key: &str) -> Result<bool, NonAsciiCredential> {
  let authorization = header_text(headers, &header::AUTHORIZATION);
  let bearer = run_token::bearer_from_authorization(Some(&authorization));
  if !bearer.is_empty() {
    if credential_matches(bearer, key)? {
      return Ok(true);
    }
    // Run-token use: a valid signature passes (the route binds it to an active Run); an invalid one
    // fails closed without consulting the cookie.
    return Ok(run_token::verify_run_token(bearer, key).is_ok());
  }
  // A document with no origin (a sandboxed page) sends `Origin: null`, and a browser may still attach the cookie.
  if header_text(headers, &header::ORIGIN) == "null" {
    return Ok(false);
  }
  let cookie = cookie_key(headers);
  Ok(!cookie.is_empty() && credential_matches(&cookie, key)?)
}

/// The access-key cookie across every `Cookie` header (joined with `;`), or `""`.
fn cookie_key(headers: &HeaderMap) -> String {
  let joined: Vec<String> = headers
    .get_all(header::COOKIE)
    .iter()
    .map(|value| value.as_bytes().iter().map(|b| *b as char).collect())
    .collect();
  if joined.is_empty() {
    return String::new();
  }
  match cookies::cookie_value(&joined.join(";"), ACCESS_KEY_COOKIE) {
    Ok(Some(value)) => value,
    Ok(None) | Err(_) => String::new(),
  }
}

/// The WebSocket check: the `token` query parameter must equal the key.
pub fn websocket_authorized(
  query: Option<&str>,
  key: Option<&str>,
) -> Result<bool, NonAsciiCredential> {
  let Some(key) = key else {
    return Ok(true);
  };
  // A repeated query parameter's last value is the one read.
  let token = query.and_then(|query| query_value(query, "token")).unwrap_or_default();
  credential_matches(&token, key)
}

/// The gate as an axum layer. It sits inside the request log, so its refusals are logged.
pub async fn layer(State(state): State<Arc<AppState>>, request: Request, next: Next) -> Response {
  let key = match state.access_key() {
    Ok(key) => key,
    Err(error) => return responses::internal_error("ValueError", error.to_string()),
  };
  match decide(request.method(), request_path::of(&request), request.headers(), key.as_deref()) {
    Ok(Decision::Pass) => next.run(request).await,
    Ok(Decision::LoginPage) => unauthorized(&mimetypes::with_utf8_charset(TEXT_HTML), LOGIN_PAGE),
    Ok(Decision::JsonUnauthorized) => unauthorized(APPLICATION_JSON, UNAUTHORIZED_JSON),
    Err(NonAsciiCredential) => responses::internal_error(
      "TypeError",
      "comparing strings with non-ASCII characters is not supported".to_string(),
    ),
  }
}

fn unauthorized(content_type: &str, body: &'static str) -> Response {
  Response::builder()
    .status(StatusCode::UNAUTHORIZED)
    .header(header::CONTENT_TYPE, content_type)
    .header(header::CONTENT_LENGTH, body.len())
    .body(Body::from(body))
    .expect("a fixed 401 response builds")
}

#[cfg(test)]
mod tests {
  use http::{HeaderName, HeaderValue};

  use super::*;
  use charliebot_core::run_token::RunTokenClaims;

  const KEY: &str = "k-1";

  /// A path, its request headers and the expected decision.
  type Case<'a> = (&'a str, Vec<(&'a HeaderName, String)>, Decision);

  fn headers(pairs: &[(&HeaderName, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in pairs {
      map.append((*name).clone(), HeaderValue::from_str(value).unwrap());
    }
    map
  }

  fn get(path: &str, pairs: &[(&HeaderName, &str)]) -> Decision {
    decide(&Method::GET, path, &headers(pairs), Some(KEY)).unwrap()
  }

  #[test]
  fn the_decision_table_matches_auth_middleware() {
    use Decision::*;
    let run_token = run_token::sign_run_token(
      &RunTokenClaims { session_id: "s".into(), run_id: "r".into(), agent: "a".into() },
      KEY,
    )
    .unwrap();
    let bearer = |token: &str| format!("Bearer {token}");
    let cases: Vec<Case> = vec![
      ("/", vec![], JsonUnauthorized),
      ("/", vec![(&header::ACCEPT, "text/html,application/xhtml+xml".into())], LoginPage),
      ("/", vec![(&header::COOKIE, format!("charliebot_access_key={KEY}"))], Pass),
      (
        "/",
        vec![
          (&header::COOKIE, format!("charliebot_access_key={KEY}")),
          (&header::ORIGIN, "null".into()),
        ],
        JsonUnauthorized,
      ),
      ("/api/auth/status", vec![(&header::CONTENT_TYPE, "text/ping".into())], JsonUnauthorized),
      (
        "/api/x",
        vec![
          (&header::COOKIE, format!("charliebot_access_key={KEY}")),
          (&header::CONTENT_TYPE, "Text/Ping; charset=UTF-8".into()),
        ],
        JsonUnauthorized,
      ),
      ("/api/auth/status", vec![], Pass),
      ("/offline-shell-worker.js", vec![], Pass),
      ("/static/js/app.js", vec![], Pass),
      ("/static", vec![], JsonUnauthorized),
      ("/api/internal/version", vec![], JsonUnauthorized),
      (
        "/api/internal/version",
        vec![(&header::ACCEPT, "text/html,application/xhtml+xml".into())],
        LoginPage,
      ),
      ("/api/internal/version", vec![(&header::AUTHORIZATION, bearer(KEY))], Pass),
      ("/api/internal/version", vec![(&header::AUTHORIZATION, bearer(&run_token))], Pass),
      ("/api/internal/version", vec![(&header::AUTHORIZATION, bearer("wrong"))], JsonUnauthorized),
      // An invalid bearer fails closed even beside a valid cookie.
      (
        "/api/internal/version",
        vec![
          (&header::AUTHORIZATION, bearer("wrong")),
          (&header::COOKIE, format!("charliebot_access_key={KEY}")),
        ],
        JsonUnauthorized,
      ),
      (
        "/api/internal/version",
        vec![(&header::COOKIE, format!("charliebot_access_key={KEY}"))],
        Pass,
      ),
      (
        "/api/internal/version",
        vec![(&header::COOKIE, "charliebot_access_key=nope".into())],
        JsonUnauthorized,
      ),
      (
        "/api/internal/version",
        vec![(&header::AUTHORIZATION, format!("bearer {KEY}"))],
        JsonUnauthorized,
      ),
    ];
    for (path, pairs, expected) in cases {
      let pairs: Vec<(&HeaderName, &str)> =
        pairs.iter().map(|(name, value)| (*name, value.as_str())).collect();
      assert_eq!(get(path, &pairs), expected, "{path} {pairs:?}");
    }
    // A non-GET HTML request gets the JSON 401; no key configured lets everything through.
    // The talk page's speech route spends the voice key, so it takes the login like every other API route.
    assert_eq!(
      decide(&Method::POST, "/api/voice/talk/speak", &HeaderMap::new(), Some(KEY)).unwrap(),
      Decision::JsonUnauthorized
    );
    let html = headers(&[(&header::ACCEPT, "text/html")]);
    assert_eq!(
      decide(&Method::POST, "/api/x", &html, Some(KEY)).unwrap(),
      Decision::JsonUnauthorized
    );
    assert_eq!(decide(&Method::GET, "/api/x", &HeaderMap::new(), None).unwrap(), Decision::Pass);
  }

  #[test]
  fn websocket_tokens_compare_against_the_key() {
    assert_eq!(websocket_authorized(Some("token=k-1"), Some(KEY)), Ok(true));
    assert_eq!(websocket_authorized(Some("token=x&token=k-1"), Some(KEY)), Ok(true));
    assert_eq!(websocket_authorized(None, Some(KEY)), Ok(false));
    assert_eq!(websocket_authorized(Some("token=wrong"), Some(KEY)), Ok(false));
    assert_eq!(websocket_authorized(None, None), Ok(true));
  }

  #[test]
  fn non_ascii_credentials_fail_like_compare_digest() {
    assert_eq!(credential_matches("k\u{e9}", KEY), Err(NonAsciiCredential));
  }
}

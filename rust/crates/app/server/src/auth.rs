//! The access-key gate.
//!
//! Every HTTP request passes when no access key is configured, when its decoded path is public
//! (`/api/auth/status`, `/offline-shell-worker.js`, anything under `/static/`), or when it presents the
//! key. The chat page `/` is not public: its session data is rendered into the page, so it takes the
//! key like every other page. The key arrives as an `Authorization: Bearer` header; a browser navigation
//! carries the login cookie instead (`login_cookie`). A passing request that shows the key, as a bearer or
//! in a cookie that still holds it, is answered with the login cookie. A cookie write passes on the browser's `Sec-Fetch-Site`, or on `Origin` without it.
//! A bearer that is not the key is run-token use: its signature
//! decides, and the cookie is never consulted for it. A refused `GET` whose `Accept` names `text/html`
//! gets the login page; any other refusal gets a JSON 401. A `text/ping` request, which a link's `ping` attribute sends,
//! is refused on every route. Credentials compare in constant time.
//!
//! A WebSocket upgrade takes the key as its `token` query parameter, and an `Origin` it sends must be this
//! server's own address. A route registered for an extension instead takes only a `chrome-extension` origin, and its
//! handler admits the peer by its first message.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;
use charliebot_compat::file_urls::{DIFF_PAGE_PATH, FILE_SERVER_ROOT_URL};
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
use crate::{cookies, login_cookie, request_path};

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
  public_url: Option<&str>,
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
  if has_access_key(method, path, headers, key, public_url)? {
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

fn local_write(headers: &HeaderMap, public_url: Option<&str>) -> bool {
  // A browser that sends this header compared the page with the address it called, which a proxy hides from this
  // server, so the header alone decides. A page cannot set a `Sec-` header.
  let mut sites = headers.get_all("sec-fetch-site").iter().peekable();
  if sites.peek().is_some() {
    return sites.all(|site| site == "same-origin" || site == "none");
  }
  let mut origins = headers.get_all(header::ORIGIN).iter();
  let Some(origin) = origins.next() else {
    return true;
  };
  if origins.next().is_some() {
    return false;
  }
  // Without it, an HTTPS proxy's browser-facing origin comes from the configured link URL.
  public_url.is_some_and(|url| origin == url.trim_end_matches('/'))
    || headers
      .get(header::HOST)
      .and_then(|host| host.to_str().ok())
      .is_some_and(|host| origin == format!("http://{host}").as_str())
}

fn passive_load(headers: &HeaderMap) -> bool {
  headers.get("sec-fetch-dest").is_some_and(|dest| dest != "empty" && dest != "document")
    || ["purpose", "sec-purpose"]
      .iter()
      .any(|name| headers.get(*name).is_some_and(|value| value.as_bytes().starts_with(b"prefetch")))
}

fn has_access_key(
  method: &Method,
  path: &str,
  headers: &HeaderMap,
  key: &str,
  public_url: Option<&str>,
) -> Result<bool, NonAsciiCredential> {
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
  if matches!(*method, Method::GET | Method::HEAD)
    && !path.starts_with(FILE_SERVER_ROOT_URL)
    && path != DIFF_PAGE_PATH
    && passive_load(headers)
  {
    return Ok(false);
  }
  if !method.is_safe() && !local_write(headers, public_url) {
    return Ok(false);
  }
  let cookie = cookie_value(headers);
  // A cookie that holds the key itself is what a browser logged in before the derived value has; it still logs in,
  // and the answer replaces it.
  Ok(
    !cookie.is_empty()
      && (credential_matches(&cookie, &login_cookie::value(key))?
        || credential_matches(&cookie, key)?),
  )
}

/// Whether a passing request's answer carries the login cookie: the request shows the key, and the browser does not
/// hold the cookie value yet.
fn login_cookie_due(path: &str, headers: &HeaderMap, key: &str) -> bool {
  // A public file's answer is cacheable, so it carries no cookie.
  if PUBLIC_PREFIXES.iter().any(|prefix| path.starts_with(prefix)) {
    return false;
  }
  let cookie = cookie_value(headers);
  if credential_matches(&cookie, &login_cookie::value(key)) == Ok(true) {
    return false;
  }
  let authorization = header_text(headers, &header::AUTHORIZATION);
  let bearer = run_token::bearer_from_authorization(Some(&authorization));
  credential_matches(bearer, key) == Ok(true) || credential_matches(&cookie, key) == Ok(true)
}

/// The login cookie's value across every `Cookie` header (joined with `;`), or `""`.
fn cookie_value(headers: &HeaderMap) -> String {
  let joined: Vec<String> = headers
    .get_all(header::COOKIE)
    .iter()
    .map(|value| value.as_bytes().iter().map(|b| *b as char).collect())
    .collect();
  if joined.is_empty() {
    return String::new();
  }
  match cookies::cookie_value(&joined.join(";"), login_cookie::NAME) {
    Ok(Some(value)) => value,
    Ok(None) | Err(_) => String::new(),
  }
}

/// The WebSocket origin check. A browser names the page's origin on every upgrade, and a page of another port is
/// refused. A client that sends no `Origin` is no browser page.
pub fn websocket_origin_allowed(headers: &HeaderMap, public_url: Option<&str>) -> bool {
  if !headers.contains_key(header::ORIGIN) || local_write(headers, public_url) {
    return true;
  }
  // Behind an HTTPS proxy that keeps `Host`, the server's own origin is `https://<Host>`. `Sec-Fetch-Site`, when
  // sent, already decided above.
  let mut origins = headers.get_all(header::ORIGIN).iter();
  let (Some(origin), None) = (origins.next(), origins.next()) else {
    return false;
  };
  !headers.contains_key("sec-fetch-site")
    && headers
      .get(header::HOST)
      .and_then(|host| host.to_str().ok())
      .is_some_and(|host| origin == format!("https://{host}").as_str())
}

/// The origin check of an extension's WebSocket: a browser extension and nothing else. A browser names a web page's own
/// origin, which no page can change, so every page is refused.
pub fn extension_origin_allowed(headers: &HeaderMap) -> bool {
  let mut origins = headers.get_all(header::ORIGIN).iter();
  let (Some(origin), None) = (origins.next(), origins.next()) else {
    return false;
  };
  origin.as_bytes().starts_with(b"chrome-extension://")
}

/// The WebSocket token check: the `token` query parameter must equal the key.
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
  let due = key
    .as_deref()
    .is_some_and(|key| login_cookie_due(request_path::of(&request), request.headers(), key));
  let config =
    if due || !request.method().is_safe() && request.headers().contains_key(header::ORIGIN) {
      match state.config() {
        Ok(config) => Some(config),
        Err(error) => return responses::internal_error("ValueError", error.to_string()),
      }
    } else {
      None
    };
  let public_url = config.as_ref().and_then(|cfg| cfg.server.public_url.as_deref());
  let decision = decide(
    request.method(),
    request_path::of(&request),
    request.headers(),
    key.as_deref(),
    public_url,
  );
  match decision {
    Ok(Decision::Pass) => {
      let cookie = key
        .as_deref()
        .filter(|_| due)
        .map(|key| login_cookie::set_cookie(key, request.headers(), public_url));
      let mut response = next.run(request).await;
      if let Some(cookie) = cookie {
        response.headers_mut().append(header::SET_COOKIE, cookie);
      }
      response
    }
    Ok(Decision::LoginPage) => unauthorized(&mimetypes::with_utf8_charset(TEXT_HTML), LOGIN_PAGE),
    Ok(Decision::JsonUnauthorized) => unauthorized(APPLICATION_JSON, UNAUTHORIZED_JSON),
    Err(NonAsciiCredential) => responses::internal_error(
      "TypeError",
      "comparing strings with non-ASCII characters is not supported".to_string(),
    ),
  }
}

fn unauthorized(content_type: &str, body: &'static str) -> Response {
  let mut response = Response::builder()
    .status(StatusCode::UNAUTHORIZED)
    .header(header::CONTENT_TYPE, content_type)
    .header(header::CONTENT_LENGTH, body.len())
    .body(Body::from(body))
    .expect("a fixed 401 response builds");
  responses::refuse_framing(&mut response);
  response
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
    decide(&Method::GET, path, &headers(pairs), Some(KEY), None).unwrap()
  }

  #[test]
  fn the_cookie_value_logs_in_as_a_cookie_and_nowhere_else() {
    let value = login_cookie::value(KEY);
    let cookie = format!("{}={value}", login_cookie::NAME);
    assert_eq!(get("/", &[(&header::COOKIE, &cookie)]), Decision::Pass);
    let bearer = format!("Bearer {value}");
    assert_eq!(get("/", &[(&header::AUTHORIZATION, &bearer)]), Decision::JsonUnauthorized);
    assert_eq!(websocket_authorized(Some(&format!("token={value}")), Some(KEY)), Ok(false));
  }

  #[test]
  fn links_open_pages_and_only_files_embed() {
    let cookie = (&header::COOKIE, "charliebot_access_key=k-1");
    let dest = HeaderName::from_static("sec-fetch-dest");
    let site = HeaderName::from_static("sec-fetch-site");
    let purpose = HeaderName::from_static("sec-purpose");
    assert_eq!(get("/", &[cookie, (&dest, "document"), (&site, "cross-site")]), Decision::Pass);
    assert_eq!(get("/absolute_filepath/photo", &[cookie, (&dest, "image")]), Decision::Pass);
    assert_eq!(get("/diff", &[cookie, (&dest, "iframe")]), Decision::Pass);
    for hint in [(&dest, "image"), (&dest, "iframe"), (&purpose, "prefetch")] {
      assert_eq!(get("/home", &[cookie, hint]), Decision::JsonUnauthorized);
    }
  }

  #[test]
  fn cookie_writes_require_a_local_browser_origin() {
    for (site, origin, allowed) in [
      ("same-site", "", false),
      ("same-origin", "https://public.example:8443", true),
      ("", "https://public.example:8444", false),
      ("cross-site", "", false),
      ("same-origin", "", true),
      ("none", "", true),
      ("", "", true),
      ("", "http://localhost:8000", true),
      ("", "http://localhost:8001", false),
      // The browser's word holds behind a proxy at an address that `server.public_url` does not name.
      ("same-origin", "https://other.example", true),
      ("same-site", "http://localhost:8000", false),
      ("cross-site", "https://public.example:8443", false),
    ] {
      let mut h = headers(&[
        (&header::COOKIE, "charliebot_access_key=k-1"),
        (&header::HOST, "localhost:8000"),
      ]);
      if !site.is_empty() {
        h.insert("sec-fetch-site", site.parse().unwrap());
      }
      if !origin.is_empty() {
        h.insert(header::ORIGIN, origin.parse().unwrap());
      }
      let check = |h: &HeaderMap| {
        decide(&Method::POST, "/api/x", h, Some(KEY), Some("https://public.example:8443/")).unwrap()
      };
      let expected = if allowed { Decision::Pass } else { Decision::JsonUnauthorized };
      assert_eq!(check(&h), expected, "{site} {origin}");
      h.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer k-1"));
      assert_eq!(check(&h), Decision::Pass);
    }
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
    // The talk page's start route reads the sessions, so it takes the login like every other API route.
    assert_eq!(
      decide(&Method::POST, "/api/voice/talk/trial", &HeaderMap::new(), Some(KEY), None).unwrap(),
      Decision::JsonUnauthorized
    );
    let html = headers(&[(&header::ACCEPT, "text/html")]);
    assert_eq!(
      decide(&Method::POST, "/api/x", &html, Some(KEY), None).unwrap(),
      Decision::JsonUnauthorized
    );
    assert_eq!(
      decide(&Method::GET, "/api/x", &HeaderMap::new(), None, None).unwrap(),
      Decision::Pass
    );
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

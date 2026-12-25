//! The login cookie: what a logged-in browser holds in place of the access key.
//!
//! A browser sends a cookie to every port of its host name, so the cookie carries a value derived from the key. The
//! access gate takes that value as the login cookie and nowhere else.

use charliebot_core::run_token::b64url_encode;
use hmac::{Hmac, Mac};
use http::header::HeaderValue;
use http::{HeaderMap, header};
use sha2::Sha256;

/// The cookie's name. It predates the derived value, so the new cookie replaces one that holds the key itself.
pub const NAME: &str = "charliebot_access_key";

/// The text the value signs. A run token is signed with the same key over base64url text, which holds no space, so
/// the value is never a run token's signature.
const SIGNED_TEXT: &[u8] = b"charliebot login cookie";

/// The cookie value under `key`. `scripts/login_cookie.js` derives the same value.
pub fn value(key: &str) -> String {
  let mut mac =
    Hmac::<Sha256>::new_from_slice(key.as_bytes()).expect("HMAC takes a key of any length");
  mac.update(SIGNED_TEXT);
  b64url_encode(&mac.finalize().into_bytes())
}

/// The `Set-Cookie` value that logs the browser behind this request in. The cookie is `Secure` when the browser came
/// over HTTPS: the proxy says so, or `server.public_url` names an HTTPS address with this request's `Host`.
pub fn set_cookie(key: &str, request: &HeaderMap, public_url: Option<&str>) -> HeaderValue {
  let https = request.get("x-forwarded-proto").is_some_and(|proto| proto == "https")
    || request.get(header::HOST).and_then(|host| host.to_str().ok()).is_some_and(|host| {
      public_url.is_some_and(|url| url.trim_end_matches('/') == format!("https://{host}"))
    });
  let secure = if https { "; Secure" } else { "" };
  HeaderValue::from_str(&format!(
    "{NAME}={}; Path=/; HttpOnly; SameSite=Strict{secure}",
    value(key)
  ))
  .expect("a base64url value is a legal header value")
}

#[cfg(test)]
mod tests {
  use axum::body::Body;
  use axum::http::Request;
  use tower::ServiceExt;

  use super::*;
  use crate::composition::composed_app;

  #[test]
  fn the_value_matches_the_script_tools() {
    // `web/tests/login_cookie.test.js` holds the same pair.
    assert_eq!(value("k-1"), "q7nt8ixxN6KZcLg2eoAzbi9hMR_Ogr7Wzszlpmzet98");
  }

  #[tokio::test]
  async fn a_request_that_shows_the_key_is_answered_with_the_login_cookie() {
    let home = tempfile::tempdir().expect("a temporary home");
    std::fs::write(home.path().join("credentials.yaml"), "charliebot:\n  access_key: k-1\n")
      .expect("the credentials file");
    let (app, _features) = composed_app(home.path());
    let plain = format!("{NAME}={}; Path=/; HttpOnly; SameSite=Strict", value("k-1"));
    let secure = format!("{plain}; Secure");
    let bearer = ("authorization", "Bearer k-1".to_string());
    let old = ("cookie", format!("{NAME}=k-1"));
    let new = ("cookie", format!("{NAME}={}", value("k-1")));
    let proxied = ("x-forwarded-proto", "https".to_string());
    for (headers, expected) in [
      (vec![bearer.clone()], Some(&plain)),
      (vec![old.clone()], Some(&plain)),
      (vec![old, proxied.clone()], Some(&secure)),
      (vec![bearer.clone(), proxied], Some(&secure)),
      (vec![bearer, new.clone()], None),
      (vec![new], None),
      (vec![("authorization", "Bearer wrong".to_string())], None),
    ] {
      let mut request = Request::builder().uri(crate::auth::AUTH_STATUS_PATH);
      for (name, value) in &headers {
        request = request.header(*name, value);
      }
      let request = request.body(Body::empty()).expect("the request builds");
      let response = app.clone().oneshot(request).await.expect("the app answers");
      let cookie = response.headers().get(header::SET_COOKIE).map(|value| value.to_str().unwrap());
      assert_eq!(cookie, expected.map(String::as_str), "{headers:?}");
    }
  }
}

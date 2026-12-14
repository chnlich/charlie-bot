//! The start route's answer to an approval link: a 303 redirect to it, or a 502 that names the login when the link
//! cannot be a redirect location.

use axum::body::Body;
use axum::response::Response;
use charliebot_compat::host_auth_page::PAGE_PATH;
use charliebot_compat::responses;
use http::{StatusCode, header};

/// A 303 redirect to `location`: an empty body, its length and its location. It fails when `location` is not a header
/// value, which a location holding a control byte is not.
pub fn see_other_to(location: &str) -> Result<Response, http::Error> {
  Response::builder()
    .status(StatusCode::SEE_OTHER)
    .header(header::CONTENT_LENGTH, "0")
    .header(header::LOCATION, location)
    .body(Body::empty())
}

/// The redirect back to the standing page.
pub fn see_other() -> Response {
  see_other_to(PAGE_PATH).expect("the standing page's path is a header value")
}

/// The 502 answer to a login whose approval link cannot be a redirect location. The body names the login and the
/// reason: the link holds a control byte that no terminal sequence wrapped.
pub fn unusable_link(name: &str, error: &http::Error) -> Response {
  tracing::warn!(login = %name, error = %error, "browser_login_link_not_a_location");
  responses::plain_text(
    StatusCode::BAD_GATEWAY,
    &format!(
      "login '{name}' printed an approval link that cannot be a redirect location: it holds a control byte"
    ),
  )
}

#[cfg(test)]
mod tests {
  use axum::body::to_bytes;

  use super::*;

  const LINK: &str = "https://device.sso.us-east-1.amazonaws.com/?user_code=7f3c9d21";

  #[tokio::test]
  async fn a_plain_link_redirects_and_a_link_holding_a_control_byte_answers_502_with_its_login() {
    let redirect = see_other_to(LINK).expect("a plain link is a location");
    assert_eq!(redirect.status(), StatusCode::SEE_OTHER);
    assert_eq!(
      redirect.headers().get(header::LOCATION).and_then(|value| value.to_str().ok()),
      Some(LINK)
    );
    let error = see_other_to("https://device.sso.example/\u{7}").expect_err("a BEL is no location");
    let answer = unusable_link("claude-ext-5", &error);
    assert_eq!(answer.status(), StatusCode::BAD_GATEWAY);
    let body = to_bytes(answer.into_body(), usize::MAX).await.expect("the body reads");
    assert!(String::from_utf8_lossy(&body).contains("claude-ext-5"), "the body names the login");
  }
}

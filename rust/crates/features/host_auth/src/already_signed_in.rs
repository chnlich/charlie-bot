//! The 200 answer to a login Start whose login is already signed in: it printed no approval link, and its check passed, so
//! no approval is needed. The answer is the plain form of the 409 answer, with a link back to the login's row.

use axum::body::Body;
use axum::response::Response;
use charliebot_compat::host_auth_page::login_row_link;
use charliebot_html::{EscapeContext, escape};
use http::{StatusCode, header};

/// The 200 answer for the login `name`, shown as `label`. `check_end` is the approval end of a Tailscale check-mode
/// login that lies ahead: the answer then says that a renewal works only after it.
pub fn response(name: &str, label: &str, check_end: Option<&str>) -> Response {
  Response::builder()
    .status(StatusCode::OK)
    .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
    .body(Body::from(page(name, label, check_end)))
    .expect("the already-signed-in page builds")
}

/// The answer's body: the login's label, the approval end and the row link, all escaped.
fn page(name: &str, label: &str, check_end: Option<&str>) -> String {
  let renewal = check_end.map_or_else(String::new, |end| {
    format!(
      "<p>Tailscale gives a new approval link only after this approval ends, {end}. Start the login again after that.</p>\n",
      end = escape(end, EscapeContext::Text),
    )
  });
  format!(
    "<!doctype html>\n<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n<p>Already signed in: {label}. No approval is needed.</p>\n{renewal}<p><a href=\"{href}\">Back to the login row</a></p>\n",
    label = escape(label, EscapeContext::Text),
    href = escape(&login_row_link(name), EscapeContext::QuotedAttribute),
  )
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_label_and_the_name_are_escaped() {
    let body = page("a\"b", "<script>x</script>", Some("<b>"));
    assert!(!body.contains("<script>"), "the label's markup stays escaped: {body}");
    assert!(body.contains("&lt;script&gt;"));
    assert!(body.contains("&lt;b&gt;"), "the time's markup stays escaped: {body}");
    assert!(body.contains("#login:a&quot;b\""), "the name's quote stays escaped: {body}");
  }
}

//! The response policy of an artifact page the server scripts. One nonce per response goes into every
//! injected script tag, and the Content-Security-Policy runs only those scripts: a page file is same-origin,
//! so no source list could tell the page's own scripts from the server's.

use http::{HeaderValue, header};
use uuid::Uuid;

use axum::response::Response;

/// The directives every scripted artifact page's policy shares.
const SHARED_DIRECTIVES: [&str; 5] = [
  "script-src 'nonce-{nonce}'",
  "script-src-attr 'none'",
  "style-src-attr 'none'",
  "object-src 'none'",
  "base-uri 'none'",
];

/// The policy of one response of a scripted artifact page.
pub(crate) struct PagePolicy {
  /// Fresh for each response.
  nonce: String,
}

impl PagePolicy {
  pub(crate) fn new() -> Self {
    Self { nonce: Uuid::new_v4().simple().to_string() }
  }

  pub(crate) fn scripts(&self, tags: &str) -> String {
    tags.replace("<script", &format!("<script nonce=\"{}\"", self.nonce))
  }

  /// Page stylesheets still apply. Page scripts, inline handlers, style attributes, plugins and a changed base
  /// address are refused; `extra` adds the directives the page's own kind needs refused.
  pub(crate) fn apply(&self, response: &mut Response, extra: &[&str]) {
    let policy = content_security_policy(&self.nonce, extra);
    response.headers_mut().insert(
      header::CONTENT_SECURITY_POLICY,
      HeaderValue::from_str(&policy).expect("the policy is ASCII"),
    );
  }
}

/// The CSP of a scripted artifact page's response: the directives every such page shares, then `extra`,
/// the directives the page's own kind adds.
pub(crate) fn content_security_policy(nonce: &str, extra: &[&str]) -> String {
  SHARED_DIRECTIVES
    .iter()
    .map(|directive| directive.replace("{nonce}", nonce))
    .chain(extra.iter().map(|directive| (*directive).to_string()))
    .collect::<Vec<_>>()
    .join("; ")
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_policy_is_the_shared_directives_then_the_pages_own() {
    assert_eq!(
      content_security_policy("n1", &[]),
      "script-src 'nonce-n1'; script-src-attr 'none'; style-src-attr 'none'; object-src 'none'; base-uri 'none'"
    );
    assert_eq!(
      content_security_policy("n1", &["frame-src 'none'", "form-action 'none'"]),
      "script-src 'nonce-n1'; script-src-attr 'none'; style-src-attr 'none'; object-src 'none'; base-uri 'none'; \
       frame-src 'none'; form-action 'none'"
    );
  }

  #[test]
  fn every_script_tag_carries_the_response_nonce() {
    let policy = PagePolicy::new();
    let tags =
      policy.scripts("<script src=/a.js></script><script>x</script>\n<script src=/b.js></script>");
    assert_eq!(tags.matches("<script").count(), tags.matches("nonce=\"").count());
    assert!(tags.starts_with("<script nonce=\""));
    assert!(tags.contains("/a.js") && tags.contains("/b.js"));
  }
}

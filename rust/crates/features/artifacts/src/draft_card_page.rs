//! An artifact page that carries a draft card. The card's button sends in the operator's name, so the page gets the card
//! script and a response policy that runs only the scripts the server injects.

use charliebot_html::dom::parse_dom;
use charliebot_html::draft_card::draft_cards;
use charliebot_services::pages::STATIC_URL_PREFIX;
use http::{HeaderValue, header};
use uuid::Uuid;

use axum::response::Response;

/// Whether the page holds a card link. A page the parser refuses holds none, so its link stays a link.
pub(crate) fn has_card(html: &str) -> bool {
  parse_dom(html).is_ok_and(|nodes| !draft_cards(&nodes).is_empty())
}

/// The policy of one response of a card page.
pub(crate) struct CardPolicy {
  /// Fresh for each response. A page file is same-origin, so no source list could tell the page's scripts from ours.
  nonce: String,
}

impl CardPolicy {
  pub(crate) fn new() -> Self {
    Self { nonce: Uuid::new_v4().simple().to_string() }
  }

  /// The injected tags with the card script, each script carrying this response's nonce.
  pub(crate) fn scripts(&self, tags: &str, version: &str) -> String {
    let card =
      format!("<script src={STATIC_URL_PREFIX}features/drafts/draft-card.js?v={version}></script>");
    format!("{card}\n{tags}").replace("<script", &format!("<script nonce=\"{}\"", self.nonce))
  }

  /// Page stylesheets still apply. Page scripts, inline handlers, style attributes, frames, plugins, page forms and a
  /// changed base address are refused.
  pub(crate) fn apply(&self, response: &mut Response) {
    let policy = format!(
      "script-src 'nonce-{}'; script-src-attr 'none'; style-src-attr 'none'; frame-src 'none'; child-src 'none'; \
       object-src 'none'; form-action 'none'; base-uri 'none'",
      self.nonce
    );
    response.headers_mut().insert(
      header::CONTENT_SECURITY_POLICY,
      HeaderValue::from_str(&policy).expect("the policy is ASCII"),
    );
  }
}

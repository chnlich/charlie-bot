//! An artifact page that carries a draft card. The card's button sends in the operator's name, so the page gets
//! the card script and the page policy's card-page directives (page_policy.rs).

use charliebot_html::dom::parse_dom;
use charliebot_html::draft_card::draft_cards;
use charliebot_services::pages::STATIC_URL_PREFIX;

/// Whether the page holds a card link. A page the parser refuses holds none, so its link stays a link.
pub(crate) fn has_card(html: &str) -> bool {
  parse_dom(html).is_ok_and(|nodes| !draft_cards(&nodes).is_empty())
}

/// The card script tag a card page's response carries ahead of the comment UI's scripts.
pub(crate) fn card_script(version: &str) -> String {
  format!("<script src={STATIC_URL_PREFIX}features/drafts/draft-card.js?v={version}></script>")
}

/// The directives a card page adds to the shared page policy: the page frames nothing and posts no form, so its
/// content cannot cover the card's button with a frame or send through a form.
pub(crate) const CARD_PAGE_EXTRA: [&str; 3] =
  ["frame-src 'none'", "child-src 'none'", "form-action 'none'"];

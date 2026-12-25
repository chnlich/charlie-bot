//! An artifact page that carries a draft card. The card's button sends in the operator's name, so the page gets the card
//! script and tighter directives than the other pages.

use charliebot_html::dom::parse_dom;
use charliebot_html::draft_card::draft_cards;

/// What a card page adds to the view's policy. Page stylesheets still apply; inline handlers, style attributes and
/// frames are refused.
pub(crate) const CARD_DIRECTIVES: &str =
  "script-src-attr 'none'; style-src-attr 'none'; frame-src 'none'; child-src 'none'";

/// Whether the page holds a card link. A page the parser refuses holds none, so its link stays a link.
pub(crate) fn has_card(html: &str) -> bool {
  parse_dom(html).is_ok_and(|nodes| !draft_cards(&nodes).is_empty())
}

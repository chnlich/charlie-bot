//! The cold read of a waiting page with a draft card: the message stands where the card does, so the read judges what
//! the user will see.

use charliebot_cli_common::client;
use charliebot_cli_common::draft::READ_PATH;
use charliebot_cli_common::exit::CliExit;
use charliebot_cli_common::route::fill;
use charliebot_core::text_repr;
use charliebot_html::dom::parse_dom;
use charliebot_html::draft_card::replace_cards;
use charliebot_html::{EscapeContext, escape};
use serde_json::Value;

/// The page with each card link replaced by the card's target, title and text as the draft read route gives them.
pub(crate) fn with_messages(page: &str) -> Result<String, CliExit> {
  let nodes = parse_dom(page).map_err(|error| CliExit::error(format!("{error:#}")))?;
  replace_cards(page, &nodes, |link| {
    let path = fill(READ_PATH, &[&link.session_id, &link.draft_id]);
    let view: Value = client::get(&path, None)?;
    let shown: String = view["parts"]
      .as_array()
      .ok_or_else(|| CliExit::error("the draft read lacks its parts"))?
      .iter()
      .map(|part| text_repr::value_str(&part["text"]))
      .collect();
    let head: Vec<String> = [&view["platform_name"], &view["target"], &view["title"]]
      .into_iter()
      .filter(|value| !value.is_null())
      .map(text_repr::value_str)
      .collect();
    Ok(format!(
      "<blockquote><p>{}</p><p>{}</p></blockquote>",
      escape(&head.join(" · "), EscapeContext::Text),
      escape(&shown, EscapeContext::Text)
    ))
  })
}

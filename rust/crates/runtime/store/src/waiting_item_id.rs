//! The stable id of a Waiting on you item. The id is a digest of the item's own text, context and link, so an edit to
//! a sibling item leaves it unchanged, and an edit to the item itself gives it a new id. The task fold reads the id from
//! each status write to retire the clicks of items that left the list, and the web_reply package derives every id
//! through this function.

use charliebot_core::event_types::WEB_STATUS;
use charliebot_core::text_repr::sha256_bytes_hex;

use crate::compact::CompactValue;
use crate::event_types::ChatEvent;

/// The item id of a Waiting on you item: the first 16 lowercase hex characters of the SHA-256 of its text, context and
/// link joined by NUL bytes. The caller passes the empty string for an absent context or link.
pub fn item_id(text: &str, context: &str, link: &str) -> String {
  sha256_bytes_hex(format!("{text}\0{context}\0{link}").as_bytes())[..16].to_string()
}

/// Whether `id` has the shape of an item id: 16 lowercase hex characters.
pub fn valid_item_id(id: &str) -> bool {
  id.len() == 16 && id.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// One item of the Waiting on you list that a `web_status` event stores. An absent context or link is empty.
pub struct StoredItem<'a> {
  pub id: String,
  pub text: &'a str,
  pub context: &'a str,
  pub link: &'a str,
}

/// The item ids of the Waiting on you list that a `web_status` event stores. An event with no list names no item.
pub(crate) fn web_status_item_ids(event: &ChatEvent) -> Vec<String> {
  web_status_items(event).into_iter().map(|item| item.id).collect()
}

/// The Waiting on you list that a `web_status` event stores, in list order. An event with no list holds no item.
pub fn web_status_items(event: &ChatEvent) -> Vec<StoredItem<'_>> {
  let items =
    event.get(WEB_STATUS).and_then(|status| status.get("waiting")).and_then(CompactValue::as_array);
  items
    .unwrap_or_default()
    .iter()
    .filter_map(|item| {
      let text = item.get("text").and_then(CompactValue::as_str)?;
      let context = item.get("context").and_then(CompactValue::as_str).unwrap_or_default();
      let link = item.get("link").and_then(CompactValue::as_str).unwrap_or_default();
      Some(StoredItem { id: item_id(text, context, link), text, context, link })
    })
    .collect()
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn item_ids_match_the_hand_checked_vectors() {
    assert_eq!(item_id("核对发布清单", "", ""), "b046aaaad0ad5e9d");
    assert_eq!(item_id("确认发布窗口", "", ""), "1b56d917a013f651");
    assert_eq!(item_id("审阅计划页", "", ""), "d1ac0fd2e9bcc59d");
    assert_eq!(item_id("核对发布清单", "清单缺第 3 项", ""), "1e887cecf76efe03");
  }

  #[test]
  fn an_id_has_sixteen_lowercase_hex_characters() {
    assert!(valid_item_id("b046aaaad0ad5e9d"));
    assert!(!valid_item_id("B046AAAAD0AD5E9D"));
    assert!(!valid_item_id("b046aaaad0ad5e9"));
    assert!(!valid_item_id("zzzzzzzzzzzzzzzz"));
  }
}

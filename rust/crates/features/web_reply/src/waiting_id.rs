//! The identity of a Waiting on you item as the web_reply package reads it, and the write refusal that keeps each id
//! unique within one list. The id is derived in the store (`charliebot_store::waiting_item_id`), so the task fold and
//! this package name an item the same way.

use std::collections::HashMap;

use axum::http::StatusCode;
use charliebot_store::waiting_item_id;

use crate::metadata::WaitingItem;
use crate::reply::WebReplyError;

/// The item id of one Waiting on you item, derived from its own text, context and link.
pub(crate) fn item_id(item: &WaitingItem) -> String {
  waiting_item_id::item_id(
    &item.text,
    item.context.as_deref().unwrap_or_default(),
    item.link.as_deref().unwrap_or_default(),
  )
}

/// Refuse a list whose two items share an id. One click names one id, so the two items would be marked by one click
/// (T1666).
pub(crate) fn refuse_duplicate_items(items: &[WaitingItem]) -> Result<(), WebReplyError> {
  let mut first_position: HashMap<String, usize> = HashMap::new();
  let numbered_items = items.iter().enumerate();
  for (index, item) in numbered_items {
    let position = index + 1;
    if let Some(first) = first_position.insert(item_id(item), position) {
      return Err(WebReplyError::refused(
        StatusCode::BAD_REQUEST,
        format!(
          "Status set refused; nothing was stored:\nWaiting on you items {first} and {position} have the same text, \
           context and link; give each item its own text or context"
        ),
      ));
    }
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  fn item(text: &str, context: Option<&str>) -> WaitingItem {
    WaitingItem {
      text: text.to_string(),
      context: context.map(str::to_string),
      link: None,
      kind: None,
      since: None,
      since_exact: None,
    }
  }

  #[test]
  fn an_item_id_follows_the_item_fields_and_nothing_else() {
    assert_eq!(item_id(&item("核对发布清单", None)), "b046aaaad0ad5e9d");
    assert_eq!(item_id(&item("核对发布清单", Some("清单缺第 3 项"))), "1e887cecf76efe03");
  }

  #[test]
  fn two_items_with_one_text_context_and_link_are_refused_as_a_bad_request() {
    let items =
      [item("确认发布窗口", None), item("核对发布清单", None), item("确认发布窗口", None)];

    let error = refuse_duplicate_items(&items).expect_err("the repeated item is refused");

    let WebReplyError::Refused { status, detail } = error else {
      panic!("a duplicate is a refusal, not a failure");
    };
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(detail.contains("items 1 and 3"), "the refusal names both positions: {detail}");
  }

  #[test]
  fn items_that_differ_in_context_are_both_kept() {
    let items = [item("核对发布清单", None), item("核对发布清单", Some("清单缺第 3 项"))];

    refuse_duplicate_items(&items).expect("the two items have different ids");
  }
}

//! The identity of a Waiting on you item across status sets, and what a set decides by it: each item's start time,
//! and whether the set adds a decision item.

use std::collections::HashMap;

use charliebot_store::metadata::UtcDateTime;

use crate::decision_link;
use crate::metadata::WaitingItem;
use crate::plan_links::PlanLinks;
use crate::reply::WebReplyError;
use crate::waiting_kind;

/// For each new item, the stored item it continues, or `None` for an added item. This is the identity of an item
/// across status sets.
///
/// An item continues the stored item with equal text. The remaining items pair in order within groups of one link
/// target: a registered plan lineage, another link, or no link at all.
fn continued_items<'a>(
  new_items: &[WaitingItem],
  stored_items: &'a [WaitingItem],
  links: &mut PlanLinks,
) -> Result<Vec<Option<&'a WaitingItem>>, WebReplyError> {
  let mut available: Vec<Option<&WaitingItem>> = stored_items.iter().map(Some).collect();
  let mut continued: Vec<Option<&WaitingItem>> = vec![None; new_items.len()];
  let numbered_new_items = new_items.iter().enumerate();
  for (index, item) in numbered_new_items {
    let Some(match_slot) =
      available.iter().position(|stored| stored.is_some_and(|stored| stored.text == item.text))
    else {
      continue;
    };
    continued[index] = available[match_slot].take();
  }
  let mut new_groups: HashMap<String, Vec<usize>> = HashMap::new();
  let mut stored_groups: HashMap<String, Vec<&WaitingItem>> = HashMap::new();
  let numbered_items_to_group = new_items.iter().enumerate();
  for (index, item) in numbered_items_to_group {
    if continued[index].is_none() {
      new_groups.entry(links.target(item)?).or_default().push(index);
    }
  }
  for stored in available.into_iter().flatten() {
    stored_groups.entry(links.target(stored)?).or_default().push(stored);
  }
  for (target, indices) in new_groups {
    let paired = stored_groups.get(&target).map(Vec::as_slice).unwrap_or_default();
    for (index, stored) in indices.into_iter().zip(paired) {
      continued[index] = Some(*stored);
    }
  }
  Ok(continued)
}

/// The new items with each one's start time kept from the stored item it continues; an added item starts `now`.
pub(super) fn assign_since(
  new_items: &[WaitingItem],
  stored_items: &[WaitingItem],
  links: &mut PlanLinks,
  now: UtcDateTime,
) -> Result<Vec<WaitingItem>, WebReplyError> {
  let continued = continued_items(new_items, stored_items, links)?;
  Ok(
    new_items
      .iter()
      .zip(continued)
      .map(|(item, stored)| match stored {
        Some(stored) => {
          WaitingItem { since: stored.since, since_exact: stored.since_exact, ..item.clone() }
        }
        None => WaitingItem { since: Some(now), since_exact: Some(true), ..item.clone() },
      })
      .collect(),
  )
}

/// Refuse a set that adds a decision item while the listed decision items link too many pages
/// (`decision_link::refuse_scattered_questions`).
pub(super) fn refuse_scattered_additions(
  items: &[WaitingItem],
  stored_items: &[WaitingItem],
  links: &mut PlanLinks,
) -> Result<(), WebReplyError> {
  let decisions = |list: &[WaitingItem]| -> Vec<WaitingItem> {
    list.iter().filter(|item| !waiting_kind::is_read(item)).cloned().collect()
  };
  let listed = decisions(items);
  if continued_items(&listed, &decisions(stored_items), links)?.iter().all(Option::is_some) {
    return Ok(());
  }
  decision_link::refuse_scattered_questions(&listed)
}

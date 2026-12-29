//! The chain of archived nodes that a restore reopens, and the reads of it that a caller makes before the control
//! lock. The restore itself is the completion owner's (`restore_chain_locked`).

use std::collections::HashSet;

use charliebot_core::event_types;
use charliebot_store::compact::CompactValue;
use charliebot_store::{ChatEvent, Store, StoreError, StoreResult};

const RESTORE_CHAIN_HOP_LIMIT: usize = 1000;

/// The archived nodes that a restore of `session_id` reopens: the target and each ancestor that is not open, target
/// first.
pub(crate) async fn closed_chain(store: &Store, session_id: &str) -> StoreResult<Vec<String>> {
  let mut chain = Vec::new();
  let mut current = session_id.to_string();
  let mut seen = HashSet::new();
  loop {
    let meta = store.load_task_meta(&current).await?;
    if store.task_state(&current)? == "open" {
      break;
    }
    chain.push(current.clone());
    if meta.task_parent_id.is_none()
      || meta.task_parent_id.as_ref().is_some_and(|parent| seen.contains(parent))
    {
      break;
    }
    seen.insert(current);
    current = meta.task_parent_id.expect("parent id is present after the prior check");
    if chain.len() > RESTORE_CHAIN_HOP_LIMIT {
      return Err(StoreError::conflict(vec![format!(
        "ancestor chain of {session_id} exceeds {RESTORE_CHAIN_HOP_LIMIT} hops"
      )]));
    }
  }
  Ok(chain)
}

/// The node's newest lifecycle fact and its newest close. The first says whether a request already reopened the node;
/// the second is the close that a reopen answers. The walk stops at that close, so it does not read the archives of a
/// long history.
pub(crate) fn newest_lifecycle(
  store: &Store,
  node_id: &str,
) -> StoreResult<(Option<ChatEvent>, Option<ChatEvent>)> {
  let mut latest = None;
  let last_close = store.newest_chat_fact_sync(
    node_id,
    &[event_types::TASK_CLOSED, event_types::TASK_REOPENED],
    |event| {
      let closed =
        event.get("type").and_then(CompactValue::as_str) == Some(event_types::TASK_CLOSED);
      latest.get_or_insert_with(|| event.clone());
      closed.then_some(event)
    },
  )?;
  Ok((latest, last_close))
}

/// Read, before the control lock, what the locked restore reads from files under it, and build each node's live
/// aggregator, whose first build loads the whole log. The locked restore decides on its own reads.
pub(crate) async fn read_ahead(store: &Store, session_id: &str) -> StoreResult<()> {
  for node_id in closed_chain(store, session_id).await? {
    newest_lifecycle(store, &node_id)?;
    store.prime_aggregator(&node_id).await?;
  }
  Ok(())
}

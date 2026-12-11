//! The handbacks that a turn-end check made to a run's turns. A `turn_hooks` record names the run whose turn it
//! continued. The checkpoint's cap and a close's handback count both read the session's log through this leaf module.

use charliebot_core::event_types::TURN_HOOKS;
use charliebot_store::{Store, StoreResult};

/// The field of a `turn_hooks` record that names the run whose turn its blocks continue. A record carries it only when
/// the checkpoint continued that turn, so a block that ended the turn is not counted as a handback.
pub const HANDED_BACK_TO: &str = "handed_back_to";

/// How many blocks of the turn-end check `name` handed the turn of run `run_id` back. Each is a `turn_hooks` record
/// that names the run in `HANDED_BACK_TO` and holds a block of `name`. A close reads the count after the turn ended.
pub fn handbacks(store: &Store, session_id: &str, run_id: &str, name: &str) -> StoreResult<usize> {
  let loaded = store.load_chat_events_shared_sync(session_id)?;
  Ok(
    loaded
      .iter()
      .filter(|event| event.get("type").and_then(charliebot_store::CompactValue::as_str) == Some(TURN_HOOKS))
      .filter(|event| event.get(HANDED_BACK_TO).and_then(charliebot_store::CompactValue::as_str) == Some(run_id))
      .filter(|event| {
        event.get("results").map(charliebot_store::CompactValue::to_value).is_some_and(|results| {
          results
            .as_array()
            .is_some_and(|items| items.iter().any(|result| result["name"] == name && result["result"] == "block"))
        })
      })
      .count(),
  )
}

//! The handbacks that a turn-end check makes to a run's turns: when a check may make one, and how many it made. A
//! `turn_hooks` record names the run whose turn it continued. The checkpoint's cap and a close's handback count both
//! read the session's log through this leaf module.

use charliebot_core::event_types::TURN_HOOKS;
use charliebot_services::FeatureContext;
use charliebot_services::turn::TurnInput;
use charliebot_store::{CompactValue, Store, StoreResult, layout, trigger_files};

/// Whether a turn-end check may hand something back to this worker turn. A turn whose exit is not judged may not: a
/// failed run gets no handback. Nor may a task that is no longer open, or a worker with a pending trigger, which is
/// waiting for its wake. An unreadable trigger file counts as not pending, so a read error cannot pass a check.
pub fn may_hand_back(features: &FeatureContext, input: &TurnInput) -> anyhow::Result<bool> {
  if !input.exit_is_judged() || features.store.task_state(&input.session_id)? != "open" {
    return Ok(false);
  }
  let triggers_dir = layout::triggers_dir(&features.store.session_dir(&input.session_id));
  Ok(trigger_files::pending_trigger_state(triggers_dir).0 == 0)
}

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
      .filter(|event| event.get("type").and_then(CompactValue::as_str) == Some(TURN_HOOKS))
      .filter(|event| event.get(HANDED_BACK_TO).and_then(CompactValue::as_str) == Some(run_id))
      .filter(|event| {
        event.get("results").map(CompactValue::to_value).is_some_and(|results| {
          results.as_array().is_some_and(|items| {
            items.iter().any(|result| result["name"] == name && result["result"] == "block")
          })
        })
      })
      .count(),
  )
}

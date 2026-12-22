//! How pending inputs join turns: the one switch point of the merge rule (plan 1 v3, fork 4).
//!
//! The merge rule is T622 (09-26, the operator's choice). A running turn takes the web messages that arrive during it, and
//! a turn that starts claims every input pending at its start. A chat `@` and a bot's post are never delivered into a
//! running turn: the next turn that starts claims them. The turn rule in `charliebot_chat_threads::listener::turn` reads
//! the inputs a turn claims to decide whether the turn may delegate.
//!
//! The mid-turn delivery (`midturn_delivery::offer`) and the claim at a turn's start (`Dispatcher::claim_input_batch_locked`)
//! both ask this module, so the rule is decided here and nowhere else.

use charliebot_core::event_types;
use charliebot_store::ChatEvent;
use charliebot_store::compact::CompactValue;

/// Whether a pending input is delivered into the turn that is running. Only a web message is.
pub fn joins_running_turn(event: &ChatEvent) -> bool {
  event.get("type").and_then(CompactValue::as_str) == Some(event_types::USER)
}

/// The ids of the pending inputs that a turn starting now claims: every pending input.
pub fn claimed_at_start(pending: &[ChatEvent]) -> Vec<String> {
  pending
    .iter()
    .map(|event| {
      event.get("id").and_then(CompactValue::as_str).map_or("None".to_string(), str::to_string)
    })
    .collect()
}

//! The turn-end spy: a turn contribution that records each `after_turn_end` call. It sits in its own module, so the test
//! module that registers it and the turn-end test that reads its log do not depend on each other.

use std::sync::{Arc, Mutex};

use charliebot_services::turn::TurnContribution;
use charliebot_services::{FeatureContext, HookError, RuntimeHooks};
use charliebot_store::metadata::SessionMetadata;
use futures_util::future::BoxFuture;

/// Each `after_turn_end` call the spy saw: the session, and whether its `master_done` was already written.
pub(super) static TURN_END_CALLS: Mutex<Vec<(String, bool)>> = Mutex::new(Vec::new());

struct TurnEndSpy;

impl TurnContribution for TurnEndSpy {
  fn applies_to_turn(
    &self,
    _features: &FeatureContext,
    _meta: &SessionMetadata,
  ) -> anyhow::Result<bool> {
    Ok(true)
  }

  fn after_turn_end<'a>(
    &'a self,
    features: &'a Arc<FeatureContext>,
    session_id: &'a str,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      let events = features.store.load_chat_events_shared_sync(session_id)?;
      let written = events.iter().any(|event| {
        event.get("type").and_then(charliebot_store::CompactValue::as_str)
          == Some(charliebot_core::event_types::MASTER_DONE)
      });
      TURN_END_CALLS.lock().unwrap().push((session_id.to_string(), written));
      Ok(())
    })
  }
}

pub(super) fn register_turn_end_spy(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.turn_contribution("turn-end-spy", Arc::new(TurnEndSpy))
}

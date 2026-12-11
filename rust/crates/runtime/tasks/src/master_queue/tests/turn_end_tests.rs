//! The turn-end wiring of the master queue: a finished turn reaches each applicable contribution's `after_turn_end` once,
//! before its run's `master_done` is written.

use super::*;

/// Each `after_turn_end` call the spy saw: the session, and whether its `master_done` was already written.
static TURN_END_CALLS: Mutex<Vec<(String, bool)>> = Mutex::new(Vec::new());

struct TurnEndSpy;

impl charliebot_registry::turn::TurnContribution for TurnEndSpy {
  fn applies_to_turn(&self, _meta: &SessionMetadata) -> bool {
    true
  }

  fn after_turn_end<'a>(
    &'a self,
    features: &'a Arc<FeatureContext>,
    session_id: &'a str,
  ) -> futures_util::future::BoxFuture<'a, anyhow::Result<()>> {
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

pub(super) fn register_turn_end_spy(registry: &mut Registry) -> Result<(), RegistryError> {
  registry.turn_contribution("turn-end-spy", Arc::new(TurnEndSpy))
}

/// A turn that ends settles each applicable contribution once, before its run's `master_done` is written: the turn's
/// inputs are still the events after the last `master_done`.
#[tokio::test]
async fn a_turn_end_reaches_each_contribution_before_its_master_done() {
  let home = tempfile::tempdir().unwrap();
  let features = context_features(home.path());
  let queue = Arc::new(MasterQueue::new(test_pool()));
  let on_finish = busy_at_finish(&features, "settled-session", Arc::new(Mutex::new(Vec::new())));

  queue.run_message(refused_turn(&queue, &features, "settled-session", on_finish)).await.unwrap();

  let calls: Vec<(String, bool)> =
    TURN_END_CALLS.lock().unwrap().iter().filter(|(session_id, _)| session_id == "settled-session").cloned().collect();
  assert_eq!(calls, [("settled-session".to_string(), false)]);
}

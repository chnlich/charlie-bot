//! The turn-end wiring of the master queue: a finished turn reaches each applicable contribution's `after_turn_end` once,
//! before its run's `master_done` is written.

use super::turn_end_spy::TURN_END_CALLS;
use super::*;

/// A turn that ends settles each applicable contribution once, before its run's `master_done` is written: the turn's
/// inputs are still the events after the last `master_done`.
#[tokio::test]
async fn a_turn_end_reaches_each_contribution_before_its_master_done() {
  let home = tempfile::tempdir().unwrap();
  let features = context_features(home.path());
  let queue = Arc::new(MasterQueue::new(test_pool(), usage_of(&features)));
  let on_finish = busy_at_finish(&features, "settled-session", Arc::new(Mutex::new(Vec::new())));

  queue.run_message(refused_turn(&queue, &features, "settled-session", on_finish)).await.unwrap();

  let calls: Vec<(String, bool)> = TURN_END_CALLS
    .lock()
    .unwrap()
    .iter()
    .filter(|(session_id, _)| session_id == "settled-session")
    .cloned()
    .collect();
  assert_eq!(calls, [("settled-session".to_string(), false)]);
}

//! Store-backed tests of the on-demand context. A coordinator's signals come from its open worker children only: an
//! archived worker and a logical manager child name other work and contribute nothing to a turn about its own status.

use std::fs;
use std::path::Path;

use crate::test_fixtures;

use super::select_for_turn;

const COORDINATOR_TURN: &str = "Please review the status buttons.";

/// A skill of the synthetic checkout whose description names no other source, with the body `body`.
fn write_skill(checkout: &Path, name: &str, body: &str) {
  let dir = checkout.join("skills").join(name);
  fs::create_dir_all(&dir).unwrap();
  let text = format!("---\nname: {name}\ndescription: Keeps synthetic entries.\n---\n\n{body}\n");
  fs::write(dir.join("SKILL.md"), text).unwrap();
}

#[tokio::test]
async fn a_coordinators_signals_come_from_its_open_worker_children_only() {
  let home = tempfile::tempdir().unwrap();
  let checkout = home.path().join("home");
  let features = test_fixtures::features_with(
    &checkout,
    &checkout,
    &test_fixtures::claude_config(None),
    |hooks| {
      charliebot_backends::drivers::claude_code::register(hooks)?;
      charliebot_web_reply::register(hooks)
    },
  );
  write_skill(&checkout, "archived-ledger", "Archived body.");
  write_skill(&checkout, "manager-ledger", "Manager body.");
  write_skill(&checkout, "open-ledger", "Open body.");
  let coordinator =
    test_fixtures::manager_session(&features, "coordinator", "fable", None, "claude-coordinator")
      .await;
  let archived = test_fixtures::dispatched_worker_session(
    &features,
    &coordinator.id,
    "archived-worker",
    "archived-ledger",
    "/synthetic/archived-checkout",
  )
  .await;
  features.store.archive_session(&archived.id).await.unwrap();
  test_fixtures::named_child_manager_session(
    &features,
    &coordinator.id,
    "manager-child",
    "manager-ledger",
    "claude-manager-child",
  )
  .await;
  test_fixtures::dispatched_worker_session(
    &features,
    &coordinator.id,
    "open-worker",
    "open-ledger",
    "/synthetic/open-checkout",
  )
  .await;
  let session = features.store.get_session(&coordinator.id).await.unwrap().unwrap();

  let next = select_for_turn(&features, &session, COORDINATOR_TURN, false).unwrap();
  assert!(next.text.contains("Open body."), "{}", next.text);
  assert!(!next.text.contains("Archived body."), "{}", next.text);
  assert!(!next.text.contains("Manager body."), "{}", next.text);
}

/// The launch reads only the history from the native session's start. A read in that window stays found after a recycle
/// moved it into an archive.
#[tokio::test]
async fn a_tool_read_that_a_recycle_archived_still_counts() {
  let home = tempfile::tempdir().unwrap();
  let checkout = home.path().join("home");
  let features = test_fixtures::features_with(
    &checkout,
    &checkout,
    &test_fixtures::claude_config(None),
    |hooks| {
      charliebot_backends::drivers::claude_code::register(hooks)?;
      charliebot_web_reply::register(hooks)
    },
  );
  write_skill(&checkout, "open-ledger", "Open body.");
  let session =
    test_fixtures::manager_session(&features, "reader", "fable", None, "claude-reader").await;
  let turn = "Use open-ledger.";
  assert!(select_for_turn(&features, &session, turn, false).unwrap().text.contains("Open body."));
  let read = serde_json::json!({
    "id": "read", "type": "assistant", "timestamp": charliebot_core::utc_datetime::UtcDateTime::now().to_string(),
    "message": {"content": [{"type": "tool_use", "name": "Skill", "input": {"skill": "open-ledger"}}]},
  });
  features.store.persist_and_broadcast(&session.id, read).await.unwrap();
  let later = charliebot_core::utc_datetime::UtcDateTime::parse("2999-01-01T00:00:00Z").unwrap();
  features.store.archive_events_before(&session.id, later).await.unwrap().unwrap();
  let session = features.store.get_session(&session.id).await.unwrap().unwrap();

  let next = select_for_turn(&features, &session, turn, false).unwrap();
  assert!(!next.text.contains("Open body."), "{}", next.text);
}

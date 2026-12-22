//! The chat-listener wake of the `pending-wake` check. A session that holds a listener file on Slack, Discord or Feishu
//! holds a wake, and so does its parent through an open child that holds one. Each case runs on both read paths, which
//! `USE_DIRECT_PENDING_WAKE` chooses between.

use std::collections::BTreeMap;

use charliebot_store::listener_files::{self, ListenerFile};
use serde_json::json;

use super::tests::{archived_open_child_case, block_record, close_task, turn, user_turn, web_turn};
use super::*;
use crate::test_support::Home;

/// The two read paths the switch chooses between: the direct snapshot path, then the legacy tree-page path.
const PATHS: [bool; 2] = [true, false];

/// Writes the listener file of `place` on `platform`, which names `session_id` as the session that listens.
async fn listen(home: &Home, platform: &str, place: &str, session_id: &str) {
  let file = ListenerFile {
    session_id: session_id.to_string(),
    label: format!("{platform} {place}"),
    read_points: BTreeMap::new(),
  };
  let guard = home.features.store.control_lock().await;
  listener_files::write_listener(
    &home.features.store.config().charliebot_home,
    platform,
    place,
    &file,
    &guard,
  )
  .expect("the listener file writes");
}

/// Removes the listener file of `place` on `platform`.
async fn unlisten(home: &Home, platform: &str, place: &str) {
  let guard = home.features.store.control_lock().await;
  listener_files::remove_listener(
    &home.features.store.config().charliebot_home,
    platform,
    place,
    &guard,
  )
  .expect("the listener file removes");
}

/// The check's answer on the read path that `direct` chooses.
async fn answer_on(home: &Home, input: &TurnInput, direct: bool) -> CheckResult {
  check_pending_wake_slow_after(&home.features, input, direct, SLOW_CHECK)
    .await
    .expect("the check answers")
}

/// A web turn whose check has blocked once already, so a miss on it is the notice.
fn after_block(session_id: &str) -> TurnInput {
  let mut events = user_turn();
  events.push(block_record());
  turn(session_id, false, 0, json!({"goal": "a goal", "waiting": []}), events)
}

fn block() -> CheckResult {
  CheckResult::Block(block_reason())
}

fn notice() -> CheckResult {
  CheckResult::Notice(NOTICE.to_string())
}

#[tokio::test]
async fn an_open_manager_with_an_active_listener_passes_on_both_paths() {
  for platform in ["slack", "discord", "feishu"] {
    for direct in PATHS {
      let home = Home::new();
      let root = home.manager("root", None).await;
      listen(&home, platform, "place-1", &root).await;
      let answer = answer_on(&home, &web_turn(&root), direct).await;
      assert_eq!(answer, CheckResult::Pass, "{platform}, direct: {direct}");
    }
  }
}

#[tokio::test]
async fn a_listener_removed_or_moved_to_another_session_stops_the_wake_on_both_paths() {
  for direct in PATHS {
    let home = Home::new();
    let root = home.manager("root", None).await;
    let other = home.manager("other", None).await;
    listen(&home, "slack", "place-1", &root).await;
    assert_eq!(
      answer_on(&home, &web_turn(&root), direct).await,
      CheckResult::Pass,
      "listening, direct: {direct}"
    );

    unlisten(&home, "slack", "place-1").await;
    assert_eq!(
      answer_on(&home, &web_turn(&root), direct).await,
      block(),
      "removed, direct: {direct}"
    );
    assert_eq!(
      answer_on(&home, &after_block(&root), direct).await,
      notice(),
      "removed, direct: {direct}"
    );

    listen(&home, "slack", "place-1", &other).await;
    assert_eq!(
      answer_on(&home, &web_turn(&root), direct).await,
      block(),
      "moved away, direct: {direct}"
    );
    assert_eq!(
      answer_on(&home, &after_block(&root), direct).await,
      notice(),
      "moved away, direct: {direct}"
    );
    assert_eq!(
      answer_on(&home, &web_turn(&other), direct).await,
      CheckResult::Pass,
      "moved to, direct: {direct}"
    );
  }
}

#[tokio::test]
async fn an_open_child_holding_a_listener_passes_its_parent_on_both_paths() {
  for direct in PATHS {
    let home = Home::new();
    let root = home.manager("root", None).await;
    let child = home.child(&root, "child").await;
    listen(&home, "discord", "place-2", &child).await;
    assert_eq!(
      answer_on(&home, &web_turn(&root), direct).await,
      CheckResult::Pass,
      "direct: {direct}"
    );
  }
}

#[tokio::test]
async fn a_closed_child_holding_a_listener_does_not_pass_its_parent_on_both_paths() {
  for direct in PATHS {
    let home = Home::new();
    let root = home.manager("root", None).await;
    let child = home.child(&root, "child").await;
    listen(&home, "feishu", "place-3", &child).await;
    close_task(&home, &child).await;
    assert_eq!(answer_on(&home, &web_turn(&root), direct).await, block(), "direct: {direct}");
  }
}

#[tokio::test]
async fn a_child_archived_by_its_closed_parent_does_not_pass_its_parent_on_both_paths() {
  for direct in PATHS {
    let home = Home::new();
    let root = home.manager("root", None).await;
    let child = home.child(&root, "child").await;
    listen(&home, "slack", "place-4", &child).await;
    close_task(&home, &root).await;
    assert_eq!(answer_on(&home, &web_turn(&root), direct).await, block(), "direct: {direct}");
  }
}

#[tokio::test]
async fn an_operator_dm_place_does_not_wake_its_session_on_both_paths() {
  for direct in PATHS {
    let home = Home::new();
    let root = home.manager("root", None).await;
    // The operator's direct-message place never wakes its session on its own: the platform's hook reads the place's
    // kind from the stored key.
    listen(&home, "slack", "T_TEST-D_TEST-1700000000.000001", &root).await;
    assert_eq!(answer_on(&home, &web_turn(&root), direct).await, block(), "direct: {direct}");
    assert_eq!(answer_on(&home, &after_block(&root), direct).await, notice(), "direct: {direct}");

    // A channel place of the same platform still wakes the session.
    listen(&home, "slack", "T_TEST-C_TEST-1700000000.000001", &root).await;
    assert_eq!(
      answer_on(&home, &web_turn(&root), direct).await,
      CheckResult::Pass,
      "channel place, direct: {direct}"
    );

    // A platform with no listener hook counts every key, whatever its shape.
    unlisten(&home, "slack", "T_TEST-C_TEST-1700000000.000001").await;
    unlisten(&home, "slack", "T_TEST-D_TEST-1700000000.000001").await;
    listen(&home, "discord", "T_TEST-D_TEST-1700000000.000001", &root).await;
    assert_eq!(
      answer_on(&home, &web_turn(&root), direct).await,
      CheckResult::Pass,
      "hookless platform, direct: {direct}"
    );
  }
}

#[tokio::test]
async fn an_archived_child_kept_for_its_running_work_counts_its_listener_on_both_paths() {
  for direct in PATHS {
    let (home, root, child) = archived_open_child_case().await;
    assert_eq!(
      answer_on(&home, &web_turn(&root), direct).await,
      block(),
      "unlistened, direct: {direct}"
    );
    listen(&home, "slack", "place-5", &child).await;
    assert_eq!(
      answer_on(&home, &web_turn(&root), direct).await,
      CheckResult::Pass,
      "listened, direct: {direct}"
    );
  }
}

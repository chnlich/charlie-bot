//! Chat listeners count outside marked lines. Both wake paths and recovered idle checks
//! use the same synthetic homes and the real trigger manager.

use std::collections::BTreeMap;
use std::path::PathBuf;

use charliebot_store::listener_files::{self, ListenerFile};
use charliebot_store::trigger_files::{self, IDLE_CHECK_FILE};
use charliebot_triggers::triggers::TriggerManager;
use serde_json::json;
use time::OffsetDateTime;

use super::tests::{
  add_watched_trigger, archived_open_child_case, block_record, close_task, queued_run, running_run,
  turn, update_metadata, user_turn, web_turn,
};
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
  CheckResult::Block(block_reason(None))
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
async fn a_listened_pull_request_alone_does_not_wake_its_session_on_both_paths() {
  // Passed checks wake nothing, so a session that waits for green checks still gets its reminder.
  for direct in PATHS {
    let home = Home::new();
    let root = home.manager("root", None).await;
    listen(&home, "github", "acme.widgets.7", &root).await;
    assert_eq!(answer_on(&home, &web_turn(&root), direct).await, block(), "direct: {direct}");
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
    listen(&home, "slack", "dm-place", &root).await;
    assert_eq!(answer_on(&home, &web_turn(&root), direct).await, block(), "direct: {direct}");
    assert_eq!(answer_on(&home, &after_block(&root), direct).await, notice(), "direct: {direct}");

    // A channel place of the platform wakes the session, and so does any place of a platform with no listener hook.
    for (platform, key) in [("slack", "channel-place"), ("discord", "dm-place")] {
      listen(&home, platform, key, &root).await;
      let answered = answer_on(&home, &web_turn(&root), direct).await;
      assert_eq!(answered, CheckResult::Pass, "{platform}, direct: {direct}");
      unlisten(&home, platform, key).await;
    }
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

async fn mark(home: &Home, id: &str, value: bool) {
  update_metadata(home, id, |meta| {
    meta.set_extra(WEB_STATUS, json!({"keep_improving":value,"waiting":[]}));
  })
  .await;
}

fn idle_path(home: &Home, id: &str) -> PathBuf {
  home.features.store.session_dir(id).join("triggers").join(IDLE_CHECK_FILE)
}

#[tokio::test]
async fn user_waits_stop_counting_until_the_ancestor_clears_the_mark() {
  for direct in PATHS {
    for listener in [false, true] {
      let home = Home::new();
      let parent = home.manager("parent", None).await;
      let child = home.child(&parent, "child").await;
      if listener {
        listen(&home, "slack", "place", &child).await;
      } else {
        update_metadata(&home, &child, |meta| {
          meta.set_extra(WEB_STATUS, json!({"waiting":[{"text":"answer"}]}));
        })
        .await;
      }
      for marked in [true, false] {
        mark(&home, &parent, marked).await;
        for id in [&parent, &child] {
          let result = answer_on(&home, &web_turn(id), direct).await;
          if marked {
            assert!(matches!(result, CheckResult::Block(_)));
          } else {
            assert_eq!(result, CheckResult::Pass);
          }
        }
      }
    }
  }
}

async fn active_work_prevents_an_idle_check(direct: bool) {
  for descendant in [false, true] {
    for wake in ["run", "trigger", "schedule"] {
      let home = Home::new();
      let root = home.manager("root", None).await;
      mark(&home, &root, true).await;
      let id = if descendant { home.child(&root, "child").await } else { root.clone() };
      match wake {
        "run" => running_run(&home, &home.worker(&id, "worker").await),
        "trigger" => add_watched_trigger(&home, &id).await,
        _ => std::fs::write(home.features.store.config().charliebot_home.join("next-fire"), id)
          .unwrap(),
      }
      assert_eq!(answer_on(&home, &after_block(&root), direct).await, CheckResult::Pass);
      assert!(!idle_path(&home, &root).exists());
    }
  }
}

#[tokio::test]
async fn active_work_on_a_marked_line_prevents_an_idle_check_on_the_direct_path() {
  active_work_prevents_an_idle_check(true).await;
}

#[tokio::test]
async fn active_work_on_a_marked_line_prevents_an_idle_check_on_the_legacy_path() {
  active_work_prevents_an_idle_check(false).await;
}

#[tokio::test]
async fn only_a_successful_second_miss_arms_one_check_outside_the_trigger_limit() {
  for direct in PATHS {
    let home = Home::new();
    let root = home.manager("root", None).await;
    let child = home.child(&root, "child").await;
    mark(&home, &root, true).await;
    let path = idle_path(&home, &child);
    for code in [1, 130] {
      let mut failed = after_block(&child);
      failed.exit_code = code;
      failed.continuation_failed = true;
      assert_eq!(answer_on(&home, &failed, direct).await, CheckResult::Pass);
      assert!(!path.exists());
    }
    for _ in 0..2 {
      assert_eq!(answer_on(&home, &after_block(&child), direct).await, CheckResult::Pass);
      let check = trigger_files::read_trigger(&path).unwrap();
      assert_eq!((check.fire_at.into_inner() - check.created_at.into_inner()).whole_seconds(), 600);
      let records = path.parent().unwrap().read_dir().unwrap().filter(|entry| {
        !charliebot_core::fsutil::is_sibling_name(&entry.as_ref().unwrap().file_name())
      });
      assert_eq!(records.count(), 1);
      for id in [&root, &child] {
        assert!(matches!(answer_on(&home, &web_turn(id), direct).await, CheckResult::Block(_)));
      }
    }
    for _ in 0..5 {
      home
        .handles
        .triggers
        .create_trigger(&child, 3600, "wake", None, None, None, true)
        .await
        .unwrap();
    }
    assert_eq!(home.handles.triggers.list_triggers(&child).await.unwrap().len(), 5);
  }
}

async fn recovered_check_admits_one_input_only_if_still_idle(direct: bool, cases: &[&str]) {
  for &case in cases {
    let home = Home::new();
    let root = home.manager("root", None).await;
    mark(&home, &root, true).await;
    listen(&home, "slack", "place", &root).await;
    assert_eq!(answer_on(&home, &after_block(&root), direct).await, CheckResult::Pass);
    let path = idle_path(&home, &root);
    let mut check = trigger_files::read_trigger(&path).unwrap();
    match case {
      "child" => running_run(&home, &home.worker(&root, "child").await),
      "trigger" => add_watched_trigger(&home, &root).await,
      "running" => running_run(&home, &root),
      "finished" => {
        home.launch_run(&root, "later", &[], &UtcDateTime::now().to_str());
        home.end_run(&root, "later", &UtcDateTime::now().to_str());
      }
      "cleared" => mark(&home, &root, false).await,
      "closed" => close_task(&home, &root).await,
      _ => {}
    }
    let before = home.events(&root);
    check.fire_at = UtcDateTime::now();
    trigger_files::write_trigger(&home.features.store.session_dir(&root), &check).unwrap();
    let dispatch = &home.handles.tasks.dispatch;
    dispatch.set_executor(None);
    let rebuilt = Arc::new(TriggerManager::new(home.features.clone(), dispatch.clone()));
    rebuilt.recover_pending().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
      while trigger_files::read_trigger(&path).unwrap().status == TriggerStatus::Pending {
        tokio::time::sleep(Duration::from_millis(5)).await;
      }
    })
    .await
    .unwrap_or_else(|_| panic!("check did not finish for {case}"));
    let pending = dispatch.pending_inputs(&root).unwrap();
    assert_eq!(pending.len(), usize::from(case == "idle"), "{case}");
    if case != "idle" {
      assert_eq!(home.events(&root), before);
    }
  }
}

const RECOVERED_WITH_NEW_WORK: [&str; 4] = ["idle", "child", "trigger", "running"];
const RECOVERED_AFTER_A_CHANGE: [&str; 3] = ["finished", "cleared", "closed"];

#[tokio::test]
async fn recovered_check_weighs_new_work_on_the_direct_path() {
  recovered_check_admits_one_input_only_if_still_idle(true, &RECOVERED_WITH_NEW_WORK).await;
}

#[tokio::test]
async fn recovered_check_weighs_a_change_on_the_direct_path() {
  recovered_check_admits_one_input_only_if_still_idle(true, &RECOVERED_AFTER_A_CHANGE).await;
}

#[tokio::test]
async fn recovered_check_weighs_new_work_on_the_legacy_path() {
  recovered_check_admits_one_input_only_if_still_idle(false, &RECOVERED_WITH_NEW_WORK).await;
}

#[tokio::test]
async fn recovered_check_weighs_a_change_on_the_legacy_path() {
  recovered_check_admits_one_input_only_if_still_idle(false, &RECOVERED_AFTER_A_CHANGE).await;
}

/// A marked root and the session `depth` levels below it, through a middle session that holds no mark of its own.
async fn marked_line(depth: usize) -> (Home, String, String) {
  let home = Home::new();
  let root = home.manager("root", None).await;
  mark(&home, &root, true).await;
  let mut owner = root.clone();
  for name in ["middle", "leaf"].iter().take(depth) {
    owner = home.child(&owner, name).await;
  }
  (home, root, owner)
}

async fn add_clock_trigger(home: &Home, id: &str, delay_seconds: i64) -> String {
  let triggers = &home.handles.triggers;
  triggers.create_trigger(id, delay_seconds, "wake", None, None, None, true).await.unwrap().id
}

async fn a_clock_only_trigger_holds_no_wake(direct: bool) {
  for depth in 0..=2 {
    let (home, root, owner) = marked_line(depth).await;
    add_clock_trigger(&home, &owner, 3600).await;
    let first = answer_on(&home, &web_turn(&root), direct).await;
    assert!(matches!(first, CheckResult::Block(_)), "depth {depth}");
    assert!(!idle_path(&home, &root).exists());
    assert_eq!(answer_on(&home, &after_block(&root), direct).await, CheckResult::Pass);
    let check = trigger_files::read_trigger(&idle_path(&home, &root)).unwrap();
    assert!(idle_due(&home.features, &root, check.created_at).unwrap(), "depth {depth}");
  }
}

#[tokio::test]
async fn a_clock_only_trigger_holds_no_wake_on_the_direct_path() {
  a_clock_only_trigger_holds_no_wake(true).await;
}

#[tokio::test]
async fn a_clock_only_trigger_holds_no_wake_on_the_legacy_path() {
  a_clock_only_trigger_holds_no_wake(false).await;
}

/// A queued run below the marked line keeps the idle check from waking it: the line has not stopped.
#[tokio::test]
async fn a_queued_run_below_keeps_the_marked_line_from_the_idle_wake() {
  let (home, root, owner) = marked_line(1).await;
  queued_run(&home, &owner, "run-queued");
  assert!(!idle_due(&home.features, &root, UtcDateTime::now()).unwrap());
}

async fn a_watched_trigger_holds_the_wake(direct: bool) {
  for depth in 0..=2 {
    let (home, root, owner) = marked_line(depth).await;
    add_watched_trigger(&home, &owner).await;
    let answer = answer_on(&home, &web_turn(&root), direct).await;
    assert_eq!(answer, CheckResult::Pass, "depth {depth}");
  }
}

async fn an_unmarked_clock_only_trigger_holds_the_wake(direct: bool) {
  for depth in 0..=2 {
    let (home, root, owner) = marked_line(depth).await;
    mark(&home, &root, false).await;
    add_clock_trigger(&home, &owner, 3600).await;
    let answer = answer_on(&home, &web_turn(&root), direct).await;
    assert_eq!(answer, CheckResult::Pass, "depth {depth}");
  }
}

#[tokio::test]
async fn a_watched_trigger_holds_the_wake_on_the_direct_path() {
  a_watched_trigger_holds_the_wake(true).await;
}

#[tokio::test]
async fn a_watched_trigger_holds_the_wake_on_the_legacy_path() {
  a_watched_trigger_holds_the_wake(false).await;
}

#[tokio::test]
async fn an_unmarked_clock_only_trigger_holds_the_wake_on_the_direct_path() {
  an_unmarked_clock_only_trigger_holds_the_wake(true).await;
}

#[tokio::test]
async fn an_unmarked_clock_only_trigger_holds_the_wake_on_the_legacy_path() {
  an_unmarked_clock_only_trigger_holds_the_wake(false).await;
}

#[tokio::test]
async fn a_clock_only_trigger_that_held_no_wake_still_fires() {
  let (home, root, _) = marked_line(0).await;
  let id = add_clock_trigger(&home, &root, 3600).await;
  assert!(matches!(answer_on(&home, &web_turn(&root), true).await, CheckResult::Block(_)));
  // The fire time moves close only after the check, and a second manager recovers it from the file.
  let dir = home.features.store.session_dir(&root);
  let path = dir.join("triggers").join(format!("{id}.json"));
  let mut trigger = trigger_files::read_trigger(&path).unwrap();
  trigger.fire_at = (OffsetDateTime::now_utc() + time::Duration::milliseconds(30)).into();
  trigger_files::write_trigger(&dir, &trigger).unwrap();
  let dispatch = &home.handles.tasks.dispatch;
  dispatch.set_executor(None);
  let rebuilt = Arc::new(TriggerManager::new(home.features.clone(), dispatch.clone()));
  rebuilt.recover_pending().await.unwrap();
  let fired = tokio::time::timeout(Duration::from_secs(5), async {
    loop {
      let current = trigger_files::read_trigger(&path).unwrap();
      if current.status == TriggerStatus::Fired {
        break current;
      }
      tokio::time::sleep(Duration::from_millis(5)).await;
    }
  })
  .await
  .expect("the trigger fires at its time");
  assert!(fired.fired_at.is_some_and(|at| at >= trigger.fire_at));
  assert_eq!(dispatch.pending_inputs(&root).unwrap().len(), 1);
}

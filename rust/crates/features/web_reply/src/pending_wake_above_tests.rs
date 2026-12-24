//! The look that a second miss on a marked line takes at the managers above the stopped session,
//! over synthetic homes and the real trigger manager.

use std::path::PathBuf;

use charliebot_store::metadata::UtcDateTime;
use charliebot_store::trigger_files::{self, IDLE_CHECK_FILE, PendingTrigger, TriggerStatus};
use charliebot_store::{RunOutcome, RunOutcomeKind};
use charliebot_triggers::triggers::TriggerManager;
use serde_json::json;

use super::tests::{block_record, running_run, turn, update_metadata, user_turn};
use super::*;
use crate::test_support::Home;

const RUN: &str = "stopping-run";

async fn mark(home: &Home, id: &str) {
  update_metadata(home, id, |meta| {
    let waiting = json!([{"text": "an answer"}]);
    meta.set_extra(WEB_STATUS, json!({"keep_improving": true, "waiting": waiting}));
  })
  .await;
}

/// Ends a turn of `id` on a second miss while its run is open, and returns the armed check.
async fn second_miss(home: &Home, id: &str) -> PendingTrigger {
  home.handles.tasks.dispatch.set_executor(None);
  home.launch_run(id, RUN, &[], &UtcDateTime::now().to_str());
  let mut events = user_turn();
  events.push(block_record());
  let input = turn(id, false, 0, json!({"waiting": []}), events);
  assert_eq!(check_pending_wake(&home.features, &input).await.unwrap(), CheckResult::Pass);
  trigger_files::read_trigger(&check_path(home, id)).unwrap()
}

fn check_path(home: &Home, id: &str) -> PathBuf {
  home.features.store.session_dir(id).join("triggers").join(IDLE_CHECK_FILE)
}

/// Ends the stopped turn of `id`, then carries its check out in a trigger service rebuilt from the
/// home, with `fire_at` due so that the settled status marks the upward look as done. The fresh
/// trigger id retires the first service's waiter, as a server stop does.
async fn restart_and_finish(
  home: &Home,
  id: &str,
  mut check: PendingTrigger,
  outcome: RunOutcomeKind,
) {
  check.id.push_str("-restarted");
  check.fire_at = UtcDateTime::now();
  trigger_files::write_trigger(&home.features.store.session_dir(id), &check).unwrap();
  let dispatch = &home.handles.tasks.dispatch;
  dispatch.finish_run(id, RUN, RunOutcome::new(outcome)).await.unwrap();
  let rebuilt = Arc::new(TriggerManager::new(home.features.clone(), dispatch.clone()));
  rebuilt.recover_pending().await.unwrap();
  let path = check_path(home, id);
  tokio::time::timeout(Duration::from_secs(5), async {
    while trigger_files::read_trigger(&path).unwrap().status == TriggerStatus::Pending {
      tokio::time::sleep(Duration::from_millis(5)).await;
    }
  })
  .await
  .expect("the check settles");
}

fn inputs(home: &Home, id: &str) -> usize {
  home.handles.tasks.dispatch.pending_inputs(id).unwrap().len()
}

#[tokio::test]
async fn a_stopped_child_wakes_its_idle_parent_once_after_its_turn_ends() {
  let home = Home::new();
  let root = home.manager("root", None).await;
  let child = home.child(&root, "child").await;
  mark(&home, &root).await;
  second_miss(&home, &child).await;
  assert_eq!(inputs(&home, &root), 0, "the child's turn is still open");
  let dispatch = &home.handles.tasks.dispatch;
  dispatch.finish_run(&child, RUN, RunOutcome::new(RunOutcomeKind::Success)).await.unwrap();
  tokio::time::timeout(Duration::from_secs(5), async {
    while inputs(&home, &root) == 0 {
      tokio::time::sleep(Duration::from_millis(5)).await;
    }
  })
  .await
  .expect("the parent is woken");
  assert_eq!(inputs(&home, &root), 1);
  assert!(!check_path(&home, &root).exists());
  let triggers = check_path(&home, &child);
  assert_eq!(triggers.parent().unwrap().read_dir().unwrap().count(), 1);
  let check = trigger_files::read_trigger(&triggers).unwrap();
  assert_eq!(check.status, TriggerStatus::Pending);
  assert_eq!((check.fire_at.into_inner() - check.created_at.into_inner()).whole_seconds(), 600);
}

#[tokio::test]
async fn only_the_nearest_manager_wakes_after_a_restart() {
  let home = Home::new();
  let root = home.manager("root", None).await;
  let middle = home.child(&root, "middle").await;
  let leaf = home.child(&middle, "leaf").await;
  mark(&home, &root).await;
  let check = second_miss(&home, &leaf).await;
  restart_and_finish(&home, &leaf, check, RunOutcomeKind::Success).await;
  assert_eq!((inputs(&home, &middle), inputs(&home, &root)), (1, 0));
}

async fn anything_running_or_scheduled_above_leaves_the_parent_alone(wakes: &[&str]) {
  for &wake in wakes {
    let home = Home::new();
    let root = home.manager("root", None).await;
    let child = home.child(&root, "child").await;
    let sibling = home.child(&root, "sibling").await;
    mark(&home, &root).await;
    let check = second_miss(&home, &child).await;
    match wake {
      "running" => running_run(&home, &root),
      "sibling-run" => running_run(&home, &sibling),
      "schedule" | "sibling-schedule" => {
        let target = if wake == "schedule" { &root } else { &sibling };
        std::fs::write(home.features.store.config().charliebot_home.join("next-fire"), target)
          .unwrap();
      }
      _ => {
        let id = if wake == "trigger" { &root } else { &sibling };
        let triggers = &home.handles.triggers;
        triggers.create_trigger(id, 3600, "wake", None, None, None, true).await.unwrap();
      }
    }
    let before = home.events(&root);
    restart_and_finish(&home, &child, check, RunOutcomeKind::Success).await;
    assert_eq!(home.events(&root), before, "{wake}");
  }
}

#[tokio::test]
async fn a_run_or_a_bound_fire_above_the_stopped_session_leaves_the_parent_alone() {
  let wakes = ["running", "sibling-run", "schedule"];
  anything_running_or_scheduled_above_leaves_the_parent_alone(&wakes).await;
}

#[tokio::test]
async fn a_pending_trigger_above_the_stopped_session_leaves_the_parent_alone() {
  let wakes = ["trigger", "sibling-trigger", "sibling-schedule"];
  anything_running_or_scheduled_above_leaves_the_parent_alone(&wakes).await;
}

#[tokio::test]
async fn no_wake_goes_to_a_manager_above_the_mark() {
  let home = Home::new();
  let top = home.manager("top", None).await;
  let root = home.child(&top, "root").await;
  let child = home.child(&root, "child").await;
  mark(&home, &root).await;
  running_run(&home, &root);
  let check = second_miss(&home, &child).await;
  restart_and_finish(&home, &child, check, RunOutcomeKind::Success).await;
  assert_eq!((inputs(&home, &root), inputs(&home, &top)), (0, 0));
}

#[tokio::test]
async fn a_stopping_turn_that_does_not_succeed_wakes_nothing_above() {
  for outcome in [RunOutcomeKind::Failed, RunOutcomeKind::Interrupted] {
    let home = Home::new();
    let root = home.manager("root", None).await;
    let child = home.child(&root, "child").await;
    mark(&home, &root).await;
    let check = second_miss(&home, &child).await;
    restart_and_finish(&home, &child, check, outcome).await;
    assert_eq!(inputs(&home, &root), 0, "{outcome:?}");
  }
}

#[tokio::test]
async fn recovery_stops_at_the_manager_that_already_handled_the_wake() {
  let home = Home::new();
  let root = home.manager("root", None).await;
  let middle = home.child(&root, "middle").await;
  let leaf = home.child(&middle, "leaf").await;
  mark(&home, &root).await;
  let check = second_miss(&home, &leaf).await;
  let input = format!("{}-restarted-above", check.id);
  let dispatch = &home.handles.tasks.dispatch;
  dispatch
    .admit_input(&middle, "scheduled_trigger", "continue", "system", json!({"input_id": input}))
    .await
    .unwrap();
  home.launch_run(&middle, "handled", &[&input], &UtcDateTime::now().to_str());
  dispatch.finish_run(&middle, "handled", RunOutcome::new(RunOutcomeKind::Success)).await.unwrap();
  restart_and_finish(&home, &leaf, check, RunOutcomeKind::Success).await;
  assert_eq!(inputs(&home, &root), 0);
}

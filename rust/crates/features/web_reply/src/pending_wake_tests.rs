use charliebot_store::test_doubles::InertHooks;
use std::collections::BTreeMap;
use std::fs;

use charliebot_core::event_types::TASK_CLOSE_REQUESTED;
use charliebot_core::test_support::{RecordedEvents, install_events};
use charliebot_store::metadata::{SessionMetadata, UtcDateTime};
use charliebot_store::trigger_files::WatchTarget;
use charliebot_store::{PatchTask, TaskCaller};
use charliebot_triggers::triggers::TriggerManager;
use serde_json::json;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::*;
use crate::test_support::Home;
pub(super) use crate::test_support::{queued_run, queued_run_of_kind, running_run, user_event};

pub(super) fn turn(
  session_id: &str,
  colleague_read_only: bool,
  exit_code: i64,
  status: Value,
  turn: Vec<Value>,
) -> TurnInput {
  TurnInput {
    session_id: session_id.to_string(),
    run_id: "synthetic-run".to_string(),
    colleague_read_only,
    parent_approved: false,
    exit_code,
    continuation_failed: false,
    status,
    status_checked_at: None,
    status_checks: true,
    last_input_provenance: None,
    turn,
  }
}

/// A turn whose only event is the user message it answers.
pub(super) fn user_turn() -> Vec<Value> {
  vec![
    json!({"type": "user", "id": "u1", "content": "go on", "received_at": "2026-11-19T10:00:00Z"}),
  ]
}

/// A web turn with no Waiting on you item: the input every wake case starts from.
pub(super) fn web_turn(session_id: &str) -> TurnInput {
  turn(session_id, false, 0, json!({"goal": "a goal", "waiting": []}), user_turn())
}

/// The first miss of the check, as the turn-end runner records it.
pub(super) fn block_record() -> Value {
  json!({
    "type": TURN_HOOKS,
    "id": "record-1",
    "results": [{"name": PENDING_WAKE_ENTRY, "result": "block", "reason": block_reason(None)}],
  })
}

async fn answer(home: &Home, input: &TurnInput) -> CheckResult {
  check_pending_wake(&home.features, input).await.expect("the check answers")
}

/// Rewrites the metadata of `session_id` after `update`.
pub(super) async fn update_metadata(
  home: &Home,
  session_id: &str,
  update: impl FnOnce(&mut SessionMetadata),
) {
  let mut meta = session_metadata(&home.features, session_id).unwrap();
  update(&mut meta);
  let text = meta.to_json_string(&home.features.hooks.metadata_slots(), true);
  fs::write(home.features.store.metadata_path(session_id), text).expect("the metadata writes");
}

/// Writes one pending trigger for `session_id` that is due at `fire_at`, an RFC 3339 instant.
fn add_pending_trigger_at(home: &Home, session_id: &str, trigger_id: &str, fire_at: &str) {
  let directory = home.features.store.session_dir(session_id).join("triggers");
  fs::create_dir_all(&directory).expect("the triggers directory");
  let record = json!({
    "id": trigger_id,
    "session_id": session_id,
    "fire_at": fire_at,
    "message": "wake",
    "status": "pending",
  });
  fs::write(directory.join(format!("{trigger_id}.json")), record.to_string())
    .expect("the trigger record");
}

/// Writes one pending trigger for `session_id` whose deadline has passed.
fn add_pending_trigger(home: &Home, session_id: &str, trigger_id: &str) {
  add_pending_trigger_at(home, session_id, trigger_id, "2026-11-22T00:00:00Z");
}

/// Registers a pending trigger of `session_id` that watches this test's own process.
pub(super) async fn add_watched_trigger(home: &Home, session_id: &str) {
  let target = WatchTarget::LocalPid {
    pid: i64::from(std::process::id()),
    exit_file: None,
    log: None,
    pid_start: None,
  };
  home
    .handles
    .triggers
    .create_trigger(session_id, 3600, "wake", Some(vec![target]), None, None, true)
    .await
    .expect("the watch registers");
}

#[tokio::test]
async fn a_turn_that_leaves_no_wake_is_blocked_with_the_check_text() {
  let home = Home::new();
  let root = home.manager("root", None).await;
  assert_eq!(answer(&home, &web_turn(&root)).await, CheckResult::Block(block_reason(None)));
}

/// A `--no-wake` message starts no turn, so a turn that claimed one was started by another input. The mark changes
/// nothing: the turn blocks without a wake and passes with one.
#[tokio::test]
async fn a_turn_that_claimed_a_no_wake_message_is_judged_as_any_other_turn() {
  let home = Home::new();
  let root = home.manager("root", None).await;
  let mut events =
    vec![json!({"type": "agent_message", "id": "m1", "content": "fyi", "no_wake": true})];
  events.extend(user_turn());
  let input = turn(&root, false, 0, json!({"goal": "a goal", "waiting": []}), events);
  assert_eq!(answer(&home, &input).await, CheckResult::Block(block_reason(None)));
  add_pending_trigger(&home, &root, "trigger-1");
  assert_eq!(answer(&home, &input).await, CheckResult::Pass);
}

#[tokio::test]
async fn a_miss_after_a_block_in_the_same_turn_passes_with_the_notice_only() {
  let home = Home::new();
  let root = home.manager("root", None).await;
  let mut events = user_turn();
  events.push(block_record());
  let input = turn(&root, false, 0, json!({"goal": "a goal", "waiting": []}), events);
  assert_eq!(answer(&home, &input).await, CheckResult::Notice(NOTICE.to_string()));
}

#[tokio::test]
async fn a_pending_trigger_of_the_session_passes() {
  let home = Home::new();
  let root = home.manager("root", None).await;
  add_pending_trigger(&home, &root, "t0");
  assert_eq!(answer(&home, &web_turn(&root)).await, CheckResult::Pass);
}

/// A watched wait spans the seven-day watch limit, so a trigger due that far ahead still passes the check.
#[tokio::test]
async fn a_pending_trigger_due_at_the_seven_day_watch_limit_passes() {
  let home = Home::new();
  let root = home.manager("root", None).await;
  let fire_at = OffsetDateTime::now_utc() + time::Duration::seconds(MAX_WATCH_WAIT_SECONDS);
  let fire_at = fire_at.format(&Rfc3339).expect("the fire time formats");
  add_pending_trigger_at(&home, &root, "t-watch", &fire_at);
  assert_eq!(answer(&home, &web_turn(&root)).await, CheckResult::Pass);
}

/// The reason names the watch and delay limits from the trigger constants, not the four-hour trigger.
#[test]
fn the_block_reason_states_the_limits_from_the_trigger_constants() {
  let reason = block_reason(None);
  let watch_days = MAX_WATCH_WAIT_SECONDS / 86_400;
  let delay_hours = MAX_TRIGGER_DELAY_SECONDS / 3_600;
  let watch_limit = format!("up to {watch_days} days ({MAX_WATCH_WAIT_SECONDS}s)");
  let check_interval = format!("every {delay_hours} hours");
  let delay_limit = format!("within {delay_hours} hours ({MAX_TRIGGER_DELAY_SECONDS}s)");
  assert!(
    !reason.contains("fires within four hours"),
    "the reason names the four-hour trigger: {reason}"
  );
  let expected = [
    "--watch",
    "--cmd",
    "without a watch",
    watch_limit.as_str(),
    check_interval.as_str(),
    delay_limit.as_str(),
  ];
  for text in expected {
    assert!(reason.contains(text), "the reason lacks {text:?}: {reason}");
  }
}

#[tokio::test]
async fn a_running_worker_passes() {
  let home = Home::new();
  let root = home.manager("root", None).await;
  let worker = home.worker(&root, "worker").await;
  running_run(&home, &worker);
  assert_eq!(answer(&home, &web_turn(&root)).await, CheckResult::Pass);
}

/// A delegated run registers before its process starts, which can take over a minute on a loaded host. The queued
/// run keeps the line active as a running one does, on an unmarked and on a marked line.
#[tokio::test]
async fn a_worker_whose_run_is_queued_to_start_passes() {
  for marked in [false, true] {
    let home = Home::new();
    let root = home.manager("root", None).await;
    if marked {
      update_metadata(&home, &root, |meta| {
        meta.set_extra(WEB_STATUS, json!({"keep_improving": true, "waiting": []}));
      })
      .await;
    }
    let worker = home.worker(&root, "worker").await;
    queued_run(&home, &worker, "run-queued");
    assert_eq!(answer(&home, &web_turn(&root)).await, CheckResult::Pass, "marked: {marked}");
  }
}

#[tokio::test]
async fn a_grandchild_whose_run_is_queued_to_start_passes() {
  let home = Home::new();
  let root = home.manager("root", None).await;
  let manager = home.child(&root, "manager").await;
  let worker = home.worker(&manager, "worker").await;
  queued_run(&home, &worker, "run-queued");
  assert_eq!(answer(&home, &web_turn(&root)).await, CheckResult::Pass);
}

/// A queued run that can no longer start keeps nothing active: one whose launch was withheld, one a stop request
/// settled, one whose task closed, and one that failed.
#[tokio::test]
async fn a_queued_run_that_cannot_start_keeps_nothing_active() {
  for case in ["withheld", "stopped", "closed", "failed"] {
    let home = Home::new();
    let root = home.manager("root", None).await;
    let worker = home.worker(&root, "worker").await;
    queued_run(&home, &worker, "run-queued");
    match case {
      "withheld" => {
        home
          .append(
            &worker,
            json!({"type": "run_launch_withheld", "run_id": "run-queued", "reason": "prompt preparation failed"}),
          )
          .await;
      }
      "stopped" => {
        home.append(&worker, json!({"type": "run_stop_requested", "run_id": "run-queued"})).await;
      }
      "closed" => close_task(&home, &worker).await,
      _ => {
        home
          .append(
            &worker,
            json!({"type": "run_finished", "run_id": "run-queued", "outcome": "failed"}),
          )
          .await;
      }
    }
    assert_eq!(
      answer(&home, &web_turn(&root)).await,
      CheckResult::Block(block_reason(None)),
      "{case}"
    );
    let mut events = user_turn();
    events.push(block_record());
    let input = turn(&root, false, 0, json!({"goal": "a goal", "waiting": []}), events);
    assert_eq!(answer(&home, &input).await, CheckResult::Notice(NOTICE.to_string()), "{case}");
  }
}

/// A queued manager turn with no bound input and no pending input can never start: the dispatcher skips it and the
/// executor leaves it unlaunched, so it keeps nothing active.
#[tokio::test]
async fn a_void_queued_manager_turn_keeps_nothing_active() {
  let home = Home::new();
  let root = home.manager("root", None).await;
  let manager = home.child(&root, "manager").await;
  queued_run_of_kind(&home, &manager, "run-queued", "manager_turn");
  assert_eq!(answer(&home, &web_turn(&root)).await, CheckResult::Block(block_reason(None)));
  let mut events = user_turn();
  events.push(block_record());
  let input = turn(&root, false, 0, json!({"goal": "a goal", "waiting": []}), events);
  assert_eq!(answer(&home, &input).await, CheckResult::Notice(NOTICE.to_string()));
}

/// The same queued manager turn starts once a pending input gives it a turn, so it keeps the line active.
#[tokio::test]
async fn a_queued_manager_turn_with_a_pending_input_passes() {
  let home = Home::new();
  let root = home.manager("root", None).await;
  let manager = home.child(&root, "manager").await;
  queued_run_of_kind(&home, &manager, "run-queued", "manager_turn");
  home.append(&manager, user_event("a message for the manager")).await;
  assert_eq!(answer(&home, &web_turn(&root)).await, CheckResult::Pass);
}

#[tokio::test]
async fn a_worker_holding_a_trigger_passes() {
  let home = Home::new();
  let root = home.manager("root", None).await;
  let worker = home.worker(&root, "worker").await;
  add_pending_trigger(&home, &worker, "t0");
  assert_eq!(answer(&home, &web_turn(&root)).await, CheckResult::Pass);
}

#[tokio::test]
async fn a_worker_listing_waiting_on_you_passes() {
  let home = Home::new();
  let root = home.manager("root", None).await;
  let worker = home.worker(&root, "worker").await;
  update_metadata(&home, &worker, |meta| {
    meta.set_extra(WEB_STATUS, json!({"waiting": [{"text": "an answer"}]}));
  })
  .await;
  assert_eq!(answer(&home, &web_turn(&root)).await, CheckResult::Pass);
}

#[tokio::test]
async fn a_reparented_child_wake_is_visible_to_tree_page_and_pending_wake() {
  let home = Home::new();
  let old_parent = home.manager("old-parent", None).await;
  let new_parent = home.manager("new-parent", None).await;
  let child = home.worker(&old_parent, "moving-child").await;
  update_metadata(&home, &child, |meta| {
    meta.set_extra(WEB_STATUS, json!({"waiting": [{"text": "an answer"}]}));
  })
  .await;

  assert_eq!(answer(&home, &web_turn(&new_parent)).await, CheckResult::Block(block_reason(None)));

  home
    .features
    .store
    .patch_task(
      &child,
      PatchTask { task_parent_id: Some(Some(new_parent.clone())), ..PatchTask::default() },
      TaskCaller::Operator,
      &InertHooks,
    )
    .await
    .expect("the child reparents");

  let page = tree_page(&home.features.store, &[], Some(&new_parent), true, 100, None)
    .expect("the tree page reads");
  let page: Value = serde_json::from_slice(&page).expect("the tree page is JSON");
  assert!(
    page["items"].as_array().unwrap().iter().any(|row| row["id"] == child),
    "the new parent's page includes the moved child"
  );
  assert_eq!(answer(&home, &web_turn(&new_parent)).await, CheckResult::Pass);
}

#[tokio::test]
async fn the_subtree_page_of_a_parent_with_a_held_child_carries_the_childs_held_reason() {
  let home = Home::new();
  let parent = home.manager("held-parent", None).await;
  let child = home.worker(&parent, "held-child").await;
  let reason = HeldRunReason {
    session_id: child.clone(),
    run_id: "run-1".to_string(),
    held_reason: "waits for its turn: 0 held runs ahead; checked every 5 minutes".to_string(),
  };
  let page = subtree_page(&home.features, std::slice::from_ref(&reason), &parent, None)
    .await
    .expect("the subtree page reads");
  let row = page["items"]
    .as_array()
    .unwrap()
    .iter()
    .find(|row| row["id"] == child)
    .expect("the held child is a row of its parent's page");
  assert_eq!(row["held_reason"], reason.held_reason);
}

#[tokio::test]
async fn an_open_child_manager_holding_a_running_worker_passes() {
  let home = Home::new();
  let root = home.manager("root", None).await;
  let manager = home.child(&root, "manager").await;
  let grandchild = home.worker(&manager, "grandchild").await;
  running_run(&home, &grandchild);
  assert_eq!(answer(&home, &web_turn(&root)).await, CheckResult::Pass);
}

#[tokio::test]
async fn a_waiting_on_you_item_of_the_turn_passes() {
  let home = Home::new();
  let root = home.manager("root", None).await;
  let input = turn(
    &root,
    false,
    0,
    json!({"goal": "a goal", "waiting": [{"text": "an answer"}]}),
    user_turn(),
  );
  assert_eq!(answer(&home, &input).await, CheckResult::Pass);
}

#[tokio::test]
async fn a_close_request_a_thread_and_a_turn_that_exited_1_pass() {
  let home = Home::new();
  let root = home.manager("root", None).await;
  let mut close = user_turn();
  close.push(json!({"type": TASK_CLOSE_REQUESTED, "id": "c1"}));
  let cases = [
    ("a close request in this turn", turn(&root, false, 0, json!({"waiting": []}), close)),
    ("a colleague-started thread", turn(&root, true, 0, json!({"waiting": []}), user_turn())),
    ("a turn that exited 1", turn(&root, false, 1, json!({"waiting": []}), user_turn())),
  ];
  for (label, input) in cases {
    assert_eq!(answer(&home, &input).await, CheckResult::Pass, "{label}");
  }
}

#[tokio::test]
async fn a_failed_continuation_that_leaves_no_wake_gets_the_second_miss_notice() {
  let home = Home::new();
  let root = home.manager("root", None).await;
  let mut events = user_turn();
  events.push(json!({
    "type": TURN_HOOKS,
    "id": "record-1",
    "results": [{"name": PENDING_WAKE_ENTRY, "result": "block", "reason": "pending-wake check: blocked"}],
  }));
  let mut input = turn(&root, false, 1, json!({"goal": "a goal", "waiting": []}), events);
  input.continuation_failed = true;
  assert_eq!(answer(&home, &input).await, CheckResult::Notice(NOTICE.to_string()));
}

#[tokio::test]
async fn a_running_101st_child_on_the_last_page_passes() {
  let home = Home::new();
  let root = home.manager("root", None).await;
  for index in 0..101 {
    home.seed_worker(&format!("child-{index:03}"), Some(&root));
  }
  running_run(&home, "child-100");
  assert_eq!(answer(&home, &web_turn(&root)).await, CheckResult::Pass);
}

#[tokio::test]
async fn an_open_idle_101st_child_on_the_last_page_blocks() {
  let home = Home::new();
  let root = home.manager("root", None).await;
  for index in 0..101 {
    home.seed_worker(&format!("child-{index:03}"), Some(&root));
  }
  assert_eq!(answer(&home, &web_turn(&root)).await, CheckResult::Block(block_reason(None)));
}

pub(super) async fn close_task(home: &Home, session_id: &str) {
  home.append(session_id, json!({"type": "task_closed", "outcome": "completed"})).await;
}

/// A closed root, its open child and the child's closed but running worker: the child is archived only by inheritance.
pub(super) async fn archived_open_child_case() -> (Home, String, String) {
  let home = Home::new();
  let root = home.manager("root", None).await;
  let child = home.child(&root, "child").await;
  let grandchild = home.worker(&child, "grandchild").await;
  close_task(&home, &grandchild).await;
  close_task(&home, &root).await;
  running_run(&home, &grandchild);
  (home, root, child)
}

#[tokio::test]
async fn an_archived_open_child_with_a_running_closed_descendant_keeps_its_own_wakes() {
  for wake in ["waiting", "trigger", "schedule"] {
    let (home, root, child) = archived_open_child_case().await;
    match wake {
      "waiting" => {
        update_metadata(&home, &child, |meta| {
          meta.set_extra(WEB_STATUS, json!({"waiting": [{"text": "an answer"}]}));
        })
        .await;
      }
      "trigger" => add_pending_trigger(&home, &child, "t0"),
      _ => {}
    }
    let scheduled =
      if wake == "schedule" { HashSet::from([child.clone()]) } else { HashSet::new() };
    let listened = HashSet::new();
    let snapshot = home.features.store.task_tree_snapshot().expect("the tree snapshot builds");
    let steps = StepTimes::default();
    let direct = subtree_holds_wake_direct(
      &home.features,
      &snapshot,
      &root,
      false,
      &scheduled,
      Some(&listened),
      &steps,
    )
    .expect("the direct subtree answers");
    let legacy =
      subtree_holds_wake(&home.features, &root, false, &scheduled, Some(&listened), &[], &steps)
        .await
        .expect("the tree-page subtree answers");
    assert_eq!(direct, legacy, "{wake}: the direct and tree-page inclusion rules differ");
    assert!(direct, "{wake}: the retained archived child's own wake is read");
    if wake != "schedule" {
      assert_eq!(answer(&home, &web_turn(&root)).await, CheckResult::Pass, "{wake}");
    }
  }
}

#[tokio::test]
async fn an_archived_open_child_without_running_descendant_is_skipped() {
  let home = Home::new();
  let root = home.manager("root", None).await;
  let child = home.child(&root, "child").await;
  update_metadata(&home, &child, |meta| {
    meta.set_extra(WEB_STATUS, json!({"waiting": [{"text": "an answer"}]}));
  })
  .await;
  close_task(&home, &root).await;
  let snapshot = home.features.store.task_tree_snapshot().expect("the tree snapshot builds");
  let scheduled = HashSet::new();
  let listened = HashSet::new();
  let steps = StepTimes::default();
  let direct = subtree_holds_wake_direct(
    &home.features,
    &snapshot,
    &root,
    false,
    &scheduled,
    Some(&listened),
    &steps,
  )
  .expect("the direct subtree answers");
  let legacy =
    subtree_holds_wake(&home.features, &root, false, &scheduled, Some(&listened), &[], &steps)
      .await
      .expect("the tree-page subtree answers");
  assert_eq!(direct, legacy, "the direct and tree-page archived-child filters differ");
  assert!(!direct);
  assert_eq!(answer(&home, &web_turn(&root)).await, CheckResult::Block(block_reason(None)));
}

#[tokio::test]
async fn an_unarchived_parent_pays_for_no_descendant_activity_scan() {
  let home = Home::new();
  let root = home.manager("root", None).await;
  let child = home.child(&root, "child").await;
  let grandchild = home.worker(&child, "grandchild").await;
  close_task(&home, &grandchild).await;
  let calls = home.features.store.task_tree_activity_call_count();
  assert_eq!(answer(&home, &web_turn(&root)).await, CheckResult::Block(block_reason(None)));
  assert_eq!(
    home.features.store.task_tree_activity_call_count() - calls,
    1,
    "only the open child itself is read"
  );
}

#[tokio::test]
async fn the_direct_check_returns_while_the_tree_rows_lock_is_held() {
  let home = Home::new();
  let root = home.manager("root", None).await;
  let store = Arc::clone(&home.features.store);
  let (acquired_send, acquired) = std::sync::mpsc::channel();
  let (release_send, release) = std::sync::mpsc::channel::<()>();
  let parent = root.clone();
  let holder = std::thread::spawn(move || {
    store.with_tree_page_locked_for_test(Some(&parent), || {
      acquired_send.send(()).expect("the acquisition is reported");
      let _ = release.recv();
    });
  });
  acquired.recv_timeout(Duration::from_secs(1)).expect("the holder takes the tree rows lock");
  let locks = home.features.store.tree_rows_lock_count();
  let result = tokio::time::timeout(Duration::from_secs(1), answer(&home, &web_turn(&root)))
    .await
    .expect("the check answers within one second");
  assert_eq!(result, CheckResult::Block(block_reason(None)));
  assert_eq!(home.features.store.tree_rows_lock_count(), locks);
  drop(release_send);
  holder.join().expect("the lock holder finishes");
}

#[tokio::test]
async fn a_trigger_record_without_a_status_reads_as_pending() {
  let home = Home::new();
  let root = home.manager("root", None).await;
  let directory = home.features.store.session_dir(&root).join("triggers");
  fs::create_dir_all(&directory).expect("the triggers directory");
  let record = json!({
    "id": "t0",
    "session_id": &root,
    "fire_at": "2026-11-22T00:00:00Z",
    "message": "wake",
  });
  fs::write(directory.join("t0.json"), record.to_string()).expect("the trigger record");
  assert_eq!(answer(&home, &web_turn(&root)).await, CheckResult::Pass);
}

#[tokio::test]
async fn an_unreadable_triggers_directory_fails_the_check() {
  let home = Home::new();
  let root = home.manager("root", None).await;
  fs::write(home.features.store.session_dir(&root).join("triggers"), "not a directory")
    .expect("the trigger path");
  assert!(check_pending_wake(&home.features, &web_turn(&root)).await.is_err());
}

#[tokio::test]
async fn the_legacy_page_path_still_finds_a_wake() {
  let home = Home::new();
  let root = home.manager("root", None).await;
  add_pending_trigger(&home, &root, "t0");
  assert!(
    wake_found(&home.features, &web_turn(&root), false, &StepTimes::default())
      .await
      .expect("the legacy path answers")
  );
}

/// The events a check logged under `name`, each as its recorded fields with the Debug quotes removed.
fn logged(events: &[BTreeMap<String, String>], name: &str) -> Vec<BTreeMap<String, String>> {
  let unquoted = |value: &String| value.trim_matches('"').to_string();
  events
    .iter()
    .filter(|event| event.get("message").map(unquoted).as_deref() == Some(name))
    .map(|event| event.iter().map(|(key, value)| (key.clone(), unquoted(value))).collect())
    .collect()
}

/// The step names of the `pending_wake_step` events, in the order they were logged.
fn logged_steps(events: &[BTreeMap<String, String>]) -> Vec<String> {
  logged(events, "pending_wake_step").iter().map(|event| event["step"].clone()).collect()
}

#[tokio::test]
async fn a_slow_check_logs_its_total_and_each_step_it_ran() {
  let home = Home::new();
  let root = home.manager("root", None).await;
  let recorded = RecordedEvents::default();
  let _capture = install_events(Arc::new(recorded.clone()));

  let answered =
    check_pending_wake_slow_after(&home.features, &web_turn(&root), true, Duration::ZERO)
      .await
      .expect("the check answers");

  assert_eq!(answered, CheckResult::Block(block_reason(None)));
  let events = recorded.events();
  assert_eq!(
    logged_steps(&events),
    [
      "blocking_pool_wait",
      "status",
      "metadata",
      "listeners",
      "bound_next_fire",
      "pending_triggers",
      "tree_snapshot",
      "subtree_children",
      "subtree_metadata",
      "subtree_triggers",
    ]
  );
  let totals = logged(&events, "pending_wake_slow");
  assert_eq!(totals.len(), 1, "one total line per slow check");
  assert_eq!(totals[0]["session"], root);
}

#[tokio::test]
async fn a_check_under_the_slow_threshold_logs_no_step() {
  let home = Home::new();
  let root = home.manager("root", None).await;
  let recorded = RecordedEvents::default();
  let _capture = install_events(Arc::new(recorded.clone()));

  assert_eq!(
    check_pending_wake(&home.features, &web_turn(&root)).await.expect("the check answers"),
    CheckResult::Block(block_reason(None))
  );

  assert!(logged_steps(&recorded.events()).is_empty());
}

async fn project(home: &Home, name: &str) -> String {
  let id = home.manager(name, None).await;
  let body = format!(
    "Project brief by project lead {id}: facts and agreements that override no rule and widen no approval; skill `project` holds how a project runs.\nA test project"
  );
  let reference = home.features.store.store_prompt_body(&body).unwrap();
  update_metadata(home, &id, |meta| meta.subtree_prompt_ref = Some(reference)).await;
  id
}

async fn fire_project_wake(home: &Home, hours: i64) {
  home.features.store.invalidate_tree_index();
  let dispatch = &home.handles.tasks.dispatch;
  dispatch.set_executor(None);
  let triggers = TriggerManager::new(home.features.clone(), dispatch.clone());
  let at =
    OffsetDateTime::parse("2026-11-10T12:00:00Z", &Rfc3339).unwrap() + time::Duration::hours(hours);
  crate::project_wake::run(
    home.features.clone(),
    &triggers,
    UtcDateTime::parse(&at.format(&Rfc3339).unwrap()).unwrap(),
  )
  .await
  .unwrap();
}

#[tokio::test]
async fn project_wake_waits_a_day_and_remembers_item_identity_across_fires() {
  let home = Home::new();
  let lead = project(&home, "lead").await;
  let other = project(&home, "other").await;
  let dispatch = &home.handles.tasks.dispatch;
  for (text, hour, count) in
    [("first", 23, 0), ("first", 24, 1), ("first", 48, 1), ("second", 48, 2)]
  {
    update_metadata(&home, &lead, |meta| {
      meta.set_extra(
        WEB_STATUS,
        json!({
          "waiting":[{"text":text,"since":"2026-11-10T12:00:00Z"}]
        }),
      )
    })
    .await;
    fire_project_wake(&home, hour).await;
    assert_eq!(dispatch.pending_inputs(&lead).unwrap().len(), count);
    assert!(dispatch.pending_inputs(&other).unwrap().is_empty());
  }
}

#[tokio::test]
async fn project_wake_repeats_once_per_day_until_the_team_finishes() {
  let home = Home::new();
  let lead = project(&home, "lead").await;
  let child = home.child(&lead, "team").await;
  update_metadata(&home, &child, |meta| {
    meta.created_at = UtcDateTime::parse("2026-11-10T12:00:00Z").unwrap()
  })
  .await;
  let dispatch = &home.handles.tasks.dispatch;
  for (hour, count) in [(23, 0), (24, 1), (24, 1), (48, 2)] {
    fire_project_wake(&home, hour).await;
    assert_eq!(dispatch.pending_inputs(&lead).unwrap().len(), count);
  }
  add_pending_trigger(&home, &child, "later");
  fire_project_wake(&home, 72).await;
  assert_eq!(dispatch.pending_inputs(&lead).unwrap().len(), 2);
}

#[tokio::test]
async fn project_wake_allows_finished_teams_to_end_the_turn() {
  let home = Home::new();
  let lead = project(&home, "lead").await;
  let other = home.manager("other", None).await;
  for parent in [&lead, &other] {
    let child = home.child(parent, parent).await;
    assert!(matches!(answer(&home, &web_turn(&child)).await, CheckResult::Block(_)));
    update_metadata(&home, &child, |meta| {
      meta.created_at = UtcDateTime::parse("2026-11-10T12:00:00Z").unwrap();
      meta.set_extra(WEB_STATUS, json!({"waiting":[],"remaining":[]}));
    })
    .await;
    assert_eq!(answer(&home, &web_turn(&child)).await == CheckResult::Pass, parent == &lead);
  }
  fire_project_wake(&home, 72).await;
  assert!(home.handles.tasks.dispatch.pending_inputs(&lead).unwrap().is_empty());
}

#[tokio::test]
async fn project_wake_groups_old_items_and_stopped_teams_by_lead() {
  let home = Home::new();
  let mut projects = Vec::new();
  for name in ["north", "south"] {
    let lead = project(&home, name).await;
    let child = home.child(&lead, &format!("{name} team")).await;
    home.launch_run(&child, "last", &[], "2026-11-10T11:00:00Z");
    home.end_run(&child, "last", "2026-11-10T12:00:00Z");
    update_metadata(&home, &child, |meta| {
      meta.set_extra(WEB_STATUS, json!({"remaining":["ship","later"],"waiting":[]}));
      meta.set_extra("schedule_enabled", json!(true));
      meta.set_extra("schedule_next_run", json!("2026-11-15T12:00:00Z"));
    })
    .await;
    update_metadata(&home, &lead, |meta| {
      meta.set_extra(
        WEB_STATUS,
        json!({"waiting":[{"text":"choose"}],"updated_at":"2026-11-10T12:00:00Z"}),
      );
    })
    .await;
    projects.push((lead, child));
  }
  fire_project_wake(&home, 47).await;
  for (lead, child) in projects {
    let pending = home.handles.tasks.dispatch.pending_inputs(&lead).unwrap();
    assert_eq!(pending.len(), 1);
    let content = pending[0].get("content").unwrap().as_str().unwrap();
    assert_eq!(content.lines().count(), 3);
    assert!(content.starts_with("project-wake: "));
    assert!(content.contains(&lead) && content.contains(&child));
    assert!(content.contains("ship") && !content.contains("later"));
    assert!(content.contains(&charliebot_store::waiting_item_id::item_id("choose", "", "")));
  }
}

/// A team member whose run is queued to start is not stood still: the daily report wakes nothing.
#[tokio::test]
async fn project_wake_a_queued_run_keeps_the_team_active() {
  let home = Home::new();
  let lead = project(&home, "lead").await;
  let child = home.child(&lead, "team").await;
  update_metadata(&home, &child, |meta| {
    meta.created_at = UtcDateTime::parse("2026-11-10T12:00:00Z").unwrap()
  })
  .await;
  queued_run(&home, &child, "run-queued");
  fire_project_wake(&home, 72).await;
  assert!(home.handles.tasks.dispatch.pending_inputs(&lead).unwrap().is_empty());
}

/// A stored Waiting on you item of `session_id`, as a status set before the thread rule left it.
async fn store_waiting_item(home: &Home, session_id: &str) {
  update_metadata(home, session_id, |meta| {
    meta.set_extra(WEB_STATUS, json!({"waiting": [{"text": "Approve the plan"}]}))
  })
  .await;
}

#[tokio::test]
async fn a_stored_item_wakes_a_web_session_and_a_thread_session_is_told_to_post_in_its_thread() {
  let home = Home::new();
  let thread = home.manager("thread", Some(("discord_origin", json!({"thread_id": "T000"})))).await;
  let web = home.manager("web", None).await;
  store_waiting_item(&home, &thread).await;
  store_waiting_item(&home, &web).await;

  assert_eq!(answer(&home, &web_turn(&web)).await, CheckResult::Pass);
  let CheckResult::Block(reason) = answer(&home, &web_turn(&thread)).await else {
    panic!("a thread session with no wake blocks");
  };
  assert_eq!(reason, block_reason(Some("discord")));
  assert!(reason.contains("discord thread"), "{reason}");
  assert!(reason.contains("charliebot discord reply"), "{reason}");
  assert!(!reason.contains("Waiting on you"), "{reason}");
}

#[tokio::test]
async fn a_marked_thread_session_is_told_to_post_each_ask_in_its_thread() {
  let home = Home::new();
  let thread =
    home.manager("marked-thread", Some(("slack_origin", json!({"thread_ts": "1.0"})))).await;
  update_metadata(&home, &thread, |meta| {
    meta.set_extra(
      WEB_STATUS,
      json!({"keep_improving": true, "waiting": [{"text": "Approve the plan"}]}),
    )
  })
  .await;

  let CheckResult::Block(reason) = answer(&home, &web_turn(&thread)).await else {
    panic!("a marked session with no wake blocks");
  };
  assert!(reason.contains("slack thread"), "{reason}");
  assert!(reason.contains("charliebot slack reply"), "{reason}");
  assert!(!reason.contains("Waiting on you"), "{reason}");
}

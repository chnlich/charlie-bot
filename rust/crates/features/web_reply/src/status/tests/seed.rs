//! The provisional Goal seed: a manager session that stores no Goal gets one written into `web_status.goal` before its
//! first instruction snapshot assembles when its task text gives a Goal that passes the Goal form. Input messages are
//! never copied, and a Goal that fails the form leaves the status unset.

use charliebot_store::metadata::{TaskProfile, TaskSpec};
use charliebot_store::{CreateTask, TaskCaller};
use serde_json::{Map, json};

use super::super::seed::seed_goal;
use super::*;
use crate::test_support::Home;

/// A manager session whose task spec carries `task_text` as its task text.
async fn manager_with_task(home: &Home, name: &str, task_text: &str) -> String {
  home
    .features
    .store
    .create_task(
      CreateTask {
        request_id: format!("seed-{name}"),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: Some(TaskSpec { goal: task_text.to_string(), ..TaskSpec::default() }),
        name: Some(name.to_string()),
        backend: None,
        group: None,
        session_id: None,
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await
    .expect("the manager task is created")
    .id
}

/// The Goal the session's stored status holds.
async fn stored_goal(home: &Home, session_id: &str) -> Option<String> {
  stored(home, session_id).await["goal"].as_str().map(str::to_string)
}

#[tokio::test]
async fn a_manager_without_task_text_keeps_its_goal_unset() {
  let home = Home::new();
  let sid = home.manager("seed-input", None).await;
  home.append(&sid, json!({"type": "scheduled_trigger", "content": "Run the nightly sweep"})).await;
  home.append(&sid, json!({"type": "user", "content": "A later message"})).await;

  let meta = home.meta(&sid).await;
  seed_goal(&home.features, &meta).await.expect("the seed runs");

  assert_eq!(stored(&home, &sid).await, Value::Null, "no input message becomes the Goal");
  assert!(status_events(&home, &sid).is_empty());
}

#[tokio::test]
async fn a_manager_with_task_text_seeds_the_goal_section() {
  let home = Home::new();
  let sid = manager_with_task(
    &home,
    "seed-task",
    "## Goal\n\nShip the panel.\n\n## Requester Words\n\n- words",
  )
  .await;

  let meta = home.meta(&sid).await;
  seed_goal(&home.features, &meta).await.expect("the seed writes");

  assert_eq!(stored_goal(&home, &sid).await.as_deref(), Some("Ship the panel."));
}

#[tokio::test]
async fn a_manager_whose_task_goal_fails_the_form_keeps_its_goal_unset() {
  let home = Home::new();
  let multi = manager_with_task(&home, "seed-multi", "## Goal\n\nShip it.\nKeep it.").await;
  let long =
    manager_with_task(&home, "seed-long", &format!("## Goal\n\n{}", "x".repeat(201))).await;

  for sid in [multi, long] {
    let meta = home.meta(&sid).await;
    seed_goal(&home.features, &meta).await.expect("the seed runs");
    assert_eq!(stored(&home, &sid).await, Value::Null, "a Goal that fails the form is not seeded");
    assert!(status_events(&home, &sid).is_empty());
  }
}

#[tokio::test]
async fn a_stored_goal_and_a_worker_keep_their_status_untouched() {
  let home = Home::new();
  let manager = home.manager("seed-kept", None).await;
  set_status(&home.features, &manager, r#"{"goal": "The real goal"}"#)
    .await
    .expect("the set stores");
  let worker = home.worker(&manager, "seed-worker").await;

  for sid in [manager.as_str(), worker.as_str()] {
    let meta = home.meta(sid).await;
    seed_goal(&home.features, &meta).await.expect("the seed runs");
  }

  assert_eq!(stored_goal(&home, &manager).await.as_deref(), Some("The real goal"));
  assert_eq!(stored(&home, &worker).await, Value::Null, "a worker stores no status");
  assert_eq!(status_events(&home, &manager).len(), 1, "only the explicit set recorded an event");
  assert!(status_events(&home, &worker).is_empty());
}

/// A confirmation and a Goal seed read the stored status ahead of the lock; the one stored under it decides.
#[tokio::test]
#[ignore = "integration"]
async fn a_status_stored_while_a_confirmation_or_seed_waits_is_kept() {
  for seeds in [false, true] {
    let home = Home::new();
    let sid = manager_with_task(&home, "session", "## Goal\n\nShip it.").await;
    if !seeds {
      set_status(&home.features, &sid, r#"{"goal": "Ship the panel"}"#).await.unwrap();
    }
    let meta = home.meta(&sid).await;

    let guard = home.features.store.control_lock().await;
    let write = tokio::spawn({
      let (features, sid) = (Arc::clone(&home.features), sid.clone());
      async move {
        if seeds {
          seed_goal(&features, &meta).await.unwrap();
        } else {
          confirm_status(&features, &sid).await.unwrap();
        }
      }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let values = Map::from_iter([(
      STATUS_FIELD.to_string(),
      json!({"goal": "Ship the drawer", "keep_improving": false, "waiting": [], "remaining": [],
        "updated_at": "2026-01-01T00:00:00Z"}),
    )]);
    let store = &home.features.store;
    store.update_task_slot_fields_locked(&guard, &sid, OWNER, values).await.unwrap();
    guard.release().await.unwrap();
    write.await.unwrap();

    assert_eq!(stored(&home, &sid).await["goal"], "Ship the drawer", "seeds: {seeds}");
  }
}

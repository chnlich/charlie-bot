//! The thread-session Waiting on you tests: a session a Slack, Discord or Feishu thread opened refuses a status set
//! that carries items, reads its stored and derived items as none, and keeps no wake state from them, while a web
//! session, a listener without an origin field and a child of a thread session keep today's behavior. The helpers
//! they share are in the status tests module.

use std::collections::BTreeMap;

use charliebot_services::sidebar::SidebarContribution;
use charliebot_store::listener_files::{self, ListenerFile};
use charliebot_store::sidebar_state::HAS_WAITING_ITEMS;
use serde_json::Map;

use super::*;
use crate::login_marks;
use crate::sidebar::WebReplySidebar;
use crate::status_record::status_holds;

/// Each chat platform's origin field, the value a thread session stores under it, and the reply command its refusal
/// names.
fn origin_cases() -> [(&'static str, &'static str, Value); 3] {
  [
    (
      "slack_origin",
      "slack",
      json!({"team_id": "T000", "channel_id": "C000", "thread_ts": "1700000000.000001"}),
    ),
    (
      "discord_origin",
      "discord",
      json!({"guild_id": "G000", "parent_channel_id": "C000", "thread_id": "T000"}),
    ),
    (
      "feishu_origin",
      "feishu",
      json!({"tenant_key": "tk000", "chat_id": "oc000", "root_id": "om000"}),
    ),
  ]
}

/// A manager child under `parent` whose metadata holds `field` with `origin` as its value.
async fn child_with_origin(
  home: &Home,
  parent: &str,
  name: &str,
  field: &str,
  origin: Value,
) -> String {
  let request = CreateTask {
    request_id: format!("child-{name}"),
    task_parent_id: Some(parent.to_string()),
    profile: TaskProfile::Manager,
    task: None,
    name: Some(name.to_string()),
    backend: None,
    group: None,
    session_id: None,
  };
  let mut slots = Map::new();
  slots.insert(field.to_string(), origin);
  home
    .features
    .store
    .create_task(request, TaskCaller::Operator, slots)
    .await
    .expect("the child task is created")
    .id
}

/// The stored status of a thread session that predates the rule: one item with no `kind`, as the recorded cases
/// store.
async fn write_legacy_item(home: &Home, session_id: &str) {
  write_stored_status(
    home,
    session_id,
    json!({
      "goal": "Answer in the thread",
      "now": "Waiting",
      "waiting": [{
        "text": "Approve the rollout",
        "context": "The decision is active now. Options are continue or stop; continue is recommended.",
        "link": home.decision_link(),
        "since": "2026-11-01T00:00:00Z",
        "since_exact": true,
      }],
      "updated_at": "2026-11-01T00:00:00Z",
    }),
  )
  .await;
}

#[tokio::test]
async fn a_thread_session_refuses_a_waiting_set_and_stores_nothing() {
  for (field, platform, origin) in origin_cases() {
    let home = Home::new();
    let sid = home.manager(&format!("thread-{platform}"), Some((field, origin))).await;
    let patch = json!({"waiting": [waiting_item(&home, "Approve the merge")]}).to_string();
    let command = format!("charliebot {platform} reply");

    for (endpoint, uri) in
      [("unread", "/api/internal/web/status/unread"), ("set", "/api/internal/web/status")]
    {
      let (status, response) =
        home.send(Method::POST, uri, Some(json!({"session_id": sid, "text": patch}))).await;
      assert_eq!(status, StatusCode::CONFLICT, "{platform} {endpoint}");
      let detail = response["detail"].as_str().expect("the refusal names its detail");
      assert!(
        detail.contains("Status set refused; nothing was stored"),
        "{platform} {endpoint}: {detail}"
      );
      assert!(detail.contains(&command), "{platform} {endpoint}: {detail}");
      assert_eq!(stored(&home, &sid).await, Value::Null, "{platform} {endpoint}");
      assert!(status_events(&home, &sid).is_empty(), "{platform} {endpoint}");
    }

    let refusal = set_status(&home.features, &sid, &patch).await.expect_err("the set refuses");
    let (status, detail) = match refusal {
      WebReplyError::Refused { status, detail } => (status, detail),
      other => panic!("{platform}: a refusal is expected, got {other:?}"),
    };
    assert_eq!(status, StatusCode::CONFLICT, "{platform}");
    assert!(detail.contains(&command), "{platform}: {detail}");
    unread_waiting(&home.features, &sid, &patch).await.expect_err("the pre-read refuses");

    set_status(&home.features, &sid, r#"{"waiting": []}"#)
      .await
      .unwrap_or_else(|error| panic!("{platform}: an empty waiting list stores: {error:?}"));
    set_status(&home.features, &sid, VALID_SET)
      .await
      .unwrap_or_else(|error| panic!("{platform}: a set without waiting stores: {error:?}"));
    assert_eq!(stored(&home, &sid).await["waiting"], json!([]));
  }
}

#[tokio::test]
async fn a_web_session_and_a_listener_without_an_origin_keep_the_gate() {
  let home = Home::new();
  let plain = home.manager("plain", None).await;
  let listener = home.manager("listener", None).await;
  let guard = home.features.store.control_lock().await;
  listener_files::write_listener(
    &home.root(),
    "slack",
    "C000-1700000000.000001",
    &ListenerFile {
      session_id: listener.clone(),
      label: "Slack #synthetic-channel".to_string(),
      read_points: BTreeMap::new(),
    },
    &guard,
  )
  .expect("the listener file writes");
  drop(guard);

  let patch = json!({"waiting": [waiting_item(&home, "Approve the merge")]}).to_string();
  for sid in [&plain, &listener] {
    check_waiting_item(&home, sid, "Approve the merge").await;
    unread_waiting(&home.features, sid, &patch)
      .await
      .unwrap_or_else(|error| panic!("{sid}: the pre-read refused: {error:?}"));
    set_status(&home.features, sid, &patch)
      .await
      .unwrap_or_else(|error| panic!("{sid}: the set refused: {error:?}"));
    assert_eq!(stored(&home, sid).await["waiting"].as_array().unwrap().len(), 1, "{sid}");
  }
}

#[tokio::test]
async fn a_child_of_a_thread_session_keeps_the_gate() {
  let home = Home::new();
  let thread = home.manager("thread", Some(("discord_origin", json!({"thread_id": "T000"})))).await;
  let child = home.child(&thread, "plain-child").await;

  check_waiting_item(&home, &child, "Approve the merge").await;
  let patch = json!({"waiting": [waiting_item(&home, "Approve the merge")]}).to_string();
  set_status(&home.features, &child, &patch)
    .await
    .expect("a child of a thread session stores its items");
  assert_eq!(stored(&home, &child).await["waiting"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn a_stored_item_of_a_thread_session_reads_as_none_everywhere() {
  let home = Home::new();
  let root = home.manager("root", None).await;
  let thread =
    child_with_origin(&home, &root, "thread-child", "discord_origin", json!({"thread_id": "T000"}))
      .await;
  let web = home.child(&root, "web-child").await;
  write_legacy_item(&home, &thread).await;
  write_legacy_item(&home, &web).await;

  // Its own status read counts the stored item as none; the web child's reads it.
  let own = read_status(&home.features, &thread).await.expect("the status reads");
  assert_eq!(own[WEB_STATUS]["waiting"], json!([]));
  assert_eq!(own["derived_waiting"], json!([]));
  assert_eq!(own["login_waiting"], json!([]));
  assert_eq!(own["descendants"], json!([]));
  let web_read = read_status(&home.features, &web).await.expect("the web status reads");
  assert_eq!(web_read[WEB_STATUS]["waiting"].as_array().unwrap().len(), 1);

  // The parent's status shows no descendant row for it, while the web child's row stands.
  let parent = read_status(&home.features, &root).await.expect("the parent status reads");
  let rows = parent["descendants"].as_array().expect("the parent lists descendants");
  assert!(rows.iter().all(|row| row["session_id"].as_str() != Some(thread.as_str())), "{rows:?}");
  assert!(rows.iter().any(|row| row["session_id"].as_str() == Some(web.as_str())), "{rows:?}");

  // The sidebar flag, the archive gate's holds and the open items give it nothing.
  let flags = WebReplySidebar.row_flags(&home.features.store, &thread);
  assert_eq!(
    flags.iter().find(|(key, _)| *key == HAS_WAITING_ITEMS),
    Some(&(HAS_WAITING_ITEMS, false))
  );
  let meta = home.meta(&thread).await;
  assert!(!status_holds(&meta).expect("the holds read").waiting);
  let items = open_items::open_items(&home.features, &root).await.expect("the open items read");
  assert!(items.iter().all(|item| item.session_id != thread), "{items:?}");
  assert!(items.iter().any(|item| item.session_id == web), "{items:?}");

  // A later set of `now` alone leaves `waiting` empty in the metadata file.
  set_status(&home.features, &thread, VALID_SET).await.expect("the now set stores");
  assert_eq!(stored(&home, &thread).await["waiting"], json!([]));
}

#[tokio::test]
async fn a_derived_item_of_a_thread_session_shows_nowhere_and_a_web_sessions_shows() {
  let home = Home::new();
  let root = home.manager("root", None).await;
  let thread =
    child_with_origin(&home, &root, "thread-child", "slack_origin", json!({"thread_ts": "1.0"}))
      .await;
  let web = home.child(&root, "web-child").await;
  set_derived_waiting(&home.root(), vec![derived_row(&thread), derived_row(&web)]);

  let read = read_status(&home.features, &root).await.expect("the status reads");
  let held: Vec<&str> = read["derived_waiting"]
    .as_array()
    .expect("the status lists its derived items")
    .iter()
    .map(|item| item["session_id"].as_str().expect("an item names its holder"))
    .collect();
  assert_eq!(held, [web.as_str()], "{read}");

  let items = open_items::open_items(&home.features, &root).await.expect("the open items read");
  assert!(items.iter().all(|item| item.session_id != thread), "{items:?}");
  assert!(items.iter().any(|item| item.session_id == web), "{items:?}");

  let flags = WebReplySidebar.row_flags(&home.features.store, &thread);
  assert_eq!(
    flags.iter().find(|(key, _)| *key == HAS_WAITING_ITEMS),
    Some(&(HAS_WAITING_ITEMS, false))
  );
}

#[tokio::test]
async fn a_published_login_row_marks_no_thread_session() {
  let home = Home::new();
  let root = home.manager("root", None).await;
  let thread =
    child_with_origin(&home, &root, "thread-child", "feishu_origin", json!({"root_id": "om000"}))
      .await;
  let web = home.child(&root, "web-child").await;
  login_marks::publish(
    &home.features,
    "synthetic-login",
    login_marks::ticket(),
    &[derived_row(&thread), derived_row(&web)],
  )
  .await;
  assert!(!login_marks::holds(&home.root(), &thread));
  assert!(login_marks::holds(&home.root(), &web));
}

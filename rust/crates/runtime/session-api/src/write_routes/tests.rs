use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::header::{AUTHORIZATION, HeaderValue};
use charliebot_core::config::CREDENTIALS_FILENAME;
use charliebot_core::run_token::{self, RunTokenClaims};
use charliebot_core::test_support::EventSink;
use charliebot_store::{
  AGENT_CREATE_SCOPE_REFUSAL, AGENT_REPARENT_SCOPE_REFUSAL, RunRecord, SIDEBAR_CHANNEL,
  session_channel,
};
use tracing::Event;
use tracing::field::{Field, Visit};

use super::*;
use crate::test_support::{
  answer, create_node, feature_context, feature_context_with_auto, feature_context_with_config,
  json_request, launched_agent_token,
};

struct LogMessage(Arc<Mutex<Vec<String>>>);

impl EventSink for LogMessage {
  fn event(&self, event: &Event<'_>) {
    let mut message = MessageField(String::new());
    event.record(&mut message);
    self.0.lock().expect("captured logs mutex").push(format!(
      "{} {}",
      event.metadata().target(),
      message.0
    ));
  }
}

struct MessageField(String);

impl Visit for MessageField {
  fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
    if field.name() == "message" {
      self.0 = format!("{value:?}");
    }
  }

  fn record_str(&mut self, field: &Field, value: &str) {
    if field.name() == "message" {
      self.0 = value.to_string();
    }
  }
}

/// Captures this thread's events into the returned buffer through the shared test capture, which keeps a callsite
/// another thread reached first enabled for this thread.
fn capture_logs() -> (Arc<Mutex<Vec<String>>>, charliebot_core::test_support::CaptureGuard) {
  let logs = Arc::new(Mutex::new(Vec::new()));
  let guard =
    charliebot_core::test_support::install_events(Arc::new(LogMessage(Arc::clone(&logs))));
  (logs, guard)
}

#[tokio::test]
async fn create_refuses_a_task_field_without_a_request_id() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let (headers, body) = json_request(json!({"task_parent_id": "manager"}));

  let (status, detail) = answer(create_session(State(features), headers, body).await).await;

  assert_eq!(status, StatusCode::BAD_REQUEST);
  assert_eq!(detail, json!({"detail": "request_id is required for task creation"}));
}

#[tokio::test(flavor = "current_thread")]
async fn legacy_create_returns_the_model_logs_and_notifies_after_publishing() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let (logs, _subscriber) = capture_logs();
  let mut sidebar = features.store.subscribe(SIDEBAR_CHANNEL);
  let (headers, body) = json_request(json!({"name": "Synthetic root", "group": "Synthetic group"}));

  let (status, result) = answer(create_session(State(features.clone()), headers, body).await).await;

  assert_eq!(status, StatusCode::OK);
  assert_eq!(result["name"], "Synthetic root");
  assert_eq!(result["group"], "Synthetic group");
  assert_eq!(result["backend"], "synthetic-a");
  assert_eq!(result["profile"], "manager");
  let session_id = result["id"].as_str().expect("created session id");
  let frame: Value =
    serde_json::from_str(&sidebar.recv().await.expect("task tree notification")).unwrap();
  assert_eq!(frame, json!({"type": "task_tree_changed", "session_id": session_id}));
  let events = features.store.load_chat_events_sync(session_id).expect("created chat events");
  assert_eq!(events.len(), 1);
  assert_eq!(events[0]["type"].as_str(), Some("task_created"));
  assert_eq!(events[0]["actor"].as_str(), Some("user"));
  assert!(
    logs.lock().expect("captured logs mutex").iter().any(|line| line.contains("creating_session"))
  );
}

#[tokio::test(flavor = "current_thread")]
async fn v2_create_returns_the_task_and_logs_its_creation() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let (logs, _subscriber) = capture_logs();
  let mut sidebar = features.store.subscribe(SIDEBAR_CHANNEL);
  let (headers, body) =
    json_request(json!({"request_id": "api-v2-root", "profile": "manager", "name": "V2 root"}));

  let (status, result) = answer(create_session(State(features.clone()), headers, body).await).await;

  assert_eq!(status, StatusCode::OK);
  assert_eq!(result["name"], "V2 root");
  assert_eq!(result["profile"], "manager");
  assert_eq!(result["backend"], "synthetic-a");
  let session_id = result["id"].as_str().expect("created task id");
  let frame: Value =
    serde_json::from_str(&sidebar.recv().await.expect("task tree notification")).unwrap();
  assert_eq!(frame["type"], "task_tree_changed");
  assert_eq!(frame["session_id"], session_id);
  let events = features.store.load_chat_events_sync(session_id).expect("created chat events");
  assert_eq!(events[0]["type"].as_str(), Some("task_created"));
  assert_eq!(events[0]["request_id"].as_str(), Some("api-v2-root"));
  assert!(
    logs.lock().expect("captured logs mutex").iter().any(|line| line.contains("task_created"))
  );
}

#[tokio::test]
async fn create_refuses_a_key_no_slot_registered_as_a_model_error() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let (headers, body) = json_request(json!({"name": "Atlas", "presentation": "wide"}));

  let (status, detail) = answer(create_session(State(features), headers, body).await).await;

  assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
  assert_eq!(detail["detail"][0]["loc"], json!(["body"]));
  assert_eq!(detail["detail"][0]["type"], "value_error");
  assert_eq!(detail["detail"][0]["msg"], "Value error, unknown keys ['presentation']");
}

#[tokio::test]
async fn create_refuses_a_registered_slot_value_with_a_wrong_type() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let (headers, body) = json_request(json!({"test_session_value": 4}));

  let (status, detail) = answer(create_session(State(features), headers, body).await).await;

  assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
  assert_eq!(detail["detail"][0]["loc"], json!(["body"]));
  assert_eq!(detail["detail"][0]["type"], "value_error");
}

#[tokio::test]
async fn create_profile_literal_errors_answer_a_value_error_at_profile() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let (headers, body) = json_request(json!({"request_id": "bad-profile", "profile": "reviewer"}));

  let (status, detail) = answer(create_session(State(features), headers, body).await).await;

  assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
  assert_eq!(detail["detail"][0]["loc"], json!(["body", "profile"]));
  assert_eq!(detail["detail"][0]["type"], "value_error");
}

#[tokio::test]
async fn create_refuses_an_unknown_backend_before_it_creates_a_node() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let sessions_dir = features.config.get().expect("test config").sessions_dir();
  let (headers, body) = json_request(json!({"backend": "missing"}));

  let (status, detail) = answer(create_session(State(features.clone()), headers, body).await).await;

  assert_eq!(status, StatusCode::BAD_REQUEST);
  assert_eq!(
    detail["detail"],
    "backend 'missing' is not a backends.options or backends.pools id; valid ids: ['synthetic-a', 'synthetic-b']"
  );
  assert!(!sessions_dir.exists(), "a refused create writes no session");
}

#[tokio::test]
async fn switch_answers_404_for_a_missing_session() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let (headers, body) = json_request(json!({"backend": "claude"}));

  let response = switch_backend(
    State(features),
    State(SessionRouteState(Arc::clone(&handles))),
    AxumPath("ghost".to_string()),
    headers,
    body,
  )
  .await;
  let (status, detail) = answer(response).await;

  assert_eq!(status, StatusCode::NOT_FOUND);
  assert_eq!(detail, json!({"detail": SESSION_NOT_FOUND_DETAIL}));
}

#[tokio::test]
async fn switch_refuses_an_unknown_backend_and_a_body_without_one() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let node = create_node(&features.store, "node", None, TaskProfile::Manager).await;

  let (headers, body) = json_request(json!({"backend": "missing"}));
  let (status, detail) = answer(
    switch_backend(
      State(features.clone()),
      State(SessionRouteState(Arc::clone(&handles))),
      AxumPath(node.id.clone()),
      headers,
      body,
    )
    .await,
  )
  .await;
  assert_eq!(status, StatusCode::BAD_REQUEST);
  assert_eq!(
    detail,
    json!({"detail": "backend 'missing' is not a backends.options or backends.pools id; valid ids: ['synthetic-a', 'synthetic-b']"})
  );

  let (headers, body) = json_request(json!({}));
  let (status, detail) = answer(
    switch_backend(
      State(features),
      State(SessionRouteState(Arc::clone(&handles))),
      AxumPath(node.id),
      headers,
      body,
    )
    .await,
  )
  .await;
  assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
  assert_eq!(detail["detail"][0]["loc"], json!(["body", "backend"]));
  assert_eq!(detail["detail"][0]["type"], "missing");
}

#[tokio::test(flavor = "current_thread")]
async fn backend_switch_same_target_is_quiet_and_new_target_broadcasts_and_audits() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let (logs, _subscriber) = capture_logs();
  let node = create_node(&features.store, "switch-node", None, TaskProfile::Manager).await;
  // The socket's live frames come from the session's open aggregator, which a turn primes before it appends.
  features.store.prime_aggregator(&node.id).await.unwrap();
  let mut sidebar = features.store.subscribe(SIDEBAR_CHANNEL);
  let mut session = features.store.subscribe(&session_channel(&node.id));

  let (headers, body) = json_request(json!({"backend": "synthetic-a"}));
  let (status, result) = answer(
    switch_backend(
      State(features.clone()),
      State(SessionRouteState(Arc::clone(&handles))),
      AxumPath(node.id.clone()),
      headers,
      body,
    )
    .await,
  )
  .await;
  assert_eq!(status, StatusCode::OK);
  assert_eq!(result["backend"], "synthetic-a");
  assert!(
    tokio::time::timeout(std::time::Duration::from_millis(10), sidebar.recv()).await.is_err()
  );
  assert!(
    tokio::time::timeout(std::time::Duration::from_millis(10), session.recv()).await.is_err()
  );

  let updated_at = features.store.read_metadata_fresh(&node.id).unwrap().unwrap().updated_at;
  let (headers, body) = json_request(json!({"backend": "synthetic-b"}));
  let (status, result) = answer(
    switch_backend(
      State(features.clone()),
      State(SessionRouteState(Arc::clone(&handles))),
      AxumPath(node.id.clone()),
      headers,
      body,
    )
    .await,
  )
  .await;
  assert_eq!(status, StatusCode::OK);
  assert_eq!(result["backend"], "synthetic-b");
  let stored = features.store.read_metadata_fresh(&node.id).unwrap().unwrap();
  assert_eq!(stored.updated_at, updated_at, "a switch is no activity");
  let sidebar_frame: Value =
    serde_json::from_str(&sidebar.recv().await.expect("backend sidebar broadcast")).unwrap();
  assert_eq!(
    sidebar_frame,
    json!({"type": "backend_switched", "session_id": node.id, "backend": "synthetic-b"})
  );
  let message_frame: Value =
    serde_json::from_str(&session.recv().await.expect("backend switch message delta")).unwrap();
  assert_eq!(message_frame["type"], "message");
  let audit_frame: Value =
    serde_json::from_str(&session.recv().await.expect("backend audit broadcast")).unwrap();
  assert_eq!(audit_frame["type"], "backend_switched");
  assert_eq!(audit_frame["from"], "synthetic-a");
  assert_eq!(audit_frame["to"], "synthetic-b");
  let events = features.store.load_chat_events_sync(&node.id).expect("backend audit event");
  let audit = events
    .iter()
    .find(|event| event["type"].as_str() == Some("backend_switched"))
    .expect("audit event written");
  assert_eq!(audit["from"].as_str(), Some("synthetic-a"));
  assert_eq!(audit["to"].as_str(), Some("synthetic-b"));
  assert!(audit["previous_native_backend"].is_null());
  assert!(
    logs
      .lock()
      .expect("captured logs mutex")
      .iter()
      .any(|line| line.contains("session_backend_switched"))
  );
}

#[tokio::test]
async fn backend_switch_backfills_the_native_backend_before_auditing() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let node = create_node(&features.store, "native-switch-node", None, TaskProfile::Manager).await;
  features.store.prime_aggregator(&node.id).await.unwrap();
  features.store.persist_cc_session_id(&node.id, "native-conversation", None).await.unwrap();
  let mut session = features.store.subscribe(&session_channel(&node.id));
  let (headers, body) = json_request(json!({"backend": "synthetic-b"}));

  let (status, result) = answer(
    switch_backend(
      State(features.clone()),
      State(SessionRouteState(Arc::clone(&handles))),
      AxumPath(node.id.clone()),
      headers,
      body,
    )
    .await,
  )
  .await;

  assert_eq!(status, StatusCode::OK);
  assert_eq!(result["backend"], "synthetic-b");
  let message_frame: Value =
    serde_json::from_str(&session.recv().await.expect("backend switch message delta")).unwrap();
  assert_eq!(message_frame["type"], "message");
  let event: Value =
    serde_json::from_str(&session.recv().await.expect("backend audit broadcast")).unwrap();
  assert_eq!(event["type"], "backend_switched");
  assert_eq!(event["previous_native_backend"], "synthetic-a");
  assert_eq!(event["previous_native_session_id"], "native-conversation");
  let metadata = features.store.read_metadata_fresh(&node.id).unwrap().unwrap();
  assert_eq!(metadata.native_backend.as_deref(), Some("synthetic-a"));
}

#[tokio::test]
async fn a_backend_switch_reads_back_at_once_through_the_session_detail_route() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let node = create_node(&features.store, "read-back-node", None, TaskProfile::Manager).await;
  // The first read builds the task-tree index while the session still holds its first backend.
  let (status, before) =
    answer(crate::detail::session_detail(State(features.clone()), AxumPath(node.id.clone())).await)
      .await;
  assert_eq!(status, StatusCode::OK);
  assert_eq!(before["backend"], "synthetic-a");

  let (headers, body) = json_request(json!({"backend": "synthetic-b"}));
  let (status, _) = answer(
    switch_backend(
      State(features.clone()),
      State(SessionRouteState(Arc::clone(&handles))),
      AxumPath(node.id.clone()),
      headers,
      body,
    )
    .await,
  )
  .await;
  assert_eq!(status, StatusCode::OK);

  let (status, after) =
    answer(crate::detail::session_detail(State(features.clone()), AxumPath(node.id.clone())).await)
      .await;
  assert_eq!(status, StatusCode::OK);
  assert_eq!(after["backend"], "synthetic-b");
}

#[tokio::test]
async fn rename_answers_the_session_detail_form() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let (logs, _subscriber) = capture_logs();
  let node = create_node(&features.store, "node", None, TaskProfile::Manager).await;
  let mut sidebar = features.store.subscribe(SIDEBAR_CHANNEL);
  let (headers, body) = json_request(json!({"name": "Renamed"}));

  let (status, detail) = answer(
    patch_session(
      State(features.clone()),
      State(SessionRouteState(Arc::clone(&handles))),
      AxumPath(node.id.clone()),
      headers,
      body,
    )
    .await,
  )
  .await;

  assert_eq!(status, StatusCode::OK);
  assert_eq!(detail["name"], "Renamed");
  assert_eq!(detail["work_state"], "idle");
  assert_eq!(detail["task_state"], "open");
  assert_eq!(detail["prompt_rules"], json!({}));
  assert_eq!(detail["run_backend"], Value::Null);
  assert_eq!(detail["ancestors"], json!([]));
  assert_eq!(
    features.store.read_metadata_fresh(&node.id).expect("node read").expect("node").name,
    "Renamed"
  );
  let frame: Value =
    serde_json::from_str(&sidebar.recv().await.expect("rename tree notification")).unwrap();
  assert_eq!(frame, json!({"type": "task_tree_changed", "session_id": node.id}));
  assert!(
    logs.lock().expect("captured logs mutex").iter().any(|line| line.contains("session_renamed"))
  );
}

#[tokio::test]
async fn rename_refuses_an_empty_name_and_an_empty_body() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let node = create_node(&features.store, "node", None, TaskProfile::Manager).await;

  for payload in [json!({"name": ""}), json!({"name": null}), json!({})] {
    let (headers, body) = json_request(payload);
    let response = patch_session(
      State(features.clone()),
      State(SessionRouteState(Arc::clone(&handles))),
      AxumPath(node.id.clone()),
      headers,
      body,
    )
    .await;
    let (status, detail) = answer(response).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(detail, json!({"detail": "rename requires a non-empty name"}));
  }
}

#[tokio::test]
async fn patch_refuses_an_undeclared_key_as_a_model_error() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let node = create_node(&features.store, "node", None, TaskProfile::Manager).await;
  let (headers, body) = json_request(json!({"name": "Renamed", "presentation": "wide"}));

  let (status, detail) = answer(
    patch_session(
      State(features),
      State(SessionRouteState(Arc::clone(&handles))),
      AxumPath(node.id),
      headers,
      body,
    )
    .await,
  )
  .await;

  assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
  assert_eq!(detail["detail"][0]["loc"], json!(["body", "presentation"]));
  assert_eq!(detail["detail"][0]["type"], "extra_forbidden");
}

#[tokio::test]
async fn patch_moves_a_task_under_a_missing_parent_as_404() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let node = create_node(&features.store, "node", None, TaskProfile::Manager).await;
  let (headers, body) = json_request(json!({"task_parent_id": "ghost"}));

  let (status, detail) = answer(
    patch_session(
      State(features),
      State(SessionRouteState(Arc::clone(&handles))),
      AxumPath(node.id),
      headers,
      body,
    )
    .await,
  )
  .await;

  assert_eq!(status, StatusCode::NOT_FOUND);
  assert_eq!(detail, json!({"detail": "task ghost not found"}));
}

#[tokio::test]
async fn demoting_a_manager_with_a_child_is_a_conflict_with_its_blocker() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let root = create_node(&features.store, "root", None, TaskProfile::Manager).await;
  create_node(&features.store, "child", Some(&root.id), TaskProfile::Worker).await;
  let (headers, body) = json_request(json!({"profile": "worker"}));

  let (status, detail) = answer(
    patch_session(
      State(features),
      State(SessionRouteState(Arc::clone(&handles))),
      AxumPath(root.id),
      headers,
      body,
    )
    .await,
  )
  .await;

  let blocker = "demotion to worker requires a task with no child tasks";
  assert_eq!(status, StatusCode::CONFLICT);
  assert_eq!(detail, json!({"detail": {"message": blocker, "blockers": [blocker]}}));
}

#[tokio::test]
async fn a_prompt_edit_answers_the_detail_with_its_rule_reference() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let node = create_node(&features.store, "node", None, TaskProfile::Manager).await;
  let mut sidebar = features.store.subscribe(SIDEBAR_CHANNEL);
  let (headers, body) = json_request(json!({"subtree_prompt": "synthetic rule\n"}));

  let (status, detail) = answer(
    patch_session(
      State(features.clone()),
      State(SessionRouteState(Arc::clone(&handles))),
      AxumPath(node.id.clone()),
      headers,
      body,
    )
    .await,
  )
  .await;

  let expected = features.store.store_prompt_body("synthetic rule\n").expect("prompt body");
  assert_eq!(status, StatusCode::OK);
  assert_eq!(detail["prompt_rules"]["subtree"]["ref"], expected);
  assert_eq!(detail["task_state"], "open");
  assert_eq!(detail["name"], "node");
  let frame: Value =
    serde_json::from_str(&sidebar.recv().await.expect("prompt change tree notification")).unwrap();
  assert_eq!(frame, json!({"type": "task_tree_changed", "session_id": node.id}));
  let events = features.store.load_chat_events_sync(&node.id).expect("prompt change events");
  assert!(events.iter().any(|event| event["type"].as_str() == Some(event_types::PROMPT_CHANGED)));
}

#[tokio::test]
async fn task_field_patch_refuses_an_agent_caller() {
  let (_home, handles) = feature_context();
  let session = CallerIdentity::Session { session_id: "agent-task".to_string() };
  let run = CallerIdentity::Agent {
    claims: RunTokenClaims {
      session_id: "agent-task".to_string(),
      run_id: "agent-run".to_string(),
      agent: "synthetic".to_string(),
    },
  };
  for caller in [session, run] {
    let body = Some(json!({"task": {"goal": "Synthetic task"}}));
    let response = patch(&handles, "agent-task", &caller, body).await.unwrap_err();
    assert_eq!(response.status(), StatusCode::FORBIDDEN, "{caller:?}");
  }
}

/// A child task created by a run that a colleague's message woke is admitted: the server does not refuse agent work, and
/// the prompt rules govern what the run does with it.
#[tokio::test]
async fn a_child_task_create_from_a_started_run_is_admitted() {
  let (home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let manager = create_node(&features.store, "manager", None, TaskProfile::Manager).await;
  let token = launched_agent_token(&home, &features, &manager.id, "manager-run");
  let (mut headers, body) = json_request(json!({
    "request_id": "colleague-child",
    "task_parent_id": manager.id,
    "profile": "manager",
    "task": {"goal": "## Goal\nShip the colleague's page."},
  }));
  headers.insert(
    AUTHORIZATION,
    HeaderValue::from_str(&format!("Bearer {token}")).expect("bearer header"),
  );

  let (status, detail) = answer(create_session(State(features.clone()), headers, body).await).await;

  assert_eq!(status, StatusCode::OK, "{detail}");
  let child_id = detail["id"].as_str().expect("the create answers the child's id");
  assert!(features.store.get_session(child_id).await.expect("read").is_some());
}

/// A run token's manager create needs a Goal in its task text that passes the Goal form: no Goal, several lines, a
/// Markdown heading or more than 200 characters is refused and leaves no session. A one-line Goal of 200 characters
/// creates the child, a worker create asks for no Goal, and the operator's create keeps working without one.
#[tokio::test]
async fn an_agent_manager_create_needs_a_goal_in_its_task_text() {
  let (home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let manager = create_node(&features.store, "manager", None, TaskProfile::Manager).await;
  let token = launched_agent_token(&home, &features, &manager.id, "manager-run");
  let session_count =
    || features.store.list_session_rows(None, None, None).expect("session rows").len();
  let agent_create = |request_id: &str, profile: &str, task: Option<Value>| {
    let mut body = json!({
      "request_id": request_id,
      "task_parent_id": manager.id.clone(),
      "profile": profile,
    });
    if let Some(task) = task {
      body["task"] = task;
    }
    let (mut headers, body) = json_request(body);
    headers.insert(
      AUTHORIZATION,
      HeaderValue::from_str(&format!("Bearer {token}")).expect("bearer header"),
    );
    (headers, body)
  };
  let refused_goals: [(&str, Option<Value>); 5] = [
    ("no-task", None),
    ("blank-task", Some(json!({"goal": "  \n"}))),
    ("multi-line", Some(json!({"goal": "## Goal\nShip it.\nKeep it."}))),
    ("heading", Some(json!({"goal": "## Goal\n# Ship it"}))),
    ("long", Some(json!({"goal": format!("## Goal\n{}", "x".repeat(201))}))),
  ];
  for (request_id, task) in refused_goals {
    let before = session_count();
    let (headers, body) = agent_create(request_id, "manager", task);
    let (status, detail) =
      answer(create_session(State(features.clone()), headers, body).await).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{request_id}: {detail}");
    assert!(detail["detail"].as_str().is_some_and(|text| text.contains("Goal")), "{detail}");
    assert_eq!(session_count(), before, "{request_id} left a session");
  }

  let goal_line = format!("{}{}", "Ship the release with its notes. ", "x".repeat(200 - 33));
  assert_eq!(goal_line.chars().count(), 200);
  let task_text = format!("## Goal\n{goal_line}");
  let (headers, body) = agent_create("valid-goal", "manager", Some(json!({"goal": task_text})));
  let (status, detail) = answer(create_session(State(features.clone()), headers, body).await).await;
  assert_eq!(status, StatusCode::OK, "{detail}");
  let child_id = detail["id"].as_str().expect("the create answers the child's id");
  let stored = features
    .store
    .read_metadata_fresh(child_id)
    .expect("created task reads")
    .expect("created task exists")
    .task
    .expect("created task record")
    .goal;
  assert_eq!(stored, task_text, "the task text keeps its Goal section");

  let (headers, body) =
    agent_create("worker-child", "worker", Some(json!({"goal": "fix the flake\nrun the suite"})));
  let (status, detail) = answer(create_session(State(features.clone()), headers, body).await).await;
  assert_eq!(status, StatusCode::OK, "a worker create asks for no Goal form: {detail}");

  let (headers, body) = json_request(json!({
    "request_id": "operator-manager",
    "task_parent_id": manager.id,
    "profile": "manager",
  }));
  let (status, detail) = answer(create_session(State(features.clone()), headers, body).await).await;
  assert_eq!(
    status,
    StatusCode::OK,
    "the operator's create keeps working without a Goal: {detail}"
  );
}

/// A run token resolves through `resolve_caller` to the agent path. A move inside the caller's subtree lands with
/// the caller on its fact. A move of the caller's own task is the scope refusal, and a name-only body stays the
/// rename.
#[tokio::test]
async fn a_run_token_reparents_only_inside_its_own_subtree() {
  let (home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let access_key = "synthetic-access-key";
  std::fs::write(
    home.path().join(CREDENTIALS_FILENAME),
    format!("charliebot:\n  access_key: {access_key}\n"),
  )
  .expect("credentials file");
  let manager = create_node(&features.store, "manager", None, TaskProfile::Manager).await;
  let child = create_node(&features.store, "child", Some(&manager.id), TaskProfile::Manager).await;
  let grandchild =
    create_node(&features.store, "grandchild", Some(&child.id), TaskProfile::Manager).await;
  let sibling =
    create_node(&features.store, "sibling", Some(&manager.id), TaskProfile::Manager).await;
  let run_path = features.store.run_metadata_path(&manager.id, "manager-run");
  std::fs::create_dir_all(run_path.parent().expect("run directory")).expect("run directory");
  let run = json!({"id": "manager-run", "session_id": manager.id, "kind": "manager_turn", "pid": 424242, "pid_start": "1"});
  std::fs::write(&run_path, run.to_string()).expect("launched run record");
  let claims = RunTokenClaims {
    session_id: manager.id.clone(),
    run_id: "manager-run".to_string(),
    agent: "synthetic".to_string(),
  };
  let bearer =
    format!("Bearer {}", run_token::sign_run_token(&claims, access_key).expect("run token"));
  let agent_request = |payload: Value| {
    let (mut headers, body) = json_request(payload);
    headers.insert(AUTHORIZATION, HeaderValue::from_str(&bearer).expect("bearer header"));
    (headers, body)
  };

  let (headers, body) = agent_request(json!({"task_parent_id": sibling.id}));
  let response = patch_session(
    State(features.clone()),
    State(SessionRouteState(Arc::clone(&handles))),
    AxumPath(grandchild.id.clone()),
    headers,
    body,
  )
  .await;
  let (status, detail) = answer(response).await;
  assert_eq!(status, StatusCode::OK);
  assert_eq!(detail["task_parent_id"], json!(sibling.id));
  let events = features.store.load_chat_events_sync(&grandchild.id).expect("moved task events");
  let fact = events
    .iter()
    .find(|event| event["type"].as_str() == Some(event_types::TASK_REPARENTED))
    .unwrap();
  assert_eq!(fact["actor"].as_str(), Some("agent"));
  assert_eq!(fact["caller_session_id"].as_str(), Some(manager.id.as_str()));

  let (headers, body) = agent_request(json!({"task_parent_id": sibling.id}));
  let response = patch_session(
    State(features.clone()),
    State(SessionRouteState(Arc::clone(&handles))),
    AxumPath(manager.id.clone()),
    headers,
    body,
  )
  .await;
  assert_eq!(
    answer(response).await,
    (StatusCode::FORBIDDEN, json!({"detail": AGENT_REPARENT_SCOPE_REFUSAL}))
  );

  let (headers, body) = agent_request(json!({"name": "Renamed"}));
  let response = patch_session(
    State(features.clone()),
    State(SessionRouteState(Arc::clone(&handles))),
    AxumPath(grandchild.id.clone()),
    headers,
    body,
  )
  .await;
  let (status, detail) = answer(response).await;
  assert_eq!(status, StatusCode::OK);
  assert_eq!(detail["name"], "Renamed");
}

#[tokio::test]
async fn a_run_token_sets_the_approver_only_inside_its_own_subtree() {
  let (home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let access_key = "synthetic-access-key";
  std::fs::write(
    home.path().join(CREDENTIALS_FILENAME),
    format!("charliebot:\n  access_key: {access_key}\n"),
  )
  .expect("credentials file");
  let manager = create_node(&features.store, "manager", None, TaskProfile::Manager).await;
  let child = create_node(&features.store, "child", Some(&manager.id), TaskProfile::Manager).await;
  let grandchild =
    create_node(&features.store, "grandchild", Some(&child.id), TaskProfile::Manager).await;
  let outside = create_node(&features.store, "outside", None, TaskProfile::Manager).await;
  let run_path = features.store.run_metadata_path(&manager.id, "manager-run");
  std::fs::create_dir_all(run_path.parent().expect("run directory")).expect("run directory");
  let run = json!({"id": "manager-run", "session_id": manager.id, "kind": "manager_turn", "pid": 424242, "pid_start": "1"});
  std::fs::write(&run_path, run.to_string()).expect("launched run record");
  let claims = RunTokenClaims {
    session_id: manager.id.clone(),
    run_id: "manager-run".to_string(),
    agent: "synthetic".to_string(),
  };
  let bearer =
    format!("Bearer {}", run_token::sign_run_token(&claims, access_key).expect("run token"));
  let agent_request = |payload: Value| {
    let (mut headers, body) = json_request(payload);
    headers.insert(AUTHORIZATION, HeaderValue::from_str(&bearer).expect("bearer header"));
    (headers, body)
  };
  let approver_of = |session_id: &str| {
    features
      .store
      .read_metadata_fresh(session_id)
      .expect("task metadata reads")
      .expect("task exists")
      .task
      .map_or(TaskApprover::User, |task| task.approver)
  };

  let (headers, body) = agent_request(json!({"approver": "parent"}));
  let response = patch_session(
    State(features.clone()),
    State(SessionRouteState(Arc::clone(&handles))),
    AxumPath(grandchild.id.clone()),
    headers,
    body,
  )
  .await;
  assert_eq!(answer(response).await.0, StatusCode::OK);
  assert_eq!(approver_of(&grandchild.id), TaskApprover::Parent);

  let (headers, body) = agent_request(json!({"approver": "user"}));
  let response = patch_session(
    State(features.clone()),
    State(SessionRouteState(Arc::clone(&handles))),
    AxumPath(child.id.clone()),
    headers,
    body,
  )
  .await;
  assert_eq!(answer(response).await.0, StatusCode::OK);
  assert_eq!(approver_of(&child.id), TaskApprover::User);

  for target in [&manager.id, &outside.id] {
    let (headers, body) = agent_request(json!({"approver": "parent"}));
    let response = patch_session(
      State(features.clone()),
      State(SessionRouteState(Arc::clone(&handles))),
      AxumPath(target.clone()),
      headers,
      body,
    )
    .await;
    assert_eq!(
      answer(response).await,
      (StatusCode::FORBIDDEN, json!({"detail": AGENT_REPARENT_SCOPE_REFUSAL}))
    );
  }
  assert_eq!(approver_of(&manager.id), TaskApprover::User);

  let (headers, body) = agent_request(json!({"approver": "parent", "name": "Renamed"}));
  let response = patch_session(
    State(features.clone()),
    State(SessionRouteState(Arc::clone(&handles))),
    AxumPath(grandchild.id.clone()),
    headers,
    body,
  )
  .await;
  assert_eq!(answer(response).await.0, StatusCode::FORBIDDEN);
  assert_eq!(approver_of(&grandchild.id), TaskApprover::Parent);
}

#[tokio::test]
async fn create_writes_the_approver_from_the_task_object_into_the_task_record() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let manager = create_node(&features.store, "manager", None, TaskProfile::Manager).await;
  let (headers, body) = json_request(json!({
    "request_id": "parent-approved-child",
    "task_parent_id": manager.id,
    "profile": "manager",
    "task": {"goal": "deliver the page", "approver": "parent"},
  }));
  let response = create_session(State(features.clone()), headers, body).await;
  let (status, created) = answer(response).await;
  assert_eq!(status, StatusCode::OK);
  let approver = features
    .store
    .read_metadata_fresh(created["id"].as_str().expect("created id"))
    .expect("created task reads")
    .expect("created task exists")
    .task
    .expect("created task record exists")
    .approver;
  assert_eq!(approver, TaskApprover::Parent);

  let (headers, body) = json_request(json!({
    "request_id": "approver-outside-task",
    "task_parent_id": manager.id,
    "profile": "manager",
    "task": {"goal": "deliver the page"},
    "approver": "parent",
  }));
  let (status, _) = answer(create_session(State(features.clone()), headers, body).await).await;
  assert!(status.is_client_error(), "the approver travels only inside the task object: {status}");
}

#[tokio::test]
async fn patch_refuses_an_approver_inside_the_task_object() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let manager = create_node(&features.store, "manager", None, TaskProfile::Manager).await;
  let (headers, body) =
    json_request(json!({"task": {"goal": "deliver the page", "approver": "parent"}}));
  let response = patch_session(
    State(features.clone()),
    State(SessionRouteState(Arc::clone(&handles))),
    AxumPath(manager.id.clone()),
    headers,
    body,
  )
  .await;
  let (status, _) = answer(response).await;
  assert!(status.is_client_error(), "a PATCH sets the approver at its top level: {status}");
}

/// A create request that still names the retired acceptance and context-refs lists is accepted. The record keeps the
/// goal, and the saved metadata holds neither list.
#[tokio::test]
async fn a_create_request_with_the_retired_task_lists_stores_the_goal_alone() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let manager = create_node(&features.store, "manager", None, TaskProfile::Manager).await;
  let (headers, body) = json_request(json!({
    "request_id": "retired-lists-child",
    "task_parent_id": manager.id,
    "profile": "manager",
    "task": {"goal": "deliver the page", "acceptance": ["the page renders"], "context_refs": ["docs/page.md"]},
  }));
  let (status, created) =
    answer(create_session(State(features.clone()), headers, body).await).await;
  assert_eq!(status, StatusCode::OK);

  let id = created["id"].as_str().expect("created id");
  let task = features
    .store
    .read_metadata_fresh(id)
    .expect("created task reads")
    .expect("created task exists")
    .task;
  assert_eq!(task.expect("created task record exists").goal, "deliver the page");
  let saved = std::fs::read_to_string(features.store.metadata_path(id)).expect("metadata is saved");
  assert!(!saved.contains("acceptance") && !saved.contains("context_refs"), "{saved}");
}

#[tokio::test]
async fn an_agent_create_outside_its_own_task_is_forbidden() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let body = Some(json!({
    "request_id": "agent-outside",
    "task_parent_id": "foreign-task",
    "profile": "worker",
  }));
  let caller = CallerIdentity::Agent {
    claims: RunTokenClaims {
      session_id: "agent-task".to_string(),
      run_id: "agent-run".to_string(),
      agent: "synthetic".to_string(),
    },
  };

  let response = create(&features, &caller, body).await.unwrap_err();
  let (status, detail) = answer(response).await;

  assert_eq!(status, StatusCode::FORBIDDEN);
  assert_eq!(detail, json!({"detail": AGENT_CREATE_SCOPE_REFUSAL}));
}

const AUTO_CONFIG: &str = "\
backends:
  options:
    - {id: synthetic-a, label: Synthetic A, type: synthetic, model: model-a, billing: subscription}
    - {id: synthetic-b, label: Synthetic B, type: synthetic, model: model-b, billing: payg}
  pools:
    - id: auto
      label: Auto
      rule: priority
      members:
        - synthetic-a
        - synthetic-b
";

#[tokio::test]
async fn create_and_switch_accept_auto_only_when_the_config_lists_it() {
  let (_home, handles) = feature_context_with_auto(AUTO_CONFIG);
  let features = Arc::clone(&handles.features);
  let (headers, body) =
    json_request(json!({"request_id": "auto-root", "profile": "manager", "backend": "auto"}));
  let (status, created) =
    answer(create_session(State(features.clone()), headers, body).await).await;
  assert_eq!(status, StatusCode::OK, "{created}");
  assert_eq!(created["backend"], "auto");

  let node = create_node(&features.store, "auto-switch-node", None, TaskProfile::Manager).await;
  let (headers, body) = json_request(json!({"backend": "auto"}));
  let (status, switched) = answer(
    switch_backend(
      State(features.clone()),
      State(SessionRouteState(Arc::clone(&handles))),
      AxumPath(node.id.clone()),
      headers,
      body,
    )
    .await,
  )
  .await;
  assert_eq!(status, StatusCode::OK);
  assert_eq!(switched["backend"], "auto");
  assert_eq!(features.store.read_metadata_fresh(&node.id).unwrap().unwrap().backend, "auto");
}

/// A config whose `backends.calls.new_session` names the second option.
const NEW_SESSION_CONFIG: &str = "\
backends:
  options:
    - {id: synthetic-a, label: Synthetic A, type: synthetic, model: model-a, billing: subscription}
    - {id: synthetic-b, label: Synthetic B, type: synthetic, model: model-b, billing: payg}
  calls:
    new_session: synthetic-b
";

#[tokio::test]
async fn create_takes_the_new_session_target_when_the_request_names_no_backend() {
  let (_home, handles) = feature_context_with_config(NEW_SESSION_CONFIG);
  let features = Arc::clone(&handles.features);
  let (headers, body) =
    json_request(json!({"request_id": "new-session-root", "profile": "manager"}));

  let (status, created) =
    answer(create_session(State(features.clone()), headers, body).await).await;

  assert_eq!(status, StatusCode::OK, "{created}");
  assert_eq!(created["backend"], "synthetic-b");
}

#[tokio::test]
async fn create_without_a_new_session_target_is_refused_with_missing_backend_option() {
  let (_home, handles) = feature_context_with_config(
    "backends:\n  options:\n    - {id: synthetic-a, label: Synthetic A, type: synthetic, model: model-a}\n",
  );
  let features = Arc::clone(&handles.features);
  let (headers, body) = json_request(json!({"name": "Synthetic root"}));

  let (status, refused) =
    answer(create_session(State(features.clone()), headers, body).await).await;

  assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
  assert_eq!(refused["detail"], MISSING_BACKEND_OPTION);
}

#[tokio::test]
async fn the_backend_id_auto_is_refused_when_no_pool_names_it() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let (headers, body) = json_request(json!({"request_id": "auto-root", "backend": "auto"}));
  let (status, detail) = answer(create_session(State(features), headers, body).await).await;
  assert_eq!(status, StatusCode::BAD_REQUEST);
  assert!(
    detail["detail"]
      .as_str()
      .expect("detail text")
      .contains("valid ids: ['synthetic-a', 'synthetic-b']"),
    "{detail}"
  );
}

/// A user's move through `PATCH /api/sessions/{id}` stays quick while other sessions' record writes are slow and queued
/// on the control lock.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "integration"]
async fn a_move_is_answered_within_two_seconds_behind_slow_record_writes() {
  const WRITERS: usize = 10;
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let parent = create_node(&features.store, "parent", None, TaskProfile::Manager).await;
  let moved = create_node(&features.store, "moved", None, TaskProfile::Manager).await;
  let writer = create_node(&features.store, "writer", None, TaskProfile::Manager).await;
  let run: RunRecord =
    serde_json::from_value(json!({"id": "synthetic-run", "session_id": writer.id, "kind": "work"}))
      .unwrap();
  let guard = features.store.control_lock().await;
  features.store.register_run_locked(&guard, &writer.id, run, None).await.unwrap();
  guard.release().await.unwrap();

  charliebot_store::write_faults::slow_run_record_writes(
    &features.store,
    Duration::from_millis(400),
  );
  let writers: Vec<_> = (0..WRITERS)
    .map(|_| {
      let store = Arc::clone(&features.store);
      let writer_id = writer.id.clone();
      tokio::spawn(async move {
        loop {
          let fields = Map::from_iter([("model".to_string(), json!("synthetic"))]);
          store.record_observation(&writer_id, "synthetic-run", fields).await.unwrap();
        }
      })
    })
    .collect();
  tokio::time::sleep(Duration::from_millis(200)).await;

  let (headers, body) = json_request(json!({"task_parent_id": parent.id}));
  let started = Instant::now();
  let (status, detail) = answer(
    patch_session(
      State(features),
      State(SessionRouteState(Arc::clone(&handles))),
      AxumPath(moved.id),
      headers,
      body,
    )
    .await,
  )
  .await;
  let elapsed = started.elapsed();
  writers.iter().for_each(tokio::task::JoinHandle::abort);
  println!("move answered in {} ms", elapsed.as_millis());
  assert_eq!(status, StatusCode::OK, "body: {detail}");
  assert_eq!(detail["task_parent_id"], json!(parent.id));
  assert!(elapsed < Duration::from_secs(2), "the move took {elapsed:?}");
}

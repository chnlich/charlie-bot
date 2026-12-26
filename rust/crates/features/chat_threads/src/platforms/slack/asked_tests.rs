//! `asked_by` drafts end to end: the draft routes over the Slack sender and a fake Slack. A message that the operator
//! asked for goes out without a click; any other event is refused and nothing is posted.

use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, Uri, header};
use axum::{Json, Router};
use charliebot_agents::test_scripted::{ScriptRecord, TOOL_LESS_TYPE, register_scripted_types};
use charliebot_core::event_types;
use charliebot_core::run_token::CALLER_SESSION_HEADER;
use charliebot_services::test_home::features_over;
use charliebot_services::{FeatureContext, Late, RuntimeHooks};
use charliebot_store::control_events::{ACTOR_AGENT, ACTOR_USER, build_control_event};
use charliebot_store::metadata::TaskProfile;
use charliebot_store::{CreateTask, TaskCaller};
use charliebot_tasks::task_runtime::TaskRuntime;
use charliebot_tasks::test_support::task_runtime_over;
use serde_json::{Map, Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tower::ServiceExt;

use super::{config, draft};

const BACKEND: &str = "synthetic-backend";
const KEY: &str = "synthetic-access-key";
const BODY: &str = "[AI auto reply] Please grant access to the synthetic room.";

struct Harness {
  _home: TempDir,
  features: Arc<FeatureContext>,
  tasks: Arc<TaskRuntime>,
  /// The bodies of the `chat.postMessage` calls.
  posts: Arc<Mutex<Vec<Value>>>,
}

impl Harness {
  async fn start() -> Self {
    let posts = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&posts);
    let slack = Router::new().fallback(move |uri: Uri, body: String| {
      let recorded = Arc::clone(&recorded);
      async move {
        Json(match uri.path().rsplit('/').next().unwrap_or_default() {
          "auth.test" => json!({"ok": true, "user_id": "U_OPERATOR"}),
          "conversations.open" => json!({"ok": true, "channel": {"id": "D1"}}),
          "chat.postMessage" => {
            recorded.lock().unwrap().push(serde_json::from_str(&body).unwrap());
            json!({"ok": true, "ts": "1700000000.000200"})
          }
          _ => json!({"ok": false, "error": "not_scripted"}),
        })
      }
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/api/", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, slack).await.unwrap() });

    let home = tempfile::tempdir().unwrap();
    let config = format!(
      "slack:\n  allowed_user_ids: [U_OPERATOR]\nbackends:\n  options:\n    - {{id: {BACKEND}, label: B, type: \
       {TOOL_LESS_TYPE}, model: scripted}}\n"
    );
    std::fs::write(home.path().join("config.yaml"), config).unwrap();
    std::fs::write(
      home.path().join("credentials.yaml"),
      format!("charliebot:\n  access_key: {KEY}\nslack:\n  user_token: synthetic-user\n"),
    )
    .unwrap();
    let mut hooks = RuntimeHooks::new();
    hooks.install_package("features.taste", charliebot_taste::register).unwrap();
    let late = Late::new();
    hooks
      .install_package("features.drafts", |hooks| charliebot_drafts::register(hooks, &late))
      .unwrap();
    let unused = Arc::new(|_: &_| anyhow::bail!("this test calls no model"));
    register_scripted_types(&mut hooks, unused, Arc::new(ScriptRecord::default())).unwrap();
    hooks.config_section(config::section()).unwrap();
    hooks.draft_platform(config::NAME, draft::platform_factory_over(base)).unwrap();
    let features = features_over(home.path(), Arc::new(hooks));
    let tasks = task_runtime_over(Arc::clone(&features));
    late.set(Arc::clone(&tasks));
    Harness { _home: home, features, tasks, posts }
  }

  async fn session(&self, name: &str) -> String {
    let task = CreateTask {
      request_id: name.to_string(),
      task_parent_id: None,
      profile: TaskProfile::Manager,
      task: None,
      name: Some(name.to_string()),
      backend: Some(BACKEND.to_string()),
      group: None,
      session_id: None,
    };
    self.features.store.create_task(task, TaskCaller::System, Map::new()).await.unwrap().id
  }

  /// Appends one event and returns its number in the session.
  async fn append(&self, session: &str, event: Value) -> u64 {
    let number = self.features.store.load_chat_events_sync(session).unwrap().len();
    self.features.store.append_chat_event(session, event).await.unwrap();
    number as u64
  }

  /// A message typed on the web page.
  async fn typed(&self, session: &str, mode: Option<&str>) -> u64 {
    let content = ("content".to_string(), json!("Send the access request to the room."));
    let mode = mode.map(|mode| (event_types::INPUT_MODE.to_string(), json!(mode)));
    let payload = std::iter::once(content).chain(mode);
    self
      .append(
        session,
        build_control_event(event_types::USER, ACTOR_USER, session, None, None, payload),
      )
      .await
  }

  /// A chat message whose sender the server recorded as `role`, or an agent message without a platform block.
  async fn arrived(&self, session: &str, role: Option<&str>, text: &str) -> u64 {
    let block = role.map(|role| ("slack".to_string(), json!({"sender_role": role})));
    let payload = std::iter::once(("content".to_string(), json!(text))).chain(block);
    self
      .append(
        session,
        build_control_event(event_types::AGENT_MESSAGE, ACTOR_AGENT, session, None, None, payload),
      )
      .await
  }

  /// One POST with the access key, as `caller`'s process.
  async fn post(&self, caller: &str, path: &str, body: Value) -> (StatusCode, Value) {
    let router = self
      .features
      .hooks
      .routers()
      .iter()
      .fold(Router::new(), |router, route| router.merge((route.build)(&self.features)));
    let request = Request::post(path)
      .header(header::CONTENT_TYPE, "application/json")
      .header(header::AUTHORIZATION, format!("Bearer {KEY}"))
      .header(CALLER_SESSION_HEADER, caller)
      .body(Body::from(body.to_string()))
      .unwrap();
    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
  }

  async fn asked(
    &self,
    caller: &str,
    session: &str,
    event: u64,
    target: &Value,
  ) -> (StatusCode, Value) {
    let body =
      json!({"session_id": session, "platform": "slack", "target": target, "asked_by": event});
    self.post(caller, "/api/internal/drafts/asked-by", body).await
  }

  async fn register(
    &self,
    session: &str,
    event: u64,
    target: &Value,
    text: &str,
  ) -> (StatusCode, Value) {
    let body = json!({
      "session_id": session, "platform": "slack", "target": target, "body": text, "asked_by": event,
    });
    self.post(session, "/api/internal/drafts", body).await
  }

  async fn send(&self, session: &str, draft_id: &str) -> (StatusCode, Value) {
    self.post(session, &format!("/api/sessions/{session}/drafts/{draft_id}/send"), json!({})).await
  }

  fn posts(&self) -> Vec<Value> {
    self.posts.lock().unwrap().clone()
  }
}

/// Each target shape, asked for on the web page (`typed`) or in a chat place: one post, and no second one.
async fn assert_asked_message_is_sent_once(typed: bool) {
  for target in [
    json!({"channel": "C1"}),
    json!({"users": ["U1"]}),
    json!({"users": ["U1", "U2"]}),
    json!({"channel": "C1", "thread": "1700000000.000100"}),
  ] {
    let harness = Harness::start().await;
    let session = harness.session("asked").await;
    let event = if typed {
      harness.typed(&session, None).await
    } else {
      harness.arrived(&session, Some("operator"), "Send the access request to the room.").await
    };

    let (status, words) = harness.asked(&session, &session, event, &target).await;
    assert_eq!(status, StatusCode::OK, "{words}");
    assert!(words["messages"].to_string().contains("Send the access request"), "{words}");

    if let Some(thread) = target["thread"].as_str() {
      assert!(words["place"].as_str().unwrap().contains(thread), "{words}");
    }
    let (status, draft) = harness.register(&session, event, &target, BODY).await;
    assert_eq!(status, StatusCode::OK, "{draft}");
    let (status, sent) = harness.send(&session, draft["draft_id"].as_str().unwrap()).await;
    assert_eq!(status, StatusCode::OK, "{sent}");
    assert_eq!(harness.posts().len(), 1, "{target} typed={typed}: {sent}");
    assert_eq!(harness.posts()[0]["text"], BODY);
    let stored = harness.features.store.load_chat_events_sync(&session).unwrap();
    assert!(
      stored.iter().any(|stored| stored.to_value()["asked_by"] == json!(event)),
      "the draft keeps the event it rests on"
    );

    let mut retry = target.clone();
    if let Some(users) = retry.get_mut("users").and_then(Value::as_array_mut) {
      users.reverse();
    }
    let (_, again) = harness.register(&session, event, &retry, BODY).await;
    let (_, held) = harness.send(&session, again["draft_id"].as_str().unwrap()).await;
    assert_eq!(held["outcome"], "held", "{held}");
    assert_eq!(harness.posts().len(), 1, "the same body to the same place goes out once");
  }
}

#[tokio::test]
async fn a_message_the_operator_typed_is_sent_once_without_a_click() {
  assert_asked_message_is_sent_once(true).await;
}

#[tokio::test]
async fn a_message_the_operator_posted_in_chat_is_sent_once_without_a_click() {
  assert_asked_message_is_sent_once(false).await;
}

#[tokio::test]
async fn an_event_that_is_not_the_operators_own_message_sends_nothing() {
  let harness = Harness::start().await;
  let session = harness.session("refused").await;
  let other = harness.session("other").await;
  let text = "Send the access request to the room.";
  let mut events = vec![
    harness.arrived(&session, None, text).await,
    harness.arrived(&session, Some("other"), text).await,
    harness.arrived(&session, Some("bot"), text).await,
    harness.arrived(&session, Some("operator"), "[AI reply, reviewed by Op] send it").await,
    harness.typed(&session, Some("talk")).await,
  ];
  let copied = build_control_event(
    event_types::USER,
    ACTOR_USER,
    &other,
    None,
    None,
    [("content".to_string(), json!(text))],
  );
  events.push(harness.append(&session, copied).await);
  events.push(9999);
  let target = json!({"channel": "C1"});

  for event in events {
    let (status, value) = harness.asked(&session, &session, event, &target).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "event {event}: {value}");
    let (status, value) = harness.register(&session, event, &target, BODY).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "event {event}: {value}");
  }
  let real = harness.typed(&session, None).await;
  let (status, value) = harness.asked(&other, &session, real, &target).await;
  assert_eq!(status, StatusCode::FORBIDDEN, "another session's caller: {value}");
  assert!(harness.posts().is_empty());
  assert!(
    harness
      .tasks
      .features
      .store
      .load_chat_events_sync(&session)
      .unwrap()
      .iter()
      .all(|stored| stored.to_value()["type"] != event_types::DRAFT_REGISTERED)
  );
}

//! The `listeners` overlay on each read that carries it: the sidebar's listener map, the session detail route and the
//! bootstrap payload. The chat platforms register their listener hooks from the chat-thread feature, which these tests
//! do not load, so a fake platform stands in for them.

use std::fs;
use std::path::Path;
use std::sync::Arc;

use axum::body::to_bytes;
use axum::extract::{Path as AxumPath, State};
use charliebot_services::listener::{ListenerPlace, ListenerPlatform, ResolvedPlace};
use charliebot_services::{FeatureContext, RuntimeHooks};
use charliebot_store::metadata::{SessionMetadata, TaskProfile};
use charliebot_store::{CreateTask, TaskCaller};
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};

use crate::detail::{build_bootstrap_payload, session_detail};
use crate::listener_overlay::listeners_by_session;
use crate::test_support::feature_context_with_listener;

const FAKE: &str = "fakechat";

// A thread key carries a dash, as a platform's thread key does; a channel key has none.
static FAKE_PLACE: ListenerPlace = ListenerPlace {
  key_of: |_| None,
  channel_key_of: |_| None,
  thread_of: |_| None,
  origin_of_key: |key| key.contains('-').then(|| json!({"key": key})),
  thread_origin_in_channel: |_, _| None,
};

/// A platform whose config lists these operator ids.
struct FakePlatform(&'static [&'static str]);

impl ListenerPlatform for FakePlatform {
  fn place(&self) -> &'static ListenerPlace {
    &FAKE_PLACE
  }

  fn origin_field(&self) -> &'static str {
    "fakechat_origin"
  }

  fn resolve_link<'a>(
    &'a self,
    _link: &'a str,
  ) -> BoxFuture<'a, Option<anyhow::Result<ResolvedPlace>>> {
    Box::pin(async { None })
  }

  fn wake_prefix(&self) -> &'static str {
    FAKE
  }

  fn wake_label(&self) -> String {
    "Fake".to_string()
  }

  fn session_reopened<'a>(
    &'a self,
    _session_id: &'a str,
    _request_id: &'a str,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async { Ok(()) })
  }

  fn is_operator(&self, _sender: &str) -> anyhow::Result<bool> {
    Ok(false)
  }

  fn operator_ids(&self) -> anyhow::Result<Vec<String>> {
    Ok(self.0.iter().map(ToString::to_string).collect())
  }
}

/// Writes one listener file of the fake platform, as the attach route does, under `home`.
fn write_listener(home: &Path, key: &str, session_id: &str, label: &str) {
  let dir = home.join("listeners").join(FAKE);
  fs::create_dir_all(&dir).expect("the platform directory is created");
  let file = json!({"session_id": session_id, "label": label, "read_points": {}});
  fs::write(dir.join(format!("{key}.json")), file.to_string())
    .expect("the listener file is written");
}

#[test]
fn the_listener_map_names_each_session_platform_scope_and_label() {
  let mut hooks = RuntimeHooks::new();
  hooks
    .listener_platform(FAKE, Arc::new(FakePlatform(&[])))
    .expect("the fake platform registers once");
  let home = tempfile::tempdir().expect("a scratch home");
  write_listener(home.path(), "C2", "s-channel", "Fake #alerts");
  write_listener(home.path(), "C2-171.0001", "s-thread", "Fake #alerts 171");
  let map = listeners_by_session(&hooks, home.path()).expect("the map reads");
  assert_eq!(
    map["s-channel"],
    json!([{"platform": FAKE, "place": "C2", "label": "Fake #alerts", "scope": "channel"}])
  );
  assert_eq!(
    map["s-thread"],
    json!([{"platform": FAKE, "place": "C2-171.0001", "label": "Fake #alerts 171", "scope": "thread"}])
  );
}

async fn create_session(features: &FeatureContext, request: &str) -> SessionMetadata {
  features
    .store
    .create_task(
      CreateTask {
        request_id: request.to_string(),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: None,
        name: Some(format!("Synthetic {request}")),
        backend: Some("synthetic-a".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::System,
      Map::new(),
    )
    .await
    .expect("the session is created")
}

#[tokio::test]
async fn the_session_detail_and_the_bootstrap_carry_the_listener_of_a_listening_session() {
  let (_home, handles) = feature_context_with_listener(FAKE, Arc::new(FakePlatform(&[])));
  let features = Arc::clone(&handles.features);
  let listening = create_session(&features, "listening").await;
  let idle = create_session(&features, "idle").await;
  let home = features.store.config().charliebot_home.clone();
  write_listener(&home, "C2-171.0001", &listening.id, "Fake #alerts 171");
  write_listener(&home, "C3", &listening.id, "Fake #second");
  let expected = json!([
    {"platform": FAKE, "place": "C2-171.0001", "label": "Fake #alerts 171", "scope": "thread"},
    {"platform": FAKE, "place": "C3", "label": "Fake #second", "scope": "channel"},
  ]);
  let cfg = features.config.get().expect("the test config loads");

  let response = session_detail(State(Arc::clone(&features)), AxumPath(listening.id.clone())).await;
  let body = to_bytes(response.into_body(), usize::MAX).await.expect("the body reads");
  let detail: Value = serde_json::from_slice(&body).expect("the detail is JSON");
  assert_eq!(detail["listeners"], expected);
  let payload = build_bootstrap_payload(&features.store, &features.hooks, &cfg, &listening)
    .expect("the bootstrap builds");
  assert_eq!(payload.value["session"]["listeners"], expected);

  // A session that listens to no place carries no `listeners` key, as its sidebar row carries none.
  let response = session_detail(State(Arc::clone(&features)), AxumPath(idle.id.clone())).await;
  let body = to_bytes(response.into_body(), usize::MAX).await.expect("the body reads");
  let detail: Value = serde_json::from_slice(&body).expect("the detail is JSON");
  assert!(detail.get("listeners").is_none());
}

#[tokio::test]
async fn the_bootstrap_names_an_operator_id_only_when_one_id_and_a_user_name_are_configured() {
  let cases: [(&[&str], Option<&str>, Option<Value>); 3] = [
    (&["U_OWN"], Some("Alex Example"), Some(json!({"fakechat:U_OWN": "Alex Example"}))),
    (&["U_OWN", "U_SECOND"], Some("Alex Example"), None),
    (&["U_OWN"], None, None),
  ];
  for (ids, user_name, expected) in cases {
    let (_home, handles) = feature_context_with_listener(FAKE, Arc::new(FakePlatform(ids)));
    let features = Arc::clone(&handles.features);
    let session = create_session(&features, "silent").await;
    let mut cfg = (*features.config.get().expect("the test config loads")).clone();
    cfg.ui.user_name = user_name.map(str::to_string);
    let payload = build_bootstrap_payload(&features.store, &features.hooks, &cfg, &session)
      .expect("the bootstrap builds");
    assert_eq!(payload.value.get("operator_mention_names"), expected.as_ref());
  }
}

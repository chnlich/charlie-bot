//! The `shorthand-glossed` check through the composed server's web reply and status routes, with the real taste
//! package registered. Each command refuses its unglossed text in the unread step, before a cold read, and records no
//! cold-read check for the refused text.

use std::fs;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use charliebot_core::config::{CONFIG_FILENAME, CREDENTIALS_FILENAME};
use charliebot_core::credentials::load_credentials;
use charliebot_core::hot_reload::HotReload;
use charliebot_core::metadata_slot::METADATA_FILE_NAME;
use charliebot_registry::context::{FeatureContext, StartupState};
use charliebot_registry::store_hooks::store_hooks;
use charliebot_registry::{RegisterFn, Registry};
use charliebot_store::Store;
use charliebot_store::metadata::{SessionMetadata, TaskProfile};
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

const ACCESS_KEY: &str = "synthetic-access-key";
const SESSION_ID: &str = "shorthand-manager";
const REPLY_POST: &str = "/api/internal/web/reply";
const REPLY_UNREAD: &str = "/api/internal/web/reply/unread";
const STATUS_UNREAD: &str = "/api/internal/web/status/unread";

const ROUTE_PACKAGES: &[(&str, RegisterFn)] = &[
  ("features.user_text_checks", charliebot_user_text_checks::register),
  ("features.taste", charliebot_taste::register),
  ("features.web_reply", charliebot_web_reply::register),
];

/// The taste rows the tests cite: T636 decided 10-05 and T978 decided 10-19, in UTC.
const ROWS: [(&str, &str); 2] = [("T636", "2026-10-05T23:02:19.223756Z"), ("T978", "2026-10-19T22:43:38.463373Z")];

struct Server {
  _home: TempDir,
  features: Arc<FeatureContext>,
}

impl Server {
  /// A home with a manager session and the taste rows, and the session's stored status when `stored_status` is set.
  fn new(stored_status: Option<Value>) -> Self {
    let home = tempfile::tempdir().expect("the synthetic home is available");
    fs::write(home.path().join(CONFIG_FILENAME), "").expect("the empty config writes");
    fs::write(home.path().join(CREDENTIALS_FILENAME), format!("charliebot:\n  access_key: {ACCESS_KEY}\n"))
      .expect("the synthetic access key writes");
    let taste = home.path().join("taste");
    fs::create_dir_all(&taste).expect("the taste directory is created");
    let rows: String = ROWS.iter().map(|(id, decided)| format!("{}\n", taste_row(id, decided))).collect();
    fs::write(taste.join("rows.jsonl"), rows).expect("the taste rows write");

    let mut registry = Registry::new();
    for &(package, register) in ROUTE_PACKAGES {
      registry.register_package(package, register).expect("the route package registers");
    }
    let registry = Arc::new(registry);
    let config_value = registry.load_config(home.path()).expect("the synthetic config loads");
    let store = Arc::new(
      Store::new(config_value.clone(), registry.metadata_slots(), store_hooks(Arc::clone(&registry)))
        .expect("the store opens over the synthetic home"),
    );
    let config_registry = Arc::clone(&registry);
    let config_home = home.path().to_path_buf();
    let credentials_home = config_home.clone();
    let features = Arc::new(FeatureContext {
      config: Arc::new(HotReload::new(
        config_value.config_file(),
        "shorthand_gloss_routes_config_reload_failed",
        Box::new(move || config_registry.load_config(&config_home)),
      )),
      credentials: Arc::new(HotReload::new(
        home.path().join(CREDENTIALS_FILENAME),
        "shorthand_gloss_routes_credentials_reload_failed",
        Box::new(move || load_credentials(&credentials_home)),
      )),
      store,
      registry,
      startup: Arc::new(StartupState::default()),
    });

    let session = SessionMetadata::new(SESSION_ID, "Synthetic manager", TaskProfile::Manager);
    let session_dir = features.store.session_dir(&session.id);
    fs::create_dir_all(session_dir.join("data")).expect("the session directory is created");
    let mut metadata: Value = serde_json::from_str(&session.to_json_string(&features.registry.metadata_slots(), true))
      .expect("the session metadata is JSON");
    if let Some(status) = stored_status {
      metadata["web_status"] = status;
    }
    fs::write(session_dir.join(METADATA_FILE_NAME), metadata.to_string()).expect("the session metadata writes");
    fs::write(session_dir.join("data/chat_events.jsonl"), "").expect("the chat event log writes");
    features.store.invalidate_cache(&session.id);
    Server { _home: home, features }
  }

  fn app(&self) -> Router {
    self
      .features
      .registry
      .routers()
      .iter()
      .fold(Router::new(), |router, route| router.merge((route.build)(&self.features)))
  }

  /// The chat events the session holds, as the raw log text.
  fn events(&self) -> String {
    fs::read_to_string(self.features.store.session_dir(SESSION_ID).join("data/chat_events.jsonl"))
      .expect("the chat event log reads")
  }
}

/// One taste row as the store writes it: a choice that the user made on `decided`.
fn taste_row(id: &str, decided: &str) -> Value {
  json!({
    "type": "row",
    "id": id,
    "decided_at": decided,
    "domain": "engineering/scope",
    "kind": "choice",
    "situation": "a synthetic situation",
    "options": ["a", "b"],
    "recommended": null,
    "chosen": "a",
    "reason": "a synthetic reason",
    "source": {"session_id": "synthetic", "url": "/", "event_id": "synthetic-event"},
    "supersedes": null,
  })
}

async fn post(app: &Router, path: &str, body: Value) -> (StatusCode, Value) {
  let request = Request::builder()
    .method(Method::POST)
    .uri(path)
    .header(header::CONTENT_TYPE, "application/json")
    .body(Body::from(body.to_string()))
    .expect("the request builds");
  let response = app.clone().oneshot(request).await.expect("the router answers");
  let status = response.status();
  let bytes = to_bytes(response.into_body(), usize::MAX).await.expect("the body reads");
  (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

/// The status text a Waiting on you set submits: one item with its text, context and kind.
fn waiting_text(text: &str, context: &str) -> String {
  json!({"waiting": [{"text": text, "context": context, "link": null, "kind": "user_action"}]}).to_string()
}

#[tokio::test]
async fn a_status_set_refuses_a_bare_id_in_a_waiting_context_and_in_now() {
  let server = Server::new(None);
  let app = server.app();

  let (status, body) = post(
    &app,
    STATUS_UNREAD,
    json!({"session_id": SESSION_ID, "text": waiting_text("选哪个方案？", "推翻 T636 的选择")}),
  )
  .await;
  assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
  let detail = body["detail"].as_str().expect("the refusal carries a detail");
  assert!(detail.contains("shorthand-glossed: T636 has no gloss"), "{detail}");

  let now = json!({"now": "按 T978 推进"}).to_string();
  let (status, body) = post(&app, STATUS_UNREAD, json!({"session_id": SESSION_ID, "text": now})).await;
  assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
  assert!(body["detail"].as_str().is_some_and(|detail| detail.contains("shorthand-glossed: T978")), "{body}");
}

#[tokio::test]
async fn a_status_text_glossed_with_the_wrong_date_names_the_expected_date() {
  let server = Server::new(None);
  let app = server.app();
  let now = json!({"now": "按 T978（10-18：中英混写要打回）推进"}).to_string();

  let (status, body) = post(&app, STATUS_UNREAD, json!({"session_id": SESSION_ID, "text": now})).await;

  assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
  assert!(
    body["detail"].as_str().is_some_and(|detail| detail.contains("T978 gloss lacks its UTC date 10-19")),
    "{body}"
  );
}

#[tokio::test]
async fn a_reply_with_a_bare_id_is_refused_before_any_cold_read_record_and_a_glossed_one_passes() {
  let server = Server::new(None);
  let app = server.app();

  let (status, body) = post(&app, REPLY_UNREAD, json!({"session_id": SESSION_ID, "text": "推翻 T636 的做法"})).await;
  assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
  assert!(body["detail"].as_str().is_some_and(|detail| detail.contains("shorthand-glossed: T636")), "{body}");
  assert!(!server.events().contains("cold_read_check"), "a refused reply recorded a cold-read check");

  let (status, body) =
    post(&app, REPLY_UNREAD, json!({"session_id": SESSION_ID, "text": "推翻 T636（10-05：一个代码常量）的做法"})).await;
  assert_eq!(status, StatusCode::OK, "{body}");
  assert_eq!(body["unread"], json!(true));
}

#[tokio::test]
async fn an_unchanged_waiting_item_with_a_bare_id_passes_the_status_unread() {
  let stored = json!({
    "goal": null,
    "now": null,
    "waiting": [{
      "text": "选哪个方案？",
      "context": "推翻 T636 的选择",
      "link": null,
      "kind": "user_action",
      "since": "2026-12-05T00:00:00Z",
      "since_exact": true,
    }],
    "remaining": [],
    "updated_at": "2026-12-05T00:00:00Z",
  });
  let server = Server::new(Some(stored));
  let app = server.app();

  let (status, body) = post(
    &app,
    STATUS_UNREAD,
    json!({"session_id": SESSION_ID, "text": waiting_text("选哪个方案？", "推翻 T636 的选择")}),
  )
  .await;

  let detail = body["detail"].as_str().unwrap_or_default();
  assert!(!detail.contains("shorthand-glossed"), "{status} {body}");
}

#[tokio::test]
async fn an_unchanged_waiting_item_stored_after_the_release_started_passes_the_status_unread() {
  let stored = json!({
    "goal": null,
    "now": null,
    "waiting": [{
      "text": "选哪个方案？",
      "context": "推翻 T636 的选择",
      "link": null,
      "kind": "user_action",
      "since": "2026-12-10T03:00:00Z",
      "since_exact": true,
    }],
    "remaining": [],
    "updated_at": "2026-12-10T03:00:00Z",
  });
  let server = Server::new(Some(stored));
  let app = server.app();

  let (status, body) = post(
    &app,
    STATUS_UNREAD,
    json!({"session_id": SESSION_ID, "text": waiting_text("选哪个方案？", "推翻 T636 的选择")}),
  )
  .await;

  let detail = body["detail"].as_str().unwrap_or_default();
  assert!(!detail.contains("shorthand-glossed"), "{status} {body}");
}

#[tokio::test]
async fn an_edited_waiting_item_with_a_bare_id_is_refused_by_the_status_unread() {
  let stored = json!({
    "goal": null,
    "now": null,
    "waiting": [{
      "text": "选哪个方案？",
      "context": "推翻 T636 的选择",
      "link": null,
      "kind": "user_action",
      "since": "2026-12-10T03:00:00Z",
      "since_exact": true,
    }],
    "remaining": [],
    "updated_at": "2026-12-10T03:00:00Z",
  });
  let server = Server::new(Some(stored));
  let app = server.app();

  let (status, body) = post(
    &app,
    STATUS_UNREAD,
    json!({"session_id": SESSION_ID, "text": waiting_text("选哪个方案？", "推翻 T636 的选择，改过了")}),
  )
  .await;

  assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
  assert!(body["detail"].as_str().unwrap_or_default().contains("shorthand-glossed: T636"), "{body}");
}

#[tokio::test]
async fn a_posted_reply_with_a_bare_id_is_refused_and_leaves_no_event() {
  let server = Server::new(None);
  let app = server.app();

  let (status, body) = post(&app, REPLY_POST, json!({"session_id": SESSION_ID, "text": "推翻 T636 的做法"})).await;

  assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
  assert!(body["detail"].as_str().is_some_and(|detail| detail.contains("shorthand-glossed: T636")), "{body}");
  assert!(!server.events().contains("推翻 T636"), "a refused reply recorded its text");
}

#[tokio::test]
async fn an_unchanged_now_with_a_bare_id_passes_and_a_changed_one_is_refused() {
  let stored = json!({
    "goal": null,
    "now": "推翻 T636 的做法",
    "waiting": [],
    "remaining": [],
    "updated_at": "2026-12-10T03:00:00Z",
  });
  let server = Server::new(Some(stored));
  let app = server.app();

  let (status, body) = post(
    &app,
    STATUS_UNREAD,
    json!({"session_id": SESSION_ID, "text": json!({"now": "推翻 T636 的做法"}).to_string()}),
  )
  .await;
  assert!(!body["detail"].as_str().unwrap_or_default().contains("shorthand-glossed"), "{status} {body}");

  let (status, body) = post(
    &app,
    STATUS_UNREAD,
    json!({"session_id": SESSION_ID, "text": json!({"now": "另一件事 T636 的做法"}).to_string()}),
  )
  .await;
  assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
  assert!(body["detail"].as_str().unwrap_or_default().contains("shorthand-glossed: T636"), "{body}");
}

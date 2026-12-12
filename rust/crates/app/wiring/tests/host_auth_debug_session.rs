//! A row's Debug click through the composed server: the page reads the row's debug message, creates a manager session on
//! the backend its dropdown names, and sends the message as the session's first message. Each click makes a new session.

use std::fs;
use std::path::Path;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use charliebot_core::config::{CONFIG_FILENAME, CREDENTIALS_FILENAME};
use charliebot_core::event_types;
use charliebot_core::home::CHARLIEBOT_HOME_ENV;
use charliebot_services::backend::Env;
use charliebot_services::{FeatureContext, RuntimeHooks, test_home};
use charliebot_store::compact::CompactValue;
use charliebot_tasks::autonamer;
use charliebot_wiring::LateObjects;
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

mod support;
use support::{SubsetRegister, fill_late, install};

const CONFIG: &str = "\
backends:
  options:
    - {id: codex-a, label: Codex A, type: codex, model: m}
    - {id: codex-b, label: Codex B, type: codex, model: m}
  calls:
    new_session: codex-a
host_auth:
  browser_logins:
    - name: feishu
      label: Feishu user
      login_command: [/usr/bin/true]
      approval_url_pattern: 'https://\\S+'
      readback_command: [/usr/bin/false]
      input_prompt: Paste the address the browser shows
";

const STATE: &str = r#"{
  "hosts": [],
  "logins": {"feishu": {
    "status": "broken",
    "detail": "",
    "last_check_at": "2026-12-10T20:26:09.210052Z",
    "last_attempt": {
      "outcome": "readback_failed",
      "started_at": "2026-12-10T20:25:58.014574Z",
      "finished_at": "2026-12-10T20:26:09.210052Z",
      "last_line": "",
      "readback_exit": 1,
      "readback_output": ""
    }
  }}
}"#;

const PACKAGES: &[(&str, SubsetRegister)] = &[
  ("runtime.session_api", |hooks, late| charliebot_session_api::register(hooks, &late.handles)),
  ("runtime.tasks", |hooks, late| charliebot_tasks::register(hooks, &late.tasks)),
  ("features.host_auth", |hooks, late| charliebot_host_auth::register(hooks, &late.tasks)),
  (charliebot_backends::drivers::codex::PACKAGE, |hooks, _late| {
    charliebot_backends::drivers::codex::register(hooks)
  }),
];

/// The repository root, where the page's templates live.
fn repo_root() -> &'static Path {
  Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(4).expect("the crate lies under the repo")
}

fn router(features: &Arc<FeatureContext>) -> Router {
  features
    .hooks
    .routers()
    .iter()
    .fold(Router::new(), |router, route| router.merge((route.build)(features)))
}

async fn call(app: &Router, method: Method, uri: &str, body: Value) -> (StatusCode, Value) {
  let request = Request::builder()
    .method(method)
    .uri(uri)
    .header(header::CONTENT_TYPE, "application/json")
    .body(Body::from(body.to_string()))
    .expect("the request builds");
  let response = app.clone().oneshot(request).await.expect("the router answers");
  let status = response.status();
  let bytes = to_bytes(response.into_body(), usize::MAX).await.expect("the body reads");
  let value = serde_json::from_slice(&bytes)
    .unwrap_or_else(|_| json!({"raw": String::from_utf8_lossy(&bytes)}));
  (status, value)
}

#[tokio::test]
async fn a_debug_click_creates_a_root_manager_session_and_sends_the_row_message() {
  let home = tempfile::tempdir().expect("a temporary home is available");
  fs::write(home.path().join(CONFIG_FILENAME), CONFIG).expect("the config writes");
  fs::write(
    home.path().join(CREDENTIALS_FILENAME),
    "charliebot:\n  access_key: synthetic-access-key\n",
  )
  .expect("the credentials write");
  fs::write(home.path().join("host_auth.json"), STATE).expect("the host-auth state writes");
  // SAFETY: this test binary holds this one test, so no other thread reads or writes the variable while it is set.
  unsafe { std::env::set_var(CHARLIEBOT_HOME_ENV, home.path()) };

  let features = features_over(&home);
  let app = router(&features);

  let (status, page) = call(&app, Method::GET, "/host-auth", Value::Null).await;
  assert_eq!(status, StatusCode::OK);
  let html = page["raw"].as_str().expect("the page is HTML");
  assert!(
    html.contains(r#"<option value="codex-a" selected>Codex A</option>"#),
    "the dropdown selects the new-session backend"
  );
  assert!(
    html.contains(r#"<option value="codex-b">Codex B</option>"#),
    "the dropdown lists the other configured backend"
  );

  let (status, row) =
    call(&app, Method::GET, "/api/host-auth/rows/login:feishu", Value::Null).await;
  assert_eq!(status, StatusCode::OK);
  let message =
    row["debug_message"].as_str().expect("the row carries its debug message").to_string();

  let (status, first) =
    call(&app, Method::POST, "/api/sessions/", json!({"backend": "codex-b"})).await;
  assert_eq!(status, StatusCode::OK, "the first click creates a session: {first}");
  assert_eq!(first["profile"], json!("manager"));
  assert!(first["task_parent_id"].is_null(), "a debug session is a root: {first}");
  assert!(first["group"].is_null(), "a debug session has no group: {first}");
  assert!(
    first["name"].as_str().is_some_and(|name| name.starts_with("Session ")),
    "a default name: {first}"
  );
  let first_name = first["name"].as_str().expect("the session has a name");
  assert!(
    autonamer::is_default_session_name(first_name),
    "the autonamer names this session after its first round"
  );
  assert_eq!(first["backend"], json!("codex-b"), "the session uses the backend the dropdown named");
  let first_id = first["id"].as_str().expect("the session has an id").to_string();

  let (status, sent) = call(
    &app,
    Method::POST,
    &format!("/api/chat/{first_id}/message"),
    json!({"content": message, "uploaded_files": [], "request_id": "debug-first"}),
  )
  .await;
  assert_eq!(status, StatusCode::ACCEPTED, "the row message is admitted to the session: {sent}");
  assert_eq!(
    first_user_message(&features, &first_id),
    message,
    "the session's first message is the row message"
  );
  for pointer in ["host_auth.browser_logins.feishu", "logins.feishu", "login=feishu"] {
    assert!(message.contains(pointer), "the message points at {pointer}:\n{message}");
  }

  let (status, second) =
    call(&app, Method::POST, "/api/sessions/", json!({"backend": "codex-a"})).await;
  assert_eq!(status, StatusCode::OK, "the second click creates a session: {second}");
  assert_ne!(second["id"], first["id"], "each click makes a new session");
  assert!(second["group"].is_null(), "the second debug session has no group either: {second}");
}

/// The content of the session's first user message, read from its chat events.
fn first_user_message(features: &FeatureContext, session_id: &str) -> String {
  let events =
    features.store.load_chat_events_shared_sync(session_id).expect("the chat events read");
  events
    .iter()
    .find(|event| event.get("type").and_then(CompactValue::as_str) == Some(event_types::USER))
    .and_then(|event| event.get("content"))
    .and_then(CompactValue::as_str)
    .expect("the session has a user message")
    .to_string()
}

/// The feature context of the composed server over `home`, with the packages the debug click reaches. The checkout is
/// the repository root, so the page's templates resolve, and the packages' late cells are filled as the server fills them.
fn features_over(home: &TempDir) -> Arc<FeatureContext> {
  let late = LateObjects::default();
  let mut registry = RuntimeHooks::new();
  install(&mut registry, &late, PACKAGES);
  let features = test_home::features_at(home.path(), repo_root(), Env::new(), Arc::new(registry));
  fill_late(&features, &late);
  // This test admits the message and starts no turn: the dispatcher the task runtime builds installs an executor, which
  // this test removes so the message stays admitted without a launch.
  late.tasks.get().dispatch.set_executor(None);
  features
}

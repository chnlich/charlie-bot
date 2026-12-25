use std::ffi::OsString;
use std::path::Path;

use super::tests::{
  TEST_ACCESS_KEY, body_text, checkout_root, gated_app_with_features, page_request,
};
use crate::composition::PAGE_STATE;
use axum::http::StatusCode;
use charliebot_core::event_types;
use charliebot_core::home::CHARLIEBOT_HOME_ENV;
use charliebot_store::metadata::UtcDateTime;
use serde_json::json;
use tower::ServiceExt;

/// Points `CHARLIEBOT_HOME`, where the sudo requests are read, at the temporary home until dropped.
struct HomeEnv(Option<OsString>);

impl HomeEnv {
  fn set(home: &Path) -> Self {
    let previous = Self(std::env::var_os(CHARLIEBOT_HOME_ENV));
    // SAFETY: this is the only app-server test that changes CHARLIEBOT_HOME.
    unsafe { std::env::set_var(CHARLIEBOT_HOME_ENV, home) };
    previous
  }
}

impl Drop for HomeEnv {
  fn drop(&mut self) {
    // SAFETY: as in `set`.
    unsafe {
      match self.0.take() {
        Some(value) => std::env::set_var(CHARLIEBOT_HOME_ENV, value),
        None => std::env::remove_var(CHARLIEBOT_HOME_ENV),
      }
    }
  }
}

const CONFIG: &str = r#"ui:
  home_services:
    - {name: Downsvc, description: A synthetic service., url: "http://127.0.0.1:9/down"}
host_auth:
  browser_logins:
    - name: synthetic
      label: Synthetic SSO
      login_command: ["true"]
      approval_url_pattern: "https://"
      readback_command: ["false"]
    - name: bound
      label: Bound host login
      host: host-broken
      login_command: ["true"]
      approval_url_pattern: "https://"
      readback_command: ["false"]
"#;

/// Every kind of row links its page, an unsafe link never becomes an anchor, and an unreadable source reads apart
/// from an empty one. The first render of a process reads the checkout's templates, which the unit-test time bound
/// does not fit. It runs in Integration.
#[tokio::test]
#[ignore = "integration"]
async fn the_home_page_lists_each_source_and_tells_empty_from_unreadable() {
  // Exclusive: every synthetic session has one id, and this test gives it waiting items and a busy turn.
  let _page_state = PAGE_STATE.write().await;
  let home = tempfile::tempdir().expect("a temporary home");
  let (app, features, session_id) = gated_app_with_features(&home, &checkout_root()).await;
  let _home_env = HomeEnv::set(home.path());
  let config = home.path().join("config.yaml");
  let yaml = std::fs::read_to_string(&config).expect("the config reads");
  std::fs::write(&config, yaml + CONFIG).expect("the home service and the login");
  let get = || async {
    let response = app
      .clone()
      .oneshot(page_request("/home", Some(TEST_ACCESS_KEY)))
      .await
      .expect("the home page answers");
    assert_eq!(response.status(), StatusCode::OK);
    body_text(response).await.replace("&#x2f;", "/")
  };

  let empty = get().await;
  assert!(empty.contains("Nothing is waiting on you."), "{empty}");
  assert!(empty.contains("No session is running."), "{empty}");
  assert!(empty.contains("href=\"http://127.0.0.1:9/down\""), "the down service: {empty}");
  assert!(!empty.contains("/host-auth#login:synthetic"), "an unchecked login is not broken");

  let store = &features.store;
  let path = store.metadata_path(&session_id);
  let mut meta: serde_json::Value =
    serde_json::from_str(&std::fs::read_to_string(&path).expect("the metadata reads"))
      .expect("the metadata parses");
  meta[event_types::WEB_STATUS] = json!({"updated_at": "2026-01-01T00:00:00Z", "waiting": [
    {"text": "Pick <b>one</b>", "kind": "takeoff", "link": "/synthetic/plan"},
    {"text": "Script link", "kind": "user_action", "link": "javascript:alert(1)"},
    {"text": "Read this", "kind": "read", "link": "https://synthetic.example/report"},
  ]});
  std::fs::write(&path, meta.to_string()).expect("the waiting items");
  store.invalidate_cache(&session_id);
  store.mark_busy(&session_id, UtcDateTime::now()).expect("the busy turn");
  std::fs::write(
    home.path().join("host_auth.json"),
    json!({
      "hosts": [
        {"alias": "host-needs", "status": "needs-okta", "detail": ""},
        {"alias": "host-broken", "status": "router-rejected", "detail": ""},
        {"alias": "host-ok", "status": "ok", "detail": ""},
        {"alias": "host-away", "status": "unreachable", "detail": ""},
      ],
      "logins": {"synthetic": {"status": "needs_user"}, "bound": {"link_match": "fail"}},
    })
    .to_string(),
  )
  .expect("the login state");
  let requests = home.path().join("host_auth_requests");
  std::fs::create_dir(&requests).expect("the request directory");
  let record = json!({
    "id": "sr_0123456789ab", "session_id": session_id, "host": "host-a", "command": "swapon --show",
    "sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
    "reason": "check swap", "rollback": "read only", "change_ticket": null, "timeout_sec": 300,
    "status": "pending", "created_at": "2026-12-06T00:00:00Z", "decided_at": null,
    "finished_at": null, "exit_code": null, "output_summary": null
  });
  std::fs::write(requests.join("sr_0123456789ab.json"), record.to_string()).expect("the request");

  let full = get().await;
  let session = format!("href=\"/?session={session_id}\"");
  for wanted in [
    "href=\"/synthetic/plan\"",
    "href=\"https://synthetic.example/report\"",
    "href=\"/host-auth#sudo:sr_0123456789ab\"",
    "href=\"/host-auth#login:synthetic\"",
    "href=\"/host-auth#host:host-needs\"",
    "href=\"/host-auth#login:bound\"",
    session.as_str(),
    "1 to read",
    "Pick &lt;b&gt;one&lt;/b&gt;",
  ] {
    assert!(full.contains(wanted), "{wanted}: {full}");
  }
  assert!(!full.contains("javascript:"), "{full}");
  for healthy in ["host-ok", "host-away"] {
    assert!(!full.contains(healthy), "{healthy}: {full}");
  }
  // The login that needs the user, the host that needs one, the broken host's login and the down service.
  assert!(full.contains("class=\"bad\"><b>4</b><span>broken</span>"), "{full}");
  // The unsafe link's row and the running row both open the session.
  assert_eq!(full.matches(session.as_str()).count(), 2, "{full}");

  std::fs::write(home.path().join("host_auth.json"), "{").expect("a torn state file");
  std::fs::write(requests.join("sr_0123456789ab.json"), "{").expect("a torn request");
  let broken = get().await;
  assert!(broken.contains("Could not read host logins"), "{broken}");
  assert!(broken.contains("Could not read sudo requests"), "{broken}");
  assert!(!broken.contains("Nothing is waiting on you."), "{broken}");
}

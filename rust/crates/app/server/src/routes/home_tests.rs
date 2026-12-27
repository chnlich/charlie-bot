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
    - {name: Plainsvc, description: "", url: "http://127.0.0.1:9/plain"}
host_auth:
  browser_logins:
    - name: synthetic
      label: Synthetic SSO
      login_command: ["true"]
      approval_url_pattern: "https://"
      readback_command: ["false"]
"#;

/// The cards link every page and service, what waits or runs stays off the page, and the login block tells a healthy
/// state from an unreadable one. The first render of a process reads the checkout's templates, which the unit-test time
/// bound does not fit. It runs in Integration.
#[tokio::test]
#[ignore = "integration"]
async fn the_home_page_links_every_page_and_lists_the_logins_that_need_the_user() {
  // Exclusive: every synthetic session has one id, and this test gives it waiting items and a busy turn.
  let _page_state = PAGE_STATE.write().await;
  let home = tempfile::tempdir().expect("a temporary home");
  let (app, features, session_id) = gated_app_with_features(&home, &checkout_root()).await;
  let _home_env = HomeEnv::set(home.path());
  let config = home.path().join("config.yaml");
  let yaml = std::fs::read_to_string(&config).expect("the config reads");
  std::fs::write(&config, yaml + CONFIG).expect("the home services and the login");

  let store = &features.store;
  let path = store.metadata_path(&session_id);
  let mut meta: serde_json::Value =
    serde_json::from_str(&std::fs::read_to_string(&path).expect("the metadata reads"))
      .expect("the metadata parses");
  meta[event_types::WEB_STATUS] = json!({"updated_at": "2026-01-01T00:00:00Z", "waiting": [
    {"text": "Synthetic waiting item", "kind": "takeoff", "link": "/synthetic/plan"},
  ]});
  std::fs::write(&path, meta.to_string()).expect("the waiting items");
  store.invalidate_cache(&session_id);
  store.mark_busy(&session_id, UtcDateTime::now()).expect("the busy turn");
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

  let get = || async {
    let response = app
      .clone()
      .oneshot(page_request("/home", Some(TEST_ACCESS_KEY)))
      .await
      .expect("the home page answers");
    assert_eq!(response.status(), StatusCode::OK);
    body_text(response).await.replace("&#x2f;", "/")
  };

  let healthy = get().await;
  let mut wanted = vec![("Chat", "/", "Talk to CharlieBot and follow every session.")];
  wanted
    .extend(features.hooks.home_cards().iter().map(|card| (card.name, card.url, card.description)));
  wanted.push(("Downsvc", "http://127.0.0.1:9/down", "A synthetic service."));
  wanted.push(("Plainsvc", "http://127.0.0.1:9/plain", ""));
  let cards = healthy.split("class=\"card\"").skip(1).collect::<Vec<_>>();
  assert_eq!(cards.len(), wanted.len(), "{healthy}");
  for (card, (name, url, description)) in cards.iter().zip(wanted) {
    let card = &card[..card.find("</a>").expect("the card closes")];
    for part in [format!("href=\"{url}\""), format!(">{name}<"), description.to_string()] {
      assert!(card.contains(&part), "{part}: {card}");
    }
    assert_eq!(card.contains(">down<"), url.starts_with("http"), "{card}");
    assert_eq!(card.contains("class=\"desc\""), !description.is_empty(), "{card}");
  }
  for absent in
    ["Synthetic waiting item", "/synthetic/plan", "check swap", "sr_0123456789ab", &session_id]
  {
    assert!(!healthy.contains(absent), "{absent}: {healthy}");
  }
  assert!(!healthy.contains("Broken"), "an unchecked login is not broken: {healthy}");

  let state = home.path().join("host_auth.json");
  std::fs::write(
    &state,
    json!({
      "hosts": [
        {"alias": "host-needs", "status": "needs-okta", "detail": ""},
        {"alias": "host-ok", "status": "ok", "detail": ""},
      ],
      "logins": {"synthetic": {"status": "needs_user"}},
    })
    .to_string(),
  )
  .expect("the login state");
  let needs_user = get().await;
  for wanted in
    ["Broken", "href=\"/host-auth#login:synthetic\"", "href=\"/host-auth#host:host-needs\""]
  {
    assert!(needs_user.contains(wanted), "{wanted}: {needs_user}");
  }
  assert!(!needs_user.contains("host-ok"), "{needs_user}");

  std::fs::write(&state, "{").expect("a torn state file");
  let unreadable = get().await;
  assert!(unreadable.contains("Broken"), "{unreadable}");
  assert!(unreadable.contains("Could not read host logins"), "{unreadable}");
}

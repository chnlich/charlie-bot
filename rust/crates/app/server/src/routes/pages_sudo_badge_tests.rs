use std::path::Path;

use super::tests::{TEST_ACCESS_KEY, body_text, gated_app_with_session, page_request};
use crate::composition::PAGE_STATE;
use axum::http::StatusCode;
use tower::ServiceExt;

struct CharlieBotHomeEnv(Option<std::ffi::OsString>);

impl Drop for CharlieBotHomeEnv {
  fn drop(&mut self) {
    // SAFETY: this is the only app-server test that changes CHARLIEBOT_HOME.
    unsafe {
      match self.0.take() {
        Some(value) => std::env::set_var(charliebot_core::home::CHARLIEBOT_HOME_ENV, value),
        None => std::env::remove_var(charliebot_core::home::CHARLIEBOT_HOME_ENV),
      }
    }
  }
}

fn use_charliebot_home(home: &Path) -> CharlieBotHomeEnv {
  let previous = CharlieBotHomeEnv(std::env::var_os(charliebot_core::home::CHARLIEBOT_HOME_ENV));
  // SAFETY: this is the only app-server test that changes CHARLIEBOT_HOME.
  unsafe { std::env::set_var(charliebot_core::home::CHARLIEBOT_HOME_ENV, home) };
  previous
}

/// The home card counts active sudo requests from disk without running live host probes.
#[tokio::test]
#[ignore = "integration"]
async fn the_home_card_renders_the_pending_sudo_count() {
  let _page_state = PAGE_STATE.read().await;
  let home = tempfile::tempdir().expect("a temporary home");
  let (app, session_id) = gated_app_with_session(&home).await;
  let _home_env = use_charliebot_home(home.path());
  let request_dir = home.path().join("host_auth_requests");
  std::fs::create_dir(&request_dir).expect("the request directory is created");
  let record = serde_json::json!({
    "id": "sr_0123456789ab",
    "session_id": session_id,
    "host": "host-a",
    "command": "swapon --show",
    "sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
    "reason": "check swap",
    "rollback": "read only",
    "change_ticket": null,
    "timeout_sec": 300,
    "status": "pending",
    "created_at": "2026-12-06T00:00:00Z",
    "decided_at": null,
    "finished_at": null,
    "exit_code": null,
    "output_summary": null
  });
  std::fs::write(request_dir.join("sr_0123456789ab.json"), record.to_string())
    .expect("the pending request is written");

  let response =
    app.oneshot(page_request("/home", Some(TEST_ACCESS_KEY))).await.expect("the home page answers");
  assert_eq!(response.status(), StatusCode::OK);
  let body = body_text(response).await;
  assert!(
    body.contains("<span class=\"pending\">1 pending</span>"),
    "the active request is counted"
  );
  assert!(body.contains("/host-auth"), "the badge belongs to the host-auth card");
}

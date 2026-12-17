//! Public create-route validation of the session archive metadata slot.

use axum::extract::State;
use axum::http::StatusCode;
use serde_json::json;
use std::sync::Arc;

use crate::test_support::{answer, feature_context_with_tasks, json_request};
use crate::write_routes::create_session;

const SESSION_API_TEST_CONFIG: &str = "backends:\n  options:\n    - {id: synthetic-a, label: Synthetic A, type: synthetic, model: model-a}\n  calls:\n    new_session: synthetic-a\n";

#[tokio::test]
async fn create_validates_the_session_archive_slot_as_one_group() {
  for (body, needle) in [
    (json!({"archive_mode": "forever"}), "archive_mode"),
    (json!({"archive_mode": "ttl"}), "archive_inbound_at"),
    (json!({"archive_mode": "ttl", "archive_inbound_at": "not a timestamp"}), "archive_inbound_at"),
  ] {
    let (_home, handles) = feature_context_with_tasks(SESSION_API_TEST_CONFIG);
    let features = Arc::clone(&handles.features);
    let (headers, body) = json_request(body);

    let (status, detail) = answer(create_session(State(features), headers, body).await).await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(detail["detail"][0]["msg"].as_str().unwrap().contains(needle), "{detail}");
  }

  let (_home, handles) = feature_context_with_tasks(SESSION_API_TEST_CONFIG);
  let features = Arc::clone(&handles.features);
  let (headers, body) =
    json_request(json!({"archive_mode": "ttl", "archive_inbound_at": "2026-01-01T00:00:00Z"}));
  let (status, created) = answer(create_session(State(features), headers, body).await).await;
  assert_eq!(status, StatusCode::OK, "{created}");
  assert_eq!(created["archive_mode"], "ttl");
  assert_eq!(created["archive_inbound_at"], "2026-01-01T00:00:00Z");
}

//! The tests of what a card needs from the drafts routes: the read route's states, the content type of an operator's
//! send, and the Waiting on you items that a send closes.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request as HttpRequest, StatusCode, header};
use charliebot_cli_common::draft::AI_AUTO_REPLY_PREFIX;
use charliebot_core::event_types;
use charliebot_services::FeatureContext;
use charliebot_tasks::task_runtime::TaskRuntime;
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::api::tests::{
  agent_authorization, answer, events, register_request, registered_draft, send_request, service,
};
use crate::test_support::{self, Reply, SyntheticPlatform};

async fn read_draft(tasks: &TaskRuntime, session: &str, draft_id: &str) -> (StatusCode, Value) {
  let request = HttpRequest::builder()
    .uri(format!("/api/sessions/{session}/drafts/{draft_id}"))
    .body(Body::empty())
    .unwrap();
  answer(service(tasks).oneshot(request).await.unwrap()).await
}

async fn click(tasks: &TaskRuntime, session: &str, draft_id: &str) -> StatusCode {
  answer(service(tasks).oneshot(send_request(session, draft_id, None)).await.unwrap()).await.0
}

#[tokio::test]
async fn the_read_route_answers_each_state_from_the_log() {
  let platform = SyntheticPlatform::scripted(vec![
    Reply::rejected("not_in_channel"),
    Reply::unknown("timed out"),
  ]);
  let (_home, features, tasks) = test_support::home(platform);
  let session = test_support::create_session(&features, "draft-read").await;
  let body = "the body\n";
  let draft_id = registered_draft(&tasks, &session, body).await;

  let (status, view) = read_draft(&tasks, &session, &draft_id).await;
  assert_eq!(status, StatusCode::OK);
  assert_eq!(view["state"], "sendable");
  assert_eq!(view["body"], body);
  assert_eq!(view["target"], "Channel C1");

  click(&tasks, &session, &draft_id).await;
  let view = read_draft(&tasks, &session, &draft_id).await.1;
  assert_eq!((&view["state"], &view["detail"]), (&json!("failed"), &json!("not_in_channel")));
  click(&tasks, &session, &draft_id).await;
  assert_eq!(read_draft(&tasks, &session, &draft_id).await.1["state"], "unknown");
  click(&tasks, &session, &draft_id).await;
  let view = read_draft(&tasks, &session, &draft_id).await.1;
  assert_eq!(view["state"], "sent");
  assert_eq!(view["url"], "https://chat.example/archives/C1/p1");
  assert!(view["sent_at"].as_str().is_some_and(|at| !at.is_empty()));

  let old = registered_draft(&tasks, &session, "old").await;
  let request = register_request(&session, json!({"channel": "C1"}), "new", Some(&old));
  let (_, new) = answer(service(&tasks).oneshot(request).await.unwrap()).await;
  let view = read_draft(&tasks, &session, &old).await.1;
  assert_eq!((&view["state"], &view["replaced_by"]), (&json!("replaced"), &new["draft_id"]));

  assert_eq!(read_draft(&tasks, &session, "no-such").await.0, StatusCode::NOT_FOUND);
  assert_eq!(read_draft(&tasks, "no-such", &old).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn an_operators_send_without_a_json_content_type_posts_nothing() {
  let platform = SyntheticPlatform::scripted(Vec::new());
  let (_home, features, tasks) = test_support::home(Arc::clone(&platform));
  let session = test_support::create_session(&features, "draft-ping").await;
  let draft_id = registered_draft(&tasks, &session, "the body").await;

  for content_type in [None, Some("text/ping"), Some("application/x-www-form-urlencoded")] {
    let mut request = HttpRequest::builder()
      .method("POST")
      .uri(format!("/api/sessions/{session}/drafts/{draft_id}/send"));
    if let Some(content_type) = content_type {
      request = request.header(header::CONTENT_TYPE, content_type);
    }
    let response = service(&tasks).oneshot(request.body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE, "{content_type:?}");
  }
  assert!(platform.calls().is_empty());
}

/// Writes the session's waiting page, with a card for each draft.
pub(crate) fn write_page(features: &FeatureContext, session: &str, drafts: &[&str], extra: &str) {
  let cards: String = drafts
    .iter()
    .map(|id| {
      format!(r#"<p><a class="draft-card" href="/?session={session}#draft-{id}">c</a></p>"#)
    })
    .collect();
  let dir = features.store.session_dir(session).join("artifacts");
  std::fs::create_dir_all(&dir).unwrap();
  std::fs::write(dir.join("waiting_a.html"), format!("<body>{cards}{extra}</body>")).unwrap();
}

/// The `answered_items` of each logged `draft_sent`, in log order.
pub(crate) fn closed(features: &FeatureContext, session: &str) -> Vec<Value> {
  events(features, session)
    .into_iter()
    .filter(|event| event["type"] == event_types::DRAFT_SENT)
    .map(|event| event[event_types::ANSWERED_ITEMS].clone())
    .collect()
}

#[tokio::test]
async fn an_operator_sending_the_only_draft_closes_the_item() {
  let (_home, features, tasks) = test_support::home(SyntheticPlatform::scripted(Vec::new()));
  let session = test_support::create_session(&features, "draft-only").await;
  let draft = registered_draft(&tasks, &session, "only").await;
  write_page(&features, &session, &[&draft], "");

  assert_eq!(click(&tasks, &session, &draft).await, StatusCode::OK);
  assert_eq!(closed(&features, &session), [json!(["item-a"])]);
}

#[tokio::test]
async fn the_last_click_of_a_pages_drafts_closes_the_item_that_links_it() {
  let (_home, features, tasks) = test_support::home(SyntheticPlatform::scripted(Vec::new()));
  let session = test_support::create_session(&features, "draft-close").await;
  let first = registered_draft(&tasks, &session, "first").await;
  let second = registered_draft(&tasks, &session, "second").await;
  write_page(&features, &session, &[&first, &second], "");

  click(&tasks, &session, &first).await;
  click(&tasks, &session, &second).await;

  assert_eq!(closed(&features, &session), [Value::Null, json!(["item-a"])]);
}

#[tokio::test]
async fn an_open_question_and_an_agents_send_close_nothing() {
  let (_home, features, tasks) = test_support::home(SyntheticPlatform::scripted(Vec::new()));
  let session = test_support::create_session(&features, "draft-no-close").await;
  let asked = registered_draft(&tasks, &session, "asked").await;
  write_page(&features, &session, &[&asked], "OPEN-FORK");
  click(&tasks, &session, &asked).await;

  let auto = registered_draft(&tasks, &session, &format!("{AI_AUTO_REPLY_PREFIX} hi")).await;
  write_page(&features, &session, &[&auto], "");
  let authorization = agent_authorization(&features, &session, "run-agent").await;
  let request = send_request(&session, &auto, Some(&authorization));
  assert_eq!(service(&tasks).oneshot(request).await.unwrap().status(), StatusCode::OK);

  assert_eq!(closed(&features, &session), [Value::Null, Value::Null]);
}

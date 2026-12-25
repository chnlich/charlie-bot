//! The tests of a withdrawal through the routes, and of the `replaces` check at registration.

use std::sync::Arc;
use std::time::Duration;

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
use crate::test_support::{self, Gate, Reply, SyntheticPlatform};

async fn withdraw(
  tasks: &TaskRuntime,
  session: &str,
  draft_id: &str,
  authorization: Option<&str>,
) -> (StatusCode, Value) {
  let mut request = HttpRequest::builder()
    .method("POST")
    .uri(format!("/api/sessions/{session}/drafts/{draft_id}/withdraw"))
    .header(header::CONTENT_TYPE, "application/json");
  if let Some(authorization) = authorization {
    request = request.header(header::AUTHORIZATION, authorization);
  }
  answer(service(tasks).oneshot(request.body(Body::empty()).unwrap()).await.unwrap()).await
}

async fn send(
  tasks: &TaskRuntime,
  session: &str,
  draft_id: &str,
  authorization: Option<&str>,
) -> (StatusCode, Value) {
  let request = send_request(session, draft_id, authorization);
  answer(service(tasks).oneshot(request).await.unwrap()).await
}

async fn replace(tasks: &TaskRuntime, session: &str, replaces: &str) -> (StatusCode, Value) {
  let request = register_request(session, json!({"channel": "C1"}), "new", Some(replaces));
  answer(service(tasks).oneshot(request).await.unwrap()).await
}

fn count(features: &FeatureContext, session: &str, kind: &str) -> usize {
  events(features, session).iter().filter(|event| event["type"] == kind).count()
}

#[tokio::test]
async fn a_replaces_value_that_names_no_draft_of_the_session_registers_nothing() {
  let (_home, features, tasks) = test_support::home(SyntheticPlatform::scripted(Vec::new()));
  let session = test_support::create_session(&features, "replaces-own").await;
  let other = test_support::create_session(&features, "replaces-other").await;
  let own = registered_draft(&tasks, &session, "old").await;
  let foreign = registered_draft(&tasks, &other, "elsewhere").await;

  for value in [&own[..8], "no-such-draft", foreign.as_str()] {
    let (status, answered) = replace(&tasks, &session, value).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{value}");
    assert!(answered["detail"].as_str().unwrap().contains(value), "{answered}");
  }
  assert_eq!(count(&features, &session, event_types::DRAFT_REGISTERED), 1);

  assert_eq!(replace(&tasks, &session, &own).await.0, StatusCode::OK);
  assert_eq!(send(&tasks, &session, &own, None).await.0, StatusCode::CONFLICT);
}

#[tokio::test]
async fn a_withdrawn_draft_is_refused_to_the_operator_and_to_an_agent() {
  let platform = SyntheticPlatform::scripted(vec![Reply::unknown("timed out")]);
  let (_home, features, tasks) = test_support::home(Arc::clone(&platform));
  let session = test_support::create_session(&features, "withdraw-send").await;
  let authorization = agent_authorization(&features, &session, "run-agent").await;
  let body = format!("{AI_AUTO_REPLY_PREFIX} hi");
  let draft_id = registered_draft(&tasks, &session, &body).await;
  // The last send's result is unknown, and the draft can still be withdrawn.
  send(&tasks, &session, &draft_id, None).await;
  let recorder = test_support::install_wake_recorder(&tasks);

  let (status, _) = withdraw(&tasks, &session, &draft_id, Some(&authorization)).await;
  assert_eq!(status, StatusCode::OK);
  assert_eq!(withdraw(&tasks, &session, &draft_id, None).await.0, StatusCode::OK);
  assert_eq!(count(&features, &session, event_types::DRAFT_WITHDRAWN), 1);

  for authorization in [None, Some(authorization.as_str())] {
    let (status, answered) = send(&tasks, &session, &draft_id, authorization).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(answered["detail"].as_str().unwrap().contains("withdrawn"), "{answered}");
  }
  assert_eq!(platform.calls().len(), 1, "only the send before the withdrawal reached the platform");
  assert!(recorder.launches().is_empty());
}

#[tokio::test]
async fn a_sent_or_replaced_draft_cannot_be_withdrawn() {
  let (_home, features, tasks) = test_support::home(SyntheticPlatform::scripted(Vec::new()));
  let session = test_support::create_session(&features, "withdraw-refused").await;
  let sent = registered_draft(&tasks, &session, "sent").await;
  send(&tasks, &session, &sent, None).await;
  let replaced = registered_draft(&tasks, &session, "replaced").await;
  replace(&tasks, &session, &replaced).await;

  for (draft_id, says) in [(&sent, "already sent"), (&replaced, "replaced by")] {
    let (status, answered) = withdraw(&tasks, &session, draft_id, None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(answered["detail"].as_str().unwrap().contains(says), "{answered}");
  }
  assert_eq!(withdraw(&tasks, &session, "no-such", None).await.0, StatusCode::NOT_FOUND);
  assert_eq!(count(&features, &session, event_types::DRAFT_WITHDRAWN), 0);
}

/// Asserts that a withdrawal waits while a post is held, then releases the post and returns the withdrawal's status.
async fn withdraw_while_posting(
  tasks: &TaskRuntime,
  session: &str,
  draft_id: &str,
  gate: &Gate,
) -> StatusCode {
  let withdrawal = withdraw(tasks, session, draft_id, None);
  tokio::pin!(withdrawal);
  let early = tokio::time::timeout(Duration::from_millis(10), &mut withdrawal).await;
  assert!(early.is_err(), "the withdrawal waits for the post: {early:?}");
  gate.release.notify_one();
  withdrawal.await.0
}

#[tokio::test]
async fn a_withdrawal_during_a_send_loses_and_the_send_is_recorded() {
  let gate = Arc::new(Gate::default());
  let platform = SyntheticPlatform::scripted(vec![Reply::Gated(Arc::clone(&gate))]);
  let (_home, features, tasks) = test_support::home(Arc::clone(&platform));
  let session = test_support::create_session(&features, "withdraw-race").await;
  let draft_id = registered_draft(&tasks, &session, "race").await;

  let (sent, withdrawn) = tokio::join!(send(&tasks, &session, &draft_id, None), async {
    gate.entered.notified().await;
    withdraw_while_posting(&tasks, &session, &draft_id, &gate).await
  });

  assert_eq!((sent.0, withdrawn), (StatusCode::OK, StatusCode::CONFLICT));
  assert_eq!(count(&features, &session, event_types::DRAFT_SENT), 1);
  assert_eq!(count(&features, &session, event_types::DRAFT_WITHDRAWN), 0);
}

#[tokio::test]
async fn a_send_whose_caller_leaves_mid_post_is_still_recorded_before_a_withdrawal() {
  let gate = Arc::new(Gate::default());
  let platform = SyntheticPlatform::scripted(vec![Reply::Gated(Arc::clone(&gate))]);
  let (_home, features, tasks) = test_support::home(Arc::clone(&platform));
  let session = test_support::create_session(&features, "withdraw-left").await;
  let draft_id = registered_draft(&tasks, &session, "left").await;

  // The caller's request is dropped as soon as the platform has the message.
  tokio::select! {
    answered = send(&tasks, &session, &draft_id, None) => panic!("the post is held: {answered:?}"),
    () = gate.entered.notified() => {}
  }

  let withdrawn = withdraw_while_posting(&tasks, &session, &draft_id, &gate).await;
  assert_eq!(withdrawn, StatusCode::CONFLICT);
  assert_eq!(count(&features, &session, event_types::DRAFT_SENT), 1);
}

#[tokio::test]
async fn a_send_and_a_withdrawal_started_together_end_with_exactly_one() {
  let platform = SyntheticPlatform::scripted(Vec::new());
  let (_home, features, tasks) = test_support::home(Arc::clone(&platform));
  let session = test_support::create_session(&features, "withdraw-together").await;
  let draft_id = registered_draft(&tasks, &session, "together").await;

  let (withdrawn, sent) = tokio::join!(
    withdraw(&tasks, &session, &draft_id, None),
    send(&tasks, &session, &draft_id, None)
  );

  assert_eq!(
    [sent.0, withdrawn.0].iter().filter(|status| **status == StatusCode::OK).count(),
    1,
    "{sent:?} {withdrawn:?}"
  );
  assert_eq!(
    count(&features, &session, event_types::DRAFT_SENT)
      + count(&features, &session, event_types::DRAFT_WITHDRAWN),
    1
  );
  assert_eq!(platform.calls().len(), count(&features, &session, event_types::DRAFT_SENT));
}

#[tokio::test]
async fn a_withdrawn_draft_does_not_hold_the_pages_item_open() {
  let (_home, features, tasks) = test_support::home(SyntheticPlatform::scripted(Vec::new()));
  let session = test_support::create_session(&features, "withdraw-close").await;
  let first = registered_draft(&tasks, &session, "first").await;
  let second = registered_draft(&tasks, &session, "second").await;
  crate::card_tests::write_page(&features, &session, &[&first, &second], "");

  withdraw(&tasks, &session, &second, None).await;
  send(&tasks, &session, &first, None).await;

  assert_eq!(crate::card_tests::closed(&features, &session), [json!(["item-a"])]);
}

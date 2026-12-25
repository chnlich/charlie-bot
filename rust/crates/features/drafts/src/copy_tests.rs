//! The tests of a draft that a copied session carries: one state in every copy.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request as HttpRequest, StatusCode, header};
use charliebot_core::event_types;
use charliebot_services::FeatureContext;
use charliebot_services::caller_identity::CallerIdentity;
use charliebot_tasks::completion::CompletionEvidence;
use charliebot_tasks::task_runtime::TaskRuntime;
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::api::tests::{
  answer, events, register_request, registered_draft, send_request, service,
};
use crate::card_tests::{closed, write_page};
use crate::page_close;
use crate::test_support::{self, Gate, Reply, SyntheticPlatform};

async fn fork(features: &FeatureContext, session: &str) -> String {
  features.store.fork_session(session, None, None).await.expect("the session forks").id
}

async fn send(tasks: &TaskRuntime, session: &str, draft_id: &str) -> StatusCode {
  answer(service(tasks).oneshot(send_request(session, draft_id, None)).await.unwrap()).await.0
}

async fn withdraw(tasks: &TaskRuntime, session: &str, draft_id: &str) -> StatusCode {
  let request = HttpRequest::builder()
    .method("POST")
    .uri(format!("/api/sessions/{session}/drafts/{draft_id}/withdraw"))
    .header(header::CONTENT_TYPE, "application/json")
    .body(Body::empty())
    .unwrap();
  answer(service(tasks).oneshot(request).await.unwrap()).await.0
}

async fn view(tasks: &TaskRuntime, session: &str, draft_id: &str) -> Value {
  let request = HttpRequest::builder()
    .uri(format!("/api/sessions/{session}/drafts/{draft_id}"))
    .body(Body::empty())
    .unwrap();
  answer(service(tasks).oneshot(request).await.unwrap()).await.1
}

async fn replace(tasks: &TaskRuntime, session: &str, replaces: &str) -> String {
  let request = register_request(session, json!({"channel": "C1"}), "new", Some(replaces));
  let (status, answered) = answer(service(tasks).oneshot(request).await.unwrap()).await;
  assert_eq!(status, StatusCode::OK, "{answered}");
  answered["draft_id"].as_str().unwrap().to_string()
}

fn count(features: &FeatureContext, session: &str, kind: &str) -> usize {
  events(features, session).iter().filter(|event| event["type"] == kind).count()
}

/// Every session of `sessions` shows `draft_id` in `state`, and none of them sends it.
async fn assert_closed(tasks: &TaskRuntime, sessions: &[&str], draft_id: &str, state: &str) {
  for session in sessions {
    assert_eq!(view(tasks, session, draft_id).await["state"], state, "{session}");
    assert_eq!(send(tasks, session, draft_id).await, StatusCode::CONFLICT, "{session}");
  }
}

#[tokio::test]
async fn a_send_from_any_copy_is_seen_by_all_of_them() {
  let platform = SyntheticPlatform::scripted(Vec::new());
  let (_home, features, tasks) = test_support::home(Arc::clone(&platform));
  let source = test_support::create_session(&features, "copy-send").await;
  let first = registered_draft(&tasks, &source, "from the source").await;
  let second = registered_draft(&tasks, &source, "from the copy").await;
  let copy = fork(&features, &source).await;
  let copy_of_copy = fork(&features, &copy).await;
  let all = [source.as_str(), copy.as_str(), copy_of_copy.as_str()];

  assert_eq!(send(&tasks, &source, &first).await, StatusCode::OK);
  assert_closed(&tasks, &all, &first, "sent").await;
  assert_eq!(send(&tasks, &copy_of_copy, &second).await, StatusCode::OK);
  assert_closed(&tasks, &all, &second, "sent").await;

  assert_eq!(platform.calls().len(), 2);
  assert_eq!(count(&features, &source, event_types::DRAFT_SENT), 2);
}

#[tokio::test]
async fn a_withdrawal_in_the_source_or_the_copy_is_seen_by_the_other() {
  let (_home, features, tasks) = test_support::home(SyntheticPlatform::scripted(Vec::new()));
  let source = test_support::create_session(&features, "copy-withdraw").await;
  let first = registered_draft(&tasks, &source, "one").await;
  let second = registered_draft(&tasks, &source, "two").await;
  let copy = fork(&features, &source).await;

  assert_eq!(withdraw(&tasks, &source, &first).await, StatusCode::OK);
  assert_eq!(withdraw(&tasks, &copy, &second).await, StatusCode::OK);

  assert_closed(&tasks, &[&source, &copy], &first, "withdrawn").await;
  assert_closed(&tasks, &[&source, &copy], &second, "withdrawn").await;
}

#[tokio::test]
async fn a_replacement_in_the_source_is_followed_from_the_copy() {
  let platform = SyntheticPlatform::scripted(Vec::new());
  let (_home, features, tasks) = test_support::home(Arc::clone(&platform));
  let source = test_support::create_session(&features, "copy-replaced").await;
  let old = registered_draft(&tasks, &source, "old").await;
  let copy = fork(&features, &source).await;

  let new = replace(&tasks, &source, &old).await;

  assert_closed(&tasks, &[&source, &copy], &old, "replaced").await;
  assert_eq!(view(&tasks, &copy, &old).await["replaced_by"], new);
  assert_eq!(view(&tasks, &copy, &new).await["state"], "sendable");
  assert_eq!(send(&tasks, &copy, &new).await, StatusCode::OK);
  assert_closed(&tasks, &[&source, &copy], &new, "sent").await;
  assert_eq!(platform.calls().len(), 1);
}

#[tokio::test]
async fn a_replacement_in_a_copy_ends_the_old_card_in_the_source() {
  let (_home, features, tasks) = test_support::home(SyntheticPlatform::scripted(Vec::new()));
  let source = test_support::create_session(&features, "copy-replaces").await;
  let old = registered_draft(&tasks, &source, "old").await;
  let sent = registered_draft(&tasks, &source, "sent").await;
  assert_eq!(send(&tasks, &source, &sent).await, StatusCode::OK);
  let copy = fork(&features, &source).await;
  let copy_of_copy = fork(&features, &copy).await;

  replace(&tasks, &copy_of_copy, &old).await;
  replace(&tasks, &copy, &sent).await;

  assert_closed(&tasks, &[&source, &copy, &copy_of_copy], &old, "withdrawn").await;
  assert_eq!(count(&features, &source, event_types::DRAFT_WITHDRAWN), 1, "a sent draft stays sent");
}

#[tokio::test]
async fn sends_from_the_source_and_the_copy_at_once_post_once() {
  let gate = Arc::new(Gate::default());
  let platform = SyntheticPlatform::scripted(vec![Reply::Gated(Arc::clone(&gate))]);
  let (_home, features, tasks) = test_support::home(Arc::clone(&platform));
  let source = test_support::create_session(&features, "copy-race").await;
  let draft_id = registered_draft(&tasks, &source, "once").await;
  let copy = fork(&features, &source).await;

  let release = async {
    gate.entered.notified().await;
    tokio::task::yield_now().await;
    gate.release.notify_one();
  };
  let (first, second, ()) =
    tokio::join!(send(&tasks, &copy, &draft_id), send(&tasks, &source, &draft_id), release);

  let mut statuses = [first, second];
  statuses.sort();
  assert_eq!(statuses, [StatusCode::OK, StatusCode::CONFLICT]);
  assert_eq!(platform.calls().len(), 1);
}

#[tokio::test]
async fn a_copy_of_a_deleted_source_keeps_the_state_of_its_own_log() {
  let platform = SyntheticPlatform::scripted(Vec::new());
  let (_home, features, tasks) = test_support::home(Arc::clone(&platform));
  let source = test_support::create_session(&features, "copy-orphan").await;
  let draft_id = registered_draft(&tasks, &source, "kept").await;
  let copy = fork(&features, &source).await;
  assert!(features.store.delete_session_permanently(&source).await.unwrap());

  assert_eq!(view(&tasks, &copy, &draft_id).await["state"], "sendable");
  assert_eq!(send(&tasks, &copy, &draft_id).await, StatusCode::OK);
  assert_closed(&tasks, &[&copy], &draft_id, "sent").await;
}

#[tokio::test]
async fn a_copy_lists_the_outcomes_its_source_holds() {
  let (_home, features, tasks) = test_support::home(SyntheticPlatform::scripted(Vec::new()));
  let source = test_support::create_session(&features, "copy-list").await;
  let draft_id = registered_draft(&tasks, &source, "listed").await;
  let copy = fork(&features, &source).await;
  assert_eq!(send(&tasks, &source, &draft_id).await, StatusCode::OK);

  let history = features.store.load_all_facts_view_sync(&copy).unwrap();
  let outcomes = features.store.copied_draft_outcomes(&copy, &history).unwrap();

  assert_eq!(outcomes.len(), 1);
  assert_eq!(outcomes[0].to_value()["type"], event_types::DRAFT_SENT);
}

#[tokio::test]
async fn a_page_of_a_copy_waits_for_the_replacement_the_copy_registered() {
  let (home, features, tasks) = test_support::home(SyntheticPlatform::scripted(Vec::new()));
  let source = test_support::create_session(&features, "copy-page").await;
  let old = registered_draft(&tasks, &source, "old").await;
  let copy = fork(&features, &source).await;
  let page = home.path().join("page.html");
  std::fs::write(
    &page,
    format!(r#"<a class="draft-card" href="/?session={copy}#draft-{old}">message</a>"#),
  )
  .unwrap();

  let new = replace(&tasks, &copy, &old).await;
  assert!(!page_close::page_is_settled(&features, &page).await.unwrap());
  assert_eq!(send(&tasks, &copy, &new).await, StatusCode::OK);
  assert!(page_close::page_is_settled(&features, &page).await.unwrap());
}

/// A click in a copy: the copy is woken and both sessions close their item; the source holds the state and is not woken.
async fn click_in_a_copy(archive_source: bool) {
  let platform = SyntheticPlatform::scripted(Vec::new());
  let (_home, features, tasks) = test_support::home(Arc::clone(&platform));
  let source = test_support::create_session(&features, "copy-click").await;
  let draft_id = registered_draft(&tasks, &source, "clicked").await;
  let copy = fork(&features, &source).await;
  // The copy's page is a copy of the source's: its card links the source's draft.
  write_page(&features, &source, &[&draft_id], "");
  let page = |session: &str| features.store.session_dir(session).join("artifacts/waiting_a.html");
  std::fs::create_dir_all(page(&copy).parent().unwrap()).unwrap();
  std::fs::copy(page(&source), page(&copy)).unwrap();
  if archive_source {
    let operator = CallerIdentity::Operator { session_id: None };
    let evidence = CompletionEvidence::default();
    tasks.completion.archive_task(&source, "archive", &evidence, &operator, false).await.unwrap();
  }
  let recorder = test_support::install_wake_recorder(&tasks);

  assert_eq!(send(&tasks, &copy, &draft_id).await, StatusCode::OK);

  let launches = recorder.launches();
  assert_eq!(launches.len(), 1);
  assert_eq!(launches[0].session_id, copy);
  assert_eq!(launches[0].input_types, [event_types::DRAFT_SENT.to_string()]);
  assert!(tasks.dispatch.pending_inputs(&source).unwrap().is_empty(), "no later wake either");
  for session in [&source, &copy] {
    assert_eq!(closed(&features, session), [json!(["item-a"])], "{session}");
  }
  assert_closed(&tasks, &[&source, &copy], &draft_id, "sent").await;
}

#[tokio::test]
async fn a_click_in_a_copy_is_heard_there_and_closes_both_items() {
  click_in_a_copy(false).await;
}

#[tokio::test]
async fn a_click_in_a_copy_of_an_archived_source_is_heard_in_the_copy() {
  click_in_a_copy(true).await;
}

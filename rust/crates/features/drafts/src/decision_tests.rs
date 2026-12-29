//! The tests of a draft that is the operator's own decision: it goes out on the operator's click, or once on the
//! operator's own words that `asked_by` names, and on nothing else.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request as HttpRequest, StatusCode, header};
use charliebot_cli_common::draft::REGISTER_PATH;
use charliebot_core::event_types::{self, AI_AUTO_REPLY_PREFIX};
use charliebot_core::reply_to::{Kind, Place, ReplyTo};
use charliebot_services::FeatureContext;
use charliebot_services::draft::{AutomaticSendCheck, Origin, RegisteredDraft, Verdict};
use charliebot_store::control_events::{ACTOR_USER, build_control_event};
use charliebot_tasks::task_runtime::TaskRuntime;
use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::api::tests::{
  agent_authorization, answer, events, register_request, send_request, service,
};
use crate::error::DraftError;
use crate::send::send_draft;
use crate::test_support::{self, Gate, Reply, SyntheticPlatform};

fn decision() -> Value {
  json!({"channel": "C1", "decision": true})
}

/// Appends a message that the operator typed in `session`, and returns its number.
async fn typed(features: &FeatureContext, session: &str) -> usize {
  let number = events(features, session).len();
  let words = [("content".to_string(), json!("approve it"))];
  let event = build_control_event(event_types::USER, ACTOR_USER, session, None, None, words);
  features.store.append_chat_event(session, event).await.unwrap();
  number
}

/// Registers the decision with `fields` added to the request, and returns the answer.
async fn register(
  tasks: &TaskRuntime,
  session: &str,
  body: &str,
  fields: Value,
) -> (StatusCode, Value) {
  let mut payload =
    json!({"session_id": session, "platform": "synthetic", "target": decision(), "body": body});
  payload.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
  let request = HttpRequest::post(REGISTER_PATH)
    .header(header::CONTENT_TYPE, "application/json")
    .body(Body::from(payload.to_string()))
    .unwrap();
  answer(service(tasks).oneshot(request).await.unwrap()).await
}

async fn asked(tasks: &TaskRuntime, session: &str, body: &str, event: usize) -> String {
  let (status, value) = register(tasks, session, body, json!({"asked_by": event})).await;
  assert_eq!(status, StatusCode::OK, "{value}");
  value["draft_id"].as_str().unwrap().to_string()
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

/// Without the operator's words, the auto-reply prefix, a copied session, a replacement and a named answer give no
/// agent a send.
#[tokio::test]
async fn only_the_operator_sends_a_decision_whatever_its_body_starts_with() {
  let platform = SyntheticPlatform::scripted(Vec::new());
  let (_home, features, tasks) = test_support::home(Arc::clone(&platform));
  let session = test_support::create_session(&features, "draft-decision").await;
  let register = async |target: Value, body: &str, replaces: Option<&str>| {
    let request = register_request(&session, target, body, replaces);
    let (status, value) = answer(service(&tasks).oneshot(request).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK, "{value}");
    value["draft_id"].as_str().unwrap().to_string()
  };
  let text = format!("{AI_AUTO_REPLY_PREFIX} looks right");
  let comment = register(json!({"channel": "C1"}), &text, None).await;
  let with_text = register(decision(), &text, Some(&comment)).await;
  let without_text = register(decision(), "", None).await;
  let copy = features.store.fork_session(&session, None, None).await.unwrap().id;
  let runs = [
    (&session, agent_authorization(&features, &session, "run-source").await),
    (&copy, agent_authorization(&features, &copy, "run-copy").await),
  ];

  for draft_id in [&with_text, &without_text] {
    for (named, _) in &runs {
      for (_, authorization) in &runs {
        let (status, value) = send(&tasks, named, draft_id, Some(authorization)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{value}");
        let mut answering = send_request(named, draft_id, Some(authorization));
        *answering.body_mut() = Body::from(json!({"answers": "1700000000.000100"}).to_string());
        let status = service(&tasks).oneshot(answering).await.unwrap().status();
        assert_eq!(status, StatusCode::FORBIDDEN);
      }
    }
  }
  assert!(platform.calls().is_empty(), "no agent send reaches the platform");
  assert!(events(&features, &session).iter().all(|event| event["type"] != event_types::DRAFT_SENT));

  let (clicked, _) = send(&tasks, &copy, &with_text, None).await;
  assert_eq!(clicked, StatusCode::OK);
  assert_eq!(platform.calls().len(), 1);
}

#[tokio::test]
async fn a_decision_goes_out_once_on_the_operators_words_and_a_click_sends_the_second_card() {
  let platform = SyntheticPlatform::scripted(Vec::new());
  let (_home, features, tasks) = test_support::home(Arc::clone(&platform));
  let session = test_support::create_session(&features, "decision-asked").await;
  let event = typed(&features, &session).await;
  let first = asked(&tasks, &session, "", event).await;
  let copy = features.store.fork_session(&session, None, None).await.unwrap().id;
  let own = agent_authorization(&features, &session, "run-source").await;
  let others = agent_authorization(&features, &copy, "run-copy").await;

  let (status, value) = send(&tasks, &copy, &first, Some(&others)).await;
  assert_eq!(status, StatusCode::FORBIDDEN, "a copy's run does not send the card: {value}");
  let (status, value) = register(&tasks, &copy, "", json!({"asked_by": event})).await;
  assert_eq!(status, StatusCode::FORBIDDEN, "the words were not written to the copy: {value}");

  let (status, value) = send(&tasks, &session, &first, Some(&own)).await;
  assert_eq!(status, StatusCode::OK, "{value}");
  assert_eq!(platform.calls().len(), 1);

  let second = asked(&tasks, &session, "with a text", event).await;
  let (_, held) = send(&tasks, &session, &second, Some(&own)).await;
  assert_eq!(held["outcome"], "held", "{held}");
  assert_eq!(platform.calls().len(), 1, "another text does not repeat the decision");

  let (status, _) = send(&tasks, &session, &second, None).await;
  assert_eq!(status, StatusCode::OK);
  assert_eq!(platform.calls().len(), 2);
}

#[tokio::test]
async fn two_cards_of_one_decision_sent_at_the_same_time_post_once() {
  let gate = Arc::new(Gate::default());
  let platform = SyntheticPlatform::scripted(vec![Reply::Gated(Arc::clone(&gate))]);
  let (_home, features, tasks) = test_support::home(Arc::clone(&platform));
  let session = test_support::create_session(&features, "decision-twice").await;
  let event = typed(&features, &session).await;
  let first = asked(&tasks, &session, "", event).await;
  let second = asked(&tasks, &session, "with a text", event).await;
  let own = agent_authorization(&features, &session, "run-source").await;

  let release = async {
    gate.entered.notified().await;
    tokio::task::yield_now().await;
    gate.release.notify_one();
  };
  let (one, two, ()) = tokio::join!(
    send(&tasks, &session, &first, Some(&own)),
    send(&tasks, &session, &second, Some(&own)),
    release
  );

  let held = [&one, &two].iter().filter(|(_, value)| value["outcome"] == "held").count();
  assert_eq!((held, platform.calls().len()), (1, 1), "{one:?} {two:?}");
}

struct AlwaysSend;

impl AutomaticSendCheck for AlwaysSend {
  fn check<'a>(
    &'a self,
    _draft: &'a RegisteredDraft,
    _reply_to: &'a ReplyTo,
  ) -> BoxFuture<'a, anyhow::Result<Verdict>> {
    Box::pin(async { Ok(Verdict::Send) })
  }
}

#[tokio::test]
async fn an_automatic_send_of_a_decision_is_refused_also_when_it_names_the_operators_words() {
  let platform = SyntheticPlatform::scripted(Vec::new());
  let (_home, features, tasks) = test_support::home(Arc::clone(&platform));
  let session = test_support::create_session(&features, "decision-automatic").await;
  let event = typed(&features, &session).await;
  let reply_to = ReplyTo {
    channel: "C1".to_string(),
    ts: "1700000000.000100".to_string(),
    asker: "the asker".to_string(),
    text: "a question".to_string(),
    place: Place::PublicChannel,
    kind: Kind::Answer,
    sources: vec!["https://example.com/message".to_string()],
    covered: vec!["1700000000.000100".to_string()],
  };
  let fields = json!({"asked_by": event, "reply_to": reply_to});
  let (status, value) = register(&tasks, &session, "", fields).await;
  assert_eq!(status, StatusCode::OK, "{value}");

  let origin = Origin::Automatic(&AlwaysSend);
  let draft_id = value["draft_id"].as_str().unwrap();
  let refused =
    send_draft(&features, &tasks.dispatch, &tasks.pool, &session, draft_id, origin).await;

  assert!(matches!(refused, Err(DraftError::NotPermitted(_))), "{refused:?}");
  assert!(platform.calls().is_empty());
}

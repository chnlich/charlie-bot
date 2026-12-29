//! The draft routes: the internal one the CLI registers through, and the ones that send and withdraw a registered
//! draft. The card's
//! read route is mounted here from `view`.
//!
//! Each route reads the request and the caller, calls the shared registration or send path, and maps its error to a
//! status. Registration validates the platform target and appends `draft_registered`. A send derives sendability from
//! the log under the draft's lock. Operators may send any registered draft; sessions may send only bodies starting
//! with the shared auto-reply prefix, to a target that the platform does not keep for the operator. It appends `draft_sent` or `draft_failed`; only an operator send wakes the session.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{FromRef, Path, State};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use charliebot_cli_common::draft::{
  ASKED_PATH, READ_PATH, REGISTER_PATH, SEND_PATH, WITHDRAW_PATH,
};
use charliebot_compat::extract::{self, ValidatedJson};
use charliebot_compat::responses;
use charliebot_compat::routing::{get_only, post_only};
use charliebot_compat::session_links::session_page_path;
use charliebot_core::reply_to::ReplyTo;
use charliebot_html::draft_card::DRAFT_FRAGMENT_PREFIX;
use charliebot_services::FeatureContext;
use charliebot_services::caller::{self};
use charliebot_services::caller_identity::CallerIdentity;
use charliebot_store::control_events::{ACTOR_AGENT, ACTOR_USER};
use charliebot_tasks::dispatch::Dispatcher;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::asked_route;
use crate::error::{DraftError, error_response};
use crate::log;
use charliebot_services::draft::{Held, NewDraft, Origin, SendOutcome};

use crate::registration::register_draft;
use crate::send::send_draft;
use crate::send_guard;
use crate::view;
use crate::withdraw::withdraw_draft;

/// The paths the draft router mounts. The registry answers the trailing-slash redirect's claim from them.
pub const ROUTE_PATTERNS: &[&str] =
  &[REGISTER_PATH, ASKED_PATH, READ_PATH, SEND_PATH, WITHDRAW_PATH];

/// The state of the draft routes: the feature context, and the dispatcher that wakes a session after a send.
#[derive(Clone)]
pub struct DraftsRouteState {
  features: Arc<FeatureContext>,
  dispatch: Arc<Dispatcher>,
}

impl FromRef<DraftsRouteState> for Arc<FeatureContext> {
  fn from_ref(state: &DraftsRouteState) -> Self {
    Arc::clone(&state.features)
  }
}

impl FromRef<DraftsRouteState> for Arc<Dispatcher> {
  fn from_ref(state: &DraftsRouteState) -> Self {
    Arc::clone(&state.dispatch)
  }
}

/// The draft routes over the feature context and the dispatcher.
pub fn routes(features: &Arc<FeatureContext>, dispatch: &Arc<Dispatcher>) -> Router {
  Router::new()
    .route(REGISTER_PATH, post_only(register))
    .route(SEND_PATH, post_only(send))
    .route(ASKED_PATH, post_only(asked_route::route))
    .route(WITHDRAW_PATH, post_only(withdraw))
    .route(READ_PATH, get_only(view::route))
    .with_state(DraftsRouteState { features: Arc::clone(features), dispatch: Arc::clone(dispatch) })
}

/// The body of the register route. `target` is the platform's target object, and `replaces` names the draft the new one
/// supersedes.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RegisterBody {
  session_id: String,
  platform: String,
  target: Map<String, Value>,
  body: String,
  replaces: Option<String>,
  reply_to: Option<ReplyTo>,
  asked_by: Option<u64>,
}

async fn register(State(features): State<Arc<FeatureContext>>, request: Request<Body>) -> Response {
  let (parts, stream) = request.into_parts();
  let json = match extract::read_json(&parts.headers, stream).await {
    Ok(json) => json,
    Err(response) => return *response,
  };
  let caller = match caller::resolve_caller(&parts.headers, &features) {
    Ok(caller) => caller,
    Err(response) => return response,
  };
  let ValidatedJson(model) = match ValidatedJson::<RegisterBody>::from_json(json) {
    Ok(model) => model,
    Err(response) => return *response,
  };
  if model.asked_by.is_some()
    && let Some(refusal) = asked_route::other_session(&caller, &model.session_id)
  {
    return error_response(refusal);
  }
  let session_id = model.session_id.clone();
  let draft = NewDraft {
    session_id: model.session_id,
    platform: model.platform,
    target: Value::Object(model.target),
    body: model.body,
    replaces: model.replaces.filter(|value| !value.is_empty()),
    reply_to: model.reply_to,
    asked_by: model.asked_by,
    actor: actor(&caller),
  };
  match register_draft(&features, draft).await {
    Ok(draft_id) => responses::json(
      StatusCode::OK,
      &json!({(log::DRAFT_ID): draft_id, "card": format!("{}#{DRAFT_FRAGMENT_PREFIX}{draft_id}", session_page_path(&session_id))}),
    ),
    Err(error) => error_response(error),
  }
}

/// The body of a send. An operator's click carries none. An agent's send of an auto-reply names the message it answers.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendBody {
  answers: Option<String>,
}

async fn send(
  State(features): State<Arc<FeatureContext>>,
  State(dispatch): State<Arc<Dispatcher>>,
  Path((session_id, draft_id)): Path<(String, String)>,
  request: Request<Body>,
) -> Response {
  let (parts, stream) = request.into_parts();
  match features.store.get_session(&session_id).await {
    Ok(Some(_)) => {}
    Ok(None) => return error_response(DraftError::SessionMissing),
    Err(error) => return error_response(DraftError::Internal(error.to_string())),
  }
  let caller = match caller::resolve_caller(&parts.headers, &features) {
    Ok(caller) => caller,
    Err(response) => return response,
  };
  if let Some(refusal) = send_guard::refusal(&parts.headers, &caller) {
    return refusal;
  }
  let json = match extract::read_json(&parts.headers, stream).await {
    Ok(json) => json,
    Err(response) => return *response,
  };
  let answers = match json {
    None => None,
    Some(value) => match ValidatedJson::<SendBody>::from_json(Some(value)) {
      Ok(ValidatedJson(body)) => body.answers,
      Err(response) => return *response,
    },
  };
  let origin = Origin::Caller { caller: &caller, answers: answers.as_deref() };
  match send_draft(&features, &dispatch, &session_id, &draft_id, origin).await {
    Ok(SendOutcome::Sent(sent)) => {
      responses::json(StatusCode::OK, &json!({(log::SENDER): sent.sender, (log::URL): sent.url}))
    }
    Ok(SendOutcome::Held(held)) => held_response(held),
    Err(error) => error_response(error),
  }
}

async fn withdraw(
  State(features): State<Arc<FeatureContext>>,
  Path((session_id, draft_id)): Path<(String, String)>,
  request: Request<Body>,
) -> Response {
  let (parts, _) = request.into_parts();
  match features.store.get_session(&session_id).await {
    Ok(Some(_)) => {}
    Ok(None) => return error_response(DraftError::SessionMissing),
    Err(error) => return error_response(DraftError::Internal(error.to_string())),
  }
  let caller = match caller::resolve_caller(&parts.headers, &features) {
    Ok(caller) => caller,
    Err(response) => return response,
  };
  if let Some(refusal) = send_guard::refusal(&parts.headers, &caller) {
    return refusal;
  }
  match withdraw_draft(&features, &session_id, &draft_id, actor(&caller)).await {
    Ok(()) => {
      responses::json(StatusCode::OK, &json!({(log::DRAFT_ID): draft_id, "outcome": "withdrawn"}))
    }
    Err(error) => error_response(error),
  }
}

/// The 200 answer to an agent's send that stays for the operator: the reason and the operator posts that hold it.
fn held_response(held: Held) -> Response {
  let posts: Vec<Value> = held
    .posts
    .into_iter()
    .map(|post| json!({"at": post.at, "url": post.url, "text": post.text}))
    .collect();
  responses::json(
    StatusCode::OK,
    &json!({"outcome": "held", "reason": held.reason, "posts": posts}),
  )
}

fn actor(caller: &CallerIdentity) -> &'static str {
  if caller.is_operator() { ACTOR_USER } else { ACTOR_AGENT }
}

#[cfg(test)]
pub(crate) mod tests {
  use std::sync::Arc;

  use axum::body::{Body, to_bytes};
  use axum::http::{Request as HttpRequest, StatusCode, header};
  use charliebot_core::event_types::{self, AI_AUTO_REPLY_PREFIX};
  use charliebot_core::run_token::{self, CALLER_SESSION_HEADER, RunTokenClaims};
  use charliebot_core::text_repr::sha256_hex;
  use charliebot_services::draft::OperatorPost;
  use charliebot_services::route_claims::RouteClaims;
  use charliebot_store::run_records::{RunKind, RunRecord};
  use tower::ServiceExt;

  use super::*;
  use crate::test_support::{self, ACCESS_KEY, Reply, SyntheticPlatform};
  use charliebot_tasks::task_runtime::TaskRuntime;

  pub(crate) fn service(tasks: &TaskRuntime) -> Router {
    routes(&tasks.features, &tasks.dispatch)
  }

  pub(crate) fn register_request(
    session_id: &str,
    target: Value,
    body: &str,
    replaces: Option<&str>,
  ) -> HttpRequest<Body> {
    let payload = json!({
      "session_id": session_id,
      "platform": "synthetic",
      "target": target,
      "body": body,
      "replaces": replaces,
    });
    HttpRequest::builder()
      .method("POST")
      .uri(REGISTER_PATH)
      .header(header::CONTENT_TYPE, "application/json")
      .body(Body::from(payload.to_string()))
      .unwrap()
  }

  pub(crate) fn send_request(
    session_id: &str,
    draft_id: &str,
    authorization: Option<&str>,
  ) -> HttpRequest<Body> {
    let mut builder = HttpRequest::builder()
      .method("POST")
      .uri(format!("/api/sessions/{session_id}/drafts/{draft_id}/send"))
      .header(header::CONTENT_TYPE, "application/json");
    if let Some(authorization) = authorization {
      builder = builder.header(header::AUTHORIZATION, authorization);
    }
    builder.body(Body::empty()).unwrap()
  }

  pub(crate) async fn answer(response: Response) -> (StatusCode, Value) {
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
  }

  pub(crate) fn events(features: &FeatureContext, session_id: &str) -> Vec<Value> {
    features
      .store
      .load_chat_events_sync(session_id)
      .unwrap()
      .iter()
      .map(|event| event.to_value())
      .collect()
  }

  #[test]
  fn the_routes_claim_the_register_path_and_each_send_path() {
    let claims = RouteClaims::new(ROUTE_PATTERNS).expect("the draft route patterns are distinct");
    assert!(claims.claims(REGISTER_PATH));
    assert!(claims.claims("/api/sessions/s/drafts/d/send"));
    assert!(claims.claims("/api/sessions/s/drafts/d"));
    assert!(!claims.claims("/api/sessions//drafts/d/send"));
    assert!(!claims.claims("/api/sessions/s/drafts//send"));
    assert!(!claims.claims("/api/sessions/s/drafts/d/send/extra"));
  }

  #[tokio::test]
  async fn registration_stores_the_draft_and_returns_its_card_link() {
    let (_home, features, tasks) = test_support::home(SyntheticPlatform::scripted(Vec::new()));
    let session = test_support::create_session(&features, "draft-register").await;
    let body = "first line\nsecond line\n";

    let (status, value) = answer(
      service(&tasks)
        .oneshot(register_request(&session, json!({"channel": "C1"}), body, None))
        .await
        .unwrap(),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    let draft_id = value["draft_id"].as_str().unwrap();
    assert_eq!(value["card"], format!("/?session={session}#draft-{draft_id}"));
    let stored = events(&features, &session);
    let registered =
      stored.iter().find(|event| event["type"] == event_types::DRAFT_REGISTERED).unwrap();
    assert_eq!(registered["draft_id"], draft_id);
    assert_eq!(registered["platform"], "synthetic");
    assert_eq!(registered["target"], json!({"channel": "C1"}));
    assert_eq!(registered["target_label"], "Channel C1");
    assert_eq!(registered["body"], body, "the registered body is stored byte for byte");
    assert_eq!(registered["sha256"], sha256_hex(body));
    assert_eq!(registered["replaces"], Value::Null);
    assert_eq!(
      registered["reply_to"],
      Value::Null,
      "a draft without reply_to stays an ordinary draft"
    );
    assert_eq!(registered["actor"], "user");
  }

  #[tokio::test]
  async fn an_invalid_target_registers_nothing() {
    let (_home, features, tasks) = test_support::home(SyntheticPlatform::scripted(Vec::new()));
    let session = test_support::create_session(&features, "draft-bad-target").await;

    let (status, value) = answer(
      service(&tasks)
        .oneshot(register_request(&session, json!({"channel": ""}), "body", None))
        .await
        .unwrap(),
    )
    .await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(value["detail"], "target.channel must be a non-empty string");
    assert!(
      events(&features, &session)
        .iter()
        .all(|event| event["type"] != event_types::DRAFT_REGISTERED)
    );
  }

  #[tokio::test]
  async fn a_draft_stores_the_message_it_answers_and_a_malformed_one_registers_nothing() {
    let (_home, features, tasks) = test_support::home(SyntheticPlatform::scripted(Vec::new()));
    let session = test_support::create_session(&features, "draft-reply-to").await;
    let reply_to = json!({
      "channel": "C1", "ts": "1700000000.000100", "asker": "Colleague A", "text": "Can we have 8 GPUs?",
      "place": "dm", "kind": "answer", "sources": ["https://example.test/gpu-plan"],
      "covered": ["1700000000.000100"],
    });
    for (field, value, refusal) in [
      ("sources", json!(["javascript:alert(1)"]), Some("not an http link")),
      ("future_field", json!(true), Some("extra_forbidden")),
      ("place", json!("dm"), None),
    ] {
      let mut sent = reply_to.clone();
      sent[field] = value;
      let payload = json!({
        "session_id": session, "platform": "synthetic", "target": {"channel": "C1"},
        "body": "[AI auto reply] Here is the answer.", "reply_to": sent,
      });
      let request = HttpRequest::post(REGISTER_PATH)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(payload.to_string()))
        .unwrap();
      let (status, answered) = answer(service(&tasks).oneshot(request).await.unwrap()).await;
      let stored = events(&features, &session);
      let registered = stored.iter().find(|event| event["type"] == event_types::DRAFT_REGISTERED);
      if let Some(refusal) = refusal {
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{field}");
        assert!(answered["detail"].to_string().contains(refusal), "{answered}");
        assert!(registered.is_none(), "{field}");
      } else {
        assert_eq!(status, StatusCode::OK);
        assert_eq!(registered.unwrap()["reply_to"], reply_to);
      }
    }
  }

  #[tokio::test]
  async fn an_empty_body_registers_nothing() {
    let (_home, features, tasks) = test_support::home(SyntheticPlatform::scripted(Vec::new()));
    let session = test_support::create_session(&features, "draft-empty-body").await;

    let (status, value) = answer(
      service(&tasks)
        .oneshot(register_request(&session, json!({"channel": "C1"}), "  \n", None))
        .await
        .unwrap(),
    )
    .await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(value["detail"], "draft body is empty");
    assert!(
      events(&features, &session)
        .iter()
        .all(|event| event["type"] != event_types::DRAFT_REGISTERED)
    );
  }

  /// Writes one taste row to the home's store: the row the gloss check reads for its decided date.
  fn write_taste_row(home: &std::path::Path, id: &str, decided_at: &str) {
    let row = json!({
      "type": "row",
      "id": id,
      "decided_at": decided_at,
      "domain": "engineering/scope",
      "kind": "choice",
      "situation": "a synthetic situation",
      "options": ["a", "b"],
      "recommended": null,
      "chosen": "a",
      "reason": "a synthetic reason",
      "source": {"session_id": "synthetic", "url": "/", "event_id": "synthetic-event"},
      "supersedes": null,
    });
    std::fs::create_dir_all(home.join("taste")).expect("the taste directory is created");
    std::fs::write(home.join("taste/rows.jsonl"), format!("{row}\n"))
      .expect("the taste store writes");
  }

  #[tokio::test]
  async fn a_draft_with_a_bare_taste_id_is_refused_with_422_naming_it() {
    let (home, features, tasks) = test_support::home(SyntheticPlatform::scripted(Vec::new()));
    write_taste_row(home.path(), "T634", "2026-10-05T10:00:00Z");
    let session = test_support::create_session(&features, "draft-bare-taste-id").await;

    let (status, value) = answer(
      service(&tasks)
        .oneshot(register_request(&session, json!({"channel": "C1"}), "按 T634 保留原文\n", None))
        .await
        .unwrap(),
    )
    .await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(value["detail"].as_str().unwrap().contains("shorthand-glossed: T634"), "{value}");
    assert!(
      events(&features, &session)
        .iter()
        .all(|event| event["type"] != event_types::DRAFT_REGISTERED)
    );
  }

  #[tokio::test]
  async fn a_draft_with_a_glossed_taste_id_registers() {
    let (home, features, tasks) = test_support::home(SyntheticPlatform::scripted(Vec::new()));
    write_taste_row(home.path(), "T634", "2026-10-05T10:00:00Z");
    let session = test_support::create_session(&features, "draft-glossed-taste-id").await;

    let (status, _value) = answer(
      service(&tasks)
        .oneshot(register_request(
          &session,
          json!({"channel": "C1"}),
          "按 T634（10-05：保留你的原文）\n",
          None,
        ))
        .await
        .unwrap(),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
  }

  pub(crate) async fn registered_draft(tasks: &TaskRuntime, session: &str, body: &str) -> String {
    let (status, value) = answer(
      service(tasks)
        .oneshot(register_request(session, json!({"channel": "C1"}), body, None))
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    value["draft_id"].as_str().unwrap().to_string()
  }

  #[tokio::test]
  async fn the_operator_send_posts_the_registered_body_and_records_the_platform_result() {
    let platform = SyntheticPlatform::scripted(vec![Reply::sent()]);
    let (_home, features, tasks) = test_support::home(Arc::clone(&platform));
    let session = test_support::create_session(&features, "draft-send").await;
    let body = "line one\nline two\n";
    let draft_id = registered_draft(&tasks, &session, body).await;

    let (status, value) =
      answer(service(&tasks).oneshot(send_request(&session, &draft_id, None)).await.unwrap()).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
      value,
      json!({"sender": "U0SYNTHETIC", "url": "https://chat.example/archives/C1/p1"})
    );
    let calls = platform.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].body, body, "the platform receives the registered body byte for byte");
    let sent = events(&features, &session)
      .into_iter()
      .find(|event| event["type"] == event_types::DRAFT_SENT)
      .expect("the send records draft_sent");
    assert_eq!(sent["draft_id"], draft_id);
    assert_eq!(sent["sha256"], sha256_hex(body));
    assert_eq!(sent["sender"], "U0SYNTHETIC");
    assert_eq!(sent["url"], "https://chat.example/archives/C1/p1");
  }

  #[tokio::test]
  async fn the_sent_event_wakes_the_registered_session() {
    let platform = SyntheticPlatform::scripted(vec![Reply::sent()]);
    let (_home, features, tasks) = test_support::home(platform);
    let session = test_support::create_session(&features, "draft-wake").await;
    let recorder = test_support::install_wake_recorder(&tasks);
    let draft_id = registered_draft(&tasks, &session, "the body").await;

    let (status, _) =
      answer(service(&tasks).oneshot(send_request(&session, &draft_id, None)).await.unwrap()).await;

    assert_eq!(status, StatusCode::OK);
    let launches = recorder.launches();
    assert_eq!(launches.len(), 1);
    assert_eq!(launches[0].session_id, session);
    assert_eq!(launches[0].input_types, [event_types::DRAFT_SENT.to_string()]);
  }

  async fn launch_run(features: &Arc<FeatureContext>, session: &str, run: &str) {
    let record = RunRecord {
      charliebot_home: None,
      id: run.to_string(),
      session_id: session.to_string(),
      kind: RunKind::Work,
      input_event_ids: Vec::new(),
      task_spec_hash: None,
      task_spec_ref: None,
      prompt_snapshot_ref: None,
      retry_of_run_id: None,
      review_of_run_id: None,
      backend: None,
      model: None,
      native_session_id: None,
      pid: None,
      pid_start: None,
      started_at: None,
      ended_at: None,
      exit_code: None,
      error: None,
      repo_path: None,
      base_branch: None,
      branch_name: None,
      worktree_path: None,
      work_commits: None,
      review_start_sha: None,
      force_push_start_sha: None,
      sequence_ref: None,
      raw_log_ref: None,
      events_ref: None,
      result_ref: None,
      claimed_at: None,
      held_since: None,
    };
    let guard = features.store.control_lock().await;
    features
      .store
      .register_run_locked(&guard, session, record, Some("synthetic task"))
      .await
      .unwrap();
    drop(guard);
    features.store.record_launch(session, run, 424242, "12345").await.unwrap();
  }

  pub(crate) async fn agent_authorization(
    features: &Arc<FeatureContext>,
    session: &str,
    run: &str,
  ) -> String {
    launch_run(features, session, run).await;
    let claims = RunTokenClaims {
      session_id: session.to_string(),
      run_id: run.to_string(),
      agent: "worker".into(),
    };
    format!("Bearer {}", run_token::sign_run_token(&claims, ACCESS_KEY).unwrap())
  }

  #[tokio::test]
  async fn an_agent_sends_a_prefixed_draft_once_without_waking_an_extra_turn() {
    let platform = SyntheticPlatform::scripted(vec![Reply::sent()]);
    let (_home, features, tasks) = test_support::home(Arc::clone(&platform));
    let session = test_support::create_session(&features, "draft-agent-caller").await;
    let recorder = test_support::install_wake_recorder(&tasks);
    let authorization = agent_authorization(&features, &session, "run-agent").await;
    let body = format!("{AI_AUTO_REPLY_PREFIX} Hello");
    let draft_id = registered_draft(&tasks, &session, &body).await;

    let (status, value) = answer(
      service(&tasks)
        .oneshot(send_request(&session, &draft_id, Some(&authorization)))
        .await
        .unwrap(),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(value["url"], "https://chat.example/archives/C1/p1");
    let calls = platform.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].body, body, "the platform receives the registered body byte for byte");
    let sent = events(&features, &session)
      .into_iter()
      .find(|event| event["type"] == event_types::DRAFT_SENT)
      .expect("the agent send records draft_sent");
    assert_eq!(sent["draft_id"], draft_id);
    assert!(recorder.launches().is_empty(), "the agent command reads its own send outcome");

    let (status, _) = answer(
      service(&tasks)
        .oneshot(send_request(&session, &draft_id, Some(&authorization)))
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(platform.calls().len(), 1);
  }

  #[tokio::test]
  async fn a_held_agent_send_answers_200_with_its_posts_and_a_click_sends_it_once() {
    let held = Held {
      reason: "synthetic hold reason".to_string(),
      posts: vec![OperatorPost {
        at: "2026-12-12T10:00:00Z".to_string(),
        url: "https://chat.example/archives/C1/p2".to_string(),
        text: "I will look into it".to_string(),
      }],
    };
    let platform = SyntheticPlatform::holding(held);
    let (_home, features, tasks) = test_support::home(Arc::clone(&platform));
    let session = test_support::create_session(&features, "draft-agent-held").await;
    let authorization = agent_authorization(&features, &session, "run-agent").await;
    let body = format!("{AI_AUTO_REPLY_PREFIX} Hello");
    let draft_id = registered_draft(&tasks, &session, &body).await;
    let agent_send = HttpRequest::builder()
      .method("POST")
      .uri(format!("/api/sessions/{session}/drafts/{draft_id}/send"))
      .header(header::AUTHORIZATION, authorization.as_str())
      .header(header::CONTENT_TYPE, "application/json")
      .body(Body::from(json!({"answers": "1700000000.000100"}).to_string()))
      .unwrap();

    let (status, value) = answer(service(&tasks).oneshot(agent_send).await.unwrap()).await;

    assert_eq!(status, StatusCode::OK, "a held send answers 200 and the card stays");
    assert_eq!(
      value,
      json!({
        "outcome": "held",
        "reason": "synthetic hold reason",
        "posts": [{
          "at": "2026-12-12T10:00:00Z",
          "url": "https://chat.example/archives/C1/p2",
          "text": "I will look into it",
        }],
      })
    );
    assert_eq!(platform.answer_checks(), vec![Some("1700000000.000100".to_string())]);
    assert!(platform.calls().is_empty(), "a held draft is not posted");
    assert!(
      events(&features, &session).iter().all(|event| event["type"] != event_types::DRAFT_SENT),
      "a held draft records no draft_sent"
    );

    let (status, value) =
      answer(service(&tasks).oneshot(send_request(&session, &draft_id, None)).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(value["url"], "https://chat.example/archives/C1/p1");
    assert_eq!(platform.calls().len(), 1, "the operator's click sends the held draft once");
  }

  #[tokio::test]
  async fn an_agent_cannot_send_other_prefixes_and_the_operator_can_still_send_them() {
    let platform = SyntheticPlatform::scripted(vec![Reply::sent(), Reply::sent(), Reply::sent()]);
    let (_home, features, tasks) = test_support::home(Arc::clone(&platform));
    let session = test_support::create_session(&features, "draft-agent-prefix-required").await;
    let authorization = agent_authorization(&features, &session, "run-agent").await;
    let bodies = ["the body", "[AI reply, reviewed by Name] Hello", "Before [AI auto reply] Hello"];
    let mut draft_ids = Vec::new();

    for body in bodies {
      let draft_id = registered_draft(&tasks, &session, body).await;
      let key = format!("Bearer {ACCESS_KEY}");
      let mut from_session = send_request(&session, &draft_id, Some(&key));
      let caller = session.parse().expect("a session id is a header value");
      from_session.headers_mut().insert(CALLER_SESSION_HEADER, caller);
      for refused in [send_request(&session, &draft_id, Some(&authorization)), from_session] {
        let (status, _) = answer(service(&tasks).oneshot(refused).await.unwrap()).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
      }
      assert!(platform.calls().is_empty(), "an agent refusal does not reach the platform");
      assert!(!events(&features, &session).iter().any(|event| {
        event["type"] == event_types::DRAFT_SENT && event["draft_id"] == draft_id
      }));
      draft_ids.push(draft_id);
    }

    for draft_id in draft_ids {
      let (status, _) =
        answer(service(&tasks).oneshot(send_request(&session, &draft_id, None)).await.unwrap())
          .await;
      assert_eq!(status, StatusCode::OK);
    }
    assert_eq!(platform.calls().len(), 3);
  }

  /// The operator's own decision: the auto-reply prefix, a copied session and a replacement give no agent a send.
  #[tokio::test]
  async fn only_the_operator_sends_a_decision_whatever_its_body_starts_with() {
    let platform = SyntheticPlatform::scripted(Vec::new());
    let (_home, features, tasks) = test_support::home(Arc::clone(&platform));
    let session = test_support::create_session(&features, "draft-decision").await;
    let decision = || json!({"channel": "C1", "decision": true});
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
          let request = send_request(named, draft_id, Some(authorization));
          let (status, value) = answer(service(&tasks).oneshot(request).await.unwrap()).await;
          assert_eq!(status, StatusCode::FORBIDDEN, "{value}");
        }
      }
    }
    assert!(platform.calls().is_empty(), "no agent send reaches the platform");
    assert!(
      events(&features, &session).iter().all(|event| event["type"] != event_types::DRAFT_SENT)
    );

    let clicked =
      service(&tasks).oneshot(send_request(&copy, &with_text, None)).await.unwrap().status();
    assert_eq!(clicked, StatusCode::OK);
    assert_eq!(platform.calls().len(), 1);
  }

  #[tokio::test]
  async fn a_decision_cannot_rest_on_the_operators_words_in_chat() {
    let (_home, features, tasks) = test_support::home(SyntheticPlatform::scripted(Vec::new()));
    let session = test_support::create_session(&features, "draft-decision-asked").await;
    let payload = json!({
      "session_id": session, "platform": "synthetic",
      "target": {"channel": "C1", "decision": true},
      "body": format!("{AI_AUTO_REPLY_PREFIX} looks right"), "asked_by": 0,
    });
    let request = HttpRequest::post(REGISTER_PATH)
      .header(header::CONTENT_TYPE, "application/json")
      .body(Body::from(payload.to_string()))
      .unwrap();
    let (status, value) = answer(service(&tasks).oneshot(request).await.unwrap()).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(value["detail"].as_str().unwrap().contains("only the operator's click"), "{value}");
    assert!(
      events(&features, &session)
        .iter()
        .all(|event| event["type"] != event_types::DRAFT_REGISTERED)
    );
  }

  #[tokio::test]
  async fn a_sent_draft_and_a_replaced_draft_each_get_409() {
    let platform = SyntheticPlatform::scripted(vec![Reply::sent()]);
    let (_home, features, tasks) = test_support::home(Arc::clone(&platform));
    let session = test_support::create_session(&features, "draft-conflicts").await;
    let sent_id = registered_draft(&tasks, &session, "the body").await;
    let (status, _) =
      answer(service(&tasks).oneshot(send_request(&session, &sent_id, None)).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);

    let (status, value) =
      answer(service(&tasks).oneshot(send_request(&session, &sent_id, None)).await.unwrap()).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(value["detail"], format!("draft {sent_id} was already sent"));
    assert_eq!(platform.calls().len(), 1);

    let replaced_id = registered_draft(&tasks, &session, "the replacement").await;
    let request = register_request(
      &session,
      json!({"channel": "C1"}),
      "a newer replacement",
      Some(&replaced_id),
    );
    let (status, _) = answer(service(&tasks).oneshot(request).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(events(&features, &session).iter().any(|event| event["replaces"] == replaced_id));

    let (status, value) =
      answer(service(&tasks).oneshot(send_request(&session, &replaced_id, None)).await.unwrap())
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(value["detail"], format!("draft {replaced_id} was replaced by a later draft"));
    assert_eq!(platform.calls().len(), 1);
  }

  #[tokio::test(start_paused = true)]
  async fn two_concurrent_sends_make_one_platform_request_and_one_409() {
    let platform = SyntheticPlatform::scripted(vec![Reply::delayed(150)]);
    let (_home, features, tasks) = test_support::home(Arc::clone(&platform));
    let session = test_support::create_session(&features, "draft-concurrent").await;
    let draft_id = registered_draft(&tasks, &session, "the body").await;

    let first = {
      let tasks = Arc::clone(&tasks);
      let session = session.clone();
      let draft_id = draft_id.clone();
      tokio::spawn(async move {
        answer(service(&tasks).oneshot(send_request(&session, &draft_id, None)).await.unwrap())
          .await
      })
    };
    let second = {
      let tasks = Arc::clone(&tasks);
      let session = session.clone();
      let draft_id = draft_id.clone();
      tokio::spawn(async move {
        answer(service(&tasks).oneshot(send_request(&session, &draft_id, None)).await.unwrap())
          .await
      })
    };
    let statuses: Vec<StatusCode> = vec![first.await.unwrap().0, second.await.unwrap().0];

    assert_eq!(
      statuses.iter().filter(|status| **status == StatusCode::OK).count(),
      1,
      "{statuses:?}"
    );
    assert_eq!(
      statuses.iter().filter(|status| **status == StatusCode::CONFLICT).count(),
      1,
      "{statuses:?}"
    );
    assert_eq!(platform.calls().len(), 1);
  }

  #[tokio::test]
  async fn a_platform_error_records_rejected_and_is_not_retried() {
    let platform = SyntheticPlatform::scripted(vec![Reply::rejected("missing_scope")]);
    let (_home, features, tasks) = test_support::home(Arc::clone(&platform));
    let session = test_support::create_session(&features, "draft-rejected").await;
    let draft_id = registered_draft(&tasks, &session, "the body").await;

    let (status, value) =
      answer(service(&tasks).oneshot(send_request(&session, &draft_id, None)).await.unwrap()).await;

    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(value, json!({"detail": "missing_scope", "outcome": "rejected"}));
    assert_eq!(platform.calls().len(), 1, "one request, no retry");
    let failed = events(&features, &session)
      .into_iter()
      .find(|event| event["type"] == event_types::DRAFT_FAILED)
      .expect("the failure is recorded");
    assert_eq!(failed["draft_id"], draft_id);
    assert_eq!(failed["error"], "missing_scope");
    assert_eq!(failed["outcome"], "rejected");
    assert!(
      events(&features, &session).iter().all(|event| event["type"] != event_types::DRAFT_SENT)
    );
  }

  #[tokio::test]
  async fn an_auto_send_failure_leaves_the_draft_sendable_by_the_operator() {
    let platform =
      SyntheticPlatform::scripted(vec![Reply::rejected("missing_scope"), Reply::sent()]);
    let (_home, features, tasks) = test_support::home(Arc::clone(&platform));
    let session = test_support::create_session(&features, "draft-auto-send-failed").await;
    let authorization = agent_authorization(&features, &session, "run-agent").await;
    let body = format!("{AI_AUTO_REPLY_PREFIX} Hello");
    let draft_id = registered_draft(&tasks, &session, &body).await;

    let (status, value) = answer(
      service(&tasks)
        .oneshot(send_request(&session, &draft_id, Some(&authorization)))
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(value["detail"], "missing_scope");
    assert_eq!(platform.calls().len(), 1);
    assert!(events(&features, &session).iter().any(|event| {
      event["type"] == event_types::DRAFT_FAILED && event["draft_id"] == draft_id
    }));

    let (status, _) =
      answer(service(&tasks).oneshot(send_request(&session, &draft_id, None)).await.unwrap()).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(platform.calls().len(), 2);
    assert!(
      events(&features, &session)
        .iter()
        .any(|event| { event["type"] == event_types::DRAFT_SENT && event["draft_id"] == draft_id })
    );
  }

  #[tokio::test]
  async fn a_timeout_records_unknown_and_is_not_retried() {
    let platform = SyntheticPlatform::scripted(vec![Reply::unknown("request timed out")]);
    let (_home, features, tasks) = test_support::home(Arc::clone(&platform));
    let session = test_support::create_session(&features, "draft-unknown").await;
    let draft_id = registered_draft(&tasks, &session, "the body").await;

    let (status, value) =
      answer(service(&tasks).oneshot(send_request(&session, &draft_id, None)).await.unwrap()).await;

    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(value["outcome"], "unknown");
    assert_eq!(platform.calls().len(), 1, "one request, no retry");
    let failed = events(&features, &session)
      .into_iter()
      .find(|event| event["type"] == event_types::DRAFT_FAILED)
      .expect("the failure is recorded");
    assert_eq!(failed["outcome"], "unknown");
  }

  #[tokio::test]
  async fn an_unknown_draft_and_an_unknown_session_are_404() {
    let platform = SyntheticPlatform::scripted(Vec::new());
    let (_home, features, tasks) = test_support::home(platform);
    let session = test_support::create_session(&features, "draft-404").await;

    let (status, _) =
      answer(service(&tasks).oneshot(send_request(&session, "no-such", None)).await.unwrap()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) =
      answer(service(&tasks).oneshot(send_request("no-such", "no-such", None)).await.unwrap())
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
  }
}

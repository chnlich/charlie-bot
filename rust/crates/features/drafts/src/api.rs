//! The two draft routes: the internal one the CLI registers through and the route that sends a registered draft.
//!
//! Registration validates the platform target and appends `draft_registered`. A send derives sendability from the log
//! under the draft's lock. Operators may send any registered draft; agent runs may send only bodies starting with the
//! shared auto-reply prefix. It appends `draft_sent` or `draft_failed`; only an operator send wakes the session.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{FromRef, Path, State};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use charliebot_cli_common::draft::{AI_AUTO_REPLY_PREFIX, REGISTER_PATH, SEND_PATH};
use charliebot_compat::extract::{self, ValidatedJson};
use charliebot_compat::responses;
use charliebot_compat::routing::post_only;
use charliebot_compat::session_links::session_page_path;
use charliebot_core::event_types;
use charliebot_core::text_repr::sha256_hex;
use charliebot_services::FeatureContext;
use charliebot_services::caller::{self};
use charliebot_services::caller_identity::CallerIdentity;
use charliebot_services::draft::{DraftContext, DraftPlatform, DraftSendFailure, DraftSent};
use charliebot_store::control_events::{ACTOR_AGENT, ACTOR_FIELD, ACTOR_SYSTEM, ACTOR_USER};
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::{SESSION_NOT_FOUND_DETAIL, StoreError};
use charliebot_tasks::cold_read_advice;
use charliebot_tasks::detached_run;
use charliebot_tasks::dispatch::Dispatcher;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::lock;
use crate::log::{self, Sendability};
use charliebot_core::reply_to::{self, ReplyTo};

/// The paths the draft router mounts. The registry answers the trailing-slash redirect's claim from them.
pub const ROUTE_PATTERNS: &[&str] = &[REGISTER_PATH, SEND_PATH];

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
  let session_id = model.session_id;
  let platform_name = model.platform;
  let text = model.body;
  let findings = match features.unglossed_findings(&[text.as_str()]) {
    Ok(findings) => findings,
    Err(error) => return internal(error.to_string()),
  };
  if let Some(reason) = cold_read_advice::refusal_of(&findings) {
    return responses::http_exception_with_detail(StatusCode::UNPROCESSABLE_ENTITY, &reason);
  }
  let replaces = model.replaces.filter(|value| !value.is_empty());
  let reply_to = match reply_to::event_value(model.reply_to) {
    Ok(value) => value,
    Err(detail) => {
      return responses::http_exception_with_detail(StatusCode::UNPROCESSABLE_ENTITY, &detail);
    }
  };
  let requested_target = Value::Object(model.target);
  match features.store.get_session(&session_id).await {
    Ok(Some(_)) => {}
    Ok(None) => {
      return responses::http_exception_with_detail(
        StatusCode::NOT_FOUND,
        SESSION_NOT_FOUND_DETAIL,
      );
    }
    Err(error) => return internal(error.to_string()),
  }
  let platform = match platform(&features, &platform_name) {
    Ok(platform) => platform,
    Err(response) => return *response,
  };
  let target = match platform.validate_target(&requested_target) {
    Ok(target) => target,
    Err(detail) => {
      return responses::http_exception_with_detail(StatusCode::UNPROCESSABLE_ENTITY, &detail);
    }
  };
  if text.trim().is_empty() {
    return responses::http_exception_with_detail(
      StatusCode::UNPROCESSABLE_ENTITY,
      "draft body is empty",
    );
  }
  let target_label = platform.target_label(&target);
  let sha256 = sha256_hex(&text);
  let created_at = UtcDateTime::now().to_isoformat_text();
  let draft_id = uuid::Uuid::new_v4().to_string();
  let event = json!({
    "type": event_types::DRAFT_REGISTERED,
    "id": draft_id.clone(),
    ACTOR_FIELD: actor(&caller),
    log::DRAFT_ID: draft_id,
    log::PLATFORM: platform_name,
    log::TARGET: target,
    log::TARGET_LABEL: target_label,
    log::BODY: text,
    log::REPLACES: replaces,
    log::REPLY_TO: reply_to,
    log::SHA256: sha256,
    log::CREATED_AT: created_at,
  });
  if let Err(error) = features.store.persist_and_broadcast(&session_id, event).await {
    return internal(error.to_string());
  }
  responses::json(
    StatusCode::OK,
    &json!({(log::DRAFT_ID): draft_id, "card": format!("{}#draft-{draft_id}", session_page_path(&session_id))}),
  )
}

async fn send(
  State(features): State<Arc<FeatureContext>>,
  State(dispatch): State<Arc<Dispatcher>>,
  Path((session_id, draft_id)): Path<(String, String)>,
  request: Request<Body>,
) -> Response {
  let (parts, _stream) = request.into_parts();
  match features.store.get_session(&session_id).await {
    Ok(Some(_)) => {}
    Ok(None) => {
      return responses::http_exception_with_detail(
        StatusCode::NOT_FOUND,
        SESSION_NOT_FOUND_DETAIL,
      );
    }
    Err(error) => return internal(error.to_string()),
  }
  let caller = match caller::resolve_caller(&parts.headers, &features) {
    Ok(caller) => caller,
    Err(response) => return response,
  };
  let _guard = lock::acquire(&session_id, &draft_id).await;
  let events = match features.store.load_all_facts_view_sync(&session_id) {
    Ok(events) => events,
    Err(error) => return internal(error.to_string()),
  };
  let draft = match log::sendability(events.iter(), &draft_id) {
    Sendability::Sendable(draft) => draft,
    Sendability::Missing => {
      return responses::http_exception_with_detail(
        StatusCode::NOT_FOUND,
        &format!("draft {draft_id} is not registered in session {session_id}"),
      );
    }
    Sendability::AlreadySent => {
      return responses::http_exception_with_detail(
        StatusCode::CONFLICT,
        &format!("draft {draft_id} was already sent"),
      );
    }
    Sendability::Replaced => {
      return responses::http_exception_with_detail(
        StatusCode::CONFLICT,
        &format!("draft {draft_id} was replaced by a later draft"),
      );
    }
  };
  if !caller.is_operator() && !draft.body.starts_with(AI_AUTO_REPLY_PREFIX) {
    return responses::http_exception_with_detail(
      StatusCode::FORBIDDEN,
      &format!("an agent may send only a draft whose body starts with {AI_AUTO_REPLY_PREFIX}"),
    );
  }
  let platform = match platform(&features, &draft.platform) {
    Ok(platform) => platform,
    Err(response) => return *response,
  };
  match platform.send(&draft.target, &draft.body).await {
    Ok(sent) => {
      let answer = json!({(log::SENDER): sent.sender, (log::URL): sent.url});
      // The sent event and its wake run to their end, and the draft lock stays held until they do: a caller that
      // leaves must not free the draft for a second send before its sent event is stored.
      let record = {
        let features = Arc::clone(&features);
        let dispatch = Arc::clone(&dispatch);
        let session_id = session_id.clone();
        let draft = draft.clone();
        let caller = caller.clone();
        let held = _guard;
        async move {
          let _held = held;
          Ok::<_, StoreError>(
            record_sent(&features, &dispatch, &session_id, &draft, &sent, &caller).await,
          )
        }
      };
      match detached_run::run_to_end(record).await {
        Ok(Ok(())) => responses::json(StatusCode::OK, &answer),
        Ok(Err(response)) => *response,
        Err(error) => internal(error.to_string()),
      }
    }
    Err(failure) => {
      if let Err(error) = record_failed(&features, &session_id, &draft_id, &failure).await {
        return internal(error.to_string());
      }
      responses::json(
        StatusCode::BAD_GATEWAY,
        &json!({"detail": failure.detail, (log::OUTCOME): failure.outcome.as_str()}),
      )
    }
  }
}

/// Appends the `draft_sent` event and wakes the session after an operator send. An agent command prints its own
/// readback, so its send does not start another turn.
async fn record_sent(
  features: &FeatureContext,
  dispatch: &Dispatcher,
  session_id: &str,
  draft: &log::RegisteredDraft,
  sent: &DraftSent,
  caller: &CallerIdentity,
) -> Result<(), Box<Response>> {
  let event = json!({
    "type": event_types::DRAFT_SENT,
    "content": format!("Draft {} sent by {}: {}", draft.draft_id, sent.sender, sent.url),
    ACTOR_FIELD: ACTOR_SYSTEM,
    log::DRAFT_ID: draft.draft_id,
    log::SHA256: draft.sha256,
    log::SENDER: sent.sender,
    log::URL: sent.url,
    log::SENT_AT: UtcDateTime::now().to_isoformat_text(),
  });
  features
    .store
    .persist_and_broadcast(session_id, event)
    .await
    .map_err(|error| Box::new(internal(error.to_string())))?;
  if caller.is_operator()
    && let Err(error) = dispatch.dispatch_pending(session_id).await
  {
    tracing::error!(session_id, draft_id = %draft.draft_id, %error, "draft_sent_wake_failed");
  }
  Ok(())
}

async fn record_failed(
  features: &FeatureContext,
  session_id: &str,
  draft_id: &str,
  failure: &DraftSendFailure,
) -> charliebot_store::StoreResult<()> {
  let event = json!({
    "type": event_types::DRAFT_FAILED,
    ACTOR_FIELD: ACTOR_SYSTEM,
    log::DRAFT_ID: draft_id,
    log::ERROR: failure.detail,
    log::OUTCOME: failure.outcome.as_str(),
  });
  features.store.persist_and_broadcast(session_id, event).await?;
  Ok(())
}

fn platform(
  features: &FeatureContext,
  name: &str,
) -> Result<Arc<dyn DraftPlatform>, Box<Response>> {
  let Some(factory) = features.hooks.draft_platform_factory(name) else {
    return Err(Box::new(responses::http_exception_with_detail(
      StatusCode::UNPROCESSABLE_ENTITY,
      &format!("no draft platform is registered as {name}"),
    )));
  };
  let context = DraftContext::new(Arc::clone(&features.config), Arc::clone(&features.credentials));
  factory(&context)
    .map_err(|error| Box::new(internal(format!("building the {name} draft platform: {error:#}"))))
}

fn actor(caller: &CallerIdentity) -> &'static str {
  if caller.is_operator() { ACTOR_USER } else { ACTOR_AGENT }
}

fn internal(detail: String) -> Response {
  responses::internal_error("RuntimeError", detail)
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use axum::body::{Body, to_bytes};
  use axum::http::{Request as HttpRequest, StatusCode, header};
  use charliebot_core::run_token::{self, RunTokenClaims};
  use charliebot_services::route_claims::RouteClaims;
  use charliebot_store::run_records::{RunKind, RunRecord};
  use tower::ServiceExt;

  use super::*;
  use crate::test_support::{self, ACCESS_KEY, Reply, SyntheticPlatform};
  use charliebot_tasks::task_runtime::TaskRuntime;

  fn service(tasks: &TaskRuntime) -> axum::Router {
    routes(&tasks.features, &tasks.dispatch)
  }

  fn register_request(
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

  fn send_request(
    session_id: &str,
    draft_id: &str,
    authorization: Option<&str>,
  ) -> HttpRequest<Body> {
    let mut builder = HttpRequest::builder()
      .method("POST")
      .uri(format!("/api/sessions/{session_id}/drafts/{draft_id}/send"));
    if let Some(authorization) = authorization {
      builder = builder.header(header::AUTHORIZATION, authorization);
    }
    builder.body(Body::empty()).unwrap()
  }

  async fn answer(response: Response) -> (StatusCode, Value) {
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
  }

  fn events(features: &FeatureContext, session_id: &str) -> Vec<Value> {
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
    assert!(!claims.claims("/api/sessions/s/drafts/d"));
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

  fn register_request_with_reply_to(session_id: &str, reply_to: Value) -> HttpRequest<Body> {
    let payload = json!({
      "session_id": session_id,
      "platform": "synthetic",
      "target": {"channel": "C1"},
      "body": "[AI auto reply] Here is the answer.",
      "replaces": null,
      "reply_to": reply_to,
    });
    HttpRequest::builder()
      .method("POST")
      .uri(REGISTER_PATH)
      .header(header::CONTENT_TYPE, "application/json")
      .body(Body::from(payload.to_string()))
      .unwrap()
  }

  #[tokio::test]
  async fn a_draft_with_reply_to_stores_the_asking_message_on_its_event() {
    let (_home, features, tasks) = test_support::home(SyntheticPlatform::scripted(Vec::new()));
    let session = test_support::create_session(&features, "draft-reply-to").await;
    let reply_to = json!({
      "channel": "C1", "ts": "1700000000.000100", "asker": "Colleague A", "text": "Can we have 8 GPUs?",
      "place": "dm", "kind": "answer", "sources": ["https://example.test/gpu-plan"],
    });

    let (status, _) = answer(
      service(&tasks)
        .oneshot(register_request_with_reply_to(&session, reply_to.clone()))
        .await
        .unwrap(),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    let stored = events(&features, &session);
    let registered =
      stored.iter().find(|event| event["type"] == event_types::DRAFT_REGISTERED).unwrap();
    assert_eq!(registered["reply_to"], reply_to);
  }

  #[tokio::test]
  async fn a_reply_to_with_a_non_http_source_registers_nothing() {
    let (_home, features, tasks) = test_support::home(SyntheticPlatform::scripted(Vec::new()));
    let session = test_support::create_session(&features, "draft-reply-to-bad").await;
    let reply_to = json!({
      "channel": "C1", "ts": "1700000000.000100", "asker": "Colleague A", "text": "hi",
      "place": "dm", "kind": "answer", "sources": ["javascript:alert(1)"],
    });

    let (status, value) = answer(
      service(&tasks).oneshot(register_request_with_reply_to(&session, reply_to)).await.unwrap(),
    )
    .await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(value["detail"].as_str().unwrap().contains("not an http link"), "{value}");
    assert!(
      events(&features, &session)
        .iter()
        .all(|event| event["type"] != event_types::DRAFT_REGISTERED)
    );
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

  async fn registered_draft(tasks: &TaskRuntime, session: &str, body: &str) -> String {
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

  async fn agent_authorization(features: &Arc<FeatureContext>, session: &str, run: &str) -> String {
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
  async fn an_agent_cannot_send_other_prefixes_and_the_operator_can_still_send_them() {
    let platform = SyntheticPlatform::scripted(vec![Reply::sent(), Reply::sent(), Reply::sent()]);
    let (_home, features, tasks) = test_support::home(Arc::clone(&platform));
    let session = test_support::create_session(&features, "draft-agent-prefix-required").await;
    let authorization = agent_authorization(&features, &session, "run-agent").await;
    let bodies = ["the body", "[AI reply, reviewed by Name] Hello", "Before [AI auto reply] Hello"];
    let mut draft_ids = Vec::new();

    for body in bodies {
      let draft_id = registered_draft(&tasks, &session, body).await;
      let (status, value) = answer(
        service(&tasks)
          .oneshot(send_request(&session, &draft_id, Some(&authorization)))
          .await
          .unwrap(),
      )
      .await;

      assert_eq!(status, StatusCode::FORBIDDEN);
      assert_eq!(
        value["detail"],
        format!("an agent may send only a draft whose body starts with {AI_AUTO_REPLY_PREFIX}")
      );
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

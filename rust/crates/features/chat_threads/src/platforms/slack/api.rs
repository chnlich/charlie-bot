//! The internal routes behind `charliebot slack reply` and `charliebot slack ack`.

use std::sync::Arc;

use crate::thread_entry::{self, ThreadAdapter, ThreadDetail, ThreadReplyError};
use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::Request;
use axum::response::Response;
use charliebot_cli_common::fields::{SESSION_ID, TEXT};
use charliebot_compat::request_body::{self, BodyModel, Field, FieldType, text_field};
use charliebot_compat::responses;
use charliebot_compat::routing::post_only;
use charliebot_registry::FeatureContext;
use charliebot_registry::caller;
use http::StatusCode;
use serde_json::{Value, json};

/// The internal reply path. The `cli` verb builds its request from this name, so a rename here cannot leave the verb
/// posting to a path the router no longer serves.
pub(crate) const REPLY_PATH: &str = "/api/internal/slack/reply";

/// The Slack routes mounted under `/api/internal`.
pub(crate) fn routes(features: &Arc<FeatureContext>) -> Router {
  Router::new().route(REPLY_PATH, post_only(reply)).with_state(Arc::clone(features))
}

/// Whether the path is the Slack internal reply route.
pub(crate) fn matches(path: &str) -> bool {
  path == REPLY_PATH
}

/// The field of the reply body that names the message a reply to a whole channel answers (`--thread`).
pub(crate) const THREAD: &str = "thread";

/// The reply body: the shared reply fields and the optional `thread` a reply to a whole channel names (`--thread`).
const SLACK_REPLY_FIELDS: &[Field] = &[
  Field::required(SESSION_ID, FieldType::String),
  Field::required(TEXT, FieldType::String),
  Field::optional(THREAD, FieldType::NullableString),
];
const SLACK_REPLY_BODY: BodyModel = BodyModel::required(SLACK_REPLY_FIELDS).forbid_extra();

async fn reply(State(features): State<Arc<FeatureContext>>, request: Request<Body>) -> Response {
  let (parts, stream) = request.into_parts();
  let body = match request_body::read(&parts.headers, stream).await {
    Ok(body) => body,
    Err(response) => return *response,
  };
  let _config = match features.config.get() {
    Ok(config) => config,
    Err(error) => return responses::internal_error(responses::CONFIG_ERROR_CLASS, error.to_string()),
  };
  let model = match body.validate(&SLACK_REPLY_BODY) {
    Ok(model) => model,
    Err(response) => return *response,
  };
  let Some(Value::Object(fields)) = model else {
    unreachable!("a required Slack reply body validates to its declared fields")
  };
  let session_id = text_field(&fields, SESSION_ID);
  let text = text_field(&fields, TEXT);
  let thread = fields.get(THREAD).and_then(Value::as_str).map(str::to_string);
  let identity = match caller::resolve_caller(&parts.headers, &features) {
    Ok(identity) => identity,
    Err(response) => return response,
  };
  let (request_id, run_started_at) = match identity.reply_context(&features.store, "slack reply", &session_id, &text) {
    Ok(context) => context,
    Err(response) => return response,
  };
  let adapter: Arc<dyn ThreadAdapter> =
    Arc::new(crate::platforms::slack::thread_adapter::SlackThreadAdapter::lazy(Arc::clone(&features)));
  let result = thread_entry::post_reply_to_thread(
    &adapter,
    &features,
    &session_id,
    &text,
    thread.as_deref(),
    request_id.as_deref(),
    run_started_at.as_deref(),
  )
  .await;
  answer(result)
}

#[cfg(test)]
async fn execute_reply(
  features: &Arc<FeatureContext>,
  adapter: &Arc<dyn ThreadAdapter>,
  session_id: &str,
  text: &str,
) -> Result<Value, ThreadReplyError> {
  thread_entry::post_reply_to_thread(adapter, features, session_id, text, None, None, None).await
}

fn answer(result: Result<Value, ThreadReplyError>) -> Response {
  match result {
    Ok(body) => responses::json(StatusCode::OK, &body),
    Err(error) => {
      let detail = match error.detail {
        ThreadDetail::Text(text) => Value::String(text),
        ThreadDetail::Structured(value) => value,
      };
      responses::json(error.status, &json!({"detail": detail}))
    }
  }
}

#[cfg(test)]
mod tests {
  use axum::body::to_bytes;
  use axum::http::{Method, Request as HttpRequest};
  use tower::ServiceExt;

  use super::*;
  use crate::platforms::slack::test_support::{FakeApi, Home};
  use crate::platforms::slack::thread_adapter::SlackThreadAdapter;

  #[test]
  fn registers_the_internal_slack_reply_path() {
    assert!(matches("/api/internal/slack/reply"));
    assert!(!matches("/api/internal/slack"));
    assert!(!matches("/api/internal/slack/ack"));
  }

  #[tokio::test]
  async fn the_reply_route_forbids_extra_keys_and_validates_field_types() {
    let home = Home::new();
    for (body, field) in [
      (json!({"session_id": "s", "text": "x", "extra": 1}), "extra"),
      (json!({"session_id": 5, "text": "x"}), "session_id"),
      (json!({"session_id": "s", "text": "x", "thread": 7}), "thread"),
    ] {
      let request = HttpRequest::builder()
        .method(Method::POST)
        .uri("/api/internal/slack/reply")
        .header(http::header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
      let response = routes(&home.features).oneshot(request).await.unwrap();
      assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY, "{body}");
      let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
      let body: Value = serde_json::from_slice(&bytes).unwrap();
      assert_eq!(body["detail"][0]["loc"], json!(["body", field]), "{body}");
    }
  }

  #[tokio::test]
  async fn a_stale_thread_refuses_until_the_session_takes_its_messages_and_then_until_a_round_claims_them() {
    let home = Home::new();
    let session = home.thread_session("synthetic-slack-session", "1700000000.000100").await;
    home.listen_thread(&session.id, "1700000000.000100", Some("1700000000.000050")).await;
    let api = FakeApi::start(&[]).await;
    let thread = [
      json!({"user": "U_ALLOWED", "ts": "1700000000.000110", "text": "first follow up"}),
      json!({"user": "U_ALLOWED", "bot_id": "B_TEST", "ts": "1700000000.000115", "text": "bot noise"}),
      json!({"user": "U_OTHER", "ts": "1700000000.000120", "text": "lurker"}),
      json!({"user": "U_ALLOWED", "ts": "1700000000.000130", "text": "second follow up"}),
    ];
    api.set_thread_messages(
      thread
        .iter()
        .cloned()
        .chain([json!({"user": "U_ALLOWED", "ts": "1700000000.000050", "text": "summon"})])
        .collect(),
    );
    let features = &home.features;
    let adapter: Arc<dyn ThreadAdapter> =
      Arc::new(SlackThreadAdapter::with_client(Arc::clone(features), Arc::clone(&api.client)));

    let stale = execute_reply(features, &adapter, &session.id, "the answer").await.unwrap_err();
    assert_eq!(stale.status, StatusCode::PRECONDITION_FAILED);
    let ThreadDetail::Structured(detail) = stale.detail else { panic!("stale thread has a structured refusal") };
    assert_eq!(detail["error"], "stale_thread");
    assert_eq!(
      detail["new_messages"],
      json!([
        {"ts": "1700000000.000110", "user": "U_ALLOWED", "text_preview": "first follow up"},
        {"ts": "1700000000.000130", "user": "U_ALLOWED", "text_preview": "second follow up"}
      ])
    );
    assert!(api.posts().is_empty());

    // The live messages land in the session, the roster's two and no others; the reply then waits for a round to claim
    // them.
    for message in &thread {
      let mut event = message.clone();
      event["channel"] = json!("C_TEST");
      event["thread_ts"] = json!("1700000000.000100");
      crate::platforms::slack::listener_intake::handle_message(
        &event,
        Some("T_TEST"),
        features,
        Arc::clone(&api.client),
      )
      .await
      .unwrap();
    }
    let waiting = execute_reply(features, &adapter, &session.id, "the answer").await.unwrap_err();
    assert_eq!(waiting.status, StatusCode::PRECONDITION_FAILED);
    let ThreadDetail::Structured(detail) = waiting.detail else { panic!("waiting input has a structured refusal") };
    assert_eq!(
      detail["new_messages"],
      json!([
        {"ts": "1700000000.000110", "user": "U_ALLOWED", "text_preview": "first follow up"},
        {"ts": "1700000000.000130", "user": "U_ALLOWED", "text_preview": "second follow up"}
      ])
    );
    assert!(api.posts().is_empty());
  }
}

//! The internal web routes behind `charliebot web reply`, `charliebot web dialog` and
//! `charliebot web status`.
//!
//! The body or the query is validated before the handler runs, so a malformed request answers 422 whatever the
//! session is. A refusal of the handler answers its status with `{"detail": ...}`.

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::Request;
use axum::response::Response;
use charliebot_compat::choices;
use charliebot_compat::extract::{
  self, EXTRA_FORBIDDEN, FIELD_REQUIRED, QueryParam, ValidatedJson,
};
use charliebot_compat::responses;
use charliebot_services::FeatureContext;
use charliebot_services::caller;
use charliebot_store::StoreError;
use charliebot_tasks::cold_read;
use charliebot_tasks::page_read;
use http::StatusCode;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::cold_read_record::{self, CheckRecord};
use crate::draft_rounds;
use crate::now_rounds;
use crate::opening_rounds;
use crate::plan_close_rounds;
use crate::remaining_reminder;
use crate::reply::{self, WebReplyError};
use crate::reply_bound;
use crate::reply_post;
use crate::status;
use crate::task_conditions_rounds;

/// `POST /api/internal/web/reply`: records the body's text as the session's web reply.
pub async fn post_reply(
  State(features): State<Arc<FeatureContext>>,
  request: Request<Body>,
) -> Response {
  let (parts, stream) = request.into_parts();
  let json = match extract::read_json(&parts.headers, stream).await {
    Ok(json) => json,
    Err(response) => return *response,
  };
  let ValidatedJson(model) = match ValidatedJson::<ReplyBody>::from_json(json) {
    Ok(model) => model,
    Err(response) => return *response,
  };
  let identity = match caller::resolve_caller(&parts.headers, &features) {
    Ok(identity) => identity,
    Err(response) => return response,
  };
  let claims = identity.claims();
  let request_id = claims.map(|claims| {
    charliebot_store::control_events::derived_agent_send_request_id(
      &claims.run_id,
      "web reply",
      &model.session_id,
      &model.text,
    )
  });
  let run_id = claims.map(|claims| claims.run_id.as_str());
  answer(
    reply_post::post_web_reply_request(
      &features,
      &model.session_id,
      &model.text,
      model.keep_language.as_deref(),
      request_id.as_deref(),
      run_id,
      model.digest,
    )
    .await,
  )
}

/// `GET /api/internal/web/dialog?session_id=`: the session's For-you layer, in log order.
pub async fn get_dialog(
  State(features): State<Arc<FeatureContext>>,
  Query(query): Query<HashMap<String, String>>,
) -> Response {
  let session_id = match session_id_param(&query) {
    Ok(session_id) => session_id,
    Err(response) => return *response,
  };
  answer(dialog(&features, &session_id).await)
}

/// `POST /api/internal/web/status`: stores the items the body's JSON text names and answers the stored status.
pub async fn post_status(
  State(features): State<Arc<FeatureContext>>,
  request: Request<Body>,
) -> Response {
  let (parts, stream) = request.into_parts();
  let json = match extract::read_json(&parts.headers, stream).await {
    Ok(json) => json,
    Err(response) => return *response,
  };
  let ValidatedJson(model) = match ValidatedJson::<SessionTextBody>::from_json(json) {
    Ok(model) => model,
    Err(response) => return *response,
  };
  answer(status::set_status(&features, &model.session_id, &model.text).await)
}

/// `POST /api/internal/web/status/confirm`: confirms the calling session's stored status needs no change and answers
/// it.
pub async fn post_status_confirm(
  State(features): State<Arc<FeatureContext>>,
  request: Request<Body>,
) -> Response {
  let (parts, stream) = request.into_parts();
  let json = match extract::read_json(&parts.headers, stream).await {
    Ok(json) => json,
    Err(response) => return *response,
  };
  let ValidatedJson(model) = match ValidatedJson::<SessionIdBody>::from_json(json) {
    Ok(model) => model,
    Err(response) => return *response,
  };
  answer(status::confirm_status(&features, &model.session_id).await)
}

/// `POST /api/internal/web/status/unread`: returns the waiting items that have no matching cold-read event.
pub async fn post_status_unread(
  State(features): State<Arc<FeatureContext>>,
  request: Request<Body>,
) -> Response {
  let (parts, stream) = request.into_parts();
  let json = match extract::read_json(&parts.headers, stream).await {
    Ok(json) => json,
    Err(response) => return *response,
  };
  let ValidatedJson(model) = match ValidatedJson::<SessionTextBody>::from_json(json) {
    Ok(model) => model,
    Err(response) => return *response,
  };
  answer(status::unread_waiting(&features, &model.session_id, &model.text).await)
}

/// `POST /api/internal/web/draft/unread`: returns whether a draft card whose body is the text still needs a cold read.
pub async fn post_draft_unread(
  State(features): State<Arc<FeatureContext>>,
  request: Request<Body>,
) -> Response {
  let (parts, stream) = request.into_parts();
  let json = match extract::read_json(&parts.headers, stream).await {
    Ok(json) => json,
    Err(response) => return *response,
  };
  let ValidatedJson(model) = match ValidatedJson::<SessionTextBody>::from_json(json) {
    Ok(model) => model,
    Err(response) => return *response,
  };
  answer(draft_rounds::unread(&features, &model.session_id, &model.text).await)
}

/// The body of `POST /api/internal/task-conditions/round`: the calling session's id and the spec file's absolute path.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskConditionsRoundBody {
  session_id: String,
  target: String,
}

/// `POST /api/internal/task-conditions/round`: whether the spec file's submission is read, or posts with its findings.
pub async fn post_task_conditions_round(
  State(features): State<Arc<FeatureContext>>,
  request: Request<Body>,
) -> Response {
  let (parts, stream) = request.into_parts();
  let json = match extract::read_json(&parts.headers, stream).await {
    Ok(json) => json,
    Err(response) => return *response,
  };
  let ValidatedJson(model) = match ValidatedJson::<TaskConditionsRoundBody>::from_json(json) {
    Ok(model) => model,
    Err(response) => return *response,
  };
  let identity = match caller::resolve_caller(&parts.headers, &features) {
    Ok(identity) => identity,
    Err(response) => return response,
  };
  let run_id = identity.claims().map(|claims| claims.run_id.as_str());
  answer(task_conditions_rounds::round(&features, &model.session_id, &model.target, run_id).await)
}

/// Return wording findings while the reply can still be held.
pub async fn post_reply_unread(
  State(features): State<Arc<FeatureContext>>,
  request: Request<Body>,
) -> Response {
  let (parts, stream) = request.into_parts();
  let json = match extract::read_json(&parts.headers, stream).await {
    Ok(json) => json,
    Err(response) => return *response,
  };
  let ValidatedJson(model) = match ValidatedJson::<SessionTextBody>::from_json(json) {
    Ok(model) => model,
    Err(response) => return *response,
  };
  let identity = match caller::resolve_caller(&parts.headers, &features) {
    Ok(identity) => identity,
    Err(response) => return response,
  };
  let claims = identity.claims();
  let request_id = claims.map(|claims| {
    charliebot_store::control_events::derived_agent_send_request_id(
      &claims.run_id,
      "web reply",
      &model.session_id,
      &model.text,
    )
  });
  let run_id = claims.map(|claims| claims.run_id.clone());
  let session_id = model.session_id.clone();
  let text = model.text.clone();
  answer(
    reply_bound::run_bounded(async move {
      reply::unread_reply(&features, &session_id, &text, run_id.as_deref(), request_id.as_deref())
        .await
    })
    .await,
  )
}

/// Record a wording hold or a cold read under the check name in the request.
pub async fn post_cold_read_check(
  State(features): State<Arc<FeatureContext>>,
  request: Request<Body>,
) -> Response {
  let (parts, stream) = request.into_parts();
  let json = match extract::read_json(&parts.headers, stream).await {
    Ok(json) => json,
    Err(response) => return *response,
  };
  let model = match ColdReadCheckBody::validate(json) {
    Ok(model) => model,
    Err(response) => return *response,
  };
  let identity = match caller::resolve_caller(&parts.headers, &features) {
    Ok(identity) => identity,
    Err(response) => return response,
  };
  let run_id = identity.claims().map(|claims| claims.run_id.as_str());
  answer(dispatch(&features, model, run_id).await)
}

/// `GET /api/internal/web/status?session_id=`: the session's status and its waiting descendants. With the
/// `remaining_reminder` parameter, the answer also carries the session's Remaining reminder.
pub async fn get_status(
  State(features): State<Arc<FeatureContext>>,
  Query(query): Query<HashMap<String, String>>,
) -> Response {
  let session_id = match session_id_param(&query) {
    Ok(session_id) => session_id,
    Err(response) => return *response,
  };
  if query.contains_key(remaining_reminder::REMINDER_FIELD) {
    return answer(status::read_status_with_reminder(&features, &session_id).await);
  }
  answer(status::read_status(&features, &session_id).await)
}

/// The For-you layer's answer: `{session_id, entries}`, after the session check every web route makes.
async fn dialog(features: &FeatureContext, session_id: &str) -> Result<Value, WebReplyError> {
  reply::require_manager_session(features, session_id).await?;
  // Turn boundaries from the full history keep queued user messages in their rendered reply order.
  let events = reply::load_events(features, session_id).await?;
  let entries = reply::for_you_entries_shared(&features.store, &events)?;
  Ok(json!({"session_id": session_id, "entries": entries}))
}

/// A handler's answer: the body with 200, a refusal with its status and detail, or the unhandled-exception 500.
fn answer(result: Result<Value, WebReplyError>) -> Response {
  match result {
    Ok(body) => responses::json(StatusCode::OK, &body),
    Err(WebReplyError::Refused { status: code, detail }) => {
      responses::json(code, &json!({"detail": detail}))
    }
    Err(WebReplyError::Failed(error)) => {
      let kind = error.downcast_ref::<StoreError>().map_or("RuntimeError", |store| store.kind());
      responses::internal_error(kind, format!("{error:#}"))
    }
  }
}

/// The required `session_id` query parameter.
fn session_id_param(query: &HashMap<String, String>) -> Result<String, Box<Response>> {
  QueryParam::<String>::required(query, "session_id").map(|param| param.0)
}

choices!(RecordedName = cold_read::RECORDED_NAMES);

/// The body of `POST /api/internal/web/reply`: the calling session's id, the reply text, the optional reason for
/// posting the text past the language check, and whether the reach read answered `digest`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplyBody {
  session_id: String,
  text: String,
  keep_language: Option<String>,
  #[serde(default)]
  digest: bool,
}

/// The body of `POST /api/internal/web/status` and `POST /api/internal/web/reply/unread`: the calling session's id and
/// a text.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionTextBody {
  session_id: String,
  text: String,
}

/// The body of `POST /api/internal/web/status/confirm`: the calling session's id.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionIdBody {
  session_id: String,
}

/// The body of `POST /api/internal/web/cold-read-check`. The name picks the check, and the check decides which of the
/// optional fields it carries.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ColdReadCheckBody {
  session_id: String,
  #[serde(deserialize_with = "RecordedName::text")]
  name: String,
  backend: String,
  text: Option<String>,
  #[serde(default, deserialize_with = "extract::non_null")]
  item: Option<Map<String, Value>>,
  #[serde(default, deserialize_with = "extract::non_null")]
  findings: Option<Vec<String>>,
  page: Option<String>,
  answer: Option<String>,
  target: Option<String>,
  report_sha256: Option<String>,
}

impl ColdReadCheckBody {
  /// Validates the body's shape, then refuses the field the named check does not carry and requires the fields it
  /// needs. The first failing field answers 422 at `["body", field]`.
  fn validate(json: Option<Value>) -> Result<Self, Box<Response>> {
    let ValidatedJson(body) = ValidatedJson::<Self>::from_json(json)?;
    let (forbidden, required): (&[&str], &[&str]) = match body.name.as_str() {
      cold_read::REPLY => (&["item", "page", "target"], &["text", "findings"]),
      cold_read::THREAD_REPLY => (&["item", "page"], &["text", "findings", "target"]),
      cold_read::REMAINING | cold_read::NOW => {
        (&["item", "findings", "page", "target"], &["text", "answer"])
      }
      cold_read::DRAFT => (&["item", "page", "target"], &["text", "findings", "answer"]),
      cold_read::OPENING => {
        (&["text", "page", "target", cold_read::REPORT_SHA256_FIELD], &["item", "findings"])
      }
      cold_read::PAGE => (&["text", "item", "findings", "target"], &["page", "answer"]),
      cold_read::TASK_CONDITIONS => (&["item", "page", "text"], &["target", "findings"]),
      cold_read::PLAN_CLOSE => {
        (&["item", "page", "text"], &["target", "findings", cold_read::REPORT_SHA256_FIELD])
      }
      _ => (
        &["text", "findings", "page", "target", cold_read::REPORT_SHA256_FIELD],
        &["item", "answer"],
      ),
    };
    if let Some(field) = forbidden.iter().copied().find(|field| body.carries(field)) {
      let message = EXTRA_FORBIDDEN.to_string();
      return Err(extract::unprocessable(
        "extra_forbidden",
        vec![json!("body"), json!(field)],
        message,
      ));
    }
    if let Some(field) = required.iter().copied().find(|field| !body.carries(field)) {
      let message = FIELD_REQUIRED.to_string();
      return Err(extract::unprocessable("missing", vec![json!("body"), json!(field)], message));
    }
    Ok(body)
  }

  /// Whether the body carries the optional field `field`.
  fn carries(&self, field: &str) -> bool {
    match field {
      "text" => self.text.is_some(),
      "item" => self.item.is_some(),
      "findings" => self.findings.is_some(),
      "page" => self.page.is_some(),
      "target" => self.target.is_some(),
      cold_read::REPORT_SHA256_FIELD => self.report_sha256.is_some(),
      _ => self.answer.is_some(),
    }
  }
}

/// Record the check the body names.
async fn dispatch(
  features: &FeatureContext,
  model: ColdReadCheckBody,
  run_id: Option<&str>,
) -> Result<Value, WebReplyError> {
  match model.name.as_str() {
    cold_read::REPLY => {
      reply::record_reply_check(
        features,
        &model.session_id,
        model.text.as_deref().expect("a validated reply check carries its text"),
        model.findings.as_deref().expect("a validated reply check carries its findings"),
        run_id,
      )
      .await
    }
    cold_read::THREAD_REPLY => {
      let text = model.text.as_deref().expect("a validated thread-reply check carries its text");
      let digest = reply::reply_sha256(text);
      cold_read_record::record(
        features,
        &model.session_id,
        CheckRecord {
          name: cold_read::THREAD_REPLY,
          backend: &model.backend,
          answer: model.answer.as_deref(),
          digest_field: cold_read::REPLY_SHA256_FIELD,
          digest: &digest,
          findings: Some(
            model.findings.as_deref().expect("a validated thread-reply check carries its findings"),
          ),
          passed: None,
          run: None,
          link: None,
          target: model.target.as_deref(),
        },
      )
      .await?;
      Ok(json!({ cold_read::REPLY_SHA256_FIELD: digest }))
    }
    cold_read::TASK_CONDITIONS => {
      task_conditions_rounds::record(
        features,
        &model.session_id,
        model.target.as_deref().expect("a validated task-conditions check carries its target"),
        run_id,
        &model.backend,
        model.answer.as_deref(),
        model.findings.as_deref().expect("a validated task-conditions check carries its findings"),
      )
      .await
    }
    cold_read::PLAN_CLOSE => {
      plan_close_rounds::record(
        features,
        &model.session_id,
        model.target.as_deref().expect("a validated plan-close check carries its target"),
        &model.backend,
        model.answer.as_deref(),
        model.findings.as_deref().expect("a validated plan-close check carries its findings"),
        model
          .report_sha256
          .as_deref()
          .expect("a validated plan-close check carries its report digest"),
      )
      .await
    }
    cold_read::PAGE => {
      page_read::record_check(
        features,
        &model.session_id,
        model.page.as_deref().expect("a validated page check carries its page"),
        &model.backend,
        model.answer.as_deref().expect("a validated page check carries its answer"),
      )
      .await
      .map_err(WebReplyError::Failed)?;
      Ok(json!({}))
    }
    cold_read::REMAINING => {
      status::record_remaining_check(
        features,
        &model.session_id,
        model.text.as_deref().expect("a validated remaining check carries its text"),
        &model.backend,
        model.answer.as_deref().expect("a validated remaining check carries its answer"),
      )
      .await
    }
    cold_read::NOW => {
      now_rounds::record_check(
        features,
        &model.session_id,
        model.text.as_deref().expect("a validated Now check carries its text"),
        &model.backend,
        model.answer.as_deref().expect("a validated Now check carries its answer"),
      )
      .await
    }
    cold_read::DRAFT => {
      draft_rounds::record_check(
        features,
        &model.session_id,
        model.text.as_deref().expect("a validated draft check carries its text"),
        &model.backend,
        model.findings.as_deref().expect("a validated draft check carries its findings"),
        model.answer.as_deref().expect("a validated draft check carries its answer"),
      )
      .await
    }
    cold_read::OPENING => {
      opening_rounds::record_check(
        features,
        &model.session_id,
        &Value::Object(model.item.expect("a validated opening check carries its item")),
        &model.backend,
        model.answer.as_deref(),
        model.findings.as_deref().expect("a validated opening check carries its findings"),
      )
      .await
    }
    name => {
      status::record_item_check(
        features,
        &model.session_id,
        name,
        &Value::Object(model.item.expect("a validated item check carries its item")),
        &model.backend,
        model.answer.as_deref().expect("a validated item check carries its answer"),
      )
      .await
    }
  }
}

#[cfg(test)]
mod tests {
  use std::future::Future;
  use std::pin::Pin;

  use axum::body::{Body, to_bytes};
  use axum::http::Method;
  use axum::http::Request;
  use charliebot_compat::responses::Failure;
  use charliebot_core::run_token::{self, RunTokenClaims};
  use charliebot_services::hooks::ColleagueGate;
  use charliebot_store::metadata::UtcDateTime;
  use charliebot_store::{RunKind, RunRecord};
  use serde_json::Value;
  use tower::ServiceExt;

  use super::*;
  use crate::test_support::Home;

  #[tokio::test]
  async fn an_extra_key_answers_422_extra_forbidden_once_the_declared_fields_validate() {
    let home = Home::new();
    let sid = home.manager("session", None).await;
    let body = json!({"session_id": sid, "text": "x", "extra": 1});

    for path in ["/api/internal/web/reply", "/api/internal/web/status"] {
      let (status, detail) = home.send(Method::POST, path, Some(body.clone())).await;
      assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path}");
      assert_eq!(detail["detail"][0]["type"], "extra_forbidden", "{path}");
      assert_eq!(detail["detail"][0]["loc"], json!(["body", "extra"]), "{path}");
    }
  }

  #[tokio::test]
  async fn the_removed_answers_field_is_forbidden() {
    let home = Home::new();
    let sid = home.manager("session", None).await;
    let body = json!({"session_id": sid, "text": "x", "answers": ["u1"]});

    let (status, detail) = home.send(Method::POST, "/api/internal/web/reply", Some(body)).await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(detail["detail"][0]["type"], "extra_forbidden");
    assert_eq!(detail["detail"][0]["loc"], json!(["body", "answers"]));
  }

  #[tokio::test]
  async fn a_missing_field_answers_422_at_its_loc() {
    let home = Home::new();

    let (status, detail) =
      home.send(Method::POST, "/api/internal/web/reply", Some(json!({"text": "x"}))).await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(detail["detail"][0]["type"], "missing");
    assert_eq!(detail["detail"][0]["loc"], json!(["body", "session_id"]));
  }

  #[tokio::test]
  async fn a_page_check_names_its_page_and_answer_and_refuses_a_reply_field() {
    let home = Home::new();
    let path = "/api/internal/web/cold-read-check";
    let page = json!({"session_id": "s", "name": "page", "backend": "alpha", "page": "/x.html"});

    let mut with_text = page.clone();
    with_text["text"] = json!("x");
    let (status, detail) = home.send(Method::POST, path, Some(with_text)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(detail["detail"][0]["type"], "extra_forbidden");
    assert_eq!(detail["detail"][0]["loc"], json!(["body", "text"]));

    let (status, detail) = home.send(Method::POST, path, Some(page)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(detail["detail"][0]["type"], "missing");
    assert_eq!(detail["detail"][0]["loc"], json!(["body", "answer"]));
  }

  #[tokio::test]
  async fn a_thread_reply_check_requires_and_records_its_target() {
    let home = Home::new();
    let sid = home.manager("thread reply check", None).await;
    let path = "/api/internal/web/cold-read-check";
    let body = json!({
      "session_id": sid,
      "name": "thread_reply",
      "backend": "synthetic-reader",
      "text": "Synthetic reply.",
      "findings": ["Synthetic factual sentence."],
    });
    let (status, detail) = home.send(Method::POST, path, Some(body.clone())).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(detail["detail"][0]["loc"], json!(["body", "target"]));

    let mut body = body;
    body["target"] = json!("synthetic:thread");
    let (status, _) = home.send(Method::POST, path, Some(body)).await;
    assert_eq!(status, StatusCode::OK);
    let check = home
      .events(&sid)
      .into_iter()
      .find(|event| event["type"] == "cold_read_check" && event["name"] == "thread_reply")
      .expect("the thread reply check is recorded");
    assert_eq!(check["target"], "synthetic:thread");
  }

  #[tokio::test]
  async fn a_mistyped_field_answers_422_before_a_later_extra_key() {
    let home = Home::new();
    let body = json!({"text": 5, "extra": 1});

    for path in ["/api/internal/web/reply", "/api/internal/web/status"] {
      let (status, detail) = home.send(Method::POST, path, Some(body.clone())).await;
      assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path}");
      assert_eq!(detail["detail"].as_array().unwrap().len(), 1, "{path}");
      assert_eq!(detail["detail"][0]["type"], "value_error", "{path}");
      assert_eq!(detail["detail"][0]["loc"], json!(["body", "text"]), "{path}");
    }
  }

  #[tokio::test]
  async fn concurrent_web_reply_replay_returns_one_stored_receipt() {
    let home = Home::new();
    let session_id = home.manager("web reply", None).await;
    let run_id = "synthetic-web-run";
    let claims = RunTokenClaims {
      session_id: session_id.clone(),
      run_id: run_id.to_string(),
      agent: "manager".into(),
    };
    let run = RunRecord {
      charliebot_home: None,
      id: run_id.to_string(),
      session_id: session_id.clone(),
      kind: RunKind::ManagerTurn,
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
      started_at: Some(UtcDateTime::now()),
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
    let guard = home.features.store.control_lock().await;
    home
      .features
      .store
      .register_run_locked(&guard, &session_id, run, Some("synthetic web reply run"))
      .await
      .unwrap();
    drop(guard);
    home.features.store.record_launch(&session_id, run_id, 424242, "12345").await.unwrap();
    let token = run_token::sign_run_token(&claims, "synthetic-access-key").unwrap();
    let request = || {
      Request::builder()
        .method(Method::POST)
        .uri("/api/internal/web/reply")
        .header(http::header::CONTENT_TYPE, "application/json")
        .header(http::header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::from(json!({"session_id": session_id, "text": "same response"}).to_string()))
        .unwrap()
    };
    let router = crate::entry::routes(&home.features);
    let (first, second) =
      tokio::join!(router.clone().oneshot(request()), router.oneshot(request()));
    let first = first.unwrap();
    let second = second.unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(second.status(), StatusCode::OK);
    let first =
      serde_json::from_slice::<Value>(&to_bytes(first.into_body(), usize::MAX).await.unwrap())
        .unwrap();
    let second =
      serde_json::from_slice::<Value>(&to_bytes(second.into_body(), usize::MAX).await.unwrap())
        .unwrap();
    assert_eq!(first, second);
    let replies: Vec<Value> = home
      .events(&session_id)
      .into_iter()
      .filter(|event| event["type"] == charliebot_core::event_types::WEB_REPLY)
      .collect();
    assert_eq!(replies.len(), 1);
    assert_eq!(
      replies[0]["request_id"],
      charliebot_store::control_events::derived_agent_send_request_id(
        run_id,
        "web reply",
        &session_id,
        "same response"
      )
    );
  }

  /// The run a colleague started in this test. Every other run is the operator's.
  const COLLEAGUE_RUN: &str = "synthetic-colleague-run";
  /// A colleague gate that reads `COLLEAGUE_RUN` as a read-only run, and every other run as a full one.
  struct ColleagueRun;

  impl ColleagueGate for ColleagueRun {
    fn run_read_only<'a>(
      &'a self,
      _features: &'a FeatureContext,
      _session_id: &'a str,
      run_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
      Box::pin(async move { run_id == COLLEAGUE_RUN })
    }
  }

  /// A request to `path` that carries the bearer token `bearer` when one is given.
  fn request(
    method: Method,
    path: &str,
    bearer: Option<&str>,
    body: Option<&Value>,
  ) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(bearer) = bearer {
      builder = builder.header(http::header::AUTHORIZATION, format!("Bearer {bearer}"));
    }
    let body = match body {
      Some(body) => {
        builder = builder.header(http::header::CONTENT_TYPE, "application/json");
        Body::from(body.to_string())
      }
      None => Body::empty(),
    };
    builder.body(body).unwrap()
  }

  #[tokio::test]
  async fn a_colleague_run_writes_its_web_reply_and_status_and_its_reads_stay_open() {
    let home = Home::with_colleague_gate(Arc::new(ColleagueRun));
    let session_id = home
      .manager(
        "colleague thread",
        Some((
          "slack_origin",
          json!({"team_id": "T1", "channel_id": "C1", "thread_ts": "1700000000.000100"}),
        )),
      )
      .await;
    let claims = RunTokenClaims {
      session_id: session_id.clone(),
      run_id: COLLEAGUE_RUN.to_string(),
      agent: "manager".into(),
    };
    let token = run_token::sign_run_token(&claims, "synthetic-access-key").unwrap();
    let run = RunRecord {
      charliebot_home: None,
      id: COLLEAGUE_RUN.to_string(),
      session_id: session_id.clone(),
      kind: RunKind::ManagerTurn,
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
      started_at: Some(UtcDateTime::now()),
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
    let guard = home.features.store.control_lock().await;
    home
      .features
      .store
      .register_run_locked(&guard, &session_id, run, Some("synthetic colleague run"))
      .await
      .unwrap();
    drop(guard);
    home.features.store.record_launch(&session_id, COLLEAGUE_RUN, 424242, "12345").await.unwrap();

    let router = crate::entry::routes(&home.features);
    let writes = [
      ("/api/internal/web/status", json!({"session_id": session_id, "text": "{\"goal\": \"g\"}"})),
      ("/api/internal/web/status/confirm", json!({"session_id": session_id})),
      (
        "/api/internal/web/cold-read-check",
        json!({"session_id": session_id, "name": "ask", "item": {"text": "t", "context": "c"}, "backend": "b",
          "answer": "a"}),
      ),
      ("/api/internal/web/reply", json!({"session_id": session_id, "text": "hi"})),
      (
        "/api/internal/web/cold-read-check",
        json!({"session_id": session_id, "name": "reply", "text": "hi", "backend": "b", "findings": []}),
      ),
    ];
    // A read-only run writes its page: the reply, the status and their read-back checks stay open to it.
    for (path, body) in &writes {
      let response = router
        .clone()
        .oneshot(request(Method::POST, path, Some(&token), Some(body)))
        .await
        .unwrap();
      assert_ne!(response.status(), StatusCode::FORBIDDEN, "{path}");
    }

    let read = router
      .clone()
      .oneshot(request(
        Method::GET,
        &format!("/api/internal/web/status?session_id={session_id}"),
        Some(&token),
        None,
      ))
      .await
      .unwrap();
    assert_eq!(read.status(), StatusCode::OK);
    let unread = router
      .clone()
      .oneshot(request(
        Method::POST,
        "/api/internal/web/status/unread",
        Some(&token),
        Some(&json!({"session_id": session_id, "text": "{}"})),
      ))
      .await
      .unwrap();
    assert_ne!(unread.status(), StatusCode::FORBIDDEN);

    let operator = router
      .oneshot(request(
        Method::POST,
        "/api/internal/web/status/confirm",
        None,
        Some(&json!({"session_id": session_id})),
      ))
      .await
      .unwrap();
    assert_ne!(operator.status(), StatusCode::FORBIDDEN);
  }

  /// A status read whose archive holds fewer events than its `archive_offset` answers the internal error under the
  /// history-read kind, not under `RuntimeError`.
  #[tokio::test]
  async fn a_status_read_over_an_archive_short_of_its_offset_names_the_history_read_kind() {
    let home = Home::new();
    let session_id = home.manager("archive coverage", None).await;
    let store = Arc::clone(&home.features.store);
    std::fs::write(
      store.chat_events_path(&session_id),
      concat!(
        "{\"id\": \"old\", \"type\": \"assistant\", \"timestamp\": \"2025-02-01T00:00:00+00:00\"}\n",
        "{\"id\": \"new\", \"type\": \"assistant\", \"timestamp\": \"2100-02-05T00:00:00+00:00\"}\n",
      ),
    )
    .unwrap();
    let archive = store
      .archive_events_before(&session_id, UtcDateTime::parse("2025-02-04T00:00:00Z").unwrap())
      .await
      .unwrap()
      .unwrap();
    std::fs::write(&archive, "").unwrap();

    let router = crate::entry::routes(&home.features);
    let response = router
      .oneshot(request(
        Method::GET,
        &format!("/api/internal/web/status?session_id={session_id}"),
        None,
        None,
      ))
      .await
      .unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let failure =
      response.extensions().get::<Failure>().expect("the internal error names its kind");
    assert_eq!(failure.kind, "HistoryRead", "{}", failure.detail);
  }
}

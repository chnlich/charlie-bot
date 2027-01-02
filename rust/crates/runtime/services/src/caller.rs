//! The one place that decides who sent a request.

use std::sync::Arc;

use axum::extract::{FromRef, FromRequestParts};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, StatusCode, header};
use axum::response::Response;
use charliebot_compat::headers::header_text;
use charliebot_compat::responses;
use charliebot_core::run_token::{self, CALLER_SESSION_HEADER};

use crate::caller_identity::CallerIdentity;
use crate::hooks::FeatureContext;

/// The sender of a request, read from its credential against the live credentials and run records.
///
/// - A run token names an agent run. The run must be active; the token of an ended run is refused with 401.
/// - The access key, or a request that the login gate passed without a bearer, is the user's. With
///   `CALLER_SESSION_HEADER` beside it the request comes from a process of that session, so it gets the session's rights
///   and never the user's. A run token's own session wins over the header.
///
/// The header is the caller's own statement, so a request that has the access key and leaves it out counts as the
/// user's.
#[allow(clippy::result_large_err)]
pub fn resolve_caller(
  headers: &HeaderMap,
  features: &FeatureContext,
) -> Result<CallerIdentity, Response> {
  let key = features
    .credentials
    .get()
    .map_err(|error| responses::internal_error("ValueError", error.to_string()))?
    .access_key()
    .map_err(|error| responses::internal_error("ValueError", error.to_string()))?;
  let authorization = header_text(headers, &header::AUTHORIZATION);
  let bearer = run_token::bearer_from_authorization(Some(&authorization));
  if bearer.is_empty() || key.as_deref() == Some(bearer) {
    return Ok(match caller_session(headers) {
      Some(session_id) => CallerIdentity::Session { session_id },
      None => CallerIdentity::Operator,
    });
  }

  // Anything else is run-token use. Hand the verifier the configured key (empty when none is set) and fail closed
  // through its own refusal. The missing-key sentence then has one owner and one 401 detail.
  let key = key.unwrap_or_default();
  let claims = run_token::verify_run_token(bearer, &key)
    .map_err(|error| unauthorized(&format!("invalid run token: {error}")))?;
  let refusal = features
    .store
    .run_identity_refusal(&claims.session_id, &claims.run_id)
    .map_err(|error| responses::internal_error("RuntimeError", error.to_string()))?;
  if let Some(detail) = refusal {
    return Err(unauthorized(detail));
  }
  Ok(CallerIdentity::Agent { claims })
}

impl<S> FromRequestParts<S> for CallerIdentity
where
  S: Send + Sync,
  Arc<FeatureContext>: FromRef<S>,
{
  type Rejection = Response;

  async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
    resolve_caller(&parts.headers, &Arc::<FeatureContext>::from_ref(state))
  }
}

/// The session that the caller-session header names. An empty header names none.
fn caller_session(headers: &HeaderMap) -> Option<String> {
  let session_id = header_text(headers, &HeaderName::from_static(CALLER_SESSION_HEADER));
  (!session_id.is_empty()).then_some(session_id)
}

fn unauthorized(detail: &str) -> Response {
  responses::json(StatusCode::UNAUTHORIZED, &serde_json::json!({ "detail": detail }))
}

#[cfg(test)]
mod tests {
  use charliebot_store::TaskCaller;
  use std::sync::Arc;

  use axum::body::to_bytes;
  use axum::http::{HeaderValue, StatusCode, header};
  use axum::response::Response;
  use charliebot_core::config::CREDENTIALS_FILENAME;
  use charliebot_core::run_token::{self, RUN_IDENTITY_UNKNOWN_DETAIL, RunTokenClaims};
  use charliebot_store::run_identity::RUN_IDENTITY_NOT_LAUNCHED_DETAIL;
  use charliebot_store::{RunKind, RunOutcome, RunOutcomeKind, RunRecord};
  use serde_json::{Map, Value, json};
  use tempfile::TempDir;

  use super::*;
  use crate::RuntimeHooks;
  use crate::test_home::features_over;

  const KEY: &str = "synthetic-access-key";

  fn feature_context(key: Option<&str>) -> (TempDir, Arc<FeatureContext>) {
    let home = tempfile::tempdir().unwrap();
    if let Some(key) = key {
      std::fs::write(
        home.path().join(CREDENTIALS_FILENAME),
        format!("charliebot:\n  access_key: {key}\n"),
      )
      .unwrap();
    }
    let features = features_over(home.path(), Arc::new(RuntimeHooks::new()));
    (home, features)
  }

  fn request_headers(authorization: Option<&str>, caller_session: Option<&str>) -> HeaderMap {
    let mut headers = HeaderMap::new();
    if let Some(authorization) = authorization {
      headers.insert(header::AUTHORIZATION, HeaderValue::from_str(authorization).unwrap());
    }
    if let Some(caller_session) = caller_session {
      headers.insert(CALLER_SESSION_HEADER, HeaderValue::from_str(caller_session).unwrap());
    }
    headers
  }

  fn bearer_headers(token: &str, caller_session: Option<&str>) -> HeaderMap {
    request_headers(Some(&format!("Bearer {token}")), caller_session)
  }

  fn claims() -> RunTokenClaims {
    RunTokenClaims {
      session_id: "session-a".into(),
      run_id: "run-a".into(),
      agent: "worker".into(),
    }
  }

  fn run_record(claims: &RunTokenClaims) -> RunRecord {
    RunRecord {
      charliebot_home: None,
      id: claims.run_id.clone(),
      session_id: claims.session_id.clone(),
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
      output_keys: Vec::new(),
      extra: Map::new(),
    }
  }

  async fn register_run(features: &FeatureContext, claims: &RunTokenClaims, launched: bool) {
    let guard = features.store.control_lock().await;
    features
      .store
      .register_run_locked(&guard, &claims.session_id, run_record(claims), Some("synthetic task"))
      .await
      .unwrap();
    drop(guard);
    if launched {
      features
        .store
        .record_launch(&claims.session_id, &claims.run_id, 424242, "12345")
        .await
        .unwrap();
    }
  }

  async fn finish_run(features: &FeatureContext, claims: &RunTokenClaims) {
    let guard = features.store.control_lock().await;
    features
      .store
      .record_finish_locked(
        guard,
        &claims.session_id,
        &claims.run_id,
        RunOutcome::new(RunOutcomeKind::Success),
      )
      .await
      .unwrap();
  }

  async fn response_json(response: Response) -> (StatusCode, Value) {
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
  }

  async fn assert_unauthorized(response: Response, detail: &str) {
    assert_eq!(
      response_json(response).await,
      (StatusCode::UNAUTHORIZED, json!({ "detail": detail }))
    );
  }

  #[test]
  fn the_key_or_no_bearer_is_the_user_unless_a_caller_session_is_named() {
    let (_home, features) = feature_context(Some(KEY));
    for headers in
      [HeaderMap::new(), request_headers(Some(""), Some("")), bearer_headers(KEY, Some(""))]
    {
      let user = resolve_caller(&headers, &features).unwrap();
      assert_eq!(user, CallerIdentity::Operator, "{headers:?}");
      assert!(user.is_operator());
      assert_eq!((user.session_id(), user.claims()), (None, None));
      assert_eq!(user.user_step_refusal("a step"), None);
    }

    for headers in
      [request_headers(None, Some("session-a")), bearer_headers(KEY, Some("session-a"))]
    {
      let session = resolve_caller(&headers, &features).unwrap();
      assert_eq!(session, CallerIdentity::Session { session_id: "session-a".into() });
      assert!(!session.is_operator());
      assert_eq!((session.session_id(), session.claims()), (Some("session-a"), None));
      assert!(session.user_step_refusal("a step").is_some());
    }
  }

  #[test]
  fn a_caller_creates_tasks_as_the_operator_or_its_own_agent_session() {
    assert_eq!(CallerIdentity::Operator.task_caller(), TaskCaller::Operator);

    let claims = claims();
    let own = TaskCaller::Agent { session_id: claims.session_id.clone() };
    let session = CallerIdentity::Session { session_id: claims.session_id.clone() };
    assert_eq!(session.task_caller(), own);
    assert_eq!(CallerIdentity::Agent { claims }.task_caller(), own);
  }

  #[test]
  fn the_access_key_is_read_from_the_live_credentials_on_each_call() {
    let (home, features) = feature_context(Some(KEY));
    assert!(resolve_caller(&bearer_headers(KEY, None), &features).unwrap().is_operator());

    let next_key = "updated-synthetic-access-key";
    std::fs::write(
      home.path().join(CREDENTIALS_FILENAME),
      format!("charliebot:\n  access_key: {next_key}\n"),
    )
    .unwrap();
    assert!(resolve_caller(&bearer_headers(next_key, None), &features).unwrap().is_operator());
  }

  /// Every presented bearer reaches the verifier, whose own refusal becomes the 401 detail when no signing key is
  /// configured.
  #[tokio::test]
  async fn a_run_bearer_with_no_configured_key_is_refused_with_401() {
    let (_home, features) = feature_context(None);
    let token = run_token::sign_run_token(&claims(), KEY).unwrap();
    let response = resolve_caller(&bearer_headers(&token, None), &features).unwrap_err();
    assert_unauthorized(
      response,
      "invalid run token: run token presented but no signing key is configured",
    )
    .await;
  }

  #[tokio::test]
  async fn a_token_that_fails_verification_is_rejected() {
    let (_home, features) = feature_context(Some(KEY));
    let response = resolve_caller(&bearer_headers("malformed", None), &features).unwrap_err();
    assert_unauthorized(response, "invalid run token: malformed run token").await;
  }

  #[tokio::test]
  async fn a_token_for_an_unknown_run_is_rejected() {
    let (_home, features) = feature_context(Some(KEY));
    let token = run_token::sign_run_token(&claims(), KEY).unwrap();
    let response = resolve_caller(&bearer_headers(&token, None), &features).unwrap_err();
    assert_unauthorized(response, RUN_IDENTITY_UNKNOWN_DETAIL).await;
  }

  #[tokio::test]
  async fn a_token_for_a_run_that_has_not_launched_is_rejected() {
    let (_home, features) = feature_context(Some(KEY));
    let claims = claims();
    register_run(&features, &claims, false).await;
    let token = run_token::sign_run_token(&claims, KEY).unwrap();
    let response = resolve_caller(&bearer_headers(&token, None), &features).unwrap_err();
    assert_unauthorized(response, RUN_IDENTITY_NOT_LAUNCHED_DETAIL).await;
  }

  #[tokio::test]
  async fn a_token_for_a_finished_run_is_rejected() {
    let (_home, features) = feature_context(Some(KEY));
    let claims = claims();
    register_run(&features, &claims, true).await;
    finish_run(&features, &claims).await;
    let token = run_token::sign_run_token(&claims, KEY).unwrap();
    let response = resolve_caller(&bearer_headers(&token, None), &features).unwrap_err();
    assert_unauthorized(response, RUN_IDENTITY_UNKNOWN_DETAIL).await;
  }

  #[tokio::test]
  async fn a_valid_agent_uses_the_claim_session_and_ignores_the_header() {
    let (_home, features) = feature_context(Some(KEY));
    let claims = claims();
    register_run(&features, &claims, true).await;
    let token = run_token::sign_run_token(&claims, KEY).unwrap();
    let caller =
      resolve_caller(&bearer_headers(&token, Some("untrusted-session")), &features).unwrap();

    assert!(!caller.is_operator());
    assert_eq!(caller.session_id(), Some("session-a"));
    assert_eq!(caller.claims(), Some(&claims));
  }

  #[tokio::test]
  async fn an_agent_reply_context_repeats_for_a_replay_and_a_caller_with_no_run_has_none() {
    let (_home, features) = feature_context(Some(KEY));
    let claims = claims();
    register_run(&features, &claims, true).await;
    let agent = CallerIdentity::Agent { claims: claims.clone() };

    let first =
      agent.reply_context(&features.store, "slack reply", "session-b", "the answer").unwrap();
    let replay =
      agent.reply_context(&features.store, "slack reply", "session-b", "the answer").unwrap();
    assert_eq!(first, replay, "a replay of one send carries the same request id");
    let (request_id, started_at) = first;
    assert!(request_id.as_deref().is_some_and(|request_id| !request_id.is_empty()));
    let run = features
      .store
      .read_run_sync(&claims.session_id, &claims.run_id)
      .unwrap()
      .expect("the registered run");
    assert_eq!(
      started_at.as_deref(),
      Some(run.started_at.expect("the launched run has a start").to_isoformat_text().as_str()),
      "the reply is created after the run it answers"
    );

    let next_text =
      agent.reply_context(&features.store, "slack reply", "session-b", "another answer").unwrap();
    assert_ne!(next_text.0, request_id, "a different send derives a different request id");

    for caller in
      [CallerIdentity::Operator, CallerIdentity::Session { session_id: "session-a".into() }]
    {
      assert_eq!(
        caller.reply_context(&features.store, "slack reply", "session-b", "the answer").unwrap(),
        (None, None)
      );
    }
  }
}

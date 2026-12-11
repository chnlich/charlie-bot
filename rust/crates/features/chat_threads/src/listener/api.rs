//! The listener routes: `PUT /api/sessions/{id}/listener` attaches a place to the session, and `DELETE` on the same path
//! removes the session's listener.
//!
//! An agent may attach only to its own session, and the turn rule refuses an agent's work in a read-only run, one whose
//! inputs are not all the operator's and whose thread holds a message the operator did not send (`guard_agent_work`).
//! The operator's web requests pass both checks.

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::put;
use charliebot_compat::responses;
use charliebot_services::FeatureContext;
use charliebot_services::caller::{self};
use charliebot_services::caller_identity::CallerIdentity;
use charliebot_services::colleague_gate::guard_agent_work;
use charliebot_session_api::{Handles, SessionRouteState};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::listener::attach;
use crate::thread_base::{ThreadDetail, ThreadReplyError};

/// The body of an attach: the link of the place, the platform it must name (absent: any platform), and whether the place
/// moves from the session that holds it.
#[derive(Deserialize)]
pub struct AttachBody {
  pub link: String,
  #[serde(default)]
  pub platform: Option<String>,
  #[serde(default, rename = "move")]
  pub move_place: bool,
}

/// The route table, built over the handle bundle.
pub(crate) fn routes(handles: &Arc<Handles>) -> Router {
  Router::new()
    .route(charliebot_cli_common::route::LISTENER_PATH, put(put_listener).delete(delete_listener))
    .with_state(SessionRouteState(Arc::clone(handles)))
}

/// Match the listener route family.
pub(crate) fn matches(path: &str) -> bool {
  path
    .strip_prefix("/api/sessions/")
    .and_then(|rest| rest.strip_suffix("/listener"))
    .is_some_and(|id| !id.is_empty() && !id.contains('/'))
}

async fn put_listener(
  State(route): State<SessionRouteState>,
  Path(session_id): Path<String>,
  headers: HeaderMap,
  Json(body): Json<AttachBody>,
) -> Response {
  if let Some(refusal) = refuse_other_session(&route.0.features, &headers, &session_id).await {
    return refusal;
  }
  answer(attach::attach(&route.0, &session_id, &body.link, body.platform.as_deref(), body.move_place).await)
}

async fn delete_listener(
  State(route): State<SessionRouteState>,
  Path(session_id): Path<String>,
  headers: HeaderMap,
) -> Response {
  if let Some(refusal) = refuse_other_session(&route.0.features, &headers, &session_id).await {
    return refusal;
  }
  answer(attach::remove(&route.0, &session_id).await)
}

/// The 403 for an agent caller that names another session, or for a read-only run. None when the request may proceed.
async fn refuse_other_session(features: &FeatureContext, headers: &HeaderMap, session_id: &str) -> Option<Response> {
  let caller = match caller::resolve_caller(headers, features) {
    Ok(caller) => caller,
    Err(response) => return Some(response),
  };
  if names_other_session(&caller, session_id) {
    return Some(responses::json(
      StatusCode::FORBIDDEN,
      &json!({"detail": "an agent may listen only for its own session"}),
    ));
  }
  guard_agent_work(features, headers).await
}

/// Whether the caller is an agent run of a session other than `session_id`. The operator names any session.
fn names_other_session(caller: &CallerIdentity, session_id: &str) -> bool {
  matches!(caller, CallerIdentity::Agent { claims } if claims.session_id != session_id)
}

/// The answer of a listener route: a structured refusal is the body itself (the 409 `held_by`), a text one is `detail`.
fn answer(result: Result<Value, ThreadReplyError>) -> Response {
  match result {
    Ok(body) => responses::json(StatusCode::OK, &body),
    Err(error) => match error.detail {
      ThreadDetail::Structured(body) => responses::json(error.status, &body),
      ThreadDetail::Text(text) => responses::json(error.status, &json!({"detail": text})),
    },
  }
}

#[cfg(test)]
mod tests {
  use charliebot_core::run_token::RunTokenClaims;
  use charliebot_services::caller_identity::CallerIdentity;

  use super::names_other_session;

  fn agent(session_id: &str) -> CallerIdentity {
    CallerIdentity::Agent {
      claims: RunTokenClaims { session_id: session_id.to_string(), run_id: "run-1".into(), agent: "synthetic".into() },
    }
  }

  #[test]
  fn an_agent_may_listen_only_for_its_own_session() {
    assert!(!names_other_session(&agent("s1"), "s1"));
    assert!(names_other_session(&agent("s1"), "s2"));
    assert!(!names_other_session(&CallerIdentity::Operator { session_id: None }, "s2"));
  }
}

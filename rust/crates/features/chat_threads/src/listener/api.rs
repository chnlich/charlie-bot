//! The listener routes: `PUT /api/sessions/{id}/listener` adds a place to the session, and `DELETE` on the same path,
//! with `?platform=&place=`, removes that one place.
//!
//! An agent may listen only for its own session; the operator's web requests name any session.

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::put;
use charliebot_compat::responses;
use charliebot_services::FeatureContext;
use charliebot_services::caller::{self};
use charliebot_services::caller_identity::CallerIdentity;
use charliebot_session_api::api as session_routes;
use charliebot_session_api::{Handles, SessionRouteState};
use charliebot_store::StoreError;
use charliebot_tasks::detached_run;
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

/// The query of a removal: the platform and the file key of the place.
#[derive(Deserialize)]
pub struct DeleteQuery {
  #[serde(default)]
  pub platform: Option<String>,
  #[serde(default)]
  pub place: Option<String>,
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
    .strip_prefix(session_routes::SESSIONS_PATH)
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
  let from_run =
    matches!(caller::resolve_caller(&headers, &route.0.features), Ok(CallerIdentity::Agent { .. }));
  // The attach moves the place's waiting inputs and arms their wake: it runs to its end, so a caller that leaves
  // does not leave a moved input without its wake.
  let attached = {
    let handles = Arc::clone(&route.0);
    async move {
      let result = attach::attach(
        &handles,
        &session_id,
        &body.link,
        body.platform.as_deref(),
        body.move_place,
        from_run,
      )
      .await;
      Ok::<_, StoreError>(result)
    }
  };
  match detached_run::run_to_end(attached).await {
    Ok(result) => answer(result),
    Err(error) => answer(Err(error.into())),
  }
}

async fn delete_listener(
  State(route): State<SessionRouteState>,
  Path(session_id): Path<String>,
  Query(query): Query<DeleteQuery>,
  headers: HeaderMap,
) -> Response {
  if let Some(refusal) = refuse_other_session(&route.0.features, &headers, &session_id).await {
    return refusal;
  }
  let (Some(platform), Some(place)) = (query.platform, query.place) else {
    return answer(Err(ThreadReplyError::refused(
      StatusCode::UNPROCESSABLE_ENTITY,
      "name the place to remove with ?platform= and &place=",
    )));
  };
  answer(attach::remove(&route.0, &session_id, &platform, &place).await)
}

/// The 403 for an agent caller that names another session. None when the request may proceed.
async fn refuse_other_session(
  features: &FeatureContext,
  headers: &HeaderMap,
  session_id: &str,
) -> Option<Response> {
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
  None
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
  use std::sync::Arc;

  use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
  use charliebot_core::run_token::{RunTokenClaims, sign_run_token};
  use charliebot_services::caller_identity::CallerIdentity;
  use charliebot_services::{RuntimeHooks, test_home};

  use super::{names_other_session, refuse_other_session};

  const ACCESS_KEY: &str = "synthetic-access-key";

  fn agent(session_id: &str) -> CallerIdentity {
    CallerIdentity::Agent {
      claims: RunTokenClaims {
        session_id: session_id.to_string(),
        run_id: "run-1".into(),
        agent: "synthetic".into(),
      },
    }
  }

  #[test]
  fn an_agent_may_listen_only_for_its_own_session() {
    assert!(!names_other_session(&agent("s1"), "s1"));
    assert!(names_other_session(&agent("s1"), "s2"));
    assert!(!names_other_session(&CallerIdentity::Operator { session_id: None }, "s2"));
  }

  #[tokio::test]
  async fn a_run_token_for_one_session_is_refused_a_listener_write_for_another() {
    let home = tempfile::tempdir().expect("temporary home");
    std::fs::write(
      home.path().join("credentials.yaml"),
      format!("charliebot:\n  access_key: {ACCESS_KEY}\n"),
    )
    .expect("credentials file");
    let features = test_home::features_over(home.path(), Arc::new(RuntimeHooks::new()));
    let run_path = features.store.run_metadata_path("s1", "run-1");
    std::fs::create_dir_all(run_path.parent().expect("a run directory has a parent"))
      .expect("the run directory");
    std::fs::write(
      &run_path,
      serde_json::json!({"id": "run-1", "session_id": "s1", "kind": "manager_turn", "pid": 424242, "pid_start": "1"})
        .to_string(),
    )
    .expect("the run record");
    let claims = RunTokenClaims {
      session_id: "s1".to_string(),
      run_id: "run-1".to_string(),
      agent: "synthetic".to_string(),
    };
    let token = sign_run_token(&claims, ACCESS_KEY).expect("run token");
    let mut headers = HeaderMap::new();
    headers.insert(
      header::AUTHORIZATION,
      HeaderValue::from_str(&format!("Bearer {token}")).expect("header value"),
    );

    let refusal = refuse_other_session(&features, &headers, "s2")
      .await
      .expect("a write for another session is refused");
    assert_eq!(refusal.status(), StatusCode::FORBIDDEN);
    assert!(
      refuse_other_session(&features, &headers, "s1").await.is_none(),
      "the run's own session is admitted"
    );
  }
}

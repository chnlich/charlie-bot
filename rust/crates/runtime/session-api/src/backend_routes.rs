//! The backend-resolve route: the option a call class or a backend id runs on, as the server picks it.

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use charliebot_agents::call_resolve::{self, RESOLVE_PATH, ResolveError};
use charliebot_agents::model_pool::turn_member;
use charliebot_agents::slot_environment;
use charliebot_compat::responses;
use charliebot_compat::routing::post_only;
use charliebot_core::config::{CallClass, CallTarget, yaml_mapping_to_json};
use charliebot_services::FeatureContext;
use charliebot_services::backend::{CLAUDE_CONFIG_DIR_ENV, CLAUDE_CONFIG_DIR_FIELD};
use charliebot_services::caller_identity::CallerIdentity;
use serde_json::{Map, Value};

use crate::route_support::store_error;
use crate::{Handles, SessionRouteState};

/// The resolve route over the shared feature context.
pub(crate) fn routes(handles: &Arc<Handles>) -> Router {
  Router::new()
    .route(RESOLVE_PATH, post_only(resolve))
    .with_state(SessionRouteState(Arc::clone(handles)))
}

/// Whether a path is the resolve route, for the trailing-slash redirect.
pub(crate) fn matches(path: &str) -> bool {
  path == RESOLVE_PATH
}

/// The one key a resolve body names.
enum Target<'a> {
  Call(CallClass),
  Backend(&'a str),
}

fn target_of(body: &Value) -> Result<Target<'_>, String> {
  let object = body
    .as_object()
    .ok_or_else(|| "the body is a JSON object naming call or backend".to_string())?;
  match (object.get("call"), object.get("backend"), object.len()) {
    (Some(Value::String(name)), None, 1) => match CallClass::from_key(name) {
      Some(class) => Ok(Target::Call(class)),
      None => {
        let keys = CallClass::ALL.map(CallClass::key).join(", ");
        Err(format!("unknown call class '{name}'; the keys are {keys}"))
      }
    },
    (None, Some(Value::String(id)), 1) => Ok(Target::Backend(id)),
    _ => Err("send exactly one of call or backend, as a string".to_string()),
  }
}

/// `POST /api/backends/resolve`: `{"call": "<class>"}` or `{"backend": "<id>"}` answers `{"option": <record>}`, the
/// option's `backends.options` entry without any key. A run token names the run's own member as the author, which an
/// `improve_review` call leaves out. An unset key, an unknown id or an empty pool answers 409 with the reason.
async fn resolve(
  State(features): State<Arc<FeatureContext>>,
  State(handles): State<SessionRouteState>,
  caller: CallerIdentity,
  Json(body): Json<Value>,
) -> Response {
  let target = match target_of(&body) {
    Ok(target) => target,
    Err(message) => {
      return responses::http_exception_with_detail(StatusCode::BAD_REQUEST, &message);
    }
  };
  let cfg = match features.config.get() {
    Ok(cfg) => cfg,
    Err(error) => return responses::internal_error("RuntimeError", error.to_string()),
  };
  let needs_author = match &target {
    Target::Call(class) => {
      *class == CallClass::ImproveReview
        || matches!(cfg.backends.calls.get(*class), Some(CallTarget::Session))
    }
    Target::Backend(_) => false,
  };
  let author = if needs_author {
    match caller.claims() {
      None => None,
      Some(claims) => {
        let meta = match features.store.require_session(&claims.session_id).await {
          Ok(meta) => meta,
          Err(error) => return store_error(error),
        };
        match turn_member(&handles.0.tasks.pool, &cfg, &meta) {
          Ok(member) => member,
          Err(error) => return responses::internal_error("RuntimeError", format!("{error:#}")),
        }
      }
    }
  } else {
    None
  };
  let selector = handles.0.tasks.pool.selector(&cfg);
  let resolved = match target {
    Target::Call(class) => call_resolve::resolve_call(&cfg, &selector, class, author.as_deref()),
    Target::Backend(id) => call_resolve::resolve_backend(&cfg, &selector, id),
  };
  let choice = match resolved {
    Ok(choice) => choice,
    Err(ResolveError::Refused(message)) => {
      return responses::http_exception_with_detail(StatusCode::CONFLICT, &message);
    }
    Err(ResolveError::Failed(error)) => {
      return responses::internal_error("RuntimeError", format!("{error:#}"));
    }
  };
  // The login directory of the slot the answer names, for a backend that keeps one per login.
  let account_env = match slot_environment::account_env(&features.hooks, &cfg, &choice.slot) {
    Ok(env) => env,
    Err(error) => return responses::internal_error("RuntimeError", format!("{error:#}")),
  };
  let claude_config_dir = account_env.get(CLAUDE_CONFIG_DIR_ENV).cloned();
  match yaml_mapping_to_json(&choice.option.record()) {
    Ok(record) => {
      let mut answer = Map::new();
      answer.insert("option".to_string(), Value::Object(record));
      if let Some(dir) = claude_config_dir {
        answer.insert(CLAUDE_CONFIG_DIR_FIELD.to_string(), Value::String(dir));
      }
      responses::json(StatusCode::OK, &Value::Object(answer))
    }
    Err(error) => responses::internal_error("RuntimeError", error),
  }
}

#[cfg(test)]
mod tests {
  use charliebot_core::run_token::RunTokenClaims;
  use charliebot_store::metadata::{SessionMetadata, TaskProfile};
  use serde_json::json;

  use super::*;
  use crate::test_support::{GatedHome, answer, feature_context_with_auto};

  /// Two options, one with an endpoint and a credential, a rotate pool of both, and `judge` on the gateway option. The
  /// pool members carry a type with an improve member kind, which the `improve_review` resolution requires.
  const CONFIG: &str = "\
backends:
  options:
    - {id: synthetic-a, label: Synthetic A, type: cc-claude, model: model-a, api_base: 'https://gateway.test', \
credential: gw}
    - {id: synthetic-b, label: Synthetic B, type: cc-claude, model: model-b}
  pools:
    - {id: pool, label: Pool, rule: rotate, members: [synthetic-a, synthetic-b]}
  calls:
    judge: synthetic-a
    improve_review: pool
    review: session
";

  const ACCOUNT_CONFIG: &str = "\
backends:
  options:
    - {id: accounted, label: Accounted, type: synthetic, model: model-a}
";

  fn context_with(config: &str) -> (GatedHome, Arc<Handles>) {
    feature_context_with_auto(config)
  }

  async fn resolve_body(body: Value) -> (StatusCode, Value) {
    let (_home, handles) = context_with(CONFIG);
    let features = Arc::clone(&handles.features);
    let caller = CallerIdentity::Operator { session_id: None };
    answer(
      resolve(State(features), State(SessionRouteState(Arc::clone(&handles))), caller, Json(body))
        .await,
    )
    .await
  }

  /// The resolve route answers the option's record for a call class or a backend id, with the credential's name and no
  /// key. An unset class, an unknown id or a malformed body answers with a detail that names what to change.
  #[tokio::test]
  async fn the_resolve_route_answers_the_record_and_refuses_what_it_cannot_pick() {
    let (status, body) = resolve_body(json!({"call": "judge"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["option"]["id"], "synthetic-a");
    assert_eq!(body["option"]["model"], "model-a");
    assert_eq!(body["option"]["credential"], "gw", "the record names the credential");
    assert!(body.get("claude_config_dir").is_none(), "{body}");
    assert!(!body.to_string().contains("api_key"), "{body}");

    let (status, body) = resolve_body(json!({"backend": "pool"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
      ["synthetic-a", "synthetic-b"].contains(&body["option"]["id"].as_str().unwrap()),
      "{body}"
    );

    let (status, body) = resolve_body(json!({"call": "compaction"})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
      body["detail"].as_str().unwrap().contains("backends.calls.compaction is unset"),
      "{body}"
    );

    let (status, body) = resolve_body(json!({"call": "review"})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body["detail"].as_str().unwrap().contains("backends.calls.review"), "{body}");

    let (status, body) = resolve_body(json!({"backend": "missing"})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body["detail"].as_str().unwrap().contains("'missing'"), "{body}");

    let (status, body) = resolve_body(json!({"call": "speculate"})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["detail"].as_str().unwrap().contains("unknown call class 'speculate'"), "{body}");

    let (status, body) = resolve_body(json!({"call": "judge", "backend": "pool"})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
  }

  #[tokio::test]
  async fn the_resolve_route_gets_a_login_directory_from_the_account_environment() {
    let (_home, handles) = context_with(ACCOUNT_CONFIG);
    let features = Arc::clone(&handles.features);
    let caller = CallerIdentity::Operator { session_id: None };
    let (status, body) = answer(
      resolve(
        State(features),
        State(SessionRouteState(Arc::clone(&handles))),
        caller,
        Json(json!({"backend": "accounted"})),
      )
      .await,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["option"]["id"], "accounted");
    assert_eq!(body["claude_config_dir"], "/synthetic/account");
  }

  /// A run token excludes the session's current member when resolving `improve_review`.
  #[tokio::test]
  async fn a_run_token_excludes_the_author_member_on_improve_review() {
    let (_home, handles) = context_with(CONFIG);
    let features = Arc::clone(&handles.features);
    let mut session =
      SessionMetadata::new("author-session", "Author session", TaskProfile::Manager);
    session.backend = "synthetic-a".to_string();
    let metadata_path = features.store.metadata_path(&session.id);
    std::fs::create_dir_all(metadata_path.parent().unwrap()).unwrap();
    std::fs::write(&metadata_path, session.to_json_string(&[], true)).unwrap();
    let caller = CallerIdentity::Agent {
      claims: RunTokenClaims {
        session_id: "author-session".into(),
        run_id: "run-1".into(),
        agent: "worker".into(),
      },
    };
    let (status, body) = answer(
      resolve(
        State(Arc::clone(&features)),
        State(SessionRouteState(Arc::clone(&handles))),
        caller,
        Json(json!({"call": "improve_review"})),
      )
      .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["option"]["id"], "synthetic-b");
  }

  /// Resolving a backend id does not depend on the caller's session backend still being configured.
  #[tokio::test]
  async fn an_explicit_backend_resolution_does_not_read_the_callers_session_backend() {
    let (_home, handles) = context_with(CONFIG);
    let features = Arc::clone(&handles.features);
    let mut session = SessionMetadata::new("stale-session", "Stale session", TaskProfile::Manager);
    session.backend = "removed".to_string();
    let metadata_path = features.store.metadata_path(&session.id);
    std::fs::create_dir_all(metadata_path.parent().unwrap()).unwrap();
    std::fs::write(&metadata_path, session.to_json_string(&[], true)).unwrap();
    let caller = CallerIdentity::Agent {
      claims: RunTokenClaims {
        session_id: session.id,
        run_id: "run-1".into(),
        agent: "worker".into(),
      },
    };

    let (status, body) = answer(
      resolve(
        State(Arc::clone(&features)),
        State(SessionRouteState(Arc::clone(&handles))),
        caller,
        Json(json!({"backend": "synthetic-b"})),
      )
      .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["option"]["id"], "synthetic-b");
  }
}

//! The HTTP routes that schedule and cancel triggers, and the step functions that serve them.

use std::io::{self, ErrorKind};
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{FromRef, Path as AxumPath, State};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::Response;
use charliebot_compat::extract::{self, ValidatedJson};
use charliebot_compat::responses;
use charliebot_compat::routing::post_only;
use charliebot_core::logging::TRIGGERS_LOG_TARGET;
use charliebot_services::caller::{self};
use charliebot_services::hooks::FeatureContext;
use charliebot_store::SESSION_NOT_FOUND_DETAIL;
use charliebot_store::trigger_files::{FIRE_AT_FIELD, TriggerStatus, WatchTarget};
use serde_json::{Map, Value, json};

use super::delegate_start::ClaimedStart;
use super::launch_end::{CommandEndFailed, CommandUnverified};
use super::model::{
  CANCEL_TRIGGER_PATH, SCHEDULE_TRIGGER_PATH, ScheduleTriggerRequest, TRIGGER_ID_FIELD,
  TriggerCreateError, TriggerManager,
};
use super::wait_limits;

/// The state of the trigger routes: the trigger manager, which names the feature context its handlers read.
#[derive(Clone)]
pub struct TriggerRouteState(pub Arc<TriggerManager>);

impl FromRef<TriggerRouteState> for Arc<FeatureContext> {
  fn from_ref(state: &TriggerRouteState) -> Self {
    Arc::clone(state.0.features())
  }
}

/// The delayed trigger routes under the internal API paths.
pub fn routes(manager: &Arc<TriggerManager>) -> Router {
  Router::new()
    .route(SCHEDULE_TRIGGER_PATH, post_only(schedule_trigger))
    .route(CANCEL_TRIGGER_PATH, post_only(cancel_trigger_route))
    .with_state(TriggerRouteState(Arc::clone(manager)))
}

pub(super) async fn schedule_trigger(
  State(state): State<TriggerRouteState>,
  request: Request<Body>,
) -> Response {
  let features = Arc::clone(state.0.features());
  let (parts, stream) = request.into_parts();
  let json = match extract::read_json(&parts.headers, stream).await {
    Ok(json) => json,
    Err(response) => return *response,
  };
  let caller = match caller::resolve_caller(&parts.headers, &features) {
    Ok(caller) => caller,
    Err(refusal) => return refusal,
  };
  let ValidatedJson(request) = match ValidatedJson::<ScheduleTriggerRequest>::from_json(json) {
    Ok(request) => request,
    Err(response) => return *response,
  };
  match features.store.get_session(&request.session_id).await {
    Ok(Some(_)) => {}
    Ok(None) => {
      return responses::json(
        StatusCode::NOT_FOUND,
        &json!({ "detail": SESSION_NOT_FOUND_DETAIL }),
      );
    }
    Err(error) => return responses::internal_error("RuntimeError", error.to_string()),
  }
  let watched = request.watch_targets.as_ref().is_some_and(|targets| !targets.is_empty());
  if let Some(detail) = wait_limits::delay_refusal(request.delay_seconds, watched) {
    return responses::json(StatusCode::UNPROCESSABLE_ENTITY, &json!({ "detail": detail }));
  }
  if let Some(targets) = &request.watch_targets {
    if targets.is_empty() {
      return responses::json(
        StatusCode::BAD_REQUEST,
        &json!({ "detail": "watch_targets must be non-empty when provided" }),
      );
    }
    for target in targets {
      match target {
        WatchTarget::SlurmJob { job_id, .. } if *job_id <= 0 => {
          return responses::json(
            StatusCode::BAD_REQUEST,
            &json!({ "detail": "watch_targets slurm job_id must be a positive integer" }),
          );
        }
        WatchTarget::LocalPid { pid, .. } | WatchTarget::RemotePid { pid, .. } if *pid <= 0 => {
          return responses::json(
            StatusCode::BAD_REQUEST,
            &json!({ "detail": "watch_targets pids must be positive integers" }),
          );
        }
        WatchTarget::LocalPid { .. }
        | WatchTarget::RemotePid { .. }
        | WatchTarget::SlurmJob { .. }
        | WatchTarget::Login { .. }
        // `verify_github_watches` refuses a bad one with its reason.
        | WatchTarget::GithubTests { .. } => {}
      }
    }
  }

  if let Some(delegate) = &request.delegate
    && let Err(refusal) = state.0.refuse_delegate(&caller, &request, delegate).await
  {
    return *refusal;
  }

  let manager = Arc::clone(&state.0);
  let mut watch_probe = Map::new();
  let trigger = match manager
    .create_trigger_with_delegate(
      &request.session_id,
      request.delay_seconds,
      &request.message,
      request.watch_targets.clone(),
      Some(&mut watch_probe),
      None,
      true,
      request.delegate.clone(),
    )
    .await
  {
    Ok(trigger) => trigger,
    Err(
      TriggerCreateError::Verify(detail)
      | TriggerCreateError::Archived(detail)
      | TriggerCreateError::PendingLimit(detail),
    ) => {
      return responses::json(StatusCode::UNPROCESSABLE_ENTITY, &json!({ "detail": detail }));
    }
    Err(TriggerCreateError::Runtime(detail)) => {
      return responses::json(StatusCode::BAD_REQUEST, &json!({ "detail": detail }));
    }
    Err(TriggerCreateError::Failure(error)) => {
      return responses::internal_error("RuntimeError", error.to_string());
    }
  };
  tracing::info!(
    target: TRIGGERS_LOG_TARGET,
    session = %request.session_id,
    trigger_id = %trigger.id,
    watch_targets = %serde_json::to_string(&trigger.watch_targets).expect("watch targets serialize"),
    "trigger_scheduled"
  );
  let mut body =
    json!({ (TRIGGER_ID_FIELD): trigger.id, (FIRE_AT_FIELD): trigger.fire_at.to_isoformat_text() });
  if !watch_probe.is_empty() {
    body["watch_probe"] = Value::Object(watch_probe);
  }
  responses::json(StatusCode::OK, &body)
}

/// `POST /api/internal/triggers/{session_id}/{trigger_id}/cancel`. An operator cancels a pending trigger of any
/// session. A session's call cancels only that session's triggers, and another session's trigger answers 403. A
/// trigger that is no longer pending answers 409 with its status, and a repeat cancel of a cancelled
/// trigger ends its command again: it answers 200 when that kills the command, and 409 when the command has ended. A
/// `--cmd` trigger whose command cannot be verified answers 409 with the reason and stays pending. A `--cmd` trigger
/// whose command could not be ended is cancelled and answers 409 with the process that may still run. An unknown trigger
/// answers 404.
pub(super) async fn cancel_trigger_route(
  State(state): State<TriggerRouteState>,
  AxumPath((session_id, trigger_id)): AxumPath<(String, String)>,
  headers: HeaderMap,
) -> Response {
  let features = Arc::clone(state.0.features());
  let caller = match caller::resolve_caller(&headers, &features) {
    Ok(caller) => caller,
    Err(response) => return response,
  };
  if caller.session_id().is_some_and(|own| own != session_id) {
    return responses::json(
      StatusCode::FORBIDDEN,
      &json!({ "detail": "an agent may only cancel its own session's triggers" }),
    );
  }
  let manager = Arc::clone(&state.0);
  match manager.cancel_trigger(&session_id, &trigger_id).await {
    Ok(true) => responses::json(StatusCode::OK, &json!({ "ok": true })),
    Ok(false) => match manager.load_trigger(&session_id, &trigger_id).await {
      Ok(trigger) => responses::json(
        StatusCode::CONFLICT,
        &json!({
          "detail": format!(
            "trigger {trigger_id} is already {}: only a pending trigger can be cancelled",
            status_word(trigger.status)
          )
        }),
      ),
      Err(error) => cancel_failure(error),
    },
    Err(error) => cancel_failure(error),
  }
}

/// The answer for a cancel that the store failed: an unknown trigger is a 404, a `--cmd` command that cannot be
/// verified or could not be ended is a 409 whose detail names it, and any other failure a 500.
pub(super) fn cancel_failure(error: anyhow::Error) -> Response {
  if let Some(claimed) = error.downcast_ref::<ClaimedStart>() {
    return responses::json(StatusCode::CONFLICT, &json!({ "detail": claimed.to_string() }));
  }
  if let Some(unverified) = error.downcast_ref::<CommandUnverified>() {
    return responses::json(StatusCode::CONFLICT, &json!({ "detail": unverified.refusal() }));
  }
  if let Some(failed) = error.downcast_ref::<CommandEndFailed>() {
    return responses::json(StatusCode::CONFLICT, &json!({ "detail": failed.statement() }));
  }
  if error
    .downcast_ref::<io::Error>()
    .is_some_and(|io_error| io_error.kind() == ErrorKind::NotFound)
  {
    return responses::json(StatusCode::NOT_FOUND, &json!({ "detail": "Trigger not found" }));
  }
  responses::internal_error("RuntimeError", error.to_string())
}

/// The word a trigger file stores for a status, which a refusal names.
pub(super) fn status_word(status: TriggerStatus) -> &'static str {
  match status {
    TriggerStatus::Pending => "pending",
    TriggerStatus::Fired => "fired",
    TriggerStatus::Cancelled => "cancelled",
  }
}

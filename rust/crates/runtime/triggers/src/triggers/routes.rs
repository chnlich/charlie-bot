//! The HTTP routes that schedule and cancel triggers, and the step functions that serve them.

use std::io;
use std::sync::Arc;

use anyhow::anyhow;
use axum::Router;
use axum::body::Body;
use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use charliebot_compat::request_body::{self};
use charliebot_compat::responses;
use charliebot_compat::routing::post_only;
use charliebot_core::logging::TRIGGERS_LOG_TARGET;
use charliebot_registry::caller::{self, CallerIdentity};
use charliebot_registry::colleague_gate::guard_agent_work;
use charliebot_registry::context::FeatureContext;
use charliebot_store::trigger_files::{
  EXIT_FILE_FIELD, FIRE_AT_FIELD, LOCAL_PID_KIND, REMOTE_PID_KIND, SLURM_JOB_KIND, TriggerStatus, WatchTarget,
};
use charliebot_store::{SESSION_NOT_FOUND_DETAIL, StoreError};
use charliebot_tasks::completion::PendingTriggerCancel;
use serde_json::{Map, Value, json};

use super::model::*;
use super::wait_limits;

/// The delayed trigger routes under the internal API paths.
pub fn routes(features: &Arc<FeatureContext>) -> Router {
  Router::new()
    .route(SCHEDULE_TRIGGER_PATH, post_only(schedule_trigger))
    .route(CANCEL_TRIGGER_PATH, post_only(cancel_trigger_route))
    .with_state(Arc::clone(features))
}

/// The manager's pre-recovery step (`trigger_manager`). The manager enters startup state here, so each pre-recovery step
/// registered after it reaches the manager. The thread-listener conversion cancels its old follow triggers through it,
/// before `trigger_step` starts any pending trigger. Building the manager starts no trigger.
pub fn manager_step(features: Arc<FeatureContext>) -> futures_util::future::BoxFuture<'static, anyhow::Result<()>> {
  Box::pin(async move {
    features.startup.insert(Arc::new(TriggerManager::new(Arc::clone(&features))))?;
    Ok(())
  })
}

/// The post-recovery trigger step: the durable pending triggers start here. The manager from `manager_step` also enters
/// startup state as the pending-trigger owner that a worker's cancel reaches.
pub fn trigger_step(features: Arc<FeatureContext>) -> futures_util::future::BoxFuture<'static, anyhow::Result<()>> {
  Box::pin(async move {
    let manager: Arc<TriggerManager> = (*features.startup.require::<Arc<TriggerManager>>()?).clone();
    let pending_cancel: Arc<dyn PendingTriggerCancel> = manager.clone();
    features.startup.insert(pending_cancel)?;
    manager.recover_pending().await
  })
}

/// A trigger failure as the store error a task close answers with, carrying the whole cause chain.
pub(super) fn trigger_store_error(error: anyhow::Error) -> StoreError {
  StoreError::new(format!("{error:#}"))
}

/// The schedule request the body model's validated fields name, in the model's declaration order.
pub(super) fn schedule_request(payload: &Value) -> anyhow::Result<ScheduleTriggerRequest> {
  Ok(ScheduleTriggerRequest {
    session_id: payload["session_id"].as_str().expect("validated string field").to_string(),
    delay_seconds: integer_field(payload, DELAY_SECONDS_FIELD)?,
    message: payload["message"].as_str().expect("validated string field").to_string(),
    watch_targets: match payload.get(WATCH_TARGETS_FIELD) {
      None | Some(Value::Null) => None,
      Some(Value::Array(items)) => Some(items.iter().map(watch_target).collect::<anyhow::Result<_>>()?),
      other => unreachable!("validated watch targets are null or a list, not {other:?}"),
    },
  })
}

/// One watched target from a validated member of the tagged union.
pub(super) fn watch_target(value: &Value) -> anyhow::Result<WatchTarget> {
  Ok(match value["kind"].as_str().expect("validated tag") {
    LOCAL_PID_KIND => WatchTarget::LocalPid {
      pid: integer_field(value, "pid")?,
      exit_file: optional_string(value, EXIT_FILE_FIELD),
      log: optional_string(value, "log"),
    },
    REMOTE_PID_KIND => WatchTarget::RemotePid {
      host: value["host"].as_str().expect("validated string field").to_string(),
      pid: integer_field(value, "pid")?,
      exit_file: optional_string(value, EXIT_FILE_FIELD),
      log: optional_string(value, "log"),
    },
    SLURM_JOB_KIND => {
      WatchTarget::SlurmJob { host: optional_string(value, "host"), job_id: integer_field(value, JOB_ID_FIELD)? }
    }
    other => unreachable!("validated watch target kind {other}"),
  })
}

/// A validated integer field as the 64-bit field it is stored in. The validator reads any integer up to `u64::MAX`.
/// A value past `i64::MAX` has no stored form.
pub(super) fn integer_field(value: &Value, field: &str) -> anyhow::Result<i64> {
  value[field].as_i64().ok_or_else(|| anyhow!("{field} {} is past the 64-bit integer range", value[field]))
}

/// An optional validated string field: null and absent are both `None`.
pub(super) fn optional_string(value: &Value, field: &str) -> Option<String> {
  match &value[field] {
    Value::Null => None,
    Value::String(text) => Some(text.clone()),
    other => unreachable!("validated string field {field} is null or a string, not {other:?}"),
  }
}

pub(super) async fn schedule_trigger(
  State(features): State<Arc<FeatureContext>>,
  request: axum::http::Request<Body>,
) -> Response {
  let (parts, stream) = request.into_parts();
  let body = match request_body::read(&parts.headers, stream).await {
    Ok(body) => body,
    Err(response) => return *response,
  };
  if let Some(refusal) = guard_agent_work(&features, &parts.headers).await {
    return refusal;
  }
  let payload = match body.validate(&SCHEDULE_TRIGGER_BODY) {
    Ok(Some(payload)) => payload,
    Ok(None) => unreachable!("a required request body validates to an object"),
    Err(response) => return *response,
  };
  let session_id = payload["session_id"].as_str().expect("validated string field");
  match features.store.get_session(session_id).await {
    Ok(Some(_)) => {}
    Ok(None) => return responses::json(StatusCode::NOT_FOUND, &json!({ "detail": SESSION_NOT_FOUND_DETAIL })),
    Err(error) => return responses::internal_error("RuntimeError", error.to_string()),
  }
  let request = match schedule_request(&payload) {
    Ok(request) => request,
    Err(error) => return responses::internal_error("OverflowError", error.to_string()),
  };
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
        WatchTarget::LocalPid { .. } | WatchTarget::RemotePid { .. } | WatchTarget::SlurmJob { .. } => {}
      }
    }
  }

  let manager = match features.startup.require::<Arc<TriggerManager>>() {
    Ok(manager) => manager,
    Err(error) => return responses::internal_error("RuntimeError", error.to_string()),
  };
  let mut watch_probe = Map::new();
  let trigger = match manager
    .create_trigger(
      &request.session_id,
      request.delay_seconds,
      &request.message,
      request.watch_targets.clone(),
      Some(&mut watch_probe),
      None,
      true,
    )
    .await
  {
    Ok(trigger) => trigger,
    Err(
      TriggerCreateError::RemoteVerify(detail)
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
  let mut body = json!({ (TRIGGER_ID_FIELD): trigger.id, (FIRE_AT_FIELD): trigger.fire_at.to_isoformat_text() });
  if !watch_probe.is_empty() {
    body["watch_probe"] = Value::Object(watch_probe);
  }
  responses::json(StatusCode::OK, &body)
}

/// `POST /api/internal/triggers/{session_id}/{trigger_id}/cancel`. An operator cancels a pending trigger of any
/// session. An agent cancels only the triggers of the session its run token names, and another session's trigger
/// answers 403. A trigger that is no longer pending answers 409 with its status, and an unknown trigger answers 404.
pub(super) async fn cancel_trigger_route(
  State(features): State<Arc<FeatureContext>>,
  AxumPath((session_id, trigger_id)): AxumPath<(String, String)>,
  headers: HeaderMap,
) -> Response {
  let caller = match caller::resolve_caller(&headers, &features) {
    Ok(caller) => caller,
    Err(response) => return response,
  };
  if let CallerIdentity::Agent { claims } = &caller
    && claims.session_id != session_id
  {
    return responses::json(
      StatusCode::FORBIDDEN,
      &json!({ "detail": "an agent may only cancel its own session's triggers" }),
    );
  }
  let manager = match features.startup.require::<Arc<TriggerManager>>() {
    Ok(manager) => manager,
    Err(error) => return responses::internal_error("RuntimeError", error.to_string()),
  };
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

/// The answer for a cancel that the store failed: an unknown trigger is a 404, and any other failure a 500.
pub(super) fn cancel_failure(error: anyhow::Error) -> Response {
  if error.downcast_ref::<io::Error>().is_some_and(|io_error| io_error.kind() == io::ErrorKind::NotFound) {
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

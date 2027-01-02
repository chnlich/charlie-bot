//! The delegation a trigger stores for `delegate --when`: its checks at registration, and its start once the watched
//! command exits 0. Both run the code of the delegate route, so the stored task passes the same gates and takes the
//! same place in the task tree as a `delegate` call of the session's own run.

use std::sync::Arc;

use axum::body::to_bytes;
use axum::response::Response;
use charliebot_core::event_types;
use charliebot_services::caller_identity::CallerIdentity;
use charliebot_store::compact::CompactValue;
use charliebot_store::metadata::{FORCE_PUSH_BRANCH_FIELD, TaskProfile, TaskSpec};
use charliebot_store::run_records::RunOutcomeKind;
use charliebot_store::{CreateTask, Store, StoreResult, control_events};
use serde_json::Value;

use super::delegate_check::{
  DELEGATE_BOUND_TASK_FIELD, DelegateRequest, check_dispatch, delegate_field_contract,
  delegate_request_id, parse_delegate_request,
};
use super::run_delegation;
use crate::task_runtime::TaskRuntime;

/// Why a stored delegation did not start.
#[derive(Debug)]
pub enum TriggerStartError {
  /// The server refused it; the text is the refusal's.
  Refused(String),
  /// A server error that a retry can pass.
  Temporary(String),
}

/// The child that already holds a stored delegation's request id.
#[derive(Debug)]
pub struct HeldChild {
  pub id: String,
  pub name: String,
  /// How the child ended without completing, or `None` while it is open or once it completed.
  pub ended_without_result: Option<String>,
}

/// What the start of a stored delegation came to.
#[derive(Debug)]
pub enum StoredDelegateStart {
  Started(String),
  /// Another start, a `delegate` call or another wait already made the child; nothing new started.
  Held(HeldChild),
}

/// The id of the child a delegation makes: the one `delegate` derives from its request id.
fn child_id_of(request: &DelegateRequest) -> String {
  control_events::stable_task_id(Some(&request.session_id), &delegate_request_id(request))
}

/// The child id of the delegation in `body`, which a caller locks on so that one task text starts once.
pub async fn stored_delegate_child_id(body: &Value) -> Result<String, TriggerStartError> {
  match parse_delegate_request(Some(body.clone())) {
    Ok(request) => Ok(child_id_of(&request)),
    Err(response) => Err(refusal_of(*response).await),
  }
}

/// How the child ended without a completed result, or `None` while it is open or once it completed.
fn ended_without_result(store: &Store, child_id: &str) -> StoreResult<Option<String>> {
  let state = store.task_state(child_id)?;
  match state.as_str() {
    "completed" => Ok(None),
    // A failed or blocked worker is archived once its report lands; until then its newest run tells the failure.
    "open" => {
      let facts = store.run_facts(child_id)?;
      let mut newest = None;
      for run in store.list_run_records_sync(child_id)? {
        let Some(outcome) = facts.terminal_outcome(&run.id)? else { return Ok(None) };
        if newest.as_ref().is_none_or(|(ended_at, _)| run.ended_at >= *ended_at) {
          newest = Some((run.ended_at, outcome));
        }
      }
      Ok(match newest {
        Some((_, RunOutcomeKind::Failed | RunOutcomeKind::Interrupted)) => {
          Some("failed".to_string())
        }
        _ => None,
      })
    }
    "archived" => {
      let mut summary = None;
      for event in store.load_all_facts(child_id)? {
        if event.get("type").and_then(CompactValue::as_str) != Some(event_types::TASK_CLOSED) {
          continue;
        }
        if event.get("outcome").and_then(CompactValue::as_str) == Some("completed") {
          return Ok(None);
        }
        summary = event.get("summary").and_then(CompactValue::as_str).map(str::to_string);
      }
      Ok(Some(summary.map_or(state.clone(), |summary| format!("{state} ({summary})"))))
    }
    _ => Ok(Some(state.clone())),
  }
}

/// The child that holds `child_id`, unless it has no run in an open task: a start that stopped between the child and
/// its run started nothing yet, and the delegation below completes it.
async fn held_child(store: &Store, child_id: &str) -> anyhow::Result<Option<HeldChild>> {
  let Some(meta) = store.get_session(child_id).await? else { return Ok(None) };
  if store.task_state(child_id)? == "open" && store.list_run_records_sync(child_id)?.is_empty() {
    return Ok(None);
  }
  Ok(Some(HeldChild {
    id: child_id.to_string(),
    name: meta.name,
    ended_without_result: ended_without_result(store, child_id)?,
  }))
}

async fn refusal_of(response: Response) -> TriggerStartError {
  let status = response.status();
  let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap_or_default();
  let detail = serde_json::from_slice::<Value>(&bytes)
    .ok()
    .and_then(|body| body.get("detail").and_then(Value::as_str).map(str::to_string))
    .unwrap_or_else(|| String::from_utf8_lossy(&bytes).into_owned());
  if status.is_server_error() {
    TriggerStartError::Temporary(detail)
  } else {
    TriggerStartError::Refused(detail)
  }
}

/// The server's delegate checks on a body that session `session_id` asks a trigger to store, with quota left to the
/// start. A refusal is the response the delegate route would answer.
pub async fn check_stored_delegate(
  runtime: &TaskRuntime,
  session_id: &str,
  body: &Value,
) -> Result<(), String> {
  let refused = |error: TriggerStartError| match error {
    TriggerStartError::Refused(detail) | TriggerStartError::Temporary(detail) => detail,
  };
  for field in [DELEGATE_BOUND_TASK_FIELD, FORCE_PUSH_BRANCH_FIELD] {
    if body.get(field).is_some_and(|value| !value.is_null()) {
      return Err(format!("a --when delegation takes no {field}"));
    }
  }
  let request = match parse_delegate_request(Some(body.clone())) {
    Ok(request) => request,
    Err(response) => return Err(refused(refusal_of(*response).await)),
  };
  if request.session_id != session_id {
    return Err("the delegation names another session than its trigger".to_string());
  }
  delegate_field_contract(&request)?;
  let features = &runtime.features;
  let child_id = child_id_of(&request);
  if features.store.get_session(&child_id).await.map_err(|error| error.to_string())?.is_some() {
    let state = features.store.task_state(&child_id).map_err(|error| error.to_string())?;
    return Err(format!(
      "delegated child {child_id} is {state} and holds this request id; pass a new --request-id to delegate a new \
       worker"
    ));
  }
  features.store.check_task_authorization(session_id).map_err(|error| error.to_string())?;
  features
    .store
    .runtime_gate(
      &CreateTask {
        request_id: String::new(),
        task_parent_id: Some(session_id.to_string()),
        profile: TaskProfile::Worker,
        task: Some(TaskSpec::default()),
        name: None,
        backend: None,
        group: None,
        session_id: None,
      },
      &CallerIdentity::Session { session_id: session_id.to_string() }.task_caller(),
    )
    .map_err(|error| error.to_string())?;
  let checked = match check_dispatch(runtime, &request).await {
    Ok(checked) => checked,
    Err(response) => return Err(refused(refusal_of(*response).await)),
  };
  if let Some(backend) = request.backend.as_deref() {
    crate::spawner_backends::check_deferred_subagent_backend(
      &checked.cfg,
      &features.store,
      session_id,
      backend,
      request.task_type.into(),
      &runtime.pool,
      request.needs_images,
    )
    .await
    .map_err(|error| error.to_string())?;
  }
  Ok(())
}

/// Starts the stored delegation of session `session_id`. A child that already holds its request id is answered
/// before any other check, and nothing new starts.
pub async fn start_stored_delegate(
  runtime: Arc<TaskRuntime>,
  session_id: String,
  body: Value,
) -> Result<StoredDelegateStart, TriggerStartError> {
  let temporary = |error: anyhow::Error| TriggerStartError::Temporary(format!("{error:#}"));
  let request = match parse_delegate_request(Some(body)) {
    Ok(request) => request,
    Err(response) => return Err(refusal_of(*response).await),
  };
  let child_id = child_id_of(&request);
  let store = Arc::clone(&runtime.features.store);
  if let Some(child) = held_child(&store, &child_id).await.map_err(temporary)? {
    return Ok(StoredDelegateStart::Held(child));
  }
  delegate_field_contract(&request).map_err(TriggerStartError::Refused)?;
  let meta = store
    .get_session(&session_id)
    .await
    .map_err(|error| temporary(error.into()))?
    .ok_or_else(|| TriggerStartError::Refused("the session no longer exists".into()))?;
  store
    .check_task_authorization(&session_id)
    .map_err(|error| TriggerStartError::Refused(error.to_string()))?;
  let caller = CallerIdentity::Session { session_id };
  let response = run_delegation(runtime, request, caller, meta).await;
  if !response.status().is_success() {
    let refusal = refusal_of(response).await;
    // A `delegate` call that made the child meanwhile is no refusal of this start.
    return match held_child(&store, &child_id).await.map_err(temporary)? {
      Some(child) => Ok(StoredDelegateStart::Held(child)),
      None => Err(refusal),
    };
  }
  Ok(StoredDelegateStart::Started(child_id))
}

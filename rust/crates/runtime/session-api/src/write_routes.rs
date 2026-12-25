//! Session write routes: create (a v2 task node or the operator's manager root), backend switch, and PATCH (rename or the
//! v2 task metadata mutations). Each body is checked against its request model.

// Each step answers a refused request with the response itself, so its error is the response (as `caller::resolve_caller`).
#![allow(clippy::result_large_err)]

use crate::Handles;
use crate::SessionRouteState;
use std::collections::HashSet;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use charliebot_agents::model_pool::MISSING_BACKEND_OPTION;
use charliebot_agents::pool_display::{session_detail_shown, session_metadata_shown};
use charliebot_compat::extract::{self, ValidatedJson};
use charliebot_compat::responses;
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::metadata_slot::MetadataFile;
use charliebot_core::{event_types, text_repr};
use charliebot_services::caller::{self};
use charliebot_services::caller_identity::CallerIdentity;
use charliebot_services::task_errors::task_http_error;
use charliebot_services::{FeatureContext, RuntimeHooks};
use charliebot_store::metadata::{
  APPROVER_FIELD, COLD_READ_FIELD, PROMPT_RULES_FIELD, SessionMetadata, TASK_PARENT_ID_FIELD,
  TASK_STATE, TASK_TYPE_FIELD, TaskApprover, TaskProfile, TaskSpec, TaskType, WORK_STATE,
};
use charliebot_store::{
  CreateTask, PatchTask, SESSION_NOT_FOUND_DETAIL, Store, StoreError, StoreResult,
  TASK_CREATE_REQUEST_ID_REQUIRED, TaskCaller,
};
use charliebot_tasks::routes::ColdReadSpecBody;
use serde::de::Error as _;
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::detail::response_metadata;
use crate::route_support::store_error;

const LOG_TARGET: &str = "charliebot_session_api";
const PROFILE_REQUIRED: &str = "profile must be 'manager' or 'worker'";
const RENAME_REQUIRES_NAME: &str = "rename requires a non-empty name";
const PATCH_TASK_NAMES_NO_APPROVER: &str =
  "a PATCH sets the approver at its top level, not inside the task object";

/// The field names a create body declares. Any other key is a registered session slot value.
const CREATE_FIELD_NAMES: &[&str] = &[
  "name",
  "backend",
  "session_id",
  event_types::REQUEST_ID,
  TASK_PARENT_ID_FIELD,
  "profile",
  "task",
  "group",
];

/// `models.TaskSpec`: the task object of a create or a PATCH. The retired acceptance and context-refs lists stay
/// accepted, since the record read drops them. The object is checked here and kept as sent.
#[allow(dead_code)] // Validation-only: `task_object` keeps the object as sent, so no field is read.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskSpecBody {
  #[serde(default, deserialize_with = "extract::non_null")]
  goal: Option<String>,
  #[serde(default, deserialize_with = "extract::non_null")]
  acceptance: Option<Vec<String>>,
  #[serde(default, deserialize_with = "extract::non_null")]
  context_refs: Option<Vec<String>>,
  repo_path: Option<String>,
  base_branch: Option<String>,
  task_type: Option<TaskType>,
  #[serde(default, deserialize_with = "extract::non_null")]
  keep_worktree: Option<bool>,
  cold_read: Option<ColdReadSpecBody>,
  #[serde(default, deserialize_with = "extract::non_null")]
  approver: Option<TaskApprover>,
}

/// The validated create body. Keys beyond these fields are slot values, routed by `create_fields`.
#[derive(Deserialize)]
struct CreateFields {
  #[serde(default)]
  name: Option<String>,
  #[serde(default)]
  backend: Option<String>,
  #[serde(default)]
  session_id: Option<String>,
  #[serde(default)]
  request_id: Option<String>,
  #[serde(default)]
  task_parent_id: Option<String>,
  #[serde(default)]
  profile: Option<TaskProfile>,
  #[serde(default, deserialize_with = "create_task")]
  task: Option<Option<Value>>,
  #[serde(default)]
  group: Option<String>,
}

/// The validated PATCH body. An absent key is `None`, an explicit null is `Some(None)`, and a value is `Some(Some(_))`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PatchFields {
  #[serde(default)]
  name: Option<String>,
  #[serde(default, deserialize_with = "extract::present")]
  task_parent_id: Option<Option<String>>,
  #[serde(default, deserialize_with = "extract::present")]
  profile: Option<Option<TaskProfile>>,
  #[serde(default, deserialize_with = "patch_task")]
  task: Option<Option<Value>>,
  #[serde(default, deserialize_with = "extract::present")]
  subtree_prompt: Option<Option<String>>,
  #[serde(default, deserialize_with = "extract::present")]
  node_prompt: Option<Option<String>>,
  #[serde(default, deserialize_with = "extract::non_null")]
  approver: Option<TaskApprover>,
}

#[derive(Deserialize)]
struct SwitchFields {
  backend: String,
}

/// A task object read as sent, with its presence kept: absent is `None`, null is `Some(None)`. The object is checked
/// as `TaskSpecBody`, then by `check`.
fn task_object<'de, D: Deserializer<'de>>(
  deserializer: D,
  check: fn(&Map<String, Value>) -> Option<String>,
) -> Result<Option<Option<Value>>, D::Error> {
  let task = Option::<Value>::deserialize(deserializer).map(Some)?;
  if let Some(Some(value)) = &task {
    TaskSpecBody::deserialize(value).map_err(D::Error::custom)?;
    if let Some(message) = value.as_object().and_then(check) {
      return Err(D::Error::custom(message));
    }
  }
  Ok(task)
}

fn create_task<'de, D: Deserializer<'de>>(
  deserializer: D,
) -> Result<Option<Option<Value>>, D::Error> {
  task_object(deserializer, cold_read_matches_task_type)
}

fn patch_task<'de, D: Deserializer<'de>>(
  deserializer: D,
) -> Result<Option<Option<Value>>, D::Error> {
  task_object(deserializer, patch_task_matches)
}

/// A checked task object as the store's `TaskSpec`.
fn task_spec(value: Value) -> TaskSpec {
  serde_json::from_value(value).expect("a checked task object matches TaskSpec")
}

/// `TaskSpec._cold_read_matches_task_type`: a cold-read task carries `cold_read`, and no other task does.
fn cold_read_matches_task_type(task: &Map<String, Value>) -> Option<String> {
  let task_type = task.get(TASK_TYPE_FIELD).and_then(Value::as_str);
  let has_cold_read = task.get(COLD_READ_FIELD).is_some_and(|value| !value.is_null());
  if task_type == Some(TaskType::ColdRead.as_str()) {
    return (!has_cold_read).then(|| "a cold-read task requires cold_read".to_string());
  }
  has_cold_read.then(|| format!("a {} task rejects cold_read", task_type.unwrap_or("None")))
}

/// The PATCH task object's check: it refuses an approver, then checks the cold-read rule as a create's task does.
fn patch_task_matches(task: &Map<String, Value>) -> Option<String> {
  if task.contains_key(APPROVER_FIELD) {
    return Some(PATCH_TASK_NAMES_NO_APPROVER.to_string());
  }
  cold_read_matches_task_type(task)
}

/// `POST /api/sessions/`: a v2 task create when a task field is set, else the operator's legacy manager-root create.
pub(crate) async fn create_session(
  State(features): State<Arc<FeatureContext>>,
  headers: HeaderMap,
  body: Body,
) -> Response {
  let json = match extract::read_json(&headers, body).await {
    Ok(json) => json,
    Err(response) => return *response,
  };
  let caller = match caller::resolve_caller(&headers, &features) {
    Ok(caller) => caller,
    Err(response) => return response,
  };
  match create(&features, &caller, json).await {
    Ok(meta) => model_response(&features.store, &meta),
    Err(response) => response,
  }
}

/// `POST /api/sessions/{session_id}/backend`: switch the session's backend in place, with the sequence-binding lock and
/// the `backend_switched` audit event.
pub(crate) async fn switch_backend(
  State(features): State<Arc<FeatureContext>>,
  State(handles): State<SessionRouteState>,
  AxumPath(session_id): AxumPath<String>,
  headers: HeaderMap,
  body: Body,
) -> Response {
  let json = match extract::read_json(&headers, body).await {
    Ok(json) => json,
    Err(response) => return *response,
  };
  if let Err(response) = caller::resolve_caller(&headers, &features) {
    return response;
  }
  let parent = match features.store.require_session(&session_id).await {
    Ok(parent) => parent,
    Err(error) => return store_error(error),
  };
  match switch(&features, &session_id, parent, json).await {
    Ok(meta) => {
      // Inputs that wait for quota are decided again under the new backend.
      if let Err(error) = handles.0.tasks.dispatch.dispatch_pending(&session_id).await {
        return store_error(error);
      }
      model_response(&features.store, &meta)
    }
    Err(response) => response,
  }
}

/// `PATCH /api/sessions/{session_id}`: a name-only PATCH renames. Any other field runs the task metadata mutation.
pub(crate) async fn patch_session(
  State(features): State<Arc<FeatureContext>>,
  State(handles): State<SessionRouteState>,
  AxumPath(session_id): AxumPath<String>,
  headers: HeaderMap,
  body: Body,
) -> Response {
  let json = match extract::read_json(&headers, body).await {
    Ok(json) => json,
    Err(response) => return *response,
  };
  let caller = match caller::resolve_caller(&headers, &features) {
    Ok(caller) => caller,
    Err(response) => return response,
  };
  match patch(&handles.0, &session_id, &caller, json).await {
    Ok(detail) => responses::json(StatusCode::OK, &detail),
    Err(response) => response,
  }
}

async fn create(
  features: &FeatureContext,
  caller: &CallerIdentity,
  json: Option<Value>,
) -> Result<SessionMetadata, Response> {
  let (fields, slot_values) = create_fields(features, json)?;
  let cfg = config(features)?;
  let v2 = fields.request_id.is_some()
    || fields.task_parent_id.is_some()
    || fields.profile.is_some()
    || fields.task.is_some();
  if v2 {
    // The task-tree owner binds (parent, request_id) to one node. request_id is required there.
    let Some(request_id) = fields.request_id else {
      return Err(store_error(StoreError::invalid(TASK_CREATE_REQUEST_ID_REQUIRED)));
    };
    if let Some(requested) = fields.backend.as_deref() {
      resolve_requested_backend(Some(requested), &cfg, &features.hooks, None)
        .map_err(store_error)?;
    }
    let profile = match fields.profile {
      Some(profile) => profile,
      None if request_id.is_empty() => {
        return Err(store_error(StoreError::invalid(TASK_CREATE_REQUEST_ID_REQUIRED)));
      }
      None => return Err(store_error(StoreError::invalid(PROFILE_REQUIRED))),
    };
    let task_parent_id = fields.task_parent_id.clone();
    let request = CreateTask {
      request_id,
      task_parent_id: task_parent_id.clone(),
      profile,
      task: fields.task.flatten().map(task_spec),
      name: fields.name,
      backend: fields.backend,
      group: fields.group,
      session_id: None,
    };
    let task_caller = caller.task_caller();
    // A session's manager child carries its Goal in the task text; every other create path keeps no such rule.
    if matches!(task_caller, TaskCaller::Agent { .. })
      && request.profile == TaskProfile::Manager
      && let Some(refusal) =
        charliebot_store::task_goal::agent_manager_goal_error(request.task.as_ref())
    {
      return Err(store_error(StoreError::invalid(refusal)));
    }
    let meta = features
      .store
      .create_task(request, task_caller, slot_values)
      .await
      .map_err(task_http_error)?;
    tracing::info!(
      target: LOG_TARGET,
      session_id = %meta.id,
      task_parent_id = ?task_parent_id,
      profile = profile.as_str(),
      "{}", event_types::TASK_CREATED
    );
    return Ok(meta);
  }
  // The legacy create shape (the sidebar's new-session action) is operator scope and opens a manager root.
  if let Some(refusal) = caller.user_step_refusal("opening a session without a parent task") {
    return Err(store_error(StoreError::forbidden(refusal)));
  }
  let backend = resolve_requested_backend(
    fields.backend.as_deref(),
    &cfg,
    &features.hooks,
    cfg.backends.new_session_backend().as_deref(),
  )
  .map_err(store_error)?;
  tracing::info!(target: LOG_TARGET, backend = %backend, name = ?fields.name, "creating_session");
  let request = CreateTask {
    request_id: format!("operator-create-{}", Uuid::new_v4()),
    task_parent_id: None,
    profile: TaskProfile::Manager,
    task: None,
    name: fields.name,
    backend: Some(backend),
    group: fields.group,
    session_id: fields.session_id,
  };
  features
    .store
    .create_task(request, caller.task_caller(), slot_values)
    .await
    .map_err(task_http_error)
}

/// The validated create body and the keys beyond its declared fields. Each extra key must be a registered session
/// slot key, as `CreateSessionRequest._registered_keys_only` checks it.
fn create_fields(
  features: &FeatureContext,
  json: Option<Value>,
) -> Result<(CreateFields, Map<String, Value>), Response> {
  let raw = json.clone();
  let ValidatedJson(fields) =
    ValidatedJson::<CreateFields>::from_json(json).map_err(|response| *response)?;
  let Some(Value::Object(raw)) = raw else { unreachable!("a validated create body is an object") };
  let mut slot_values: Map<String, Value> = raw
    .iter()
    .filter(|(key, _)| !CREATE_FIELD_NAMES.contains(&key.as_str()))
    .map(|(key, value)| (key.clone(), value.clone()))
    .collect();
  let slots = features.hooks.metadata_slots();
  let registered: HashSet<String> = slots
    .iter()
    .filter(|slot| slot.on == MetadataFile::Session)
    .flat_map(|slot| slot.fields.iter().map(|field| field.name.to_string()))
    .collect();
  let mut unknown: Vec<&str> =
    slot_values.keys().map(String::as_str).filter(|key| !registered.contains(*key)).collect();
  if !unknown.is_empty() {
    unknown.sort_unstable();
    let message = format!("Value error, unknown keys {}", list_repr(&unknown));
    return Err(*extract::unprocessable("value_error", vec![json!("body")], message));
  }
  let session_slots = slots.iter().filter(|slot| slot.on == MetadataFile::Session);
  for slot in session_slots {
    let mut owner_values: Map<String, Value> = slot
      .fields
      .iter()
      .filter_map(|field| {
        slot_values.get(field.name).map(|value| (field.name.to_string(), value.clone()))
      })
      .collect();
    let Some(validate) = features.hooks.metadata_slot_validator(slot.owner, MetadataFile::Session)
    else {
      return Err(responses::internal_error(
        "RuntimeError",
        format!("metadata slot owner {:?} has no session request validator", slot.owner),
      ));
    };
    if let Some(message) = validate(&mut owner_values) {
      let message = format!("Value error, invalid value for keys of {:?}: {message}", slot.owner);
      return Err(*extract::unprocessable("value_error", vec![json!("body")], message));
    }
    slot_values.extend(owner_values);
  }
  Ok((fields, slot_values))
}

async fn switch(
  features: &FeatureContext,
  session_id: &str,
  parent: SessionMetadata,
  json: Option<Value>,
) -> Result<SessionMetadata, Response> {
  let ValidatedJson(SwitchFields { backend: target }) =
    ValidatedJson::<SwitchFields>::from_json(json).map_err(|response| *response)?;
  let cfg = config(features)?;
  cfg.backends.check_backend_id(&target).map_err(StoreError::invalid).map_err(store_error)?;
  let binding = features
    .hooks
    .binding_for(session_id)
    .map_err(|error| responses::internal_error("RuntimeError", error.to_string()))?;
  if let Some(binding) = binding.as_ref()
    && let Some(reason) = binding
      .backend_refusal(&cfg, &target)
      .map_err(|error| store_error(StoreError::new(error.to_string())))?
  {
    return Err(store_error(StoreError::invalid(reason)));
  }
  let effective = if parent.backend.is_empty() {
    cfg
      .backends
      .new_session_backend()
      .ok_or_else(|| store_error(StoreError::invalid(MISSING_BACKEND_OPTION)))?
  } else {
    parent.backend.clone()
  };
  if target == effective {
    return Ok(parent);
  }

  // The pre-rule backfill: a held native id with no recorded producer gets the effective current backend first.
  // The next turn then judges the id against the backend that produced it.
  let holds_native_id = parent.cc_session_id.as_deref().is_some_and(|id| !id.is_empty());
  if holds_native_id && parent.native_backend.as_deref().is_none_or(str::is_empty) {
    features.store.persist_native_backend(session_id, &effective).await.map_err(store_error)?;
  }

  let meta = features
    .store
    .switch_backend(session_id, &target)
    .await
    .map_err(store_error)?
    .ok_or_else(|| store_error(StoreError::not_found(SESSION_NOT_FOUND_DETAIL)))?;
  tracing::info!(target: LOG_TARGET, session_id, backend = %target, "session_backend_switched");
  let mut sidebar_fields = Map::new();
  sidebar_fields.insert("backend".to_string(), json!(target));
  features
    .store
    .broadcast_sidebar(session_id, event_types::BACKEND_SWITCHED, sidebar_fields)
    .await
    .map_err(store_error)?;

  // The audit event is the switch history. The durable metadata read here (the backfill included) is what it records.
  let durable = features.store.read_metadata_fresh(session_id).map_err(store_error)?;
  let held =
    durable.as_ref().filter(|meta| meta.cc_session_id.as_deref().is_some_and(|id| !id.is_empty()));
  let audit = json!({
    "type": event_types::BACKEND_SWITCHED,
    "from": effective,
    "to": target,
    "previous_native_backend": held.and_then(|meta| meta.native_backend.clone()),
    "previous_native_session_id": durable.as_ref().and_then(|meta| meta.cc_session_id.clone()),
  });
  features.store.persist_and_broadcast(session_id, audit).await.map_err(store_error)?;
  Ok(meta)
}

async fn patch(
  handles: &Handles,
  session_id: &str,
  caller: &CallerIdentity,
  json: Option<Value>,
) -> Result<Value, Response> {
  let features = &handles.features;
  let dispatcher = &handles.tasks.dispatch;
  let name_only = json
    .as_ref()
    .and_then(Value::as_object)
    .is_some_and(|values| values.keys().all(|key| key == "name"));
  let ValidatedJson(fields) =
    ValidatedJson::<PatchFields>::from_json(json).map_err(|response| *response)?;
  if name_only {
    return rename(features, session_id, fields.name).await;
  }
  let patch = PatchTask {
    name: fields.name,
    task_parent_id: fields.task_parent_id,
    profile: fields.profile,
    task: fields.task.map(|task| task.map(task_spec)),
    subtree_prompt: fields.subtree_prompt,
    node_prompt: fields.node_prompt,
    approver: fields.approver,
  };
  let meta = features
    .store
    .patch_task(session_id, patch, caller.task_caller(), &**dispatcher)
    .await
    .map_err(task_http_error)?;
  session_detail_shown(&features.store, &meta.id).map_err(task_http_error)
}

/// The name-only PATCH: the legacy rename, answered with the session detail form.
async fn rename(
  features: &FeatureContext,
  session_id: &str,
  name: Option<String>,
) -> Result<Value, Response> {
  let name = match name {
    Some(name) if !name.is_empty() => name,
    _ => return Err(store_error(StoreError::invalid(RENAME_REQUIRES_NAME))),
  };
  let meta = features
    .store
    .rename_session(session_id, &name)
    .await
    .map_err(store_error)?
    .ok_or_else(|| store_error(StoreError::not_found(SESSION_NOT_FOUND_DETAIL)))?;
  tracing::info!(target: LOG_TARGET, session_id, new_name = %name, "{}", event_types::SESSION_RENAMED);
  features.store.invalidate_tree_index_session(session_id);
  features.store.notify_task_tree_changed(session_id).await;
  let meta = response_metadata(&features.store, &meta).map_err(store_error)?;
  rename_response(&features.store, &meta)
}

fn rename_response(store: &Store, meta: &SessionMetadata) -> Result<Value, Response> {
  let mut detail = session_metadata_shown(store, meta);
  let object = detail.as_object_mut().expect("session metadata serializes to an object");
  object.insert(TASK_STATE.to_string(), json!("open"));
  if object.get(WORK_STATE).is_none_or(Value::is_null) {
    object.insert(WORK_STATE.to_string(), json!("idle"));
  }
  object.insert("archived".to_string(), json!(false));
  object.insert("ancestors".to_string(), json!([]));
  object.insert(PROMPT_RULES_FIELD.to_string(), json!({}));
  Ok(detail)
}

pub(crate) fn config(features: &FeatureContext) -> Result<Arc<CharlieBotConfig>, Response> {
  features
    .config
    .get()
    .map_err(|error| responses::internal_error("RuntimeError", error.to_string()))
}

/// `_resolve_requested_backend`: a configured id, a family-prefix alias (the first option of that type), or, when no
/// id was given, the fallback backend. A request that names no id and gives no fallback is refused with
/// `MISSING_BACKEND_OPTION`. Check the normalized id through `BackendsConfig`.
pub(crate) fn resolve_requested_backend(
  requested: Option<&str>,
  cfg: &CharlieBotConfig,
  registry: &RuntimeHooks,
  fallback_backend: Option<&str>,
) -> StoreResult<String> {
  if let Some(requested) = requested {
    let backend_id = match cfg.backends.check_backend_id(requested) {
      Ok(()) => requested.to_string(),
      Err(error) => {
        let family = registry.type_for_family_prefix(requested).and_then(|family_type| {
          cfg.backends.options.iter().find(|option| option.backend_type == family_type)
        });
        let Some(option) = family else {
          tracing::warn!(target: LOG_TARGET, requested, "invalid_backend_requested");
          return Err(StoreError::invalid(error));
        };
        tracing::info!(target: LOG_TARGET, requested, backend = %option.id, "using_requested_backend_family_match");
        option.id.clone()
      }
    };
    cfg.backends.check_backend_id(&backend_id).map_err(StoreError::invalid)?;
    tracing::info!(target: LOG_TARGET, backend = %backend_id, "using_requested_backend");
    return Ok(backend_id);
  }
  let fallback_backend =
    fallback_backend.ok_or_else(|| StoreError::invalid(MISSING_BACKEND_OPTION))?;
  cfg.backends.check_backend_id(fallback_backend).map_err(StoreError::invalid)?;
  tracing::info!(target: LOG_TARGET, fallback = fallback_backend, "using_fallback_backend");
  Ok(fallback_backend.to_string())
}

/// The repr of a list of strings, as the detail texts print it.
fn list_repr(items: &[&str]) -> String {
  let quoted: Vec<String> = items.iter().map(|item| text_repr::str_repr(item)).collect();
  format!("[{}]", quoted.join(", "))
}

/// The `SessionMetadata` response form, which `response_model=models.SessionMetadata` serializes. Like every API return
/// path it carries the live run backend and busy-since (`session_store.stamp_thinking_since`).
pub(crate) fn model_response(store: &Store, meta: &SessionMetadata) -> Response {
  let value = response_metadata(store, meta).map(|meta| session_metadata_shown(store, &meta));
  match value {
    Ok(value) => responses::json(StatusCode::OK, &value),
    Err(error) => store_error(error),
  }
}

#[cfg(test)]
mod tests;

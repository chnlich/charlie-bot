//! The five scheduled-task routes: list, create, update, run and delete.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{FromRef, Path, Request, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, put};
use charliebot_compat::extract::{self, ValidatedJson};
use charliebot_compat::responses;
use charliebot_compat::routing::{post_only, refuse_other_methods};
use charliebot_core::event_types;
use charliebot_services::caller_identity::CallerIdentity;
use charliebot_services::hooks::FeatureContext;
use charliebot_services::task_errors::task_http_error;
use charliebot_store::StoreError;
use serde_json::{Map, Value, json};

use crate::scheduler::CronScheduler;
use crate::{agent_binding, config, loader, scheduler};

/// The task collection: `GET` lists the tasks, `POST` creates one.
pub const TASKS_PATH: &str = "/api/cron/tasks";

/// The state of the cron routes: the scheduler, which holds the feature context and the task objects the handlers use.
#[derive(Clone)]
pub struct CronRouteState(pub Arc<CronScheduler>);

impl FromRef<CronRouteState> for Arc<FeatureContext> {
  fn from_ref(state: &CronRouteState) -> Self {
    Arc::clone(&state.0.tasks.features)
  }
}

/// The cron task routes: list and create at the collection, update and delete at one task, and a run path for one task.
pub fn routes(scheduler: &Arc<CronScheduler>) -> Router {
  Router::new()
    .route(TASKS_PATH, refuse_other_methods(get(list_tasks).post(create_task), "GET"))
    .route(
      "/api/cron/tasks/{name}",
      refuse_other_methods(put(update_task).delete(delete_task), "PUT"),
    )
    .route("/api/cron/tasks/{name}/run", post_only(run_task))
    .with_state(CronRouteState(Arc::clone(scheduler)))
}

/// The route patterns `routes` mounts. The registry's trailing-slash redirect matches a path against them.
pub const ROUTE_PATTERNS: &[&str] =
  &[TASKS_PATH, "/api/cron/tasks/{name}", "/api/cron/tasks/{name}/run"];

async fn list_tasks(State(features): State<Arc<FeatureContext>>) -> Response {
  let cfg = match features.config.get() {
    Ok(cfg) => cfg,
    Err(error) => return responses::internal_error("RuntimeError", error.to_string()),
  };
  let snapshot = match loader::load_snapshot(&features, &cfg) {
    Ok(snapshot) => snapshot,
    Err(error) => return responses::internal_error("OSError", error.to_string()),
  };
  let mut rows = Vec::with_capacity(snapshot.tasks.len() + snapshot.errors.len());
  for task in snapshot.tasks {
    match serde_json::to_value(task) {
      Ok(value) => rows.push(value),
      Err(error) => return responses::internal_error("TypeError", error.to_string()),
    }
  }
  for error in snapshot.errors {
    rows.push(json!({
      "name": error.name,
      "error": error.error,
      "broken": true,
      "path": error.path,
      "enabled": error.enabled,
    }));
  }
  responses::fast_json(StatusCode::OK, &Value::Array(rows))
}

async fn create_task(
  State(features): State<Arc<FeatureContext>>,
  caller: CallerIdentity,
  request: Request<Body>,
) -> Response {
  let (parts, body) = request.into_parts();
  let json = match extract::read_json(&parts.headers, body).await {
    Ok(json) => json,
    Err(response) => return *response,
  };
  let ValidatedJson(create) = match ValidatedJson::<config::CreateBody>::from_json(json) {
    Ok(create) => create,
    Err(response) => return *response,
  };
  let name = create.name.clone();
  if let Err(error) = validate_name(&name) {
    return responses::http_exception_with_detail(StatusCode::BAD_REQUEST, &error);
  }
  let cfg = match features.config.get() {
    Ok(cfg) => cfg,
    Err(error) => return responses::internal_error("RuntimeError", error.to_string()),
  };
  let requested_session = create.session_id.as_deref().filter(|value| !value.is_empty());
  if let CallerIdentity::Agent { claims } = &caller
    && let Err(response) =
      agent_binding::authorize_create(&features, &claims.session_id, requested_session).await
  {
    return response;
  }
  if !matches!(caller, CallerIdentity::Agent { .. })
    && let Some(session_id) = requested_session
  {
    match features.store.get_session(session_id).await {
      Ok(Some(_)) => {}
      Ok(None) => {
        let message = format!("session \"{session_id}\" does not exist");
        return responses::http_exception_with_detail(StatusCode::BAD_REQUEST, &message);
      }
      Err(error) => return responses::internal_error("RuntimeError", error.to_string()),
    }
  }
  let path = loader::cron_path(&cfg, &name);
  if path.exists() {
    return responses::http_exception_with_detail(
      StatusCode::CONFLICT,
      &format!("Task \"{name}\" already exists"),
    );
  }
  let mut body = create_file_body(&create);
  let repo = Arc::clone(&features.services.repo_root);
  let task = match loader::validate_body(
    &name,
    Value::Object(body.clone()),
    &repo,
    &crate::config::browser_login_hosts(&cfg),
  ) {
    Ok(task) => task,
    Err(error) => return responses::http_exception_with_detail(StatusCode::BAD_REQUEST, &error),
  };
  if let CallerIdentity::Agent { claims } = &caller
    && requested_session.is_none()
  {
    let session =
      match agent_binding::create_bound_session(&features, &claims.session_id, &task).await {
        Ok(session) => session,
        Err(response) => return response,
      };
    body.insert("session_id".to_string(), Value::String(session.id));
  }
  if let Err(error) = loader::ensure_cron_dir(&cfg) {
    return responses::internal_error("OSError", error.to_string());
  }
  if let Err(error) = write_yaml(&path, &Value::Object(body.clone())) {
    return responses::internal_error("OSError", error);
  }
  let mut result = Map::new();
  result.insert("name".to_string(), Value::String(name));
  result.extend(body);
  responses::fast_json(StatusCode::OK, &Value::Object(result))
}

async fn update_task(
  State(features): State<Arc<FeatureContext>>,
  State(route): State<CronRouteState>,
  caller: CallerIdentity,
  Path(name): Path<String>,
  request: Request<Body>,
) -> Response {
  if let Err(error) = validate_name(&name) {
    return responses::http_exception_with_detail(StatusCode::BAD_REQUEST, &error);
  }
  let (parts, body) = request.into_parts();
  let json = match extract::read_json(&parts.headers, body).await {
    Ok(json) => json,
    Err(response) => return *response,
  };
  let ValidatedJson(update) = match ValidatedJson::<config::UpdateBody>::from_json(json) {
    Ok(update) => update,
    Err(response) => return *response,
  };
  let cfg = match features.config.get() {
    Ok(cfg) => cfg,
    Err(error) => return responses::internal_error("RuntimeError", error.to_string()),
  };
  let path = loader::cron_path(&cfg, &name);
  if !path.exists() {
    return responses::http_exception_with_detail(
      StatusCode::NOT_FOUND,
      &format!("Task \"{name}\" not found"),
    );
  }
  let repo = Arc::clone(&features.services.repo_root);
  if let Err(error) =
    loader::load_file(&path, &name, &repo, &crate::config::browser_login_hosts(&cfg))
  {
    return responses::http_exception_with_detail(StatusCode::CONFLICT, &error);
  }
  let original = match read_yaml_mapping(&path) {
    Ok(value) => value,
    Err(error) => return responses::http_exception_with_detail(StatusCode::CONFLICT, &error),
  };
  let stored = original.get("session_id").and_then(Value::as_str).filter(|value| !value.is_empty());
  let requested =
    update.session_id.as_ref().and_then(|value| value.as_deref()).filter(|value| !value.is_empty());
  if let CallerIdentity::Agent { claims } = &caller
    && update.session_id.is_some()
    && stored != requested
    && let Err(response) =
      agent_binding::authorize_rebind(&features, &claims.session_id, stored, requested).await
  {
    return response;
  }
  let candidate = apply_update(original, &update);
  let candidate_task = match loader::validate_body(
    &name,
    Value::Object(candidate.clone()),
    &repo,
    &crate::config::browser_login_hosts(&cfg),
  ) {
    Ok(task) => task,
    Err(error) => return responses::http_exception_with_detail(StatusCode::BAD_REQUEST, &error),
  };
  if update.enabled == Some(true)
    && let Some(session_id) = candidate_task.session_id.as_deref()
  {
    let request_id = format!("cron-enable:{}", uuid::Uuid::new_v4());
    let sender = caller.claims().map(|claims| claims.session_id.as_str());
    if let Err(error) = route
      .0
      .tasks
      .dispatch
      .restore_chain_for_caller(session_id, &request_id, sender, "cron enable")
      .await
    {
      return restore_error(error);
    }
  }
  if let Err(error) = write_yaml(&path, &Value::Object(candidate.clone())) {
    return responses::internal_error("OSError", error);
  }
  responses::fast_json(StatusCode::OK, &Value::Object(candidate))
}

async fn delete_task(
  State(features): State<Arc<FeatureContext>>,
  Path(name): Path<String>,
) -> Response {
  if let Err(error) = validate_name(&name) {
    return responses::http_exception_with_detail(StatusCode::BAD_REQUEST, &error);
  }
  let cfg = match features.config.get() {
    Ok(cfg) => cfg,
    Err(error) => return responses::internal_error("RuntimeError", error.to_string()),
  };
  let path = loader::cron_path(&cfg, &name);
  if !path.exists() {
    return responses::http_exception_with_detail(
      StatusCode::NOT_FOUND,
      &format!("Task \"{name}\" not found"),
    );
  }
  match std::fs::remove_file(path) {
    Ok(()) => responses::fast_json(StatusCode::OK, &json!({"ok": true})),
    Err(error) => responses::internal_error("OSError", error.to_string()),
  }
}

async fn run_task(
  State(features): State<Arc<FeatureContext>>,
  State(route): State<CronRouteState>,
  caller: CallerIdentity,
  Path(name): Path<String>,
) -> Response {
  if let CallerIdentity::Agent { claims } = &caller
    && let Err(response) =
      agent_binding::authorize_run_now(&features, &claims.session_id, &name).await
  {
    return response;
  }
  match scheduler::run_task_now(&route.0, &name).await {
    Ok(result) => responses::fast_json(
      StatusCode::ACCEPTED,
      &json!({"type":event_types::TASK_TRIGGERED, "task":name, "session_id":result.session_id,
        "thread_id":result.thread_id}),
    ),
    Err(scheduler::RunError::Missing(name)) => responses::http_exception_with_detail(
      StatusCode::NOT_FOUND,
      &format!("No scheduled task named '{name}'"),
    ),
    Err(scheduler::RunError::RoundInFlight { task, round }) => {
      responses::http_exception_with_detail(
        StatusCode::CONFLICT,
        &format!("scheduled task '{task}' has a round still running in session '{round}'"),
      )
    }
    Err(scheduler::RunError::HandlerInFlight { task, firing }) => {
      responses::http_exception_with_detail(
        StatusCode::CONFLICT,
        &format!("scheduled task '{task}' has a handler run for {firing} still running"),
      )
    }
    Err(scheduler::RunError::Failed(error)) => responses::internal_error("RuntimeError", error),
  }
}

/// The answer to a failed restore of a task's bound session: the send path's refusal, or an internal error. Only the
/// refusal reaches a caller; the other errors keep their answer.
fn restore_error(error: StoreError) -> Response {
  match error {
    StoreError::Archived(_) | StoreError::ArchivedRefusal(_) => task_http_error(error),
    error => responses::internal_error("RuntimeError", error.to_string()),
  }
}

/// The task file a create writes: the body's keys, with the defaults a create fills in.
fn create_file_body(create: &config::CreateBody) -> Map<String, Value> {
  let Value::Object(mut body) = serde_json::to_value(create).expect("a create body serializes")
  else {
    unreachable!("a struct serializes to a JSON object")
  };
  body.retain(|_, value| !value.is_null());
  body
    .entry("timezone".to_string())
    .or_insert_with(|| Value::String(charliebot_core::instance_zone::current().to_string()));
  body.entry("enabled".to_string()).or_insert(Value::Bool(true));
  body.entry("allow_failure".to_string()).or_insert(Value::Bool(false));
  body
}

/// The task file with the PATCH body applied. A `repo` of "" clears the repo, and a `session_id` that is null or ""
/// clears the binding.
fn apply_update(mut task: Map<String, Value>, request: &config::UpdateBody) -> Map<String, Value> {
  let sent = [
    ("cron", request.cron.clone().map(Value::from)),
    ("prompt_file", request.prompt_file.clone().map(Value::from)),
    ("timezone", request.timezone.clone().map(Value::from)),
    ("enabled", request.enabled.map(Value::from)),
    ("allow_failure", request.allow_failure.map(Value::from)),
  ];
  for (key, value) in sent {
    if let Some(value) = value {
      task.insert(key.to_string(), value);
    }
  }
  if let Some(repo) = &request.repo {
    task.insert(
      "repo".to_string(),
      if repo.is_empty() { Value::Null } else { Value::from(repo.as_str()) },
    );
  }
  if let Some(session_id) = &request.session_id {
    match session_id.as_deref().filter(|value| !value.is_empty()) {
      Some(value) => task.insert("session_id".to_string(), Value::from(value)),
      None => task.remove("session_id"),
    };
  }
  task
}

fn validate_name(name: &str) -> Result<(), String> {
  if loader::valid_name(name) { Ok(()) } else { Err(format!("invalid cron name: {name:?}")) }
}

fn read_yaml_mapping(path: &std::path::Path) -> Result<Map<String, Value>, String> {
  loader::read_task_file(path).map_err(|error| error.message_without_path())
}

fn write_yaml(path: &std::path::Path, value: &Value) -> Result<(), String> {
  loader::write_task_file(path, value).map_err(|error| match error {
    loader::TaskFileWriteError::Encode(error) => error.to_string(),
    loader::TaskFileWriteError::Write(error) => format!("{}: {error}", path.display()),
  })
}

#[cfg(test)]
mod tests;

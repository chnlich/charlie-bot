//! The five scheduled-task routes: list, create, update, run and delete.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, put};
use charliebot_compat::request_body::{self, RequestBody};
use charliebot_compat::responses;
use charliebot_compat::routing::{post_only, refuse_other_methods};
use charliebot_core::event_types;
use charliebot_core::repo_root::RepoRoot;
use charliebot_registry::caller::CallerIdentity;
use charliebot_registry::colleague_gate::refuse_colleague_work;
use charliebot_registry::context::FeatureContext;
use serde_json::{Map, Value, json};

use crate::{agent_binding, config, loader, scheduler};

/// The task collection: `GET` lists the tasks, `POST` creates one.
pub const TASKS_PATH: &str = "/api/cron/tasks";

/// The cron task routes: list and create at the collection, update and delete at one task, and a run path for one task.
pub fn routes(features: &Arc<FeatureContext>) -> Router {
  Router::new()
    .route(TASKS_PATH, refuse_other_methods(get(list_tasks).post(create_task), "GET"))
    .route("/api/cron/tasks/{name}", refuse_other_methods(put(update_task).delete(delete_task), "PUT"))
    .route("/api/cron/tasks/{name}/run", post_only(run_task))
    .with_state(Arc::clone(features))
}

/// The route patterns `routes` mounts. The registry's trailing-slash redirect matches a path against them.
pub const ROUTE_PATTERNS: &[&str] = &[TASKS_PATH, "/api/cron/tasks/{name}", "/api/cron/tasks/{name}/run"];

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
  let body = match request_body::read(&parts.headers, body).await {
    Ok(body) => body,
    Err(response) => return *response,
  };
  if let Some(refusal) = refuse_colleague_work(&features, &caller).await {
    return refusal;
  }
  let values = match body.validate(&config::CREATE_MODEL) {
    Ok(Some(Value::Object(values))) => values,
    Ok(_) => return internal_error("ValueError", "create body did not validate as an object"),
    Err(response) => return *response,
  };
  let name = values.get("name").and_then(Value::as_str).expect("the model requires a string name").to_string();
  if let Err(error) = validate_name(&name) {
    return responses::http_exception_with_detail(StatusCode::BAD_REQUEST, &error);
  }
  let cfg = match features.config.get() {
    Ok(cfg) => cfg,
    Err(error) => return responses::internal_error("RuntimeError", error.to_string()),
  };
  let requested_session = values.get("session_id").and_then(Value::as_str).filter(|value| !value.is_empty());
  if let CallerIdentity::Agent { claims } = &caller
    && let Err(response) = agent_binding::authorize_create(&features, &claims.session_id, requested_session).await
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
    return responses::http_exception_with_detail(StatusCode::CONFLICT, &format!("Task \"{name}\" already exists"));
  }
  let mut body = create_file_body(&values);
  let repo = match features.startup.require::<RepoRoot>() {
    Ok(repo) => repo,
    Err(error) => return responses::internal_error("RuntimeError", error.to_string()),
  };
  let task = match loader::validate_body(
    &name,
    Value::Object(body.clone()),
    repo.path(),
    &crate::config::browser_login_hosts(&cfg),
  ) {
    Ok(task) => task,
    Err(error) => return responses::http_exception_with_detail(StatusCode::BAD_REQUEST, &error),
  };
  if let CallerIdentity::Agent { claims } = &caller
    && requested_session.is_none()
  {
    let session = match agent_binding::create_bound_session(&features, &claims.session_id, &task).await {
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
  caller: CallerIdentity,
  Path(name): Path<String>,
  request: Request<Body>,
) -> Response {
  if let Err(error) = validate_name(&name) {
    return responses::http_exception_with_detail(StatusCode::BAD_REQUEST, &error);
  }
  let (parts, body) = request.into_parts();
  let (body, null_bool_fields) = match request_body::read(&parts.headers, body).await {
    Ok(RequestBody::Json(mut value)) => {
      let mut nulls = Vec::new();
      if let Some(object) = value.as_object_mut() {
        for field in ["enabled", "allow_failure"] {
          if object.get(field) == Some(&Value::Null) {
            nulls.push(field);
            object.insert(field.to_string(), Value::Bool(false));
          }
        }
      }
      (RequestBody::Json(value), nulls)
    }
    Ok(body) => (body, Vec::new()),
    Err(response) => return *response,
  };
  if let Some(refusal) = refuse_colleague_work(&features, &caller).await {
    return refusal;
  }
  let mut values = match body.validate(&config::UPDATE_MODEL) {
    Ok(Some(Value::Object(values))) => values,
    Ok(_) => return internal_error("ValueError", "update body did not validate as an object"),
    Err(response) => return *response,
  };
  for field in null_bool_fields {
    values.remove(field);
  }
  let cfg = match features.config.get() {
    Ok(cfg) => cfg,
    Err(error) => return responses::internal_error("RuntimeError", error.to_string()),
  };
  let path = loader::cron_path(&cfg, &name);
  if !path.exists() {
    return responses::http_exception_with_detail(StatusCode::NOT_FOUND, &format!("Task \"{name}\" not found"));
  }
  let repo = match features.startup.require::<RepoRoot>() {
    Ok(repo) => repo,
    Err(error) => return responses::internal_error("RuntimeError", error.to_string()),
  };
  if let Err(error) = loader::load_file(&path, &name, repo.path(), &crate::config::browser_login_hosts(&cfg)) {
    return responses::http_exception_with_detail(StatusCode::CONFLICT, &error);
  }
  let original = match read_yaml_mapping(&path) {
    Ok(value) => value,
    Err(error) => return responses::http_exception_with_detail(StatusCode::CONFLICT, &error),
  };
  let stored = original.get("session_id").and_then(Value::as_str).filter(|value| !value.is_empty());
  let requested = values.get("session_id").and_then(Value::as_str).filter(|value| !value.is_empty());
  if let CallerIdentity::Agent { claims } = &caller
    && values.contains_key("session_id")
    && stored != requested
    && let Err(response) = agent_binding::authorize_rebind(&features, &claims.session_id, stored, requested).await
  {
    return response;
  }
  let candidate = apply_update(original, &values);
  let candidate_task = match loader::validate_body(
    &name,
    Value::Object(candidate.clone()),
    repo.path(),
    &crate::config::browser_login_hosts(&cfg),
  ) {
    Ok(task) => task,
    Err(error) => return responses::http_exception_with_detail(StatusCode::BAD_REQUEST, &error),
  };
  if values.get("enabled") == Some(&Value::Bool(true))
    && let Some(session_id) = candidate_task.session_id.as_deref()
  {
    match features.store.task_state(session_id) {
      Ok(state) if state != "open" => {
        match features.startup.require::<charliebot_tasks::completion::TaskCompletion>() {
          Ok(completion) => {
            let request_id = format!("cron-enable:{}", uuid::Uuid::new_v4());
            if let Err(error) = completion.restore_chain(session_id, &request_id, "cron enable").await {
              return responses::internal_error("RuntimeError", error.to_string());
            }
          }
          Err(error) => return responses::internal_error("RuntimeError", error.to_string()),
        }
      }
      Ok(_) => {}
      Err(error) => return responses::internal_error("RuntimeError", error.to_string()),
    }
  }
  if let Err(error) = write_yaml(&path, &Value::Object(candidate.clone())) {
    return responses::internal_error("OSError", error);
  }
  responses::fast_json(StatusCode::OK, &Value::Object(candidate))
}

async fn delete_task(State(features): State<Arc<FeatureContext>>, Path(name): Path<String>) -> Response {
  if let Err(error) = validate_name(&name) {
    return responses::http_exception_with_detail(StatusCode::BAD_REQUEST, &error);
  }
  let cfg = match features.config.get() {
    Ok(cfg) => cfg,
    Err(error) => return responses::internal_error("RuntimeError", error.to_string()),
  };
  let path = loader::cron_path(&cfg, &name);
  if !path.exists() {
    return responses::http_exception_with_detail(StatusCode::NOT_FOUND, &format!("Task \"{name}\" not found"));
  }
  match std::fs::remove_file(path) {
    Ok(()) => responses::fast_json(StatusCode::OK, &json!({"ok": true})),
    Err(error) => responses::internal_error("OSError", error.to_string()),
  }
}

async fn run_task(
  State(features): State<Arc<FeatureContext>>,
  caller: CallerIdentity,
  Path(name): Path<String>,
) -> Response {
  if let Some(refusal) = refuse_colleague_work(&features, &caller).await {
    return refusal;
  }
  match scheduler::run_task_now(&features, &name).await {
    Ok(result) => responses::fast_json(
      StatusCode::ACCEPTED,
      &json!({"type":event_types::TASK_TRIGGERED, "task":name, "session_id":result.session_id,
        "thread_id":result.thread_id}),
    ),
    Err(scheduler::RunError::Unavailable) => {
      responses::http_exception_with_detail(StatusCode::SERVICE_UNAVAILABLE, "Scheduler not available")
    }
    Err(scheduler::RunError::Missing(name)) => {
      responses::http_exception_with_detail(StatusCode::NOT_FOUND, &format!("No scheduled task named '{name}'"))
    }
    Err(scheduler::RunError::RoundInFlight { task, round }) => responses::http_exception_with_detail(
      StatusCode::CONFLICT,
      &format!("scheduled task '{task}' has a round still running in session '{round}'"),
    ),
    Err(scheduler::RunError::Failed(error)) => responses::internal_error("RuntimeError", error),
  }
}

fn create_file_body(values: &Map<String, Value>) -> Map<String, Value> {
  let mut body = Map::new();
  for (key, value) in values {
    if key != "name" && (!value.is_null() || matches!(key.as_str(), "cron" | "enabled")) {
      body.insert(key.clone(), value.clone());
    }
  }
  body.entry("timezone".to_string()).or_insert_with(|| Value::String(config::DEFAULT_TIMEZONE.to_string()));
  body.entry("enabled".to_string()).or_insert(Value::Bool(true));
  body.entry("allow_failure".to_string()).or_insert(Value::Bool(false));
  body
}

fn apply_update(mut task: Map<String, Value>, request: &Map<String, Value>) -> Map<String, Value> {
  for key in ["cron", "prompt_file", "timezone", "enabled", "allow_failure"] {
    if let Some(value) = request.get(key).filter(|value| !value.is_null()) {
      task.insert(key.to_string(), value.clone());
    }
  }
  if let Some(value) = request.get("repo").filter(|value| !value.is_null()) {
    task.insert("repo".to_string(), if value.as_str() == Some("") { Value::Null } else { value.clone() });
  }
  if let Some(value) = request.get("session_id") {
    if value.as_str().is_some_and(|value| !value.is_empty()) {
      task.insert("session_id".to_string(), value.clone());
    } else {
      task.remove("session_id");
    }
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

fn internal_error(kind: &str, message: &str) -> Response {
  responses::internal_error(kind, message.to_string())
}

#[cfg(test)]
mod tests {
  use std::path::Path;
  use std::sync::Arc;

  use axum::body::{Body, to_bytes};
  use axum::http::{Request, StatusCode, header};
  use charliebot_core::config::CREDENTIALS_FILENAME;
  use charliebot_core::event_types;
  use charliebot_core::run_token::{self, RunTokenClaims};
  use charliebot_registry::context::FeatureContext;
  use charliebot_registry::route_claims::RouteClaims;
  use charliebot_store::metadata::{
    LAST_RUN_STATUS, LAST_SCHEDULED_RUN, SCHEDULED_TASK, SessionMetadata, TASK_SCHEDULE_SLOTS, TaskProfile,
  };
  use charliebot_store::{CreateTask, RunKind, RunRecord, TaskCaller};
  use serde_json::{Map, Value, json};
  use tower::ServiceExt;

  use super::{ROUTE_PATTERNS, routes};
  use crate::agent_binding::{BINDING_SCOPE_REFUSAL, MANAGER_REFUSAL};

  #[test]
  fn matches_claims_the_task_routes_and_refuses_empty_or_extra_segments() {
    let claimed = ["/api/cron/tasks", "/api/cron/tasks/n", "/api/cron/tasks/n/run"];
    let refused = [
      "/api/cron/tasks/",
      "/api/cron/tasks//run",
      "/api/cron/tasks/n/",
      "/api/cron/tasks/n/run/",
      "/api/cron/tasks/n/other",
      "/api/cron/tasks/n/run/x",
    ];
    let route_claims = RouteClaims::new(ROUTE_PATTERNS).expect("the route patterns are distinct");
    for path in claimed {
      assert!(route_claims.claims(path), "{path} should be claimed");
    }
    for path in refused {
      assert!(!route_claims.claims(path), "{path} should not be claimed");
    }
  }
  use crate::scheduler::CronScheduler;
  use crate::test_support::{
    child_manager, feature_context, feature_context_with_login_hosts, manager, write_prompted_task,
  };

  async fn send(router: &axum::Router, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
    send_as(router, method, path, body, None).await
  }

  /// One request whose bearer token, when given, is the caller's credential.
  async fn send_as(
    router: &axum::Router,
    method: &str,
    path: &str,
    body: Value,
    bearer: Option<&str>,
  ) -> (StatusCode, Value) {
    let mut request = Request::builder().method(method).uri(path).header(header::CONTENT_TYPE, "application/json");
    if let Some(bearer) = bearer {
      request = request.header(header::AUTHORIZATION, format!("Bearer {bearer}"));
    }
    let response =
      router.clone().oneshot(request.body(Body::from(serde_json::to_vec(&body).unwrap())).unwrap()).await.unwrap();
    let status = response.status();
    let failure = response
      .extensions()
      .get::<charliebot_compat::responses::Failure>()
      .map(|failure| format!("{}: {}", failure.kind, failure.detail));
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body = serde_json::from_slice(&bytes).unwrap_or_else(|error| {
      panic!("{method} {path} returned non-JSON body for HTTP {status}: {error}; failure={failure:?}; body={bytes:?}")
    });
    (status, body)
  }

  #[tokio::test]
  async fn create_update_list_and_delete_use_cron_yaml_files() {
    let (home, features) = feature_context();
    let prompt = home.path().join("synthetic-prompt.md");
    std::fs::write(&prompt, "Synthetic scheduled prompt\n").unwrap();
    let router = routes(&features);
    let (status, created) = send(
      &router,
      "POST",
      "/api/cron/tasks",
      json!({
        "name": "synthetic-task",
        "cron": "0 8 * * *",
        "prompt_file": prompt,
        "backend": "synthetic",
        "project": "synthetic-project",
        "improve_host": "remote-test-host",
        "ignored": "discarded",
      }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(created.get("backend").is_none(), "the create API takes no backend");
    assert!(created.get("project").is_none(), "the create API takes no project");
    assert!(created.get("improve_host").is_none());

    let (status, listed) = send(&router, "GET", "/api/cron/tasks", json!(null)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed[0]["name"], "synthetic-task");
    assert_eq!(listed[0]["prompt"].as_str().map(str::trim), Some("Synthetic scheduled prompt"));
    assert!(listed[0].get("improve_host").is_none());

    let (status, updated) = send(
      &router,
      "PUT",
      "/api/cron/tasks/synthetic-task",
      json!({"backend": "synthetic", "enabled": false, "project": "x"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(updated.get("backend").is_none());
    assert!(updated.get("project").is_none());
    assert_eq!(updated["enabled"], false);
    let path = home.path().join("config.d/cron.d/synthetic-task.yaml");
    let persisted = serde_yaml::from_str::<serde_yaml::Value>(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert!(persisted.get("backend").is_none());
    assert!(persisted.get("project").is_none());
    assert_eq!(persisted.get("enabled").and_then(serde_yaml::Value::as_bool), Some(false));

    let (status, deleted) = send(&router, "DELETE", "/api/cron/tasks/synthetic-task", json!(null)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(deleted["ok"], true);
    assert!(!path.exists());
  }

  #[tokio::test]
  async fn list_shows_the_file_host_and_update_preserves_it() {
    let (home, features) = feature_context_with_login_hosts(&["remote-test-host"]);
    let path =
      write_prompted_task(home.path(), "hosted-task", &json!({"cron":"0 8 * * *", "improve_host":"remote-test-host"}));
    let router = routes(&features);

    let (status, listed) = send(&router, "GET", "/api/cron/tasks", json!(null)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed[0]["name"], "hosted-task");
    assert_eq!(listed[0]["improve_host"], "remote-test-host");

    let (status, updated) =
      send(&router, "PUT", "/api/cron/tasks/hosted-task", json!({"enabled": false, "improve_host": "host9"})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["enabled"], false);
    assert_eq!(updated["improve_host"], "remote-test-host");
    let persisted = serde_yaml::from_str::<serde_yaml::Value>(&std::fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(persisted["improve_host"].as_str(), Some("remote-test-host"));
  }

  #[tokio::test]
  async fn delete_unlinks_the_yaml_and_keeps_the_bound_node_history() {
    let (home, features) = feature_context();
    let node = manager(&features, "synthetic-cron-node").await.unwrap();
    features.store.persist_and_broadcast(&node.id, json!({"type": "synthetic_history", "text": "kept"})).await.unwrap();
    let prompt = home.path().join("synthetic-prompt.md");
    std::fs::write(&prompt, "Synthetic prompt\n").unwrap();
    let path = home.path().join("config.d/cron.d/synthetic-task.yaml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
      &path,
      crate::yaml::dump(&json!({
        "cron": "0 8 * * *",
        "prompt_file": prompt,
        "session_id": node.id,
      }))
      .unwrap(),
    )
    .unwrap();

    let (status, _) = send(&routes(&features), "DELETE", "/api/cron/tasks/synthetic-task", json!(null)).await;

    assert_eq!(status, StatusCode::OK);
    assert!(features.store.get_session(&node.id).await.unwrap().is_some());
    assert_eq!(features.store.task_state(&node.id).unwrap(), "open");
    assert_eq!(
      features.store.get_session(&node.id).await.unwrap().unwrap().status,
      charliebot_store::metadata::SessionStatus::Active
    );
    let events = features.store.load_chat_events_sync(&node.id).unwrap();
    assert!(events.iter().any(|event| event["type"].as_str() == Some("synthetic_history")));
    assert!(!path.exists());
  }

  #[tokio::test]
  async fn manual_handler_run_auto_binds_once_and_records_the_result() {
    let (home, features) = feature_context();
    features.startup.insert(CronScheduler::new(Arc::clone(&features))).unwrap();
    let path = home.path().join("config.d/cron.d/synthetic-handler.yaml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, crate::yaml::dump(&json!({"cron": "0 8 * * *", "handler": "synthetic_handler"})).unwrap())
      .unwrap();

    let (status, result) = send(&routes(&features), "POST", "/api/cron/tasks/synthetic-handler/run", json!(null)).await;

    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(result["type"], event_types::TASK_TRIGGERED);
    assert_eq!(result["thread_id"], Value::Null);
    let bound = serde_yaml::from_str::<serde_yaml::Value>(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let session_id = bound.get("session_id").and_then(serde_yaml::Value::as_str).unwrap();
    let meta = features.store.get_session(session_id).await.unwrap().unwrap();
    assert_eq!(meta.profile, charliebot_store::metadata::TaskProfile::Manager);
    assert_eq!(meta.extra.get(SCHEDULED_TASK), Some(&Value::Null));
    let entry = &meta.extra[TASK_SCHEDULE_SLOTS]["synthetic-handler"];
    assert!(entry[LAST_SCHEDULED_RUN].as_str().is_some());
    assert_eq!(entry[LAST_RUN_STATUS].as_str(), Some("success"));
    let events = features.store.load_chat_events_sync(session_id).unwrap();
    assert!(events.iter().any(|event| event["type"].as_str() == Some(charliebot_core::event_types::HANDLER_RESULT)));
    let projection = features.store.get_message_projection(session_id).unwrap();
    assert!(projection.is_some());
  }

  #[tokio::test]
  async fn enabling_a_bound_archived_node_restores_it_with_the_cron_enable_reason() {
    use charliebot_registry::caller::CallerIdentity;

    let (home, features) = feature_context();
    let node = manager(&features, "synthetic-restore-bound-node").await.unwrap();
    features.startup.insert(charliebot_tasks::completion::TaskCompletion::new(Arc::clone(&features))).unwrap();
    let completion = features.startup.require::<charliebot_tasks::completion::TaskCompletion>().unwrap();
    let sequence_completion: Arc<dyn charliebot_registry::sequence::SequenceCompletion> = completion.clone();
    let run_completion: Arc<dyn charliebot_tasks::dispatch::RunFinishedCompletion> = completion.clone();
    features
      .startup
      .insert(charliebot_tasks::dispatch::Dispatcher::new(
        Arc::clone(&features.store),
        Arc::clone(&features),
        sequence_completion,
        run_completion,
      ))
      .unwrap();
    completion
      .cancel_task(&node.id, "synthetic-archive", "synthetic archive", &CallerIdentity::Operator { session_id: None })
      .await
      .unwrap();
    features.store.archive_session(&node.id).await.unwrap();
    let path = home.path().join("config.d/cron.d/synthetic-task.yaml");
    std::fs::write(
      &path,
      crate::yaml::dump(&json!({
        "cron": "0 8 * * *",
        "handler": "synthetic_handler",
        "session_id": node.id,
        "enabled": false,
      }))
      .unwrap(),
    )
    .unwrap();

    let (status, enabled) =
      send(&routes(&features), "PUT", "/api/cron/tasks/synthetic-task", json!({"enabled": true})).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(enabled["enabled"], true);
    assert_eq!(features.store.task_state(&node.id).unwrap(), "open");
    let reopened = features.store.load_all_facts(&node.id).unwrap();
    let reasons = reopened
      .iter()
      .filter(|event| event["type"].as_str() == Some(event_types::TASK_REOPENED))
      .map(|event| event["reason"].as_str().unwrap())
      .collect::<Vec<_>>();
    assert_eq!(reasons, ["cron enable"]);
  }

  #[tokio::test]
  async fn task_listing_keeps_the_binding_and_mode_fields_used_by_clients() {
    let (home, features) = feature_context();
    let path = home.path().join("config.d/cron.d/synthetic-task.yaml");
    std::fs::write(
      &path,
      crate::yaml::dump(&json!({
        "cron": "0 8 * * *",
        "handler": "synthetic_handler",
        "session_id": "synthetic-bound-node",
        "mode": "worker",
        "allow_failure": true,
        "enabled": false,
      }))
      .unwrap(),
    )
    .unwrap();

    let (status, listed) = send(&routes(&features), "GET", "/api/cron/tasks", json!(null)).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed[0]["session_id"], "synthetic-bound-node");
    assert_eq!(listed[0]["mode"], "worker");
    assert_eq!(listed[0]["allow_failure"], true);
    assert_eq!(listed[0]["enabled"], false);
  }

  const ACCESS_KEY: &str = "synthetic-access-key";

  /// A feature context whose credentials hold `ACCESS_KEY`, the key that signs the run tokens the tests send.
  fn keyed_context() -> (tempfile::TempDir, Arc<FeatureContext>) {
    let (home, features) = feature_context();
    std::fs::write(home.path().join(CREDENTIALS_FILENAME), format!("charliebot:\n  access_key: {ACCESS_KEY}\n"))
      .unwrap();
    (home, features)
  }

  /// The signed run token of one launched run of `session_id`: the credential an agent sends.
  async fn agent_token(features: &FeatureContext, session_id: &str) -> String {
    let run_id = format!("run-{session_id}");
    let record = RunRecord {
      id: run_id.clone(),
      session_id: session_id.to_string(),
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
      sequence_ref: None,
      raw_log_ref: None,
      events_ref: None,
      result_ref: None,
      claimed_at: None,
    };
    let guard = features.store.control_lock().await;
    features.store.register_run_locked(&guard, session_id, record, Some("synthetic cron run")).await.unwrap();
    drop(guard);
    features.store.record_launch(session_id, &run_id, 424242, "12345").await.unwrap();
    let claims = RunTokenClaims { session_id: session_id.to_string(), run_id, agent: "synthetic-agent".to_string() };
    run_token::sign_run_token(&claims, ACCESS_KEY).unwrap()
  }

  /// A worker session under `parent_id`, the shape a worker agent's run holds.
  async fn worker(features: &FeatureContext, parent_id: &str, request_id: &str) -> SessionMetadata {
    features
      .store
      .create_task(
        CreateTask {
          request_id: request_id.to_string(),
          task_parent_id: Some(parent_id.to_string()),
          profile: TaskProfile::Worker,
          task: None,
          name: Some("Synthetic cron worker".to_string()),
          backend: Some("synthetic".to_string()),
          group: None,
          session_id: None,
        },
        TaskCaller::Operator,
        Map::new(),
      )
      .await
      .unwrap()
  }

  fn create_body(name: &str, prompt: &Path, session_id: Option<&str>) -> Value {
    let mut body = json!({"name": name, "cron": "0 8 * * *", "prompt_file": prompt});
    if let Some(session_id) = session_id {
      body["session_id"] = json!(session_id);
    }
    body
  }

  #[tokio::test]
  async fn an_agent_manager_creates_a_task_whose_bound_session_is_its_child() {
    let (home, features) = keyed_context();
    let caller = manager(&features, "cron-agent-caller").await.unwrap();
    let token = agent_token(&features, &caller.id).await;
    let prompt = home.path().join("synthetic-prompt.md");
    std::fs::write(&prompt, "Synthetic scheduled prompt\n").unwrap();
    let path = home.path().join("config.d/cron.d/synthetic-task.yaml");

    let (status, created) = send_as(
      &routes(&features),
      "POST",
      "/api/cron/tasks",
      create_body("synthetic-task", &prompt, None),
      Some(&token),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    let session_id = created["session_id"].as_str().unwrap();
    let node = features.store.get_session(session_id).await.unwrap().unwrap();
    assert_eq!(node.task_parent_id.as_deref(), Some(caller.id.as_str()));
    assert_eq!(node.profile, TaskProfile::Manager);
    let expected_backend = features.config.get().unwrap().backends.new_session_backend().unwrap();
    assert_eq!(node.backend, expected_backend);
    assert_eq!(node.group.as_deref(), None);
    let persisted = serde_yaml::from_str::<serde_yaml::Value>(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(persisted.get("session_id").and_then(serde_yaml::Value::as_str), Some(session_id));
  }

  /// A colleague gate that refuses every agent caller's work request, so the route guard alone decides each entry.
  struct RefuseAgentWork;

  impl charliebot_registry::colleague_gate::ColleagueGate for RefuseAgentWork {
    fn run_read_only<'a>(
      &'a self,
      _features: &'a charliebot_registry::FeatureContext,
      _session_id: &'a str,
      _run_id: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> {
      Box::pin(async { false })
    }

    fn refuse_agent_work<'a>(
      &'a self,
      _features: &'a FeatureContext,
      _caller: &'a charliebot_registry::caller::CallerIdentity,
    ) -> futures_util::future::BoxFuture<'a, Option<&'static str>> {
      Box::pin(async { Some("refused: synthetic colleague thread") })
    }

    fn admits_wake<'a>(
      &'a self,
      _features: &'a FeatureContext,
      _session_id: &'a str,
      _label: &'a str,
    ) -> futures_util::future::BoxFuture<'a, bool> {
      Box::pin(async { true })
    }
  }

  #[tokio::test]
  async fn cron_work_entries_refuse_a_colleague_run_with_403() {
    let (home, features) = keyed_context();
    let caller = manager(&features, "cron-colleague-caller").await.unwrap();
    let token = agent_token(&features, &caller.id).await;
    let prompt = home.path().join("synthetic-prompt.md");
    std::fs::write(&prompt, "Synthetic scheduled prompt\n").unwrap();
    let gate: Arc<dyn charliebot_registry::colleague_gate::ColleagueGate> = Arc::new(RefuseAgentWork);
    features.startup.insert(gate).expect("the colleague gate inserts once");
    let router = routes(&features);
    let body = create_body("colleague-create", &prompt, Some(caller.id.as_str()));
    let entries = [
      ("POST", "/api/cron/tasks", body.clone()),
      ("PUT", "/api/cron/tasks/colleague-update", body),
      ("POST", "/api/cron/tasks/colleague-run/run", json!({})),
    ];
    for (method, path, body) in entries {
      let (status, refusal) = send_as(&router, method, path, body, Some(&token)).await;
      assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}");
      assert_eq!(refusal["detail"], "refused: synthetic colleague thread", "{method} {path}");
    }
  }

  #[tokio::test]
  async fn an_agent_binds_a_new_task_only_to_its_own_session_or_below() {
    let (home, features) = keyed_context();
    let caller = manager(&features, "cron-bind-caller").await.unwrap();
    let child = child_manager(&features, &caller.id, "cron-bind-child").await.unwrap();
    let outside = manager(&features, "cron-bind-outside").await.unwrap();
    let worker = worker(&features, &caller.id, "cron-bind-worker").await;
    let caller_token = agent_token(&features, &caller.id).await;
    let worker_token = agent_token(&features, &worker.id).await;
    let prompt = home.path().join("synthetic-prompt.md");
    std::fs::write(&prompt, "Synthetic scheduled prompt\n").unwrap();
    let router = routes(&features);

    let refused = [
      (
        create_body("refused-outside", &prompt, Some(outside.id.as_str())),
        caller_token.as_str(),
        BINDING_SCOPE_REFUSAL,
      ),
      (create_body("refused-worker-unbound", &prompt, None), worker_token.as_str(), MANAGER_REFUSAL),
      (create_body("refused-worker-bound", &prompt, Some(child.id.as_str())), worker_token.as_str(), MANAGER_REFUSAL),
    ];
    for (body, token, rule) in refused {
      let path = home.path().join(format!("config.d/cron.d/{}.yaml", body["name"].as_str().unwrap()));
      let (status, response) = send_as(&router, "POST", "/api/cron/tasks", body, Some(token)).await;
      assert_eq!(status, StatusCode::FORBIDDEN);
      assert_eq!(response["detail"], rule);
      assert!(!path.exists());
    }

    for (name, session_id) in [("bound-child-task", &child.id), ("bound-self-task", &caller.id)] {
      let body = create_body(name, &prompt, Some(session_id.as_str()));
      let (status, created) = send_as(&router, "POST", "/api/cron/tasks", body, Some(&caller_token)).await;
      assert_eq!(status, StatusCode::OK);
      assert_eq!(created["session_id"], json!(session_id));
    }
  }

  #[tokio::test]
  async fn an_agent_rebinds_a_task_only_within_its_subtree() {
    let (home, features) = keyed_context();
    let caller = manager(&features, "cron-rebind-caller").await.unwrap();
    let child = child_manager(&features, &caller.id, "cron-rebind-child").await.unwrap();
    let outside = manager(&features, "cron-rebind-outside").await.unwrap();
    let worker = worker(&features, &caller.id, "cron-rebind-worker").await;
    let caller_token = agent_token(&features, &caller.id).await;
    let worker_token = agent_token(&features, &worker.id).await;
    let router = routes(&features);
    write_prompted_task(home.path(), "inside-task", &json!({"cron": "0 8 * * *", "session_id": child.id}));
    write_prompted_task(home.path(), "outside-task", &json!({"cron": "0 8 * * *", "session_id": outside.id}));

    let refused = [
      ("inside-task", json!({"session_id": outside.id}), caller_token.as_str(), BINDING_SCOPE_REFUSAL),
      ("inside-task", json!({"session_id": null}), caller_token.as_str(), BINDING_SCOPE_REFUSAL),
      ("inside-task", json!({"session_id": "ghost-session"}), caller_token.as_str(), BINDING_SCOPE_REFUSAL),
      ("inside-task", json!({"session_id": caller.id}), worker_token.as_str(), MANAGER_REFUSAL),
      ("outside-task", json!({"session_id": child.id}), caller_token.as_str(), BINDING_SCOPE_REFUSAL),
    ];
    for (name, body, token, rule) in refused {
      let path = home.path().join(format!("config.d/cron.d/{name}.yaml"));
      let before = std::fs::read_to_string(&path).unwrap();
      let (status, response) = send_as(&router, "PUT", &format!("/api/cron/tasks/{name}"), body, Some(token)).await;
      assert_eq!(status, StatusCode::FORBIDDEN);
      assert_eq!(response["detail"], rule);
      assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    }

    // A schedule-only update by a worker agent changes the schedule and keeps the binding.
    let (status, updated) =
      send_as(&router, "PUT", "/api/cron/tasks/inside-task", json!({"cron": "0 9 * * *"}), Some(&worker_token)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["cron"], "0 9 * * *");
    assert_eq!(updated["session_id"], json!(child.id));

    // The caller moves the binding to its own session, which is within its subtree.
    let (status, moved) =
      send_as(&router, "PUT", "/api/cron/tasks/inside-task", json!({"session_id": caller.id}), Some(&caller_token))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(moved["session_id"], json!(caller.id));

    // A request that repeats the stored binding changes nothing about it, for a worker agent too.
    let (status, repeated) =
      send_as(&router, "PUT", "/api/cron/tasks/inside-task", json!({"session_id": caller.id}), Some(&worker_token))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(repeated["session_id"], json!(caller.id));
  }

  #[tokio::test]
  async fn operator_calls_on_the_cron_routes_keep_their_behavior() {
    let (home, features) = keyed_context();
    let outside = manager(&features, "cron-operator-outside").await.unwrap();
    let router = routes(&features);
    let prompt = home.path().join("synthetic-prompt.md");
    std::fs::write(&prompt, "Synthetic scheduled prompt\n").unwrap();

    // A create without a session binds none: the scheduler auto-binds a root session later.
    let (status, created) =
      send(&router, "POST", "/api/cron/tasks", create_body("operator-root-task", &prompt, None)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(created.get("session_id").is_none());
    assert!(created.get("next_run").is_none());

    // The access key may bind a session outside every agent subtree, and may clear a binding.
    let (status, created) = send_as(
      &router,
      "POST",
      "/api/cron/tasks",
      create_body("operator-bound-task", &prompt, Some(outside.id.as_str())),
      Some(ACCESS_KEY),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(created["session_id"], json!(outside.id));
    let (status, updated) = send_as(
      &router,
      "PUT",
      "/api/cron/tasks/operator-root-task",
      json!({"session_id": outside.id}),
      Some(ACCESS_KEY),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["session_id"], json!(outside.id));
    let (status, cleared) =
      send(&router, "PUT", "/api/cron/tasks/operator-bound-task", json!({"session_id": null})).await;
    assert_eq!(status, StatusCode::OK);
    assert!(cleared.get("session_id").is_none());
  }

  /// The names of the task files in the home's cron directory, sorted.
  fn cron_file_names(home: &Path) -> Vec<String> {
    let mut names = match std::fs::read_dir(home.join("config.d/cron.d")) {
      Ok(entries) => entries.map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned()).collect(),
      Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
      Err(error) => panic!("reading the cron directory failed: {error}"),
    };
    names.sort();
    names
  }

  #[tokio::test]
  async fn a_create_with_an_invalid_schedule_is_refused_with_400_and_writes_nothing() {
    let (home, features) = feature_context();
    let prompt = home.path().join("synthetic-prompt.md");
    std::fs::write(&prompt, "Synthetic scheduled prompt\n").unwrap();
    let router = routes(&features);
    let cases = [
      ("99 * * * *", "America/Los_Angeles", "\"99\""),
      ("@daily", "America/Los_Angeles", "\"@daily\""),
      ("*/0 * * * *", "America/Los_Angeles", "\"*/0\""),
      ("0 0 30 2 *", "America/Los_Angeles", "\"0 0 30 2 *\""),
      ("0 8 * * *", "Mars/Olympus", "\"Mars/Olympus\""),
      ("0 8 * * *", "", "\"\""),
    ];
    let indexed_cases = cases.into_iter().enumerate();
    for (index, (cron, timezone, rejected)) in indexed_cases {
      let name = format!("refused-{index}");
      let body = json!({"name": name, "cron": cron, "timezone": timezone, "prompt_file": prompt});
      let (status, response) = send(&router, "POST", "/api/cron/tasks", body).await;
      assert_eq!(status, StatusCode::BAD_REQUEST, "cron {cron:?} timezone {timezone:?}: {response}");
      let detail = response["detail"].as_str().unwrap_or_default();
      assert!(detail.contains(rejected), "cron {cron:?} timezone {timezone:?} must name {rejected}: {response}");
    }
    assert!(cron_file_names(home.path()).is_empty(), "a refused create leaves the cron directory empty");
  }

  #[tokio::test]
  async fn a_create_naming_a_session_that_does_not_exist_is_refused_with_400_and_writes_nothing() {
    let (home, features) = feature_context();
    let prompt = home.path().join("synthetic-prompt.md");
    std::fs::write(&prompt, "Synthetic scheduled prompt\n").unwrap();

    let (status, response) =
      send(&routes(&features), "POST", "/api/cron/tasks", create_body("stale-binding", &prompt, Some("ghost-session")))
        .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(response["detail"], "session \"ghost-session\" does not exist");
    assert!(cron_file_names(home.path()).is_empty());
  }

  #[tokio::test]
  async fn a_schedule_update_that_fails_validation_is_refused_with_400_and_keeps_the_file() {
    let (home, features) = feature_context();
    let path = write_prompted_task(home.path(), "held", &json!({"cron": "0 8 * * *"}));
    let before = std::fs::read_to_string(&path).unwrap();
    let router = routes(&features);

    for (body, rejected) in [
      (json!({"cron": "99 * * * *"}), "\"99\""),
      (json!({"timezone": "Mars/Olympus"}), "\"Mars/Olympus\""),
      (json!({"cron": "0 0 30 2 *", "timezone": "America/Los_Angeles"}), "\"0 0 30 2 *\""),
    ] {
      let (status, response) = send(&router, "PUT", "/api/cron/tasks/held", body.clone()).await;
      assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {response}");
      let detail = response["detail"].as_str().unwrap_or_default();
      assert!(detail.contains(rejected), "{body} must name {rejected}: {response}");
      assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    }
  }

  #[tokio::test]
  async fn a_schedule_only_put_keeps_every_other_key_of_a_prompt_steps_or_handler_task() {
    let (home, features) = feature_context();
    let router = routes(&features);
    let prompt_path = write_prompted_task(home.path(), "prompted", &json!({"cron": "0 8 * * *", "mode": "worker"}));
    let first = home.path().join("selector.md");
    let second = home.path().join("reviewer.md");
    std::fs::write(&first, "Select\n").unwrap();
    std::fs::write(&second, "Review\n").unwrap();
    let steps_path = home.path().join("config.d/cron.d/steps.yaml");
    std::fs::write(
      &steps_path,
      crate::yaml::dump(&json!({
        "cron": "27 6 * * *",
        "timezone": "America/Los_Angeles",
        "allow_failure": true,
        "steps": [
          {"name": "selector", "prompt_file": first, "backend": "synthetic"},
          {"name": "reviewer", "prompt_file": second, "backend": "synthetic", "distinct_backend_from": "selector"}
        ],
      }))
      .unwrap(),
    )
    .unwrap();
    let handler_path = home.path().join("config.d/cron.d/handled.yaml");
    std::fs::write(
      &handler_path,
      crate::yaml::dump(&json!({"cron": "30 4 * * *", "handler": "synthetic_handler", "allow_failure": true})).unwrap(),
    )
    .unwrap();

    for (name, path) in [("prompted", &prompt_path), ("steps", &steps_path), ("handled", &handler_path)] {
      let before = super::read_yaml_mapping(path).unwrap();
      let body = json!({"cron": "35 * * * *", "timezone": "America/New_York", "enabled": false});
      let (status, updated) = send(&router, "PUT", &format!("/api/cron/tasks/{name}"), body).await;

      assert_eq!(status, StatusCode::OK, "{name}: {updated}");
      assert!(updated.get("next_run").is_none(), "{name}: the response omits the derived next fire");
      let after = super::read_yaml_mapping(path).unwrap();
      assert_eq!(Value::Object(after.clone()), updated, "the response is the file as written");
      assert_eq!(after["cron"], "35 * * * *");
      assert_eq!(after["timezone"], "America/New_York");
      assert_eq!(after["enabled"], false);
      let kept_keys = before.keys().filter(|key| !["cron", "timezone", "enabled"].contains(&key.as_str()));
      for key in kept_keys {
        assert_eq!(after[key], before[key], "{name}: {key} is kept");
      }
    }
  }
}

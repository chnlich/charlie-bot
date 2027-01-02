use std::io::ErrorKind;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use charliebot_compat::responses::Failure;
use charliebot_core::config::CREDENTIALS_FILENAME;
use charliebot_core::event_types;
use charliebot_core::run_token::{self, RunTokenClaims};
use charliebot_services::caller_identity::CallerIdentity;
use charliebot_services::hooks::FeatureContext;
use charliebot_services::route_claims::RouteClaims;
use charliebot_store::metadata::{
  LAST_RUN_STATUS, LAST_SCHEDULED_RUN, SCHEDULED_TASK, SessionMetadata, SessionStatus,
  TASK_SCHEDULE_SLOTS, TaskProfile, TaskSpec,
};
use charliebot_store::{CreateTask, RunKind, RunRecord, TaskCaller};
use chrono::{TimeZone, Utc};
use serde_json::{Map, Value, json};
use tempfile::TempDir;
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
use crate::fire_runs::FireRuns;
use crate::scheduler::CronScheduler;
use crate::test_support::{
  HeldExecutor, child_manager, feature_context, feature_context_with_login_hosts,
  gated_handler_started, held_handler_started, hold_launches, manager, release_gated_handler,
  release_held_handler, write_prompted_task, write_task,
};
use charliebot_store::StoreError;
use charliebot_tasks::completion::ArchiveAuthority;
use charliebot_tasks::dispatch::check_session_reopen;
use charliebot_tasks::task_runtime::TaskRuntime;

async fn send(router: &Router, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
  send_as(router, method, path, body, None).await
}

/// One request whose bearer token, when given, is the caller's credential.
async fn send_as(
  router: &Router,
  method: &str,
  path: &str,
  body: Value,
  bearer: Option<&str>,
) -> (StatusCode, Value) {
  let mut request =
    Request::builder().method(method).uri(path).header(header::CONTENT_TYPE, "application/json");
  if let Some(bearer) = bearer {
    request = request.header(header::AUTHORIZATION, format!("Bearer {bearer}"));
  }
  let response = router
    .clone()
    .oneshot(request.body(Body::from(serde_json::to_vec(&body).unwrap())).unwrap())
    .await
    .unwrap();
  let status = response.status();
  let failure = response
    .extensions()
    .get::<Failure>()
    .map(|failure| format!("{}: {}", failure.kind, failure.detail));
  let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
  let body = serde_json::from_slice(&bytes).unwrap_or_else(|error| {
    panic!("{method} {path} returned non-JSON body for HTTP {status}: {error}; failure={failure:?}; body={bytes:?}")
  });
  (status, body)
}

#[tokio::test]
async fn create_update_list_and_delete_use_cron_yaml_files() {
  let (home, tasks) = feature_context();
  let _features = Arc::clone(&tasks.features);
  let prompt = home.path().join("synthetic-prompt.md");
  std::fs::write(&prompt, "Synthetic scheduled prompt\n").unwrap();
  let router = routes(&scheduler_over(&tasks));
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
  let persisted =
    serde_yaml::from_str::<serde_yaml::Value>(&std::fs::read_to_string(&path).unwrap()).unwrap();
  assert!(persisted.get("backend").is_none());
  assert!(persisted.get("project").is_none());
  assert_eq!(persisted.get("enabled").and_then(serde_yaml::Value::as_bool), Some(false));

  let (status, deleted) =
    send(&router, "DELETE", "/api/cron/tasks/synthetic-task", json!(null)).await;
  assert_eq!(status, StatusCode::OK);
  assert_eq!(deleted["ok"], true);
  assert!(!path.exists());
}

#[tokio::test]
async fn list_shows_the_file_host_and_update_preserves_it() {
  let (home, tasks) = feature_context_with_login_hosts(&["remote-test-host"]);
  let _features = Arc::clone(&tasks.features);
  let path = write_prompted_task(
    home.path(),
    "hosted-task",
    &json!({"cron":"0 8 * * *", "improve_host":"remote-test-host"}),
  );
  let router = routes(&scheduler_over(&tasks));

  let (status, listed) = send(&router, "GET", "/api/cron/tasks", json!(null)).await;
  assert_eq!(status, StatusCode::OK);
  assert_eq!(listed[0]["name"], "hosted-task");
  assert_eq!(listed[0]["improve_host"], "remote-test-host");

  let (status, updated) = send(
    &router,
    "PUT",
    "/api/cron/tasks/hosted-task",
    json!({"enabled": false, "improve_host": "host9"}),
  )
  .await;
  assert_eq!(status, StatusCode::OK);
  assert_eq!(updated["enabled"], false);
  assert_eq!(updated["improve_host"], "remote-test-host");
  let persisted =
    serde_yaml::from_str::<serde_yaml::Value>(&std::fs::read_to_string(path).unwrap()).unwrap();
  assert_eq!(persisted["improve_host"].as_str(), Some("remote-test-host"));
}

#[tokio::test]
async fn delete_unlinks_the_yaml_and_keeps_the_bound_node_history() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let node = manager(&features, "synthetic-cron-node").await.unwrap();
  features
    .store
    .persist_and_broadcast(&node.id, json!({"type": "synthetic_history", "text": "kept"}))
    .await
    .unwrap();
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

  let (status, _) =
    send(&routes(&scheduler_over(&tasks)), "DELETE", "/api/cron/tasks/synthetic-task", json!(null))
      .await;

  assert_eq!(status, StatusCode::OK);
  assert!(features.store.get_session(&node.id).await.unwrap().is_some());
  assert_eq!(features.store.task_state(&node.id).unwrap(), "open");
  assert_eq!(
    features.store.get_session(&node.id).await.unwrap().unwrap().status,
    SessionStatus::Active
  );
  let events = features.store.load_chat_events_sync(&node.id).unwrap();
  assert!(events.iter().any(|event| event["type"].as_str() == Some("synthetic_history")));
  assert!(!path.exists());
}

#[tokio::test]
async fn manual_handler_run_auto_binds_once_and_records_the_result() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let path = home.path().join("config.d/cron.d/synthetic-handler.yaml");
  std::fs::create_dir_all(path.parent().unwrap()).unwrap();
  std::fs::write(
    &path,
    crate::yaml::dump(&json!({"cron": "0 8 * * *", "handler": "synthetic_handler"})).unwrap(),
  )
  .unwrap();

  let (status, result) = send(
    &routes(&scheduler_over(&tasks)),
    "POST",
    "/api/cron/tasks/synthetic-handler/run",
    json!(null),
  )
  .await;

  assert_eq!(status, StatusCode::ACCEPTED);
  assert_eq!(result["type"], event_types::TASK_TRIGGERED);
  assert_eq!(result["thread_id"], Value::Null);
  let bound =
    serde_yaml::from_str::<serde_yaml::Value>(&std::fs::read_to_string(&path).unwrap()).unwrap();
  let session_id = bound.get("session_id").and_then(serde_yaml::Value::as_str).unwrap();
  let meta = features.store.get_session(session_id).await.unwrap().unwrap();
  assert_eq!(meta.profile, TaskProfile::Manager);
  assert_eq!(meta.extra.get(SCHEDULED_TASK), Some(&Value::Null));
  let entry = &meta.extra[TASK_SCHEDULE_SLOTS]["synthetic-handler"];
  assert!(entry[LAST_SCHEDULED_RUN].as_str().is_some());
  assert_eq!(entry[LAST_RUN_STATUS].as_str(), Some("success"));
  let events = features.store.load_chat_events_sync(session_id).unwrap();
  assert!(
    events
      .iter()
      .any(|event| event["type"].as_str() == Some(charliebot_core::event_types::HANDLER_RESULT))
  );
  assert_eq!(meta.archive_offset, 0);
  let live = features.store.load_chat_events_shared_sync(session_id).unwrap();
  features.store.events_to_messages_shared(&live).unwrap();
}

/// A caller that disconnects while a manual handler run is in flight does not stop the run: shutdown waits for it, and it
/// records its result as a run whose caller waits does.
#[tokio::test]
async fn a_manual_handler_run_goes_on_after_its_caller_disconnects() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let path = home.path().join("config.d/cron.d/held-handler.yaml");
  std::fs::create_dir_all(path.parent().unwrap()).unwrap();
  std::fs::write(
    &path,
    crate::yaml::dump(&json!({"cron": "0 8 * * *", "handler": "held_synthetic_handler"})).unwrap(),
  )
  .unwrap();
  let scheduler = Arc::new(CronScheduler::new(Arc::clone(&tasks), FireRuns::default()));
  let router = routes(&scheduler);
  let caller = tokio::spawn({
    let router = router.clone();
    async move {
      let request = Request::builder()
        .method("POST")
        .uri("/api/cron/tasks/held-handler/run")
        .body(Body::empty())
        .unwrap();
      router.oneshot(request).await
    }
  });
  tokio::time::timeout(Duration::from_secs(5), held_handler_started())
    .await
    .expect("the handler starts");

  caller.abort();
  assert!(matches!(caller.await, Err(error) if error.is_cancelled()));
  let stopping_runs = scheduler.fire_runs().clone();
  let stopping = tokio::spawn(async move { stopping_runs.stop(Duration::from_secs(5)).await });
  tokio::task::yield_now().await;
  assert!(!stopping.is_finished(), "shutdown waits for a run whose caller disconnected");

  release_held_handler();
  stopping.await.unwrap().unwrap();
  let binding =
    serde_yaml::from_str::<serde_yaml::Value>(&std::fs::read_to_string(&path).unwrap()).unwrap();
  let session_id = binding.get("session_id").and_then(serde_yaml::Value::as_str).unwrap();
  let meta = features.store.get_session(session_id).await.unwrap().unwrap();
  assert_eq!(
    meta.extra[TASK_SCHEDULE_SLOTS]["held-handler"][LAST_RUN_STATUS].as_str(),
    Some("success")
  );
  let events = features.store.load_chat_events_sync(session_id).unwrap();
  let result = events
    .iter()
    .find(|event| event["type"].as_str() == Some(event_types::HANDLER_RESULT))
    .expect("the run writes its handler_result row");
  assert_eq!(result["status"].as_str(), Some(event_types::HANDLER_STATUS_OK));
  assert_eq!(result["message"].as_str(), Some("held synthetic result"));
}

/// A run-now of a handler is refused with 409 while a scheduled fire of that handler runs. The refusal names the firing
/// of the run in flight. The refused run-now starts nothing and records nothing.
#[tokio::test]
async fn a_run_now_is_refused_while_a_scheduled_fire_of_its_handler_runs() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let path = write_task(
    home.path(),
    "gated-scheduled",
    &json!({
      "cron": "0 8 * * *",
      "handler": "gated_synthetic_handler",
      "handler_args": {"gate": "run-now-refused"},
      "enabled": true,
      "timezone": "UTC"
    }),
  );
  let scheduler = Arc::new(CronScheduler::new(Arc::clone(&tasks), FireRuns::default()));
  scheduler.tick_at(Utc.with_ymd_and_hms(2026, 1, 5, 8, 0, 30).unwrap()).await.unwrap();
  tokio::time::timeout(Duration::from_secs(5), gated_handler_started("run-now-refused"))
    .await
    .expect("the scheduled fire starts its handler");

  let request = Request::builder()
    .method("POST")
    .uri("/api/cron/tasks/gated-scheduled/run")
    .body(Body::empty())
    .unwrap();
  let response = tokio::time::timeout(Duration::from_secs(5), routes(&scheduler).oneshot(request))
    .await
    .expect("a refused run-now answers at once instead of waiting for the running handler")
    .unwrap();

  assert_eq!(response.status(), StatusCode::CONFLICT);
  let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
  let detail =
    serde_json::from_slice::<Value>(&bytes).unwrap()["detail"].as_str().unwrap().to_string();
  assert!(detail.contains("gated-scheduled") && detail.contains("2026-01-05T08:00:00"), "{detail}");

  release_gated_handler("run-now-refused");
  scheduler.wait_for_handlers().await;
  let binding =
    serde_yaml::from_str::<serde_yaml::Value>(&std::fs::read_to_string(&path).unwrap()).unwrap();
  let session_id = binding.get("session_id").and_then(serde_yaml::Value::as_str).unwrap();
  let results = features
    .store
    .load_chat_events_sync(session_id)
    .unwrap()
    .iter()
    .filter(|event| event["type"].as_str() == Some(event_types::HANDLER_RESULT))
    .count();
  assert_eq!(
    results, 1,
    "the refused run-now records nothing; the scheduled fire's result is the only one"
  );
}

/// The detail a 503 answer carries when the stop cut the run-now's run.
async fn stopped_detail(response: Response) -> String {
  let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
  serde_json::from_slice::<Value>(&bytes).unwrap()["detail"].as_str().unwrap().to_string()
}

/// A run-now of a handler that the stop cuts answers 503: the server stopped before the run ended, the run is not
/// started again by itself, and the caller can ask again once the server is back.
#[tokio::test]
async fn a_run_now_cut_by_the_stop_answers_503() {
  let (home, tasks) = feature_context();
  write_task(
    home.path(),
    "cut-run-now",
    &json!({
      "cron": "0 8 * * *",
      "handler": "gated_synthetic_handler",
      "handler_args": {"gate": "cut-run-now"},
      "enabled": true,
      "timezone": "UTC"
    }),
  );
  let scheduler = Arc::new(CronScheduler::new(Arc::clone(&tasks), FireRuns::default()));
  let router = routes(&scheduler);
  let caller = tokio::spawn({
    let router = router.clone();
    async move {
      let request = Request::builder()
        .method("POST")
        .uri("/api/cron/tasks/cut-run-now/run")
        .body(Body::empty())
        .unwrap();
      router.oneshot(request).await
    }
  });
  tokio::time::timeout(Duration::from_secs(5), gated_handler_started("cut-run-now"))
    .await
    .expect("the handler run starts");

  scheduler.fire_runs().stop(Duration::ZERO).await.unwrap();
  let response = tokio::time::timeout(Duration::from_secs(5), caller)
    .await
    .expect("the cut run-now answers")
    .unwrap()
    .unwrap();

  assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
  let detail = stopped_detail(response).await;
  assert!(detail.contains("server stopped before the run ended"), "{detail}");
  assert!(detail.contains("not started again"), "{detail}");
  assert!(detail.contains("send the request again"), "{detail}");
}

/// A run-now of a prompt task whose dispatch the stop cuts answers the same 503: the run-now's work was in flight when
/// the stop aborted the run.
#[tokio::test]
async fn a_detached_run_now_cut_by_the_stop_answers_503() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let held: HeldExecutor = hold_launches(&tasks);
  let node = manager(&features, "cut-prompt-node").await.unwrap();
  write_prompted_task(
    home.path(),
    "cut-prompt",
    &json!({"cron": "0 8 * * *", "session_id": node.id, "enabled": true, "timezone": "UTC"}),
  );
  let scheduler = Arc::new(CronScheduler::new(Arc::clone(&tasks), FireRuns::default()));
  let router = routes(&scheduler);
  let caller = tokio::spawn({
    let router = router.clone();
    async move {
      let request = Request::builder()
        .method("POST")
        .uri("/api/cron/tasks/cut-prompt/run")
        .body(Body::empty())
        .unwrap();
      router.oneshot(request).await
    }
  });
  tokio::time::timeout(Duration::from_secs(5), held.started())
    .await
    .expect("the fire's dispatch starts");

  scheduler.fire_runs().stop(Duration::ZERO).await.unwrap();
  let response = tokio::time::timeout(Duration::from_secs(5), caller)
    .await
    .expect("the cut run-now answers")
    .unwrap()
    .unwrap();

  assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
  let detail = stopped_detail(response).await;
  assert!(detail.contains("server stopped before the run ended"), "{detail}");
  assert!(detail.contains("not started again"), "{detail}");
  assert!(detail.contains("send the request again"), "{detail}");
}

/// A run-now whose run ends without an output for a reason no stop explains — here a panic — keeps status 500.
#[tokio::test]
async fn a_panicking_run_now_keeps_status_500() {
  let (home, tasks) = feature_context();
  write_task(
    home.path(),
    "panicking-run-now",
    &json!({
      "cron": "0 8 * * *",
      "handler": "panicking_synthetic_handler",
      "enabled": true,
      "timezone": "UTC"
    }),
  );
  let router = routes(&scheduler_over(&tasks));
  let request = Request::builder()
    .method("POST")
    .uri("/api/cron/tasks/panicking-run-now/run")
    .body(Body::empty())
    .unwrap();

  let response = tokio::time::timeout(Duration::from_secs(5), router.oneshot(request))
    .await
    .expect("the panicking run-now answers")
    .unwrap();

  assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn enabling_a_bound_archived_node_restores_it_with_the_cron_enable_reason() {
  use charliebot_services::caller_identity::CallerIdentity;

  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let node = manager(&features, "synthetic-restore-bound-node").await.unwrap();
  let completion = Arc::clone(&tasks.completion);
  completion
    .cancel_task(&node.id, "synthetic-archive", "synthetic archive", &CallerIdentity::Operator)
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

  let (status, enabled) = send(
    &routes(&scheduler_over(&tasks)),
    "PUT",
    "/api/cron/tasks/synthetic-task",
    json!({"enabled": true}),
  )
  .await;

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
  let (home, tasks) = feature_context();
  let _features = Arc::clone(&tasks.features);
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

  let (status, listed) =
    send(&routes(&scheduler_over(&tasks)), "GET", "/api/cron/tasks", json!(null)).await;

  assert_eq!(status, StatusCode::OK);
  assert_eq!(listed[0]["session_id"], "synthetic-bound-node");
  assert_eq!(listed[0]["mode"], "worker");
  assert_eq!(listed[0]["allow_failure"], true);
  assert_eq!(listed[0]["enabled"], false);
}

const ACCESS_KEY: &str = "synthetic-access-key";

/// The task objects over a home whose credentials hold `ACCESS_KEY`, the key that signs the run tokens the tests send.
fn keyed(home: TempDir, tasks: Arc<TaskRuntime>) -> (TempDir, Arc<TaskRuntime>) {
  std::fs::write(
    home.path().join(CREDENTIALS_FILENAME),
    format!("charliebot:\n  access_key: {ACCESS_KEY}\n"),
  )
  .unwrap();
  (home, tasks)
}

fn keyed_context() -> (TempDir, Arc<TaskRuntime>) {
  let (home, tasks) = feature_context();
  keyed(home, tasks)
}

/// The scheduler over the task objects, built as the registration builds it once the task objects exist.
fn scheduler_over(tasks: &Arc<TaskRuntime>) -> Arc<CronScheduler> {
  Arc::new(CronScheduler::new(Arc::clone(tasks), FireRuns::default()))
}

/// The signed run token of one launched run of `session_id`: the credential an agent sends.
async fn agent_token(features: &FeatureContext, session_id: &str) -> String {
  let run_id = format!("run-{session_id}");
  let record = RunRecord {
    charliebot_home: None,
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
  };
  let guard = features.store.control_lock().await;
  features
    .store
    .register_run_locked(&guard, session_id, record, Some("synthetic cron run"))
    .await
    .unwrap();
  drop(guard);
  features.store.record_launch(session_id, &run_id, 424242, "12345").await.unwrap();
  let claims = RunTokenClaims {
    session_id: session_id.to_string(),
    run_id,
    agent: "synthetic-agent".to_string(),
  };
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
        task: Some(TaskSpec { goal: "Synthetic cron worker".to_string(), ..TaskSpec::default() }),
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
  let (home, tasks) = keyed_context();
  let features = Arc::clone(&tasks.features);
  let caller = manager(&features, "cron-agent-caller").await.unwrap();
  let token = agent_token(&features, &caller.id).await;
  let prompt = home.path().join("synthetic-prompt.md");
  std::fs::write(&prompt, "Synthetic scheduled prompt\n").unwrap();
  let path = home.path().join("config.d/cron.d/synthetic-task.yaml");

  let (status, created) = send_as(
    &routes(&scheduler_over(&tasks)),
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
  let persisted =
    serde_yaml::from_str::<serde_yaml::Value>(&std::fs::read_to_string(&path).unwrap()).unwrap();
  assert_eq!(persisted.get("session_id").and_then(serde_yaml::Value::as_str), Some(session_id));
}

#[ignore = "integration"]
#[tokio::test]
async fn an_agent_binds_a_new_task_only_to_its_own_session_or_below() {
  let (home, tasks) = keyed_context();
  let features = Arc::clone(&tasks.features);
  let caller = manager(&features, "cron-bind-caller").await.unwrap();
  let child = child_manager(&features, &caller.id, "cron-bind-child").await.unwrap();
  let outside = manager(&features, "cron-bind-outside").await.unwrap();
  let worker = worker(&features, &caller.id, "cron-bind-worker").await;
  let caller_token = agent_token(&features, &caller.id).await;
  let worker_token = agent_token(&features, &worker.id).await;
  let prompt = home.path().join("synthetic-prompt.md");
  std::fs::write(&prompt, "Synthetic scheduled prompt\n").unwrap();
  let router = routes(&scheduler_over(&tasks));

  let refused = [
    (
      create_body("refused-outside", &prompt, Some(outside.id.as_str())),
      caller_token.as_str(),
      BINDING_SCOPE_REFUSAL,
    ),
    (create_body("refused-worker-unbound", &prompt, None), worker_token.as_str(), MANAGER_REFUSAL),
    (
      create_body("refused-worker-bound", &prompt, Some(child.id.as_str())),
      worker_token.as_str(),
      MANAGER_REFUSAL,
    ),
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
    let (status, created) =
      send_as(&router, "POST", "/api/cron/tasks", body, Some(&caller_token)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(created["session_id"], json!(session_id));
  }
}

#[tokio::test]
async fn an_agent_rebinds_a_task_only_within_its_subtree() {
  let (home, tasks) = keyed_context();
  let features = Arc::clone(&tasks.features);
  let caller = manager(&features, "cron-rebind-caller").await.unwrap();
  let child = child_manager(&features, &caller.id, "cron-rebind-child").await.unwrap();
  let outside = manager(&features, "cron-rebind-outside").await.unwrap();
  let worker = worker(&features, &caller.id, "cron-rebind-worker").await;
  let caller_token = agent_token(&features, &caller.id).await;
  let worker_token = agent_token(&features, &worker.id).await;
  let router = routes(&scheduler_over(&tasks));
  write_prompted_task(
    home.path(),
    "inside-task",
    &json!({"cron": "0 8 * * *", "session_id": child.id}),
  );
  write_prompted_task(
    home.path(),
    "outside-task",
    &json!({"cron": "0 8 * * *", "session_id": outside.id}),
  );

  let refused = [
    (
      "inside-task",
      json!({"session_id": outside.id}),
      caller_token.as_str(),
      BINDING_SCOPE_REFUSAL,
    ),
    ("inside-task", json!({"session_id": null}), caller_token.as_str(), BINDING_SCOPE_REFUSAL),
    (
      "inside-task",
      json!({"session_id": "ghost-session"}),
      caller_token.as_str(),
      BINDING_SCOPE_REFUSAL,
    ),
    ("inside-task", json!({"session_id": caller.id}), worker_token.as_str(), MANAGER_REFUSAL),
    ("outside-task", json!({"session_id": child.id}), caller_token.as_str(), BINDING_SCOPE_REFUSAL),
  ];
  for (name, body, token, rule) in refused {
    let path = home.path().join(format!("config.d/cron.d/{name}.yaml"));
    let before = std::fs::read_to_string(&path).unwrap();
    let (status, response) =
      send_as(&router, "PUT", &format!("/api/cron/tasks/{name}"), body, Some(token)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(response["detail"], rule);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
  }

  // A schedule-only update by a worker agent changes the schedule and keeps the binding.
  let (status, updated) = send_as(
    &router,
    "PUT",
    "/api/cron/tasks/inside-task",
    json!({"cron": "0 9 * * *"}),
    Some(&worker_token),
  )
  .await;
  assert_eq!(status, StatusCode::OK);
  assert_eq!(updated["cron"], "0 9 * * *");
  assert_eq!(updated["session_id"], json!(child.id));

  // The caller moves the binding to its own session, which is within its subtree.
  let (status, moved) = send_as(
    &router,
    "PUT",
    "/api/cron/tasks/inside-task",
    json!({"session_id": caller.id}),
    Some(&caller_token),
  )
  .await;
  assert_eq!(status, StatusCode::OK);
  assert_eq!(moved["session_id"], json!(caller.id));

  // A request that repeats the stored binding changes nothing about it, for a worker agent too.
  let (status, repeated) = send_as(
    &router,
    "PUT",
    "/api/cron/tasks/inside-task",
    json!({"session_id": caller.id}),
    Some(&worker_token),
  )
  .await;
  assert_eq!(status, StatusCode::OK);
  assert_eq!(repeated["session_id"], json!(caller.id));
}

#[tokio::test]
async fn operator_calls_on_the_cron_routes_keep_their_behavior() {
  let (home, tasks) = keyed_context();
  let features = Arc::clone(&tasks.features);
  let outside = manager(&features, "cron-operator-outside").await.unwrap();
  let router = routes(&scheduler_over(&tasks));
  let prompt = home.path().join("synthetic-prompt.md");
  std::fs::write(&prompt, "Synthetic scheduled prompt\n").unwrap();

  // A create without a session binds none: the scheduler auto-binds a root session later.
  let (status, created) =
    send(&router, "POST", "/api/cron/tasks", create_body("operator-root-task", &prompt, None))
      .await;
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
    Ok(entries) => {
      entries.map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned()).collect()
    }
    Err(error) if error.kind() == ErrorKind::NotFound => Vec::new(),
    Err(error) => panic!("reading the cron directory failed: {error}"),
  };
  names.sort();
  names
}

#[tokio::test]
async fn a_create_with_an_invalid_schedule_is_refused_with_400_and_writes_nothing() {
  let (home, tasks) = feature_context();
  let _features = Arc::clone(&tasks.features);
  let prompt = home.path().join("synthetic-prompt.md");
  std::fs::write(&prompt, "Synthetic scheduled prompt\n").unwrap();
  let router = routes(&scheduler_over(&tasks));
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
    assert!(
      detail.contains(rejected),
      "cron {cron:?} timezone {timezone:?} must name {rejected}: {response}"
    );
  }
  assert!(
    cron_file_names(home.path()).is_empty(),
    "a refused create leaves the cron directory empty"
  );
}

#[tokio::test]
async fn a_create_naming_a_session_that_does_not_exist_is_refused_with_400_and_writes_nothing() {
  let (home, tasks) = feature_context();
  let _features = Arc::clone(&tasks.features);
  let prompt = home.path().join("synthetic-prompt.md");
  std::fs::write(&prompt, "Synthetic scheduled prompt\n").unwrap();

  let (status, response) = send(
    &routes(&scheduler_over(&tasks)),
    "POST",
    "/api/cron/tasks",
    create_body("stale-binding", &prompt, Some("ghost-session")),
  )
  .await;

  assert_eq!(status, StatusCode::BAD_REQUEST);
  assert_eq!(response["detail"], "session \"ghost-session\" does not exist");
  assert!(cron_file_names(home.path()).is_empty());
}

#[tokio::test]
async fn a_schedule_update_that_fails_validation_is_refused_with_400_and_keeps_the_file() {
  let (home, tasks) = feature_context();
  let _features = Arc::clone(&tasks.features);
  let path = write_prompted_task(home.path(), "held", &json!({"cron": "0 8 * * *"}));
  let before = std::fs::read_to_string(&path).unwrap();
  let router = routes(&scheduler_over(&tasks));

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
  let (home, tasks) = feature_context();
  let _features = Arc::clone(&tasks.features);
  let router = routes(&scheduler_over(&tasks));
  let prompt_path =
    write_prompted_task(home.path(), "prompted", &json!({"cron": "0 8 * * *", "mode": "worker"}));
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
    crate::yaml::dump(
      &json!({"cron": "30 4 * * *", "handler": "synthetic_handler", "allow_failure": true}),
    )
    .unwrap(),
  )
  .unwrap();

  for (name, path) in
    [("prompted", &prompt_path), ("steps", &steps_path), ("handled", &handler_path)]
  {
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
    let kept_keys =
      before.keys().filter(|key| !["cron", "timezone", "enabled"].contains(&key.as_str()));
    for key in kept_keys {
      assert_eq!(after[key], before[key], "{name}: {key} is kept");
    }
  }
}

/// Archives `session_id` as the completion owner's archive writes it for `authority`.
async fn archive_for(tasks: &TaskRuntime, session_id: &str, authority: &ArchiveAuthority) {
  tasks
    .completion
    .archive_subtree(
      session_id,
      Some(&format!("synthetic-archive-{session_id}")),
      "synthetic archive",
      &[],
      &[],
      authority,
    )
    .await
    .unwrap();
}

/// The actor and reason of each reopen record on `session_id`, oldest first.
fn reopens(features: &FeatureContext, session_id: &str) -> Vec<(String, String)> {
  features
    .store
    .load_all_facts(session_id)
    .unwrap()
    .iter()
    .filter(|event| event["type"].as_str() == Some(event_types::TASK_REOPENED))
    .map(|event| {
      let actor = event["actor"].as_str().unwrap_or_default();
      let reason = event["reason"].as_str().unwrap_or_default();
      (actor.to_string(), reason.to_string())
    })
    .collect()
}

#[tokio::test]
async fn an_agent_enable_refuses_a_bound_child_the_user_archived_and_changes_nothing() {
  let (home, tasks) = keyed_context();
  let features = Arc::clone(&tasks.features);
  let caller = manager(&features, "cron-enable-caller").await.unwrap();
  let child = child_manager(&features, &caller.id, "cron-enable-child").await.unwrap();
  archive_for(&tasks, &child.id, &ArchiveAuthority::Operator).await;
  let token = agent_token(&features, &caller.id).await;
  let path = write_task(
    home.path(),
    "inside-task",
    &json!({"cron": "0 8 * * *", "handler": "synthetic_handler", "session_id": child.id, "enabled": false}),
  );
  let before = std::fs::read_to_string(&path).unwrap();

  let (status, refused) = send_as(
    &routes(&scheduler_over(&tasks)),
    "PUT",
    "/api/cron/tasks/inside-task",
    json!({"enabled": true}),
    Some(&token),
  )
  .await;

  assert_eq!(status, StatusCode::CONFLICT);
  let send_path_text =
    check_session_reopen(&features.store, &caller.id, &child.id, false).await.unwrap_err();
  assert_eq!(refused["detail"], send_path_text.to_string());
  assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
  assert_eq!(features.store.task_state(&child.id).unwrap(), "archived");
  assert!(reopens(&features, &child.id).is_empty());
}

#[tokio::test]
async fn an_agent_enable_refuses_a_bound_archived_session_outside_its_subtree_and_changes_nothing()
{
  let (home, tasks) = keyed_context();
  let features = Arc::clone(&tasks.features);
  let caller = manager(&features, "cron-enable-caller-outside").await.unwrap();
  let owner = manager(&features, "cron-enable-owner").await.unwrap();
  let outside = child_manager(&features, &owner.id, "cron-enable-outside").await.unwrap();
  // Its own manager archived it, so only the subtree rule refuses the caller.
  archive_for(&tasks, &outside.id, &ArchiveAuthority::Agent { caller_task_id: owner.id.clone() })
    .await;
  let token = agent_token(&features, &caller.id).await;
  let path = write_task(
    home.path(),
    "outside-task",
    &json!({"cron": "0 8 * * *", "handler": "synthetic_handler", "session_id": outside.id, "enabled": false}),
  );
  let before = std::fs::read_to_string(&path).unwrap();

  let (status, refused) = send_as(
    &routes(&scheduler_over(&tasks)),
    "PUT",
    "/api/cron/tasks/outside-task",
    json!({"enabled": true}),
    Some(&token),
  )
  .await;

  assert_eq!(status, StatusCode::CONFLICT);
  assert_eq!(refused["detail"], StoreError::archived(&outside.id).to_string());
  assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
  assert_eq!(features.store.task_state(&outside.id).unwrap(), "archived");
  assert!(reopens(&features, &outside.id).is_empty());
}

#[tokio::test]
async fn an_agent_enable_restores_a_bound_child_its_manager_archived_as_the_agent() {
  let (home, tasks) = keyed_context();
  let features = Arc::clone(&tasks.features);
  let caller = manager(&features, "cron-enable-reopen-caller").await.unwrap();
  let child = child_manager(&features, &caller.id, "cron-enable-reopen-child").await.unwrap();
  archive_for(&tasks, &child.id, &ArchiveAuthority::Agent { caller_task_id: caller.id.clone() })
    .await;
  let token = agent_token(&features, &caller.id).await;
  write_task(
    home.path(),
    "reopen-task",
    &json!({"cron": "0 8 * * *", "handler": "synthetic_handler", "session_id": child.id, "enabled": false}),
  );

  let (status, enabled) = send_as(
    &routes(&scheduler_over(&tasks)),
    "PUT",
    "/api/cron/tasks/reopen-task",
    json!({"enabled": true}),
    Some(&token),
  )
  .await;

  assert_eq!(status, StatusCode::OK);
  assert_eq!(enabled["enabled"], true);
  assert_eq!(features.store.task_state(&child.id).unwrap(), "open");
  assert_eq!(reopens(&features, &child.id), [(caller.id.clone(), "cron enable".to_string())]);
}

#[tokio::test]
async fn a_worker_agent_enable_refuses_a_bound_archived_session_the_send_path_would_not_reopen() {
  let (home, tasks) = keyed_context();
  let features = Arc::clone(&tasks.features);
  let caller = manager(&features, "cron-enable-worker-caller").await.unwrap();
  let child = child_manager(&features, &caller.id, "cron-enable-worker-child").await.unwrap();
  archive_for(&tasks, &child.id, &ArchiveAuthority::Agent { caller_task_id: caller.id.clone() })
    .await;
  let worker = worker(&features, &caller.id, "cron-enable-worker").await;
  let token = agent_token(&features, &worker.id).await;
  let path = write_task(
    home.path(),
    "worker-task",
    &json!({"cron": "0 8 * * *", "handler": "synthetic_handler", "session_id": child.id, "enabled": false}),
  );
  let before = std::fs::read_to_string(&path).unwrap();

  let (status, refused) = send_as(
    &routes(&scheduler_over(&tasks)),
    "PUT",
    "/api/cron/tasks/worker-task",
    json!({"enabled": true}),
    Some(&token),
  )
  .await;

  assert_eq!(status, StatusCode::CONFLICT);
  assert_eq!(refused["detail"], StoreError::archived(&child.id).to_string());
  assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
  assert_eq!(features.store.task_state(&child.id).unwrap(), "archived");
  assert!(reopens(&features, &child.id).is_empty());
}

#[tokio::test]
async fn an_agent_enable_of_a_task_bound_to_an_open_session_outside_its_subtree_keeps_its_answer() {
  let (home, tasks) = keyed_context();
  let features = Arc::clone(&tasks.features);
  let caller = manager(&features, "cron-enable-open-caller").await.unwrap();
  let outside = manager(&features, "cron-enable-open-outside").await.unwrap();
  let token = agent_token(&features, &caller.id).await;
  write_task(
    home.path(),
    "open-outside-task",
    &json!({"cron": "0 8 * * *", "handler": "synthetic_handler", "session_id": outside.id, "enabled": false}),
  );

  let (status, enabled) = send_as(
    &routes(&scheduler_over(&tasks)),
    "PUT",
    "/api/cron/tasks/open-outside-task",
    json!({"enabled": true}),
    Some(&token),
  )
  .await;

  assert_eq!(status, StatusCode::OK);
  assert_eq!(enabled["enabled"], true);
  assert_eq!(enabled["session_id"], json!(outside.id));
  assert_eq!(features.store.task_state(&outside.id).unwrap(), "open");
  assert!(reopens(&features, &outside.id).is_empty());
}

#[tokio::test]
async fn the_access_key_enable_restores_a_bound_child_the_user_archived_as_the_user() {
  let (home, tasks) = keyed_context();
  let features = Arc::clone(&tasks.features);
  let caller = manager(&features, "cron-enable-user-caller").await.unwrap();
  let child = child_manager(&features, &caller.id, "cron-enable-user-child").await.unwrap();
  archive_for(&tasks, &child.id, &ArchiveAuthority::Operator).await;
  write_task(
    home.path(),
    "user-task",
    &json!({"cron": "0 8 * * *", "handler": "synthetic_handler", "session_id": child.id, "enabled": false}),
  );

  let (status, enabled) = send_as(
    &routes(&scheduler_over(&tasks)),
    "PUT",
    "/api/cron/tasks/user-task",
    json!({"enabled": true}),
    Some(ACCESS_KEY),
  )
  .await;

  assert_eq!(status, StatusCode::OK);
  assert_eq!(enabled["enabled"], true);
  assert_eq!(features.store.task_state(&child.id).unwrap(), "open");
  assert_eq!(reopens(&features, &child.id), [("user".to_string(), "cron enable".to_string())]);
}

#[tokio::test]
async fn an_agent_binding_a_new_task_to_a_user_archived_child_does_not_reopen_it() {
  let (home, tasks) = keyed_context();
  let features = Arc::clone(&tasks.features);
  let caller = manager(&features, "cron-bind-archived-caller").await.unwrap();
  let child = child_manager(&features, &caller.id, "cron-bind-archived-child").await.unwrap();
  archive_for(&tasks, &child.id, &ArchiveAuthority::Operator).await;
  let token = agent_token(&features, &caller.id).await;
  let prompt = home.path().join("synthetic-prompt.md");
  std::fs::write(&prompt, "Synthetic scheduled prompt\n").unwrap();

  let (status, created) = send_as(
    &routes(&scheduler_over(&tasks)),
    "POST",
    "/api/cron/tasks",
    create_body("bind-archived-task", &prompt, Some(child.id.as_str())),
    Some(&token),
  )
  .await;

  assert_eq!(status, StatusCode::OK);
  assert_eq!(created["session_id"], json!(child.id));
  assert_eq!(features.store.task_state(&child.id).unwrap(), "archived");
  assert!(reopens(&features, &child.id).is_empty());
}

#[tokio::test]
async fn an_agent_run_now_of_an_unbound_builtin_task_checks_its_manager_auto_bind_node() {
  let (home, tasks) = keyed_context();
  let features = Arc::clone(&tasks.features);
  let scheduler = scheduler_over(&tasks);
  scheduler.reconcile_default_manager().await.unwrap();
  let manager_id = crate::default_manager::default_manager_session_id();
  let caller = manager(&features, "cron-run-caller").await.unwrap();
  let token = agent_token(&features, &caller.id).await;
  let node = features
    .store
    .create_task(
      CreateTask {
        request_id: crate::auto_bind::auto_bind_request_id("unbound-task"),
        task_parent_id: Some(manager_id.clone()),
        profile: TaskProfile::Manager,
        task: None,
        name: Some("unbound-task".to_string()),
        backend: None,
        group: None,
        session_id: None,
      },
      TaskCaller::System,
      Map::new(),
    )
    .await
    .unwrap();
  assert_eq!(
    node.id,
    crate::auto_bind::auto_bind_node_id_for_parent(Some(&manager_id), "unbound-task")
  );
  archive_for(&tasks, &node.id, &ArchiveAuthority::Operator).await;
  let path = write_task(
    home.path(),
    "unbound-task",
    &json!({"cron": "0 8 * * *", "handler": "synthetic_handler"}),
  );
  let before = std::fs::read_to_string(&path).unwrap();

  let (status, refused) = send_as(
    &routes(&scheduler),
    "POST",
    "/api/cron/tasks/unbound-task/run",
    json!(null),
    Some(&token),
  )
  .await;

  assert_eq!(status, StatusCode::CONFLICT);
  let send_path_text =
    check_session_reopen(&features.store, &caller.id, &node.id, false).await.unwrap_err();
  assert_eq!(refused["detail"], send_path_text.to_string());
  assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
  assert_eq!(features.store.task_state(&node.id).unwrap(), "archived");
  assert!(reopens(&features, &node.id).is_empty());
}

#[tokio::test]
async fn an_agent_archives_a_subtree_with_a_bound_child_only_after_the_task_is_disabled() {
  let (home, tasks) = keyed_context();
  let features = Arc::clone(&tasks.features);
  let caller = manager(&features, "archive-hold-caller").await.unwrap();
  let parent = child_manager(&features, &caller.id, "archive-hold-parent").await.unwrap();
  let child = child_manager(&features, &parent.id, "archive-hold-child").await.unwrap();
  let claims = RunTokenClaims {
    session_id: caller.id.clone(),
    run_id: "run-1".to_string(),
    agent: "synthetic".into(),
  };
  let agent = CallerIdentity::Agent { claims };
  let body = |enabled: bool| json!({"cron": "0 8 * * *", "handler": "synthetic_handler", "session_id": child.id, "enabled": enabled});
  write_task(home.path(), "nightly-sweep", &body(true));

  let refused =
    tasks.completion.archive_task(&parent.id, "first", &Default::default(), &agent, false).await;

  let Err(StoreError::Conflict(blockers)) = refused else { panic!("{refused:?}") };
  assert!(
    blockers.iter().any(|line| line.contains("'nightly-sweep'") && line.contains(&child.id)),
    "{blockers:?}"
  );
  assert_eq!(features.store.task_state(&parent.id).unwrap(), "open");

  write_task(home.path(), "nightly-sweep", &body(false));
  tasks
    .completion
    .archive_task(&parent.id, "second", &Default::default(), &agent, false)
    .await
    .expect("a disabled task blocks nothing");
  assert_eq!(features.store.task_state(&child.id).unwrap(), "archived");
}

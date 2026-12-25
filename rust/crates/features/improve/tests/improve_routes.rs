//! The internal improve routes against a synthetic feature context.

use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use charliebot_core::config::{CONFIG_FILENAME, CREDENTIALS_FILENAME};
use charliebot_improve::api;
use charliebot_improve::command::{self, LoopStatus, Reservation};
use charliebot_services::backend::{BackendTraits, ResumeStyle, ReviewImageReads};
use charliebot_services::{FeatureContext, HookError, RuntimeHooks, test_home};
use charliebot_store::SESSION_NOT_FOUND_DETAIL;
use charliebot_store::metadata::{SessionMetadata, TaskProfile};
use charliebot_tasks::task_runtime::TaskRuntime;
use charliebot_tasks::test_support::recovery_support;
use charliebot_tasks::test_support::task_runtime_over;
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

const SESSION: &str = "synthetic-improve-route-session";
const START: &str = "/api/internal/improve";
const STOP: &str = "/api/internal/improve/stop";

fn register_route_backend(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.backend_type(recovery_support::scripted_type(
    "cc-claude",
    BackendTraits {
      resume: ResumeStyle::CliFlag,
      restart_reattach: false,
      preassigned_session_id: false,
      family_prefix: None,
      manual_compact: false,
      compact_hint: None,
      resume_reloads_instructions: true,
      worker_resume_reloads_instructions: false,
      review_image_reads: ReviewImageReads::None,
    },
    None,
  ))
}

fn feature_context() -> (TempDir, Arc<TaskRuntime>) {
  feature_context_with_config(None)
}

fn feature_context_with_config(config_yaml: Option<&str>) -> (TempDir, Arc<TaskRuntime>) {
  let home = tempfile::tempdir().expect("temporary home");
  std::fs::write(home.path().join(CREDENTIALS_FILENAME), "charliebot: {}\n")
    .expect("credentials file");
  if let Some(config_yaml) = config_yaml {
    std::fs::write(home.path().join(CONFIG_FILENAME), config_yaml).expect("config file");
  }
  let mut hooks = RuntimeHooks::new();
  if config_yaml.is_some() {
    hooks
      .install_package("test.improve_route_backend", register_route_backend)
      .expect("scripted backend registers");
  }
  let features = test_home::features_over(home.path(), Arc::new(hooks));
  (home, task_runtime_over(features))
}

/// A manager session with an empty chat stream.
fn add_manager(features: &FeatureContext) {
  let metadata = SessionMetadata::new(SESSION, "Synthetic improve session", TaskProfile::Manager);
  let directory = features.store.session_dir(SESSION);
  std::fs::create_dir_all(directory.join("data")).expect("session data directory");
  std::fs::write(
    directory.join("metadata.json"),
    metadata.to_json_string(&features.hooks.metadata_slots(), true),
  )
  .expect("session metadata");
  std::fs::write(directory.join("data").join("chat_events.jsonl"), "").expect("empty event stream");
  features.store.invalidate_cache(SESSION);
}

fn start_body(session_id: &str, backend: Option<&str>) -> Value {
  json!({
    "session_id": session_id,
    "repo_path": "/tmp/repo",
    "base_branch": "main",
    "goal": "optimize",
    "backend": backend,
  })
}

async fn post(tasks: &Arc<TaskRuntime>, path: &str, body: Value) -> (StatusCode, Value) {
  let request = Request::builder()
    .method(Method::POST)
    .uri(path)
    .header(header::CONTENT_TYPE, "application/json")
    .body(Body::from(body.to_string()))
    .expect("the request builds");
  let response = api::routes(tasks).oneshot(request).await.expect("the router answers");
  let status = response.status();
  let bytes = to_bytes(response.into_body(), usize::MAX).await.expect("the body reads");
  (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[tokio::test]
async fn start_for_a_missing_session_is_not_found() {
  let (_home, tasks) = feature_context();
  let _features = &tasks.features;

  let (status, body) = post(&tasks, START, start_body("missing-session", None)).await;

  assert_eq!(status, StatusCode::NOT_FOUND);
  assert_eq!(body["detail"], SESSION_NOT_FOUND_DETAIL);
}

#[tokio::test]
async fn start_for_a_closed_manager_is_forbidden() {
  let (_home, tasks) = feature_context();
  let features = &tasks.features;
  add_manager(features);
  features
    .store
    .append_chat_event(SESSION, json!({"type": "task_closed", "outcome": "completed"}))
    .await
    .expect("close event");

  let (status, body) = post(&tasks, START, start_body(SESSION, None)).await;

  assert_eq!(status, StatusCode::FORBIDDEN);
  let detail = body["detail"].as_str().unwrap_or_default();
  assert!(detail.contains("Delegation blocked:"), "the refusal names the closed state: {body}");
  let cfg = features.config.get().expect("the test config");
  assert!(
    !command::active_lock_path(&cfg, SESSION).exists(),
    "a refused start leaves no active lock"
  );
  assert!(!command::loops_dir(&cfg, SESSION).exists(), "a refused start creates no loop directory");
}

#[tokio::test]
async fn start_with_an_unknown_backend_is_a_bad_request_and_reserves_nothing() {
  let (_home, tasks) = feature_context();
  let features = &tasks.features;
  add_manager(features);

  let (status, body) = post(&tasks, START, start_body(SESSION, Some("no-such-backend"))).await;

  assert_eq!(status, StatusCode::BAD_REQUEST);
  assert_eq!(
    body["detail"],
    "backend 'no-such-backend' is not a backends.options or backends.pools id; valid ids: []"
  );
  let cfg = features.config.get().expect("the test config");
  assert!(
    !command::active_lock_path(&cfg, SESSION).exists(),
    "a refused backend leaves no active lock"
  );
}

#[tokio::test]
async fn starting_a_second_loop_returns_conflict_with_the_running_loop_id() {
  let (_home, tasks) = feature_context_with_config(Some(
    "backends:\n  options:\n    - id: claude-fable\n      label: Synthetic Claude\n      type: cc-claude\n      model: claude-fable-model\n",
  ));
  let features = &tasks.features;
  add_manager(features);
  let cfg = features.config.get().expect("the test config");
  let reservation = Reservation {
    goal: "optimize",
    work_branch: "improve/first",
    repo_path: "/tmp/repo",
    plan: None,
    base_branch: Some("main"),
    merge_back: false,
    resolved_backend: "claude-fable",
    resolved_model: "claude-fable-model",
    iterations: 3,
  };
  let first =
    command::reserve_loop_state(&cfg, SESSION, &reservation).expect("the first loop reserves");

  let (status, body) = post(&tasks, START, start_body(SESSION, Some("claude-fable"))).await;

  assert_eq!(status, StatusCode::CONFLICT);
  assert_eq!(
    body["detail"],
    format!(
      "Loop {} is already running for this session. Use charliebot improve stop first.",
      first.loop_id
    )
  );
  assert_eq!(
    command::find_running_loop(&cfg, SESSION).expect("the running loop reads").unwrap().loop_id,
    first.loop_id
  );
}

#[tokio::test]
async fn stop_for_a_missing_session_is_not_found() {
  let (_home, tasks) = feature_context();
  let _features = &tasks.features;

  let (status, body) = post(&tasks, STOP, json!({"session_id": "missing-session"})).await;

  assert_eq!(status, StatusCode::NOT_FOUND);
  assert_eq!(body["detail"], SESSION_NOT_FOUND_DETAIL);
}

#[tokio::test]
async fn stop_without_a_running_loop_is_a_conflict() {
  let (_home, tasks) = feature_context();
  let features = &tasks.features;
  add_manager(features);

  let (status, body) = post(&tasks, STOP, json!({"session_id": SESSION})).await;

  assert_eq!(status, StatusCode::CONFLICT);
  assert_eq!(body["detail"], "No active improve loop in this session");
}

#[tokio::test]
async fn stop_marks_the_running_loop_stopped() {
  let (_home, tasks) = feature_context();
  let features = &tasks.features;
  add_manager(features);
  let cfg = features.config.get().expect("the test config");
  let reservation = Reservation {
    goal: "optimize",
    work_branch: "improve/test",
    repo_path: "/tmp/repo",
    plan: None,
    base_branch: Some("main"),
    merge_back: false,
    resolved_backend: "",
    resolved_model: "",
    iterations: 3,
  };
  let state = command::reserve_loop_state(&cfg, SESSION, &reservation).expect("the loop reserves");

  let (status, body) = post(&tasks, STOP, json!({"session_id": SESSION})).await;

  assert_eq!(status, StatusCode::OK);
  assert_eq!(body, json!({"status": "stopped", "session_id": SESSION}));
  let stored =
    command::require_loop_state(&cfg, SESSION, state.loop_id).expect("the loop state reads");
  assert_eq!(stored.status, LoopStatus::Stopped);
}

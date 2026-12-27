//! Chat message, chat cancel, retry, and run cancel routes.

mod delegation;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use axum::Router;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, FromRequestParts, Path, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use charliebot_agents::backend_pool::{BackendRoute, RouteTarget, RoutedRequest};
use charliebot_agents::model_pool;
use charliebot_agents::pool_display::session_detail_shown;
use charliebot_compat::extract::{self, ValidatedJson};
use charliebot_compat::responses;
use charliebot_compat::routing::post_only;

use charliebot_core::config::CallClass;
use charliebot_core::event_types;
use charliebot_core::step_laps::{lap, lap_with, time_steps};
use charliebot_services::FeatureContext;
use charliebot_services::caller::{self};
use charliebot_services::caller_identity::CallerIdentity;
use charliebot_services::hooks::{ScheduledKind, ScheduledRoundStart};
use charliebot_services::task_errors::task_http_error;
use charliebot_store::compact::CompactValue;
use charliebot_store::control_events;
use charliebot_store::cron_ids;
use charliebot_store::metadata::{
  BACKEND_FIELD, BASE_BRANCH_FIELD, COLD_READ_FIELD, ColdReadSpec, KEEP_WORKTREE_FIELD,
  PARENT_SESSION_ID, REPO_PATH_FIELD, SessionMetadata, TASK_TYPE_FIELD, TaskApprover, TaskProfile,
  TaskSpec, TaskType,
};
use charliebot_store::run_records::RunOutcomeKind;
use charliebot_store::test_conditions;
use charliebot_store::{CreateTask, RunKind, RunRecord, SESSION_NOT_FOUND_DETAIL, StoreError};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::chat_cancel;
use crate::completion::{self, CompletionEvidence};
use crate::delegate_replay;
use crate::delegate_sources;
use crate::detached_run;
use crate::dispatch;
use crate::expected_outputs_pushable::{self, Unpushable};
use crate::prompts::MAX_AGENT_MESSAGE_WEIGHTED_CHARS;
use crate::session_relay;
use crate::session_relay::SessionMessageRequest;
use crate::spawner_backends::SubagentBackend;
use crate::task_runtime::{TaskRouteState, TaskRuntime};
use crate::task_sessions;
use crate::text_length;

struct RequiredTaskSession(SessionMetadata);

impl FromRequestParts<TaskRouteState> for RequiredTaskSession {
  type Rejection = Response;

  async fn from_request_parts(
    parts: &mut Parts,
    state: &TaskRouteState,
  ) -> Result<Self, Self::Rejection> {
    let Path(session_id) = Path::<String>::from_request_parts(parts, state)
      .await
      .map_err(IntoResponse::into_response)?;
    state.0.features.store.require_session(&session_id).await.map(Self).map_err(task_http_error)
  }
}

/// The route paths that other crates' clients send. The router and `ROUTE_PATTERNS` use these consts, so each path is
/// spelled once. A `{session_id}` or `{run_id}` parameter is filled by the caller.
pub const CHAT_MESSAGE_PATH: &str = "/api/chat/{session_id}/message";
pub const SESSION_RETRY_PATH: &str = "/api/sessions/{session_id}/retry";
pub const RUN_CANCEL_PATH: &str = "/api/sessions/{session_id}/runs/{run_id}/cancel";
pub const SESSION_ARCHIVE_PATH: &str = "/api/sessions/{session_id}/archive";
pub const SESSION_CANCEL_PATH: &str = "/api/sessions/{session_id}/cancel";
pub const TASK_INPUTS_ACKNOWLEDGE_PATH: &str = "/api/sessions/{session_id}/task-inputs/acknowledge";
pub const DELEGATE_PATH: &str = "/api/internal/delegate";
pub const SESSION_MESSAGE_PATH: &str = "/api/internal/session-message";

/// The session-message request's field names. The route validates them in `session_relay` and the CLI builds the request
/// from them, so each name is spelled once.
pub use crate::session_relay::{
  SESSION_MESSAGE_NO_WAKE_FIELD, SESSION_MESSAGE_TARGET_SESSION_ID_FIELD,
};

/// The delegate request's field names. The route validates against them and the CLI builds the body from them, so each
/// name is spelled once. The caller's `session_id` is the internal-request field `charliebot_cli_common::fields` owns.
/// `keep_worktree`, `repo_path`, `base_branch`, `task_type` and `backend` name the stored record too, so
/// `charliebot_store::metadata` defines them.
pub const DELEGATE_DESCRIPTION_FIELD: &str = "description";
pub const DELEGATE_TASK_TYPE_FIELD: &str = TASK_TYPE_FIELD;
pub const DELEGATE_REPO_PATH_FIELD: &str = REPO_PATH_FIELD;
pub const DELEGATE_BASE_BRANCH_FIELD: &str = BASE_BRANCH_FIELD;
pub const DELEGATE_NEEDS_IMAGES_FIELD: &str = "needs_images";
pub const DELEGATE_TASK_SPEC_FILE_FIELD: &str = "task_spec_file";
pub const DELEGATE_REVIEWER_CONTEXT_FILE_FIELD: &str = "reviewer_context_file";
pub const DELEGATE_BACKEND_FIELD: &str = BACKEND_FIELD;
/// The scheduled task whose round a delegation starts in its bound session.
pub const DELEGATE_BOUND_TASK_FIELD: &str = "bound_task";

/// The archive request's flag for archiving a parent task's children too. The route validates it and the CLI sets it,
/// so the name is spelled once, here.
pub const ARCHIVE_NON_CHILD_FIELD: &str = "non_child";

/// Build the task orchestration routes.
pub fn routes(runtime: &Arc<TaskRuntime>) -> Router {
  Router::new()
    .route(
      "/api/chat/{session_id}/upload",
      post_only(crate::upload::upload_file).layer(DefaultBodyLimit::disable()),
    )
    .route(CHAT_MESSAGE_PATH, post_only(send_message))
    .route("/api/chat/{session_id}/cancel", post_only(cancel_chat))
    .route(SESSION_RETRY_PATH, post_only(retry_run))
    .route(RUN_CANCEL_PATH, post_only(cancel_run))
    .route(SESSION_ARCHIVE_PATH, post_only(archive_task))
    .route(SESSION_CANCEL_PATH, post_only(cancel_task))
    .route(TASK_INPUTS_ACKNOWLEDGE_PATH, post_only(acknowledge_task_inputs))
    .route("/api/sessions/{session_id}/unarchive", post_only(unarchive_task))
    .route(DELEGATE_PATH, post_only(delegate_task))
    .route(SESSION_MESSAGE_PATH, post_only(session_message))
    .with_state(TaskRouteState(Arc::clone(runtime)))
}

/// The route patterns `routes` mounts. The registry's trailing-slash redirect matches a path against them.
pub const ROUTE_PATTERNS: &[&str] = &[
  "/api/chat/{session_id}/upload",
  CHAT_MESSAGE_PATH,
  "/api/chat/{session_id}/cancel",
  SESSION_RETRY_PATH,
  RUN_CANCEL_PATH,
  SESSION_ARCHIVE_PATH,
  SESSION_CANCEL_PATH,
  TASK_INPUTS_ACKNOWLEDGE_PATH,
  "/api/sessions/{session_id}/unarchive",
  DELEGATE_PATH,
  SESSION_MESSAGE_PATH,
];

#[derive(Deserialize)]
struct UploadedFileRef {
  filename: String,
  path: String,
  size: Option<i64>,
}

/// The body of a chat send-message request. `input_mode` is `None` when absent and `Some(None)` when null.
#[derive(Deserialize)]
struct SendMessageRequest {
  content: String,
  #[serde(default)]
  uploaded_files: Vec<UploadedFileRef>,
  #[serde(default, deserialize_with = "extract::present")]
  input_mode: Option<Option<String>>,
  #[serde(deserialize_with = "extract::min_chars::<1, _>")]
  request_id: String,
}

/// The `cold_read` object of a cold-read delegation or a session create: the page, its genre and its trigger.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ColdReadSpecBody {
  pub page_path: String,
  pub genre: String,
  pub trigger: String,
}

/// The `delegate_invocation` object. `checked_value` checks it and keeps it as sent, so no field is read.
#[allow(dead_code)]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DelegateInvocationBody {
  task_type: TaskType,
  keep_worktree: bool,
  repo_path: Option<String>,
  base_branch: Option<String>,
  task_spec_file: Option<String>,
  reviewer_context_file: Option<String>,
  backend: Option<String>,
}

/// The body of a delegate request. Its nested objects are checked as their own models and kept as sent.
#[derive(Deserialize)]
struct DelegateBody {
  #[serde(default)]
  needs_images: bool,
  session_id: String,
  description: String,
  base_branch: Option<String>,
  backend: Option<String>,
  repo_path: Option<String>,
  #[serde(default, deserialize_with = "extract::non_null")]
  task_type: Option<TaskType>,
  #[serde(default, deserialize_with = "extract::non_null")]
  keep_worktree: Option<bool>,
  #[serde(default, deserialize_with = "extract::checked_value::<DelegateInvocationBody, _>")]
  delegate_invocation: Option<Value>,
  request_id: Option<String>,
  #[serde(default, deserialize_with = "extract::checked_value::<ColdReadSpecBody, _>")]
  cold_read: Option<Value>,
  bound_task: Option<String>,
  force_push_branch: Option<String>,
}

/// The fields a bound delegation refuses when the request carries them, present or null. Each one has a default in
/// the unbound path, so its presence is read from the body before the default is filled in.
const BOUND_REFUSED_FIELDS: &[&str] = &[
  DELEGATE_NEEDS_IMAGES_FIELD,
  DELEGATE_BACKEND_FIELD,
  DELEGATE_TASK_TYPE_FIELD,
  KEEP_WORKTREE_FIELD,
  DELEGATE_REPO_PATH_FIELD,
  DELEGATE_BASE_BRANCH_FIELD,
  event_types::REQUEST_ID,
  event_types::DELEGATE_INVOCATION,
  COLD_READ_FIELD,
];

struct DelegateRequest {
  needs_images: bool,
  session_id: String,
  description: String,
  base_branch: Option<String>,
  backend: Option<String>,
  repo_path: Option<String>,
  task_type: TaskType,
  keep_worktree: bool,
  delegate_invocation: Option<Value>,
  request_id: Option<String>,
  cold_read: Option<ColdReadSpec>,
  bound_task: Option<String>,
  /// The branch whose forced push the task's work runs may make under a lease on their start tip, or `None`.
  force_push_branch: Option<String>,
  /// The `BOUND_REFUSED_FIELDS` the body carries.
  sent_refused_fields: Vec<&'static str>,
}

/// Validates a delegate body. The bound-refused fields are the ones the raw object carries, present or null.
fn parse_delegate_request(json: Option<Value>) -> Result<DelegateRequest, Box<Response>> {
  let sent_refused_fields = BOUND_REFUSED_FIELDS
    .iter()
    .copied()
    .filter(|field| {
      json.as_ref().and_then(Value::as_object).is_some_and(|object| object.contains_key(*field))
    })
    .collect();
  let ValidatedJson(body) = ValidatedJson::<DelegateBody>::from_json(json)?;
  Ok(DelegateRequest {
    needs_images: body.needs_images,
    session_id: body.session_id,
    description: body.description,
    base_branch: body.base_branch,
    backend: body.backend,
    repo_path: body.repo_path,
    task_type: body.task_type.unwrap_or(TaskType::Implement),
    keep_worktree: body.keep_worktree.unwrap_or(false),
    delegate_invocation: body.delegate_invocation,
    request_id: body.request_id,
    cold_read: body.cold_read.map(|value| {
      serde_json::from_value(value).expect("a checked cold_read matches ColdReadSpec")
    }),
    bound_task: body.bound_task,
    force_push_branch: body.force_push_branch,
    sent_refused_fields,
  })
}

fn delegate_field_contract(request: &DelegateRequest) -> Result<(), String> {
  if request.bound_task.is_some() {
    if !request.sent_refused_fields.is_empty() {
      return Err(format!(
        "a bound delegation takes no {}",
        request.sent_refused_fields.join(", ")
      ));
    }
    return Ok(());
  }
  if request
    .request_id
    .as_deref()
    .is_some_and(|id| id.starts_with(cron_ids::CRON_REQUEST_ID_PREFIX))
  {
    return Err(format!(
      "a request id starting with {} belongs to a scheduled task's round; delegate with bound_task instead",
      cron_ids::CRON_REQUEST_ID_PREFIX
    ));
  }
  // The server checks the form of a section that is present; the command also checks the sources and requires the
  // section of a script-run.
  test_conditions::parse(&request.description)?;
  let task_type = request.task_type.as_str();
  if request.task_type == TaskType::ColdRead && request.cold_read.is_none() {
    return Err("cold-read delegations require cold_read".to_string());
  }
  if request.task_type != TaskType::ColdRead && request.cold_read.is_some() {
    return Err(format!("{task_type} delegations reject cold_read"));
  }
  if matches!(request.task_type, TaskType::Verify | TaskType::ColdRead) {
    if request.repo_path.is_some() {
      return Err(format!("{task_type} delegations are repo-less; omit repo_path"));
    }
    if request.base_branch.is_some() {
      return Err(format!("{task_type} delegations are repo-less; omit base_branch"));
    }
  } else if request.repo_path.is_some() != request.base_branch.is_some() {
    return Err(format!(
      "{task_type} delegations take repo_path and base_branch together; give both for a repo task, neither for a repo-less one"
    ));
  }
  if let Some(detail) = crate::force_push_grant::dispatch_refusal(&delegate_task_spec(request))
    .map_err(|error| format!("{error:#}"))?
  {
    return Err(detail);
  }
  Ok(())
}

fn delegate_task_spec(request: &DelegateRequest) -> TaskSpec {
  TaskSpec {
    goal: request.description.clone(),
    needs_images: request.needs_images,
    repo_path: request.repo_path.clone(),
    base_branch: request.base_branch.clone(),
    task_type: Some(request.task_type),
    keep_worktree: request.keep_worktree,
    cold_read: request.cold_read.clone(),
    approver: TaskApprover::User,
    improve_host: None,
    force_push_branch: request.force_push_branch.clone(),
  }
}

fn delegate_request_id(request: &DelegateRequest) -> String {
  request
    .request_id
    .as_deref()
    .filter(|request_id| !request_id.is_empty())
    .map(str::to_string)
    .unwrap_or_else(|| {
      control_events::derived_delegate_request_id(
        &request.session_id,
        request.task_type.as_str(),
        &request.description,
      )
    })
}

fn delegate_invocation_event_payload(request: &DelegateRequest) -> Value {
  let invocation = request.delegate_invocation.as_ref().unwrap_or(&Value::Null);
  if invocation.is_null() {
    return json!({
      (DELEGATE_TASK_TYPE_FIELD): request.task_type.as_str(),
      (DELEGATE_REPO_PATH_FIELD): request.repo_path,
      (DELEGATE_BASE_BRANCH_FIELD): request.base_branch,
      (DELEGATE_TASK_SPEC_FILE_FIELD): null,
      (DELEGATE_REVIEWER_CONTEXT_FILE_FIELD): null,
      (KEEP_WORKTREE_FIELD): request.keep_worktree,
      (DELEGATE_BACKEND_FIELD): request.backend,
    });
  }
  json!({
    (DELEGATE_TASK_TYPE_FIELD): invocation.get(DELEGATE_TASK_TYPE_FIELD),
    (DELEGATE_REPO_PATH_FIELD): invocation.get(DELEGATE_REPO_PATH_FIELD).filter(|value| !value.is_null()),
    (DELEGATE_BASE_BRANCH_FIELD): invocation.get(DELEGATE_BASE_BRANCH_FIELD).filter(|value| !value.is_null()),
    (DELEGATE_TASK_SPEC_FILE_FIELD): invocation.get(DELEGATE_TASK_SPEC_FILE_FIELD).filter(|value| !value.is_null()),
    (DELEGATE_REVIEWER_CONTEXT_FILE_FIELD): invocation
      .get(DELEGATE_REVIEWER_CONTEXT_FILE_FIELD)
      .filter(|value| !value.is_null()),
    (KEEP_WORKTREE_FIELD): invocation.get(KEEP_WORKTREE_FIELD),
    (DELEGATE_BACKEND_FIELD): invocation.get(DELEGATE_BACKEND_FIELD).filter(|value| !value.is_null()),
  })
}

async fn delegate_task(
  State(runtime): State<Arc<TaskRuntime>>,
  request: axum::http::Request<Body>,
) -> Response {
  let features = Arc::clone(&runtime.features);
  let (parts, stream) = request.into_parts();
  let json = match extract::read_json(&parts.headers, stream).await {
    Ok(json) => json,
    Err(response) => return *response,
  };
  let request = match parse_delegate_request(json) {
    Ok(request) => request,
    Err(response) => return *response,
  };
  if let Err(detail) = delegate_field_contract(&request) {
    return responses::json(StatusCode::BAD_REQUEST, &json!({ "detail": detail }));
  }
  let caller_identity = match caller::resolve_caller(&parts.headers, &features) {
    Ok(caller) => caller,
    Err(response) => return response,
  };
  let session_meta = match features.store.get_session(&request.session_id).await {
    Ok(Some(meta)) => meta,
    Ok(None) => {
      return responses::json(
        StatusCode::NOT_FOUND,
        &json!({ "detail": SESSION_NOT_FOUND_DETAIL }),
      );
    }
    Err(error) => return task_http_error(error),
  };

  if let Err(error) = features.store.check_task_authorization(&request.session_id) {
    return task_http_error(error);
  }
  let session = request.session_id.clone();
  delegation::run_detached(session, run_delegation(runtime, request, caller_identity, session_meta))
    .await
}

async fn run_delegation(
  runtime: Arc<TaskRuntime>,
  request: DelegateRequest,
  caller_identity: CallerIdentity,
  session_meta: SessionMetadata,
) -> Response {
  let features = Arc::clone(&runtime.features);
  if request.bound_task.is_some() {
    return match delegate_bound_round(&runtime, &request, &caller_identity).await {
      Ok(response) => responses::json(StatusCode::OK, &response),
      Err(error) => delegate_error_response(error),
    };
  }
  let cfg = match features.config.get() {
    Ok(cfg) => cfg,
    Err(error) => return responses::internal_error("RuntimeError", error.to_string()),
  };
  let mut task_spec = delegate_task_spec(&request);
  if let Err(refusal) = crate::retired_branches::check(
    &cfg.github.retired_branches,
    task_spec.repo_path.as_deref(),
    task_spec.base_branch.as_deref(),
  )
  .await
  {
    return delegate_error_response(DelegateError::Refused(StatusCode::BAD_REQUEST, refusal));
  }
  if let Err(refusal) = crate::direct_landing::apply_at_dispatch(
    cfg.github.direct_land_repos.as_deref(),
    &mut task_spec.goal,
    task_spec.task_type,
    task_spec.repo_path.as_deref(),
  )
  .await
  {
    return delegate_error_response(DelegateError::Refused(StatusCode::BAD_REQUEST, refusal));
  }
  match crate::force_push_grant::default_branch_dispatch_refusal(
    cfg.github.direct_land_repos.as_deref(),
    &task_spec,
  )
  .await
  {
    Ok(None) => {}
    Ok(Some(refusal)) | Err(refusal) => {
      return delegate_error_response(DelegateError::Refused(StatusCode::BAD_REQUEST, refusal));
    }
  }
  lap("branch_policy");
  let mut allowed = vec![cfg.charliebot_home.as_path()];
  if let Some(repo_path) = task_spec.repo_path.as_deref() {
    allowed.push(std::path::Path::new(repo_path));
  }
  if let Err(error) = crate::expected_outputs::validate_for_task(
    &task_spec.goal,
    task_spec.repo_path.as_deref(),
    request.task_type,
    std::path::Path::new(&cfg.paths.worktree_dir),
    &allowed,
  ) {
    return delegate_error_response(DelegateError::Refused(
      StatusCode::BAD_REQUEST,
      error.to_string(),
    ));
  }
  if let Err(refusal) =
    crate::existing_pr_landing::refuse_existing_pr_landing(&task_spec.goal, task_spec.task_type)
  {
    return delegate_error_response(DelegateError::Refused(StatusCode::BAD_REQUEST, refusal));
  }
  if let Err(refusal) = crate::web_demo_spec::refuse_unnamed_web_demo(
    &task_spec.goal,
    task_spec.task_type,
    task_spec.repo_path.as_deref().map(std::path::Path::new),
  ) {
    return delegate_error_response(DelegateError::Refused(StatusCode::BAD_REQUEST, refusal));
  }
  lap("spec_checks");
  // The CLI runs the same two checks before it posts, so a request that skips the CLI meets them here. Both block on
  // git and filesystem reads, so they run off the async workers.
  let source_check = delegate_sources::check_off_runtime(
    task_spec.goal.clone(),
    request.repo_path.clone().map(PathBuf::from).zip(request.base_branch.clone()),
    vec![cfg.charliebot_home.clone()],
    cfg.paths.workspace_dirs.clone(),
    request.repo_path.is_none() && request.task_type == TaskType::Implement,
  )
  .await;
  let base_tip = match source_check {
    Ok(base_tip) => base_tip,
    Err(error) => {
      return delegate_error_response(DelegateError::Refused(
        StatusCode::BAD_REQUEST,
        error.to_string(),
      ));
    }
  };
  lap("source_check");
  let dispatcher = (&*features.store, request.session_id.as_str());
  if let Err(error) = expected_outputs_pushable::check(&task_spec, Some(dispatcher)).await {
    return delegate_error_response(error.into());
  }
  lap("push_check");
  // The child task's id as `create_task_locked` derives it, which keys the child's pending hold at its dispatch.
  let child_session_id =
    control_events::stable_task_id(Some(&request.session_id), &delegate_request_id(&request));
  // A replay returns the child it already created, wherever the base branch has moved since.
  match features.store.get_session(&child_session_id).await {
    Ok(Some(_)) => {}
    Ok(None) => {
      let judged = crate::base_branch_check::check(
        &features.store,
        &request.session_id,
        &task_spec,
        base_tip.as_deref(),
      )
      .await;
      if let Err(refusal) = judged {
        return delegate_error_response(DelegateError::Refused(StatusCode::BAD_REQUEST, refusal));
      }
    }
    Err(error) => return task_http_error(error),
  }
  lap("base_check");
  let pool = Arc::clone(&runtime.pool);
  // An explicit --backend names the backend. Otherwise the router chooses when backends.routing is set, and the pool
  // path runs when routing is unset or the router gives no answer.
  let named_backend = request.backend.as_deref();
  let mut route = None;
  let routed_backend = if named_backend.is_none()
    && matches!(
      request.task_type,
      TaskType::Implement | TaskType::QuickEdit | TaskType::ScriptRun | TaskType::Verify
    )
    && cfg.backends.routing.is_some()
  {
    // The router reads the delegating session's backend id itself, pool id included: a session answer hands that id to
    // the child, and a pool-id child picks its own member.
    let session_backend = session_meta.backend.clone();
    // A verify leaves out the model the session runs on now. A pool id stays eligible, and its selected member leaves
    // that same model out.
    let avoided = if request.task_type == TaskType::Verify {
      match crate::spawner_backends::session_current_member(&cfg, &features.store, &session_meta) {
        Ok(member) => Some(member),
        Err(error) => {
          return responses::json(StatusCode::BAD_REQUEST, &json!({ "detail": error.to_string() }));
        }
      }
    } else {
      None
    };
    let candidates = cfg
      .backends
      .options
      .iter()
      .map(|option| option.id.as_str())
      .chain(cfg.backends.pools.iter().map(|pool| pool.id.as_str()))
      .filter(|id| avoided.as_deref() != Some(*id))
      .map(str::to_string)
      .collect::<Vec<_>>();
    let role = request.task_type.as_str();
    let decided = match pool
      .route(&cfg, role, &request.description, &candidates, Some(&session_backend))
      .await
    {
      Ok(answer) => match pool.decide(&cfg, role, answer) {
        Ok(decided) => decided,
        Err(error) => {
          return responses::json(StatusCode::BAD_REQUEST, &json!({ "detail": error.to_string() }));
        }
      },
      Err(error) => {
        tracing::warn!(
          target: "charliebot_tasks",
          request_id = %delegate_request_id(&request),
          session = %request.session_id,
          error = %error,
          "delegate_route_failed"
        );
        RoutedRequest::failed(&error)
      }
    };
    route = Some(decided.route);
    match decided.target {
      RouteTarget::Backend(backend_id) | RouteTarget::Cooling(backend_id) => Some(backend_id),
      RouteTarget::NotRouted => None,
    }
  } else {
    None
  };
  lap("route");
  let resolved = if let Some(routed_backend) = routed_backend {
    crate::spawner_backends::resolve_requested_subagent_backend_model(
      &cfg,
      &features.store,
      &request.session_id,
      Some(&routed_backend),
      request.task_type.into(),
      &pool,
      Some(&child_session_id),
      request.needs_images,
    )
    .await
    .map(Some)
  } else if matches!(request.task_type, TaskType::Verify | TaskType::ColdRead)
    && named_backend.is_none()
  {
    let class =
      if request.task_type == TaskType::Verify { CallClass::Verify } else { CallClass::ColdRead };
    let class_pool = crate::spawner_backends::class_pool_id(&cfg, class).map(str::to_string);
    crate::spawner_backends::select_verify_backend(
      &cfg,
      &features.store,
      &request.session_id,
      class,
      &[],
      &pool,
      request.needs_images,
    )
    .await
    .map(|resolved| {
      resolved.map(|(backend, model, _tried_backends)| {
        crate::spawner_backends::class_selected_backend(&cfg, class_pool.as_deref(), backend, model)
      })
    })
  } else {
    crate::spawner_backends::resolve_requested_subagent_backend_model(
      &cfg,
      &features.store,
      &request.session_id,
      named_backend,
      request.task_type.into(),
      &pool,
      Some(&child_session_id),
      request.needs_images,
    )
    .await
    .map(Some)
  };
  let subagent = match resolved {
    Ok(Some(subagent)) => subagent,
    Ok(None) => {
      return responses::json(
        StatusCode::BAD_REQUEST,
        &json!({ "detail": "no backend is available" }),
      );
    }
    Err(error) => {
      return responses::json(StatusCode::BAD_REQUEST, &json!({ "detail": error.to_string() }));
    }
  };
  lap("backend");
  match delegate_task_tree(
    &runtime,
    &request,
    &caller_identity,
    &task_spec,
    &subagent,
    route.as_ref(),
  )
  .await
  {
    Ok(response) => responses::json(StatusCode::OK, &response),
    Err(error) => delegate_error_response(error),
  }
}

fn delegate_error_response(error: DelegateError) -> Response {
  match error {
    DelegateError::Task(error) => task_http_error(error),
    DelegateError::Internal(error) => responses::internal_error("RuntimeError", error),
    DelegateError::Refused(status, detail) => responses::json(status, &json!({ "detail": detail })),
  }
}

enum DelegateError {
  Task(StoreError),
  Internal(String),
  /// A delegation the server refuses, with its status and the detail it answers.
  Refused(StatusCode, String),
}

impl From<Unpushable> for DelegateError {
  fn from(error: Unpushable) -> Self {
    match error {
      Unpushable::Refused(detail) => Self::Refused(StatusCode::BAD_REQUEST, detail),
      Unpushable::Failed(detail) => Self::Internal(detail),
    }
  }
}

/// A bound delegation: the round of a prompt task that the calling session binds. The task's kind, session, note and
/// host hold are checked first, each answering its refusal. The one-round check, the worker's creation and its run
/// registration then share the tree control lock, so a second delegation of the task cannot start between them.
async fn delegate_bound_round(
  runtime: &TaskRuntime,
  request: &DelegateRequest,
  caller_identity: &CallerIdentity,
) -> Result<Value, DelegateError> {
  let features = &runtime.features;
  let bound_task = request.bound_task.as_deref().expect("a bound delegation names its task");
  let readers = features
    .hooks
    .bound_round_readers()
    .map_err(|error| DelegateError::Internal(error.to_string()))?;
  let internal = |error: anyhow::Error| DelegateError::Internal(format!("{error:#}"));
  let binding =
    (readers.binding)(features, bound_task).await.map_err(internal)?.ok_or_else(|| {
      DelegateError::Refused(
        StatusCode::NOT_FOUND,
        format!("scheduled task {bound_task} does not exist"),
      )
    })?;
  if binding.session_id.as_deref() != Some(request.session_id.as_str()) {
    return Err(DelegateError::Refused(
      StatusCode::FORBIDDEN,
      format!("scheduled task {bound_task} is not bound to session {}", request.session_id),
    ));
  }
  let kind_refusal = match binding.kind {
    ScheduledKind::Prompt => None,
    ScheduledKind::Master => {
      Some("a mode: master task takes no bound delegation: its prompt goes to its session")
    }
    ScheduledKind::Steps => {
      Some("a steps task takes no bound delegation: the server runs its steps")
    }
    ScheduledKind::Handler => {
      Some("a handler task takes no bound delegation: the server runs its handler")
    }
  };
  if let Some(reason) = kind_refusal {
    return Err(DelegateError::Refused(
      StatusCode::BAD_REQUEST,
      format!("scheduled task {bound_task}: {reason}"),
    ));
  }
  lap("binding");
  let note = Some(request.description.as_str()).filter(|note| !note.is_empty());
  if note.is_some() && !binding.has_repo {
    return Err(DelegateError::Refused(
      StatusCode::BAD_REQUEST,
      format!("scheduled task {bound_task} has no repo: a session note needs a repo task"),
    ));
  }
  if let Some(reason) = binding.host_hold {
    return Err(DelegateError::Refused(StatusCode::CONFLICT, reason));
  }
  // A round in flight is refused before a member of the pool is selected; the same check runs again under the lock.
  if let Some(worker) =
    (readers.round_in_flight)(features, bound_task, &request.session_id).map_err(internal)?
  {
    return Err(round_in_flight_refusal(bound_task, &worker));
  }
  lap("round_in_flight");
  let mut round = match readers.round.start(features, bound_task, note).await.map_err(internal)? {
    ScheduledRoundStart::Ready(round) => round,
    ScheduledRoundStart::Refused(message) => {
      return Err(DelegateError::Refused(StatusCode::CONFLICT, message));
    }
  };
  lap("round_start");
  let cfg = features.config.get().map_err(|error| DelegateError::Internal(error.to_string()))?;
  crate::retired_branches::check(
    &cfg.github.retired_branches,
    round.task_spec.repo_path.as_deref(),
    round.task_spec.base_branch.as_deref(),
  )
  .await
  .map_err(|refusal| DelegateError::Refused(StatusCode::BAD_REQUEST, refusal))?;
  crate::direct_landing::apply_at_dispatch(
    cfg.github.direct_land_repos.as_deref(),
    &mut round.task_spec.goal,
    round.task_spec.task_type,
    round.task_spec.repo_path.as_deref(),
  )
  .await
  .map_err(|refusal| DelegateError::Refused(StatusCode::BAD_REQUEST, refusal))?;
  let mut allowed = vec![cfg.charliebot_home.as_path()];
  if let Some(repo_path) = round.task_spec.repo_path.as_deref() {
    allowed.push(std::path::Path::new(repo_path));
  }
  crate::expected_outputs::validate_with_allowed(
    &round.task_spec.goal,
    round.task_spec.repo_path.as_deref(),
    &allowed,
  )
  .map_err(|error| {
    DelegateError::Refused(
      StatusCode::BAD_REQUEST,
      format!("{error}; declare it in the prompt file or --note"),
    )
  })?;
  let mut round_spec = round.task_spec.clone();
  round_spec.force_push_branch = request.force_push_branch.clone();
  if let Some(refusal) = crate::force_push_grant::dispatch_refusal(&round_spec).map_err(internal)? {
    return Err(DelegateError::Refused(StatusCode::BAD_REQUEST, refusal));
  }
  let granted = cfg.github.direct_land_repos.as_deref();
  if let Some(refusal) =
    crate::force_push_grant::default_branch_dispatch_refusal(granted, &round_spec)
      .await
      .map_err(|error| DelegateError::Refused(StatusCode::BAD_REQUEST, error))?
  {
    return Err(DelegateError::Refused(StatusCode::BAD_REQUEST, refusal));
  }
  lap("spec_checks");
  let dispatcher = (&*features.store, request.session_id.as_str());
  expected_outputs_pushable::check(&round_spec, Some(dispatcher)).await?;
  lap("push_check");
  let create_request = CreateTask {
    request_id: round.request_id.clone(),
    task_parent_id: Some(request.session_id.clone()),
    profile: TaskProfile::Worker,
    task: Some(round_spec),
    name: None,
    backend: round.session_backend.clone(),
    group: None,
    session_id: None,
  };
  let caller = caller_identity.task_caller();
  let prepared = features.store.prepare_task_create(&create_request, &caller)?;
  lap("prepare");
  let guard = features.store.control_lock_after_tree_index()?.await?;
  lap("lock");
  if let Some(worker) =
    (readers.round_in_flight)(features, bound_task, &request.session_id).map_err(internal)?
  {
    return Err(round_in_flight_refusal(bound_task, &worker));
  }
  lap("recheck_in_flight");
  let child = features
    .store
    .create_prepared_task_locked(&guard, create_request, caller, Default::default(), prepared)
    .await?;
  let created_at = Instant::now();
  if round.session_backend.is_some() {
    let member =
      Map::from_iter([(model_pool::POOL_MEMBER_FIELD.to_string(), json!(round.run_backend))]);
    features
      .store
      .update_task_slot_fields_locked(&guard, &child.id, model_pool::OWNER, member)
      .await?;
  }
  let run_id = control_events::stable_run_id(&child.id, &format!("{}:work", round.request_id));
  let record = RunRecord {
    charliebot_home: None,
    id: run_id.clone(),
    session_id: child.id.clone(),
    kind: RunKind::Work,
    input_event_ids: Vec::new(),
    task_spec_hash: None,
    task_spec_ref: None,
    prompt_snapshot_ref: None,
    retry_of_run_id: None,
    review_of_run_id: None,
    backend: Some(round.run_backend.clone()),
    model: round.model.clone(),
    native_session_id: None,
    pid: None,
    pid_start: None,
    started_at: None,
    ended_at: None,
    exit_code: None,
    error: None,
    repo_path: round.task_spec.repo_path.clone(),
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
  };
  let task_spec_text = crate::execution::canonical_task_spec_text(Some(&round.task_spec))
    .map_err(|error| DelegateError::Internal(error.to_string()))?;
  features.store.register_run_locked(&guard, &child.id, record, task_spec_text.as_deref()).await?;
  guard.release().await?;
  let adapter = Arc::clone(&runtime.adapter);
  lap("store_write");
  adapter.launch_created_at(&child.id, &run_id, created_at)?;
  lap("launch");
  let mut task_event = json!({
    "type": event_types::TASK_DELEGATED,
    "thread_id": run_id,
    "description": request.description,
    "backend": round.run_backend,
    "model": round.model.as_deref().unwrap_or_default(),
    event_types::CHILD_SESSION_ID: child.id,
  });
  // The pool id is the child's session backend; a single-option child carries none.
  if let Some(pool) = &round.session_backend {
    task_event[event_types::POOL] = json!(pool);
  }
  features.store.persist_and_broadcast(&request.session_id, task_event).await?;
  lap("announce");
  tracing::info!(target: "charliebot_tasks", session = %request.session_id, child = %child.id, run_id, bound_task, "task_delegated_bound_round");
  Ok(json!({
    "session_id": child.id,
    PARENT_SESSION_ID: request.session_id,
    (event_types::RUN_ID): run_id,
    "thread_id": run_id,
    "description": request.description,
  }))
}

fn round_in_flight_refusal(bound_task: &str, worker: &str) -> DelegateError {
  DelegateError::Refused(
    StatusCode::CONFLICT,
    format!(
      "a round of scheduled task {bound_task} is in flight in worker {worker}; it starts nothing new"
    ),
  )
}

impl From<StoreError> for DelegateError {
  fn from(error: StoreError) -> Self {
    Self::Task(error)
  }
}

async fn delegate_task_tree(
  runtime: &TaskRuntime,
  request: &DelegateRequest,
  caller_identity: &CallerIdentity,
  task_spec: &TaskSpec,
  subagent: &SubagentBackend,
  route: Option<&BackendRoute>,
) -> Result<Value, DelegateError> {
  let features = &runtime.features;
  let caller = caller_identity.task_caller();
  let request_id = delegate_request_id(request);
  let name = if request.task_type == TaskType::ColdRead {
    let path =
      request.cold_read.as_ref().expect("cold-read field contract was checked").page_path.as_str();
    Some(format!(
      "Cold read: {}",
      std::path::Path::new(path).file_name().and_then(|name| name.to_str()).unwrap_or_default()
    ))
  } else {
    None
  };
  let create_request = CreateTask {
    request_id: request_id.clone(),
    task_parent_id: Some(request.session_id.clone()),
    profile: TaskProfile::Worker,
    task: Some(task_spec.clone()),
    name,
    backend: Some(subagent.session_backend.clone()),
    group: None,
    session_id: None,
  };
  features.store.runtime_gate(&create_request, &caller)?;
  let prepared = features.store.prepare_task_create(&create_request, &caller)?;
  lap("prepare");
  let lock_holder = features.store.control_lock_holder();
  let guard = features.store.control_lock_after_tree_index()?.await?;
  lap_with("lock", lock_holder);
  let child = features
    .store
    .create_prepared_task_locked(&guard, create_request, caller, Default::default(), prepared)
    .await?;
  let created_at = Instant::now();
  let state = features.store.task_state(&child.id)?;
  // A reused request id replays its child only with the backend and spec the child was created with; a request that
  // differs in either starts nothing. The backend compared is the one this request resolves to, so an omitted flag
  // replays when it resolves to the same backend.
  if let Some(detail) = delegate_replay::replay_mismatch_detail(
    &child,
    &request_id,
    &subagent.session_backend,
    task_spec,
    &state,
  )? {
    return Err(DelegateError::Refused(StatusCode::CONFLICT, detail));
  }
  // A finished child takes no launch, whether or not this request's work run exists: the launcher would withhold its
  // run and report the withheld run to the parent as blocked. The repeat is refused here instead.
  if state != "open" {
    tracing::info!(
      target: "charliebot_tasks",
      parent = %request.session_id,
      child = %child.id,
      state = %state,
      "delegate_child_closed"
    );
    return Err(DelegateError::Refused(
      StatusCode::CONFLICT,
      format!(
        "delegated child {} is {state}; pass a new --request-id to delegate a new worker",
        child.id
      ),
    ));
  }
  let run_id = control_events::stable_run_id(&child.id, &format!("{request_id}:work"));
  let existing = features.store.read_run_sync(&child.id, &run_id)?;
  if existing.is_none() {
    if let Some(route) = route {
      let slot_fields = Map::from_iter([("route".to_string(), json!(route))]);
      features
        .store
        .update_task_slot_fields_locked(
          &guard,
          &child.id,
          charliebot_agents::backend_pool::METADATA_OWNER,
          slot_fields,
        )
        .await?;
    }
    let record = RunRecord {
      charliebot_home: None,
      id: run_id.clone(),
      session_id: child.id.clone(),
      kind: RunKind::Work,
      input_event_ids: Vec::new(),
      task_spec_hash: None,
      task_spec_ref: None,
      prompt_snapshot_ref: None,
      retry_of_run_id: None,
      review_of_run_id: None,
      backend: Some(subagent.run_backend.clone()),
      model: subagent.model.clone(),
      native_session_id: None,
      pid: None,
      pid_start: None,
      started_at: None,
      ended_at: None,
      exit_code: None,
      error: None,
      repo_path: request.repo_path.clone(),
      base_branch: request.base_branch.clone(),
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
    };
    let task_spec_text = crate::execution::canonical_task_spec_text(Some(task_spec))
      .map_err(|error| DelegateError::Internal(error.to_string()))?;
    // A child that keeps a pool id records the member its work run launches on, under the lock that registers that run.
    if subagent.session_backend != subagent.run_backend {
      let member =
        Map::from_iter([(model_pool::POOL_MEMBER_FIELD.to_string(), json!(subagent.run_backend))]);
      features
        .store
        .update_task_slot_fields_locked(&guard, &child.id, model_pool::OWNER, member)
        .await?;
    }
    features
      .store
      .register_run_locked(&guard, &child.id, record, task_spec_text.as_deref())
      .await?;
  }
  lap("store_write");
  guard.release().await?;
  lap("sync");
  let adapter = Arc::clone(&runtime.adapter);
  adapter.launch_created_at(&child.id, &run_id, created_at)?;
  let mut task_event = json!({
    "type": charliebot_core::event_types::TASK_DELEGATED,
    "thread_id": run_id,
    "description": request.description,
    "backend": subagent.run_backend,
    "model": subagent.model.as_deref().unwrap_or_default(),
    event_types::CHILD_SESSION_ID: child.id,
    "route": route,
    charliebot_core::event_types::DELEGATE_INVOCATION: delegate_invocation_event_payload(request),
  });
  // A child whose session backend is a pool runs its member under the pool id; a single-option child names no pool.
  if subagent.session_backend != subagent.run_backend {
    task_event[event_types::POOL] = json!(subagent.session_backend);
  }
  features.store.persist_and_broadcast(&request.session_id, task_event).await?;
  lap("announce");
  tracing::info!(target: "charliebot_tasks", session = %request.session_id, child = %child.id, run_id, "task_delegated_task_tree");
  Ok(json!({
    "session_id": child.id,
    PARENT_SESSION_ID: request.session_id,
    (event_types::RUN_ID): run_id,
    "thread_id": run_id,
    "description": request.description,
  }))
}

async fn require_session(
  features: &FeatureContext,
  session_id: &str,
) -> Result<bool, Box<Response>> {
  match features.store.get_session(session_id).await {
    Ok(Some(_)) => Ok(true),
    Ok(None) => Ok(false),
    Err(error) => Err(Box::new(task_http_error(error))),
  }
}

async fn send_message(
  State(runtime): State<Arc<TaskRuntime>>,
  Path(session_id): Path<String>,
  request: axum::http::Request<Body>,
) -> Response {
  let features = Arc::clone(&runtime.features);
  let (parts, stream) = request.into_parts();
  let json = match extract::read_json(&parts.headers, stream).await {
    Ok(json) => json,
    Err(response) => return *response,
  };
  match require_session(&features, &session_id).await {
    Ok(true) => {}
    Ok(false) => {
      return responses::json(
        StatusCode::NOT_FOUND,
        &json!({ "detail": SESSION_NOT_FOUND_DETAIL }),
      );
    }
    Err(response) => return *response,
  }
  let caller = match caller::resolve_caller(&parts.headers, &features) {
    Ok(caller) => caller,
    Err(response) => return response,
  };
  let ValidatedJson(request) = match ValidatedJson::<SendMessageRequest>::from_json(json) {
    Ok(request) => request,
    Err(response) => return *response,
  };
  // A run token's message is stored as its session's. Any other message is stored as the user's own words, so only the
  // user may send it.
  if caller.claims().is_none()
    && let Some(refusal) = caller.user_step_refusal("writing a chat message as the user")
  {
    return responses::http_exception_with_detail(StatusCode::FORBIDDEN, &refusal);
  }
  let uploaded_files = request.uploaded_files;
  let input_mode = request.input_mode.unwrap_or(None);
  let event_type = dispatch::input_event_type_for_caller(&caller);
  let (from_session, from_session_name) = if event_type == charliebot_core::event_types::USER {
    (None, None)
  } else {
    dispatch::agent_provenance(&caller)
  };
  let files = uploaded_files
    .into_iter()
    .map(|file| {
      let mut value = json!({ "filename": file.filename, "path": file.path });
      if let Some(size) = file.size {
        value["size"] = json!(size);
      }
      value
    })
    .collect::<Vec<_>>();
  let fields = json!({
    (event_types::REQUEST_ID): request.request_id.clone(),
    (event_types::UPLOADED_FILES): files,
    (event_types::FROM_SESSION): from_session,
    (event_types::FROM_SESSION_NAME): from_session_name,
    (event_types::INPUT_MODE): input_mode,
  });
  let actor = if event_type == charliebot_core::event_types::USER {
    control_events::ACTOR_USER
  } else {
    control_events::ACTOR_AGENT
  };
  // The admitted input and its dispatch run to their end: a caller that leaves does not leave the input undispatched.
  let admit_and_dispatch = {
    let dispatch = Arc::clone(&runtime.dispatch);
    let session_id = session_id.clone();
    let content = request.content.clone();
    async move {
      let started = Instant::now();
      let (admitted, admit_steps) =
        time_steps(dispatch.admit_input(&session_id, event_type, &content, actor, fields)).await;
      let admitted = admitted?;
      let admit_ms = started.elapsed().as_millis() as u64;
      let (decision, dispatch_steps) = time_steps(async {
        let decision = dispatch.dispatch_pending(&session_id).await;
        lap("remaining");
        decision
      })
      .await;
      tracing::info!(
        target: "charliebot_tasks",
        session = %session_id,
        admit_ms,
        %admit_steps,
        dispatch_ms = started.elapsed().as_millis() as u64 - admit_ms,
        %dispatch_steps,
        "chat_message_dispatched"
      );
      Ok::<_, StoreError>((admitted, decision))
    }
  };
  let (admitted, dispatched) = match detached_run::run_to_end(admit_and_dispatch).await {
    Ok(pair) => pair,
    Err(error) => return task_http_error(error),
  };
  let mut dispatch_error = None;
  let decision = match dispatched {
    Ok(decision) => decision,
    Err(
      error @ (StoreError::Conflict(_)
      | StoreError::Forbidden(_)
      | StoreError::Invalid(_)
      | StoreError::NotFound(_)),
    ) => {
      let message = error.to_string();
      tracing::warn!(
        target: "charliebot_tasks",
        session = %session_id,
        request_id = %request.request_id,
        input_event_id = %admitted.get("id").and_then(CompactValue::as_str).expect("admitted input event has an id"),
        error = %message,
        "send_message_dispatch_failed"
      );
      dispatch_error = Some(message);
      json!({"launch": false})
    }
    Err(error) => return task_http_error(error),
  };
  tracing::info!(
    target: "charliebot_tasks",
    session = %session_id,
    content_chars = request.content.chars().count(),
    uploaded_files_count = files.len(),
    "send_message"
  );
  let Some(launch) = decision.get("launch").and_then(Value::as_bool) else {
    return responses::internal_error(
      "RuntimeError",
      "dispatch decision has no boolean launch field".to_string(),
    );
  };
  let Some(input_event_id) = admitted.get("id").and_then(CompactValue::as_str) else {
    return responses::internal_error("RuntimeError", "admitted input event has no id".to_string());
  };
  let mut response = json!({
    "status": "accepted",
    (event_types::INPUT_EVENT_ID): input_event_id,
    "launch": launch,
  });
  if let Some(reason) = decision
    .get("reason")
    .filter(|value| !value.is_null() && value.as_str().is_some_and(|text| !text.is_empty()))
  {
    response["reason"] = reason.clone();
  }
  if let Some(dispatch_error) = dispatch_error {
    response["dispatch_error"] = json!(dispatch_error);
  }
  responses::json(StatusCode::ACCEPTED, &response)
}

/// The agent relay behind `charliebot session send`: one `agent_message` admitted into the target session, then
/// dispatched. The sender is the caller's session: the one its run token binds, or the one its caller-session header
/// names. An over-limit message is refused before any lookup.
async fn session_message(
  State(runtime): State<Arc<TaskRuntime>>,
  request: axum::http::Request<Body>,
) -> Response {
  let features = Arc::clone(&runtime.features);
  let (parts, stream) = request.into_parts();
  let json = match extract::read_json(&parts.headers, stream).await {
    Ok(json) => json,
    Err(response) => return *response,
  };
  let ValidatedJson(request) = match ValidatedJson::<SessionMessageRequest>::from_json(json) {
    Ok(request) => request,
    Err(response) => return *response,
  };
  let weighted_chars = text_length::weighted_length(&request.content);
  if weighted_chars > MAX_AGENT_MESSAGE_WEIGHTED_CHARS {
    tracing::info!(
      target: "charliebot_tasks",
      target_session = %request.target_session_id,
      weighted_chars,
      limit = MAX_AGENT_MESSAGE_WEIGHTED_CHARS,
      "session_message_refused"
    );
    let detail = format!(
      "Message is {weighted_chars} weighted characters; the limit is {MAX_AGENT_MESSAGE_WEIGHTED_CHARS}.\n\
       CJK characters, CJK punctuation, and fullwidth characters count 2.\n\
       Write the long content to a file. Send a short message with the conclusion,\n\
       the request, and the file path."
    );
    return responses::json(StatusCode::UNPROCESSABLE_ENTITY, &json!({ "detail": detail }));
  }
  let identity = match caller::resolve_caller(&parts.headers, &features) {
    Ok(caller) => caller,
    Err(response) => return response,
  };
  let Some(sender_id) = identity.session_id() else {
    return responses::json(
      StatusCode::UNPROCESSABLE_ENTITY,
      &json!({ "detail": session_relay::NO_CALLER_SESSION_DETAIL }),
    );
  };
  let caller = match features.store.get_session(sender_id).await {
    Ok(Some(caller)) => caller,
    Ok(None) => {
      return responses::json(
        StatusCode::NOT_FOUND,
        &json!({ "detail": SESSION_NOT_FOUND_DETAIL }),
      );
    }
    Err(error) => return task_http_error(error),
  };
  let target = match features.store.get_session(&request.target_session_id).await {
    Ok(Some(target)) => target,
    Ok(None) => {
      return responses::json(
        StatusCode::NOT_FOUND,
        &json!({ "detail": "Target session not found" }),
      );
    }
    Err(error) => return task_http_error(error),
  };
  let request_id = identity.claims().map(|claims| {
    control_events::derived_agent_send_request_id(
      &claims.run_id,
      "session send",
      &request.target_session_id,
      &request.content,
    )
  });
  let fields = json!({
    (event_types::REQUEST_ID): request_id,
    (event_types::FROM_SESSION): caller.id,
    (event_types::FROM_SESSION_NAME): caller.name,
  });
  match session_relay::deliver(
    Arc::clone(&runtime.dispatch),
    request,
    sender_id.to_string(),
    target.name,
    fields,
  )
  .await
  {
    Ok(answer) => responses::json(StatusCode::OK, &answer),
    Err(error) => task_http_error(error),
  }
}

async fn cancel_chat(
  State(runtime): State<Arc<TaskRuntime>>,
  Path(session_id): Path<String>,
  headers: HeaderMap,
) -> Response {
  let features = Arc::clone(&runtime.features);
  if let Err(response) = caller::resolve_caller(&headers, &features) {
    return response;
  }
  if let Err(error) = features.store.load_task_meta(&session_id).await {
    return task_http_error(error);
  }
  // The stops and the notice run to their end: a caller that leaves between two stops must not leave the later runs
  // running.
  let stop = {
    let features = Arc::clone(&features);
    let session_id = session_id.clone();
    async move { chat_cancel::stop_live_runs(&features, &session_id).await }
  };
  let requested = match detached_run::run_to_end(stop).await {
    Ok(requested) => requested,
    Err(error) => return task_http_error(error),
  };
  if requested == 0 {
    return responses::json(StatusCode::NOT_FOUND, &json!({ "detail": "No active master agent" }));
  }
  responses::json(StatusCode::OK, &json!({ "ok": true }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RetryRunRequest {
  request_id: String,
  run_id: String,
}

async fn retry_run(
  State(runtime): State<Arc<TaskRuntime>>,
  Path(session_id): Path<String>,
  request: axum::http::Request<Body>,
) -> Response {
  let features = Arc::clone(&runtime.features);
  let (parts, stream) = request.into_parts();
  let json = match extract::read_json(&parts.headers, stream).await {
    Ok(json) => json,
    Err(response) => return *response,
  };
  match require_session(&features, &session_id).await {
    Ok(true) => {}
    Ok(false) => {
      return responses::json(
        StatusCode::NOT_FOUND,
        &json!({ "detail": SESSION_NOT_FOUND_DETAIL }),
      );
    }
    Err(response) => return *response,
  }
  let caller = match caller::resolve_caller(&parts.headers, &features) {
    Ok(caller) => caller,
    Err(response) => return response,
  };
  let ValidatedJson(request) = match ValidatedJson::<RetryRunRequest>::from_json(json) {
    Ok(request) => request,
    Err(response) => return *response,
  };
  if let Some(refusal) = caller.user_step_refusal("retrying a run") {
    return responses::http_exception_with_detail(StatusCode::FORBIDDEN, &refusal);
  }
  let cfg = match features.config.get() {
    Ok(cfg) => cfg,
    Err(error) => return responses::internal_error("RuntimeError", error.to_string()),
  };
  // The operator's retry is the manual resume that clears a node's upstream refusal, so the node's next boot and resume
  // run it again. The retry run, that clearing and its dispatch run to their end: a caller that leaves does not leave
  // the retry run undispatched.
  let retry = {
    let runtime = Arc::clone(&runtime);
    async move {
      let run = task_sessions::create_retry(
        &runtime.features.store,
        &cfg,
        &session_id,
        &request.request_id,
        &request.run_id,
        None,
        None,
      )
      .await?;
      runtime
        .adapter
        .clear_upstream_refusal(&session_id)
        .map_err(|error| StoreError::new(error.to_string()))?;
      runtime.dispatch.dispatch_pending(&session_id).await?;
      Ok::<_, StoreError>((session_id, run))
    }
  };
  let (session_id, run) = match detached_run::run_to_end(retry).await {
    Ok(pair) => pair,
    Err(error) => return task_http_error(error),
  };
  responses::json(
    StatusCode::OK,
    &json!({ "session_id": session_id, (event_types::RUN_ID): run.id }),
  )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelRunRequest {
  request_id: String,
}

async fn cancel_run(
  State(runtime): State<Arc<TaskRuntime>>,
  Path((session_id, run_id)): Path<(String, String)>,
  request: axum::http::Request<Body>,
) -> Response {
  let features = Arc::clone(&runtime.features);
  let (parts, stream) = request.into_parts();
  let json = match extract::read_json(&parts.headers, stream).await {
    Ok(json) => json,
    Err(response) => return *response,
  };
  let caller = match caller::resolve_caller(&parts.headers, &features) {
    Ok(caller) => caller,
    Err(response) => return response,
  };
  let ValidatedJson(request) = match ValidatedJson::<CancelRunRequest>::from_json(json) {
    Ok(request) => request,
    Err(response) => return *response,
  };
  let own_run = caller
    .claims()
    .is_some_and(|claims| claims.session_id == session_id && claims.run_id == run_id);
  if !own_run
    && let Some(refusal) = caller.user_step_refusal("stopping a run other than the caller's own")
  {
    return responses::http_exception_with_detail(StatusCode::FORBIDDEN, &refusal);
  }
  let result = match features.store.request_stop(&session_id, &run_id, &request.request_id).await {
    Ok(result) => result,
    Err(error) => return task_http_error(error),
  };
  let outcome = result.outcome.map(RunOutcomeKind::as_str);
  responses::json(
    StatusCode::OK,
    &json!({
      (event_types::RUN_ID): result.run_id,
      (event_types::STOP_REQUESTED): result.stop_requested,
      "outcome": outcome,
    }),
  )
}

/// The archive route's body. `non_child` archives a task outside the caller's own subtree.
#[derive(Deserialize)]
struct ArchiveTaskBody {
  request_id: String,
  #[serde(default, deserialize_with = "extract::non_null")]
  summary: Option<String>,
  #[serde(default, deserialize_with = "extract::non_null")]
  result_refs: Option<Vec<String>>,
  #[serde(default, deserialize_with = "extract::non_null")]
  run_ids: Option<Vec<String>>,
  #[serde(default, deserialize_with = "extract::non_null")]
  non_child: Option<bool>,
  #[serde(default, deserialize_with = "extract::non_null")]
  user_finished: Option<bool>,
}

/// The cancel route's body.
#[derive(Deserialize)]
struct CancelTaskBody {
  request_id: String,
  reason: String,
}

/// The task-inputs/acknowledge route's body.
#[derive(Deserialize)]
struct AcknowledgeTaskInputsBody {
  request_id: String,
  input_ids: Vec<String>,
  #[serde(default, deserialize_with = "extract::non_null")]
  note: Option<String>,
}

/// Read the body first, then the session and caller dependencies. The body is validated by the handler, after them.
#[allow(clippy::result_large_err)]
async fn body_session_caller(
  features: &Arc<FeatureContext>,
  request: Request<Body>,
) -> Result<(SessionMetadata, CallerIdentity, Option<Value>), Response> {
  let (mut parts, body) = request.into_parts();
  let json = match extract::read_json(&parts.headers, body).await {
    Ok(json) => json,
    Err(response) => return Err(*response),
  };
  let Path(session_id) = Path::<String>::from_request_parts(&mut parts, features)
    .await
    .map_err(IntoResponse::into_response)?;
  let meta = features.store.require_session(&session_id).await.map_err(task_http_error)?;
  let caller = CallerIdentity::from_request_parts(&mut parts, features)
    .await
    .map_err(IntoResponse::into_response)?;
  Ok((meta, caller, json))
}

/// `POST /api/sessions/{session_id}/archive`: an operator archives the open subtree; an agent's own manager task
/// archives after its Run succeeds, and an agent manager archives a task of its subtree, or another task with
/// `non_child`. All paths reach the one completion owner.
async fn archive_task(State(runtime): State<Arc<TaskRuntime>>, request: Request<Body>) -> Response {
  let features = Arc::clone(&runtime.features);
  let (meta, caller, json) = match body_session_caller(&features, request).await {
    Ok(parts) => parts,
    Err(response) => return response,
  };
  let ValidatedJson(fields) = match ValidatedJson::<ArchiveTaskBody>::from_json(json) {
    Ok(fields) => fields,
    Err(response) => return *response,
  };
  let completion = Arc::clone(&runtime.completion);
  let evidence = CompletionEvidence {
    summary: fields.summary.unwrap_or_default(),
    result_refs: fields.result_refs.unwrap_or_default(),
    run_ids: fields.run_ids.unwrap_or_default(),
    review_run_ids: Vec::new(),
    landing: None,
    user_finished: fields.user_finished.unwrap_or(false),
  };
  let non_child = fields.non_child.unwrap_or(false);
  let task_id = meta.id.clone();
  let request_id = fields.request_id;
  let archive = async move {
    completion.archive_task(&task_id, &request_id, &evidence, &caller, non_child).await
  };
  let (status, payload) = match detached_run::run_to_end(archive).await {
    Ok(result) => result,
    Err(error) => return task_http_error(error),
  };
  // An operator archive names the ids it archived; every other outcome answers the session detail.
  if status == 202 || payload.get("archived").is_some() {
    let status_code = if status == 202 { StatusCode::ACCEPTED } else { StatusCode::OK };
    return responses::json(status_code, &payload);
  }
  let detail = match session_detail_shown(&features.store, &meta.id) {
    Ok(detail) => detail,
    Err(error) => return task_http_error(error),
  };
  responses::json(StatusCode::OK, &detail)
}

async fn cancel_task(State(runtime): State<Arc<TaskRuntime>>, request: Request<Body>) -> Response {
  let features = Arc::clone(&runtime.features);
  let (meta, caller, json) = match body_session_caller(&features, request).await {
    Ok(parts) => parts,
    Err(response) => return response,
  };
  let ValidatedJson(fields) = match ValidatedJson::<CancelTaskBody>::from_json(json) {
    Ok(fields) => fields,
    Err(response) => return *response,
  };
  let completion = Arc::clone(&runtime.completion);
  let task_id = meta.id.clone();
  let request_id = fields.request_id;
  let reason = fields.reason;
  let cancel = async move { completion.cancel_task(&task_id, &request_id, &reason, &caller).await };
  let result = match detached_run::run_to_end(cancel).await {
    Ok(result) => result,
    Err(error) => return task_http_error(error),
  };
  let mut detail = match session_detail_shown(&features.store, &meta.id) {
    Ok(detail) => detail,
    Err(error) => return task_http_error(error),
  };
  let detail = detail.as_object_mut().expect("session detail is a JSON object");
  let stopped_runs =
    result.get(completion::STOPPED_RUNS_FIELD).expect("cancel result has stopped_runs").clone();
  detail.insert(completion::STOPPED_RUNS_FIELD.to_string(), stopped_runs);
  let stopped_processes = result
    .get(completion::STOPPED_PROCESSES_FIELD)
    .expect("cancel result has stopped_processes")
    .clone();
  detail.insert(completion::STOPPED_PROCESSES_FIELD.to_string(), stopped_processes);
  let cancelled_triggers = result
    .get(completion::CANCELLED_TRIGGERS_FIELD)
    .expect("cancel result has cancelled_triggers")
    .clone();
  detail.insert(completion::CANCELLED_TRIGGERS_FIELD.to_string(), cancelled_triggers);
  let failures =
    result.get(completion::FAILURES_FIELD).expect("cancel result has failures").clone();
  detail.insert(completion::FAILURES_FIELD.to_string(), failures);
  responses::json(StatusCode::OK, &Value::Object(detail.clone()))
}

async fn acknowledge_task_inputs(
  State(runtime): State<Arc<TaskRuntime>>,
  request: Request<Body>,
) -> Response {
  let features = Arc::clone(&runtime.features);
  let (meta, caller, json) = match body_session_caller(&features, request).await {
    Ok(parts) => parts,
    Err(response) => return response,
  };
  let ValidatedJson(fields) = match ValidatedJson::<AcknowledgeTaskInputsBody>::from_json(json) {
    Ok(fields) => fields,
    Err(response) => return *response,
  };
  let completion = Arc::clone(&runtime.completion);
  match completion
    .acknowledge_inputs(
      &meta.id,
      &fields.request_id,
      &fields.input_ids,
      &fields.note.unwrap_or_default(),
      &caller,
    )
    .await
  {
    Ok(response) => responses::json(StatusCode::OK, &response),
    Err(error) => task_http_error(error),
  }
}

async fn unarchive_task(
  State(runtime): State<Arc<TaskRuntime>>,
  RequiredTaskSession(meta): RequiredTaskSession,
  caller: CallerIdentity,
) -> Response {
  if let Some(refusal) = caller.user_step_refusal("unarchiving a task") {
    return responses::http_exception_with_detail(StatusCode::FORBIDDEN, &refusal);
  }
  let completion = Arc::clone(&runtime.completion);
  match completion
    .restore_task(&meta.id, &Uuid::new_v4().to_string(), "sidebar unarchive", &caller)
    .await
  {
    Ok(response) => responses::json(StatusCode::OK, &json!({ "restored": response["restored"] })),
    Err(error) => task_http_error(error),
  }
}
#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use axum::body::{Body, to_bytes};
  use axum::http::{Method, Request, StatusCode, header};
  use charliebot_core::config::CREDENTIALS_FILENAME;

  use charliebot_core::run_token::{self, RunTokenClaims};
  use charliebot_services::route_claims::RouteClaims;
  use charliebot_services::{FeatureContext, RuntimeHooks};
  use charliebot_store::metadata::{SessionMetadata, TaskProfile};
  use charliebot_store::{CreateTask, RunKind, RunRecord, StoreError, StoreResult, TaskCaller};
  use futures_util::future::BoxFuture;
  use serde_json::{Value, json};
  use tower::ServiceExt;

  use super::*;

  mod send_cost;

  mod test_conditions_contract;

  #[test]
  fn matches_claims_each_route_and_refuses_empty_or_extra_segments() {
    let claimed = [
      "/api/chat/s/upload",
      "/api/chat/s/message",
      "/api/chat/s/cancel",
      "/api/sessions/s/retry",
      "/api/sessions/s/runs/r/cancel",
      "/api/sessions/s/archive",
      "/api/sessions/s/cancel",
      "/api/sessions/s/task-inputs/acknowledge",
      "/api/sessions/s/unarchive",
      "/api/internal/delegate",
      "/api/internal/session-message",
    ];
    let refused = [
      "/api/chat//upload",
      "/api/chat/s",
      "/api/chat/s/other",
      "/api/chat/s/upload/",
      "/api/sessions//retry",
      "/api/sessions/s/runs//cancel",
      "/api/sessions/s/runs/r/cancel/",
      "/api/sessions//task-inputs/acknowledge",
      "/api/sessions/s/retry/",
      "/api/internal/delegate/",
      "/api/internal/delegate/x",
      "/",
      "",
    ];
    let route_claims = RouteClaims::new(ROUTE_PATTERNS).expect("the route patterns are distinct");
    for path in claimed {
      assert!(route_claims.claims(path), "{path} should be claimed");
    }
    for path in refused {
      assert!(!route_claims.claims(path), "{path} should not be claimed");
    }
  }

  const INVALID_RUN_TOKEN: &str = "invalid-synthetic-run-token";

  /// The task objects over a synthetic home whose hooks are `hooks`, with no executor: an admitted input is recorded
  /// and no run launches, as a home without an execution adapter records it.
  fn feature_context(hooks: RuntimeHooks) -> (tempfile::TempDir, Arc<TaskRuntime>) {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
      home.path().join(CREDENTIALS_FILENAME),
      "charliebot:\n  access_key: synthetic-access-key\n",
    )
    .unwrap();
    let features = charliebot_services::test_home::features_over(home.path(), Arc::new(hooks));
    let tasks = crate::test_support::task_runtime_over(features);
    tasks.dispatch.set_executor(None);
    (home, tasks)
  }

  async fn send(
    router: &Router,
    method: Method,
    path: &str,
    body: &str,
  ) -> axum::response::Response {
    send_body(
      router,
      method,
      path,
      body.as_bytes().to_vec(),
      Some("application/json"),
      Some(&format!("Bearer {INVALID_RUN_TOKEN}")),
    )
    .await
  }

  async fn send_operator(
    router: &Router,
    path: &str,
    body: Vec<u8>,
    content_type: Option<&str>,
  ) -> Response {
    send_body(router, Method::POST, path, body, content_type, Some("Bearer synthetic-access-key"))
      .await
  }

  /// A session message under the access key from a process of `caller_session`.
  async fn send_with_key_from(router: &Router, caller_session: &str, body: Vec<u8>) -> Response {
    let request = Request::builder()
      .method(Method::POST)
      .uri("/api/internal/session-message")
      .header(header::AUTHORIZATION, "Bearer synthetic-access-key")
      .header(header::CONTENT_TYPE, "application/json")
      .header(run_token::CALLER_SESSION_HEADER, caller_session)
      .body(Body::from(body))
      .unwrap();
    router.clone().oneshot(request).await.unwrap()
  }

  async fn send_body(
    router: &Router,
    method: Method,
    path: &str,
    body: Vec<u8>,
    content_type: Option<&str>,
    authorization: Option<&str>,
  ) -> Response {
    let mut request = Request::builder().method(method).uri(path);
    if let Some(authorization) = authorization {
      request = request.header(header::AUTHORIZATION, authorization);
    }
    if let Some(content_type) = content_type {
      request = request.header(header::CONTENT_TYPE, content_type);
    }
    router.clone().oneshot(request.body(Body::from(body)).unwrap()).await.unwrap()
  }

  fn add_session(features: &FeatureContext, session_id: &str) {
    let metadata =
      SessionMetadata::new(session_id, "Synthetic task route session", TaskProfile::Manager);
    let directory = features.store.session_dir(session_id);
    std::fs::create_dir_all(directory.join("data")).unwrap();
    std::fs::write(
      directory.join("metadata.json"),
      metadata.to_json_string(&features.hooks.metadata_slots(), true),
    )
    .unwrap();
    std::fs::write(directory.join("data").join("chat_events.jsonl"), "").unwrap();
    features.store.invalidate_cache(session_id);
  }

  struct FailingExecutor;

  impl dispatch::DispatchExecutor for FailingExecutor {
    fn launch<'a>(
      &'a self,
      _session_id: &'a str,
      _pending_inputs: &'a [charliebot_store::ChatEvent],
      _launch_run_id: Option<&'a str>,
    ) -> BoxFuture<'a, StoreResult<Option<String>>> {
      Box::pin(async { Err(StoreError::conflict(vec!["run already active".to_string()])) })
    }
  }

  /// Assert the 202 body returned for a valid chat message when no executor launches a run.
  async fn assert_accepted(response: Response) {
    let status = response.status();
    let body = response_json(response).await;
    assert_eq!(status, StatusCode::ACCEPTED, "body: {body}");
    assert_eq!(body["status"], "accepted");
    assert!(body["input_event_id"].as_str().is_some_and(|id| !id.is_empty()), "body: {body}");
    assert_eq!(body["launch"], false);
    assert_eq!(body["reason"], "execution adapters register in the next stage");
  }

  async fn response_json(response: Response) -> Value {
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
  }

  async fn assert_validation(response: Response, error_type: &str, location: Value) {
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = response_json(response).await;
    assert_eq!(body["detail"][0]["type"], error_type);
    assert_eq!(body["detail"][0]["loc"], location);
  }

  fn utf16le_json(value: &str) -> Vec<u8> {
    let mut bytes = vec![0xFF, 0xFE];
    for unit in value.encode_utf16() {
      bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
  }

  async fn create_upload_session(features: &FeatureContext, session_id: &str) {
    features
      .store
      .create_task(
        CreateTask {
          request_id: format!("synthetic-upload-{session_id}"),
          task_parent_id: None,
          profile: TaskProfile::Manager,
          task: None,
          name: Some(format!("Synthetic {session_id}")),
          backend: Some("synthetic".to_string()),
          group: None,
          session_id: Some(session_id.to_string()),
        },
        TaskCaller::Operator,
        serde_json::Map::new(),
      )
      .await
      .expect("the upload test session is created");
  }

  async fn register_agent_run(features: &FeatureContext, session_id: &str, run_id: &str) -> String {
    let claims = RunTokenClaims {
      session_id: session_id.to_string(),
      run_id: run_id.to_string(),
      agent: "synthetic-agent".to_string(),
    };
    let record = RunRecord {
      charliebot_home: None,
      id: run_id.to_string(),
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
    };
    let guard = features.store.control_lock().await;
    features
      .store
      .register_run_locked(&guard, session_id, record, Some("synthetic run"))
      .await
      .unwrap();
    drop(guard);
    features.store.record_launch(session_id, run_id, 424242, "12345").await.unwrap();
    run_token::sign_run_token(&claims, "synthetic-access-key").unwrap()
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn session_message_replays_for_a_run_and_newly_admits_for_a_session_with_the_key() {
    let (_home, tasks) = feature_context(RuntimeHooks::new());
    let features = &tasks.features;
    create_upload_session(features, "synthetic-sender").await;
    create_upload_session(features, "synthetic-target").await;
    let token = register_agent_run(features, "synthetic-sender", "synthetic-run").await;
    let router = routes(&tasks);
    let body = br#"{"target_session_id":"synthetic-target","content":"same send"}"#;
    for _ in 0..2 {
      let response = send_body(
        &router,
        Method::POST,
        "/api/internal/session-message",
        body.to_vec(),
        Some("application/json"),
        Some(&format!("Bearer {token}")),
      )
      .await;
      assert_eq!(response.status(), StatusCode::OK);
    }
    for _ in 0..2 {
      let response = send_with_key_from(&router, "synthetic-sender", body.to_vec()).await;
      assert_eq!(response.status(), StatusCode::OK);
    }
    let response = send_operator(
      &router,
      "/api/internal/session-message",
      body.to_vec(),
      Some("application/json"),
    )
    .await;
    assert_eq!(
      response.status(),
      StatusCode::UNPROCESSABLE_ENTITY,
      "the user's own request names no caller session"
    );

    let events = features.store.load_chat_events_sync("synthetic-target").unwrap();
    let agent_sends: Vec<_> = events
      .iter()
      .filter(|event| event.get("type").and_then(CompactValue::as_str) == Some("agent_message"))
      .collect();
    let expected_request_id = format!(
      "agent-send-{}",
      &charliebot_core::text_repr::sha256_hex(
        "synthetic-run\0session send\0synthetic-target\0same send"
      )[..24]
    );
    assert_eq!(
      agent_sends.len(),
      3,
      "one replayed send of the run and two sends with the key: {agent_sends:?}"
    );
    assert_eq!(agent_sends[0]["request_id"], expected_request_id);
    assert!(agent_sends[1].get("request_id").is_none());
    assert!(agent_sends[2].get("request_id").is_none());
  }

  fn multipart_upload(path: &str, filename: &str, payload: &[u8]) -> Request<Body> {
    const BOUNDARY: &str = "synthetic-upload-boundary";
    let mut body = format!(
      "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
    )
    .into_bytes();
    body.extend_from_slice(payload);
    body.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
    Request::builder()
      .method(Method::POST)
      .uri(path)
      .header(header::CONTENT_TYPE, format!("multipart/form-data; boundary={BOUNDARY}"))
      .body(Body::from(body))
      .expect("the upload request builds")
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn task_routes_refuse_head_and_put_and_serve_post() {
    let (_home, tasks) = feature_context(RuntimeHooks::new());
    let _features = &tasks.features;
    let router = routes(&tasks);
    // The session dependency resolves before the caller, so
    // the four completion routes answer 404 for an unknown session before any credential check.
    let route_cases = [
      (
        "/api/chat/synthetic-session/message",
        r#"{"content":"synthetic message"}"#,
        StatusCode::NOT_FOUND,
      ),
      ("/api/chat/synthetic-session/cancel", "", StatusCode::UNAUTHORIZED),
      (
        "/api/sessions/synthetic-session/retry",
        r#"{"request_id":"synthetic-request","run_id":"synthetic-run"}"#,
        StatusCode::NOT_FOUND,
      ),
      (
        "/api/sessions/synthetic-session/runs/synthetic-run/cancel",
        r#"{"request_id":"synthetic-request"}"#,
        StatusCode::UNAUTHORIZED,
      ),
    ];
    // The three task-completion routes take the session first, so an unknown session is 404, not 401.
    let session_first_route_cases = [
      ("/api/sessions/synthetic-session/archive", r#"{"request_id":"synthetic-request"}"#),
      (
        "/api/sessions/synthetic-session/cancel",
        r#"{"request_id":"synthetic-request","reason":"synthetic"}"#,
      ),
      (
        "/api/sessions/synthetic-session/task-inputs/acknowledge",
        r#"{"request_id":"synthetic-request","input_ids":[]}"#,
      ),
      ("/api/sessions/synthetic-session/unarchive", "{}"),
    ];

    for (path, post_body, expected_status) in route_cases {
      let head = send(&router, Method::HEAD, path, "").await;
      assert_eq!(head.status(), StatusCode::METHOD_NOT_ALLOWED, "HEAD {path}");
      assert_eq!(head.headers()[header::ALLOW], "POST", "HEAD {path}");

      let put = send(&router, Method::PUT, path, "").await;
      assert_eq!(put.status(), StatusCode::METHOD_NOT_ALLOWED, "PUT {path}");
      assert_eq!(put.headers()[header::ALLOW], "POST", "PUT {path}");
      let body = to_bytes(put.into_body(), usize::MAX).await.unwrap();
      assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({ "detail": "Method Not Allowed" }),
        "PUT {path} body"
      );

      let post = send(&router, Method::POST, path, post_body).await;
      assert_eq!(post.status(), expected_status, "POST {path} must reach its handler");
    }

    // The removed close route is absent.
    let removed = send(
      &router,
      Method::POST,
      "/api/sessions/synthetic-session/complete",
      r#"{"request_id":"gone"}"#,
    )
    .await;
    assert_eq!(removed.status(), StatusCode::NOT_FOUND);

    for (path, post_body) in session_first_route_cases {
      let head = send(&router, Method::HEAD, path, "").await;
      assert_eq!(head.status(), StatusCode::METHOD_NOT_ALLOWED, "HEAD {path}");
      assert_eq!(head.headers()[header::ALLOW], "POST", "HEAD {path}");

      let put = send(&router, Method::PUT, path, "").await;
      assert_eq!(put.status(), StatusCode::METHOD_NOT_ALLOWED, "PUT {path}");
      assert_eq!(put.headers()[header::ALLOW], "POST", "PUT {path}");

      let post = send(&router, Method::POST, path, post_body).await;
      assert_eq!(post.status(), StatusCode::NOT_FOUND, "POST {path} must reach its handler");
    }
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn delegate_field_contract_and_unknown_session_match_recorded() {
    let (_home, tasks) = feature_context(RuntimeHooks::new());
    let _features = &tasks.features;
    let router = routes(&tasks);
    let missing_cold_read = send_operator(
      &router,
      "/api/internal/delegate",
      br#"{"session_id":"synthetic-missing","description":"synthetic","task_type":"cold-read"}"#
        .to_vec(),
      Some("application/json"),
    )
    .await;
    assert_eq!(missing_cold_read.status(), StatusCode::BAD_REQUEST);

    let incomplete_repo_pair = send_operator(
      &router,
      "/api/internal/delegate",
      br#"{"session_id":"synthetic-missing","description":"synthetic","repo_path":"/synthetic/repo"}"#.to_vec(),
      Some("application/json"),
    )
    .await;
    assert_eq!(incomplete_repo_pair.status(), StatusCode::BAD_REQUEST);

    let unknown_session = send_operator(
      &router,
      "/api/internal/delegate",
      br#"{"session_id":"synthetic-missing","description":"synthetic","task_type":"script-run"}"#
        .to_vec(),
      Some("application/json"),
    )
    .await;
    assert_eq!(unknown_session.status(), StatusCode::NOT_FOUND);
  }

  #[tokio::test]
  async fn a_bound_delegation_refuses_each_field_the_unbound_path_defaults_and_a_cron_id_outside_one()
   {
    let (_home, tasks) = feature_context(RuntimeHooks::new());
    let _features = &tasks.features;
    let router = routes(&tasks);
    for field in [
      r#""backend":null"#,
      r#""task_type":"implement""#,
      r#""keep_worktree":false"#,
      r#""repo_path":null"#,
      r#""base_branch":null"#,
      r#""request_id":"synthetic""#,
      r#""delegate_invocation":null"#,
      r#""cold_read":null"#,
    ] {
      let body = format!(
        r#"{{"session_id":"synthetic-missing","description":"","bound_task":"synthetic",{field}}}"#
      );
      let response = send_operator(
        &router,
        "/api/internal/delegate",
        body.into_bytes(),
        Some("application/json"),
      )
      .await;
      assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{field}");
    }
    let cron_id = br#"{"session_id":"synthetic-missing","description":"synthetic","request_id":"cron:synthetic:2026-11-18T00:00:00.000000+00:00:leaf"}"#;
    let response =
      send_operator(&router, "/api/internal/delegate", cron_id.to_vec(), Some("application/json"))
        .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn delegate_checks_the_runtime_gate_before_creating_a_child() {
    let (_home, tasks) = feature_context(RuntimeHooks::new());
    let features = &tasks.features;
    create_upload_session(features, "synthetic-manager").await;
    features
      .store
      .append_chat_event(
        "synthetic-manager",
        json!({"type": "task_closed", "outcome": "completed"}),
      )
      .await
      .unwrap();
    let before_children = features.store.child_ids("synthetic-manager").unwrap();
    let before_events = features.store.load_chat_events_sync("synthetic-manager").unwrap();
    let router = routes(&tasks);
    let response = send_operator(
      &router,
      "/api/internal/delegate",
      br#"{"session_id":"synthetic-manager","description":"synthetic task","task_type":"script-run"}"#.to_vec(),
      Some("application/json"),
    )
    .await;

    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(features.store.child_ids("synthetic-manager").unwrap(), before_children);
    assert_eq!(features.store.load_chat_events_sync("synthetic-manager").unwrap(), before_events);
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn chat_upload_saves_file_name_and_overwrites_existing_file() {
    let (_home, tasks) = feature_context(RuntimeHooks::new());
    let features = &tasks.features;
    const SESSION_ID: &str = "synthetic-upload-session";
    create_upload_session(features, SESSION_ID).await;
    let router = routes(&tasks);
    let config = features.config.get().unwrap();
    let uploads_dir = config.sessions_dir().join(SESSION_ID).join("uploads");

    let response = router
      .clone()
      .oneshot(multipart_upload(
        &format!("/api/chat/{SESSION_ID}/upload"),
        "../synthetic.txt",
        b"first",
      ))
      .await
      .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    let saved_path = uploads_dir.join("synthetic.txt").canonicalize().unwrap();
    assert_eq!(
      body,
      json!({"filename": "../synthetic.txt", "path": saved_path.to_string_lossy(), "size": 5})
    );
    assert_eq!(std::fs::read(&saved_path).unwrap(), b"first");

    let response = router
      .clone()
      .oneshot(multipart_upload(
        &format!("/api/chat/{SESSION_ID}/upload"),
        "synthetic.txt",
        b"replacement",
      ))
      .await
      .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(std::fs::read(&saved_path).unwrap(), b"replacement");

    let response = router
      .oneshot(multipart_upload(&format!("/api/chat/{SESSION_ID}/upload"), "", b"nameless"))
      .await
      .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    let nameless_path = uploads_dir.join("upload").canonicalize().unwrap();
    assert_eq!(body, json!({"filename": "", "path": nameless_path.to_string_lossy(), "size": 8}));
    assert_eq!(std::fs::read(nameless_path).unwrap(), b"nameless");
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn chat_upload_copies_a_payload_across_the_copy_buffer_boundary() {
    let (_home, tasks) = feature_context(RuntimeHooks::new());
    let features = &tasks.features;
    const SESSION_ID: &str = "synthetic-large-upload-session";
    create_upload_session(features, SESSION_ID).await;
    let router = routes(&tasks);
    let config = features.config.get().unwrap();
    // Two and a half 1 MiB copy buffers plus three bytes: the copy crosses buffer boundaries and ends mid-buffer.
    let payload: Vec<u8> = (0..2_621_443_u32).map(|index| (index % 251) as u8).collect();

    let response = router
      .oneshot(multipart_upload(
        &format!("/api/chat/{SESSION_ID}/upload"),
        "synthetic-large.bin",
        &payload,
      ))
      .await
      .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    let saved_path =
      config.sessions_dir().join(SESSION_ID).join("uploads").join("synthetic-large.bin");
    assert_eq!(body["size"], payload.len());
    assert_eq!(std::fs::read(saved_path).unwrap(), payload);
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn chat_upload_checks_session_after_multipart_parsing() {
    let (_home, tasks) = feature_context(RuntimeHooks::new());
    let _features = &tasks.features;
    let response = routes(&tasks)
      .oneshot(multipart_upload(
        "/api/chat/synthetic-missing-session/upload",
        "synthetic.txt",
        b"content",
      ))
      .await
      .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(
      serde_json::from_slice::<Value>(&body).unwrap(),
      json!({ "detail": SESSION_NOT_FOUND_DETAIL })
    );
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn chat_upload_returns_server_error_when_upload_directory_is_a_file() {
    let (_home, tasks) = feature_context(RuntimeHooks::new());
    let features = &tasks.features;
    const SESSION_ID: &str = "synthetic-upload-failure";
    create_upload_session(features, SESSION_ID).await;
    let config = features.config.get().unwrap();
    let uploads_dir = config.sessions_dir().join(SESSION_ID).join("uploads");
    std::fs::write(&uploads_dir, b"not a directory").unwrap();

    let response = routes(&tasks)
      .oneshot(multipart_upload(
        &format!("/api/chat/{SESSION_ID}/upload"),
        "synthetic.txt",
        b"content",
      ))
      .await
      .unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(body.as_ref(), b"Internal Server Error");
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn chat_upload_reports_an_unwritable_destination_as_save_failure() {
    let (_home, tasks) = feature_context(RuntimeHooks::new());
    let features = &tasks.features;
    const SESSION_ID: &str = "synthetic-upload-unwritable";
    create_upload_session(features, SESSION_ID).await;
    let config = features.config.get().unwrap();
    let uploads_dir = config.sessions_dir().join(SESSION_ID).join("uploads");
    std::fs::create_dir_all(uploads_dir.join("synthetic.txt")).unwrap();

    let response = routes(&tasks)
      .oneshot(multipart_upload(
        &format!("/api/chat/{SESSION_ID}/upload"),
        "synthetic.txt",
        b"content",
      ))
      .await
      .unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(
      serde_json::from_slice::<Value>(&body).unwrap(),
      json!({ "detail": "Failed to save uploaded file" })
    );
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn send_message_model_reads_valid_utf16_and_defaulted_fields() {
    // A valid body answers 202; without an executor the
    // dispatch records "execution adapters register in the next stage"
    // so the body carries launch false with that reason.
    let (_home, tasks) = feature_context(RuntimeHooks::new());
    let features = &tasks.features;
    create_upload_session(features, "synthetic-session").await;
    let router = routes(&tasks);
    let path = "/api/chat/synthetic-session/message";
    let valid = r#"{"content":"synthetic message","request_id":"synthetic-send-1","uploaded_files":[{"filename":"sample.txt","path":"/tmp/sample.txt","size":2}],"input_mode":"chat"}"#;
    let response =
      send_operator(&router, path, valid.as_bytes().to_vec(), Some("application/json")).await;
    assert_accepted(response).await;

    // An absent uploaded_files key defaults to an empty list.
    let utf16 =
      utf16le_json(r#"{"content":"synthetic UTF-16 message","request_id":"synthetic-send-2"}"#);
    let response = send_operator(&router, path, utf16, Some("application/json")).await;
    assert_accepted(response).await;

    // Extra keys in the body are ignored.
    let response = send_operator(
      &router,
      path,
      br#"{"content":"extra fields are ignored","request_id":"synthetic-send-3","unknown":"value"}"#.to_vec(),
      Some("application/json"),
    )
    .await;
    assert_accepted(response).await;

    // Two files are accepted, and an uploaded file ignores its extra keys.
    let two_files = r#"{"content":"synthetic message","request_id":"synthetic-send-4","uploaded_files":[{"filename":"first.txt","path":"/tmp/first.txt","size":2},{"filename":"second.txt","path":"/tmp/second.txt","unknown":1}]}"#;
    let response =
      send_operator(&router, path, two_files.as_bytes().to_vec(), Some("application/json")).await;
    assert_accepted(response).await;
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn send_message_reports_the_first_field_error_in_key_order() {
    // serde stops at the first failing key of the body, so a wrong content and a bad item report only the content
    // error. The item's own error is checked in a request of its own below.
    let (_home, tasks) = feature_context(RuntimeHooks::new());
    let features = &tasks.features;
    create_upload_session(features, "synthetic-session").await;
    let router = routes(&tasks);
    let path = "/api/chat/synthetic-session/message";
    let response = send_operator(
      &router,
      path,
      br#"{"content":1,"request_id":"invalid-uploaded-file","uploaded_files":[{"filename":1,"path":"x"}]}"#.to_vec(),
      Some("application/json"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = response_json(response).await;
    assert_eq!(body["detail"].as_array().map(Vec::as_slice).unwrap().len(), 1);
    assert_eq!(body["detail"][0]["type"], "value_error");
    assert_eq!(body["detail"][0]["loc"], json!(["body", "content"]));
    assert_validation(
      send_operator(
        &router,
        path,
        br#"{"content":"x","request_id":"invalid-uploaded-file","uploaded_files":[{"filename":1,"path":"x"}]}"#
          .to_vec(),
        Some("application/json"),
      )
      .await,
      "value_error",
      json!(["body", "uploaded_files", 0, "filename"]),
    )
    .await;

    // A non-list uploaded_files reports the error at the field: the list check runs before the items.
    assert_validation(
      send_operator(
        &router,
        path,
        br#"{"content":"x","request_id":"invalid-upload-list","uploaded_files":"wrong"}"#.to_vec(),
        Some("application/json"),
      )
      .await,
      "value_error",
      json!(["body", "uploaded_files"]),
    )
    .await;

    // A non-object item reports its error at its index, with no trailing field: each list item is validated as the
    // model.
    assert_validation(
      send_operator(
        &router,
        path,
        br#"{"content":"x","request_id":"invalid-upload-item","uploaded_files":[42]}"#.to_vec(),
        Some("application/json"),
      )
      .await,
      "value_error",
      json!(["body", "uploaded_files", 0]),
    )
    .await;

    // An uploaded file requires path.
    assert_validation(
      send_operator(
        &router,
        path,
        br#"{"content":"x","request_id":"invalid-upload-path","uploaded_files":[{"filename":"x"}]}"#.to_vec(),
        Some("application/json"),
      )
      .await,
      "missing",
      json!(["body", "uploaded_files", 0, "path"]),
    )
    .await;
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn send_message_validation_reports_request_body_errors() {
    let (_home, tasks) = feature_context(RuntimeHooks::new());
    let features = &tasks.features;
    add_session(features, "synthetic-session");
    let router = routes(&tasks);
    let path = "/api/chat/synthetic-session/message";

    assert_validation(
      send_operator(&router, path, Vec::new(), Some("application/json")).await,
      "missing",
      json!(["body"]),
    )
    .await;
    assert_validation(
      send_operator(
        &router,
        path,
        br#"{"content":"synthetic message"}"#.to_vec(),
        Some("text/plain"),
      )
      .await,
      "model_attributes_type",
      json!(["body"]),
    )
    .await;
    assert_validation(
      send_operator(&router, path, br#"{"content":"#.to_vec(), Some("application/json")).await,
      "json_invalid",
      json!(["body"]),
    )
    .await;
    assert_validation(
      send_operator(&router, path, b"[]".to_vec(), Some("application/json")).await,
      "value_error",
      json!(["body"]),
    )
    .await;

    let wrong_types = [
      (r#"{"content":1}"#, "value_error", json!(["body", "content"])),
      (
        r#"{"content":"x","uploaded_files":"wrong"}"#,
        "value_error",
        json!(["body", "uploaded_files"]),
      ),
      (r#"{"content":"x","input_mode":1}"#, "value_error", json!(["body", "input_mode"])),
      (
        r#"{"content":"x","uploaded_files":[{"filename":1,"path":"x"}]}"#,
        "value_error",
        json!(["body", "uploaded_files", 0, "filename"]),
      ),
      (
        r#"{"content":"x","uploaded_files":[{"filename":"x","path":1}]}"#,
        "value_error",
        json!(["body", "uploaded_files", 0, "path"]),
      ),
      (
        r#"{"content":"x","uploaded_files":[{"filename":"x","path":"x","size":"large"}]}"#,
        "value_error",
        json!(["body", "uploaded_files", 0, "size"]),
      ),
    ];
    for (body, error_type, location) in wrong_types {
      assert_validation(
        send_operator(&router, path, body.as_bytes().to_vec(), Some("application/json")).await,
        error_type,
        location,
      )
      .await;
    }
    assert_validation(
      send_operator(&router, path, b"{}".to_vec(), Some("application/json")).await,
      "missing",
      json!(["body", "content"]),
    )
    .await;
    assert_validation(
      send_operator(
        &router,
        path,
        br#"{"content":"x","uploaded_files":[{}]}"#.to_vec(),
        Some("application/json"),
      )
      .await,
      "missing",
      json!(["body", "uploaded_files", 0, "filename"]),
    )
    .await;

    assert_validation(
      send_operator(
        &router,
        "/api/chat/synthetic-missing-session/message",
        br#"{"content":"#.to_vec(),
        Some("application/json"),
      )
      .await,
      "json_invalid",
      json!(["body"]),
    )
    .await;
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn send_message_requires_request_id_and_replays_one_event() {
    let (_home, tasks) = feature_context(RuntimeHooks::new());
    let features = &tasks.features;
    create_upload_session(features, "synthetic-request-session").await;
    let router = routes(&tasks);
    let path = "/api/chat/synthetic-request-session/message";

    for (body, error_type) in [
      (r#"{"content":"missing"}"#, "missing"),
      (r#"{"content":"empty","request_id":""}"#, "value_error"),
    ] {
      let response =
        send_operator(&router, path, body.as_bytes().to_vec(), Some("application/json")).await;
      assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
      let body = response_json(response).await;
      assert_eq!(body["detail"][0]["type"], error_type);
      assert_eq!(body["detail"][0]["loc"], json!(["body", "request_id"]));
    }

    let first = send_operator(
      &router,
      path,
      r#"{"content":"[Status · Waiting on you]\n1. ▸ Waiting on you · session synthetic-request-session · item 0123456789abcdef · since 2026-11-06T16:50:57Z\n   ↳ Done","request_id":"browser-send-1"}"#.as_bytes().to_vec(),
      Some("application/json"),
    )
    .await;
    let second = send_operator(
      &router,
      path,
      r#"{"content":"[Status · Waiting on you]\n1. ▸ Waiting on you · session synthetic-request-session · item 0123456789abcdef · since 2026-11-06T16:50:57Z\n   ↳ Done","request_id":"browser-send-1"}"#.as_bytes().to_vec(),
      Some("application/json"),
    )
    .await;
    let first_body = response_json(first).await;
    let second_body = response_json(second).await;
    assert_eq!(first_body["input_event_id"], second_body["input_event_id"]);
    let events = features.store.load_all_facts_view_sync("synthetic-request-session").unwrap();
    let inputs: Vec<_> = events
      .iter()
      .filter(|event| {
        event.get("request_id").and_then(CompactValue::as_str) == Some("browser-send-1")
      })
      .collect();
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0]["id"].as_str(), first_body["input_event_id"].as_str());
    assert_eq!(inputs[0]["type"], "user");
    assert_eq!(
      inputs[0]["content"],
      "[Status · Waiting on you]\n1. ▸ Waiting on you · session synthetic-request-session · item 0123456789abcdef · since 2026-11-06T16:50:57Z\n   ↳ Done"
    );
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn dispatch_error_after_admission_returns_accepted_with_error() {
    let (_home, tasks) = feature_context(RuntimeHooks::new());
    let features = &tasks.features;
    create_upload_session(features, "synthetic-dispatch-error").await;
    tasks.dispatch.set_executor(Some(Arc::new(FailingExecutor)));
    let router = routes(&tasks);

    let response = send_operator(
      &router,
      "/api/chat/synthetic-dispatch-error/message",
      br#"{"content":"stored","request_id":"dispatch-error"}"#.to_vec(),
      Some("application/json"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let body = response_json(response).await;
    assert_eq!(body["launch"], false);
    assert_eq!(body["dispatch_error"], "run already active");
    let events = features.store.load_all_facts_view_sync("synthetic-dispatch-error").unwrap();
    assert_eq!(
      events
        .iter()
        .filter(
          |event| event.get("request_id").and_then(CompactValue::as_str) == Some("dispatch-error")
        )
        .count(),
      1
    );
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn retry_run_model_requires_strings_and_forbids_extras() {
    let (_home, tasks) = feature_context(RuntimeHooks::new());
    let features = &tasks.features;
    add_session(features, "synthetic-session");
    let router = routes(&tasks);
    let path = "/api/sessions/synthetic-session/retry";
    let valid = r#"{"request_id":"synthetic-request","run_id":"synthetic-run"}"#;
    let response =
      send_operator(&router, path, valid.as_bytes().to_vec(), Some("application/json")).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let response =
      send_operator(&router, path, utf16le_json(valid), Some("application/json")).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    assert_validation(
      send_operator(&router, path, Vec::new(), Some("application/json")).await,
      "missing",
      json!(["body"]),
    )
    .await;
    assert_validation(
      send_operator(&router, path, valid.as_bytes().to_vec(), Some("text/plain")).await,
      "model_attributes_type",
      json!(["body"]),
    )
    .await;
    assert_validation(
      send_operator(&router, path, br#"{"request_id":"#.to_vec(), Some("application/json")).await,
      "json_invalid",
      json!(["body"]),
    )
    .await;
    assert_validation(
      send_operator(&router, path, b"[]".to_vec(), Some("application/json")).await,
      "value_error",
      json!(["body"]),
    )
    .await;
    for (body, location) in [
      (r#"{"request_id":1,"run_id":"x"}"#, json!(["body", "request_id"])),
      (r#"{"request_id":"x","run_id":1}"#, json!(["body", "run_id"])),
    ] {
      assert_validation(
        send_operator(&router, path, body.as_bytes().to_vec(), Some("application/json")).await,
        "value_error",
        location,
      )
      .await;
    }
    assert_validation(
      send_operator(&router, path, br#"{"run_id":"x"}"#.to_vec(), Some("application/json")).await,
      "missing",
      json!(["body", "request_id"]),
    )
    .await;
    assert_validation(
      send_operator(
        &router,
        path,
        br#"{"request_id":"x","run_id":"y","extra":true}"#.to_vec(),
        Some("application/json"),
      )
      .await,
      "extra_forbidden",
      json!(["body", "extra"]),
    )
    .await;
    // serde stops at the first failing key in the body's order, so the field error is the only one reported. The
    // extra key is refused by its own case above.
    let response = send_operator(
      &router,
      path,
      br#"{"request_id":1,"run_id":"x","extra":true}"#.to_vec(),
      Some("application/json"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = response_json(response).await;
    assert_eq!(body["detail"][0]["type"], "value_error");
    assert_eq!(body["detail"][0]["loc"], json!(["body", "request_id"]));
    assert_eq!(body["detail"].as_array().map(Vec::len), Some(1));
    assert_validation(
      send_operator(
        &router,
        "/api/sessions/synthetic-missing-session/retry",
        br#"{"request_id":"#.to_vec(),
        Some("application/json"),
      )
      .await,
      "json_invalid",
      json!(["body"]),
    )
    .await;
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn cancel_run_model_requires_request_id_and_forbids_extras() {
    let (_home, tasks) = feature_context(RuntimeHooks::new());
    let _features = &tasks.features;
    let router = routes(&tasks);
    let path = "/api/sessions/synthetic-session/runs/synthetic-run/cancel";
    let valid = br#"{"request_id":"synthetic-request"}"#.to_vec();
    assert_eq!(
      send_operator(&router, path, valid.clone(), Some("application/json")).await.status(),
      StatusCode::NOT_FOUND
    );
    assert_eq!(
      send_operator(
        &router,
        path,
        utf16le_json(r#"{"request_id":"synthetic-request"}"#),
        Some("application/json")
      )
      .await
      .status(),
      StatusCode::NOT_FOUND
    );
    assert_validation(
      send_operator(&router, path, Vec::new(), Some("application/json")).await,
      "missing",
      json!(["body"]),
    )
    .await;
    assert_validation(
      send_operator(&router, path, valid.clone(), Some("text/plain")).await,
      "model_attributes_type",
      json!(["body"]),
    )
    .await;
    assert_validation(
      send_operator(&router, path, br#"{"request_id":"#.to_vec(), Some("application/json")).await,
      "json_invalid",
      json!(["body"]),
    )
    .await;
    assert_validation(
      send_operator(&router, path, b"[]".to_vec(), Some("application/json")).await,
      "value_error",
      json!(["body"]),
    )
    .await;
    assert_validation(
      send_operator(&router, path, br#"{"request_id":1}"#.to_vec(), Some("application/json")).await,
      "value_error",
      json!(["body", "request_id"]),
    )
    .await;
    assert_validation(
      send_operator(&router, path, b"{}".to_vec(), Some("application/json")).await,
      "missing",
      json!(["body", "request_id"]),
    )
    .await;
    assert_validation(
      send_operator(
        &router,
        path,
        br#"{"request_id":"x","extra":true}"#.to_vec(),
        Some("application/json"),
      )
      .await,
      "extra_forbidden",
      json!(["body", "extra"]),
    )
    .await;
    // serde stops at the first failing key in the body's order, so the field error is the only one reported.
    let response = send_operator(
      &router,
      path,
      br#"{"request_id":1,"extra":true}"#.to_vec(),
      Some("application/json"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = response_json(response).await;
    assert_eq!(body["detail"][0]["type"], "value_error");
    assert_eq!(body["detail"][0]["loc"], json!(["body", "request_id"]));
    assert_eq!(body["detail"].as_array().map(Vec::len), Some(1));
    assert_validation(
      send_operator(
        &router,
        "/api/sessions/synthetic-missing-session/runs/synthetic-run/cancel",
        br#"{"request_id":"#.to_vec(),
        Some("application/json"),
      )
      .await,
      "json_invalid",
      json!(["body"]),
    )
    .await;
  }
}

#[cfg(test)]
#[path = "bound_round_launch_tests.rs"]
mod bound_round_launch_tests;

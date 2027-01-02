//! Shared types and dispatch checks for unbound delegations, used by both `routes` and `routes::trigger_delegate`.

use std::path::PathBuf;
use std::sync::Arc;

use axum::http::StatusCode;
use axum::response::Response;
use charliebot_compat::extract::ValidatedJson;
use charliebot_compat::responses;
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::event_types;
use charliebot_core::step_laps::lap;
use charliebot_services::task_errors::task_http_error;
use charliebot_store::StoreError;
use charliebot_store::control_events;
use charliebot_store::cron_ids;
use charliebot_store::metadata::{
  BACKEND_FIELD, BASE_BRANCH_FIELD, COLD_READ_FIELD, ColdReadSpec, KEEP_WORKTREE_FIELD,
  REPO_PATH_FIELD, TASK_TYPE_FIELD, TaskApprover, TaskSpec, TaskType,
};
use charliebot_store::test_conditions;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::delegate_sources;
use crate::expected_outputs_pushable::{self, Unpushable};
use crate::task_runtime::TaskRuntime;

pub const DELEGATE_TASK_TYPE_FIELD: &str = TASK_TYPE_FIELD;
pub const DELEGATE_REPO_PATH_FIELD: &str = REPO_PATH_FIELD;
pub const DELEGATE_BASE_BRANCH_FIELD: &str = BASE_BRANCH_FIELD;
pub const DELEGATE_NEEDS_IMAGES_FIELD: &str = "needs_images";
pub const DELEGATE_TASK_SPEC_FILE_FIELD: &str = "task_spec_file";
pub const DELEGATE_REVIEWER_CONTEXT_FILE_FIELD: &str = "reviewer_context_file";
pub const DELEGATE_BACKEND_FIELD: &str = BACKEND_FIELD;
/// The scheduled task whose round a delegation starts in its bound session.
pub const DELEGATE_BOUND_TASK_FIELD: &str = "bound_task";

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
  #[serde(default, deserialize_with = "charliebot_compat::extract::non_null")]
  task_type: Option<TaskType>,
  #[serde(default, deserialize_with = "charliebot_compat::extract::non_null")]
  keep_worktree: Option<bool>,
  #[serde(
    default,
    deserialize_with = "charliebot_compat::extract::checked_value::<DelegateInvocationBody, _>"
  )]
  delegate_invocation: Option<Value>,
  request_id: Option<String>,
  #[serde(
    default,
    deserialize_with = "charliebot_compat::extract::checked_value::<ColdReadSpecBody, _>"
  )]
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

pub(super) struct DelegateRequest {
  pub needs_images: bool,
  pub session_id: String,
  pub description: String,
  pub base_branch: Option<String>,
  pub backend: Option<String>,
  pub repo_path: Option<String>,
  pub task_type: TaskType,
  pub keep_worktree: bool,
  pub delegate_invocation: Option<Value>,
  pub request_id: Option<String>,
  pub cold_read: Option<ColdReadSpec>,
  pub bound_task: Option<String>,
  /// The branch whose forced push the task's work runs may make under a lease on their start tip, or `None`.
  pub force_push_branch: Option<String>,
  /// The `BOUND_REFUSED_FIELDS` the body carries.
  pub sent_refused_fields: Vec<&'static str>,
}

/// Validates a delegate body. The bound-refused fields are the ones the raw object carries, present or null.
pub(super) fn parse_delegate_request(
  json: Option<Value>,
) -> Result<DelegateRequest, Box<Response>> {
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

pub(super) fn delegate_field_contract(request: &DelegateRequest) -> Result<(), String> {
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

pub(super) fn delegate_task_spec(request: &DelegateRequest) -> TaskSpec {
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

pub(super) fn delegate_request_id(request: &DelegateRequest) -> String {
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

pub(super) struct CheckedDispatch {
  pub cfg: Arc<CharlieBotConfig>,
  pub task_spec: TaskSpec,
  pub child_session_id: String,
}

/// Every server check of an unbound delegation that reads no backend, shared by the delegate route and by the
/// registration of a trigger that stores a delegation.
pub(super) async fn check_dispatch(
  runtime: &TaskRuntime,
  request: &DelegateRequest,
) -> Result<CheckedDispatch, Box<Response>> {
  let features = Arc::clone(&runtime.features);
  let cfg = match features.config.get() {
    Ok(cfg) => cfg,
    Err(error) => {
      return Err(Box::new(responses::internal_error("RuntimeError", error.to_string())));
    }
  };
  let mut task_spec = delegate_task_spec(request);
  if let Err(refusal) = crate::retired_branches::check(
    &cfg.github.retired_branches,
    task_spec.repo_path.as_deref(),
    task_spec.base_branch.as_deref(),
  )
  .await
  {
    return Err(Box::new(delegate_error_response(DelegateError::Refused(
      StatusCode::BAD_REQUEST,
      refusal,
    ))));
  }
  if let Err(refusal) = crate::direct_landing::apply_at_dispatch(
    cfg.github.direct_land_repos.as_deref(),
    &mut task_spec.goal,
    task_spec.task_type,
    task_spec.repo_path.as_deref(),
  )
  .await
  {
    return Err(Box::new(delegate_error_response(DelegateError::Refused(
      StatusCode::BAD_REQUEST,
      refusal,
    ))));
  }
  match crate::force_push_grant::default_branch_dispatch_refusal(
    cfg.github.direct_land_repos.as_deref(),
    &task_spec,
  )
  .await
  {
    Ok(None) => {}
    Ok(Some(refusal)) | Err(refusal) => {
      return Err(Box::new(delegate_error_response(DelegateError::Refused(
        StatusCode::BAD_REQUEST,
        refusal,
      ))));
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
    return Err(Box::new(delegate_error_response(DelegateError::Refused(
      StatusCode::BAD_REQUEST,
      error.to_string(),
    ))));
  }
  if let Err(refusal) =
    crate::existing_pr_landing::refuse_existing_pr_landing(&task_spec.goal, task_spec.task_type)
  {
    return Err(Box::new(delegate_error_response(DelegateError::Refused(
      StatusCode::BAD_REQUEST,
      refusal,
    ))));
  }
  if let Err(refusal) = crate::web_demo_spec::refuse_unnamed_web_demo(
    &task_spec.goal,
    task_spec.task_type,
    task_spec.repo_path.as_deref().map(std::path::Path::new),
  ) {
    return Err(Box::new(delegate_error_response(DelegateError::Refused(
      StatusCode::BAD_REQUEST,
      refusal,
    ))));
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
      return Err(Box::new(delegate_error_response(DelegateError::Refused(
        StatusCode::BAD_REQUEST,
        error.to_string(),
      ))));
    }
  };
  lap("source_check");
  let dispatcher = (&*features.store, request.session_id.as_str());
  if let Err(error) = expected_outputs_pushable::check(&task_spec, Some(dispatcher)).await {
    return Err(Box::new(delegate_error_response(error.into())));
  }
  lap("push_check");
  // The child task's id as `create_prepared_task_locked` derives it, which keys the child's pending hold at its dispatch.
  let child_session_id =
    control_events::stable_task_id(Some(&request.session_id), &delegate_request_id(request));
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
        return Err(Box::new(delegate_error_response(DelegateError::Refused(
          StatusCode::BAD_REQUEST,
          refusal,
        ))));
      }
    }
    Err(error) => return Err(Box::new(task_http_error(error))),
  }
  lap("base_check");
  Ok(CheckedDispatch { cfg, task_spec, child_session_id })
}

pub(super) fn delegate_error_response(error: DelegateError) -> Response {
  match error {
    DelegateError::Task(error) => task_http_error(error),
    DelegateError::Internal(error) => responses::internal_error("RuntimeError", error),
    DelegateError::Refused(status, detail) => responses::json(status, &json!({ "detail": detail })),
  }
}

pub(super) enum DelegateError {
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

impl From<StoreError> for DelegateError {
  fn from(error: StoreError) -> Self {
    Self::Task(error)
  }
}

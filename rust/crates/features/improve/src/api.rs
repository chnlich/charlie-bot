//! The internal improve routes behind `charliebot improve start` and `charliebot improve stop`.

use std::fmt::Display;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Body;
use axum::extract::{FromRef, State};
use axum::http::StatusCode;
use axum::response::Response;
use charliebot_compat::extract::{self, ValidatedJson};
use charliebot_compat::responses;
use charliebot_compat::routing::post_only;
use charliebot_core::config::{CallClass, CallTarget, CharlieBotConfig};
use charliebot_core::repo_root::RepoRoot;
use charliebot_services::colleague_gate::guard_agent_work;
use charliebot_services::hooks::FeatureContext;
use charliebot_services::sequence::SequenceTree;
use charliebot_services::task_errors::task_http_error;
use charliebot_store::SESSION_NOT_FOUND_DETAIL;
use charliebot_store::metadata::SessionMetadata;
use charliebot_tasks::execution::TaskExecutionAdapter;
use charliebot_tasks::recovery;
use charliebot_tasks::task_runtime::TaskRuntime;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::LOG_TARGET;
use crate::command::{self, ImproveLoopAlreadyRunningError, ImproveState, LoopStatus, Reservation};
use crate::sequence::{self, LoopSpec, run_improve_sequence};
use crate::wire;

/// The iteration count a start request that names none runs.
const DEFAULT_ITERATIONS: i64 = 3;

fn default_iterations() -> i64 {
  DEFAULT_ITERATIONS
}

/// The body of `POST /api/internal/improve`. An absent `iterations` runs `DEFAULT_ITERATIONS`, and an absent
/// `merge_back` is false.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImproveRequest {
  session_id: String,
  repo_path: String,
  base_branch: String,
  backend: Option<String>,
  #[serde(default = "default_iterations")]
  iterations: i64,
  goal: String,
  plan: Option<String>,
  work_branch: Option<String>,
  #[serde(default)]
  merge_back: bool,
}

/// The body of `POST /api/internal/improve/stop`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImproveStopBody {
  session_id: String,
}

/// The state of the improve routes: the task objects, which hold the feature context, the backend pool and the
/// execution adapter the improve loop reads.
#[derive(Clone)]
pub struct ImproveRouteState(pub Arc<TaskRuntime>);

impl FromRef<ImproveRouteState> for Arc<FeatureContext> {
  fn from_ref(state: &ImproveRouteState) -> Self {
    Arc::clone(&state.0.features)
  }
}

impl FromRef<ImproveRouteState> for Arc<TaskRuntime> {
  fn from_ref(state: &ImproveRouteState) -> Self {
    Arc::clone(&state.0)
  }
}

/// The improve routes, mounted under the internal API paths.
pub fn routes(tasks: &Arc<TaskRuntime>) -> Router {
  Router::new()
    .route(wire::START_PATH, post_only(start_improve_loop))
    .route(wire::STOP_PATH, post_only(stop_improve))
    .with_state(ImproveRouteState(Arc::clone(tasks)))
}

/// Whether this package owns one of its internal improve routes.
pub fn matches(path: &str) -> bool {
  matches!(path, wire::START_PATH | wire::STOP_PATH)
}

fn runtime_error(error: impl Display) -> Response {
  responses::internal_error("RuntimeError", format!("{error:#}"))
}

/// A refusal of the start path. The start path threads it through `Result`, so it is boxed.
type Refusal = Box<Response>;
type ImproveRunnerParts = (Arc<dyn SequenceTree>, Arc<RepoRoot>, Arc<TaskExecutionAdapter>);

fn refuse_runtime(error: impl Display) -> Refusal {
  Box::new(runtime_error(error))
}

async fn start_improve_loop(State(tasks): State<Arc<TaskRuntime>>, request: axum::http::Request<Body>) -> Response {
  let features = &tasks.features;
  let (parts, stream) = request.into_parts();
  let json = match extract::read_json(&parts.headers, stream).await {
    Ok(json) => json,
    Err(response) => return *response,
  };
  if let Some(refusal) = guard_agent_work(features, &parts.headers).await {
    return refusal;
  }
  let ValidatedJson(req) = match ValidatedJson::<ImproveRequest>::from_json(json) {
    Ok(model) => model,
    Err(response) => return *response,
  };
  match features.store.get_session(&req.session_id).await {
    Ok(Some(_)) => {}
    Ok(None) => return responses::json(StatusCode::NOT_FOUND, &json!({ "detail": SESSION_NOT_FOUND_DETAIL })),
    Err(error) => return task_http_error(error),
  }
  match start_improve_sequence(&tasks, req).await {
    Ok(response) => responses::json(StatusCode::OK, &response),
    Err(refusal) => *refusal,
  }
}

/// The v2 improve path: the runtime gate, the backend, the loop reservation, the worker child, and the controller task.
/// A refusal answers with its status. A reservation is released when the child is refused.
async fn start_improve_sequence(tasks: &Arc<TaskRuntime>, req: ImproveRequest) -> Result<Value, Refusal> {
  let features = &tasks.features;
  let store = &features.store;
  store.check_task_authorization(&req.session_id).map_err(|error| Box::new(task_http_error(error)))?;
  let cfg = features.config.get().map_err(refuse_runtime)?;
  let pool = Arc::clone(&tasks.pool);

  // The loop's child session takes its backend now: the requested id (a model or a pool), the improve class's target, or
  // the session's own default. A pool id stays the child's backend, and each iteration selects its member.
  let meta = store.require_session(&req.session_id).await.map_err(|error| Box::new(task_http_error(error)))?;
  let (resolved_backend, resolved_model) =
    loop_backend(&cfg, &meta, req.backend.as_deref()).map_err(|error| Box::new(bad_request(error)))?;

  let work_branch = req.work_branch.clone().unwrap_or_else(|| format!("improve/{}", unix_seconds()));
  let reservation = Reservation {
    goal: &req.goal,
    work_branch: &work_branch,
    repo_path: &req.repo_path,
    plan: req.plan.as_deref(),
    base_branch: Some(req.base_branch.as_str()),
    merge_back: req.merge_back,
    resolved_backend: &resolved_backend,
    resolved_model: resolved_model.as_deref().unwrap_or_default(),
  };
  let state = command::reserve_loop_state(&cfg, &req.session_id, &reservation).map_err(|error| {
    if error.is::<ImproveLoopAlreadyRunningError>() {
      Box::new(responses::json(StatusCode::CONFLICT, &json!({ "detail": error.to_string() })))
    } else {
      refuse_runtime(error)
    }
  })?;

  // The runner's collaborators come from the startup state. A failure after the reservation releases it, so no running
  // loop is left that no controller owns.
  let (tree, repo_root, adapter) = match runner_parts(tasks) {
    Ok(parts) => parts,
    Err(error) => {
      fail_reserved_loop(&cfg, &req.session_id, state).map_err(refuse_runtime)?;
      return Err(refuse_runtime(error));
    }
  };

  let child = match sequence::create_improve_child(
    store,
    &req.session_id,
    state.loop_id,
    &req.goal,
    Some(&req.repo_path),
    Some(&req.base_branch),
    state.backend.as_deref(),
  )
  .await
  {
    Ok(child) => child,
    Err(error) => {
      fail_reserved_loop(&cfg, &req.session_id, state).map_err(refuse_runtime)?;
      return Err(Box::new(task_http_error(error)));
    }
  };

  let loop_id = state.loop_id;
  let mut response = json!({
    (wire::STATUS): "started",
    (wire::SESSION_ID): req.session_id,
    (wire::ITERATIONS): req.iterations,
    (wire::LOOP_ID): loop_id,
    (wire::GOAL_PATH): command::loop_goal_path(&cfg, &req.session_id, loop_id).to_string_lossy(),
    (wire::CHILD_SESSION_ID): child.id,
  });
  if req.plan.is_some() {
    response[wire::PLAN_PATH] = json!(command::loop_plan_path(&cfg, &req.session_id, loop_id).to_string_lossy());
  }

  tracing::info!(
    target: LOG_TARGET,
    session = req.session_id.as_str(),
    loop_id,
    child = child.id.as_str(),
    iterations = req.iterations,
    "improve_sequence_started"
  );
  let session_id = req.session_id;
  let goal = req.goal;
  let iterations = req.iterations;
  let child_id = child.id;
  tokio::spawn(async move {
    let spec = LoopSpec { session_id: &session_id, loop_id, iterations, child_id: &child_id, goal: &goal };
    run_improve_sequence(&spec, &cfg, tree.as_ref(), &repo_root, &pool, &adapter).await;
  });
  Ok(response)
}

/// The task-tree handle and the repo root the loop runner reads from the startup state.
fn runner_parts(tasks: &Arc<TaskRuntime>) -> anyhow::Result<ImproveRunnerParts> {
  let adapter = Arc::clone(&tasks.adapter);
  let tree: Arc<dyn SequenceTree> = Arc::new(recovery::sequence_tree(&tasks.features, &adapter)?);
  let repo_root = Arc::clone(&tasks.features.services.repo_root);
  Ok((tree, repo_root, adapter))
}

/// The 400 answer for a refused backend or model: its detail is the refusal's message.
fn bad_request(error: anyhow::Error) -> Response {
  responses::json(StatusCode::BAD_REQUEST, &json!({ "detail": error.to_string() }))
}

/// The child session's backend id for one loop, and its model when the id names a model. Each iteration selects the
/// run's model through `Selector`, including when the child keeps a pool id.
fn loop_backend(
  cfg: &CharlieBotConfig,
  meta: &SessionMetadata,
  requested: Option<&str>,
) -> anyhow::Result<(String, Option<String>)> {
  let backend_id = match requested {
    Some(backend_id) => backend_id.to_string(),
    None => match cfg.backends.calls.get(CallClass::Improve) {
      Some(CallTarget::Backend(target)) => target.clone(),
      None | Some(CallTarget::Session) => charliebot_agents::model_pool::session_backend_id_or_default(cfg, meta)?,
    },
  };
  cfg.backends.check_backend_id(&backend_id).map_err(anyhow::Error::msg)?;
  let model = cfg
    .get_backend_option(&backend_id)
    .map(|option| option.required_model("backend").map_err(anyhow::Error::msg))
    .transpose()?;
  Ok((backend_id, model))
}

/// The failure path of a freshly reserved loop whose child was refused: the state is marked failed and the active
/// lock cleared. The refused request then leaves no running loop that no controller owns.
fn fail_reserved_loop(cfg: &CharlieBotConfig, session_id: &str, mut state: ImproveState) -> anyhow::Result<()> {
  state.status = LoopStatus::Failed;
  command::save_loop_state(cfg, session_id, &state)?;
  command::clear_active_loop_lock(cfg, session_id)
}

fn unix_seconds() -> u64 {
  SystemTime::now().duration_since(UNIX_EPOCH).expect("the system clock is after the Unix epoch").as_secs()
}

async fn stop_improve(State(features): State<Arc<FeatureContext>>, request: axum::http::Request<Body>) -> Response {
  let (parts, stream) = request.into_parts();
  let json = match extract::read_json(&parts.headers, stream).await {
    Ok(json) => json,
    Err(response) => return *response,
  };
  let ValidatedJson(model) = match ValidatedJson::<ImproveStopBody>::from_json(json) {
    Ok(model) => model,
    Err(response) => return *response,
  };
  let session_id = model.session_id;
  match features.store.get_session(&session_id).await {
    Ok(Some(_)) => {}
    Ok(None) => return responses::json(StatusCode::NOT_FOUND, &json!({ "detail": SESSION_NOT_FOUND_DETAIL })),
    Err(error) => return task_http_error(error),
  }
  let cfg = match features.config.get() {
    Ok(cfg) => cfg,
    Err(error) => return runtime_error(error),
  };
  match command::stop_improve_loop(&cfg, &session_id) {
    Ok(true) => {
      tracing::info!(target: LOG_TARGET, session = session_id.as_str(), "improve_loop_stopped");
      responses::json(StatusCode::OK, &json!({ (wire::STATUS): "stopped", (wire::SESSION_ID): session_id }))
    }
    Ok(false) => responses::json(StatusCode::CONFLICT, &json!({ "detail": "No active improve loop in this session" })),
    Err(error) => runtime_error(error),
  }
}

#[cfg(test)]
mod tests {
  use std::path::Path;
  use std::sync::Arc;

  use charliebot_core::config::{CREDENTIALS_FILENAME, CharlieBotConfig};
  use charliebot_services::RuntimeHooks;
  use charliebot_services::backend::{BackendFactory, BackendTraits, BackendTypeRegistration, LaunchArgs, ResumeStyle};

  use super::*;

  /// A feature context over a temporary home whose credentials carry an access key, for a caller that must verify.
  fn caller_context() -> (tempfile::TempDir, Arc<TaskRuntime>) {
    let home = tempfile::tempdir().expect("temporary home");
    std::fs::write(home.path().join(CREDENTIALS_FILENAME), "charliebot:\n  access_key: synthetic-access-key\n")
      .expect("credentials file");
    let mut hooks = RuntimeHooks::new();
    hooks.set_colleague_gate(Arc::new(RefuseAgentWork)).expect("the colleague gate registers once");
    let features = charliebot_services::test_home::features_over(home.path(), Arc::new(hooks));
    (home, charliebot_tasks::test_support::task_runtime_over(features))
  }

  /// A colleague gate that refuses every agent caller's work request, so the route guard alone decides the entry.
  struct RefuseAgentWork;

  impl charliebot_services::hooks::ColleagueGate for RefuseAgentWork {
    fn run_read_only<'a>(
      &'a self,
      _features: &'a charliebot_services::FeatureContext,
      _session_id: &'a str,
      _run_id: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> {
      Box::pin(async { false })
    }

    fn refuse_agent_work<'a>(
      &'a self,
      _features: &'a FeatureContext,
      _caller: &'a charliebot_services::caller_identity::CallerIdentity,
    ) -> futures_util::future::BoxFuture<'a, Option<&'static str>> {
      Box::pin(async { Some("refused: synthetic colleague thread") })
    }
  }

  #[tokio::test]
  async fn improve_start_refuses_a_colleague_run_with_403() {
    let (_home, tasks) = caller_context();
    let features = Arc::clone(&tasks.features);
    let run_path = features.store.run_metadata_path("synthetic-caller", "caller-run");
    std::fs::create_dir_all(run_path.parent().expect("run directory")).expect("run directory");
    let run = serde_json::json!({"id": "caller-run", "session_id": "synthetic-caller", "kind": "manager_turn", "pid": 424242, "pid_start": "1"});
    std::fs::write(&run_path, run.to_string()).expect("launched run record");
    let claims = charliebot_core::run_token::RunTokenClaims {
      session_id: "synthetic-caller".to_string(),
      run_id: "caller-run".to_string(),
      agent: "synthetic".to_string(),
    };
    let token = charliebot_core::run_token::sign_run_token(&claims, "synthetic-access-key").expect("run token");
    let request = axum::http::Request::builder()
      .method(axum::http::Method::POST)
      .uri(wire::START_PATH)
      .header(axum::http::header::CONTENT_TYPE, "application/json")
      .header(axum::http::header::AUTHORIZATION, format!("Bearer {token}"))
      .body(axum::body::Body::from("{}"))
      .expect("request builds");

    let response = start_improve_loop(axum::extract::State(Arc::clone(&tasks)), request).await;

    assert_eq!(response.status(), axum::http::StatusCode::FORBIDDEN);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("the refusal body reads");
    let refusal: serde_json::Value = serde_json::from_slice(&bytes).expect("the refusal body is JSON");
    assert_eq!(refusal["detail"], "refused: synthetic colleague thread");
  }

  /// The factory the test registry never calls: the loop start only reads the config.
  struct NeverLaunched;

  impl BackendFactory for NeverLaunched {
    fn build(
      &self,
      _option: Option<&charliebot_core::config::BackendOption>,
      _cfg: &CharlieBotConfig,
      _launch: LaunchArgs,
    ) -> anyhow::Result<Box<dyn charliebot_services::backend::AgentBackend>> {
      anyhow::bail!("the improve-loop test launches no backend")
    }
  }

  /// The config of the acceptance item: one model, the rotate pool over it, and the `calls.improve` target the
  /// caller names (an empty string leaves the key out).
  fn pool_config(home: &Path, improve_call: &str) -> CharlieBotConfig {
    std::fs::write(home.join(CREDENTIALS_FILENAME), "charliebot: {}\n").expect("credentials file");
    let calls =
      if improve_call.is_empty() { String::new() } else { format!("  calls:\n    improve: {improve_call}\n") };
    let config = format!(
      "backends:\n  options:\n    - {{id: synthetic-a, label: A, type: synthetic, model: model-a}}\n  pools:\n    \
       - {{id: auto, label: Auto, rule: rotate, members: [synthetic-a]}}\n{calls}"
    );
    std::fs::write(home.join("config.yaml"), config).expect("backend config file");
    let mut registry = RuntimeHooks::new();
    registry
      .install_package("improve_test", |registry| {
        registry.backend_type(BackendTypeRegistration {
          type_name: "synthetic",
          traits: BackendTraits {
            resume: ResumeStyle::CliFlag,
            restart_reattach: false,
            preassigned_session_id: false,
            family_prefix: None,
            manual_compact: false,
            compact_hint: None,
            resume_reloads_instructions: true,
          },
          option_model: |_| Ok(()),
          factory: Arc::new(NeverLaunched),
          lifecycle: None,
          translate_fallback: false,
        })
      })
      .expect("the synthetic backend type registers");
    registry.load_config(home).expect("test config")
  }

  /// The acceptance item for improve: with `calls.improve` unset or `session`, a pool session keeps the pool id
  /// for the loop's child. Every iteration then selects the pool's member through `Selector`.
  #[test]
  fn a_pool_session_starts_the_loop_on_its_pool_id_when_calls_improve_is_unset_or_session() {
    let home = tempfile::tempdir().expect("temporary home");
    let mut meta =
      SessionMetadata::new("pool-session", "Pool session", charliebot_store::metadata::TaskProfile::Manager);
    meta.backend = "auto".to_string();

    for improve_call in ["", "session"] {
      let cfg = pool_config(home.path(), improve_call);
      assert_eq!(
        loop_backend(&cfg, &meta, None).unwrap(),
        ("auto".to_string(), None),
        "calls.improve {improve_call:?}"
      );
      assert_eq!(loop_backend(&cfg, &meta, Some("auto")).unwrap(), ("auto".to_string(), None));
    }
  }
}

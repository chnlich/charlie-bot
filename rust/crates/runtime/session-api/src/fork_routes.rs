//! The fork and elone routes. Each creates a successor session from the source's chat history, then admits the
//! bootstrap prompt as the caller's input and dispatches the
//! successor's first run.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use charliebot_agents::pool_display::session_metadata_shown;
use charliebot_compat::extract::{self, ValidatedJson};
use charliebot_compat::responses;
use charliebot_compat::routing::post_only;
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::event_types;
use charliebot_services::FeatureContext;
use charliebot_services::caller::{self};
use charliebot_services::caller_identity::CallerIdentity;
use charliebot_services::task_errors::task_http_error;
use charliebot_store::control_events::{ACTOR_AGENT, ACTOR_USER};
use charliebot_store::metadata::SessionMetadata;
use charliebot_store::session_fork::{
  ELONE_BOOTSTRAP_OPENER, FORK_BOOTSTRAP_OPENER, HISTORY_LOCATION_NOTE, child_task_list_note,
};
use charliebot_store::{StoreError, StoreResult};
use charliebot_tasks::detached_run;
use charliebot_tasks::dispatch::{self, Dispatcher};
use charliebot_triggers::triggers::pending_waits_note;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::SessionRouteState;
use crate::api;
use crate::listener_move::EloneMove;
use crate::route_support::store_error;
use crate::write_routes::{config, resolve_requested_backend};

/// The fork body. Every field is optional, and an absent body takes every default. Unknown keys are ignored.
#[derive(Default, Deserialize)]
struct ForkFields {
  event_index: Option<i64>,
  backend: Option<String>,
}

/// The elone body. `event_index` is required; unknown keys are ignored.
#[derive(Deserialize)]
struct EloneFields {
  event_index: i64,
  backend: Option<String>,
}

/// `POST /api/sessions/{session_id}/fork`: a clone of the session's history, opened by the fork bootstrap.
async fn fork_session(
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
  let parent = match features.store.require_session(&session_id).await {
    Ok(parent) => parent,
    Err(error) => return store_error(error),
  };
  let caller = match caller::resolve_caller(&headers, &features) {
    Ok(caller) => caller,
    Err(response) => return response,
  };
  let dispatch = Arc::clone(&handles.0.tasks.dispatch);
  let fields: ForkFields = match fork_fields(json) {
    Ok(fields) => fields,
    Err(response) => return *response,
  };
  let cfg = match config(&features) {
    Ok(cfg) => cfg,
    Err(response) => return response,
  };
  let backend = match resolve_requested_backend(
    fields.backend.as_deref(),
    &cfg,
    &features.hooks,
    parent_backend_or_default(&parent, &cfg).as_deref(),
  ) {
    Ok(backend) => backend,
    Err(error) => return task_http_error(error),
  };
  let successor = {
    let features = Arc::clone(&features);
    let dispatch = Arc::clone(&dispatch);
    let caller = caller.clone();
    let session_id = session_id.clone();
    let event_index = fields.event_index;
    async move {
      let meta = features.store.fork_session(&session_id, event_index, Some(&backend)).await?;
      let directive = format!(
        "Get oriented from that log, summarize where things stand, and wait for the user's next instruction. {}",
        successor_tree_note(&meta.id)
      );
      start_successor_run(
        &dispatch,
        &caller,
        &meta,
        &format!("{FORK_BOOTSTRAP_OPENER} "),
        &directive,
      )
      .await?;
      Ok::<_, StoreError>(meta)
    }
  };
  let meta = match detached_run::run_to_end(successor).await {
    Ok(meta) => meta,
    Err(error) => return task_http_error(error),
  };
  spawn_response(&features, &meta)
}

/// `POST /api/sessions/{session_id}/elone`: a fresh successor that starts from the history up to `event_index`.
async fn elone_session(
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
  let parent = match features.store.require_session(&session_id).await {
    Ok(parent) => parent,
    Err(error) => return store_error(error),
  };
  let caller = match caller::resolve_caller(&headers, &features) {
    Ok(caller) => caller,
    Err(response) => return response,
  };
  let dispatch = Arc::clone(&handles.0.tasks.dispatch);
  let completion = Arc::clone(&handles.0.tasks.completion);
  let fields: EloneFields = match elone_fields(json) {
    Ok(fields) => fields,
    Err(response) => return *response,
  };
  let cfg = match config(&features) {
    Ok(cfg) => cfg,
    Err(response) => return response,
  };
  let backend = match resolve_requested_backend(
    fields.backend.as_deref(),
    &cfg,
    &features.hooks,
    parent_backend_or_default(&parent, &cfg).as_deref(),
  ) {
    Ok(backend) => backend,
    Err(error) => return task_http_error(error),
  };
  let successor = {
    let features = Arc::clone(&features);
    let dispatch = Arc::clone(&dispatch);
    let completion = Arc::clone(&completion);
    let handles = Arc::clone(&handles.0);
    let caller = caller.clone();
    let session_id = session_id.clone();
    let event_index = fields.event_index;
    async move {
      let places = EloneMove::new(Arc::clone(&handles));
      // The source's pending triggers are read before the elone cancels them with the source.
      let waits_note = match pending_waits_note(&features, &session_id).await {
        Ok(note) => note,
        Err(error) => {
          tracing::warn!(session_id = %session_id, error = %error, "elone_pending_triggers_unreadable");
          String::new()
        }
      };
      let elone = features
        .store
        .elone_session(&session_id, event_index, Some(&backend), &places, &*dispatch, &*completion)
        .await;
      // A failed elone may have moved some places, so their wakes settle either way; the elone's own error comes first.
      let settled = places.finish().await;
      let meta = elone?;
      settled?;
      let prompt_head = format!(
        "{ELONE_BOOTSTRAP_OPENER} The dissatisfaction is usually with the most recent exchange before the takeover point. "
      );
      let waits = if waits_note.is_empty() { String::new() } else { format!("{waits_note} ") };
      let directive = format!(
        "Understand what the user wanted and where it went wrong. \
         Do at once what the user already stated clearly or approved, the way the user stated it. \
         When you recommend another way, give your read and the better approach, and ask the user before \
         you take it. A high-consequence step without the user's take off still waits for it. {}{}",
        waits,
        successor_tree_note(&meta.id)
      );
      start_successor_run(&dispatch, &caller, &meta, &prompt_head, &directive).await?;
      Ok::<_, StoreError>(meta)
    }
  };
  let meta = match detached_run::run_to_end(successor).await {
    Ok(meta) => meta,
    Err(error) => return task_http_error(error),
  };
  spawn_response(&features, &meta)
}

/// The successor as its spawn returned it. The answer is the in-memory model, which holds every session slot
/// field at its default and has no live-run fields. The response is therefore the spawn's metadata with
/// those defaults.
fn spawn_response(features: &FeatureContext, meta: &SessionMetadata) -> Response {
  let value = session_metadata_shown(&features.store, meta);
  responses::json(StatusCode::OK, &value)
}

/// The fork body's fields. An absent body takes every default.
fn fork_fields(json: Option<Value>) -> Result<ForkFields, Box<Response>> {
  Ok(extract::optional_json::<ForkFields>(json)?.unwrap_or_default())
}

/// The elone body's fields. The body is required.
fn elone_fields(json: Option<Value>) -> Result<EloneFields, Box<Response>> {
  Ok(ValidatedJson::<EloneFields>::from_json(json)?.0)
}

/// The backend a successor inherits when the request names none: the parent's, or the default when it has none.
fn parent_backend_or_default(parent: &SessionMetadata, cfg: &CharlieBotConfig) -> Option<String> {
  if parent.backend.is_empty() {
    cfg.backends.new_session_backend()
  } else {
    Some(parent.backend.clone())
  }
}

/// `_successor_tree_note`: the two tree sentences that every fork and elone bootstrap appends.
fn successor_tree_note(new_session_id: &str) -> String {
  format!(
    "{} Child tasks in the copied history can belong to the source session.",
    child_task_list_note(new_session_id)
  )
}

/// `_start_successor_run`: admit the successor's bootstrap prompt as the caller's input, then dispatch its first run.
/// The prompt is the opener, the history note and the directive, joined by single spaces.
async fn start_successor_run(
  dispatch: &Dispatcher,
  caller: &CallerIdentity,
  meta: &SessionMetadata,
  prompt_head: &str,
  directive: &str,
) -> StoreResult<()> {
  let prompt = format!("{prompt_head}{HISTORY_LOCATION_NOTE} {directive}");
  let event_type = dispatch::input_event_type_for_caller(caller);
  let (from_session, from_session_name) =
    if event_type == event_types::USER { (None, None) } else { dispatch::agent_provenance(caller) };
  let actor = if event_type == event_types::USER { ACTOR_USER } else { ACTOR_AGENT };
  let fields = json!({(event_types::FROM_SESSION): from_session, (event_types::FROM_SESSION_NAME): from_session_name});
  dispatch.admit_input(&meta.id, event_type, &prompt, actor, fields).await?;
  dispatch.dispatch_pending(&meta.id).await?;
  Ok(())
}

/// The fork and elone routes, merged into the session router.
pub(crate) fn routes() -> Router<SessionRouteState> {
  Router::new()
    .route(api::SESSION_FORK_PATH, post_only(fork_session))
    .route(api::SESSION_ELONE_PATH, post_only(elone_session))
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::sync::Mutex;

  use axum::http::StatusCode;
  use charliebot_store::metadata::{TaskProfile, UtcDateTime};
  use charliebot_store::trigger_files::{
    PendingTrigger, TriggerStatus, WatchTarget, write_trigger,
  };
  use charliebot_store::{ChatEvent, CreateTask, Store, TaskCaller};
  use charliebot_tasks::dispatch::DispatchExecutor;
  use futures_util::future::BoxFuture;
  use serde_json::Map;

  use super::*;
  use crate::Handles;
  use crate::test_support::{answer, feature_context, json_request};

  /// Records the session and input contents of every launched run. Each run is reported as `run-1`.
  #[derive(Default)]
  struct RecordingExecutor {
    launches: Mutex<Vec<(String, Vec<String>)>>,
  }

  impl DispatchExecutor for RecordingExecutor {
    fn launch<'a>(
      &'a self,
      session_id: &'a str,
      pending_inputs: &'a [ChatEvent],
      _launch_run_id: Option<&'a str>,
    ) -> BoxFuture<'a, StoreResult<Option<String>>> {
      let contents = pending_inputs
        .iter()
        .map(|input| {
          input["content"].as_str().expect("a pending input carries its content").to_string()
        })
        .collect();
      self.launches.lock().expect("launch log").push((session_id.to_string(), contents));
      Box::pin(async { Ok(Some("run-1".to_string())) })
    }
  }

  /// A feature context whose dispatcher launches through a recording executor.
  fn recording_features() -> (crate::test_support::GatedHome, Arc<Handles>, Arc<RecordingExecutor>)
  {
    let (home, handles) = feature_context();
    let executor = Arc::new(RecordingExecutor::default());
    handles.tasks.dispatch.set_executor(Some(executor.clone()));
    (home, handles, executor)
  }

  /// A manager root pinned to `backend`, with one user message in its chat log.
  async fn seed_parent(store: &Store, backend: &str) -> SessionMetadata {
    let request = CreateTask {
      request_id: "parent".to_string(),
      task_parent_id: None,
      profile: TaskProfile::Manager,
      task: None,
      name: Some("Parent".to_string()),
      backend: Some(backend.to_string()),
      group: None,
      session_id: None,
    };
    let parent =
      store.create_task(request, TaskCaller::System, Map::new()).await.expect("parent session");
    let message = json!({"type": event_types::USER, "actor": "user", "source_session_id": parent.id, "content": "hello"});
    store.append_chat_event(&parent.id, message).await.expect("parent message");
    parent
  }

  async fn post_route(
    route: &str,
    handles: &Arc<Handles>,
    session_id: &str,
    body: Value,
  ) -> Response {
    let (headers, body) = json_request(body);
    let session_id = session_id.to_string();
    match route {
      "fork" => {
        fork_session(
          State(Arc::clone(&handles.features)),
          State(SessionRouteState(Arc::clone(handles))),
          AxumPath(session_id),
          headers,
          body,
        )
        .await
      }
      "elone" => {
        elone_session(
          State(Arc::clone(&handles.features)),
          State(SessionRouteState(Arc::clone(handles))),
          AxumPath(session_id),
          headers,
          body,
        )
        .await
      }
      _ => unreachable!("the route tests post to fork or elone"),
    }
  }

  /// The session directory names under the home, the set a refused fork or elone must leave unchanged.
  fn session_dir_names(features: &FeatureContext) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(features.store.config().sessions_dir())
      .expect("sessions directory")
      .map(|entry| {
        entry.expect("session directory entry").file_name().to_string_lossy().into_owned()
      })
      .collect();
    names.sort();
    names
  }

  /// The successor's only launch is its bootstrap prompt, which opens with `opener` and names the successor's id.
  fn assert_bootstrap_launch(executor: &RecordingExecutor, child: &str, opener: &str) {
    let launches = executor.launches.lock().expect("launch log");
    assert_eq!(launches.len(), 1);
    let (launched_id, prompts) = &launches[0];
    assert_eq!(launched_id, child);
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].starts_with(opener));
    assert!(prompts[0].contains(child));
  }

  /// Backend validation precedes every side effect: the route answers 400, creates no session directory,
  /// launches nothing, and leaves the parent's status unchanged.
  async fn assert_unresolvable_backend_persists_nothing(
    route: &str,
    parent_backend: &str,
    body: Value,
  ) {
    let (_home, handles, executor) = recording_features();
    let features = Arc::clone(&handles.features);
    let parent = seed_parent(&features.store, parent_backend).await;
    let dirs_before = session_dir_names(&features);

    let (status, _) = answer(post_route(route, &handles, &parent.id, body).await).await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(session_dir_names(&features), dirs_before);
    assert!(executor.launches.lock().expect("launch log").is_empty());
    let parent_after = features.store.require_session(&parent.id).await.expect("parent session");
    assert_eq!(parent_after.status, parent.status);
  }

  #[tokio::test]
  async fn fork_inherits_the_parent_backend_and_launches_only_its_bootstrap() {
    let (_home, handles, executor) = recording_features();
    let features = Arc::clone(&handles.features);
    let parent = seed_parent(&features.store, "synthetic-b").await;

    let (status, meta) = answer(post_route("fork", &handles, &parent.id, json!({})).await).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(meta["backend"], "synthetic-b");
    assert_bootstrap_launch(
      &executor,
      meta["id"].as_str().expect("child id"),
      FORK_BOOTSTRAP_OPENER,
    );
  }

  #[tokio::test]
  async fn elone_inherits_the_parent_backend_and_launches_only_its_bootstrap() {
    let (_home, handles, executor) = recording_features();
    let features = Arc::clone(&handles.features);
    let parent = seed_parent(&features.store, "synthetic-b").await;

    let (status, meta) =
      answer(post_route("elone", &handles, &parent.id, json!({"event_index": 1})).await).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(meta["backend"], "synthetic-b");
    assert_bootstrap_launch(
      &executor,
      meta["id"].as_str().expect("child id"),
      ELONE_BOOTSTRAP_OPENER,
    );
  }

  /// The successor's first prompt names each pending trigger of the session it replaces, and no other.
  #[tokio::test]
  async fn elone_names_the_pending_triggers_of_the_replaced_session() {
    let (_home, handles, executor) = recording_features();
    let features = Arc::clone(&handles.features);
    let parent = seed_parent(&features.store, "synthetic-b").await;
    let watched = WatchTarget::LocalPid { pid: 1, exit_file: None, log: None, pid_start: None };
    for (id, targets, status) in [
      ("re-measure the run", Vec::new(), TriggerStatus::Pending),
      ("read the job result", vec![watched], TriggerStatus::Pending),
      ("already fired", Vec::new(), TriggerStatus::Fired),
    ] {
      let trigger = PendingTrigger {
        id: id.replace(' ', "-"),
        session_id: parent.id.clone(),
        fire_at: UtcDateTime::now(),
        message: id.to_string(),
        created_at: UtcDateTime::now(),
        status,
        fired_at: None,
        watch_targets: targets,
        fire_reason: None,
        renewed_at: Vec::new(),
      };
      write_trigger(&features.store.session_dir(&parent.id), &trigger).expect("trigger file");
    }

    let (status, _) =
      answer(post_route("elone", &handles, &parent.id, json!({"event_index": 1})).await).await;

    assert_eq!(status, StatusCode::OK);
    let launches = executor.launches.lock().expect("launch log");
    let prompt = &launches[0].1[0];
    assert!(prompt.contains("\"re-measure the run\" — a delay"), "{prompt}");
    assert!(prompt.contains("\"read the job result\""), "{prompt}");
    assert!(!prompt.contains("already fired"), "{prompt}");
  }

  /// The successor's first prompt tells it to do what the user already stated or approved, and keeps the
  /// high-consequence waits; the old blanket confirmation is gone.
  #[tokio::test]
  async fn elone_directive_does_what_the_user_stated_and_keeps_high_consequence_waits() {
    let (_home, handles, executor) = recording_features();
    let features = Arc::clone(&handles.features);
    let parent = seed_parent(&features.store, "synthetic-b").await;

    let (status, _) =
      answer(post_route("elone", &handles, &parent.id, json!({"event_index": 1})).await).await;

    assert_eq!(status, StatusCode::OK);
    let launches = executor.launches.lock().expect("launch log");
    let prompt = &launches[0].1[0];
    assert!(prompt.starts_with(ELONE_BOOTSTRAP_OPENER), "{prompt}");
    assert!(
      prompt.contains(
        "Do at once what the user already stated clearly or approved, the way the user stated it."
      ),
      "{prompt}"
    );
    assert!(
      prompt.contains("When you recommend another way, give your read and the better approach"),
      "{prompt}"
    );
    assert!(prompt.contains("ask the user before you take it"), "{prompt}");
    assert!(
      prompt.contains("A high-consequence step without the user's take off still waits for it."),
      "{prompt}"
    );
    assert!(!prompt.contains("Confirm with the user before acting"), "{prompt}");
  }

  #[tokio::test]
  async fn fork_refuses_an_explicit_unresolvable_backend_and_persists_nothing() {
    let body = json!({"event_index": 1, "backend": "missing-backend"});
    assert_unresolvable_backend_persists_nothing("fork", "synthetic-a", body).await;
  }

  #[tokio::test]
  async fn fork_refuses_an_inherited_unresolvable_backend_and_persists_nothing() {
    assert_unresolvable_backend_persists_nothing(
      "fork",
      "missing-backend",
      json!({"event_index": 1}),
    )
    .await;
  }

  #[tokio::test]
  async fn elone_refuses_an_explicit_unresolvable_backend_and_persists_nothing() {
    let body = json!({"event_index": 1, "backend": "missing-backend"});
    assert_unresolvable_backend_persists_nothing("elone", "synthetic-a", body).await;
  }

  #[tokio::test]
  async fn elone_refuses_an_inherited_unresolvable_backend_and_persists_nothing() {
    assert_unresolvable_backend_persists_nothing(
      "elone",
      "missing-backend",
      json!({"event_index": 1}),
    )
    .await;
  }

  /// Acceptance ①: `fork` with a pool id keeps the pool id on the successor and launches its bootstrap run on the
  /// member the pool selects. The run records the member.
  #[tokio::test]
  #[ignore = "integration"]
  async fn fork_naming_a_pool_keeps_the_pool_and_launches_on_its_member() -> anyhow::Result<()> {
    use charliebot_tasks::test_support::recovery_support::{
      BACKEND_TYPE, Scripts, Stack, result_script,
    };

    let scripts = Scripts::new(vec![result_script("oriented")]);
    let options = ["fake", "fake2"].map(|id| scripts.option(id, BACKEND_TYPE)).to_vec();
    let stack = Stack::start_with(options, vec!["fake".to_string(), "fake2".to_string()]).await?;
    stack.write_access_key()?;
    let parent = seed_parent(stack.store(), "fake").await;

    let (headers, body) = json_request(json!({"backend": "pool"}));
    let handles = crate::test_support::stack_handles(&stack.features, &stack.tasks);
    let response = fork_session(
      State(Arc::clone(&stack.features)),
      State(SessionRouteState(handles)),
      AxumPath(parent.id.clone()),
      headers,
      body,
    )
    .await;
    let (status, meta) = answer(response).await;
    assert_eq!(status, StatusCode::OK, "{meta}");
    let child_id = meta["id"].as_str().expect("the successor has an id").to_string();
    assert_eq!(meta["backend"], "pool", "the successor keeps the pool id the request named");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    let run = loop {
      if let Some(run) = stack.run_records(&child_id)?.first() {
        let launch = stack
          .store()
          .run_dir(&child_id, &run.id)
          .join(charliebot_store::run_records::LAUNCH_TEXT_FILENAME);
        if launch.is_file() {
          break run.clone();
        }
      }
      anyhow::ensure!(std::time::Instant::now() < deadline, "the bootstrap run launches");
      tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    };
    assert_eq!(
      run.backend.as_deref(),
      Some("fake"),
      "the run records the member the pool selected"
    );
    let successor = stack.store().require_session(&child_id).await?;
    assert_eq!(successor.backend, "pool", "the successor session keeps the pool id");
    assert_eq!(
      successor.extra(charliebot_agents::model_pool::POOL_MEMBER_FIELD),
      Some(&json!("fake"))
    );
    Ok(())
  }
}

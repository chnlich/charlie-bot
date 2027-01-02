//! The session-message relay: a stored message starts its receiver's turn whatever the sender's request does, a retry
//! of a cut-off send delivers it once, and a `--no-wake` message starts no turn. A chat cancel whose caller leaves
//! still stops every live run.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use charliebot_core::config::CREDENTIALS_FILENAME;
use charliebot_core::event_types;
use charliebot_core::run_token::{self, RunTokenClaims};
use charliebot_services::{FeatureContext, RuntimeHooks};
use charliebot_store::compact::CompactValue;
use charliebot_store::metadata::TaskProfile;
use charliebot_store::{ChatEvent, CreateTask, RunKind, RunRecord, Store, StoreResult, TaskCaller};
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};
use tokio::sync::{Notify, oneshot};
use tower::ServiceExt;

use crate::dispatch::{DispatchExecutor, Dispatcher};
use crate::routes::{SESSION_MESSAGE_PATH, routes};
use crate::session_archive::{interleave, point};
use crate::test_support::task_runtime_over;

const SENDER: &str = "synthetic-sender";
/// Each world gets its own receiver id: the interleave holds are process-wide and keyed by session id, so tests that ran
/// in parallel on one id would take each other's holds.
static WORLDS: AtomicUsize = AtomicUsize::new(0);
const ACCESS_KEY: &str = "synthetic-access-key";
const SENDER_RUN: &str = "synthetic-sender-run";
const MESSAGE: &str = "synthetic message";
const PARK_TIMEOUT: Duration = Duration::from_secs(5);

/// Stands for the task executor: it claims the batch pending under the control lock, as the executor does, and starts one
/// turn per claimed batch. It runs no agent, and it starts none when no input is pending.
struct ClaimingExecutor {
  store: Arc<Store>,
  dispatch: Arc<Dispatcher>,
  turns: AtomicUsize,
  started: Notify,
}

impl ClaimingExecutor {
  async fn claim_turn(&self, session_id: &str) -> StoreResult<Option<String>> {
    let guard = self.store.control_lock().await;
    if self.dispatch.pending_inputs(session_id)?.is_empty() {
      return Ok(None);
    }
    let run_id = format!("synthetic-turn-{}", self.turns.fetch_add(1, Ordering::SeqCst) + 1);
    let run = synthetic_run(&run_id, session_id, RunKind::Work);
    self.store.register_run_locked(&guard, session_id, run, Some("synthetic turn")).await?;
    self.dispatch.claim_input_batch_locked(&guard, session_id, &run_id, None)?;
    drop(guard);
    self.store.record_launch(session_id, &run_id, 424242, "12345").await?;
    self.started.notify_one();
    Ok(Some(run_id))
  }
}

impl DispatchExecutor for ClaimingExecutor {
  fn launch<'a>(
    &'a self,
    session_id: &'a str,
    _pending_inputs: &'a [ChatEvent],
    _launch_run_id: Option<&'a str>,
  ) -> BoxFuture<'a, StoreResult<Option<String>>> {
    Box::pin(self.claim_turn(session_id))
  }
}

/// A home with a sender that holds a run token, a receiver, and the router of the task routes.
struct World {
  _home: tempfile::TempDir,
  features: Arc<FeatureContext>,
  router: Router,
  executor: Arc<ClaimingExecutor>,
  token: String,
  target: String,
}

impl World {
  async fn new() -> Self {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
      home.path().join(CREDENTIALS_FILENAME),
      format!("charliebot:\n  access_key: {ACCESS_KEY}\n"),
    )
    .unwrap();
    let features =
      charliebot_services::test_home::features_over(home.path(), Arc::new(RuntimeHooks::new()));
    let tasks = task_runtime_over(Arc::clone(&features));
    let target = format!("synthetic-target-{}", WORLDS.fetch_add(1, Ordering::SeqCst));
    create_session(&features, SENDER).await;
    create_session(&features, &target).await;
    let token = sender_token(&features).await;
    let executor = Arc::new(ClaimingExecutor {
      store: Arc::clone(&features.store),
      dispatch: Arc::clone(&tasks.dispatch),
      turns: AtomicUsize::new(0),
      started: Notify::new(),
    });
    let shared: Arc<dyn DispatchExecutor> = executor.clone();
    tasks.dispatch.set_executor(Some(shared));
    let router = routes(&tasks);
    Self { _home: home, features, router, executor, token, target }
  }

  fn request(&self, body: Value) -> Request<Body> {
    Request::builder()
      .method(Method::POST)
      .uri(SESSION_MESSAGE_PATH)
      .header(header::AUTHORIZATION, format!("Bearer {}", self.token))
      .header(header::CONTENT_TYPE, "application/json")
      .body(Body::from(body.to_string()))
      .unwrap()
  }

  fn agent_messages(&self) -> Vec<ChatEvent> {
    let events = self.features.store.load_chat_events_sync(&self.target).unwrap();
    events
      .into_iter()
      .filter(|event| {
        event.get("type").and_then(CompactValue::as_str) == Some(event_types::AGENT_MESSAGE)
      })
      .collect()
  }

  fn send_body(&self, no_wake: bool) -> Value {
    json!({ "target_session_id": self.target, "content": MESSAGE, "no_wake": no_wake })
  }
}

async fn create_session(features: &FeatureContext, session_id: &str) {
  let request = CreateTask {
    request_id: format!("synthetic-create-{session_id}"),
    task_parent_id: None,
    profile: TaskProfile::Manager,
    task: None,
    name: Some(format!("Synthetic {session_id}")),
    backend: Some("synthetic".to_string()),
    group: None,
    session_id: Some(session_id.to_string()),
  };
  features
    .store
    .create_task(request, TaskCaller::Operator, Map::new())
    .await
    .expect("the test session is created");
}

/// Register the sender's run and sign its token, as the server does for a run that its agent sends from.
async fn sender_token(features: &FeatureContext) -> String {
  let claims = RunTokenClaims {
    session_id: SENDER.to_string(),
    run_id: SENDER_RUN.to_string(),
    agent: "synthetic-agent".to_string(),
  };
  let guard = features.store.control_lock().await;
  let run = synthetic_run(SENDER_RUN, SENDER, RunKind::Work);
  features.store.register_run_locked(&guard, SENDER, run, Some("synthetic run")).await.unwrap();
  drop(guard);
  features.store.record_launch(SENDER, SENDER_RUN, 424242, "12345").await.unwrap();
  run_token::sign_run_token(&claims, ACCESS_KEY).unwrap()
}

fn synthetic_run(run_id: &str, session_id: &str, kind: RunKind) -> RunRecord {
  RunRecord {
    charliebot_home: None,
    id: run_id.to_string(),
    session_id: session_id.to_string(),
    kind,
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
  }
}

/// Send one message from the sender and cut its request off after the message is stored, as a client that gives up on
/// its outcome does. The relay is parked at the admitted point until the test releases it.
async fn cut_off_send(world: &World) {
  let (parked, reached) = oneshot::channel();
  let (release, released) = oneshot::channel::<()>();
  interleave::hold(point::SESSION_MESSAGE_ADMITTED, &world.target, move || {
    Box::pin(async move {
      parked.send(()).expect("the test waits for the parked relay");
      released.await.expect("the test releases the parked relay");
    })
  });
  let request = world.request(world.send_body(false));
  let caller = tokio::spawn(world.router.clone().oneshot(request));
  tokio::time::timeout(PARK_TIMEOUT, reached).await.expect("the relay stores the message").unwrap();
  caller.abort();
  let outcome = caller.await;
  assert!(matches!(&outcome, Err(error) if error.is_cancelled()), "caller outcome: {outcome:?}");
  release.send(()).ok();
}

/// The first turn of the receiver starts after the sender's request is gone: the stored message is dispatched once.
#[tokio::test]
async fn a_stored_message_starts_its_turn_after_its_sender_disconnects() {
  let world = World::new().await;
  cut_off_send(&world).await;
  tokio::time::timeout(PARK_TIMEOUT, world.executor.started.notified())
    .await
    .expect("the stored message starts the receiver's turn");
  assert_eq!(world.executor.turns.load(Ordering::SeqCst), 1);
  assert_eq!(world.agent_messages().len(), 1);
}

/// A retry of a cut-off send, with the same run token and content, replays the stored message: one message event and one
/// turn in all.
#[tokio::test]
async fn a_retry_after_a_cut_off_send_delivers_once_and_starts_one_turn() {
  let world = World::new().await;
  cut_off_send(&world).await;
  tokio::time::timeout(PARK_TIMEOUT, world.executor.started.notified())
    .await
    .expect("the stored message starts the receiver's turn");
  let retry = world.router.clone().oneshot(world.request(world.send_body(false))).await.unwrap();
  assert_eq!(retry.status(), StatusCode::OK);
  assert_eq!(world.agent_messages().len(), 1, "the retry replays the stored message");
  assert_eq!(world.executor.turns.load(Ordering::SeqCst), 1, "the retry starts no second turn");
}

/// A `--no-wake` message is stored for the receiver's next turn, and no turn starts for it.
#[tokio::test]
async fn a_no_wake_message_is_stored_and_starts_no_turn() {
  let world = World::new().await;
  let response = world.router.clone().oneshot(world.request(world.send_body(true))).await.unwrap();
  assert_eq!(response.status(), StatusCode::OK);
  let body: Value =
    serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap();
  assert_eq!(body["status"], "queued");
  assert_eq!(world.agent_messages().len(), 1);
  assert_eq!(world.executor.turns.load(Ordering::SeqCst), 0);
}

/// Register one run of the target with a live process, as a launch does, so that a stop of it follows through.
async fn launch_live_run(world: &World, run_id: &str) {
  let guard = world.features.store.control_lock().await;
  let run = synthetic_run(run_id, &world.target, RunKind::Work);
  world
    .features
    .store
    .register_run_locked(&guard, &world.target, run, Some("synthetic run"))
    .await
    .unwrap();
  drop(guard);
  world.features.store.record_launch(&world.target, run_id, 424242, "12345").await.unwrap();
}

/// A chat cancel whose caller leaves after the first stop still stops the second live run: each stop runs to its end.
#[tokio::test]
async fn a_chat_cancel_whose_caller_leaves_still_stops_every_live_run() {
  let world = World::new().await;
  let runs = ["synthetic-live-run-1", "synthetic-live-run-2"];
  for run_id in runs {
    launch_live_run(&world, run_id).await;
  }
  let (parked, reached) = oneshot::channel();
  let (release, released) = oneshot::channel::<()>();
  let (second, second_stopped) = oneshot::channel();
  interleave::hold(point::CHAT_CANCEL_STOPPED, &world.target, move || {
    Box::pin(async move {
      parked.send(()).expect("the test waits for the first stop");
      released.await.expect("the test releases the cancel");
    })
  });
  interleave::hold(point::CHAT_CANCEL_STOPPED, &world.target, move || {
    Box::pin(async move {
      second.send(()).expect("the test waits for the second stop");
    })
  });
  let request = Request::builder()
    .method(Method::POST)
    .uri(format!("/api/chat/{}/cancel", world.target))
    .header(header::AUTHORIZATION, format!("Bearer {ACCESS_KEY}"))
    .body(Body::empty())
    .unwrap();
  let caller = tokio::spawn(world.router.clone().oneshot(request));
  tokio::time::timeout(PARK_TIMEOUT, reached)
    .await
    .expect("the cancel stops the first run")
    .unwrap();
  caller.abort();
  let outcome = caller.await;
  assert!(matches!(&outcome, Err(error) if error.is_cancelled()), "caller outcome: {outcome:?}");
  release.send(()).ok();
  tokio::time::timeout(PARK_TIMEOUT, second_stopped)
    .await
    .expect("the cancel stops the second run")
    .unwrap();
  for run_id in runs {
    assert!(
      world.features.store.run_stop_requested(&world.target, run_id).unwrap(),
      "{run_id} holds no stop request"
    );
  }
}

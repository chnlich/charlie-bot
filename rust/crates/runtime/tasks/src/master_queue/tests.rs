use charliebot_backends::drivers::claude_code::EXCLUDE_DYNAMIC_SECTIONS_FLAG;
use charliebot_backends::drivers::claude_code::claude_compaction;
use charliebot_backends::drivers::claude_code::claude_idle_compaction;
use charliebot_backends::drivers::claude_code::claude_lifecycle::ClaudeCodeLifecycle;
use charliebot_backends::drivers::claude_code::claude_metadata;
use charliebot_backends::drivers::claude_code::login_dirs;
use charliebot_core::config::BackendOption;

use charliebot_services::backend::Env;
use charliebot_services::backend::UsageResolver;
use charliebot_services::test_home::features_with_config;
use charliebot_services::{HookError, RuntimeHooks};
use charliebot_store::metadata::TaskProfile;
use charliebot_store::run_records::{RunKind, run_record_text};
use charliebot_store::{
  CreateTask, SIDEBAR_CHANNEL, SharedChatEvent, Store, TaskCaller, session_channel,
};
use serde_json::{Map, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::*;
use crate::master_state::{
  MasterResumeRecord, MasterResumeRequest, TaskFinishCallback, TaskRunBinding,
};
use crate::test_fixtures;

mod turn_end_spy;
mod turn_end_tests;

struct SyntheticUsageResolver;

impl UsageResolver for SyntheticUsageResolver {
  fn resolve(
    &self,
    _session_id: &str,
    _meta: &SessionMetadata,
    _events: &[SharedChatEvent],
  ) -> anyhow::Result<Option<Map<String, Value>>> {
    Ok(Some(Map::from_iter([("context_tokens".to_string(), json!(321))])))
  }
}

fn register_synthetic_usage(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.usage_resolver("synthetic_usage", Arc::new(|_host| Arc::new(SyntheticUsageResolver)))
}

/// A pool on a fresh home; these tests never record a member out, so the home needs no state file.
pub(crate) fn test_pool() -> Arc<BackendPool> {
  let home = tempfile::tempdir().unwrap();
  Arc::new(BackendPool::new(
    Arc::new(RuntimeHooks::new()),
    Arc::new(charliebot_agents::quota_ledger::QuotaLedger::open(home.path())),
    Arc::new(charliebot_agents::slot_reservation::ReservationTable::new(true)),
    Arc::new(charliebot_agents::slot_selector::RotationPositions::default()),
  ))
}

fn context_features(home: &Path) -> Arc<FeatureContext> {
  let mut registry = RuntimeHooks::new();
  registry.install_package("tests.synthetic_usage", register_synthetic_usage).unwrap();
  registry.install_package("tests.turn_end_spy", turn_end_spy::register_turn_end_spy).unwrap();
  let registry = Arc::new(registry);
  let mut config = registry.load_config(home).unwrap();
  config.backends.options.push(BackendOption {
    id: "synthetic-resolver".to_string(),
    label: "Synthetic resolver".to_string(),
    model: "synthetic-model".to_string(),
    prompt_overlay: None,
    billing: None,
    backend_type: "synthetic_usage".to_string(),
    type_fields: serde_yaml::Mapping::new(),
    visible: true,
  });
  crate::test_fixtures::write_checkout(home);
  features_with_config(home, home, Env::new(), config, registry)
}

/// A task completion over `features`: the callbacks of these tests never close a task, so it has no trigger owner.
fn completion_of(features: &Arc<FeatureContext>) -> Arc<TaskCompletion> {
  TaskCompletion::with_dispatcher(Arc::clone(features)).0
}

/// The session usage owner over `features`, as the task objects build it.
pub(crate) fn usage_of(features: &Arc<FeatureContext>) -> Arc<SessionUsage> {
  Arc::new(SessionUsage::new(
    Arc::clone(&features.config),
    Arc::clone(&features.store),
    Arc::clone(&features.hooks),
  ))
}

async fn append_events(store: &Store, session_id: &str, events: &[Value]) {
  for event in events {
    store.append_chat_event(session_id, event.clone()).await.unwrap();
  }
}

fn manager_metadata(session_id: &str, backend: &str) -> SessionMetadata {
  let mut meta = SessionMetadata::new(session_id, "Synthetic session", TaskProfile::Manager);
  meta.backend = backend.to_string();
  meta
}

#[test]
fn running_turn_snapshot_reads_the_shared_metadata_object() {
  let home = tempfile::tempdir().unwrap();
  let features = context_features(home.path());
  let queue = MasterQueue::new(test_pool(), usage_of(&features));
  let mut running = SessionMetadata::new("running", "Running", TaskProfile::Manager);
  running.native_backend = Some("fable".to_string());
  let running = Arc::new(Mutex::new(running));
  queue
    .state
    .lock()
    .expect("master queue mutex is not poisoned")
    .running_turns
    .insert("running".to_string(), Arc::clone(&running));

  let lifecycle = ClaudeCodeLifecycle::new();
  lifecycle.record_account_label(&mut running.lock().unwrap(), Some("synthetic-a"));

  let other_turns = queue.running_turns_except("observer");
  assert_eq!(other_turns.len(), 1);
  assert_eq!(claude_metadata::account_of(&other_turns[0]).as_deref(), Some("synthetic-a"));
  assert!(queue.running_turns_except("running").is_empty());
}

#[tokio::test]
async fn post_turn_persists_the_lifecycle_label_from_shared_metadata() {
  let lifecycle = Arc::new(ClaudeCodeLifecycle::new());
  let lifecycles: Vec<Arc<dyn BackendLifecycle>> = vec![lifecycle.clone()];
  let session_meta =
    Arc::new(Mutex::new(SessionMetadata::new("running", "Running", TaskProfile::Manager)));
  lifecycle.record_account_label(&mut session_meta.lock().unwrap(), Some("synthetic-a"));
  let persisted = Arc::new(Mutex::new(Vec::new()));
  let persist: PersistAccountLabelFn = {
    let persisted = Arc::clone(&persisted);
    Arc::new(move |session_id, label| {
      let persisted = Arc::clone(&persisted);
      Box::pin(async move {
        persisted.lock().unwrap().push((session_id, label.clone()));
        Ok(Some(label))
      })
    })
  };

  let account_label =
    persist_shared_account_label(&session_meta, &lifecycles, "running", Some(&persist))
      .await
      .unwrap()
      .unwrap();

  assert_eq!(account_label.label, "synthetic-a");
  assert_eq!(account_label.read_back, Some(Some("synthetic-a".to_string())));
  assert_eq!(*persisted.lock().unwrap(), [("running".to_string(), "synthetic-a".to_string())]);
}

#[tokio::test]
async fn context_state_callback_uses_the_resolver_and_event_fold() {
  let home = tempfile::tempdir().unwrap();
  let features = context_features(home.path());
  let queue = Arc::new(MasterQueue::new(test_pool(), usage_of(&features)));
  let callbacks = queue.session_callbacks(
    Arc::clone(&features),
    completion_of(&features),
    Arc::new(|_| Ok((false, String::new()))),
  );
  let context_state = callbacks.context_state.as_ref().unwrap();

  append_events(
    &features.store,
    "resolver-session",
    &[
      json!({
        "type": "system", "subtype": "context_reading",
        "context_reading": {"context_tokens": 11},
      }),
      json!({"type": "result", "timestamp": "2026-10-18T10:00:00Z"}),
    ],
  )
  .await;
  let (context_tokens, last_request_at) = context_state(
    "resolver-session".to_string(),
    manager_metadata("resolver-session", "synthetic-resolver"),
  )
  .await
  .unwrap();
  assert_eq!(context_tokens, Some(321));
  assert_eq!(last_request_at.map(|value| value.to_str()), Some("2026-10-18T10:00:00Z".to_string()));

  append_events(
    &features.store,
    "assistant-session",
    &[
      json!({
        "type": "result", "timestamp": "2026-10-18T10:00:01Z",
        "usage": {"input_tokens": 1_000_000},
      }),
      json!({
        "type": "assistant", "timestamp": "2026-10-18T10:00:02Z", "parent_tool_use_id": "tool-1",
        "message": {"usage": {"input_tokens": 500}},
      }),
      json!({
        "type": "assistant", "timestamp": "2026-10-18T10:00:03Z",
        "message": {"usage": {"input_tokens": 100, "cache_creation_input_tokens": 20, "cache_read_input_tokens": 30}},
      }),
      json!({"type": "assistant", "timestamp": "2026-10-18T10:00:04Z", "message": {"content": "hello"}}),
    ],
  )
  .await;
  let (context_tokens, last_request_at) = context_state(
    "assistant-session".to_string(),
    manager_metadata("assistant-session", "unregistered-backend"),
  )
  .await
  .unwrap();
  assert_eq!(context_tokens, Some(150));
  assert_eq!(last_request_at.map(|value| value.to_str()), Some("2026-10-18T10:00:04Z".to_string()));

  append_events(
    &features.store,
    "reading-session",
    &[
      json!({"type": "result", "usage": {"input_tokens": 1_000_000}}),
      json!({
        "type": "system", "subtype": "context_reading",
        "context_reading": {"context_tokens": 10_000},
      }),
      json!({
        "type": "system", "subtype": "context_reading",
        "context_reading": {"context_tokens": 118_234},
      }),
    ],
  )
  .await;
  let (context_tokens, _) = context_state(
    "reading-session".to_string(),
    manager_metadata("reading-session", "unregistered-backend"),
  )
  .await
  .unwrap();
  assert_eq!(context_tokens, Some(118_234));

  append_events(
    &features.store,
    "compact-session",
    &[
      json!({"type": "assistant", "message": {"usage": {"input_tokens": 500}}}),
      json!({"type": "system", "subtype": "compact_boundary", "compact_metadata": {"post_tokens": 120}}),
      json!({"type": "system", "subtype": "compact_boundary", "compact_metadata": {}}),
    ],
  )
  .await;
  let (context_tokens, _) = context_state(
    "compact-session".to_string(),
    manager_metadata("compact-session", "unregistered-backend"),
  )
  .await
  .unwrap();
  assert_eq!(context_tokens, Some(120));

  append_events(
    &features.store,
    "unknown-session",
    &[
      json!({"type": "assistant", "message": {"content": "hello"}}),
      json!({"type": "result", "usage": {"input_tokens": 999_999}}),
    ],
  )
  .await;
  let (context_tokens, _) = context_state(
    "unknown-session".to_string(),
    manager_metadata("unknown-session", "unregistered-backend"),
  )
  .await
  .unwrap();
  assert_eq!(context_tokens, None);
}

#[tokio::test]
async fn queue_mark_unread_emits_one_sidebar_frame_for_a_flag_flip() {
  let home = tempfile::tempdir().unwrap();
  let features = context_features(home.path());
  let queue = Arc::new(MasterQueue::new(test_pool(), usage_of(&features)));
  let callbacks = queue.session_callbacks(
    Arc::clone(&features),
    completion_of(&features),
    Arc::new(|_| Ok((false, String::new()))),
  );
  let session_id = "queue-unread";
  features
    .store
    .create_task(
      CreateTask {
        request_id: "root-queue-unread".to_string(),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: None,
        name: Some("Queue unread".to_string()),
        backend: Some("synthetic-resolver".to_string()),
        group: None,
        session_id: Some(session_id.to_string()),
      },
      TaskCaller::System,
      Map::new(),
    )
    .await
    .unwrap();
  let mut sidebar = features.store.subscribe(SIDEBAR_CHANNEL);

  let marked_unread = features.store.mark_unread(session_id).await.unwrap().unwrap();

  assert!(marked_unread.has_unread);
  let frame = tokio::time::timeout(Duration::from_secs(1), sidebar.recv()).await.unwrap().unwrap();
  assert_eq!(
    serde_json::from_str::<Value>(&frame).unwrap(),
    json!({
      "type": "unread_changed",
      "session_id": session_id,
      "has_unread": true,
    })
  );

  let marked_read = features.store.mark_read(session_id).await.unwrap().unwrap();

  assert!(!marked_read.has_unread);
  let frame = tokio::time::timeout(Duration::from_secs(1), sidebar.recv()).await.unwrap().unwrap();
  assert_eq!(
    serde_json::from_str::<Value>(&frame).unwrap(),
    json!({
      "type": "unread_changed",
      "session_id": session_id,
      "has_unread": false,
    })
  );

  (callbacks.mark_unread)(session_id.to_string()).await.unwrap();

  let frame = tokio::time::timeout(Duration::from_secs(1), sidebar.recv()).await.unwrap().unwrap();
  assert_eq!(
    serde_json::from_str::<Value>(&frame).unwrap(),
    json!({
      "type": "unread_changed",
      "session_id": session_id,
      "has_unread": true,
    })
  );
  assert!(tokio::time::timeout(Duration::from_millis(10), sidebar.recv()).await.is_err());
}

#[tokio::test]
async fn a_thinking_tokens_event_reaches_neither_the_session_log_nor_the_socket() {
  let home = tempfile::tempdir().unwrap();
  let features = context_features(home.path());
  let queue = Arc::new(MasterQueue::new(test_pool(), usage_of(&features)));
  let callbacks = queue.session_callbacks(
    Arc::clone(&features),
    completion_of(&features),
    Arc::new(|_| Ok((false, String::new()))),
  );
  let session_id = "thinking-tokens";
  features.store.prime_aggregator(session_id).await.unwrap();
  let mut socket = features.store.subscribe(&session_channel(session_id));

  let user = json!({"type": "user", "content": "think about it"});
  let thinking = json!({"type": "system", "subtype": "thinking_tokens", "estimated_tokens": 50});
  let assistant =
    json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "reply"}]}});
  for event in [user, thinking, assistant] {
    (callbacks.persist_and_broadcast)(session_id.to_string(), event).await.unwrap();
  }

  let log = std::fs::read_to_string(features.store.chat_events_path(session_id)).unwrap();
  let stored: Vec<Value> = log.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
  let types: Vec<&str> = stored.iter().map(|event| event["type"].as_str().unwrap()).collect();
  assert_eq!(types, ["user", "assistant"], "the progress event is not appended");

  let mut frames = Vec::new();
  while let Ok(Some(frame)) = tokio::time::timeout(Duration::from_millis(50), socket.recv()).await {
    frames.push(serde_json::from_str::<Value>(&frame).unwrap());
  }
  assert!(
    frames.iter().all(|frame| frame["type"] != event_types::SYSTEM),
    "no progress frame is broadcast: {frames:?}"
  );
  assert!(
    frames.iter().any(|frame| frame[event_types::EVENT_INDEX] == 1),
    "the assistant frame keeps the log position it has without the progress line: {frames:?}"
  );
}

/// A manager turn that starts no agent: its session pins no backend, so the queue refuses it.
fn refused_turn(
  queue: &Arc<MasterQueue>,
  features: &Arc<FeatureContext>,
  session_id: &str,
  on_task_finish: TaskFinishCallback,
) -> MasterTurnRequest {
  let callbacks = SessionCallbacks {
    after_round: None,
    ..queue.session_callbacks(
      Arc::clone(features),
      completion_of(features),
      Arc::new(|_| Ok((false, String::new()))),
    )
  };
  MasterTurnRequest {
    cfg: features.config.get().unwrap(),
    session_meta: manager_metadata(session_id, ""),
    user_content: "synthetic turn".to_string(),
    callbacks,
    user_event_ids: Vec::new(),
    task_instructions: String::new(),
    task_run: TaskRunBinding {
      session_id: session_id.to_string(),
      run_id: "synthetic-run".to_string(),
      transport_dir: PathBuf::from("synthetic-transport"),
      fresh_native_context: false,
    },
    on_task_spawn: Arc::new(
      |_: u32, _: Option<String>| -> BoxFuture<'static, anyhow::Result<()>> {
        Box::pin(async { Ok(()) })
      },
    ),
    on_task_finish,
    backend_option: None,
    extra_claude_flags: None,
    uploaded_files: None,
    extra_env: None,
  }
}

/// A finish callback that records whether the turn's session was busy when the turn finished.
fn busy_at_finish(
  features: &Arc<FeatureContext>,
  session_id: &str,
  observed: Arc<Mutex<Vec<bool>>>,
) -> TaskFinishCallback {
  let features = Arc::clone(features);
  let session_id = session_id.to_string();
  Arc::new(move |_: Option<String>, _: i32, _: Map<String, Value>, _: Value, _: Option<String>| {
    let features = Arc::clone(&features);
    let session_id = session_id.clone();
    let observed = Arc::clone(&observed);
    Box::pin(async move {
      observed.lock().unwrap().push(features.store.busy_since(&session_id).is_some());
      Ok(false)
    })
  })
}

/// Whether the session's busy interval closes within one second. A consumer that never retires keeps it open.
async fn busy_interval_closes(features: &FeatureContext, session_id: &str) -> bool {
  tokio::time::timeout(std::time::Duration::from_secs(1), async {
    while features.store.busy_since(session_id).is_some() {
      tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
  })
  .await
  .is_ok()
}

#[tokio::test]
async fn retirement_runs_task_tree_activity_without_the_queue_mutex() {
  let home = tempfile::tempdir().unwrap();
  let features = context_features(home.path());
  let queue = Arc::new(MasterQueue::new(test_pool(), usage_of(&features)));
  let queue_ref = Arc::downgrade(&queue);
  let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
  let activity_calls = Arc::clone(&calls);
  let activity: TaskTreeActivityFn = Arc::new(move |_session_id| {
    let queue = queue_ref.upgrade().unwrap();
    let _state = queue.state.try_lock().expect("activity callback runs outside the queue mutex");
    activity_calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    Ok((false, String::new()))
  });
  let turn = queue.session_callbacks(Arc::clone(&features), completion_of(&features), activity);

  let (callbacks, active) = queue.retire("synthetic-retire", &turn);

  assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 1);
  assert!(!active.unwrap());
  assert_eq!(callbacks.features.store.busy_since("synthetic-retire"), None);
}

#[tokio::test]
async fn a_drained_manager_turn_clears_the_busy_state_it_opened() {
  let home = tempfile::tempdir().unwrap();
  let features = context_features(home.path());
  let queue = Arc::new(MasterQueue::new(test_pool(), usage_of(&features)));
  let observed = Arc::new(Mutex::new(Vec::new()));
  let on_finish = busy_at_finish(&features, "drained-session", Arc::clone(&observed));

  queue.run_message(refused_turn(&queue, &features, "drained-session", on_finish)).await.unwrap();

  assert!(busy_interval_closes(&features, "drained-session").await);
  assert_eq!(*observed.lock().unwrap(), [true]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_enqueue_racing_the_consumer_teardown_runs_once_and_marks_busy() {
  let home = tempfile::tempdir().unwrap();
  let features = context_features(home.path());
  let queue = Arc::new(MasterQueue::new(test_pool(), usage_of(&features)));
  for delay in [0, 7] {
    let session_id = format!("race-session-{delay}");
    let first_observed = Arc::new(Mutex::new(Vec::new()));
    let second_observed = Arc::new(Mutex::new(Vec::new()));
    let first = refused_turn(
      &queue,
      &features,
      &session_id,
      busy_at_finish(&features, &session_id, Arc::clone(&first_observed)),
    );
    let second = refused_turn(
      &queue,
      &features,
      &session_id,
      busy_at_finish(&features, &session_id, Arc::clone(&second_observed)),
    );

    let first_queue = Arc::clone(&queue);
    let first_run = tokio::spawn(async move { first_queue.run_message(first).await });
    for _ in 0..delay {
      tokio::task::yield_now().await;
    }
    let second_queue = Arc::clone(&queue);
    let second_run = tokio::spawn(async move { second_queue.run_message(second).await });
    first_run.await.unwrap().unwrap();
    second_run.await.unwrap().unwrap();

    assert_eq!(*first_observed.lock().unwrap(), [true], "delay {delay}");
    assert_eq!(*second_observed.lock().unwrap(), [true], "delay {delay}");
    assert!(busy_interval_closes(&features, &session_id).await, "delay {delay}");
  }
}

const CC_SESSION_ID: &str = "11111111-2222-3333-4444-555555555555";

/// One idle compaction the fake runner received, with the fields the trigger path passes.
#[derive(Clone, Debug)]
pub(crate) struct RecordedRun {
  argv: Vec<String>,
  env: Env,
  pub(crate) cwd: PathBuf,
  config_dir: PathBuf,
  pub(crate) session_id: String,
  pub(crate) account_label: String,
  pre_tokens: Option<i64>,
  pub(crate) trigger: String,
  failure_trigger: Option<String>,
  pub(crate) model: String,
  family: String,
}

/// A compaction runner that records each run and reports a successful compaction.
pub(crate) fn recording_runner(runs: Arc<Mutex<Vec<RecordedRun>>>) -> CompactionRunFn {
  runner(move |run| {
    runs.lock().unwrap().push(RecordedRun {
      argv: run.argv.clone(),
      env: run.env.clone(),
      cwd: run.cwd.to_path_buf(),
      config_dir: run.config_dir.to_path_buf(),
      session_id: run.session_id.to_string(),
      account_label: run.account_label.to_string(),
      pre_tokens: run.pre_tokens,
      trigger: run.trigger.to_string(),
      failure_trigger: run.failure_trigger.map(str::to_string),
      model: run.model.to_string(),
      family: run.family.to_string(),
    });
    Box::pin(async {
      Ok(claude_compaction::CompactionOutcome {
        ok: true,
        error: None,
        models: Vec::new(),
        post_tokens: Some(9_111),
        cache_read_tokens: Some(118_000),
      })
    })
  })
}

/// Wrap a closure as a compaction runner; the bound gives the closure its lifetime-generic signature.
fn runner<F>(run: F) -> CompactionRunFn
where
  F: for<'a> Fn(
      claude_compaction::CompactionRun<'a>,
    ) -> BoxFuture<'a, anyhow::Result<claude_compaction::CompactionOutcome>>
    + Send
    + Sync
    + 'static,
{
  Arc::new(run)
}

/// Arm the trigger path for a session's last round, as `arm_idle_after_round` does at the round's end. The session
/// and the round both name `backend`.
async fn arm_round(
  queue: &Arc<MasterQueue>,
  features: &Arc<FeatureContext>,
  session_id: &str,
  backend: &str,
) {
  let persist: PersistAndBroadcastFn =
    Arc::new(|_: String, _: Value| -> BoxFuture<'static, anyhow::Result<()>> {
      Box::pin(async { Ok(()) })
    });
  arm_idle_compaction(
    Arc::clone(features),
    Arc::downgrade(queue),
    features.config.get().unwrap(),
    session_id.to_string(),
    backend.to_string(),
    backend.to_string(),
    persist,
  )
  .await
  .unwrap();
}

#[tokio::test]
async fn a_worker_run_start_sends_the_running_frame_its_manager_turn_start_sends() {
  let home = tempfile::tempdir().unwrap();
  let features = context_features(home.path());
  let parent = test_fixtures::manager_session(
    &features,
    "running-frame-parent",
    "synthetic-resolver",
    None,
    "cc-frame",
  )
  .await;
  let worker = test_fixtures::dispatched_worker_session(
    &features,
    &parent.id,
    "running-frame-worker",
    "Running frame worker",
    "/synthetic/worker-checkout",
  )
  .await;
  let run_id = "run-running-frame";
  let guard = features.store.control_lock().await;
  features
    .store
    .register_run_locked(
      &guard,
      &worker.id,
      test_fixtures::run_record(&worker.id, run_id, RunKind::Work),
      None,
    )
    .await
    .unwrap();
  drop(guard);
  let pid = std::process::id();
  let pid_start = charliebot_core::proc_identity::read_pid_stat(pid).unwrap().pid_start;
  let mut sidebar = features.store.subscribe(SIDEBAR_CHANNEL);

  let launched = features.store.record_launch(&worker.id, run_id, pid, &pid_start).await.unwrap();
  crate::dispatch::note_run_liveness(&features.store, &worker.id, &launched).await;

  let frame = loop {
    let frame = tokio::time::timeout(Duration::from_secs(1), sidebar.recv())
      .await
      .expect("the worker's start sends a running_changed frame")
      .unwrap();
    let value: Value = serde_json::from_str(&frame).unwrap();
    if value["type"] == "running_changed" && value["session_id"] == worker.id.as_str() {
      break value;
    }
  };
  let busy_since =
    features.store.busy_since(&worker.id).expect("the start opened the busy interval");
  assert_eq!(frame["has_running_tasks"], json!(true));
  assert_eq!(frame["thinking_since"], json!(busy_since.to_isoformat_text()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_queued_before_the_trigger_registers_makes_it_skip() {
  let root = tempfile::tempdir().unwrap();
  let account_dir = root.path().join("account-a");
  test_fixtures::write_transcript(&account_dir, CC_SESSION_ID);
  let features = test_fixtures::claude_features(
    &root.path().join("home"),
    &test_fixtures::claude_config(Some(account_dir.as_path())),
  );
  let meta = test_fixtures::manager_session(
    &features,
    "a_turn_queued_before_the_trigger_registers_makes_it_skip",
    "fable",
    Some("acct-a"),
    CC_SESSION_ID,
  )
  .await;
  let request = UtcDateTime::now().to_str();
  test_fixtures::append_reading_and_request(&features, &meta.id, 120_000, &request).await;
  let runs = Arc::new(Mutex::new(Vec::new()));
  let queue = Arc::new(MasterQueue::with_compaction_runner(
    test_pool(),
    usage_of(&features),
    recording_runner(Arc::clone(&runs)),
  ));
  arm_round(&queue, &features, &meta.id, "fable").await;
  let queued = test_fixtures::work_item(&queue, &features, meta.clone());
  queue.state.lock().unwrap().session_queues.entry(meta.id.clone()).or_default().push_back(queued);

  let started =
    claude_idle_compaction::IdleCompaction::shared().fire_at(&meta.id, UtcDateTime::now()).unwrap();

  assert!(started.is_none());
  assert!(runs.lock().unwrap().is_empty());
  assert!(!claude_idle_compaction::IdleCompaction::shared().is_running(&meta.id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_trigger_path_starts_one_idle_run_on_the_sessions_own_command_line() {
  let root = tempfile::tempdir().unwrap();
  let account_dir = root.path().join("account-a");
  test_fixtures::write_transcript(&account_dir, CC_SESSION_ID);
  let features = test_fixtures::claude_features(
    &root.path().join("home"),
    &test_fixtures::claude_config(Some(account_dir.as_path())),
  );
  let meta = test_fixtures::manager_session(
    &features,
    "the_trigger_path_starts_one_idle_run_on_the_sessions_own_command_line",
    "fable",
    Some("acct-a"),
    CC_SESSION_ID,
  )
  .await;
  let request = UtcDateTime::now().to_str();
  test_fixtures::append_reading_and_request(&features, &meta.id, 120_000, &request).await;
  let runs = Arc::new(Mutex::new(Vec::new()));
  let queue = Arc::new(MasterQueue::with_compaction_runner(
    test_pool(),
    usage_of(&features),
    recording_runner(Arc::clone(&runs)),
  ));
  arm_round(&queue, &features, &meta.id, "fable").await;

  let started = claude_idle_compaction::IdleCompaction::shared()
    .fire_at(&meta.id, UtcDateTime::now())
    .unwrap()
    .expect("every idle condition holds");
  started.await.unwrap();

  let [run]: [RecordedRun; 1] = runs.lock().unwrap().clone().try_into().unwrap();
  let cfg = features.config.get().unwrap();
  // The command line resumes the session's Claude session and keeps the per-machine sections out of the prompt.
  assert!(run.argv.windows(2).any(|pair| pair[0] == "--resume" && pair[1] == CC_SESSION_ID));
  assert!(run.argv.iter().any(|arg| arg == EXCLUDE_DYNAMIC_SECTIONS_FLAG));
  assert!(run.argv.windows(2).any(|pair| pair[0] == "--model" && pair[1] == "claude-fable-5-1"));
  assert_eq!(run.cwd, cfg.sessions_dir().join(&meta.id));
  // The transcript lookup inside the compaction reads the Claude session id, not the CharlieBot one.
  assert_eq!(run.session_id, CC_SESSION_ID);
  assert_eq!(run.config_dir, account_dir);
  assert_eq!(run.pre_tokens, Some(120_000));
  assert_eq!((run.trigger.as_str(), run.failure_trigger.as_deref()), ("idle", Some("idle")));
  assert_eq!((run.model.as_str(), run.family.as_str()), ("claude-fable-5-1", "fable"));
  assert!(!claude_idle_compaction::IdleCompaction::shared().is_running(&meta.id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unpooled_session_uses_its_default_login_directory() {
  let root = tempfile::tempdir().unwrap();
  let default_dir = root.path().join("default-claude");
  test_fixtures::write_transcript(&default_dir, CC_SESSION_ID);
  let _login = ClaudeConfigDirGuard::set(&default_dir);
  let features =
    test_fixtures::claude_features(&root.path().join("home"), &test_fixtures::claude_config(None));
  let meta = test_fixtures::manager_session(
    &features,
    "an_unpooled_session_uses_its_default_login_directory",
    "fable",
    None,
    CC_SESSION_ID,
  )
  .await;
  let request = UtcDateTime::now().to_str();
  test_fixtures::append_reading_and_request(&features, &meta.id, 120_000, &request).await;
  let runs = Arc::new(Mutex::new(Vec::new()));
  let queue = Arc::new(MasterQueue::with_compaction_runner(
    test_pool(),
    usage_of(&features),
    recording_runner(Arc::clone(&runs)),
  ));
  arm_round(&queue, &features, &meta.id, "fable").await;

  let started = claude_idle_compaction::IdleCompaction::shared()
    .fire_at(&meta.id, UtcDateTime::now())
    .unwrap()
    .expect("every idle condition holds");
  started.await.unwrap();

  let [run]: [RecordedRun; 1] = runs.lock().unwrap().clone().try_into().unwrap();
  assert_eq!(run.session_id, CC_SESSION_ID);
  assert_eq!(run.config_dir, default_dir);
  assert_eq!(
    run.env.get(login_dirs::CLAUDE_CONFIG_DIR_ENV),
    Some(&default_dir.to_string_lossy().into_owned())
  );
  assert_eq!(run.account_label, "default");
}

fn panicking_run<'a>(
  _run: claude_compaction::CompactionRun<'a>,
) -> BoxFuture<'a, anyhow::Result<claude_compaction::CompactionOutcome>> {
  panic!("synthetic compaction panic")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_panicking_idle_run_leaves_no_running_entry_and_no_start_reservation() {
  let root = tempfile::tempdir().unwrap();
  let account_dir = root.path().join("account-a");
  test_fixtures::write_transcript(&account_dir, CC_SESSION_ID);
  let features = test_fixtures::claude_features(
    &root.path().join("home"),
    &test_fixtures::claude_config(Some(account_dir.as_path())),
  );
  let meta = test_fixtures::manager_session(
    &features,
    "a_panicking_idle_run_leaves_no_running_entry_and_no_start_reservation",
    "fable",
    Some("acct-a"),
    CC_SESSION_ID,
  )
  .await;
  let request = UtcDateTime::now().to_str();
  test_fixtures::append_reading_and_request(&features, &meta.id, 120_000, &request).await;
  let queue = Arc::new(MasterQueue::with_compaction_runner(
    test_pool(),
    usage_of(&features),
    runner(panicking_run),
  ));
  arm_round(&queue, &features, &meta.id, "fable").await;

  let started = claude_idle_compaction::IdleCompaction::shared()
    .fire_at(&meta.id, UtcDateTime::now())
    .unwrap()
    .expect("every idle condition holds");
  let finished = started.await;

  assert!(finished.is_ok(), "the compaction task ends normally: {finished:?}");
  assert!(!claude_idle_compaction::IdleCompaction::shared().is_running(&meta.id));
  assert!(queue.reserve_idle_compaction(&meta.id), "the start reservation is released");
}

pub(crate) const POOL_MEMBER: &str = "claude-opus-ext-4";
pub(crate) const OTHER_POOL_MEMBER: &str = "claude-fable-ext-1";
pub(crate) const OPUS_POOL: &str = "claude-opus";
pub(crate) const MIXED_POOL: &str = "human-communication";
const FABLE_POOL: &str = "claude-fable-5-2";

/// The config.yaml of the login-pool sessions: two cc-claude options on the one login `acct-a`, and the pools
/// `claude-opus` (listing `opus_members`), `human-communication` (which shares the `POOL_MEMBER` option) and
/// `claude-fable-5-2`.
pub(crate) fn pool_config(account_dir: &Path, opus_members: &str) -> String {
  format!(
    "backends:\n  options:\n    - id: {POOL_MEMBER}\n      label: Opus ext 4\n      type: cc-claude\n      model: claude-opus-5-1\n      account: acct-a\n    - id: {OTHER_POOL_MEMBER}\n      label: Fable ext 1\n      type: cc-claude\n      model: claude-fable-5-1\n      account: acct-a\n  pools:\n    - {{id: {OPUS_POOL}, label: Opus, rule: rotate, members: {opus_members}}}\n    - {{id: {MIXED_POOL}, label: Human communication, rule: rotate, members: [{POOL_MEMBER}]}}\n    - {{id: {FABLE_POOL}, label: Fable, rule: rotate, members: [{OTHER_POOL_MEMBER}]}}\naccounts:\n  claude:\n    - label: acct-a\n      config_dir: '{}'\n",
    account_dir.display()
  )
}

/// The feature context over `home` for the login-pool sessions: cc-claude, and the model pool's `pool_member` slot.
pub(crate) fn pool_features(home: &Path, config_body: &str) -> Arc<FeatureContext> {
  test_fixtures::features_with(home, home, config_body, |hooks| {
    charliebot_backends::drivers::claude_code::register(hooks)?;
    charliebot_agents::model_pool::register(hooks)
  })
}

/// A login-pool session on `claude-opus` that last ran on `POOL_MEMBER`, with a transcript and a last request. Returns
/// the features, the session as it now stands on disk, and the request instant.
async fn login_pool_session(
  root: &Path,
  request_id: &str,
) -> (Arc<FeatureContext>, SessionMetadata, UtcDateTime) {
  let account_dir = root.join("account-a");
  test_fixtures::write_transcript(&account_dir, CC_SESSION_ID);
  let features =
    pool_features(&root.join("home"), &pool_config(&account_dir, &format!("[{POOL_MEMBER}]")));
  let created =
    test_fixtures::manager_session(&features, request_id, OPUS_POOL, Some("acct-a"), CC_SESSION_ID)
      .await;
  charliebot_agents::model_pool::set_current_member(&features, &created.id, POOL_MEMBER)
    .await
    .unwrap();
  let request = UtcDateTime::now();
  test_fixtures::append_reading_and_request(&features, &created.id, 120_000, &request.to_str())
    .await;
  let meta = features.store.get_session(&created.id).await.unwrap().unwrap();
  (features, meta, request)
}

fn pool_queue(
  features: &Arc<FeatureContext>,
  runs: Arc<Mutex<Vec<RecordedRun>>>,
) -> Arc<MasterQueue> {
  Arc::new(MasterQueue::with_compaction_runner(
    test_pool(),
    usage_of(features),
    recording_runner(runs),
  ))
}

/// The instant the idle timer fires: 54 minutes after the request, the idle delay.
pub(crate) fn idle_fire_instant(request: UtcDateTime) -> UtcDateTime {
  UtcDateTime::from(request.into_inner() + time::Duration::minutes(54))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_login_pool_session_passes_the_backend_check_and_compacts_after_54_minutes() {
  let root = tempfile::tempdir().unwrap();
  let (features, meta, request) = login_pool_session(
    root.path(),
    "a_login_pool_session_passes_the_backend_check_and_compacts_after_54_minutes",
  )
  .await;
  let runs = Arc::new(Mutex::new(Vec::new()));
  let queue = pool_queue(&features, Arc::clone(&runs));
  let item = test_fixtures::work_item(&queue, &features, meta.clone());
  arm_idle_after_round(&queue, &item, &meta.id, Some(POOL_MEMBER.to_string())).await;

  let started = claude_idle_compaction::IdleCompaction::shared()
    .fire_at(&meta.id, idle_fire_instant(request))
    .unwrap()
    .expect("a login-pool session still on its recorded member passes every idle condition");
  started.await.unwrap();

  let [run]: [RecordedRun; 1] = runs.lock().unwrap().clone().try_into().unwrap();
  assert_eq!(run.session_id, CC_SESSION_ID);
  assert_eq!(run.account_label, "acct-a");
  assert_eq!(run.trigger, "idle");
  assert!(!claude_idle_compaction::IdleCompaction::shared().is_running(&meta.id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backend_switch_that_lands_during_the_round_blocks_the_compaction_the_round_armed() {
  let root = tempfile::tempdir().unwrap();
  let (features, meta, request) = login_pool_session(
    root.path(),
    "a_backend_switch_that_lands_during_the_round_blocks_the_compaction_the_round_armed",
  )
  .await;
  let runs = Arc::new(Mutex::new(Vec::new()));
  let queue = pool_queue(&features, Arc::clone(&runs));
  // The round's item is built before the switch, so it carries the turn-start backend.
  let turn_start = test_fixtures::work_item(&queue, &features, meta.clone());
  // The switch leaves the recorded member in place, which the mixed pool also lists.
  features.store.switch_backend(&meta.id, MIXED_POOL).await.unwrap().expect("the session exists");
  let on_disk = features.store.get_session(&meta.id).await.unwrap().unwrap();
  assert_eq!(on_disk.backend, MIXED_POOL);
  assert_eq!(
    on_disk.extra(charliebot_agents::model_pool::POOL_MEMBER_FIELD),
    Some(&json!(POOL_MEMBER))
  );
  arm_idle_after_round(&queue, &turn_start, &meta.id, Some(POOL_MEMBER.to_string())).await;

  let started = claude_idle_compaction::IdleCompaction::shared()
    .fire_at(&meta.id, idle_fire_instant(request))
    .unwrap();

  assert!(started.is_none(), "a session that switched backend during the round is not compacted");
  assert!(runs.lock().unwrap().is_empty());
  assert!(!claude_idle_compaction::IdleCompaction::shared().is_running(&meta.id));
}

/// Arms a login-pool round, switches the session's backend to `target` after arming, and checks the idle fire is
/// intercepted. A pool target keeps the stale member for `POOL_MEMBER` only where the target lists it.
async fn a_switch_after_arming_is_intercepted(request_id: &str, target: &str) {
  let root = tempfile::tempdir().unwrap();
  let (features, meta, request) = login_pool_session(root.path(), request_id).await;
  let runs = Arc::new(Mutex::new(Vec::new()));
  let queue = pool_queue(&features, Arc::clone(&runs));
  let item = test_fixtures::work_item(&queue, &features, meta.clone());
  arm_idle_after_round(&queue, &item, &meta.id, Some(POOL_MEMBER.to_string())).await;
  features.store.switch_backend(&meta.id, target).await.unwrap().expect("the session exists");

  let started = claude_idle_compaction::IdleCompaction::shared()
    .fire_at(&meta.id, idle_fire_instant(request))
    .unwrap();

  assert!(started.is_none(), "a session switched to {target} after arming is not compacted");
  assert!(runs.lock().unwrap().is_empty());
  assert!(!claude_idle_compaction::IdleCompaction::shared().is_running(&meta.id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_switch_after_arming_to_a_disjoint_pool_blocks_the_compaction() {
  a_switch_after_arming_is_intercepted(
    "a_switch_after_arming_to_a_disjoint_pool_blocks_the_compaction",
    FABLE_POOL,
  )
  .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_switch_after_arming_to_an_overlapping_pool_blocks_the_compaction() {
  a_switch_after_arming_is_intercepted(
    "a_switch_after_arming_to_an_overlapping_pool_blocks_the_compaction",
    MIXED_POOL,
  )
  .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_pool_member_at_fire_time_is_an_error_and_runs_nothing() {
  let root = tempfile::tempdir().unwrap();
  let (features, meta, request) = login_pool_session(
    root.path(),
    "a_missing_pool_member_at_fire_time_is_an_error_and_runs_nothing",
  )
  .await;
  let runs = Arc::new(Mutex::new(Vec::new()));
  let queue = pool_queue(&features, Arc::clone(&runs));
  let item = test_fixtures::work_item(&queue, &features, meta.clone());
  arm_idle_after_round(&queue, &item, &meta.id, Some(POOL_MEMBER.to_string())).await;
  let cleared =
    Map::from_iter([(charliebot_agents::model_pool::POOL_MEMBER_FIELD.to_string(), Value::Null)]);
  features
    .store
    .update_slot_fields(&meta.id, charliebot_agents::model_pool::OWNER, cleared)
    .await
    .unwrap();

  let fired =
    claude_idle_compaction::IdleCompaction::shared().fire_at(&meta.id, idle_fire_instant(request));

  assert!(fired.is_err(), "a pool session with no recorded member refuses the idle check");
  assert!(runs.lock().unwrap().is_empty());
  assert!(!claude_idle_compaction::IdleCompaction::shared().is_running(&meta.id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recorded_member_the_config_drops_at_fire_time_is_an_error_and_runs_nothing() {
  let root = tempfile::tempdir().unwrap();
  let (features, meta, request) = login_pool_session(
    root.path(),
    "a_recorded_member_the_config_drops_at_fire_time_is_an_error_and_runs_nothing",
  )
  .await;
  let runs = Arc::new(Mutex::new(Vec::new()));
  let queue = pool_queue(&features, Arc::clone(&runs));
  let item = test_fixtures::work_item(&queue, &features, meta.clone());
  arm_idle_after_round(&queue, &item, &meta.id, Some(POOL_MEMBER.to_string())).await;
  // The config reloads at the next read, and the claude-opus pool no longer lists the recorded member.
  let account_dir = root.path().join("account-a");
  let edited = pool_config(&account_dir, &format!("[{OTHER_POOL_MEMBER}]"));
  std::fs::write(root.path().join("home/config.yaml"), edited).unwrap();
  let reloaded = features.config.get().unwrap();
  let opus = reloaded.backends.pool(OPUS_POOL).expect("the claude-opus pool is configured");
  assert!(
    opus.members.iter().all(|member| member.backend != POOL_MEMBER),
    "the reload dropped the member"
  );

  let fired =
    claude_idle_compaction::IdleCompaction::shared().fire_at(&meta.id, idle_fire_instant(request));

  assert!(fired.is_err(), "a recorded member the config no longer lists refuses the idle check");
  assert!(runs.lock().unwrap().is_empty());
  assert!(!claude_idle_compaction::IdleCompaction::shared().is_running(&meta.id));
}

/// Sets `CLAUDE_CONFIG_DIR` for one test: the trigger path reads the process login directory from it.
struct ClaudeConfigDirGuard {
  _lock: std::sync::MutexGuard<'static, ()>,
  previous: Option<std::ffi::OsString>,
}

static CLAUDE_CONFIG_DIR_LOCK: Mutex<()> = Mutex::new(());

impl ClaudeConfigDirGuard {
  fn set(dir: &Path) -> Self {
    let lock = CLAUDE_CONFIG_DIR_LOCK.lock().expect("the login directory lock is not poisoned");
    let previous = std::env::var_os(login_dirs::CLAUDE_CONFIG_DIR_ENV);
    // SAFETY: every test that sets this variable holds CLAUDE_CONFIG_DIR_LOCK.
    unsafe { std::env::set_var(login_dirs::CLAUDE_CONFIG_DIR_ENV, dir) };
    Self { _lock: lock, previous }
  }
}

impl Drop for ClaudeConfigDirGuard {
  fn drop(&mut self) {
    match &self.previous {
      Some(value) => {
        // SAFETY: the guard still holds CLAUDE_CONFIG_DIR_LOCK here.
        unsafe { std::env::set_var(login_dirs::CLAUDE_CONFIG_DIR_ENV, value) }
      }
      None => {
        // SAFETY: the guard still holds CLAUDE_CONFIG_DIR_LOCK here.
        unsafe { std::env::remove_var(login_dirs::CLAUDE_CONFIG_DIR_ENV) }
      }
    }
  }
}

/// The finish callback of a resumed turn, which records the finish extras the turn ended with.
fn finish_extras_recorder(extras: Arc<Mutex<Option<Map<String, Value>>>>) -> TaskFinishCallback {
  Arc::new(
    move |_: Option<String>,
          _: i32,
          finish_extras: Map<String, Value>,
          _: Value,
          _: Option<String>| {
      let extras = Arc::clone(&extras);
      Box::pin(async move {
        *extras.lock().unwrap() = Some(finish_extras);
        Ok(false)
      })
    },
  )
}

/// A reattached manager turn whose process survived the restart, wrote its whole stream and exited cleanly relays
/// nothing. Its finish still records the option it ran on, so the idle timer arms as it does after a fresh turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reattached_turn_that_exits_cleanly_records_its_option_and_arms_idle_compaction() {
  let root = tempfile::tempdir().unwrap();
  let account_dir = root.path().join("account-a");
  test_fixtures::write_transcript(&account_dir, CC_SESSION_ID);
  let home = root.path().join("home");
  // The turn's checkpoint reads the served repo's turn-end check list, which this home's checkout provides.
  test_fixtures::write_checkout(&home);
  let features = test_fixtures::claude_features(
    &home,
    &test_fixtures::claude_config(Some(account_dir.as_path())),
  );
  let meta = test_fixtures::manager_session(
    &features,
    "a_reattached_turn_that_exits_cleanly_records_its_option_and_arms_idle_compaction",
    "fable",
    Some("acct-a"),
    CC_SESSION_ID,
  )
  .await;
  test_fixtures::append_reading_and_request(
    &features,
    &meta.id,
    120_000,
    &UtcDateTime::now().to_str(),
  )
  .await;
  let run_id = "resume-run";
  let mut run = test_fixtures::run_record(&meta.id, run_id, RunKind::ManagerTurn);
  run.started_at = Some(UtcDateTime::now());
  let run_dir = features.store.run_dir(&meta.id, run_id);
  std::fs::create_dir_all(&run_dir).unwrap();
  std::fs::write(features.store.run_metadata_path(&meta.id, run_id), run_record_text(&run))
    .unwrap();
  let raw_log = root.path().join("raw.ndjson");
  let stream = [
    json!({"type": "system", "subtype": "init", "session_id": CC_SESSION_ID}),
    json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": "Resumed."}]}}),
    json!({"type": "result", "subtype": "success", "is_error": false, "num_turns": 1, "result": "Resumed."}),
  ];
  let body: String = stream.iter().map(|event| format!("{event}\n")).collect();
  std::fs::write(&raw_log, body).unwrap();
  let queue = Arc::new(MasterQueue::new(test_pool(), usage_of(&features)));
  let cfg = features.config.get().unwrap();
  let option = cfg.get_backend_option("fable").unwrap().clone();
  let extras = Arc::new(Mutex::new(None));
  let callbacks = queue.session_callbacks(
    Arc::clone(&features),
    completion_of(&features),
    Arc::new(|_| Ok((false, String::new()))),
  );

  let receiver = queue
    .enqueue_master_resume(MasterResumeRequest {
      cfg: Arc::clone(&cfg),
      session_meta: meta.clone(),
      record: MasterResumeRecord {
        pid: None,
        pid_start: None,
        started_at: UtcDateTime::now(),
        raw_log,
        native_session_id: Some(CC_SESSION_ID.to_string()),
        user_event_ids: Vec::new(),
      },
      callbacks,
      is_alive: Arc::new(|| false),
      task_run: TaskRunBinding {
        session_id: meta.id.clone(),
        run_id: run_id.to_string(),
        transport_dir: run_dir,
        fresh_native_context: false,
      },
      on_task_spawn: Arc::new(
        |_: u32, _: Option<String>| -> BoxFuture<'static, anyhow::Result<()>> {
          Box::pin(async { Ok(()) })
        },
      ),
      on_task_finish: finish_extras_recorder(Arc::clone(&extras)),
      extra_env: None,
      backend_option: option,
    })
    .await
    .unwrap();
  receiver.await.unwrap().unwrap();

  let finish_extras = extras.lock().unwrap().clone().expect("the resumed turn finished");
  assert_eq!(finish_extras.get(NATIVE_BACKEND).and_then(Value::as_str), Some("fable"));
  assert!(claude_idle_compaction::IdleCompaction::shared().has_timer(&meta.id));
}

async fn check_turn_switch(initial: &str, recorded: Option<&str>, target: &str) {
  use charliebot_agents::model_pool;
  use charliebot_store::run_records::{RunOutcome, RunOutcomeKind};

  use crate::spawner_backends::{current_turn_backend_model, session_current_member};

  let root = tempfile::tempdir().unwrap();
  let account = root.path().join("account");
  let features = pool_features(root.path(), &pool_config(&account, &format!("[{POOL_MEMBER}]")));
  let cfg = features.config.get().unwrap();
  let meta =
    test_fixtures::manager_session(&features, "switch", initial, Some("acct-a"), CC_SESSION_ID)
      .await;
  if let Some(member) = recorded {
    model_pool::set_current_member(&features, &meta.id, member).await.unwrap();
  }
  let store = &features.store;
  let mut run = test_fixtures::run_record(&meta.id, "live", RunKind::ManagerTurn);
  run.started_at = Some(UtcDateTime::now());
  run.backend = Some(POOL_MEMBER.to_string());
  run.model = Some("running-model".to_string());
  let guard = store.control_lock().await;
  let run = store.register_run_locked(&guard, &meta.id, run, None).await.unwrap();
  drop(guard);
  let mut switched = store.switch_backend(&meta.id, target).await.unwrap().unwrap();
  assert_eq!(
    current_turn_backend_model(&cfg, store, &switched).unwrap(),
    (POOL_MEMBER.to_string(), run.model.clone())
  );
  assert_eq!(session_current_member(&cfg, store, &switched).unwrap(), POOL_MEMBER);

  let guard = store.control_lock().await;
  store
    .record_finish_locked(&guard, &meta.id, &run.id, RunOutcome::new(RunOutcomeKind::Success))
    .await
    .unwrap();
  drop(guard);
  model_pool::start_turn(&features, &test_pool(), &cfg, &mut switched, UtcDateTime::now())
    .await
    .unwrap();
  let next = store.require_session(&meta.id).await.unwrap();
  if target == FABLE_POOL {
    assert_eq!(model_pool::recorded_member_id(&next), Some(OTHER_POOL_MEMBER));
  }
  assert_eq!(session_current_member(&cfg, store, &next).unwrap(), OTHER_POOL_MEMBER);
}

#[tokio::test]
async fn pool_switch_keeps_the_running_member_until_the_next_turn() {
  check_turn_switch(OPUS_POOL, Some(POOL_MEMBER), FABLE_POOL).await;
}

#[tokio::test]
async fn option_to_pool_switch_without_a_recorded_member() {
  check_turn_switch(POOL_MEMBER, None, FABLE_POOL).await;
}

#[tokio::test]
async fn option_to_pool_switch_ignores_an_earlier_pools_member() {
  check_turn_switch(POOL_MEMBER, Some(OTHER_POOL_MEMBER), FABLE_POOL).await;
}

#[tokio::test]
async fn pool_switch_before_the_process_launch_keeps_the_turns_member() {
  use charliebot_agents::model_pool;

  use crate::spawner_backends::session_current_member;

  let root = tempfile::tempdir().unwrap();
  let account = root.path().join("account");
  let features = pool_features(root.path(), &pool_config(&account, &format!("[{POOL_MEMBER}]")));
  let cfg = features.config.get().unwrap();
  let meta =
    test_fixtures::manager_session(&features, "switch", OPUS_POOL, Some("acct-a"), CC_SESSION_ID)
      .await;
  model_pool::set_current_member(&features, &meta.id, POOL_MEMBER).await.unwrap();
  let store = &features.store;
  let mut run = test_fixtures::run_record(&meta.id, "queued", RunKind::ManagerTurn);
  run.backend = Some(POOL_MEMBER.to_string());
  run.model = Some("running-model".to_string());
  let guard = store.control_lock().await;
  store.register_run_locked(&guard, &meta.id, run, None).await.unwrap();
  drop(guard);
  let switched = store.switch_backend(&meta.id, FABLE_POOL).await.unwrap().unwrap();
  store.record_launch(&meta.id, "queued", 424242, "12345").await.unwrap();

  assert_eq!(session_current_member(&cfg, store, &switched).unwrap(), POOL_MEMBER);
}

#[tokio::test]
async fn pool_to_option_switch_keeps_the_running_member() {
  check_turn_switch(OPUS_POOL, Some(POOL_MEMBER), OTHER_POOL_MEMBER).await;
}

#[tokio::test]
async fn option_to_pool_switch_ignores_a_member_outside_the_new_pool() {
  check_turn_switch(POOL_MEMBER, Some(POOL_MEMBER), FABLE_POOL).await;
}

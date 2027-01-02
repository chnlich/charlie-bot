//! Fixtures for the manager turn and idle compaction tests: a cc-claude session in a real store.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use charliebot_agents::gh_wrapper::stub_environment;
use charliebot_backends::drivers::claude_code::login_dirs;
use charliebot_services::test_home::{self, features_at};
use charliebot_services::{FeatureContext, HookError, Late, RuntimeHooks};
use charliebot_store::metadata::{SessionMetadata, TaskProfile, TaskSpec};
use charliebot_store::run_records::{RunKind, RunRecord};
use charliebot_store::{CreateTask, TaskCaller};
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};
use tokio::sync::watch;

use crate::completion::TaskCompletion;
use crate::master_queue::MasterQueue;
use crate::master_state::{TaskRunBinding, WorkItem};
use crate::task_runtime::TaskRuntime;
use crate::test_support::task_runtime_over;

/// Writes the empty turn-end hook list at `checkout/hooks/turn_end.json`: every turn's checkpoint reads that list, so
/// a fixture that runs a turn over `checkout` needs it.
pub fn write_checkout(checkout: &Path) {
  std::fs::create_dir_all(checkout.join("hooks")).expect("the hooks directory is created");
  std::fs::write(checkout.join("hooks/turn_end.json"), "[]")
    .expect("the empty hook list is written");
}

/// The config.yaml of one cc-claude option `fable` on model `claude-fable-5-1`. With `account_dir`, the option draws
/// on the one login `acct-a`, which keeps its transcripts in `account_dir`; without it, the option runs on the
/// process login directory.
pub fn claude_config(account_dir: Option<&Path>) -> String {
  match account_dir {
    Some(dir) => format!(
      "backends:\n  options:\n    - id: fable\n      label: Fable\n      type: cc-claude\n      model: claude-fable-5-1\n      account: acct-a\naccounts:\n  claude:\n    - label: acct-a\n      config_dir: '{}'\n",
      dir.display()
    ),
    None => "backends:\n  options:\n    - id: fable\n      label: Fable\n      type: cc-claude\n      model: claude-fable-5-1\n".to_string(),
  }
}

/// The feature context over `home`, whose config.yaml is `config_body` and whose checkout is `checkout`, with the
/// packages that `register` adds to the hooks. The agent base environment is the stub gh environment.
pub fn features_with(
  home: &Path,
  checkout: &Path,
  config_body: &str,
  register: impl FnOnce(&mut RuntimeHooks) -> Result<(), HookError>,
) -> Arc<FeatureContext> {
  std::fs::create_dir_all(home).unwrap();
  std::fs::write(home.join("config.yaml"), test_home::config_with_workspace(home, config_body))
    .unwrap();
  let mut hooks = RuntimeHooks::new();
  crate::test_support::empty_memory::register(&mut hooks)
    .expect("the memory entries reader registers");
  crate::test_support::plan_registry::register(&mut hooks)
    .expect("the the plan registry reader registers");
  register(&mut hooks).expect("the fixture packages register");
  features_at(home, checkout, stub_environment(home, "/usr/bin"), Arc::new(hooks))
}

/// The task objects over `home` with the cc-claude backend registered and its lifecycle bound to the task pool, as the
/// server's wiring binds it.
pub fn claude_tasks(home: &Path, config_body: &str) -> Arc<TaskRuntime> {
  let claude = Late::default();
  let features = features_with(home, home, config_body, |hooks| {
    claude.set(charliebot_backends::drivers::claude_code::register(hooks)?);
    Ok(())
  });
  let tasks = task_runtime_over(features);
  claude.get().bind_pool(Arc::clone(&tasks.pool)).expect("the Claude pool binds once");
  tasks
}

/// The feature context over `home` (whose checkout is `home`), with the cc-claude backend registered.
pub fn claude_features(home: &Path, config_body: &str) -> Arc<FeatureContext> {
  features_with(home, home, config_body, |hooks| {
    charliebot_backends::drivers::claude_code::register(hooks).map(|_| ())
  })
}

/// A manager session on `backend` in the store, holding `account` and the Claude session `cc_session_id`.
/// The session id derives from `request_id`, so each test passes its own name: the idle state is process-wide.
pub async fn manager_session(
  features: &FeatureContext,
  request_id: &str,
  backend: &str,
  account: Option<&str>,
  cc_session_id: &str,
) -> SessionMetadata {
  create_manager(features, request_id, IDLE_SESSION_NAME, None, backend, account, cc_session_id)
    .await
}

/// A manager session under the task `parent_id` on the `fable` option, holding the Claude session `cc_session_id`. Its
/// parent receives its child reports and its notices, as a session that a manager forked or created does.
pub async fn child_manager_session(
  features: &FeatureContext,
  parent_id: &str,
  request_id: &str,
  cc_session_id: &str,
) -> SessionMetadata {
  create_manager(
    features,
    request_id,
    IDLE_SESSION_NAME,
    Some(parent_id),
    "fable",
    None,
    cc_session_id,
  )
  .await
}

/// A manager session named `name` under the task `parent_id` on the `fable` option, holding the Claude session
/// `cc_session_id`. The name is one of the signals that a turn's on-demand context matches.
pub async fn named_child_manager_session(
  features: &FeatureContext,
  parent_id: &str,
  request_id: &str,
  name: &str,
  cc_session_id: &str,
) -> SessionMetadata {
  create_manager(features, request_id, name, Some(parent_id), "fable", None, cc_session_id).await
}

/// A worker session named `name` that the session `parent_id` dispatched, on the repository `repo_path`. Its name and
/// repository are signals that a turn's on-demand context matches.
pub async fn dispatched_worker_session(
  features: &FeatureContext,
  parent_id: &str,
  request_id: &str,
  name: &str,
  repo_path: &str,
) -> SessionMetadata {
  let spec = TaskSpec {
    goal: "Synthetic worker goal.".to_string(),
    repo_path: Some(repo_path.to_string()),
    ..TaskSpec::default()
  };
  let created = features
    .store
    .create_task(
      CreateTask {
        request_id: request_id.to_string(),
        task_parent_id: Some(parent_id.to_string()),
        profile: TaskProfile::Worker,
        task: Some(spec),
        name: Some(name.to_string()),
        backend: Some("fable".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::System,
      Map::new(),
    )
    .await
    .unwrap();
  features.store.get_session(&created.id).await.unwrap().unwrap()
}

/// The name of the manager sessions that the fixtures create when a test does not name them.
const IDLE_SESSION_NAME: &str = "Synthetic idle session";

async fn create_manager(
  features: &FeatureContext,
  request_id: &str,
  name: &str,
  task_parent_id: Option<&str>,
  backend: &str,
  account: Option<&str>,
  cc_session_id: &str,
) -> SessionMetadata {
  let created = features
    .store
    .create_task(
      CreateTask {
        request_id: request_id.to_string(),
        task_parent_id: task_parent_id.map(str::to_string),
        profile: TaskProfile::Manager,
        task: None,
        name: Some(name.to_string()),
        backend: Some(backend.to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::System,
      Map::new(),
    )
    .await
    .unwrap();
  if let Some(label) = account {
    features.store.persist_account_label(&created.id, label).await.unwrap();
  }
  features.store.persist_cc_session_id(&created.id, cc_session_id, None).await.unwrap();
  features.store.get_session(&created.id).await.unwrap().unwrap()
}

/// Chat events that give the session a context reading of `context_tokens` and a last request at `request`.
pub async fn append_reading_and_request(
  features: &FeatureContext,
  session_id: &str,
  context_tokens: i64,
  request: &str,
) {
  let events = [
    json!({"type": "system", "subtype": "context_reading", "context_reading": {"context_tokens": context_tokens}}),
    json!({"type": "result", "timestamp": request}),
  ];
  for event in events {
    features.store.append_chat_event(session_id, event).await.unwrap();
  }
}

/// A login directory with credentials, so the pool can select it.
pub fn write_login(config_dir: &Path) {
  std::fs::create_dir_all(config_dir).unwrap();
  std::fs::write(
    config_dir.join(login_dirs::CREDENTIALS_FILE),
    r#"{"claudeAiOauth":{"accessToken":"synthetic"}}"#,
  )
  .unwrap();
}

/// The transcript of `cc_session_id` in the login directory `config_dir`, where the session's resume looks for it.
pub fn write_transcript(config_dir: &Path, cc_session_id: &str) {
  let path = config_dir.join("projects/synthetic-project").join(format!("{cc_session_id}.jsonl"));
  std::fs::create_dir_all(path.parent().unwrap()).unwrap();
  std::fs::write(path, "{\"type\":\"user\"}\n").unwrap();
}

/// A run record of `kind` on `session_id`: the shape the delivery and idle tests register.
pub fn run_record(session_id: &str, run_id: &str, kind: RunKind) -> RunRecord {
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

/// A queued work item of `session_meta`: the turn a session holds while it waits for its consumer.
pub fn work_item(
  queue: &Arc<MasterQueue>,
  features: &Arc<FeatureContext>,
  session_meta: SessionMetadata,
) -> WorkItem {
  let session_id = session_meta.id.clone();
  let callbacks = queue.session_callbacks(
    Arc::clone(features),
    TaskCompletion::with_dispatcher(Arc::clone(features)).0,
    Arc::new(|_| Ok((false, String::new()))),
  );
  let (_cancel_sender, cancel) = watch::channel(false);
  WorkItem {
    cfg: features.config.get().unwrap(),
    session_meta: Arc::new(Mutex::new(session_meta)),
    user_content: "synthetic turn".to_string(),
    callbacks,
    backend_option: None,
    extra_claude_flags: None,
    task_run: TaskRunBinding {
      session_id,
      run_id: "synthetic-run".to_string(),
      transport_dir: PathBuf::from("synthetic-transport"),
      fresh_native_context: false,
    },
    user_event_ids: Vec::new(),
    uploaded_files: None,
    resume_record: None,
    resume_is_alive: None,
    task_instructions: Some("instructions".to_string()),
    on_task_spawn: Arc::new(
      |_: u32, _: Option<String>| -> BoxFuture<'static, anyhow::Result<()>> {
        Box::pin(async { Ok(()) })
      },
    ),
    on_task_finish: Arc::new(
      |_: Option<String>,
       _: i32,
       _: Map<String, Value>,
       _: Value,
       _: Option<String>|
       -> BoxFuture<'static, anyhow::Result<bool>> { Box::pin(async { Ok(false) }) },
    ),
    extra_env: None,
    cancel,
    completion: None,
  }
}

/// The event as its log line stores it. An append's return carries the read-time `event_index` stamp a
/// replay or stored-history read does not, so a test that compares the two reads the stored form.
pub fn stored_form(event: &charliebot_store::ChatEvent) -> charliebot_store::ChatEvent {
  let mut event = event.clone();
  event.remove(charliebot_core::event_types::EVENT_INDEX);
  event
}

/// Runs git in `dir` with a fixed identity and no host configuration, and returns the trimmed stdout.
pub(crate) fn git(dir: &Path, args: &[&str]) -> String {
  let output = Command::new("git")
    .arg("-C")
    .arg(dir)
    .args(["-c", "user.name=Synthetic", "-c", "user.email=synthetic@example.test"])
    .args(args)
    .env("GIT_CONFIG_GLOBAL", "/dev/null")
    .env("GIT_CONFIG_NOSYSTEM", "1")
    .output()
    .expect("git runs");
  assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
  String::from_utf8(output.stdout).expect("git prints UTF-8").trim().to_string()
}

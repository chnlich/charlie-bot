//! The server's startup path over a home with thread sessions to convert. Each test assembles the real package
//! registry, store and feature context as `run_server` does, then starts the lifespan, so the thread-listener
//! conversion meets the pre-recovery order the server gives it.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use charliebot_agents::agent_environment;
use charliebot_agents::gh_wrapper;
use charliebot_agents::ssh_guard;
use charliebot_chat_threads::listener::convert::{self, BACKUP_FILE, ConversionBackup};
use charliebot_core::repo_root::RepoRoot;
use charliebot_registry::lifespan::{Lifespan, StartupOutcome};
use charliebot_registry::startup_timing::StartupClock;
use charliebot_registry::templating::Templating;
use charliebot_registry::{FeatureContext, StartupState, StartupStop};
use charliebot_store::listener_files::{self, ListenerFile};
use charliebot_store::metadata::{TaskProfile, UtcDateTime};
use charliebot_store::trigger_files::{self, PendingTrigger, TriggerStatus};
use charliebot_store::{CreateTask, TaskCaller};
use serde_json::{Map, Value, json};

/// A synthetic config with the agent cgroup limits and the disk floor at zero, and the local-work guard off.
const CONFIG: &str = "server:
  session_memory_max_mb: 0
  session_swap_max_mb: 0
  session_tasks_max: 0
  min_free_disk_gib: 0
  enable_local_work_guard: false
backends:
  options:
    - id: claude-synthetic
      label: Synthetic
      type: cc-claude
      model: claude-fable-5-1
  calls:
    new_session: claude-synthetic
";

/// A directory under `home` holding an executable `charliebot` stub, which the agent base environment requires. The
/// lifespan starts no agent, so the stub never runs.
fn agent_cli_stub_dir(home: &Path) -> PathBuf {
  let dir = home.join("bin");
  fs::create_dir_all(&dir).expect("the stub directory is created");
  let stub = dir.join("charliebot");
  fs::write(&stub, "#!/bin/sh\nexit 1\n").expect("the stub is written");
  fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).expect("the stub is executable");
  dir
}

/// The checkout this test builds from, the root `REPO_ROOT_ENV` names in production. The startup reads its wrapper
/// scripts and templates from there.
fn checkout_root() -> PathBuf {
  Path::new(env!("CARGO_MANIFEST_DIR"))
    .ancestors()
    .nth(4)
    .expect("the server crate sits under the checkout")
    .to_path_buf()
}

/// The feature context over the synthetic home `home`, assembled as `run_server` assembles it.
fn features_over(home: &Path) -> Arc<FeatureContext> {
  let registry = Arc::new(crate::packages::registry().expect("the listed packages register"));
  let cfg = registry.load_config(home).expect("the synthetic config loads");
  let checkout = checkout_root();
  let repo_root = RepoRoot::new(Some(checkout.as_os_str().to_owned())).expect("the repo root is named");
  let agent_base = agent_environment::agent_base_environment(
    &agent_cli_stub_dir(home),
    &gh_wrapper::dir_under(&checkout),
    &ssh_guard::dir_under(&checkout),
  )
  .expect("the agent base environment resolves");
  let startup = StartupState::with_stop(StartupStop::default());
  startup.insert(Templating::new(repo_root.path(), registry.page_packages())).expect("the templating inserts");
  startup.insert(repo_root).expect("the repo root inserts");
  startup.insert(agent_base).expect("the agent base environment inserts");
  Arc::new(FeatureContext {
    config: crate::state::config_cache(home, Arc::clone(&registry)),
    credentials: crate::state::credentials_cache(home),
    store: Arc::new(crate::store_setup::create(cfg, Arc::clone(&registry)).expect("the store opens")),
    registry,
    startup: Arc::new(startup),
  })
}

/// Two Slack thread sessions as the older release left them: each holds its origin and watermark, and no listener file.
/// Both threads sit in one channel, so their places differ by thread.
async fn seed_thread_sessions(features: &FeatureContext) {
  for (session_id, thread_ts, watermark) in [("thread-a", "100.1", "100.5"), ("thread-b", "200.1", "200.5")] {
    let origin = json!({"team_id": "T1", "channel_id": "C1", "thread_ts": thread_ts});
    let slots =
      Map::from_iter([("slack_origin".to_string(), origin), ("slack_watermark_ts".to_string(), json!(watermark))]);
    let request = CreateTask {
      request_id: format!("root-{session_id}"),
      task_parent_id: None,
      profile: TaskProfile::Manager,
      task: None,
      name: Some(format!("session {session_id}")),
      backend: None,
      group: None,
      session_id: Some(session_id.to_string()),
    };
    features.store.create_task(request, TaskCaller::System, slots).await.expect("the thread session is created");
  }
}

/// A pending Slack follow trigger on `session_id`, in the label the older release gave it. Its deadline is far off, so
/// the test never fires it.
fn seed_follow_trigger(features: &FeatureContext, session_id: &str, floor: &str) {
  let trigger = PendingTrigger {
    id: format!("follow-{session_id}"),
    session_id: session_id.to_string(),
    fire_at: UtcDateTime::parse("2099-01-01T00:00:00Z").expect("the deadline parses"),
    message: format!("slack-thread-follow floor={floor}"),
    created_at: UtcDateTime::now(),
    status: TriggerStatus::Pending,
    fired_at: None,
    watch_targets: Vec::new(),
    fire_reason: None,
    renewed_at: Vec::new(),
  };
  trigger_files::write_trigger(&features.store.session_dir(session_id), &trigger).expect("the trigger file writes");
}

/// The status of the follow trigger `seed_follow_trigger` armed on `session_id`.
fn follow_status(features: &FeatureContext, session_id: &str) -> TriggerStatus {
  let path = features.store.session_dir(session_id).join("triggers").join(format!("follow-{session_id}.json"));
  let text = fs::read_to_string(&path).expect("the trigger file reads");
  serde_json::from_str::<PendingTrigger>(&text).expect("the trigger file parses").status
}

/// The Slack watermark value the session's record holds.
async fn slack_watermark(features: &FeatureContext, session_id: &str) -> Value {
  let meta = features.store.load_meta(session_id).await.expect("the record loads").expect("the record exists");
  meta.extra("slack_watermark_ts").cloned().unwrap_or(Value::Null)
}

fn read_backup(home: &Path) -> ConversionBackup {
  let text = fs::read_to_string(home.join(BACKUP_FILE)).expect("the conversion backup is written");
  serde_json::from_str(&text).expect("the conversion backup parses")
}

/// The number of listener files in the Slack directory.
fn slack_listener_files(home: &Path) -> usize {
  fs::read_dir(home.join("listeners").join("slack")).expect("the Slack listener directory exists").count()
}

/// Start the server's lifespan over `features` and return it ready. A startup that stops or fails fails the test.
async fn start_ready(features: Arc<FeatureContext>) -> Lifespan {
  match Lifespan::start(features, &mut StartupClock::new(Instant::now())).await.expect("the lifespan starts") {
    StartupOutcome::Ready(lifespan) => lifespan,
    StartupOutcome::Stopped(_) => panic!("startup stopped without a stop signal"),
  }
}

#[tokio::test]
async fn startup_converts_thread_sessions_before_their_triggers_recover() {
  let home = tempfile::tempdir().expect("a scratch home");
  let path = home.path();
  fs::write(path.join("config.yaml"), CONFIG).expect("the synthetic config is written");
  let features = features_over(path);
  seed_thread_sessions(&features).await;
  seed_follow_trigger(&features, "thread-a", "100.5");
  let counted = convert::count_in_home(path, &convert::platform_list(&features.registry)).expect("the count reads");
  assert_eq!(counted, 2);

  let mut lifespan = start_ready(Arc::clone(&features)).await;

  let first = listener_files::read_listener(path, "slack", "T1-C1-100.1").expect("reads").expect("a listener file");
  assert_eq!(first.session_id, "thread-a");
  assert_eq!(first.read_points, BTreeMap::from([("100.1".to_string(), "100.5".to_string())]));
  let second = listener_files::read_listener(path, "slack", "T1-C1-200.1").expect("reads").expect("a listener file");
  assert_eq!(second.session_id, "thread-b");
  assert_eq!(slack_listener_files(path), counted);

  let backup = read_backup(path);
  assert_eq!(backup.sessions.len(), counted);
  let entry = &backup.sessions["thread-a"];
  assert_eq!(entry.watermarks.get("slack_watermark_ts"), Some(&json!("100.5")));
  assert_eq!(entry.cancelled_triggers, vec!["slack-thread-follow floor=100.5".to_string()]);
  assert_eq!(follow_status(&features, "thread-a"), TriggerStatus::Cancelled);
  assert_eq!(slack_watermark(&features, "thread-a").await, Value::Null);
  assert_eq!(slack_watermark(&features, "thread-b").await, Value::Null);
  assert!(lifespan.shutdown().await.error.is_none(), "the lifespan stops cleanly");
}

#[tokio::test]
async fn a_retried_startup_converts_the_home_a_failed_start_left() {
  let home = tempfile::tempdir().expect("a scratch home");
  let path = home.path();
  fs::write(path.join("config.yaml"), CONFIG).expect("the synthetic config is written");
  let features = features_over(path);
  seed_thread_sessions(&features).await;
  seed_follow_trigger(&features, "thread-a", "100.5");
  // The failed start wrote one listener file per place from the watermark it saw, and nothing else of the conversion.
  // An older release then advanced thread-a's watermark from 100.2 to 100.5, so thread-a's file is one step behind.
  let guard = features.store.control_lock().await;
  for (key, session_id, thread_ts, read_point) in
    [("T1-C1-100.1", "thread-a", "100.1", "100.2"), ("T1-C1-200.1", "thread-b", "200.1", "200.5")]
  {
    let file = ListenerFile {
      session_id: session_id.to_string(),
      label: format!("session {session_id}"),
      read_points: BTreeMap::from([(thread_ts.to_string(), read_point.to_string())]),
    };
    listener_files::write_listener(path, "slack", key, &file, &guard).expect("the listener file writes");
  }
  drop(guard);
  let counted = convert::count_in_home(path, &convert::platform_list(&features.registry)).expect("the count reads");
  assert_eq!(counted, 2);
  assert_eq!(slack_watermark(&features, "thread-a").await, json!("100.5"));
  assert_eq!(follow_status(&features, "thread-a"), TriggerStatus::Pending);

  let mut lifespan = start_ready(Arc::clone(&features)).await;

  // The retry rewrites each file from its session's watermark as it stands, so thread-a's file reads 100.5 too.
  let first = listener_files::read_listener(path, "slack", "T1-C1-100.1").expect("reads").expect("a listener file");
  assert_eq!(first.session_id, "thread-a");
  assert_eq!(first.read_points, BTreeMap::from([("100.1".to_string(), "100.5".to_string())]));
  let second = listener_files::read_listener(path, "slack", "T1-C1-200.1").expect("reads").expect("a listener file");
  assert_eq!(second.read_points, BTreeMap::from([("200.1".to_string(), "200.5".to_string())]));
  assert_eq!(slack_listener_files(path), counted);
  let backup = read_backup(path);
  assert_eq!(backup.sessions.len(), counted);
  let entry = &backup.sessions["thread-a"];
  assert_eq!(entry.watermarks.get("slack_watermark_ts"), Some(&json!("100.5")));
  assert_eq!(entry.cancelled_triggers, vec!["slack-thread-follow floor=100.5".to_string()]);
  assert_eq!(follow_status(&features, "thread-a"), TriggerStatus::Cancelled);
  assert_eq!(slack_watermark(&features, "thread-a").await, Value::Null);
  assert_eq!(slack_watermark(&features, "thread-b").await, Value::Null);
  assert!(lifespan.shutdown().await.error.is_none(), "the lifespan stops cleanly");
}

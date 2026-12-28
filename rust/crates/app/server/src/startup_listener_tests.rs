//! The server's startup path over a home that already holds listener files and session records left by the older
//! release, including the null keys those records still carry on disk. Each test assembles the real package
//! registry, store and feature context as `run_server` does, then starts the lifespan, so the startup meets the
//! pre-recovery order the server gives it.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use charliebot_agents::agent_environment;
use charliebot_agents::gh_wrapper;
use charliebot_agents::ssh_guard;
use charliebot_core::metadata_slot::METADATA_FILE_NAME;
use charliebot_core::repo_root::RepoRoot;
use charliebot_services::lifespan::{Lifespan, StartupOutcome};
use charliebot_services::startup_timing::StartupClock;
use charliebot_services::templating::Templating;
use charliebot_services::{FeatureContext, RuntimeServices, StartupStop};
use charliebot_store::listener_files::{self, ListenerFile};
use charliebot_store::metadata::TaskProfile;
use charliebot_store::{CreateTask, TaskCaller};
use charliebot_wiring::Wired;
use serde_json::{Map, Value, json};

/// A synthetic config with the agent cgroup limits and the disk floor at zero, and the local-work guard off.
pub(crate) const CONFIG: &str = "server:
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

/// The thread places the listener files name: the Slack channel `C1` in team `T1`, one place per thread.
const PLACES: [(&str, &str, &str, &str); 2] =
  [("thread-a", "T1-C1-100.1", "100.1", "100.5"), ("thread-b", "T1-C1-200.1", "200.1", "200.5")];

/// A directory under `home` holding an executable `charliebot` stub, which the agent base environment requires. The
/// lifespan starts no agent, so the stub never runs.
fn agent_cli_stub_dir(home: &Path) -> PathBuf {
  let dir = home.join("bin");
  fs::create_dir_all(&dir).expect("the stub directory is created");
  let stub = dir.join("charliebot");
  charliebot_shell_harness::write_executable(&stub, "#!/bin/sh\nexit 1\n");
  dir
}

/// The checkout this test builds from, the root `REPO_ROOT_ENV` names in production. The startup reads its wrapper
/// scripts and templates from there.
pub(crate) fn checkout_root() -> PathBuf {
  Path::new(env!("CARGO_MANIFEST_DIR"))
    .ancestors()
    .nth(4)
    .expect("the server crate sits under the checkout")
    .to_path_buf()
}

/// The feature context over the synthetic home `home`, assembled as `run_server` assembles it.
pub(crate) fn features_over(home: &Path) -> Arc<FeatureContext> {
  wired_over(home).0
}

/// [`features_over`] with the task runtime that the wiring builds over it.
pub(crate) fn wired_over(home: &Path) -> (Arc<FeatureContext>, Wired) {
  let wired = charliebot_wiring::register_all().expect("the listed packages register");
  let registry = Arc::clone(&wired.hooks);
  let cfg = registry.load_config(home).expect("the synthetic config loads");
  let checkout = checkout_root();
  let repo_root =
    RepoRoot::new(Some(checkout.as_os_str().to_owned())).expect("the repo root is named");
  let agent_base = agent_environment::agent_base_environment(
    &agent_cli_stub_dir(home),
    &gh_wrapper::dir_under(&checkout),
    &ssh_guard::dir_under(&checkout),
  )
  .expect("the agent base environment resolves");
  let templating =
    Arc::new(Templating::new(repo_root.path(), repo_root.path(), registry.page_packages(), None));
  let services = RuntimeServices::new(
    Arc::new(repo_root),
    templating,
    Arc::new(agent_base),
    StartupStop::default(),
  );
  let features = Arc::new(FeatureContext::new(
    crate::state::config_cache(home, Arc::clone(&registry)),
    crate::state::credentials_cache(home),
    Arc::new(crate::store_setup::create(cfg, Arc::clone(&registry)).expect("the store opens")),
    registry,
    services,
  ));
  charliebot_wiring::build_objects(Arc::clone(&features), &wired.late)
    .expect("the task objects build");
  (features, wired)
}

/// One Slack thread session per place, each holding its origin.
async fn seed_thread_sessions(features: &FeatureContext) {
  for (session_id, _, thread_ts, _) in PLACES {
    let origin = json!({"team_id": "T1", "channel_id": "C1", "thread_ts": thread_ts});
    let slots = Map::from_iter([("slack_origin".to_string(), origin)]);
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
    features
      .store
      .create_task(request, TaskCaller::System, slots)
      .await
      .expect("the thread session is created");
  }
}

/// Stand-ins for the null keys the older release wrote into each session record, one per thread platform: a timestamp
/// key for Slack and an id key for each of Discord and Feishu. No registered slot names them now, so the store carries
/// them as unregistered keys it reads past, the same path the older release's keys take.
const LEGACY_NULL_KEYS: [&str; 3] = ["retired_slack_ts", "retired_discord_id", "retired_feishu_id"];

/// Add the legacy null keys to a session's record.
fn add_legacy_null_keys(features: &FeatureContext, session_id: &str) {
  let path = features.store.session_dir(session_id).join(METADATA_FILE_NAME);
  let text = fs::read_to_string(&path).expect("the record reads");
  let mut record: Map<String, Value> = serde_json::from_str(&text).expect("the record parses");
  for field in LEGACY_NULL_KEYS {
    record.insert(field.to_string(), Value::Null);
  }
  fs::write(&path, serde_json::to_string_pretty(&record).expect("the record serializes"))
    .expect("the record writes");
}

/// Write the listener file of each place, as the older release left it: the place's session and its
/// thread's read point.
async fn seed_listener_files(features: &FeatureContext) {
  let home = features.config.get().expect("the config reads").charliebot_home.clone();
  let guard = features.store.control_lock().await;
  for (session_id, key, thread_ts, read_point) in PLACES {
    let file = ListenerFile {
      session_id: session_id.to_string(),
      label: format!("session {session_id}"),
      read_points: BTreeMap::from([(thread_ts.to_string(), read_point.to_string())]),
    };
    listener_files::write_listener(&home, "slack", key, &file, &guard)
      .expect("the listener file writes");
  }
}

/// Start the server's lifespan over `features` and return it ready. A startup that stops or fails fails the test.
pub(crate) async fn start_ready(features: Arc<FeatureContext>) -> Lifespan {
  match Lifespan::start(features, &mut StartupClock::new(Instant::now()))
    .await
    .expect("the lifespan starts")
  {
    StartupOutcome::Ready(lifespan) => lifespan,
    StartupOutcome::Stopped(_) => panic!("startup stopped without a stop signal"),
  }
}

#[tokio::test]
async fn startup_starts_cleanly_over_listener_files_and_legacy_null_keys() {
  let _page_state = crate::composition::PAGE_STATE.read().await;
  let home = tempfile::tempdir().expect("a scratch home");
  let path = home.path();
  fs::write(path.join("config.yaml"), CONFIG).expect("the synthetic config is written");
  let seeding = features_over(path);
  seed_thread_sessions(&seeding).await;
  for (session_id, _, _, _) in PLACES {
    add_legacy_null_keys(&seeding, session_id);
  }
  seed_listener_files(&seeding).await;
  drop(seeding);

  // A fresh store reads the records as the server starts over them.
  let features = features_over(path);
  let mut lifespan = start_ready(Arc::clone(&features)).await;

  for (session_id, key, thread_ts, read_point) in PLACES {
    let file = listener_files::read_listener(path, "slack", key)
      .expect("the listener file reads")
      .expect("a file");
    assert_eq!(file.session_id, session_id);
    assert_eq!(file.read_points, BTreeMap::from([(thread_ts.to_string(), read_point.to_string())]));
    let meta = features
      .store
      .load_meta(session_id)
      .await
      .expect("the record loads")
      .expect("the record exists");
    assert_eq!(
      meta.extra("slack_origin").and_then(|origin| origin.get("thread_ts")),
      Some(&json!(thread_ts))
    );
  }
  assert_eq!(
    fs::read_dir(path.join("listeners").join("slack")).expect("the Slack directory reads").count(),
    2
  );
  assert!(
    !path.join("listeners").join("conversion-backup.json").exists(),
    "startup writes no conversion backup"
  );
  let budget = charliebot_services::lifespan::STOP_BUDGET;
  assert!(
    lifespan.shutdown(tokio::time::Instant::now() + budget).await.error.is_none(),
    "the lifespan stops cleanly"
  );
}

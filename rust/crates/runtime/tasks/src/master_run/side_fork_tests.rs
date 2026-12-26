//! The side question's fork against the manager turn it forks.

use charliebot_agents::foreground::SESSION_CGROUP_ENV;
use charliebot_agents::launch_loop::ChildEnvPolicy;
use charliebot_backends::drivers::claude_code::claude_lifecycle::ClaudeCodeLifecycle;
use charliebot_core::home::CHARLIEBOT_HOME_ENV;
use charliebot_core::run_token::RUN_TOKEN_ENV;
use charliebot_services::backend::{BackendLifecycle, SideForkRequest};

use super::*;
use crate::master_state::MasterResumeRecord;
use crate::test_fixtures;

const CC_SESSION_ID: &str = "11111111-2222-3333-4444-555555555555";

/// A side question's fork sends the turn's cached prefix only if its launch matches the turn's. The differences
/// named here are the whole of them: the fork and persistence flags, the live-input stream flags, the debug file,
/// the hooks, and the run's own credentials and cgroup in the environment.
#[tokio::test]
async fn the_side_fork_launches_as_the_manager_turn_does_except_for_the_named_differences() {
  let root = tempfile::tempdir().unwrap();
  let account_dir = root.path().join("account-a");
  test_fixtures::write_login(&account_dir);
  test_fixtures::write_transcript(&account_dir, CC_SESSION_ID);
  let tasks = test_fixtures::claude_tasks(
    &root.path().join("home"),
    &test_fixtures::claude_config(Some(account_dir.as_path())),
  );
  let features = &tasks.features;
  let queue = Arc::clone(&tasks.queue);
  let meta = test_fixtures::manager_session(
    features,
    "side_fork_matches_the_manager_turn",
    "fable",
    Some("acct-a"),
    CC_SESSION_ID,
  )
  .await;
  let cfg = features.config.get().unwrap();
  let option = cfg.get_backend_option("fable").unwrap().clone();
  let mut item = test_fixtures::work_item(&queue, features, meta.clone());
  item.extra_env = Some(Env::from([
    (launch_loop::SESSION_ID_ENV.to_string(), meta.id.clone()),
    (RUN_TOKEN_ENV.to_string(), "synthetic-token".to_string()),
    (SESSION_CGROUP_ENV.to_string(), "/synthetic/cgroup".to_string()),
    (CHARLIEBOT_HOME_ENV.to_string(), cfg.charliebot_home.to_string_lossy().into_owned()),
  ]));
  let ctx = turn_launch_context(
    Arc::clone(&queue) as Arc<dyn RunTracking>,
    &item,
    option.clone(),
    root.path().join("session"),
    Some(CC_SESSION_ID.to_string()),
  )
  .unwrap();
  let lifecycle = ClaudeCodeLifecycle::new();
  lifecycle.bind_pool(Arc::clone(&tasks.pool)).unwrap();
  let launch = lifecycle.place(&ctx).await.unwrap();
  let (extra_flags, resume_session_id) =
    build_extra_flags(features, &option, &launch, &item).unwrap();
  let launch_args = LaunchArgs {
    extra_flags,
    buffer_limit: Some(subprocess_buffer_bytes(&cfg).unwrap()),
    instructions_content: item.task_instructions.clone(),
    instructions_file: None,
    resume_session_id,
    log_dir: Some(root.path().join("run")),
    cgroup_session_id: Some(meta.id.clone()),
    remote_launch: None,
    backend_kwargs: launch
      .backend_kwargs
      .iter()
      .filter(|(key, _)| key.as_str() != "extra_flags")
      .map(|(key, value)| (key.clone(), value.clone()))
      .collect(),
    manager_turn: true,
  };
  let mut turn =
    backend_types::build_backend(Arc::clone(&features.hooks), &option, &cfg, launch_args).unwrap();
  turn.backend.prepare_transport(&root.path().join("run")).unwrap();
  let base = agent_environment::spawn_base_environment(features).unwrap().values;
  let turn_env = turn
    .backend
    .prepare_env(launch_loop::build_child_env(
      &base,
      &features.hooks,
      ChildEnvPolicy::RegisteredEdits,
      Some(&meta.id),
      &build_master_env(&item),
    ))
    .unwrap();
  let mut turn_argv = turn.backend.build_command(&item.user_content).unwrap();

  let side = lifecycle
    .side_fork()
    .unwrap()
    .command(SideForkRequest {
      registry: Arc::clone(&features.hooks),
      cfg: &cfg,
      option: &option,
      account_label: launch.account_label.as_deref(),
      session_id: &meta.id,
      native_id: CC_SESSION_ID,
      base_env: &base,
      last_request_at: None,
    })
    .unwrap()
    .unwrap();

  // The turn takes its input as a stream and writes a debug file; the fork reads one prompt from stdin.
  let at = turn_argv.iter().position(|value| value == "--input-format").unwrap();
  turn_argv.drain(at..at + 3);
  let debug = turn_argv.iter().position(|value| value == "--debug-file").unwrap();
  turn_argv.drain(debug..debug + 3);
  // Its hooks differ: the fork has the read-only guard and the secret mask in place of the turn's guards.
  let mut side_argv = side.argv;
  let settings = |argv: &[String]| {
    let index = argv.iter().position(|value| value == "--settings").unwrap() + 1;
    let mut value: Value = serde_json::from_str(&argv[index]).unwrap();
    let hooks = value.as_object_mut().unwrap().remove("hooks").unwrap();
    value.as_object_mut().unwrap().remove("disableAllHooks");
    (index, value, hooks)
  };
  let (turn_at, turn_settings, _) = settings(&turn_argv);
  let (side_at, side_settings, side_hooks) = settings(&side_argv);
  assert_eq!(side_settings, turn_settings, "settings outside the hooks");
  assert_eq!(side_hooks["PreToolUse"][0]["matcher"], "*");
  turn_argv.remove(turn_at);
  side_argv.remove(side_at);
  // The fork takes a new conversation id and saves no transcript.
  turn_argv.extend(["--fork-session".to_string(), "--no-session-persistence".to_string()]);
  assert_eq!(side_argv, turn_argv);

  // The fork carries no run token or cgroup, so it cannot act on CharlieBot.
  let mut expected_env = turn_env;
  expected_env.remove(RUN_TOKEN_ENV);
  expected_env.remove(SESSION_CGROUP_ENV);
  assert_eq!(side.env, expected_env);
}

/// A restarted server follows a turn that may make no event for a long time. A side question beside it needs the
/// turn's conversation at once, and the session metadata names none until a first turn ends.
#[tokio::test]
async fn a_reattached_run_publishes_the_conversation_its_log_names() {
  let root = tempfile::tempdir().unwrap();
  let tasks =
    test_fixtures::claude_tasks(&root.path().join("home"), &test_fixtures::claude_config(None));
  let features = &tasks.features;
  let mut meta = test_fixtures::manager_session(
    features,
    "reattached_side_question",
    "fable",
    None,
    CC_SESSION_ID,
  )
  .await;
  meta.cc_session_id = None;
  let raw_log = root.path().join("run/raw.jsonl");
  std::fs::create_dir_all(raw_log.parent().unwrap()).unwrap();
  let init = json!({"type": "system", "subtype": "init", "session_id": CC_SESSION_ID});
  std::fs::write(&raw_log, format!("{init}\n")).unwrap();
  let mut item = test_fixtures::work_item(&tasks.queue, features, meta.clone());
  item.backend_option = features.config.get().unwrap().get_backend_option("fable").cloned();
  item.resume_record = Some(MasterResumeRecord {
    pid: None,
    pid_start: None,
    started_at: UtcDateTime::now(),
    raw_log,
    native_session_id: None,
    user_event_ids: Vec::new(),
  });
  let run = test_fixtures::run_record(&meta.id, &item.task_run.run_id, RunKind::ManagerTurn);
  {
    let guard = features.store.control_lock().await;
    features.store.register_run_locked(&guard, &meta.id, run, None).await.unwrap();
  }
  // The follow reads the log to its end and stops; the queue ends the turn, so the record stays readable here.
  item.resume_is_alive = Some(Arc::new(|| false));
  // The follow starts past the whole log, as after a restart during a silent tool call.
  let end = std::fs::metadata(&item.resume_record.as_ref().unwrap().raw_log).unwrap().len();
  std::fs::write(root.path().join("run").join(CURSOR_NAME), end.to_string()).unwrap();

  resume_cc(Arc::clone(&tasks.queue) as Arc<dyn RunTracking>, &mut item).await.unwrap();

  let live = tasks.queue.conversations.live(&meta.id).unwrap();
  assert_eq!(live.native_id.as_deref(), Some(CC_SESSION_ID));
}

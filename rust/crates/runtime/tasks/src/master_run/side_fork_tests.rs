//! The side question's fork against the manager turn it forks.

use charliebot_agents::foreground::SESSION_CGROUP_ENV;
use charliebot_agents::launch_loop::ChildEnvPolicy;
use charliebot_backends::drivers::claude_code::claude_lifecycle::{
  ClaudeCliLifecycle, ClaudeCodeLifecycle,
};
use charliebot_backends::drivers::codex::CodexHost;
use charliebot_backends::drivers::{anthropic_compatible, openai_compatible};
use charliebot_core::home::CHARLIEBOT_HOME_ENV;
use charliebot_core::run_token::RUN_TOKEN_ENV;
use charliebot_services::backend::{BackendLifecycle, SideForkRequest};
use charliebot_services::{RuntimeHooks, test_home};

use std::os::unix::fs::PermissionsExt;

use super::*;
use crate::master_state::MasterResumeRecord;
use crate::task_runtime::TaskRuntime;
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
  let meta = test_fixtures::manager_session(
    features,
    "side_fork_matches_the_manager_turn",
    "fable",
    Some("acct-a"),
    CC_SESSION_ID,
  )
  .await;
  let lifecycle = ClaudeCodeLifecycle::new();
  lifecycle.bind_pool(Arc::clone(&tasks.pool)).unwrap();
  assert_fork_matches_turn(root.path(), &tasks, meta, "fable", &lifecycle).await;
}

/// The options that name their own endpoint launch the fork the same way, and no Claude login reaches it.
#[tokio::test]
async fn an_endpoint_side_fork_launches_as_its_manager_turn_does_without_a_claude_login() {
  for option_id in ["cc-anthropic-compatible", "cc-openai-compatible"] {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let config = "server:\n  session_memory_max_mb: 0\n  session_tasks_max: 0\nbackends:\n  options:\n\
      \x20   - {id: cc-anthropic-compatible, label: A, type: cc-anthropic-compatible, model: synthetic-model, \
      api_base: 'http://127.0.0.1:9', credential: endpoint, context_window: 200000, effort: high, \
      headers: {x-synthetic: 'on'}, extra_body: {synthetic: true}, side_question_minutes: 10}\n\
      \x20   - {id: cc-openai-compatible, label: O, type: cc-openai-compatible, model: synthetic-model, \
      api_base: 'http://127.0.0.1:9', credential: endpoint, side_question_minutes: 10}\n";
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join("config.yaml"), config).unwrap();
    std::fs::write(
      home.join("credentials.yaml"),
      "charliebot:\n  access_key: synthetic-access-key\nendpoint:\n  api_key: synthetic-endpoint-key\n",
    )
    .unwrap();
    test_fixtures::write_transcript(&root.path().join(".claude"), CC_SESSION_ID);
    let env = Env::from([
      ("PATH".to_string(), "/usr/bin".to_string()),
      ("HOME".to_string(), root.path().display().to_string()),
      ("CLAUDE_CODE_OAUTH_TOKEN".to_string(), "synthetic-login".to_string()),
      ("ANTHROPIC_API_KEY".to_string(), "synthetic-login".to_string()),
    ]);
    let mut hooks = RuntimeHooks::new();
    crate::test_support::empty_memory::register(&mut hooks).unwrap();
    crate::test_support::plan_registry::register(&mut hooks).unwrap();
    anthropic_compatible::register(&mut hooks).unwrap();
    openai_compatible::register(&mut hooks).unwrap();
    let features = test_home::features_at(&home, &home, env, Arc::new(hooks));
    let tasks = crate::test_support::task_runtime_over(features);
    let meta = test_fixtures::manager_session(
      &tasks.features,
      &format!("side_fork_{option_id}"),
      option_id,
      None,
      CC_SESSION_ID,
    )
    .await;

    let env =
      assert_fork_matches_turn(root.path(), &tasks, meta, option_id, &ClaudeCliLifecycle).await;

    for name in ["CLAUDE_CONFIG_DIR", "CLAUDE_CODE_OAUTH_TOKEN", "ANTHROPIC_API_KEY"] {
      assert!(!env.contains_key(name), "{option_id}: {name}");
    }
  }
}

/// Checks the fork of the conversation on `option_id` against that option's manager turn, and returns the fork's
/// environment.
async fn assert_fork_matches_turn(
  root: &Path,
  tasks: &TaskRuntime,
  meta: SessionMetadata,
  option_id: &str,
  lifecycle: &dyn BackendLifecycle,
) -> Env {
  let features = &tasks.features;
  let queue = Arc::clone(&tasks.queue);
  let cfg = features.config.get().unwrap();
  let option = cfg.get_backend_option(option_id).unwrap().clone();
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
    root.join("session"),
    Some(CC_SESSION_ID.to_string()),
  )
  .unwrap();
  let mut launch = lifecycle.place(&ctx).await.unwrap();
  // Both launches resume the conversation; the placement of an endpoint option looks for it in the real HOME.
  launch.resume_id = Some(CC_SESSION_ID.to_string());
  let (extra_flags, resume_session_id) =
    build_extra_flags(features, &option, &launch, &item).unwrap();
  let launch_args = LaunchArgs {
    extra_flags,
    buffer_limit: Some(subprocess_buffer_bytes(&cfg).unwrap()),
    instructions_content: item.task_instructions.clone(),
    instructions_file: None,
    resume_session_id,
    log_dir: Some(root.join("run")),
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
  turn.backend.prepare_transport(&root.join("run")).unwrap();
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
    .side_fork(&option)
    .unwrap()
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
  side.env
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

/// The Codex fork reads the thread's prompt cache only with the manager turn's model, effort and prefix flags and its
/// login. The differences named here are the whole of them: the fork and persistence words, the guards that keep every
/// tool from acting in place of the turn's, and the run's own credentials and cgroup in the environment.
#[tokio::test]
async fn the_codex_side_fork_launches_as_the_manager_turn_does_except_for_the_named_differences() {
  const THREAD_ID: &str = "0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b";
  let root = tempfile::tempdir().unwrap();
  let bin = root.path().join("bin");
  std::fs::create_dir_all(&bin).unwrap();
  std::fs::write(bin.join("codex"), "#!/bin/sh\n").unwrap();
  std::fs::set_permissions(bin.join("codex"), std::fs::Permissions::from_mode(0o755)).unwrap();
  let login = root.path().join("login-b");
  let day = login.join("sessions/2026/10/18");
  std::fs::create_dir_all(&day).unwrap();
  std::fs::write(day.join(format!("rollout-2026-10-18T10-00-00-{THREAD_ID}.jsonl")), "{}\n")
    .unwrap();
  let config = format!(
    "backends:\n  options:\n    - {{id: cx, label: C, type: codex, model: gpt-6.3-astra, model_reasoning_effort: low, \
     account: b}}\naccounts:\n  codex:\n    - {{label: b, config_dir: '{}'}}\n",
    login.display()
  );
  let host = CodexHost { home: root.path().to_path_buf(), path: bin.display().to_string() };
  let home = root.path().join("home");
  let features = test_fixtures::features_with(&home, &home, &config, |hooks| {
    charliebot_backends::drivers::codex::register_with_host(hooks, &host)
  });
  let tasks = crate::test_support::task_runtime_over(Arc::clone(&features));
  let queue = Arc::clone(&tasks.queue);
  let meta =
    test_fixtures::manager_session(&features, "codex_side_fork", "cx", None, THREAD_ID).await;
  let cfg = features.config.get().unwrap();
  let option = cfg.get_backend_option("cx").unwrap().clone();
  let mut item = test_fixtures::work_item(&queue, &features, meta.clone());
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
    Some(THREAD_ID.to_string()),
  )
  .unwrap();
  let lifecycle = features.hooks.lifecycle_for(&option.backend_type).unwrap();
  let launch = lifecycle.place(&ctx).await.unwrap();
  let (extra_flags, resume_session_id) =
    build_extra_flags(&features, &option, &launch, &item).unwrap();
  let launch_args = LaunchArgs {
    extra_flags,
    resume_session_id,
    cgroup_session_id: Some(meta.id.clone()),
    manager_turn: true,
    ..Default::default()
  };
  let turn =
    backend_types::build_backend(Arc::clone(&features.hooks), &option, &cfg, launch_args).unwrap();
  let base = agent_environment::spawn_base_environment(&features).unwrap().values;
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
  let turn_argv = turn.backend.build_command(&item.user_content).unwrap();

  let side = lifecycle
    .side_fork(&option)
    .unwrap()
    .unwrap()
    .command(SideForkRequest {
      registry: Arc::clone(&features.hooks),
      cfg: &cfg,
      option: &option,
      account_label: Some("b"),
      session_id: &meta.id,
      native_id: THREAD_ID,
      base_env: &base,
      last_request_at: None,
    })
    .unwrap()
    .unwrap();

  // Up to the thread id the fork sends the turn's flags, less the sandbox bypass.
  let id_at = turn_argv.iter().position(|value| value == THREAD_ID).unwrap();
  let mut shared = turn_argv[..id_at].to_vec();
  shared.retain(|value| value != "--dangerously-bypass-approvals-and-sandbox");
  let resume_at = shared.iter().position(|value| value == "resume").unwrap();
  shared[resume_at] = "fork".to_string();
  assert_eq!(side.argv[..shared.len()], shared[..]);
  let added = &side.argv[shared.len()..];
  // Every guard word, so that a change to what a fork may do shows here.
  assert_eq!(
    added,
    [
      "--config",
      r#"web_search="disabled""#,
      "--disable",
      "image_generation",
      "--ignore-user-config",
      "--ignore-rules",
      "--config",
      r#"sandbox_mode="read-only""#,
      "--config",
      r#"approval_policy="never""#,
      "--disable",
      "code_mode_host",
      "--disable",
      "apps",
      "--disable",
      "goals",
      "--disable",
      "multi_agent",
      "--disable",
      "skill_mcp_dependency_install",
      "--enable",
      "hooks",
      "--config",
      r#"hooks.PreToolUse=[{matcher="*",hooks=[{type="command",command="echo 'Side question: no tool runs here.' >&2; exit 2"}]}]"#,
      "--dangerously-bypass-hook-trust",
      "--ephemeral",
      THREAD_ID,
      "-",
    ]
  );
  // The fork carries the login, and no run token or cgroup, so it cannot act on CharlieBot.
  assert_eq!(side.env["CODEX_HOME"], login.display().to_string());
  let mut expected_env = turn_env;
  expected_env.remove(RUN_TOKEN_ENV);
  expected_env.remove(SESSION_CGROUP_ENV);
  assert_eq!(side.env, expected_env);
}

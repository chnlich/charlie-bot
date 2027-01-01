//! The unit tests of the master run: turn context state, failure classification, and the idle-process argv
//! parity with a master turn's launch.

use charliebot_backends::drivers::claude_code::claude_accounts;
use charliebot_backends::drivers::claude_code::claude_idle_run::{self, IdleProcessIdentity};
use charliebot_backends::drivers::claude_code::claude_lifecycle::ClaudeCodeLifecycle;
use charliebot_services::backend::BackendLifecycle;
use charliebot_store::metadata::TaskProfile;

use super::*;
use crate::test_fixtures;

const CC_SESSION_ID: &str = "11111111-2222-3333-4444-555555555555";

#[tokio::test]
async fn turn_context_state_reads_the_current_shared_metadata() {
  let session_meta = Arc::new(Mutex::new(SessionMetadata::new(
    "synthetic-session",
    "Synthetic",
    TaskProfile::Manager,
  )));
  let read: crate::master_queue::ContextStateFn = Arc::new(|_, meta| {
    Box::pin(async move {
      let tokens = (meta.backend == "synthetic-updated-backend").then_some(17);
      Ok((tokens, None))
    })
  });
  let context_state =
    turn_context_state(Some(read), "synthetic-session".to_string(), Arc::clone(&session_meta));

  session_meta.lock().unwrap().backend = "synthetic-updated-backend".to_string();

  assert_eq!(context_state().await.unwrap(), (Some(17), None));
}

#[test]
fn a_vertex_policy_refusal_turn_reports_its_own_error_not_an_authentication_failure() {
  let refusal = "Failed to authenticate. API Error: 403 litellm.BadRequestError: Vertex_ai_betaException \
                 BadRequestError - Request rejected in accordance with our terms of use and policies.";
  let (message, failure) =
    charliebot_agents::policy_refusal::report_exit_error(Some(refusal.to_string()), None);
  let mut extras = Map::new();
  add_auto_failure_extras(message.as_deref(), failure, None, &mut extras);
  assert_eq!(extras[FINISH_FAILURE_REASON], json!("access_refused"));
  assert_eq!(extras[FINISH_POLICY_REFUSED], json!(true));
  assert!(
    !extras[FINISH_ERROR_MESSAGE].to_string().contains("Failed to authenticate"),
    "{extras:?}"
  );
}

#[tokio::test]
async fn idle_argv_matches_the_master_turn_except_for_wait_guard_and_json_mode() {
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
    "idle_argv_matches_the_master_turn_except_for_wait_guard_and_json_mode",
    "fable",
    Some("acct-a"),
    CC_SESSION_ID,
  )
  .await;
  let cfg = features.config.get().unwrap();
  let option = cfg.get_backend_option("fable").unwrap().clone();
  let item = test_fixtures::work_item(&queue, features, meta.clone());
  let ctx = turn_launch_context(
    Arc::clone(&queue) as Arc<dyn RunTracking>,
    &item,
    option.clone(),
    root.path().join("session"),
    Some(CC_SESSION_ID.to_string()),
  )
  .unwrap();

  // The master turn path, as TurnProcess::run builds one process of a turn.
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
    manager_turn: false,
  };
  let turn =
    backend_types::build_backend(Arc::clone(&features.hooks), &option, &cfg, launch_args).unwrap();
  let expected = turn.backend.build_command(&item.user_content).unwrap();

  // The idle path, as the trigger path builds its process for the same account.
  let account =
    claude_accounts::account_by_label(&cfg, launch.account_label.as_deref()).unwrap().unwrap();
  let identity = IdleProcessIdentity {
    session_id: meta.id.clone(),
    cc_session_id: CC_SESSION_ID.to_string(),
    run_kind: RunKind::ManagerTurn,
  };
  let (argv, _env) = claude_idle_run::build_idle_process(
    Arc::clone(&features.hooks),
    &cfg,
    &option,
    &account,
    identity,
    &Env::new(),
  )
  .unwrap();

  let settings_index = expected.iter().position(|value| value == "--settings").unwrap();
  let turn_settings: Value = serde_json::from_str(&expected[settings_index + 1]).unwrap();
  let idle_settings: Value = serde_json::from_str(&argv[settings_index + 1]).unwrap();
  assert!(turn_settings.pointer("/hooks/PreToolUse").is_some());
  assert_eq!(
    idle_settings.pointer("/hooks/PreToolUse"),
    Some(&serde_json::json!([{
      "matcher": "Bash",
      "hooks": [{"type": "command", "command": "charliebot foreground-cap"}]
    }])),
    "the idle process carries the foreground cap and no guard"
  );

  let mut comparable_expected = expected.clone();
  comparable_expected[settings_index + 1] = idle_settings.to_string();
  let format_index =
    comparable_expected.iter().position(|value| value == "--input-format").unwrap();
  assert_eq!(
    &expected[format_index..format_index + 3],
    &["--input-format", "stream-json", "--replay-user-messages"]
  );
  assert!(!argv.iter().any(|value| value == "--input-format"));
  assert_eq!(
    argv,
    [&comparable_expected[..format_index], &comparable_expected[format_index + 3..]].concat()
  );
}

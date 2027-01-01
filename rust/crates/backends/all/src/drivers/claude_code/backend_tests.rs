use super::*;
use crate::drivers::claude_code::test_support::default_backend;
use crate::drivers::claude_code::test_support::{
  inherited_env, recorded_env, recorded_lines, stage_fake_claude,
};
use crate::drivers::devin::preamble;
use crate::shared::test_support::backend_option;
use charliebot_core::event_types::SKILL_TOOL;
use charliebot_core::paths::PROBE_FILE_NAME;

/// The launch kwargs of a worker run `worker-run`.
fn worker_run_kwargs() -> Map<String, Value> {
  serde_json::json!({"run_id": "worker-run"}).as_object().unwrap().clone()
}

/// The SessionStart entry of the worker run in session `worker-session`: one compaction-context command per slot.
fn worker_session_start_json() -> String {
  let slots: Vec<String> = (1..=claude_launch::COMPACTION_CONTEXT_SLOTS)
    .map(|slot| {
      let command = format!("charliebot compaction-context --session worker-session --slot {slot}");
      format!(r#"{{"type":"command","command":"{command}"}}"#)
    })
    .collect();
  format!(r#""SessionStart":[{{"matcher":"compact","hooks":[{}]}}]"#, slots.join(","))
}

#[test]
fn a_claude_code_manager_turn_carries_no_devin_preamble_rule() {
  let backend = ClaudeCodeBackend::from_launch(
    Some("claude-fable-5-1".to_string()),
    None,
    true,
    None,
    LaunchArgs {
      cgroup_session_id: Some("manager-session".to_string()),
      backend_kwargs: worker_run_kwargs(),
      manager_turn: true,
      ..Default::default()
    },
    SessionCgroupConfig::disabled(),
  )
  .unwrap();
  let command = backend.build_command("prompt").unwrap();
  assert!(!command.iter().any(|arg| arg.contains(preamble::PREAMBLE_RULE)));
  assert_eq!(AgentBackend::stdin_prompt(&backend, "prompt").as_deref(), Some("prompt"));
}

#[test]
fn command_has_headless_settings_and_stdin_prompt() {
  let backend = ClaudeCodeBackend::from_launch(
    Some("claude-fable-5-1".to_string()),
    Some("high".to_string()),
    true,
    None,
    LaunchArgs {
      extra_flags: vec!["--resume".to_string(), "resume-id".to_string()],
      cgroup_session_id: Some("worker-session".to_string()),
      backend_kwargs: worker_run_kwargs(),
      ..Default::default()
    },
    SessionCgroupConfig::disabled(),
  )
  .unwrap();
  let command = backend.build_command("prompt").unwrap();
  let settings =
    command[command.iter().position(|value| value == "--settings").unwrap() + 1].clone();
  assert_eq!(command[0], "claude");
  assert!(command.windows(2).any(|pair| pair == ["--model", "claude-fable-5-1"]));
  assert!(command.windows(2).any(|pair| pair == ["--effort", "high"]));
  assert!(command.windows(2).any(|pair| pair == ["--resume", "resume-id"]));
  assert_eq!(
    settings,
    format!(
      concat!(
        r#"{{"disableClaudeAiConnectors":true,"syncClaudeAiSkills":false,"disableBundledSkills":true,"hooks":{{{}"#,
        r#","PreToolUse":[{{"matcher":"Bash","hooks":[{{"type":"command","command":"charliebot wait-guard"}}"#,
        r#",{{"type":"command","command":"charliebot scan-guard"}}"#,
        r#",{{"type":"command","command":"charliebot kill-guard"}},{{"type":"command","command":"charliebot foreground-cap"}}]}},{{"matcher":"Write|Edit|MultiEdit|NotebookEdit","hooks":[{{"type":"command","command":"charliebot scan-guard"}}]}}],"PostToolUse":[{{"matcher":"*","hooks":[{{"type":"command","command":"charliebot secret-mask"}}]}}]}},"fastMode":true}}"#
      ),
      worker_session_start_json()
    )
  );
  assert_eq!(AgentBackend::stdin_prompt(&backend, "prompt").as_deref(), Some("prompt"));
}

#[test]
fn manager_turn_settings_install_six_compaction_context_slots_and_the_read_budget_hooks() {
  let backend = ClaudeCodeBackend::from_launch(
    None,
    None,
    false,
    None,
    LaunchArgs {
      cgroup_session_id: Some("manager-session".to_string()),
      backend_kwargs: serde_json::json!({"run_kind": "manager_turn", "run_id": "manager-run", "can_delegate": true})
        .as_object()
        .unwrap()
        .clone(),
      ..Default::default()
    },
    SessionCgroupConfig::disabled(),
  )
  .unwrap();
  let command = backend.build_command("hi").unwrap();
  let settings =
    command[command.iter().position(|value| value == "--settings").unwrap() + 1].clone();
  assert_eq!(command.iter().filter(|value| **value == "--settings").count(), 1);
  let settings: Value = serde_json::from_str(&settings).unwrap();
  let mut without_hooks = settings.as_object().unwrap().clone();
  without_hooks.remove("hooks");
  assert_eq!(
    without_hooks,
    serde_json::json!({"disableClaudeAiConnectors": true, "syncClaudeAiSkills": false})
      .as_object()
      .unwrap()
      .clone()
  );
  let [compaction] = settings["hooks"]["SessionStart"].as_array().unwrap().as_slice() else {
    panic!("the compaction-context entry alone");
  };
  assert_eq!(compaction["matcher"], "compact");
  let hooks = compaction["hooks"].as_array().unwrap();
  assert!(hooks.iter().all(|hook| hook["type"] == "command"));
  let commands: Vec<&str> = hooks.iter().map(|hook| hook["command"].as_str().unwrap()).collect();
  let expected: Vec<String> = (1..=6)
    .map(|slot| format!("charliebot compaction-context --session manager-session --slot {slot}"))
    .collect();
  assert_eq!(commands, expected);
  let read_budget_command =
    "charliebot read-budget --session manager-session --run manager-run --can-delegate";
  assert_eq!(
    settings["hooks"]["PreToolUse"],
    serde_json::json!([{
      "matcher": "Bash",
      "hooks": [
        {"type": "command", "command": "charliebot wait-guard"},
        {"type": "command", "command": "charliebot scan-guard"},
        {"type": "command", "command": "charliebot kill-guard"},
        {"type": "command", "command": "charliebot foreground-cap"}
      ]
    }, {"matcher": "Write|Edit|MultiEdit|NotebookEdit", "hooks": [
      {"type": "command", "command": "charliebot scan-guard"}
    ]}])
  );
  let per_result = serde_json::json!([{"matcher": "*", "hooks": [{"type": "command", "command": read_budget_command}]}]);
  assert_eq!(&settings["hooks"]["PostToolUse"], &per_result);
  assert_eq!(&settings["hooks"]["PostToolUseFailure"], &per_result);
}

#[test]
fn manager_turn_settings_require_the_charliebot_run_id() {
  let error = claude_launch::headless_claude_settings(
    RunKind::ManagerTurn,
    Some("manager-session"),
    None,
    false,
  )
  .unwrap_err();
  assert!(error.to_string().contains("require a CharlieBot run id"), "{error}");
}

#[test]
fn headless_settings_install_guards_by_run_kind() {
  let both = serde_json::json!([{
    "matcher": "Bash",
    "hooks": [
      {"type": "command", "command": "charliebot wait-guard"},
      {"type": "command", "command": "charliebot scan-guard"},
      {"type": "command", "command": "charliebot kill-guard"},
      {"type": "command", "command": "charliebot foreground-cap"}
    ]
  }, {"matcher": "Write|Edit|MultiEdit|NotebookEdit", "hooks": [
    {"type": "command", "command": "charliebot scan-guard"}
  ]}]);
  for run_kind in [RunKind::ManagerTurn, RunKind::Work, RunKind::Review, RunKind::Iteration] {
    let settings = claude_launch::headless_claude_settings(
      run_kind,
      Some("manager-session"),
      Some("manager-run"),
      false,
    )
    .unwrap();
    assert_eq!(settings["hooks"]["PreToolUse"], both, "{run_kind:?}");
  }
  let scan_only = serde_json::json!([{
    "matcher": "Bash",
    "hooks": [
      {"type": "command", "command": "charliebot scan-guard"},
      {"type": "command", "command": "charliebot kill-guard"},
      {"type": "command", "command": "charliebot foreground-cap"}
    ]
  }, {"matcher": "Write|Edit|MultiEdit|NotebookEdit", "hooks": [
    {"type": "command", "command": "charliebot scan-guard"}
  ]}]);
  let settings = claude_launch::headless_claude_settings(
    RunKind::ScheduledStep,
    Some("scheduled-session"),
    Some("scheduled-run"),
    false,
  )
  .unwrap();
  assert_eq!(settings["hooks"]["PreToolUse"], scan_only);
  let settings = claude_launch::headless_claude_settings_without_guards(
    RunKind::ScheduledStep,
    Some("scheduled-session"),
    Some("scheduled-run"),
  )
  .unwrap();
  assert_eq!(
    settings["hooks"]["PreToolUse"],
    serde_json::json!([{
      "matcher": "Bash",
      "hooks": [{"type": "command", "command": "charliebot foreground-cap"}]
    }]),
    "a run without guards still carries the foreground cap"
  );
}

#[test]
fn every_run_without_the_read_budget_hook_carries_the_secret_mask_hook() {
  let mask = serde_json::json!([{"matcher": "*", "hooks": [{"type": "command", "command": "charliebot secret-mask"}]}]);
  for run_kind in [RunKind::Work, RunKind::Review, RunKind::Iteration, RunKind::ScheduledStep] {
    let guarded =
      claude_launch::headless_claude_settings(run_kind, Some("worker-session"), None, false)
        .unwrap();
    assert_eq!(guarded["hooks"]["PostToolUse"], mask, "{run_kind:?}");
  }
  let unguarded = claude_launch::headless_claude_settings_without_guards(
    RunKind::ManagerTurn,
    Some("manager-session"),
    Some("manager-run"),
  )
  .unwrap();
  assert_eq!(unguarded["hooks"]["PostToolUse"], mask);
}

/// A worker run's settings carry the same compaction-context hook a manager's do, on both launch paths, and a
/// worker launch needs no run id for it.
#[test]
fn worker_settings_share_the_manager_compaction_context_hook_and_need_no_run_id() {
  for run_kind in [RunKind::Work, RunKind::Review, RunKind::Iteration, RunKind::ScheduledStep] {
    let guarded =
      claude_launch::headless_claude_settings(run_kind, Some("worker-session"), None, false)
        .unwrap();
    let unguarded = claude_launch::headless_claude_settings_without_guards(
      run_kind,
      Some("worker-session"),
      None,
    )
    .unwrap();
    for settings in [guarded, unguarded] {
      let command = &settings["hooks"]["SessionStart"][0]["hooks"][5]["command"];
      assert_eq!(
        command, "charliebot compaction-context --session worker-session --slot 6",
        "{run_kind:?}"
      );
    }
  }
}

#[test]
fn manager_turn_settings_require_the_charliebot_session_id() {
  let backend = default_backend(LaunchArgs {
    backend_kwargs: serde_json::json!({"run_kind": "manager_turn"}).as_object().unwrap().clone(),
    ..Default::default()
  });
  let error = backend.build_command("hi").unwrap_err();
  assert!(format!("{error:#}").contains("require a CharlieBot session id"), "{error:#}");
}

#[test]
fn anthropic_endpoint_sets_the_endpoint_and_pins_every_model_variable_without_a_flag() {
  let backend = AnthropicEndpointBackend::new(
    "http://localhost:8123/api/anthropic-proxy/openai-compatible/cc-synthetic".to_string(),
    "synthetic-token".to_string(),
    "synthetic/model-1".to_string(),
    Some(409_600),
    None,
    None,
    8123,
    LaunchArgs {
      extra_flags: vec!["--resume".to_string(), "resume-id".to_string()],
      cgroup_session_id: Some("worker-session".to_string()),
      backend_kwargs: worker_run_kwargs(),
      ..Default::default()
    },
    SessionCgroupConfig::disabled(),
  )
  .unwrap();
  let command = backend.build_command("prompt").unwrap();
  assert!(!command.iter().any(|value| value == "--model"));
  assert!(command.windows(2).any(|pair| pair == ["--resume", "resume-id"]));

  let env = backend
    .prepare_env(Env::from([
      ("PATH".to_string(), "/synthetic/bin".to_string()),
      (claude_launch::AUTO_COMPACT_WINDOW_ENV.to_string(), "345000".to_string()),
      (claude_launch::AUTOCOMPACT_PCT_OVERRIDE_ENV.to_string(), "80".to_string()),
      (claude_launch::MAX_CONTEXT_TOKENS_ENV.to_string(), "100000".to_string()),
      ("CLAUDE_CODE_THINKING_DISPLAY_UPDATES".to_string(), "1".to_string()),
      ("ANTHROPIC_API_KEY".to_string(), "inherited-value".to_string()),
      ("CLAUDE_CODE_OAUTH_TOKEN".to_string(), "inherited-value".to_string()),
    ]))
    .unwrap();
  assert_eq!(
    env["ANTHROPIC_BASE_URL"],
    "http://localhost:8123/api/anthropic-proxy/openai-compatible/cc-synthetic"
  );
  assert_eq!(env["ANTHROPIC_AUTH_TOKEN"], "synthetic-token");
  for name in ["ANTHROPIC_MODEL", "ANTHROPIC_DEFAULT_OPUS_MODEL", "ANTHROPIC_DEFAULT_SONNET_MODEL"]
  {
    assert_eq!(env[name], "synthetic/model-1");
  }
  assert_eq!(env["ANTHROPIC_DEFAULT_HAIKU_MODEL"], "synthetic/model-1");
  assert_eq!(env["CLAUDE_CODE_SUBAGENT_MODEL"], "synthetic/model-1");
  assert_eq!(env[claude_launch::AUTO_COMPACT_WINDOW_ENV], "409600");
  assert_eq!(env[claude_launch::MAX_CONTEXT_TOKENS_ENV], "409600");
  assert!(!env.contains_key(claude_launch::AUTOCOMPACT_PCT_OVERRIDE_ENV));
  assert!(!env.contains_key("ANTHROPIC_API_KEY"));
  assert!(!env.contains_key("CLAUDE_CODE_OAUTH_TOKEN"));
  assert_eq!(env["CLAUDE_CODE_THINKING_DISPLAY_UPDATES"], "0");
  assert_eq!(env["PATH"], "/synthetic/bin");
}

#[test]
fn prepare_env_strips_an_inherited_cc_anthropic_compatible_worker_env() {
  let backend = ClaudeCodeBackend::from_launch(
    Some("claude-opus-4-8".to_string()),
    None,
    false,
    None,
    LaunchArgs::default(),
    SessionCgroupConfig::disabled(),
  )
  .unwrap();
  let mut inherited = Env::new();
  for name in GATEWAY_ENDPOINT_ENV_NAMES {
    inherited.insert(name.to_string(), "inherited-gateway-value".to_string());
  }
  inherited.insert("PATH".to_string(), "/usr/bin".to_string());
  inherited.insert("UNRELATED".to_string(), "kept".to_string());

  let env = AgentBackend::prepare_env(&backend, inherited).unwrap();

  for name in GATEWAY_ENDPOINT_ENV_NAMES {
    assert!(!env.contains_key(name), "{name} survived the preparation");
  }
  assert_eq!(env["PATH"], "/usr/bin");
  assert_eq!(env["UNRELATED"], "kept");
}

#[ignore = "integration"]
#[tokio::test]
async fn one_shot_text_spawns_claude_without_the_gateway_variables() {
  let root = tempfile::tempdir().unwrap();
  let (bin, argv, env_file) = stage_fake_claude(root.path());
  let mut base_env = inherited_env(&bin);
  for name in GATEWAY_ENDPOINT_ENV_NAMES {
    base_env.insert(name.to_string(), "inherited-gateway-value".to_string());
  }
  base_env.insert("CLAUDE_CODE_EXTRA_BODY".to_string(), "inherited-gateway-value".to_string());
  base_env.insert("UNRELATED_INHERITED_VAR".to_string(), "kept".to_string());
  let mut backend = haiku_backend(None);

  assert_eq!(
    backend.one_shot_text(&base_env, "prompt", "system", None).unwrap().await.unwrap(),
    "ok"
  );

  let args = recorded_lines(&argv);
  assert_eq!(
    args[args.iter().position(|value| value == "--model").unwrap() + 1],
    "claude-haiku-5-5"
  );
  let env = recorded_env(&env_file);
  for name in GATEWAY_ENDPOINT_ENV_NAMES {
    assert!(!env.contains_key(name), "{name} reached the one-shot spawn");
  }
  assert!(!env.contains_key("CLAUDE_CODE_EXTRA_BODY"));
  assert_eq!(env["UNRELATED_INHERITED_VAR"], "kept");
}

/// The one-shot spawns on the entry's account directory, the one its runs use, so a resolved account is not dropped.
#[ignore = "integration"]
#[tokio::test]
async fn one_shot_text_runs_on_the_entry_account_dir() {
  let root = tempfile::tempdir().unwrap();
  let (bin, _argv, env_file) = stage_fake_claude(root.path());
  let base_env = inherited_env(&bin);
  let mut backend = haiku_backend(Some("/synthetic/account-dir".to_string()));

  assert_eq!(
    backend.one_shot_text(&base_env, "prompt", "system", None).unwrap().await.unwrap(),
    "ok"
  );
  assert_eq!(recorded_env(&env_file)["CLAUDE_CONFIG_DIR"], "/synthetic/account-dir");
}

/// A 200 KiB prompt reaches claude on stdin, and a 200 KiB system prompt is named by a file. No argv element is over
/// 128 KiB. The stub records stdin to `stdin.txt` under the same root.
#[ignore = "integration"]
#[tokio::test]
async fn one_shot_text_sends_a_200_kib_prompt_on_stdin_and_the_system_prompt_by_file() {
  const MAX_ARGUMENT_BYTES: usize = 128 * 1024;
  let root = tempfile::tempdir().unwrap();
  let (bin, argv, _env_file) = stage_fake_claude(root.path());
  let base_env = inherited_env(&bin);
  let mut backend = haiku_backend(None);
  let prompt = "\u{fc}".repeat(100 * 1024);
  let system = "\u{e9}".repeat(100 * 1024);

  assert_eq!(
    backend.one_shot_text(&base_env, &prompt, &system, None).unwrap().await.unwrap(),
    "ok"
  );

  let args = recorded_lines(&argv);
  assert!(args.iter().all(|argument| argument.len() <= MAX_ARGUMENT_BYTES), "{args:?}");
  assert!(args.contains(&"--system-prompt-file".to_string()), "{args:?}");
  assert_eq!(fs::read_to_string(root.path().join("stdin.txt")).unwrap(), prompt);
}

fn zero_limits() -> SessionCgroupConfig {
  SessionCgroupConfig::disabled()
}

/// The haiku-model backend of the default launch, in the Claude config directory `claude_config_dir`.
fn haiku_backend(claude_config_dir: Option<String>) -> ClaudeCodeBackend {
  ClaudeCodeBackend::from_launch(
    Some("claude-haiku-5-5".to_string()),
    None,
    false,
    claude_config_dir,
    LaunchArgs::default(),
    zero_limits(),
  )
  .unwrap()
}

#[test]
fn endpoint_env_overrides_every_inherited_gateway_variable() {
  let backend = AnthropicEndpointBackend::new(
    "http://localhost:8123/api/anthropic-proxy".to_string(),
    "no-auth".to_string(),
    "synthetic/model-1".to_string(),
    None,
    None,
    None,
    8123,
    LaunchArgs::default(),
    SessionCgroupConfig::disabled(),
  )
  .unwrap();
  let mut inherited = Env::new();
  for name in GATEWAY_ENDPOINT_ENV_NAMES {
    inherited.insert(name.to_string(), "inherited-gateway-value".to_string());
  }

  let env = AgentBackend::prepare_env(&backend, inherited).unwrap();

  assert_eq!(env[GATEWAY_BASE_URL_ENV], "http://localhost:8123/api/anthropic-proxy");
  assert_eq!(env[GATEWAY_AUTH_TOKEN_ENV], "no-auth");
  for name in CLAUDE_MODEL_ENV_NAMES {
    assert_eq!(env[name], "synthetic/model-1");
  }
  // The headers variable is stripped too: an inherited one must not survive the preparation.
  assert!(!env.contains_key(GATEWAY_CUSTOM_HEADERS_ENV));
}

#[ignore = "integration"]
#[tokio::test]
async fn a_lookup_run_env_holds_the_search_bounds_a_normal_run_env_does_not() {
  let root = tempfile::tempdir().unwrap();
  let (bin, _argv, env_file) = stage_fake_claude(root.path());
  let base_env = inherited_env(&bin);
  let mut backend = haiku_backend(None);

  let prepared = AgentBackend::prepare_env(&backend, base_env.clone()).unwrap();
  assert!(!prepared.contains_key("CLAUDE_CODE_GLOB_TIMEOUT_SECONDS"));

  let request = LookupRequest {
    prompt: "prompt",
    system: "system",
    secret_files: &[],
    on_step: Arc::new(|_| {}),
  };
  let _ = backend.lookup(&base_env, request).unwrap().await;

  let env = recorded_env(&env_file);
  assert_eq!(env["CLAUDE_CODE_GLOB_TIMEOUT_SECONDS"], "5");
}

#[test]
fn claude_model_env_sets_exactly_five_model_variables() {
  assert_eq!(
    claude_model_env("synthetic/model-1"),
    Env::from([
      ("ANTHROPIC_MODEL".to_string(), "synthetic/model-1".to_string()),
      ("ANTHROPIC_DEFAULT_OPUS_MODEL".to_string(), "synthetic/model-1".to_string()),
      ("ANTHROPIC_DEFAULT_SONNET_MODEL".to_string(), "synthetic/model-1".to_string()),
      ("ANTHROPIC_DEFAULT_HAIKU_MODEL".to_string(), "synthetic/model-1".to_string()),
      ("CLAUDE_CODE_SUBAGENT_MODEL".to_string(), "synthetic/model-1".to_string()),
    ])
  );
}

#[test]
fn headless_environment_forwards_host_settings_and_pins_defaults() {
  let source = Env::from([
    ("PATH".to_string(), "/synthetic/bin".to_string()),
    (claude_launch::AUTO_COMPACT_WINDOW_ENV.to_string(), "300000".to_string()),
    ("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE".to_string(), "0.7".to_string()),
  ]);
  let result = claude_launch::headless_claude_env(RunKind::Work, None, &source);
  assert_eq!(result["CLAUDE_CODE_DISABLE_BACKGROUND_TASKS"], "1");
  assert_eq!(result["BASH_DEFAULT_TIMEOUT_MS"], "900000");
  assert_eq!(result["BASH_MAX_TIMEOUT_MS"], "900000");
  assert_eq!(result["API_TIMEOUT_MS"], "600000");
  assert_eq!(result["CLAUDE_CODE_DISABLE_NONSTREAMING_FALLBACK"], "1");
  assert_eq!(result["CLAUDE_CODE_DISABLE_ADVISOR_TOOL"], "1");
  assert_eq!(result[claude_launch::AUTO_COMPACT_WINDOW_ENV], "300000");
  assert_eq!(result["CLAUDE_AUTOCOMPACT_PCT_OVERRIDE"], "0.7");
  assert!(!result.contains_key(claude_launch::SIMPLE_SYSTEM_PROMPT_ENV));
}

/// A one-shot `claude -p` call reads the request variables of every Claude Code launch from the same owner as a
/// run, so a stream break ends it with an error instead of a non-streamed re-send.
#[test]
fn one_shot_environment_carries_the_request_variables_of_every_launch() {
  let env =
    one_shot_env_from(None, &Env::from([("PATH".to_string(), "/synthetic/bin".to_string())]))
      .unwrap();
  assert_eq!(env["API_TIMEOUT_MS"], "600000");
  assert_eq!(env["CLAUDE_CODE_DISABLE_NONSTREAMING_FALLBACK"], "1");
  assert_eq!(env["PATH"], "/synthetic/bin");
}

/// A one-shot turns prompt caching off, and a session run of the same option keeps the environment's own setting.
#[test]
fn only_the_one_shot_turns_prompt_caching_off() {
  let base = Env::from([("PATH".to_string(), "/synthetic/bin".to_string())]);
  let one_shot = one_shot_env_from(None, &base).unwrap();
  assert_eq!(one_shot.get("DISABLE_PROMPT_CACHING").map(String::as_str), Some("1"));
  let session = default_backend(LaunchArgs::default()).prepare_env(base).unwrap();
  assert!(!session.contains_key("DISABLE_PROMPT_CACHING"), "{session:?}");
}

#[test]
fn reading_limits_use_host_window_and_drop_unknown_compact_reserve() {
  let source = Env::from([
    (claude_launch::AUTO_COMPACT_WINDOW_ENV.to_string(), "300000".to_string()),
    (claude_launch::MAX_CONTEXT_TOKENS_ENV.to_string(), "200000".to_string()),
  ]);
  assert_eq!(
    claude_reading_limits_from(RunKind::Work, None, &source),
    ContextLimits { declared_window: Some(300_000), compact_reserve: None }
  );
}

#[test]
fn reading_limits_parse_integer_whitespace_sign_and_separators() {
  let source =
    Env::from([(claude_launch::AUTO_COMPACT_WINDOW_ENV.to_string(), " +300_000 ".to_string())]);
  assert_eq!(
    claude_reading_limits_from(RunKind::Work, None, &source),
    ContextLimits { declared_window: Some(300_000), compact_reserve: Some(33_000) }
  );
}

/// A `cc-claude` option that sets `context_window` reads its declared window as its own, whatever the host exports.
#[test]
fn option_reading_limits_declare_the_option_window() {
  let option = BackendOption {
    type_fields: serde_yaml::from_str("context_window: 128000\n").unwrap(),
    ..backend_option("synthetic-claude", backend_types::CC_CLAUDE, "synthetic-model", None)
  };
  assert_eq!(claude_option_reading_limits(&option, RunKind::Work).declared_window, Some(128_000));
}

#[test]
fn cli_native_one_shot_uses_text_mode_and_no_session_persistence() {
  let command = one_shot_argv(
    &["--model".to_string(), "claude-fable-5-1".to_string()],
    "/synthetic/system.txt",
  );
  let disallowed = one_shot_disallowed_tools();
  assert_eq!(
    command,
    [
      "claude",
      "-p",
      "--output-format",
      "text",
      "--no-session-persistence",
      "--model",
      "claude-fable-5-1",
      "--system-prompt-file",
      "/synthetic/system.txt",
      "--tools",
      "",
      "--strict-mcp-config",
      "--disallowed-tools",
      disallowed.as_str()
    ]
  );
}

#[test]
fn a_cc_claude_one_shot_runs_at_the_effort_its_option_states() {
  let command = |effort: Option<&str>| {
    ClaudeCodeBackend::from_launch(
      Some("claude-sonnet-5-6".to_string()),
      effort.map(str::to_string),
      false,
      None,
      LaunchArgs::default(),
      zero_limits(),
    )
    .unwrap()
    .one_shot_command("/synthetic/system.txt")
  };
  let flags = ["--model", "claude-sonnet-5-6", "--effort", "low"];
  assert!(command(Some("low")).windows(4).any(|window| window == flags));
  for effort in [None, Some("")] {
    assert!(!command(effort).iter().any(|value| value == "--effort"), "{effort:?}");
  }
}

/// A 200 KiB system prompt reaches claude through its file: the argv carries the path, and the file holds the text.
#[test]
fn a_200_kib_system_prompt_is_read_from_a_file_and_no_argv_element_carries_it() {
  const MAX_ARGUMENT_BYTES: usize = 128 * 1024;
  let system = "\u{fc}".repeat(100 * 1024);
  let file = SystemPromptFile::write(&system).unwrap();
  assert_eq!(fs::read_to_string(&file.path).unwrap(), system);
  let command = one_shot_argv(&[], &file.path);
  assert!(command.iter().all(|argument| argument.len() <= MAX_ARGUMENT_BYTES), "{command:?}");
}

/// The two commands of `cc-claude`: the built-in web search stays available, and the endpoint backend's extra
/// tool changes neither command.
#[test]
fn claude_code_commands_carry_the_headless_and_one_shot_tool_lists() {
  let backend = default_backend(LaunchArgs {
    cgroup_session_id: Some("worker-session".to_string()),
    backend_kwargs: worker_run_kwargs(),
    ..Default::default()
  });
  let worker_settings = format!(
    concat!(
      r#"{{"disableClaudeAiConnectors":true,"syncClaudeAiSkills":false,"disableBundledSkills":true,"hooks":{{{}"#,
      r#","PreToolUse":[{{"matcher":"Bash","hooks":[{{"type":"command","command":"charliebot wait-guard"}}"#,
      r#",{{"type":"command","command":"charliebot scan-guard"}}"#,
      r#",{{"type":"command","command":"charliebot kill-guard"}},{{"type":"command","command":"charliebot foreground-cap"}}]}},{{"matcher":"Write|Edit|MultiEdit|NotebookEdit","hooks":[{{"type":"command","command":"charliebot scan-guard"}}]}}],"PostToolUse":[{{"matcher":"*","hooks":[{{"type":"command","command":"charliebot secret-mask"}}]}}]}}}}"#
    ),
    worker_session_start_json()
  );
  assert_eq!(
    backend.build_command("prompt").unwrap(),
    [
      "claude",
      "-p",
      "--output-format",
      "stream-json",
      "--verbose",
      "--dangerously-skip-permissions",
      "--disallowed-tools",
      "Monitor,ScheduleWakeup,CronCreate,CronDelete,CronList,Workflow,SendMessage,ListAgents,\
       ShareOnboardingGuide,RemoteTrigger,PublishPlugin,SavePlugin,PushNotification,ReportFindings,Agent",
      "--settings",
      worker_settings.as_str(),
    ]
  );
  let disallowed = one_shot_disallowed_tools();
  assert_eq!(
    one_shot_argv(&[], "/synthetic/system.txt"),
    [
      "claude",
      "-p",
      "--output-format",
      "text",
      "--no-session-persistence",
      "--system-prompt-file",
      "/synthetic/system.txt",
      "--tools",
      "",
      "--strict-mcp-config",
      "--disallowed-tools",
      disallowed.as_str()
    ]
  );
}

/// Claude Code's own subagents stay off: the one-shot, compaction and every run kind's list disallow `Agent`.
#[test]
fn every_list_disallows_agent() {
  let one_shot = one_shot_argv(&[], "/synthetic/system.txt");
  let names_upload_and_notice_tools = |tools: &str| {
    ["PublishPlugin", "SavePlugin", "PushNotification"]
      .iter()
      .all(|name| tools.split(',').any(|tool| tool == *name))
  };
  let one_shot_tools = disallowed_tools_value(&one_shot);
  assert!(one_shot_tools.split(',').any(|tool| tool == "*"), "the one-shot list: {one_shot_tools}");
  assert!(names_upload_and_notice_tools(&one_shot_tools), "the one-shot list: {one_shot_tools}");
  let compaction = crate::drivers::claude_code::claude_compaction::compaction_command(
    "cc-session",
    "charlie-session",
    "claude-sonnet-5",
  );
  let compaction_tools = disallowed_tools_value(&compaction);
  assert!(compaction_tools.split(',').any(|tool| tool == AGENT_TOOL), "the compaction list");
  assert!(
    names_upload_and_notice_tools(&compaction_tools),
    "the compaction list: {compaction_tools}"
  );

  for run_kind in RunKind::ALL {
    let command = headless_command(run_kind, true);
    let tools = disallowed_tools_value(&command);
    assert!(tools.split(',').any(|tool| tool == "RemoteTrigger"), "{run_kind:?}: {tools}");
    assert!(names_upload_and_notice_tools(&tools), "{run_kind:?}: {tools}");
    assert!(tools.split(',').any(|tool| tool == AGENT_TOOL), "{run_kind:?}: {tools}");
    let denies_edits = tools.contains(",Edit,MultiEdit,NotebookEdit,Write,");
    assert_eq!(denies_edits, run_kind == RunKind::ConditionsCheck, "{run_kind:?}: {tools}");
  }
}

/// A review run whose backend rejects image and PDF content denies `Read` of those files and keeps the rest of its
/// list. No other run kind carries a `Read` rule, whatever the review switch says.
#[test]
fn only_the_review_list_denies_reading_image_and_pdf_files() {
  let review = disallowed_tools_value(&headless_command(RunKind::Review, false));
  let rest =
    review.split(',').filter(|tool| !tool.starts_with("Read(")).collect::<Vec<_>>().join(",");
  assert_eq!(rest, format!("{HEADLESS_DISALLOWED_TOOLS},{SKILL_TOOL},{AGENT_TOOL}"));
  assert!(review.contains("Read(//**/*.png)"), "{review}");
  for run_kind in [RunKind::ManagerTurn, RunKind::Work, RunKind::Iteration, RunKind::ScheduledStep]
  {
    assert!(
      !disallowed_tools_value(&headless_command(run_kind, true)).contains("Read("),
      "{run_kind:?}"
    );
  }
}

#[test]
fn endpoint_backend_disallows_the_built_in_web_search_in_both_commands() {
  let backend = AnthropicEndpointBackend::new(
    "http://localhost:8123/api/anthropic-proxy".to_string(),
    "synthetic-token".to_string(),
    "synthetic/model-1".to_string(),
    None,
    None,
    None,
    8123,
    LaunchArgs {
      cgroup_session_id: Some("worker-session".to_string()),
      backend_kwargs: worker_run_kwargs(),
      ..Default::default()
    },
    SessionCgroupConfig::disabled(),
  )
  .unwrap();
  let session = backend.build_command("prompt").unwrap();
  assert_eq!(
    disallowed_tools_value(&session),
    format!("{},{}", headless_disallowed_tools(RunKind::Work, true), TOOL_NAME)
  );
  let one_shot = backend.one_shot_command("/synthetic/system.txt");
  assert_eq!(
    disallowed_tools_value(&one_shot),
    format!("{},{}", one_shot_disallowed_tools(), TOOL_NAME)
  );
}

#[test]
fn endpoint_backend_mounts_the_server_web_search_with_the_run_token_variable() {
  let backend = AnthropicEndpointBackend::new(
    "http://localhost:8123/api/anthropic-proxy".to_string(),
    "synthetic-token".to_string(),
    "synthetic/model-1".to_string(),
    None,
    None,
    None,
    18498,
    LaunchArgs {
      cgroup_session_id: Some("worker-session".to_string()),
      backend_kwargs: worker_run_kwargs(),
      ..Default::default()
    },
    SessionCgroupConfig::disabled(),
  )
  .unwrap();
  let command = backend.build_command("prompt").unwrap();
  let index = command
    .iter()
    .position(|value| value == MCP_CONFIG_FLAG)
    .expect("the command carries --mcp-config");
  let config: Value =
    serde_json::from_str(&command[index + 1]).expect("the --mcp-config value is JSON");
  assert_eq!(
    config,
    serde_json::json!({"mcpServers": {"charliebot-web": {
      "type": "http",
      "url": "http://localhost:18498/api/web-search/mcp",
      "headers": {"Authorization": "Bearer ${CHARLIEBOT_RUN_TOKEN}"},
    }}})
  );
  assert!(
    command.iter().all(|value| !value.contains("synthetic-token")),
    "no argument carries a credential: {command:?}"
  );
  let one_shot = backend.one_shot_command("/synthetic/system.txt");
  assert!(!one_shot.iter().any(|value| value == MCP_CONFIG_FLAG), "a one-shot mounts no MCP tool");
}

fn disallowed_tools_value(command: &[String]) -> String {
  let index = command
    .iter()
    .position(|value| value == DISALLOWED_TOOLS_FLAG)
    .expect("the flag is in the command");
  command[index + 1].clone()
}

/// A caller that drops the one-shot, as a closed comment box does, leaves no claude process running.
#[ignore = "integration"]
#[tokio::test]
async fn a_dropped_one_shot_kills_the_claude_process() {
  let root = tempfile::tempdir().unwrap();
  let (bin, _argv, _env_file) = stage_fake_claude(root.path());
  let started = root.path().join("started");
  let finished = root.path().join("finished");
  fs::write(
    bin.join(PROBE_FILE_NAME),
    serde_json::json!({"claude": [
      {"append": {"path": started, "text": "x"}},
      {"sleep_ms": 1000},
      {"append": {"path": finished, "text": "x"}},
      {"exit": 0},
    ]})
    .to_string(),
  )
  .unwrap();
  let base_env = inherited_env(&bin);
  let mut backend = haiku_backend(None);
  let call = backend.one_shot_text(&base_env, "prompt", "system", None).unwrap();

  tokio::select! {
    result = call => panic!("the one-shot ended by itself: {result:?}"),
    () = async {
      while !started.exists() {
        tokio::time::sleep(Duration::from_millis(10)).await;
      }
    } => {}
  }
  tokio::time::sleep(Duration::from_millis(1500)).await;

  assert!(!finished.exists(), "the dropped one-shot's process ran on");
}

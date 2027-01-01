//! The devin command's tests: the ACP turn against the scripted `devin acp`, the print-mode captures a
//! pre-ACP run left behind, and the argv, environment and config of each launch.

use std::os::unix::fs::symlink;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use charliebot_agents::one_shot::frame_system_prompt;
use charliebot_agents::runner::{AgentRunner, RunOutcome, RunRequest};
use charliebot_agents::transport::cgroup::{SessionCgroupConfig, use_fake_cgroup_hierarchy};
use charliebot_agents::transport::final_stdout;
use charliebot_core::cgroup::{AGENTS_SLICE, user_slice_dir};
use charliebot_core::event_types;
use charliebot_services::RuntimeHooks;
use charliebot_services::child_env::AgentBaseEnvironment;
use charliebot_services::midturn_delivery::MidturnCodec;
use charliebot_store::metadata::UtcDateTime;
use serde_json::json;

use super::*;
use crate::shared::cli_driver::CliBackend;

const FIXTURE: &str = include_str!("../../../../tests/fixtures/export.json");
const ANSWER: &str = "The number is 41.";
const SESSION_ID: &str = "devin-session-7f3a";

fn backend(launch: LaunchArgs) -> DevinBackend {
  let mut backend =
    DevinBackend::from_launch("/synthetic/bin/devin".to_string(), "swe-2-test", None, launch)
      .unwrap();
  backend.session_database = Ok(PathBuf::from("/synthetic/devin/sessions.db"));
  backend
}

/// The backend of one launch as the runner drives it: the driver with the launch's log directory.
fn cli(launch: LaunchArgs) -> CliBackend<DevinBackend> {
  let transport_dir = launch.log_dir.clone();
  CliBackend::new(backend(launch), transport_dir)
}

fn launch(log_dir: Option<&Path>, resume: Option<&str>) -> LaunchArgs {
  LaunchArgs {
    resume_session_id: resume.map(str::to_string),
    log_dir: log_dir.map(Path::to_path_buf),
    ..Default::default()
  }
}

/// The fake `devin` of a test: the stand-in script, linked as `devin` in `root`, with the files the test names
/// staged beside it. The script records its argv there and reads the staged files it finds.
fn stage(root: &Path, fixture: &str, files: &[(&str, &str)]) {
  symlink(
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(fixture),
    root.join("devin"),
  )
  .unwrap();
  for (name, text) in files {
    fs::write(root.join(name), text).unwrap();
  }
}

/// The print-mode stand-in, for the captured runs a pre-ACP process left behind.
fn stage_devin(root: &Path, files: &[(&str, &str)]) {
  stage(root, "fake_devin.sh", files);
}

/// The ACP stand-in: the scripted JSON-RPC server of `fake_devin_acp.sh`.
fn stage_devin_acp(root: &Path, files: &[(&str, &str)]) {
  stage(root, "fake_devin_acp.sh", files);
}

/// Marks `dir` as the directory of a pre-ACP print-mode process, the way `final_stdout::prepare` leaves it, so the
/// rebuilt backend keeps the print argv, the FinalStdout transport and the export reader.
fn mark_capture(dir: &Path) {
  fs::create_dir_all(dir).unwrap();
  fs::write(dir.join("final_stdout.context.json"), "{}").unwrap();
}

/// The argv the fake `devin` recorded, without its program name.
fn recorded_argv(root: &Path) -> Vec<String> {
  fs::read_to_string(root.join("argv.txt")).unwrap().lines().map(str::to_string).collect()
}

fn recorded_call_argv(root: &Path, call: usize) -> Vec<String> {
  fs::read_to_string(root.join(format!("call-{call}-argv.txt")))
    .unwrap()
    .lines()
    .map(str::to_string)
    .collect()
}

/// The fake-program helper of `charliebot-agents`.
fn fake_program_bin() -> PathBuf {
  charliebot_shell_harness::built_binary("fake_program")
}

/// One turn run through the agent runner: what the runner returned, the events it emitted before it returned, and
/// the pid of the process it spawned.
struct TurnRun {
  result: anyhow::Result<RunOutcome>,
  events: Vec<Value>,
  pid: Option<u32>,
}

fn session_run_dir(root: &Path, run_id: &str) -> PathBuf {
  root.join("sessions/synthetic-session/data/runs").join(run_id)
}

/// The backend a test run launches: the fake `devin` of `root` and a user config the per-launch config extends.
fn test_backend(root: &Path, launch: LaunchArgs) -> DevinBackend {
  let devin_bin = root.join("devin").display().to_string();
  let user_config = root.join("home/.config/devin/config.json");
  fs::create_dir_all(user_config.parent().unwrap()).unwrap();
  fs::write(&user_config, "{}\n").unwrap();
  let mut backend = DevinBackend::from_launch(devin_bin, "swe-2-test", None, launch).unwrap();
  backend.user_config = Ok(user_config);
  backend.session_database = Ok(root.join("devin-sessions.db"));
  backend
}

async fn run_turn(root: &Path, launch: LaunchArgs, cgroup_config: SessionCgroupConfig) -> TurnRun {
  run_turn_backend(root, test_backend(root, launch.clone()), launch, cgroup_config).await
}

async fn run_turn_backend(
  root: &Path,
  backend: DevinBackend,
  launch: LaunchArgs,
  cgroup_config: SessionCgroupConfig,
) -> TurnRun {
  let runner =
    AgentRunner::new("devin", Box::new(CliBackend::new(backend, launch.log_dir.clone())), launch);
  let mut request = RunRequest::new(
    "Pick the number in number.txt.".into(),
    root.to_path_buf(),
    AgentBaseEnvironment {
      values: charliebot_agents::gh_wrapper::stub_environment(root, "/bin:/usr/bin"),
    },
    cgroup_config,
    Arc::new(RuntimeHooks::new()),
  );
  // The supervisor is the helper binary. It runs the backend's `devin` path as the child it supervises.
  request.final_stdout_supervisor = Some(fake_program_bin());
  let pid_slot = Arc::new(Mutex::new(None));
  let recorded_pid = pid_slot.clone();
  request.on_spawn = Some(Arc::new(move |identity| {
    let recorded_pid = recorded_pid.clone();
    Box::pin(async move {
      *recorded_pid.lock().unwrap() = Some(identity.pid);
      Ok(())
    })
  }));
  let seen = Arc::new(Mutex::new(Vec::new()));
  let events = seen.clone();
  // The `gate` fixture holds its turn until this marker appears, so the marker proves the call reached the host while
  // the agent still ran.
  let tool_seen = root.join("tool-seen");
  request.on_event = Arc::new(move |event| {
    let events = events.clone();
    let tool_seen = tool_seen.clone();
    Box::pin(async move {
      if event["type"] == event_types::TOOL_USE {
        fs::write(&tool_seen, "").expect("the tool-seen marker is writable");
      }
      events.lock().unwrap().push(event);
      Ok(())
    })
  });
  let result = runner.run(request).await;
  let events = seen.lock().unwrap().clone();
  let pid = *pid_slot.lock().unwrap();
  TurnRun { result, events, pid }
}

#[test]
fn the_turn_runs_devin_acp_with_the_config_before_the_subcommand() {
  let config = Path::new("/synthetic/logs/devin_config.json");
  assert_eq!(
    backend(launch(None, None)).argv(config),
    [
      "/synthetic/bin/devin",
      "--config",
      "/synthetic/logs/devin_config.json",
      "acp",
      "--process-model=in-process",
      "--model=swe-2-test",
    ]
  );
  // The configured flags append after the model.
  let mut flagged = launch(None, None);
  flagged.extra_flags = vec!["--extra-flag".to_string()];
  assert_eq!(backend(flagged).argv(config).last().unwrap(), "--extra-flag");
  // A resume binds no argv flag: the handshake's `session/load` carries the held session id.
  let resumed = backend(launch(None, Some(SESSION_ID))).argv(config);
  assert!(!resumed.iter().any(|arg| arg.contains("resume") || arg.contains(SESSION_ID)));
}

#[test]
fn a_capture_keeps_the_print_argv_with_its_prompt_export_and_resume() {
  let prompt = Path::new("/synthetic/logs/devin_prompt.md");
  let export = Path::new("/synthetic/logs/devin_export.json");
  let config = Path::new("/synthetic/logs/devin_config.json");
  let mut captured = backend(launch(None, Some(SESSION_ID)));
  captured.capture = true;
  assert_eq!(
    captured.print_argv(prompt, export, config),
    [
      "/synthetic/bin/devin",
      "--prompt-file=/synthetic/logs/devin_prompt.md",
      "--permission-mode=dangerous",
      "--respect-workspace-trust",
      "false",
      "--model=swe-2-test",
      "--config=/synthetic/logs/devin_config.json",
      "--resume=devin-session-7f3a",
      "--export=/synthetic/logs/devin_export.json",
      "--print",
    ]
  );
  let mut fresh = backend(launch(None, None));
  fresh.capture = true;
  let argv = fresh.print_argv(prompt, export, config);
  assert!(!argv.iter().any(|arg| arg.starts_with("--resume=")));
  assert_eq!(argv.last().unwrap(), "--print");
}

#[test]
fn a_data_home_sets_the_process_env_and_the_session_store_of_its_login() {
  let data_home = PathBuf::from("/synthetic/devin-login");
  let login = DevinBackend::from_launch(
    "/synthetic/bin/devin".to_string(),
    "swe-2-test",
    Some(data_home.clone()),
    launch(None, None),
  )
  .unwrap();
  assert_eq!(
    CliDriver::child_env(&login, Env::new()).unwrap(),
    Env::from([("XDG_DATA_HOME".to_string(), "/synthetic/devin-login".to_string())])
  );
  assert_eq!(login.session_database.as_ref().unwrap(), &data_home.join("devin/cli/sessions.db"));

  let host_login = backend(launch(None, None));
  assert!(CliDriver::child_env(&host_login, Env::new()).unwrap().is_empty());
}

#[test]
fn retry_after_reads_only_marked_devin_resets() {
  let incident = r#"devin exited 1: Error: Agent error: Reached free model rate limit. Upgrade to Max for higher limits, or switch to a different model. Your limit will reset in 22 seconds (at 01:19 UTC).: {
  "cognition.ai/errorKind": "unavailable",
  "cognition.ai/retryable": true
}"#;
  assert_eq!(retry_after_error(incident).map(|retry| retry.after), Some(Duration::from_secs(22)));
  assert_eq!(retry_after_error(r#"Reached free model rate limit. reset in 22 seconds."#), None);
  assert_eq!(
    retry_after_error(r#"{"cognition.ai/retryable": true} Reached free model rate limit."#),
    None
  );
  assert_eq!(
    retry_after_error(r#"{"cognition.ai/retryable": true} reset in 600 seconds."#)
      .map(|retry| retry.after),
    Some(Duration::from_secs(600))
  );
}

/// The message of the error event one Devin-shaped `session/prompt` error response produces: the live probe showed
/// Devin carries `cognition.ai/retryable` in JSON-RPC `error.data`, which the codec must keep in the event.
fn acp_error_message(data: Option<Value>) -> String {
  let session: SharedSession = Arc::new(Mutex::new(Some("session-1".to_string())));
  let mut codec = AcpCodec::with_dialect(session, Some(Box::new(DevinDialect::new())));
  codec.observe(&json!({"jsonrpc": "2.0", "id": 2, "result": {"sessionId": "session-1"}})).unwrap();
  codec.encode_prompt("run the turn").unwrap();
  let mut error = json!({
    "code": -32000,
    "message": "Reached a daily limit. Your limit will reset in 22 seconds (at 01:19 UTC).",
  });
  if let Some(data) = data {
    error["data"] = data;
  }
  let observed = codec.observe(&json!({"jsonrpc": "2.0", "id": 4, "error": error})).unwrap();
  observed
    .events
    .iter()
    .find(|event| event["type"] == event_types::ERROR)
    .and_then(|event| event["message"].as_str())
    .unwrap()
    .to_string()
}

#[test]
fn an_acp_quota_error_event_keeps_the_retryable_data_for_retry_after() {
  let marked = acp_error_message(Some(json!({
    "cognition.ai/errorKind": "unavailable",
    "cognition.ai/retryable": true
  })));
  assert_eq!(retry_after_error(&marked).map(|retry| retry.after), Some(Duration::from_secs(22)));

  let unmarked = acp_error_message(Some(json!({
    "cognition.ai/errorKind": "unavailable",
    "cognition.ai/retryable": false
  })));
  assert_eq!(retry_after_error(&unmarked).map(|retry| retry.after), None);

  let bare = acp_error_message(None);
  assert_eq!(retry_after_error(&bare).map(|retry| retry.after), None);
}

#[test]
fn the_daily_reset_keeps_its_absolute_time_separate_from_the_wait_duration() {
  use time::format_description::well_known::Rfc3339;

  let now = OffsetDateTime::parse("2026-11-07T08:19:00Z", &Rfc3339).unwrap();
  let incident = r#"Your limit will reset in 15 hours 42 minutes (at Nov 8 00:01 UTC).: {
  "cognition.ai/errorKind": "unavailable",
  "cognition.ai/retryable": true
}"#;

  let retry = retry_after_error_at(incident, now, false).unwrap();

  assert_eq!(retry.after, Duration::from_secs(15 * 60 * 60 + 42 * 60));
  assert_eq!(
    UtcDateTime::from(retry.resets_at),
    UtcDateTime::parse("2026-11-08T00:01:00Z").unwrap()
  );
}

#[test]
fn an_acp_turn_writes_the_config_and_frames_the_prompt_for_stdin() {
  let root = tempfile::tempdir().unwrap();
  let run_dir = session_run_dir(root.path(), "run-1");
  fs::create_dir_all(&run_dir).unwrap();
  let config_file = root.path().join("sessions/synthetic-session/devin_config.json");

  let mut instructed = backend(LaunchArgs {
    instructions_content: Some("Build stuff.".to_string()),
    ..Default::default()
  });
  let user_config = root.path().join("user_devin_config.json");
  instructed.user_config = Ok(user_config.clone());
  instructed.session_database = Ok(root.path().join("devin-sessions.db"));
  let argv = CliDriver::command(&instructed, "do the work", Some(&run_dir)).unwrap();
  let config_arg = config_file.display().to_string();
  assert_eq!(
    argv,
    [
      "/synthetic/bin/devin",
      "--config",
      config_arg.as_str(),
      "acp",
      "--process-model=in-process",
      "--model=swe-2-test",
    ]
  );
  assert!(
    !run_dir.join(PROMPT_FILE_NAME).exists(),
    "an ACP turn's prompt is a session/prompt request, not a file"
  );
  let written: Value = serde_json::from_str(&fs::read_to_string(&config_file).unwrap()).unwrap();
  assert!(written["hooks"]["PreToolUse"].is_array(), "the per-launch config carries the hooks");
  assert_eq!(
    CliDriver::stdin_prompt(&instructed, "do the work").unwrap(),
    frame_system_prompt("Build stuff.", "do the work")
  );

  let mut plain = backend(launch(None, None));
  plain.user_config = Ok(user_config);
  CliDriver::command(&plain, "just the message", Some(&run_dir)).unwrap();
  assert_eq!(CliDriver::stdin_prompt(&plain, "just the message").unwrap(), "just the message");
}

#[test]
fn a_manager_turn_frames_the_preamble_rule_after_its_instructions_and_a_worker_run_does_not() {
  let manager = backend(LaunchArgs {
    instructions_content: Some("Build stuff.".to_string()),
    manager_turn: true,
    ..Default::default()
  });
  assert_eq!(
    CliDriver::stdin_prompt(&manager, "do the work").unwrap(),
    frame_system_prompt(&format!("Build stuff.\n\n{}", preamble::PREAMBLE_RULE), "do the work")
  );

  let bare_manager = backend(LaunchArgs { manager_turn: true, ..Default::default() });
  assert_eq!(
    CliDriver::stdin_prompt(&bare_manager, "do the work").unwrap(),
    frame_system_prompt(preamble::PREAMBLE_RULE, "do the work")
  );

  let worker = backend(LaunchArgs {
    instructions_content: Some("Build stuff.".to_string()),
    ..Default::default()
  });
  assert_eq!(
    CliDriver::stdin_prompt(&worker, "do the work").unwrap(),
    frame_system_prompt("Build stuff.", "do the work")
  );
}

#[test]
fn a_captured_turn_writes_the_prompt_file_and_keeps_the_print_argv() {
  let root = tempfile::tempdir().unwrap();
  let run_dir = session_run_dir(root.path(), "run-1");
  fs::create_dir_all(&run_dir).unwrap();
  mark_capture(&run_dir);
  let prompt_file = run_dir.join(PROMPT_FILE_NAME);
  let captured = backend(launch(Some(&run_dir), Some(SESSION_ID)));
  assert!(captured.capture, "the capture marker makes the backend a print-mode run");

  let mut instructed = captured;
  instructed.instructions_content = Some("Build stuff.".to_string());
  let user_config = root.path().join("user_devin_config.json");
  instructed.user_config = Ok(user_config);
  instructed.session_database = Ok(root.path().join("devin-sessions.db"));
  let argv = CliDriver::command(&instructed, "do the work", Some(&run_dir)).unwrap();
  assert_eq!(
    fs::read_to_string(&prompt_file).unwrap(),
    frame_system_prompt("Build stuff.", "do the work")
  );
  assert!(argv[1].starts_with("--prompt-file="), "the print argv names the prompt file: {argv:?}");
  assert!(argv.contains(&"--print".to_string()), "the print argv ends in --print: {argv:?}");
  assert!(argv.contains(&"--resume=devin-session-7f3a".to_string()));
  assert_eq!(CliDriver::stdin_prompt(&instructed, "do the work"), None);
  assert_eq!(CliDriver::transport(&instructed), TransportKind::FinalStdout);
  assert!(!CliDriver::input_is_fifo(&instructed));
  assert!(CliDriver::midturn_state(&instructed).is_none());
  assert!(CliDriver::midturn_run_id(&instructed).is_none());
  assert!(CliDriver::on_event(&instructed, &json!({"type": "result"})).is_none());
}

#[test]
fn an_acp_turn_takes_fifo_input_and_the_midturn_state() {
  let root = tempfile::tempdir().unwrap();
  let run_dir = session_run_dir(root.path(), "run-1");
  let mut args = launch(Some(&run_dir), None);
  args.backend_kwargs.insert(RUN_ID_KWARG.to_string(), json!("run-1"));
  let acp = backend(args);
  assert!(!acp.capture);
  assert_eq!(CliDriver::transport(&acp), TransportKind::RawLog);
  assert!(CliDriver::input_is_fifo(&acp));
  assert_eq!(CliDriver::midturn_run_id(&acp).as_deref(), Some("run-1"));
  assert!(CliDriver::midturn_state(&acp).is_some());
  assert!(CliDriver::on_event(&acp, &json!({"type": "result"})).is_some());
  let stdin = Box::new(tokio::io::sink()) as Box<dyn AsyncWrite + Send + Unpin>;
  let exited: ExitedProbe = Arc::new(|| false);
  assert!(
    CliDriver::write_stdin_prompt(&acp, stdin, exited, "prompt", Path::new("/tmp"), Some(&run_dir))
      .is_some(),
    "an ACP turn writes its handshake and prompt on stdin"
  );
}

#[ignore = "integration"]
#[tokio::test]
async fn a_captured_print_turn_runs_devin_in_print_mode_and_emits_the_export_events() {
  let root = tempfile::tempdir().unwrap();
  stage_devin(root.path(), &[("export.json", FIXTURE), ("answer.txt", "The number is 41.\n")]);
  let logs = session_run_dir(root.path(), "run-1");
  mark_capture(&logs);
  let run = run_turn(root.path(), launch(Some(&logs), None), SessionCgroupConfig::disabled()).await;
  assert_eq!(run.result.unwrap().exit_code, Some(0));

  let logs_text = logs.display();
  let config_file = root.path().join("sessions/synthetic-session/devin_config.json");
  assert_eq!(
    recorded_argv(root.path()),
    [
      format!("--prompt-file={logs_text}/devin_prompt.md"),
      "--permission-mode=dangerous".to_string(),
      "--respect-workspace-trust".to_string(),
      "false".to_string(),
      "--model=swe-2-test".to_string(),
      format!("--config={}", config_file.display()),
      format!("--export={logs_text}/devin_export.json"),
      "--print".to_string(),
    ]
  );
  assert_eq!(run.events, export::turn_events(FIXTURE, ANSWER).unwrap());
}

#[ignore = "integration"]
#[tokio::test]
async fn a_resumed_turn_passes_the_native_session_id() {
  let root = tempfile::tempdir().unwrap();
  stage_devin(root.path(), &[("export.json", FIXTURE), ("answer.txt", ANSWER)]);
  let logs = session_run_dir(root.path(), "run-1");
  mark_capture(&logs);
  run_turn(root.path(), launch(Some(&logs), Some(SESSION_ID)), SessionCgroupConfig::disabled())
    .await
    .result
    .unwrap();
  assert!(recorded_argv(root.path()).contains(&format!("--resume={SESSION_ID}")));
}

#[ignore = "integration"]
#[tokio::test]
async fn a_missing_export_fails_the_turn_and_names_its_path() {
  let root = tempfile::tempdir().unwrap();
  stage_devin(root.path(), &[("answer.txt", ANSWER)]);
  let logs = session_run_dir(root.path(), "run-1");
  mark_capture(&logs);
  let run = run_turn(root.path(), launch(Some(&logs), None), SessionCgroupConfig::disabled()).await;
  let error = run.result.unwrap_err().to_string();
  let export_path = logs.join(EXPORT_FILE_NAME);
  assert!(
    error.contains(&export_path.display().to_string()),
    "the error names the export path: {error}"
  );
  assert_eq!(run.events.len(), 1);
  assert_eq!(run.events[0]["type"], "error");
}

#[ignore = "integration"]
#[tokio::test]
async fn an_export_without_a_session_id_fails_the_turn() {
  let root = tempfile::tempdir().unwrap();
  let without_session = FIXTURE.replace("\"session_id\": \"devin-session-7f3a\",", "");
  stage_devin(root.path(), &[("export.json", without_session.as_str()), ("answer.txt", ANSWER)]);
  let logs = session_run_dir(root.path(), "run-1");
  mark_capture(&logs);
  let run = run_turn(root.path(), launch(Some(&logs), None), SessionCgroupConfig::disabled()).await;
  let error = run.result.unwrap_err().to_string();
  assert!(
    error.contains("devin export has no session_id"),
    "the error names the missing field: {error}"
  );
}

#[ignore = "integration"]
#[tokio::test]
async fn an_export_without_a_user_step_fails_the_turn_and_names_the_file() {
  let root = tempfile::tempdir().unwrap();
  let without_user = FIXTURE.replace("\"source\": \"user\"", "\"source\": \"system\"");
  stage_devin(root.path(), &[("export.json", without_user.as_str()), ("answer.txt", ANSWER)]);
  let logs = session_run_dir(root.path(), "run-1");
  mark_capture(&logs);
  let run = run_turn(root.path(), launch(Some(&logs), None), SessionCgroupConfig::disabled()).await;
  let error = run.result.unwrap_err().to_string();
  assert!(
    error.contains("devin export has no user step and no compaction summary"),
    "the error names the cause: {error}"
  );
  let export_path = logs.join(EXPORT_FILE_NAME);
  assert!(
    error.contains(&export_path.display().to_string()),
    "the error names the export path: {error}"
  );
}

#[ignore = "integration"]
#[tokio::test]
async fn a_current_turn_agent_step_without_metrics_fails_the_turn_and_names_the_file() {
  let root = tempfile::tempdir().unwrap();
  let mut export: Value = serde_json::from_str(FIXTURE).unwrap();
  let last_step = export["steps"].as_array_mut().unwrap().last_mut().unwrap();
  last_step.as_object_mut().unwrap().remove("metrics");
  let without_metrics = export.to_string();
  stage_devin(root.path(), &[("export.json", without_metrics.as_str()), ("answer.txt", ANSWER)]);
  let logs = session_run_dir(root.path(), "run-1");
  mark_capture(&logs);
  let run = run_turn(root.path(), launch(Some(&logs), None), SessionCgroupConfig::disabled()).await;
  let error = run.result.unwrap_err().to_string();
  assert!(
    error.contains("an agent step without metrics"),
    "the error names the missing metrics: {error}"
  );
  let export_path = logs.join(EXPORT_FILE_NAME);
  assert!(
    error.contains(&export_path.display().to_string()),
    "the error names the export path: {error}"
  );
}

#[ignore = "integration"]
#[tokio::test]
async fn a_nonzero_exit_fails_the_turn_with_devins_stderr() {
  let root = tempfile::tempdir().unwrap();
  stage_devin(
    root.path(),
    &[("stderr.txt", "Error: Usage limit reached. Try again later.\n"), ("exit_code", "1")],
  );
  let logs = session_run_dir(root.path(), "run-1");
  mark_capture(&logs);
  let run = run_turn(root.path(), launch(Some(&logs), None), SessionCgroupConfig::disabled()).await;
  assert_eq!(run.result.unwrap().exit_code, Some(1));
  assert_eq!(run.events.len(), 1);
  assert_eq!(run.events[0]["type"], "error");
  assert_eq!(
    run.events[0]["message"],
    "devin exited 1: Error: Usage limit reached. Try again later."
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn the_fake_devin_returns_staged_responses_and_records_each_argv() {
  let root = tempfile::tempdir().unwrap();
  let responses = root.path().join("responses");
  let first = responses.join("1");
  let second = responses.join("2");
  fs::create_dir_all(&first).unwrap();
  fs::create_dir_all(&second).unwrap();
  fs::write(first.join("stderr.txt"), "rate limit\n").unwrap();
  fs::write(first.join("exit_code"), "1").unwrap();
  fs::write(second.join("export.json"), FIXTURE).unwrap();
  fs::write(second.join("answer.txt"), ANSWER).unwrap();
  stage_devin(root.path(), &[]);
  let logs = session_run_dir(root.path(), "run-1");
  mark_capture(&logs);

  let first_run =
    run_turn(root.path(), launch(Some(&logs), None), SessionCgroupConfig::disabled()).await;
  assert_eq!(first_run.result.unwrap().exit_code, Some(1));
  let second_run =
    run_turn(root.path(), launch(Some(&logs), Some(SESSION_ID)), SessionCgroupConfig::disabled())
      .await;
  assert_eq!(second_run.result.unwrap().exit_code, Some(0));

  assert_eq!(
    recorded_call_argv(root.path(), 1).iter().filter(|arg| arg.starts_with("--resume=")).count(),
    0
  );
  assert!(recorded_call_argv(root.path(), 2).contains(&format!("--resume={SESSION_ID}")));
  assert!(recorded_argv(root.path()).contains(&format!("--resume={SESSION_ID}")));
}

#[ignore = "integration"]
#[tokio::test]
async fn a_devin_launch_joins_the_session_cgroup_of_its_session() {
  use_fake_cgroup_hierarchy();
  let root = tempfile::tempdir().unwrap();
  stage_devin(root.path(), &[("export.json", FIXTURE), ("answer.txt", ANSWER)]);
  let base = root.path().join("user@1001.service");
  let slice = user_slice_dir(&base, AGENTS_SLICE);
  fs::create_dir_all(&slice).unwrap();
  fs::write(slice.join("cgroup.subtree_control"), "").unwrap();
  let session_cgroup = slice.join("charliebot-sess-devincgr");
  fs::create_dir_all(&session_cgroup).unwrap();
  for name in [
    "cgroup.procs",
    "cgroup.threads",
    "cgroup.subtree_control",
    "memory.max",
    "memory.swap.max",
    "pids.max",
  ] {
    fs::write(session_cgroup.join(name), "").unwrap();
  }
  let config = SessionCgroupConfig {
    base_dir: base,
    memory_max_mb: 64,
    swap_max_mb: 0,
    tasks_max: 0,
    enable_cpu_weight: false,
    enable_io_weight: false,
  };
  let cgroup_launch = LaunchArgs {
    log_dir: Some(session_run_dir(root.path(), "run-1")),
    cgroup_session_id: Some("devincgr-session".to_string()),
    ..Default::default()
  };
  mark_capture(cgroup_launch.log_dir.as_deref().unwrap());
  let run = run_turn(root.path(), cgroup_launch, config).await;
  run.result.unwrap();
  let pid = run.pid.expect("the spawn recorded the spawned process");
  assert_eq!(
    fs::read_to_string(session_cgroup.join("cgroup.procs")).unwrap().trim(),
    pid.to_string()
  );
}

#[test]
fn a_recovered_capture_finishes_from_the_directory_it_was_launched_with() {
  let root = tempfile::tempdir().unwrap();
  mark_capture(root.path());
  fs::write(root.path().join(EXPORT_FILE_NAME), FIXTURE).unwrap();
  fs::write(root.path().join(charliebot_store::run_records::STDOUT_LOG_NAME), ANSWER).unwrap();
  fs::write(root.path().join(charliebot_store::run_records::STDERR_LOG_NAME), "").unwrap();
  let mut recovered = cli(launch(Some(root.path()), None));
  let outcome = final_stdout::materialize(&mut recovered, root.path(), Some(0)).unwrap();
  assert_eq!(outcome.guard_error, None);
  assert_eq!(outcome.events, export::turn_events(FIXTURE, ANSWER).unwrap());
}

/// The request lines the fake `devin acp` recorded, in order.
fn recorded_requests(root: &Path) -> String {
  fs::read_to_string(root.join("requests.log")).unwrap_or_default()
}

/// The `session/prompt` requests the fake `devin acp` recorded, in order.
fn recorded_prompts(root: &Path) -> Vec<Value> {
  recorded_requests(root)
    .lines()
    .map(|line| serde_json::from_str::<Value>(line).unwrap())
    .filter(|request| request["method"] == "session/prompt")
    .collect()
}

/// The events of one type in a run's stream.
fn events_of<'a>(events: &'a [Value], kind: &str) -> Vec<&'a Value> {
  events.iter().filter(|event| event["type"] == kind).collect()
}

#[ignore = "integration"]
#[tokio::test]
async fn an_acp_turn_runs_devin_acp_and_streams_its_events() {
  let root = tempfile::tempdir().unwrap();
  stage_devin_acp(root.path(), &[]);
  let logs = session_run_dir(root.path(), "run-1");
  let run = run_turn(root.path(), launch(Some(&logs), None), SessionCgroupConfig::disabled()).await;
  assert_eq!(run.result.unwrap().exit_code, Some(0));

  // The argv is the ACP command: no print flags.
  let argv = recorded_argv(root.path());
  assert!(argv.iter().any(|arg| arg == "acp"), "{argv:?}");
  assert!(argv.iter().any(|arg| arg == "--process-model=in-process"), "{argv:?}");
  assert!(argv.iter().any(|arg| arg == "--model=swe-2-test"), "{argv:?}");
  for flag in ["--print", "--export", "--prompt-file", "--resume", "--permission-mode"] {
    assert!(!argv.iter().any(|arg| arg.starts_with(flag)), "{flag} in {argv:?}");
  }

  // The handshake ran initialize, session/new, the bypass config option, then the prompt.
  let requests = recorded_requests(root.path());
  for needle in [
    "\"method\":\"initialize\"",
    "\"method\":\"session/new\"",
    "\"method\":\"session/set_config_option\"",
    "\"method\":\"session/prompt\"",
  ] {
    assert!(requests.contains(needle), "{needle} missing from {requests}");
  }
  assert!(requests.contains("\"configId\":\"mode\""), "{requests}");
  assert!(requests.contains("\"value\":\"bypass\""), "{requests}");
  let order = [
    "\"method\":\"initialize\"",
    "\"method\":\"session/new\"",
    "\"method\":\"session/set_config_option\"",
    "\"method\":\"session/prompt\"",
  ]
  .map(|needle| requests.find(needle).unwrap());
  assert!(order.windows(2).all(|pair| pair[0] < pair[1]), "{requests}");

  // The streamed events: the session attach, the flat tool pair, and the result with the golden usage.
  let attached = events_of(&run.events, event_types::SESSION_ATTACHED);
  assert_eq!(attached.len(), 1, "{:?}", run.events);
  assert_eq!(attached[0]["session_id"], "devin-acp-1");
  let tool_use = events_of(&run.events, event_types::TOOL_USE);
  assert_eq!(tool_use.len(), 1, "{:?}", run.events);
  assert_eq!(tool_use[0]["id"], "call-4");
  assert_eq!(tool_use[0]["name"], "exec");
  assert_eq!(tool_use[0]["input"]["command"], "ls");
  let tool_result = events_of(&run.events, event_types::TOOL_RESULT);
  assert_eq!(tool_result.len(), 1, "{:?}", run.events);
  assert_eq!(tool_result[0][event_types::TOOL_USE_ID], "call-4");
  assert_eq!(tool_result[0]["content"], "tool-out");
  assert_eq!(tool_result[0][event_types::IS_ERROR], false);

  let results = events_of(&run.events, event_types::RESULT);
  assert_eq!(results.len(), 1, "{:?}", run.events);
  let usage = &results[0]["usage"];
  assert_eq!(usage[event_types::USAGE_INPUT_TOKENS], 29797, "{results:?}");
  assert_eq!(usage[event_types::USAGE_OUTPUT_TOKENS], 207, "{results:?}");
  assert_eq!(usage[event_types::USAGE_CACHE_READ_INPUT_TOKENS], 21376, "{results:?}");
  // "The answer is " is narration before the tool call, so the result is the answer after it.
  assert_eq!(results[0]["result"], "DONE");
}

#[ignore = "integration"]
#[tokio::test]
async fn an_acp_turn_projects_its_tool_call_while_the_agent_still_runs() {
  let root = tempfile::tempdir().unwrap();
  // `gate` holds the agent after its tool call until the host has projected that call.
  stage_devin_acp(root.path(), &[("gate", "")]);
  let logs = session_run_dir(root.path(), "run-1");
  let run = run_turn(root.path(), launch(Some(&logs), None), SessionCgroupConfig::disabled()).await;
  assert_eq!(run.result.unwrap().exit_code, Some(0));
  let gate = fs::read_to_string(root.path().join("gate-result")).unwrap();
  assert_eq!(
    gate.trim(),
    "projected",
    "the tool call reached the host only after the agent exited"
  );
}

#[ignore = "integration"]
#[tokio::test]
async fn an_acp_resume_loads_the_held_session_and_drops_the_replayed_history() {
  let root = tempfile::tempdir().unwrap();
  stage_devin_acp(root.path(), &[]);
  let logs = session_run_dir(root.path(), "run-1");
  let run = run_turn(
    root.path(),
    launch(Some(&logs), Some("held-session")),
    SessionCgroupConfig::disabled(),
  )
  .await;
  assert_eq!(run.result.unwrap().exit_code, Some(0));

  // The handshake's session step is session/load of the held id.
  let requests = recorded_requests(root.path());
  assert!(requests.contains("\"method\":\"session/load\""), "{requests}");
  assert!(requests.contains("\"sessionId\":\"held-session\""), "{requests}");

  // The replayed history the load emitted is not this turn's output.
  assert!(
    run.events.iter().all(|event| !event.to_string().contains("REPLAYED")),
    "{:?}",
    run.events
  );
  assert!(
    events_of(&run.events, event_types::TOOL_USE).iter().all(|event| event["id"] != "replayed-1"),
    "{:?}",
    run.events
  );
  // The live load answer names no session id, so the held id is the session this turn attaches to, and the
  // bypass step and the turn itself run on it.
  assert!(requests.contains("\"configId\":\"mode\""), "{requests}");
  let attached = events_of(&run.events, event_types::SESSION_ATTACHED);
  assert_eq!(attached.len(), 1, "{:?}", run.events);
  assert_eq!(attached[0]["session_id"], "held-session");
  assert_eq!(events_of(&run.events, event_types::TOOL_USE).len(), 1, "{:?}", run.events);
  assert_eq!(events_of(&run.events, event_types::RESULT).len(), 1, "{:?}", run.events);
}

#[ignore = "integration"]
#[tokio::test]
async fn acp_mid_turn_input_joins_the_turn_as_its_own_prompt() {
  let root = tempfile::tempdir().unwrap();
  // `hold` keeps the first session/prompt unanswered until a second one arrives.
  stage_devin_acp(root.path(), &[("hold", "")]);
  let logs = session_run_dir(root.path(), "run-1");
  let launch = launch(Some(&logs), None);
  let backend = test_backend(root.path(), launch.clone());
  let midturn = CliDriver::midturn_state(&backend).expect("an ACP backend has mid-turn state");
  let run_fut = run_turn_backend(root.path(), backend, launch, SessionCgroupConfig::disabled());
  let (run, offered) =
    tokio::join!(run_fut, midturn.offer(vec![("in-1".to_string(), "and also this".to_string())]));
  assert_eq!(offered.unwrap(), vec!["in-1".to_string()]);
  let run = run;
  assert_eq!(run.result.unwrap().exit_code, Some(0));

  // Two session/prompt requests went out: the initial one and the offered input.
  let prompts = recorded_requests(root.path()).matches("\"method\":\"session/prompt\"").count();
  assert_eq!(prompts, 2, "{}", recorded_requests(root.path()));
  // The second prompt's updates stream like the first's; its usage counts once.
  let tool_use = events_of(&run.events, event_types::TOOL_USE);
  assert_eq!(tool_use.len(), 1, "{:?}", run.events);
  assert_eq!(tool_use[0]["id"], "call-5");
  let results = events_of(&run.events, event_types::RESULT);
  assert_eq!(results.len(), 1, "{:?}", run.events);
  let usage = &results[0]["usage"];
  assert_eq!(usage[event_types::USAGE_INPUT_TOKENS], 29797, "{results:?}");
  assert_eq!(usage[event_types::USAGE_OUTPUT_TOKENS], 207, "{results:?}");
  // "The answer is " is narration before the tool call, so the result is the answer after it.
  assert_eq!(results[0]["result"], "DONE");
}

#[ignore = "integration"]
#[tokio::test]
async fn a_refused_acp_prompt_fails_the_turn_with_the_agent_error() {
  let root = tempfile::tempdir().unwrap();
  stage_devin_acp(root.path(), &[("reject", "")]);
  let logs = session_run_dir(root.path(), "run-1");
  let run = run_turn(root.path(), launch(Some(&logs), None), SessionCgroupConfig::disabled()).await;
  assert_eq!(run.result.unwrap().exit_code, Some(1));
  assert!(run.events.iter().any(|event| event["type"] == event_types::ERROR), "{:?}", run.events);
  let results = events_of(&run.events, event_types::RESULT);
  assert_eq!(results.len(), 1, "{:?}", run.events);
  assert_eq!(results[0][event_types::IS_ERROR], true);
  assert_eq!(recorded_prompts(root.path()).len(), 1, "{}", recorded_requests(root.path()));
}

#[ignore = "integration"]
#[tokio::test]
async fn an_empty_acp_response_is_continued_once_on_the_same_session() {
  let root = tempfile::tempdir().unwrap();
  stage_devin_acp(root.path(), &[("empty-once", "")]);
  let logs = session_run_dir(root.path(), "run-1");
  // A gated Run logs its writes in the Run directory.
  let mut args = launch(Some(&logs), None);
  args.backend_kwargs.insert(RUN_ID_KWARG.to_string(), json!("run-1"));
  let run = run_turn(root.path(), args, SessionCgroupConfig::disabled()).await;
  assert_eq!(run.result.unwrap().exit_code, Some(0));

  let prompts = recorded_prompts(root.path());
  assert_eq!(prompts.len(), 2, "{}", recorded_requests(root.path()));
  assert_eq!(prompts[1]["params"]["prompt"], json!([{"type": "text", "text": "continue"}]));
  assert_eq!(prompts[1]["params"]["sessionId"], prompts[0]["params"]["sessionId"]);

  assert!(events_of(&run.events, event_types::ERROR).is_empty(), "{:?}", run.events);
  assert!(events_of(&run.events, event_types::INPUT_DELIVERED).is_empty(), "{:?}", run.events);
  assert!(run.events.iter().any(|event| event.to_string().contains("before-empty")));
  assert_eq!(events_of(&run.events, event_types::TOOL_USE).len(), 1, "{:?}", run.events);
  let results = events_of(&run.events, event_types::RESULT);
  assert_eq!(results.len(), 1, "{:?}", run.events);
  assert_eq!(results[0][event_types::IS_ERROR], Value::Null);
  assert_eq!(results[0]["result"], "DONE");
  let usage = &results[0]["usage"];
  assert_eq!(usage[event_types::USAGE_INPUT_TOKENS], 29897, "{results:?}");
  assert_eq!(usage[event_types::USAGE_OUTPUT_TOKENS], 217, "{results:?}");
}

#[ignore = "integration"]
#[tokio::test]
async fn a_repeated_empty_acp_response_fails_the_turn_without_a_third_prompt() {
  let root = tempfile::tempdir().unwrap();
  stage_devin_acp(root.path(), &[("empty-always", "")]);
  let logs = session_run_dir(root.path(), "run-1");
  let mut args = launch(Some(&logs), None);
  args.backend_kwargs.insert(RUN_ID_KWARG.to_string(), json!("run-1"));
  let run = run_turn(root.path(), args, SessionCgroupConfig::disabled()).await;
  assert_eq!(run.result.unwrap().exit_code, Some(1));
  assert_eq!(recorded_prompts(root.path()).len(), 2, "{}", recorded_requests(root.path()));
  assert_eq!(events_of(&run.events, event_types::ERROR).len(), 1, "{:?}", run.events);
  let results = events_of(&run.events, event_types::RESULT);
  assert_eq!(results.len(), 1, "{:?}", run.events);
  assert_eq!(results[0][event_types::IS_ERROR], true);
}

/// A free model's far reset counts as waited out only for a run on its own, so no second wait follows it.
#[test]
fn a_far_reset_counts_as_waited_out_only_for_a_run_on_its_own() {
  let refusal = r#"{"message":"Reached free model rate limit. Your limit will reset in 31 minutes.",
    "data":{"cognition.ai/errorKind":"unavailable","cognition.ai/retryable":true}}"#;
  let now = OffsetDateTime::now_utc();
  for alone in [false, true] {
    assert_eq!(retry_after_error_at(refusal, now, alone).unwrap().waited_in_run, alone);
  }
}

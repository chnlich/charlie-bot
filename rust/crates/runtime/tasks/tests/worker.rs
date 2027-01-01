//! The task-run process manager over scripted `/bin/sh` backends.
//!
//! A scripted backend runs its script as the process of a run, and each build records the launch it was given. A
//! registration is a plain function pointer, so the factory reaches its script queue through a token that rides in the
//! option's type fields. The Claude relay tests hand their account state to the `cc-claude` registration through a
//! thread-local, which the registration reads on the same thread.
//!
//! The reattach test bodies await the boot pass's launch steps inline, and the layout query
//! for those bodies overflows the default depth of 128.

// The test futures in this file exceed rustc's default query depth; without the raised limit rustc stops with "queries
// overflow the depth limit".
#![recursion_limit = "256"]

#[allow(dead_code)]
mod process_guard;

mod fakes;
use charliebot_agents::transport::silence::SilentTurnError;
use charliebot_services::backend::BackendLifecycle;
use charliebot_services::backend::MemberFailure;
use charliebot_services::backend::ReviewImageReads;
use fakes::{DEVIN_HOST, register_test_devin};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
use std::time::Instant;
use tempfile::TempDir;

use anyhow::Context;
use charliebot_agents::cli_base::CliHost;
use charliebot_agents::model_pool;
use charliebot_agents::quota_ledger::LedgerEntry;
use charliebot_agents::slot_selector::SelectionContext;
use charliebot_agents::test_final_stdout;
use charliebot_agents::transport::identity;
use charliebot_backends::drivers::anthropic_compatible;
use charliebot_backends::drivers::charlie_code;
use charliebot_backends::drivers::claude_code;
use charliebot_backends::drivers::claude_code::ClaudeAccounts;
use charliebot_backends::drivers::claude_code::claude_accounts::{self, ClaudeAccountState};
use charliebot_backends::drivers::claude_code::claude_lifecycle::ClaudeCodeLifecycle;
use charliebot_backends::drivers::claude_code::claude_metadata;
use charliebot_backends::drivers::claude_code::claude_pool;
use charliebot_backends::drivers::claude_code::login_dirs;
use charliebot_backends::drivers::codex;
use charliebot_backends::drivers::codex::CodexHost;
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::event_types as ET;
use charliebot_core::home::CHARLIEBOT_HOME_ENV;
use charliebot_core::slot::QuotaBucketKey;
use charliebot_services::HookError;
use charliebot_services::RuntimeHooks;
use charliebot_services::backend::{
  AgentBackend, BackendFactory, BackendTraits, BackendTypeRegistration, Env, Launch, LaunchArgs,
  LaunchRefused, LaunchWatch, ResumeStyle, Translate, TransportKind,
};
use charliebot_services::hooks::FeatureContext;
use charliebot_shell_harness::write_executable;
use charliebot_store::metadata::{
  SessionMetadata, TaskApprover, TaskProfile, TaskSpec, ThreadMetadata, UtcDateTime,
};
use charliebot_store::run_records::{MIDTURN_INPUT_LOG_NAME, RAW_LOG_NAME, RunKind, RunRecord};
use charliebot_store::{CreateTask, TaskCaller};
use charliebot_tasks::recovery::{self, PassCounters};
use charliebot_tasks::task_runtime::TaskRuntime;
use charliebot_tasks::test_support::recovery_support::{LogCapture, settle_until, synthetic_run};
use charliebot_tasks::worker::{self, QuotaExhaustedError, SpawnedFn, Worker, WorkerSpec};
use futures_util::future::BoxFuture;
use process_guard::ProcessGroupGuard;
use serde_json::{Map, Value, json};
use serde_yaml::Value as YamlValue;
use time::{Duration as TimeDuration, OffsetDateTime};
use {charliebot_backends::drivers::antigravity, charliebot_backends::drivers::gemini};

/// The Claude conversation every relay test resumes.
const CC_ID: &str = "11111111-2222-3333-4444-555555555555";
/// The field of a backend option that names its scripted harness.
const TOKEN_FIELD: &str = "token";
/// How long a script that holds its process open sleeps. A run ends that process before the sleep ends.
const HOLD_SECONDS: u32 = 30;

// ---------------------------------------------------------------------------
// Scripted backends
// ---------------------------------------------------------------------------

/// One build of a scripted backend: the launch it was given.
#[derive(Clone)]
struct Build {
  args: LaunchArgs,
}

/// The scripted processes of one test: the script each build takes, and what each build recorded.
#[derive(Default)]
struct ScriptRun {
  scripts: Mutex<VecDeque<String>>,
  builds: Mutex<Vec<Build>>,
}

static SCRIPT_RUNS: LazyLock<Mutex<BTreeMap<String, Arc<ScriptRun>>>> =
  LazyLock::new(Mutex::default);
static NEXT_TOKEN: AtomicUsize = AtomicUsize::new(0);

/// The handle of one test's scripted processes. Its token rides on each scripted option.
struct Scripts {
  token: String,
  run: Arc<ScriptRun>,
}

impl Scripts {
  fn new(scripts: Vec<String>) -> Self {
    let token = format!("worker-test-{}", NEXT_TOKEN.fetch_add(1, Ordering::Relaxed));
    let run = Arc::new(ScriptRun { scripts: Mutex::new(scripts.into()), builds: Mutex::default() });
    SCRIPT_RUNS
      .lock()
      .expect("script registry mutex is not poisoned")
      .insert(token.clone(), Arc::clone(&run));
    Self { token, run }
  }

  fn builds(&self) -> Vec<Build> {
    self.run.builds.lock().expect("builds mutex is not poisoned").clone()
  }
}

/// Builds a scripted backend from the script queue its option's token names.
struct ScriptFactory;

impl BackendFactory for ScriptFactory {
  fn build(
    &self,
    option: Option<&BackendOption>,
    _cfg: &CharlieBotConfig,
    launch: LaunchArgs,
  ) -> anyhow::Result<Box<dyn AgentBackend>> {
    let option = option.context("scripted backend requires an option")?;
    let token = option
      .type_fields
      .get(YamlValue::String(TOKEN_FIELD.to_string()))
      .and_then(YamlValue::as_str)
      .context("scripted option has no token")?;
    let run = SCRIPT_RUNS
      .lock()
      .expect("script registry mutex is not poisoned")
      .get(token)
      .cloned()
      .with_context(|| format!("no scripts registered for token {token}"))?;
    Ok(Box::new(ScriptBackend { run, launch }))
  }
}

/// A scripted backend takes its script and records its build when it launches. A backend built only to read its
/// transport and session store launches nothing, so it takes no script.
struct ScriptBackend {
  run: Arc<ScriptRun>,
  launch: LaunchArgs,
}

impl AgentBackend for ScriptBackend {
  fn instructions_target(&self) -> Option<(&'static str, &'static str)> {
    None
  }

  fn prepare_transport(&mut self, _log_dir: &Path) -> anyhow::Result<()> {
    Ok(())
  }

  fn build_command(&self, _prompt: &str) -> anyhow::Result<Vec<String>> {
    let script = self.run.scripts.lock().expect("scripts mutex is not poisoned").pop_front();
    let script = script.context("the scripted backend ran out of scripts")?;
    self
      .run
      .builds
      .lock()
      .expect("builds mutex is not poisoned")
      .push(Build { args: self.launch.clone() });
    Ok(vec!["/bin/sh".to_string(), "-c".to_string(), script])
  }

  fn prepare_env(&self, env: Env) -> anyhow::Result<Env> {
    Ok(env)
  }

  fn stdin_prompt(&self, _prompt: &str) -> Option<String> {
    None
  }

  fn translator(&self) -> Box<dyn Translate> {
    Box::new(IdentityTranslate)
  }

  fn transport(&self) -> TransportKind {
    TransportKind::RawLog
  }
}

/// The scripted events are already in the translated shape, so they pass through unchanged.
struct IdentityTranslate;

impl Translate for IdentityTranslate {
  fn translate(&mut self, raw: Value) -> anyhow::Result<Vec<Value>> {
    Ok(vec![raw])
  }
}

fn scripted_type(
  type_name: &'static str,
  lifecycle: Option<Arc<dyn BackendLifecycle>>,
) -> BackendTypeRegistration {
  BackendTypeRegistration {
    type_name,
    traits: BackendTraits {
      resume: ResumeStyle::CliFlag,
      restart_reattach: true,
      preassigned_session_id: true,
      family_prefix: None,
      manual_compact: true,
      compact_hint: None,
      resume_reloads_instructions: true,
      worker_resume_reloads_instructions: false,
      review_image_reads: ReviewImageReads::None,
    },
    option_model: |_| Ok(()),
    factory: Arc::new(ScriptFactory),
    lifecycle,
    translate_fallback: false,
  }
}

thread_local! {
  /// The Claude account state of the next `cc-claude` registration. The test sets it just before registering, on the
  /// thread that registers.
  static CLAUDE_STATE: RefCell<Option<Arc<ClaudeAccountState>>> = const { RefCell::new(None) };
  /// The `cc-claude` lifecycle that the last registration built. `Setup::new` binds it to the task pool, as the
  /// server's wiring binds the lifecycle to the pool it builds.
  static CLAUDE_LIFECYCLE: RefCell<Option<Arc<ClaudeCodeLifecycle>>> = const { RefCell::new(None) };
}

fn register_scripted_types(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.backend_type(scripted_type("codex", None))?;
  registry.backend_type(scripted_type("cc-anthropic-compatible", None))?;
  registry.backend_type(scripted_type("worker_script", None))
}

fn register_scripted_claude(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  let state = CLAUDE_STATE
    .with(|cell| cell.borrow_mut().take())
    .expect("the test sets the Claude account state before registering");
  let lifecycle = Arc::new(ClaudeCodeLifecycle::with_state(Arc::clone(&state)));
  CLAUDE_LIFECYCLE.with(|cell| *cell.borrow_mut() = Some(Arc::clone(&lifecycle)));
  let lifecycle: Arc<dyn BackendLifecycle> = lifecycle;
  registry.backend_type(scripted_type("cc-claude", Some(lifecycle)))?;
  registry.account_provider("cc-claude", Arc::new(ClaudeAccounts::new(state)))
}

/// A registry of the scripted types, with `cc-claude` driving the given account state.
fn scripted_registry(state: &Arc<ClaudeAccountState>) -> anyhow::Result<RuntimeHooks> {
  CLAUDE_STATE.with(|cell| *cell.borrow_mut() = Some(Arc::clone(state)));
  let mut registry = RuntimeHooks::new();
  charliebot_tasks::test_support::empty_memory::register(&mut registry)
    .expect("the memory entries reader registers");
  charliebot_agents::model_pool::register(&mut registry)?;
  registry.install_package("test.worker_scripts", register_scripted_types)?;
  registry.install_package("test.worker_claude", register_scripted_claude)?;
  Ok(registry)
}

/// A `/bin/sh` script that prints each event as one JSON line and then runs `tail`.
fn script(events: &[Value], tail: &str) -> String {
  let mut commands = vec![":".to_string()];
  for event in events {
    let line = serde_json::to_string(event).expect("a JSON value serializes");
    // The line sits in single quotes, so each quote in it closes the quoting, writes an escaped quote, and reopens it.
    let quoted = line.replace('\'', r"'\''");
    commands.push(format!("printf '%s\\n' '{quoted}'"));
  }
  commands.push(tail.to_string());
  commands.join("; ")
}

/// A script that prints its events and exits with `code`.
fn exits(events: &[Value], code: i32) -> String {
  script(events, &format!("exit {code}"))
}

/// A script that prints its events and then holds its process open, until the run terminates it.
fn holds(events: &[Value]) -> String {
  script(events, &format!("sleep {HOLD_SECONDS}"))
}

// ---------------------------------------------------------------------------
// Event fixtures
// ---------------------------------------------------------------------------

fn assistant_text(text: &str) -> Value {
  json!({"type": ET::ASSISTANT, "message": {"content": [{"type": "text", "text": text}]}})
}

/// The synthetic assistant message Claude Code writes when a login is lost: the structured API-error fields the relay
/// reads, with a 401 status.
fn lost_login(text: &str) -> Value {
  json!({
    "type": ET::ASSISTANT,
    "message": {"model": "<synthetic>", "content": [{"type": "text", "text": text}]},
    "error": "authentication_failed",
    "is_api_error_message": true,
    "api_error_status": 401,
  })
}

fn user_tool_result() -> Value {
  json!({"type": ET::USER, "message": {"content": [{"type": "tool_result", "tool_use_id": "t1", "content": "ok"}]}})
}

fn result() -> Value {
  json!({"type": ET::RESULT, "subtype": "success", "is_error": false, "result": "done"})
}

/// A rate-limit observation: the five-hour window at `utilization`, resetting three hours from now.
fn rate_limit_info(status: &str, utilization: f64) -> Value {
  let resets_at = (OffsetDateTime::now_utc() + TimeDuration::hours(3)).unix_timestamp();
  json!({
    "status": status,
    "rateLimitType": "five_hour",
    "resetsAt": resets_at,
    "unifiedWindows": {"five_hour": {"utilization": utilization}, "seven_day": {"utilization": 0.3}},
  })
}

fn rate_limit(status: &str, utilization: f64) -> Value {
  json!({"type": ET::RATE_LIMIT_EVENT, "rate_limit_info": rate_limit_info(status, utilization)})
}

/// A rate-limit observation of the five-hour window that resets at `resets_at` (Unix seconds).
fn rate_limit_resetting(status: &str, utilization: f64, resets_at: i64) -> Value {
  json!({
    "type": ET::RATE_LIMIT_EVENT,
    "rate_limit_info": {
      "status": status,
      "rateLimitType": "five_hour",
      "resetsAt": resets_at,
      "unifiedWindows": {"five_hour": {"utilization": utilization}, "seven_day": {"utilization": 0.3}},
    },
  })
}

/// The errored result Claude Code writes when the login is rejected: a 429 with the limit's wording.
fn rejected_result() -> Value {
  json!({
    "type": ET::RESULT,
    "is_error": true,
    "api_error_status": 429,
    "result": "You've hit your 5-hour limit \u{b7} resets 3:50am (America/Los_Angeles)",
  })
}

/// The errored result Claude Code writes when the login's token is revoked: a 401 with the authentication text.
fn auth_failed_result() -> Value {
  json!({
    "type": ET::RESULT,
    "is_error": true,
    "api_error_status": 401,
    "result": "Failed to authenticate: OAuth token revoked.",
  })
}

/// The errored result of a temporary backend failure: a 529 overload with its text.
fn overloaded_result() -> Value {
  json!({"type": ET::RESULT, "is_error": true, "api_error_status": 529, "result": "Internal server error"})
}

// ---------------------------------------------------------------------------
// Directories and configuration
// ---------------------------------------------------------------------------

/// One test's directories: the charliebot home, the run's working and data directories, and the Claude config dirs.
struct Root {
  dir: TempDir,
}

impl Root {
  fn new() -> anyhow::Result<Self> {
    let root = Self { dir: tempfile::tempdir()? };
    fs::create_dir_all(root.work())?;
    fs::create_dir_all(root.events_log().parent().unwrap())?;
    Ok(root)
  }

  fn path(&self) -> &Path {
    self.dir.path()
  }

  fn home(&self) -> PathBuf {
    self.path().join("home")
  }

  fn work(&self) -> PathBuf {
    self.path().join("work")
  }

  fn events_log(&self) -> PathBuf {
    self.home().join("sessions/s1/data/runs/t1/events.jsonl")
  }

  /// The run directory the worker writes its files in: the events log's directory.
  fn data_dir(&self) -> PathBuf {
    self.events_log().parent().unwrap().to_path_buf()
  }

  fn claude(&self, label: &str) -> PathBuf {
    self.path().join(format!("claude-{label}"))
  }
}

/// Writes the Claude OAuth credentials that mark a pool account's login present.
fn plant_credentials(config_dir: &Path) -> anyhow::Result<()> {
  fs::create_dir_all(config_dir)?;
  let credentials = json!({"claudeAiOauth": {"accessToken": "token", "refreshToken": "r"}});
  fs::write(config_dir.join(login_dirs::CREDENTIALS_FILE), credentials.to_string())?;
  Ok(())
}

/// A session transcript of `session_id` under the config dir, as a Claude Code login writes it.
fn make_transcript(config_dir: &Path, session_id: &str) -> anyhow::Result<PathBuf> {
  let transcript = config_dir.join("projects").join("slug").join(format!("{session_id}.jsonl"));
  fs::create_dir_all(transcript.parent().context("a transcript has a directory")?)?;
  fs::write(&transcript, "[]")?;
  Ok(transcript)
}

/// One `backends.options` entry of a test's configuration. A scripted option names its harness by `token`.
fn option_yaml(id: &str, backend_type: &str, token: Option<&str>) -> String {
  option_yaml_with_model(id, backend_type, "test-model", token)
}

/// One option's YAML with its model named, so a test can give two options two rejection families.
fn option_yaml_with_model(
  id: &str,
  backend_type: &str,
  model: &str,
  token: Option<&str>,
) -> String {
  let token = token.map(|token| format!("      {TOKEN_FIELD}: {token}\n")).unwrap_or_default();
  let endpoint = if backend_type == "cc-anthropic-compatible" {
    "      api_base: https://api.synthetic.example\n      context_window: 409600\n"
  } else {
    ""
  };
  let fields = format!("{token}{endpoint}");
  format!(
    "    - id: {id}\n      label: {id}\n      type: {backend_type}\n      model: {model}\n{fields}"
  )
}

/// The `config.yaml` of a test: the Claude accounts under the root with their credentials, and the options.
/// A test with no Claude account leaves the accounts section out, as its registry does not register it.
fn config_text(root: &Root, labels: &[&str], options: &[String]) -> anyhow::Result<String> {
  // The sessions here have no metadata; a zero cap starts no session cgroup, so no spawn walks the task-parent chain.
  let mut text = format!(
    "paths:\n  worktree_dir: {}\nserver:\n  session_memory_max_mb: 0\n",
    root.path().join("worktrees").display()
  );
  if !labels.is_empty() {
    text.push_str("accounts:\n  claude:\n");
    for label in labels {
      plant_credentials(&root.claude(label))?;
      text.push_str(&format!(
        "    - label: {label}\n      config_dir: {}\n",
        root.claude(label).display()
      ));
    }
  }
  if options.is_empty() {
    text.push_str("backends:\n  options: []\n");
  } else {
    text.push_str("backends:\n  options:\n");
  }
  for option in options {
    text.push_str(option);
  }
  Ok(text)
}

/// The id of the pooled Fable backend: the pool over one single-login cc-claude option per login of `accounts.claude`.
const POOLED: &str = "claude-fable-5";

/// The id of the single-login option of the pool `POOLED` that runs on `label`.
fn pooled_member(label: &str) -> String {
  format!("{POOLED}-{label}")
}

/// The pooled relay backend's configuration over `labels`, with its scripted token: each login is one cc-claude option
/// that names it, and the pool `POOLED` chooses among them.
fn pooled_config(root: &Root, labels: &[&str], token: &str) -> anyhow::Result<String> {
  let members: Vec<String> = labels.iter().map(|label| pooled_member(label)).collect();
  let options: Vec<String> = labels
    .iter()
    .zip(&members)
    .map(|(label, member)| {
      format!(
        "    - id: {member}\n      label: {member}\n      type: cc-claude\n      model: test-model\n      billing: subscription\n      account: {label}\n      {TOKEN_FIELD}: {token}\n"
      )
    })
    .collect();
  let mut text = config_text(root, labels, &options)?;
  text.push_str(&format!(
    "  pools:\n    - {{id: {POOLED}, label: {POOLED}, members: [{}]}}\n",
    members.join(", ")
  ));
  Ok(text)
}

// ---------------------------------------------------------------------------
// Feature context and worker construction
// ---------------------------------------------------------------------------

/// Watches the process of a test's run and records the events it saw, as the lifecycle's relay watch does.
#[derive(Clone, Default)]
struct RecordingWatch {
  seen: Arc<Mutex<Vec<Value>>>,
}

impl LaunchWatch for RecordingWatch {
  fn observe(&mut self, event: &Value) -> bool {
    self.seen.lock().expect("seen mutex is not poisoned").push(event.clone());
    false
  }

  fn wants_next(&self, _exit_code: i32, _stderr: &str) -> bool {
    false
  }
}

/// A test's world: the feature context over the root's charliebot home, the task objects over it, the configuration its
/// `config.yaml` loads to, and the guard that kills the processes the test's runs start.
struct Setup {
  features: Arc<FeatureContext>,
  tasks: Arc<TaskRuntime>,
  cfg: CharlieBotConfig,
  guard: Arc<ProcessGroupGuard>,
}

impl Setup {
  fn new(root: &Root, registry: RuntimeHooks, config: &str) -> anyhow::Result<Self> {
    let home = root.home();
    fs::create_dir_all(&home)?;
    fs::write(home.join("config.yaml"), config)?;
    let cfg = registry.load_config(&home)?;
    // A resumed worker run signs its run token from the access key, the same as a fresh run.
    charliebot_tasks::test_support::write_access_key_file(&cfg)?;
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR"))
      .ancestors()
      .nth(4)
      .context("tasks crate manifest has no repository root ancestor")?;
    let served_repo = charliebot_tasks::test_support::served_checkout(checkout, &home)?;
    let agent_env = charliebot_agents::gh_wrapper::stub_environment(&home, "/usr/bin");
    let features = charliebot_services::test_home::features_at(
      &home,
      &served_repo,
      agent_env,
      Arc::new(registry),
    );
    let tasks = charliebot_tasks::test_support::task_runtime_over(Arc::clone(&features));
    if let Some(lifecycle) = CLAUDE_LIFECYCLE.with(|cell| cell.borrow_mut().take()) {
      lifecycle.bind_pool(Arc::clone(&tasks.pool))?;
    }
    Ok(Self { features, tasks, cfg, guard: Arc::new(ProcessGroupGuard::new()) })
  }

  /// The spec of a task run on `option_id`, with its thread's Claude conversation when one is given.
  fn spec(
    &self,
    root: &Root,
    option_id: Option<&str>,
    claude_session: Option<&str>,
  ) -> anyhow::Result<WorkerSpec> {
    let backend_option = option_id.map(|id| self.option(id)).transpose()?;
    let mut thread: ThreadMetadata =
      serde_json::from_value(json!({"id": "t1", "session_id": "s1", "description": "task"}))?;
    if let Some(session) = claude_session {
      claude_metadata::set_session_id(&mut thread, Some(session));
    }
    let session_meta = option_id
      .map(|id| {
        serde_json::from_value::<SessionMetadata>(
          json!({"id": "s1", "name": "S", "profile": "manager", "backend": id}),
        )
      })
      .transpose()?;
    Ok(WorkerSpec {
      thread,
      working_dir: root.work(),
      events_log: root.events_log(),
      task_description: "do the thing".to_string(),
      cfg: Arc::new(self.cfg.clone()),
      backend_option,
      extra_env: Env::new(),
      on_spawned: Some(track_spawns(&self.guard)),
      instructions_content: None,
      session_meta,
      held_native_id: None,
      run_kind: RunKind::Work,
      completion: self.tasks.completion.clone(),
    })
  }

  /// The option a run on `id` runs on: the option `id` names, or for a pool, the member the pool selects now.
  fn option(&self, id: &str) -> anyhow::Result<BackendOption> {
    if let Some(option) = self.cfg.backends.options.iter().find(|option| option.id == id) {
      return Ok(option.clone());
    }
    let selector = self.tasks.pool.selector(&self.cfg);
    let choice = selector
      .select(id, &SelectionContext::new(UtcDateTime::now()))?
      .choice
      .with_context(|| format!("the pool {id} selects no member"))?;
    Ok(choice.option)
  }

  fn worker(&self, spec: WorkerSpec) -> anyhow::Result<Worker> {
    Worker::new(Arc::clone(&self.features), spec)
  }
}

/// A spawn hook that tracks each process's group, so the guard kills whatever a run leaves behind.
fn track_spawns(guard: &Arc<ProcessGroupGuard>) -> SpawnedFn {
  let guard = Arc::clone(guard);
  Arc::new(move |thread: ThreadMetadata| {
    let guard = Arc::clone(&guard);
    Box::pin(async move {
      let pid = thread.pid.context("a spawned run records its pid")?;
      guard.track(pid);
      Ok(())
    }) as BoxFuture<'static, anyhow::Result<()>>
  })
}

fn read_events(path: &Path) -> anyhow::Result<Vec<Value>> {
  let text = fs::read_to_string(path)?;
  text
    .lines()
    .filter(|line| !line.trim().is_empty())
    .map(|line| Ok(serde_json::from_str(line)?))
    .collect()
}

fn refusal(error: anyhow::Error) -> LaunchRefused {
  error.downcast::<LaunchRefused>().expect("the run ends in a launch refusal")
}

// ---------------------------------------------------------------------------
// The Worker's relay loop
// ---------------------------------------------------------------------------

/// A rejected process that ends with a clean result is not relayed at exit 0: one process runs, the exit code comes back
/// as returned, and the log holds no error.
#[tokio::test]
#[ignore = "integration"]
async fn test_worker_clean_end_after_a_rejection_is_not_relayed_at_exit_zero() -> anyhow::Result<()>
{
  let root = Root::new()?;
  make_transcript(&root.claude("main"), CC_ID)?;
  let state = Arc::new(ClaudeAccountState::new());
  let scripts =
    Scripts::new(vec![exits(&[assistant_text("done"), rate_limit("rejected", 1.0), result()], 0)]);
  let config = pooled_config(&root, &["main", "ext-1", "ext-2"], &scripts.token)?;
  let setup = Setup::new(&root, scripted_registry(&state)?, &config)?;
  let task_worker = setup.worker(setup.spec(&root, Some(POOLED), Some(CC_ID))?)?;

  assert_eq!(task_worker.run().await?, 0);
  assert_eq!(scripts.builds().len(), 1, "a clean end starts no relay process");
  assert_eq!(task_worker.account_relays(), 0);
  let logged = read_events(&root.events_log())?;
  assert!(
    logged.iter().all(|event| event["type"] != ET::ERROR),
    "the rejection is not an error: {logged:?}"
  );
  Ok(())
}

/// The same clean end at exit 1: the exit code is not part of the decision, so the run is not relayed and the code is
/// recorded as the process returned it.
#[tokio::test]
#[ignore = "integration"]
async fn test_worker_clean_end_after_a_rejection_is_not_relayed_at_exit_one() -> anyhow::Result<()>
{
  let root = Root::new()?;
  make_transcript(&root.claude("main"), CC_ID)?;
  let state = Arc::new(ClaudeAccountState::new());
  let scripts =
    Scripts::new(vec![exits(&[assistant_text("done"), rate_limit("rejected", 1.0), result()], 1)]);
  let config = pooled_config(&root, &["main", "ext-1", "ext-2"], &scripts.token)?;
  let setup = Setup::new(&root, scripted_registry(&state)?, &config)?;
  let task_worker = setup.worker(setup.spec(&root, Some(POOLED), Some(CC_ID))?)?;

  assert_eq!(task_worker.run().await?, 1, "the exit code is recorded as the process returned it");
  assert_eq!(scripts.builds().len(), 1, "a clean end starts no relay process");
  assert_eq!(task_worker.account_relays(), 0);
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn test_worker_raises_pool_exhausted_when_no_account_is_left() -> anyhow::Result<()> {
  let root = Root::new()?;
  make_transcript(&root.claude("main"), CC_ID)?;
  let state = Arc::new(ClaudeAccountState::new());
  claude_accounts::observe_rate_limit(&state, "ext-1", &rate_limit_info("rejected", 1.0), None);
  let scripts = Scripts::new(vec![exits(&[rate_limit("rejected", 1.0)], 1)]);
  let config = pooled_config(&root, &["main", "ext-1"], &scripts.token)?;
  let setup = Setup::new(&root, scripted_registry(&state)?, &config)?;
  reject_login(&setup, "ext-1", &rate_limit_info("rejected", 1.0), None)?;
  let task_worker = setup.worker(setup.spec(&root, Some(POOLED), Some(CC_ID))?)?;

  let error = refusal(task_worker.run().await.expect_err("the run is refused"));

  assert!(error.message.contains(POOLED), "{}", error.message);
  assert!(error.resets_at.is_some(), "the refusal names the earliest recovery");
  assert_eq!(error.failure, MemberFailure::Quota);
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn test_worker_exhaustion_names_the_option() -> anyhow::Result<()> {
  let root = Root::new()?;
  make_transcript(&root.claude("main"), CC_ID)?;
  let state = Arc::new(ClaudeAccountState::new());
  let scripts = Scripts::new(vec![exits(&[rate_limit("rejected", 1.0)], 1)]);
  let config = pooled_config(&root, &["main"], &scripts.token)?;
  let setup = Setup::new(&root, scripted_registry(&state)?, &config)?;
  let task_worker = setup.worker(setup.spec(&root, Some(POOLED), Some(CC_ID))?)?;

  let error = refusal(task_worker.run().await.expect_err("the run is refused"));

  assert!(error.message.contains(POOLED), "{}", error.message);
  assert!(error.resets_at.is_some(), "the refusal names the earliest recovery");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn test_worker_stays_armed_without_a_below_line_account_and_completes() -> anyhow::Result<()>
{
  let root = Root::new()?;
  make_transcript(&root.claude("main"), CC_ID)?;
  let state = Arc::new(ClaudeAccountState::new());
  let scripts = Scripts::new(vec![exits(
    &[
      assistant_text("working"),
      rate_limit("allowed_warning", 0.92),
      user_tool_result(),
      assistant_text("still working"),
      user_tool_result(),
      assistant_text("done"),
      result(),
    ],
    0,
  )]);
  let config = pooled_config(&root, &["main"], &scripts.token)?;
  let setup = Setup::new(&root, scripted_registry(&state)?, &config)?;
  let task_worker = setup.worker(setup.spec(&root, Some(POOLED), Some(CC_ID))?)?;

  assert_eq!(task_worker.run().await?, 0);

  // The run's final result is persisted, so the process was never stopped at a safe point.
  assert!(read_events(&root.events_log())?.iter().any(|event| event["type"] == ET::RESULT));
  assert_eq!(scripts.builds().len(), 1);
  assert_eq!(task_worker.account_relays(), 0);
  Ok(())
}

//
// The reading of the target is raised between the gate and the move. Here a subscriber on
// the thread channel raises it when the safe point's `user` frame is broadcast. The watch has already observed that
// event (the gate), and the move reads the pool only after the process has exited.
/// A run whose login is lost with no other login to relay to ends refused, and the refusal names the account and the
/// reason. The run's end writes this message as its error text, so the run record says why the run ended.
#[tokio::test]
#[ignore = "integration"]
async fn test_worker_login_failure_with_no_other_login_refuses_naming_the_account_and_reason()
-> anyhow::Result<()> {
  let root = Root::new()?;
  make_transcript(&root.claude("main"), CC_ID)?;
  let state = Arc::new(ClaudeAccountState::new());
  let scripts =
    Scripts::new(vec![exits(&[lost_login("Failed to authenticate. Please run /login")], 1)]);
  let config = pooled_config(&root, &["main"], &scripts.token)?;
  let setup = Setup::new(&root, scripted_registry(&state)?, &config)?;
  let task_worker = setup.worker(setup.spec(&root, Some(POOLED), Some(CC_ID))?)?;

  let error = refusal(task_worker.run().await.expect_err("the run ends on its lost login"));

  assert!(error.message.starts_with("account=main reason=auth_failed: "), "{}", error.message);
  Ok(())
}

//
// There is no spy on `compact_with_sonnet`, so the test checks the event log instead: a run whose
// prompt crosses the compaction thresholds persists no compaction event.
// ---------------------------------------------------------------------------
// A rejected login moves the run; a row waits until no login can serve the model
// ---------------------------------------------------------------------------

/// Records a failed run's member-level quota failure for the pooled option, and returns the option row it wrote. A
/// pooled option writes no row at the member level: each login holds its own rejection.
fn record_failure(
  setup: &Setup,
  resets_at: Option<UtcDateTime>,
  message: &str,
) -> anyhow::Result<Option<OffsetDateTime>> {
  let pool = Arc::clone(&setup.tasks.pool);
  let entry = pool.record_member_failure(
    &setup.cfg,
    &pooled_member("main"),
    charliebot_core::event_types::QUOTA_REASON_QUOTA_ERROR,
    message,
    resets_at,
  )?;
  Ok(entry.map(|entry| entry.out_until.into_inner()))
}

/// The instant `option` becomes selectable again from its logins' own rows, or `None` when a slot is selectable now.
fn pool_recovery(setup: &Setup, option: &str) -> anyhow::Result<Option<OffsetDateTime>> {
  let pool = Arc::clone(&setup.tasks.pool);
  let until =
    pool.selector(&setup.cfg).cooling_until(option, &SelectionContext::new(UtcDateTime::now()))?;
  Ok(until.map(|until| until.into_inner()))
}

/// The ledger entry that holds `option`'s own quota bucket at this instant, if any.
fn option_entry(setup: &Setup, option: &str) -> anyhow::Result<Option<LedgerEntry>> {
  let pool = Arc::clone(&setup.tasks.pool);
  let key = QuotaBucketKey::Option { option_id: option.to_string() };
  pool.ledger().active(&key, UtcDateTime::now())
}

/// The instant `option`'s own quota bucket is out until, or `None` when the option is selectable now.
fn option_out_until(setup: &Setup, option: &str) -> anyhow::Result<Option<OffsetDateTime>> {
  Ok(option_entry(setup, option)?.map(|entry| entry.out_until.into_inner()))
}

/// Holds `label` in the pool's ledger when `info` rejects it on `model`, as the run's relay watch holds a login.
fn reject_login(
  setup: &Setup,
  label: &str,
  info: &Value,
  model: Option<&str>,
) -> anyhow::Result<()> {
  let Some(rejection) = claude_accounts::rejection_of(info, model) else {
    return Ok(());
  };
  let pool = Arc::clone(&setup.tasks.pool);
  let member = pooled_member(label);
  let option = setup
    .cfg
    .backends
    .options
    .iter()
    .find(|option| option.id == member)
    .context("the login's member is configured")?;
  claude_pool::record_rejection(
    &pool,
    &setup.cfg,
    option,
    label,
    &rejection,
    "rejected",
    UtcDateTime::now(),
  )
}

/// Re-attaches a run to its live process, which wrote `events` to its raw log and exited, so the follow reads the log
/// to its end. A keyed run's task names an improve host: no login on this machine holds its conversation, because the
/// improve host keeps the transcript. Returns the worker and the count of processes it spawns.
fn reattach_run(
  setup: &Setup,
  root: &Root,
  option_id: &str,
  events: &[Value],
  keyed: bool,
) -> anyhow::Result<(Worker, Arc<AtomicUsize>)> {
  let data = root.data_dir();
  fs::create_dir_all(&data)?;
  let mut raw = String::new();
  for event in events {
    raw.push_str(&format!("{}\n", serde_json::to_string(event)?));
  }
  fs::write(data.join(RAW_LOG_NAME), raw)?;
  let mut spec = setup.spec(root, Some(option_id), None)?;
  spec.held_native_id = Some(CC_ID.to_string());
  spec.thread.started_at = Some(UtcDateTime::now());
  if keyed {
    spec
      .session_meta
      .as_mut()
      .context("a task run with a backend option has session metadata")?
      .task = Some(TaskSpec {
      goal: String::new(),
      repo_path: None,
      base_branch: None,
      task_type: None,
      keep_worktree: false,
      cold_read: None,
      approver: TaskApprover::User,
      improve_host: Some("improve-host".to_string()),
      needs_images: false,
      force_push_branch: None,
    });
  }
  let spawns = Arc::new(AtomicUsize::new(0));
  let counter = Arc::clone(&spawns);
  let tracked = spec.on_spawned.take().context("a spec tracks its spawns")?;
  spec.on_spawned = Some(Arc::new(move |thread: ThreadMetadata| {
    counter.fetch_add(1, Ordering::SeqCst);
    tracked(thread)
  }));
  Ok((setup.worker(spec)?, spawns))
}

/// Re-attaches a keyed run whose held process wrote an assistant text and a clean result.
fn keyed_reattach(
  setup: &Setup,
  root: &Root,
  option_id: &str,
) -> anyhow::Result<(Worker, Arc<AtomicUsize>)> {
  reattach_run(setup, root, option_id, &[assistant_text("working"), result()], true)
}

#[tokio::test]
#[ignore = "integration"]
async fn test_a_keyed_run_reattached_on_pooled_claude_follows_without_placement()
-> anyhow::Result<()> {
  let root = Root::new()?;
  let state = Arc::new(ClaudeAccountState::new());
  let scripts = Scripts::new(Vec::new());
  let config = pooled_config(&root, &["main", "ext-1"], &scripts.token)?;
  let setup = Setup::new(&root, scripted_registry(&state)?, &config)?;
  let (task_worker, spawns) = keyed_reattach(&setup, &root, POOLED)?;

  assert_eq!(task_worker.resume(Arc::new(|| false)).await?, 0);
  assert_eq!(spawns.load(Ordering::SeqCst), 0, "the run follows its live process and spawns none");
  assert_eq!(
    task_worker.account_relays(),
    0,
    "a keyed run cannot relay, so the follow moves no login"
  );
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn test_a_keyed_run_reattached_on_plain_claude_code_follows_without_placement()
-> anyhow::Result<()> {
  let root = Root::new()?;
  let state = Arc::new(ClaudeAccountState::new());
  let scripts = Scripts::new(Vec::new());
  let option = option_yaml("claude-plain", "cc-claude", Some(&scripts.token));
  let config = config_text(&root, &[], &[option])?;
  let setup = Setup::new(&root, scripted_registry(&state)?, &config)?;
  let (task_worker, spawns) = keyed_reattach(&setup, &root, "claude-plain")?;

  assert_eq!(task_worker.resume(Arc::new(|| false)).await?, 0);
  assert_eq!(spawns.load(Ordering::SeqCst), 0, "the run follows its live process and spawns none");
  assert_eq!(
    task_worker.account_relays(),
    0,
    "a keyed run cannot relay, so the follow moves no login"
  );
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn test_a_keyed_run_reattached_on_codex_follows_without_placement() -> anyhow::Result<()> {
  let root = Root::new()?;
  let scripts = Scripts::new(Vec::new());
  let option = option_yaml("codex-keyed", "codex", Some(&scripts.token));
  let config = config_text(&root, &[], &[option])?;
  let setup = Setup::new(&root, scripted_registry(&Arc::new(ClaudeAccountState::new()))?, &config)?;
  let (task_worker, spawns) = keyed_reattach(&setup, &root, "codex-keyed")?;

  assert_eq!(task_worker.resume(Arc::new(|| false)).await?, 0);
  assert_eq!(spawns.load(Ordering::SeqCst), 0, "the run follows its live process and spawns none");
  assert_eq!(
    task_worker.account_relays(),
    0,
    "a keyed run cannot relay, so the follow moves no login"
  );
  Ok(())
}

/// A reattached keyed run has no login watch, so no watch reads its lost-login event, and its errored result
/// decides the end. That end is a token shortage: the round moves to the pool's next member and records no member out.
#[tokio::test]
#[ignore = "integration"]
async fn test_a_keyed_run_reattached_that_loses_its_token_ends_as_token_short() -> anyhow::Result<()>
{
  let root = Root::new()?;
  let state = Arc::new(ClaudeAccountState::new());
  let scripts = Scripts::new(Vec::new());
  let config = pooled_config(&root, &["main", "ext-1"], &scripts.token)?;
  let setup = Setup::new(&root, scripted_registry(&state)?, &config)?;
  let lost = [lost_login("Failed to authenticate: OAuth token revoked."), auth_failed_result()];
  let (task_worker, spawns) = reattach_run(&setup, &root, POOLED, &lost, true)?;

  let error =
    task_worker.resume(Arc::new(|| false)).await.expect_err("the lost token ends the run");
  let quota =
    error.downcast_ref::<QuotaExhaustedError>().context("the run ends in a member failure")?;
  assert_eq!(quota.failure(), MemberFailure::TokenShort);
  assert_eq!(quota.resets_at, None);
  assert_eq!(spawns.load(Ordering::SeqCst), 0, "the run follows its live process and spawns none");
  Ok(())
}

/// The same end on an unkeyed run keeps the access refusal, which the execution layer records as the member's
/// shared row.
#[tokio::test]
#[ignore = "integration"]
async fn test_an_unkeyed_run_reattached_that_loses_its_token_keeps_access_refused()
-> anyhow::Result<()> {
  let root = Root::new()?;
  let state = Arc::new(ClaudeAccountState::new());
  let scripts = Scripts::new(Vec::new());
  let option = option_yaml("claude-plain", "cc-claude", Some(&scripts.token));
  let config = config_text(&root, &[], &[option])?;
  let setup = Setup::new(&root, scripted_registry(&state)?, &config)?;
  let lost = [lost_login("Failed to authenticate: OAuth token revoked."), auth_failed_result()];
  let (task_worker, spawns) = reattach_run(&setup, &root, "claude-plain", &lost, false)?;

  let error =
    task_worker.resume(Arc::new(|| false)).await.expect_err("the refused token ends the run");
  let quota =
    error.downcast_ref::<QuotaExhaustedError>().context("the run ends in a member failure")?;
  assert_eq!(quota.failure(), MemberFailure::AccessRefused);
  assert_eq!(spawns.load(Ordering::SeqCst), 0, "the run follows its live process and spawns none");
  Ok(())
}

/// Re-attaches a live pool run after a restart, through the node pass a boot runs. The run's process runs on
/// `process_login`, and its session records `recorded` as the member it runs on (none when `None`). The run follows its
/// process to its result, and the session comes back as the run left it.
async fn reattach_live_pool_run(
  setup: &Setup,
  root: &Root,
  process_login: &str,
  recorded: Option<&str>,
) -> anyhow::Result<SessionMetadata> {
  let store = &setup.features.store;
  let created = store
    .create_task(
      CreateTask {
        request_id: "t1".to_string(),
        task_parent_id: None,
        profile: TaskProfile::Worker,
        task: Some(TaskSpec { goal: "t1".to_string(), ..TaskSpec::default() }),
        name: Some("S".to_string()),
        backend: Some(POOLED.to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await?;
  let session_id = created.id.clone();
  if let Some(member) = recorded {
    model_pool::set_current_member(&setup.features, &session_id, member).await?;
  }
  let run = RunRecord {
    backend: Some(POOLED.to_string()),
    native_session_id: Some(CC_ID.to_string()),
    ..synthetic_run(&session_id, "t1", RunKind::Work)
  };
  let guard = store.control_lock().await;
  store.register_run_locked(&guard, &session_id, run, None).await?;
  drop(guard);

  let mut live = Command::new("/bin/sleep")
    .arg(HOLD_SECONDS.to_string())
    .env("CLAUDE_CONFIG_DIR", root.claude(process_login))
    .env(CHARLIEBOT_HOME_ENV, root.home())
    .process_group(0)
    .spawn()?;
  setup.guard.track(live.id());
  let pid_start = identity::pin_process_identity(live.id())
    .pid_start
    .context("the live process has a stat line")?;
  store.record_launch(&session_id, "t1", live.id(), &pid_start).await?;
  make_transcript(&root.claude(process_login), CC_ID)?;
  let run_dir = store.run_dir(&session_id, "t1");
  fs::create_dir_all(&run_dir)?;
  let mut raw = String::new();
  for event in [assistant_text("working"), result()] {
    raw.push_str(&format!("{}\n", serde_json::to_string(&event)?));
  }
  fs::write(run_dir.join(RAW_LOG_NAME), raw)?;

  let mut counters = PassCounters::default();
  recovery::reconcile_node(
    &setup.features,
    &setup.tasks.adapter,
    &session_id,
    &mut counters,
    None,
    None,
  )
  .await?;
  // The follow holds the run while its process lives, so the process ends only after the follow is registered.
  let key = (session_id.clone(), "t1".to_string());
  settle_until(|| Ok(setup.tasks.adapter.resume_follows().contains(&key))).await?;
  // The resume checks liveness before placement records the account. The process ends only after that record, so the
  // check sees the process alive and the run takes the live path.
  let deadline = Instant::now() + Duration::from_secs(10);
  while claude_metadata::account_of(
    &store.load_meta(&session_id).await?.context("the session is stored")?,
  )
  .is_none()
  {
    anyhow::ensure!(Instant::now() < deadline, "the resumed run never recorded its account");
    tokio::time::sleep(Duration::from_millis(20)).await;
  }
  live.kill()?;
  live.wait()?;
  settle_until(|| Ok(store.run_has_terminal_outcome(&session_id, "t1")?)).await?;
  store.load_meta(&session_id).await?.context("the session is still stored")
}

/// A live pool run whose session records a member is attributed to that member's login, the login its process runs on,
/// not to the member the pool picks now. The transcript stays on the process's login.
#[tokio::test]
#[ignore = "integration"]
async fn test_a_restart_reattaches_a_live_pool_run_to_its_recorded_member() -> anyhow::Result<()> {
  let root = Root::new()?;
  let state = Arc::new(ClaudeAccountState::new());
  let scripts = Scripts::new(Vec::new());
  let config = pooled_config(&root, &["main", "ext-1"], &scripts.token)?;
  let setup = Setup::new(&root, scripted_registry(&state)?, &config)?;
  // A peek reads the pool's present pick, which the re-attach below then reads.
  let present = setup
    .tasks
    .pool
    .selector(&setup.cfg)
    .peek(POOLED, &SelectionContext::new(UtcDateTime::now()))?;
  assert_eq!(
    present.choice.map(|choice| choice.option.id).as_deref(),
    Some(pooled_member("main").as_str())
  );

  let meta = reattach_live_pool_run(&setup, &root, "ext-1", Some(&pooled_member("ext-1"))).await?;

  assert_eq!(claude_metadata::account_of(&meta).as_deref(), Some("ext-1"));
  let moved = root.claude("main").join("projects").join("slug").join(format!("{CC_ID}.jsonl"));
  assert!(!moved.exists(), "the transcript stays on the login its live process writes to");
  Ok(())
}

/// A session with no recorded member keeps the pool's present pick, and the log names the run.
#[tokio::test]
#[ignore = "integration"]
async fn test_a_restart_reattaches_a_live_pool_run_with_no_recorded_member_on_the_present_pick()
-> anyhow::Result<()> {
  let root = Root::new()?;
  let state = Arc::new(ClaudeAccountState::new());
  let scripts = Scripts::new(Vec::new());
  let config = pooled_config(&root, &["main", "ext-1"], &scripts.token)?;
  let setup = Setup::new(&root, scripted_registry(&state)?, &config)?;

  let log = LogCapture::default();
  let meta = {
    let _capture = log.install();
    reattach_live_pool_run(&setup, &root, "ext-1", None).await?
  };

  assert_eq!(claude_metadata::account_of(&meta).as_deref(), Some("main"));
  assert!(log.text().contains("task_recovery_reattach_member_unknown"), "{}", log.text());
  assert!(log.text().contains("run_id=t1"), "{}", log.text());
  Ok(())
}

/// A session whose recorded member the pool no longer lists keeps the pool's present pick, and the log names the run.
#[tokio::test]
#[ignore = "integration"]
async fn test_a_restart_reattaches_a_live_pool_run_with_an_unlisted_member_on_the_present_pick()
-> anyhow::Result<()> {
  let root = Root::new()?;
  let state = Arc::new(ClaudeAccountState::new());
  let scripts = Scripts::new(Vec::new());
  let config = pooled_config(&root, &["main", "ext-1"], &scripts.token)?;
  let setup = Setup::new(&root, scripted_registry(&state)?, &config)?;

  let log = LogCapture::default();
  let meta = {
    let _capture = log.install();
    reattach_live_pool_run(&setup, &root, "ext-1", Some("claude-fable-5-removed")).await?
  };

  assert_eq!(claude_metadata::account_of(&meta).as_deref(), Some("main"));
  assert!(log.text().contains("task_recovery_reattach_member_unknown"), "{}", log.text());
  assert!(log.text().contains("run_id=t1"), "{}", log.text());
  Ok(())
}

/// The errored result of a login whose quota is spent, with no status code: the text alone names the spent quota.
fn spent_quota_result() -> Value {
  json!({
    "type": ET::RESULT,
    "is_error": true,
    "result": "You've hit your usage limit \u{b7} resets 3:50am (America/Los_Angeles)"
  })
}

/// Drains a pool run whose process ended while the server was down. The run records `run_backend`, its session records
/// `recorded` as the member it runs on, and the process ran on `process_login` and wrote `events` to the raw log. The
/// restart finds the process dead, so the run drains. Returns the session once the drained run's end, and the failover
/// launch that end registers, have finished.
async fn drain_pool_run(
  setup: &Setup,
  root: &Root,
  process_login: &str,
  recorded: &str,
  run_backend: &str,
  events: &[Value],
) -> anyhow::Result<SessionMetadata> {
  let store = &setup.features.store;
  let created = store
    .create_task(
      CreateTask {
        request_id: "t1".to_string(),
        task_parent_id: None,
        profile: TaskProfile::Worker,
        task: Some(TaskSpec { goal: "t1".to_string(), ..TaskSpec::default() }),
        name: Some("S".to_string()),
        backend: Some(POOLED.to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await?;
  let session_id = created.id.clone();
  model_pool::set_current_member(&setup.features, &session_id, recorded).await?;
  let run = RunRecord {
    backend: Some(run_backend.to_string()),
    model: Some("test-model".to_string()),
    native_session_id: Some(CC_ID.to_string()),
    ..synthetic_run(&session_id, "t1", RunKind::Work)
  };
  let guard = store.control_lock().await;
  store.register_run_locked(&guard, &session_id, run, None).await?;
  drop(guard);

  let mut process = Command::new("/bin/sleep")
    .arg(HOLD_SECONDS.to_string())
    .env("CLAUDE_CONFIG_DIR", root.claude(process_login))
    .process_group(0)
    .spawn()?;
  setup.guard.track(process.id());
  let pid_start = identity::pin_process_identity(process.id())
    .pid_start
    .context("the process has a stat line")?;
  store.record_launch(&session_id, "t1", process.id(), &pid_start).await?;
  process.kill()?;
  process.wait()?;
  make_transcript(&root.claude(process_login), CC_ID)?;
  let run_dir = store.run_dir(&session_id, "t1");
  fs::create_dir_all(&run_dir)?;
  let mut raw = String::new();
  for event in events {
    raw.push_str(&format!("{}\n", serde_json::to_string(event)?));
  }
  fs::write(run_dir.join(RAW_LOG_NAME), raw)?;

  let mut counters = PassCounters::default();
  recovery::reconcile_node(
    &setup.features,
    &setup.tasks.adapter,
    &session_id,
    &mut counters,
    None,
    None,
  )
  .await?;
  // The drain returns once the run's follow has started, so the drained run's end runs after this call. The end books
  // the refusal, then fails the session over: the retry is registered and launched on the next login, and that launch
  // sets the session's account. The session stays driven until the follow and the retry's launch have both finished,
  // so the settle ends there, and the assertions read the account after the failover.
  settle_until(|| Ok(!setup.tasks.adapter.drives_a_run_of_for_test(&session_id))).await?;
  anyhow::ensure!(
    store.run_has_terminal_outcome(&session_id, "t1")?,
    "the drained run has no terminal outcome"
  );
  store.load_meta(&session_id).await?.context("the session is still stored")
}

/// The number of quota marks that hold login `label` out at this instant.
fn login_marks(setup: &Setup, label: &str) -> anyhow::Result<usize> {
  let pool = Arc::clone(&setup.tasks.pool);
  Ok(pool.ledger().active_for_account("claude", label, UtcDateTime::now())?.len())
}

/// A drained run whose session and run name `ext-1`, with a quota refusal in its output, books its quota mark to
/// `ext-1`, the login its process used, not to the pool's present pick `main`. The refusal then fails the session over
/// to `main`.
#[tokio::test]
#[ignore = "integration"]
async fn test_a_drained_member_run_with_a_quota_refusal_is_booked_to_its_recorded_member()
-> anyhow::Result<()> {
  let root = Root::new()?;
  let state = Arc::new(ClaudeAccountState::new());
  let scripts = Scripts::new(Vec::new());
  let config = pooled_config(&root, &["main", "ext-1"], &scripts.token)?;
  let setup = Setup::new(&root, scripted_registry(&state)?, &config)?;
  let present = setup
    .tasks
    .pool
    .selector(&setup.cfg)
    .peek(POOLED, &SelectionContext::new(UtcDateTime::now()))?;
  assert_eq!(
    present.choice.map(|choice| choice.option.id).as_deref(),
    Some(pooled_member("main").as_str())
  );

  let meta = drain_pool_run(
    &setup,
    &root,
    "ext-1",
    &pooled_member("ext-1"),
    &pooled_member("ext-1"),
    &[assistant_text("working"), spent_quota_result()],
  )
  .await?;

  assert_eq!(
    claude_metadata::account_of(&meta).as_deref(),
    Some("main"),
    "the failover's retry runs on the next login"
  );
  assert_eq!(
    login_marks(&setup, "ext-1")?,
    1,
    "the quota refusal marks the login its process used"
  );
  assert_eq!(login_marks(&setup, "main")?, 0, "the pool's present pick takes no mark");
  Ok(())
}

/// A drained run whose record names the pool `POOLED`, with its session recording `ext-1` and a quota refusal in its
/// output, books its quota mark to `ext-1`, not to the pool's present pick `main`. The refusal then fails the session
/// over to `main`.
#[tokio::test]
#[ignore = "integration"]
async fn test_a_drained_pool_run_with_a_quota_refusal_is_booked_to_its_recorded_member()
-> anyhow::Result<()> {
  let root = Root::new()?;
  let state = Arc::new(ClaudeAccountState::new());
  let scripts = Scripts::new(Vec::new());
  let config = pooled_config(&root, &["main", "ext-1"], &scripts.token)?;
  let setup = Setup::new(&root, scripted_registry(&state)?, &config)?;
  let present = setup
    .tasks
    .pool
    .selector(&setup.cfg)
    .peek(POOLED, &SelectionContext::new(UtcDateTime::now()))?;
  assert_eq!(
    present.choice.map(|choice| choice.option.id).as_deref(),
    Some(pooled_member("main").as_str())
  );

  let meta = drain_pool_run(
    &setup,
    &root,
    "ext-1",
    &pooled_member("ext-1"),
    POOLED,
    &[assistant_text("working"), spent_quota_result()],
  )
  .await?;

  assert_eq!(
    claude_metadata::account_of(&meta).as_deref(),
    Some("main"),
    "the failover's retry runs on the next login"
  );
  assert_eq!(
    login_marks(&setup, "ext-1")?,
    1,
    "the quota refusal marks the login its process used"
  );
  assert_eq!(login_marks(&setup, "main")?, 0, "the pool's present pick takes no mark");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn test_all_logins_rejected_writes_no_option_row_and_the_logins_hold_the_model()
-> anyhow::Result<()> {
  let root = Root::new()?;
  make_transcript(&root.claude("main"), CC_ID)?;
  let state = Arc::new(ClaudeAccountState::new());
  // ext-1 resets two hours out and main three hours out, so the logins' rows name ext-1's reset as the earliest.
  let ext_reset = (OffsetDateTime::now_utc() + TimeDuration::hours(2)).unix_timestamp();
  let ext_info = rate_limit_resetting("rejected", 1.0, ext_reset)["rate_limit_info"].clone();
  claude_accounts::observe_rate_limit(&state, "ext-1", &ext_info, None);
  let scripts = Scripts::new(vec![exits(&[rate_limit("rejected", 1.0), rejected_result()], 1)]);
  let config = pooled_config(&root, &["main", "ext-1"], &scripts.token)?;
  let setup = Setup::new(&root, scripted_registry(&state)?, &config)?;
  reject_login(&setup, "ext-1", &ext_info, None)?;
  let task_worker = setup.worker(setup.spec(&root, Some(POOLED), Some(CC_ID))?)?;

  let refused = refusal(task_worker.run().await.expect_err("no login is left for the model"));
  let until = record_failure(&setup, refused.resets_at, &refused.message)?;

  assert_eq!(until, None, "a pooled option's refusal writes no option row");
  assert_eq!(option_out_until(&setup, &pooled_member("main"))?, None);
  assert_eq!(pool_recovery(&setup, POOLED)?, Some(OffsetDateTime::from_unix_timestamp(ext_reset)?));
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn test_a_temporary_529_result_writes_no_option_row() -> anyhow::Result<()> {
  let root = Root::new()?;
  make_transcript(&root.claude("main"), CC_ID)?;
  let state = Arc::new(ClaudeAccountState::new());
  let scripts = Scripts::new(vec![exits(&[assistant_text("working"), overloaded_result()], 1)]);
  let config = pooled_config(&root, &["main", "ext-1"], &scripts.token)?;
  let setup = Setup::new(&root, scripted_registry(&state)?, &config)?;
  let task_worker = setup.worker(setup.spec(&root, Some(POOLED), Some(CC_ID))?)?;

  let error = task_worker.run().await.expect_err("an overloaded login fails the run");
  let quota =
    error.downcast_ref::<QuotaExhaustedError>().context("the run ends in a quota failure")?;
  assert_eq!(quota.failure(), MemberFailure::Quota);
  assert_eq!(scripts.builds().len(), 1, "a temporary failure is not relayed to another login");
  assert_eq!(quota.account_label(), None, "the overload names no login");
  let until = record_failure(&setup, None, &quota.to_string())?;
  assert_eq!(until, None, "a pooled option's failure without a login writes no option row");
  assert_eq!(option_out_until(&setup, &pooled_member("main"))?, None);
  assert_eq!(
    pool_recovery(&setup, POOLED)?,
    None,
    "no login is held out by an overload that names none"
  );
  Ok(())
}

// ---------------------------------------------------------------------------
// A model group's Claude member: a login with headroom keeps it, a spent login pool moves it
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// A re-attached manager turn rejected on one login continues on another
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// The build contract
// ---------------------------------------------------------------------------

fn hidden_cli() -> CliHost {
  CliHost {
    path: "/nonexistent/charliebot-test-path".to_string(),
    home: PathBuf::from("/nonexistent/charliebot-test-home"),
  }
}

fn hidden_codex() -> CodexHost {
  CodexHost {
    path: "/nonexistent/charliebot-test-path".to_string(),
    home: PathBuf::from("/nonexistent/charliebot-test-home"),
  }
}

/// The CLI types that resolve a binary when they are built, with every binary hidden.
fn register_hidden_binary_types(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.install_package("test.charlie_code", |registry| {
    charlie_code::register_with_host(registry, hidden_cli())
  })?;
  registry.install_package("test.antigravity", |registry| {
    antigravity::register_with_host(registry, hidden_cli())
  })?;
  registry.install_package("test.gemini", |registry| {
    gemini::register_with_host(registry, hidden_cli())
  })?;
  registry
    .install_package("test.codex", |registry| codex::register_with_host(registry, &hidden_codex()))
}

#[tokio::test]
#[ignore = "integration"]
async fn test_launcher_build_still_fails_without_binaries() -> anyhow::Result<()> {
  let root = Root::new()?;
  let mut registry = RuntimeHooks::new();
  charliebot_tasks::test_support::empty_memory::register(&mut registry)
    .expect("the memory entries reader registers");
  register_hidden_binary_types(&mut registry)?;
  let types = ["antigravity", "codex", "gemini", "charlie-code"];
  let options: Vec<String> = types
    .iter()
    .map(|backend_type| {
      let mut option = format!(
        "    - id: {backend_type}\n      label: {backend_type}\n      type: {backend_type}\n      model: test-model\n"
      );
      if *backend_type == "charlie-code" {
        option.push_str("      api_base: http://test.invalid\n");
      }
      option
    })
    .collect();
  let config = config_text(&root, &[], &options)?;
  let setup = Setup::new(&root, registry, &config)?;

  for backend_type in types {
    let task_worker = setup.worker(setup.spec(&root, Some(backend_type), None)?)?;
    let error = task_worker
      .build_process_backend_for_test(None, true)
      .err()
      .with_context(|| format!("the {backend_type} launcher builds without its binary"))?;
    assert!(format!("{error:#}").contains("binary not found"), "{backend_type}: {error:#}");
  }
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn test_claude_resume_launch_still_passes_the_run_instructions_file() -> anyhow::Result<()> {
  let root = Root::new()?;
  let mut registry = RuntimeHooks::new();
  charliebot_tasks::test_support::empty_memory::register(&mut registry)
    .expect("the memory entries reader registers");
  registry.install_package("test.claude_code", |hooks| claude_code::register(hooks).map(|_| ()))?;
  let config = config_text(&root, &[], &[option_yaml("fable", "cc-claude", None)])?;
  let setup = Setup::new(&root, registry, &config)?;
  let mut spec = setup.spec(&root, Some("fable"), None)?;
  spec.instructions_content = Some("rules".to_string());
  let task_worker = setup.worker(spec)?;
  // The lifecycle places the run id in a task launch's kwargs, and the worker's compaction hook needs it.
  let launch = Launch {
    backend_kwargs: serde_json::json!({"run_id": "resume-run"}).as_object().unwrap().clone(),
    resume_id: Some("held-conversation".to_string()),
    prompt: None,
    account_label: None,
    login_record: None,
    private: None,
  };

  let built = task_worker.build_process_backend_for_test(Some(&launch), true)?;
  let cmd = built.backend.build_command("prompt")?;

  let resume = cmd.iter().position(|arg| arg == "--resume").context("the launch resumes")?;
  assert_eq!(cmd[resume + 1], "held-conversation");
  let instructions = cmd
    .iter()
    .position(|arg| arg == "--append-system-prompt-file")
    .context("instructions are passed")?;
  assert_eq!(
    cmd[instructions + 1],
    root.data_dir().join(worker::HARNESS_INSTRUCTIONS_NAME).display().to_string()
  );
  assert!(!cmd.iter().any(|arg| arg == "--input-format"));
  assert!(!cmd.iter().any(|arg| arg == "--replay-user-messages"));
  Ok(())
}

// ---------------------------------------------------------------------------
// The hang diagnostics
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "integration"]
async fn test_worker_writes_hang_diagnostics_and_emits_event() -> anyhow::Result<()> {
  let root = Root::new()?;
  let scripts = Scripts::new(vec![holds(&[result()])]);
  let config =
    config_text(&root, &[], &[option_yaml("worker", "worker_script", Some(&scripts.token))])?;
  let setup = Setup::new(&root, scripted_registry(&Arc::new(ClaudeAccountState::new()))?, &config)?;
  let mut frames = setup.features.store.subscribe("t1");
  let task_worker = setup
    .worker(setup.spec(&root, Some("worker"), None)?)?
    .with_hang_timeouts(Duration::from_millis(300), Duration::from_secs(2));

  let exit_code = task_worker.run().await?;

  // The runner reports the signal that ended the process; no fake with status 143 is injected.
  assert_eq!(exit_code, -15, "the hang path ends the process with SIGTERM");
  let diag_path = root.data_dir().join(worker::HANG_DIAGNOSTICS_NAME);
  let written: Value = serde_json::from_str(&fs::read_to_string(&diag_path)?)?;
  assert!(written.is_object(), "the diagnostics the runner captured are written as an object");
  let logged = read_events(&root.events_log())?;
  let diag_events: Vec<_> = logged
    .iter()
    .filter(|event| event["type"] == ET::SYSTEM && event["subtype"] == "hang_diagnostics")
    .collect();
  assert_eq!(diag_events.len(), 1);
  assert_eq!(diag_events[0]["diagnostics_path"], diag_path.display().to_string());
  assert_eq!(diag_events[0]["exit_code"], exit_code);
  assert!(diag_events[0].get("timestamp").is_some());
  // The run's frames are queued on the thread channel; a quiet channel ends the read.
  let mut broadcast = Vec::new();
  while let Ok(Some(frame)) = tokio::time::timeout(Duration::from_millis(200), frames.recv()).await
  {
    broadcast.push(serde_json::from_str::<Value>(&frame)?);
  }
  assert!(
    broadcast
      .iter()
      .any(|frame| frame["type"] == ET::SYSTEM && frame["subtype"] == "hang_diagnostics"),
    "the hang diagnostics event is broadcast"
  );
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn test_worker_no_hang_diagnostics_does_not_write_file() -> anyhow::Result<()> {
  let root = Root::new()?;
  let scripts = Scripts::new(vec![exits(&[], 0)]);
  let config =
    config_text(&root, &[], &[option_yaml("worker", "worker_script", Some(&scripts.token))])?;
  let setup = Setup::new(&root, scripted_registry(&Arc::new(ClaudeAccountState::new()))?, &config)?;
  let task_worker = setup.worker(setup.spec(&root, Some("worker"), None)?)?;

  assert_eq!(task_worker.run().await?, 0);

  assert!(!root.data_dir().join(worker::HANG_DIAGNOSTICS_NAME).exists());
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn test_resumed_run_captures_diagnostics_and_kills_its_live_process() -> anyhow::Result<()> {
  let root = Root::new()?;
  // Resume builds its backend twice, for the stream translator and for the exit scan, and each build takes one script.
  // Resume runs neither script.
  let scripts = Scripts::new(Vec::new());
  let config =
    config_text(&root, &[], &[option_yaml("worker", "worker_script", Some(&scripts.token))])?;
  let setup = Setup::new(&root, scripted_registry(&Arc::new(ClaudeAccountState::new()))?, &config)?;
  let mut frames = setup.features.store.subscribe("t1");
  let data = root.data_dir();
  fs::create_dir_all(&data)?;
  // The agent writes its result to the raw log, then stays alive. `exec` leaves the sleep as the group's only process.
  let result_line = serde_json::to_string(&result())?;
  let raw_log = data.join(RAW_LOG_NAME);
  // The launch creates the raw log before its process runs, so the silence rule reads it from the start.
  fs::write(&raw_log, "")?;
  let agent_script =
    format!("printf '%s\\n' '{result_line}' >> '{}'; exec sleep {HOLD_SECONDS}", raw_log.display());
  let agent = Command::new("/bin/sh")
    .args(["-c", &agent_script])
    .env(CHARLIEBOT_HOME_ENV, root.home())
    .process_group(0)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .spawn()?;
  let pid = agent.id();
  setup.guard.track(pid);
  let agent = Arc::new(Mutex::new(agent));
  let mut spec = setup.spec(&root, Some("worker"), None)?;
  spec.thread.pid = Some(pid);
  spec.thread.pid_start =
    charliebot_agents::transport::identity::pin_process_identity(pid).pid_start;
  spec.thread.started_at = Some(UtcDateTime::now());
  let task_worker =
    setup.worker(spec)?.with_hang_timeouts(Duration::from_millis(300), Duration::from_secs(2));
  // The agent is this test's child. The probe reaps it once it exits, so its group id then resolves to no process.
  let probe = Arc::clone(&agent);
  let is_alive = Arc::new(move || {
    let mut agent = probe.lock().expect("agent mutex is not poisoned");
    agent.try_wait().expect("the agent's exit status reads").is_none()
  });

  let exit_code = task_worker.resume(is_alive).await?;

  assert_eq!(exit_code, 0, "the raw log's result is a success");
  assert!(
    data.join(worker::HANG_DIAGNOSTICS_NAME).is_file(),
    "the diagnostics are written beside the events log"
  );
  // SAFETY: `kill` with signal 0 sends nothing and takes no pointer, so the call only probes the group.
  assert_eq!(
    unsafe { libc::kill(-(pid as libc::pid_t), 0) },
    -1,
    "the agent's process group is gone"
  );
  assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
  // The events log ends with its last persisted terminal event, which carries the scanned exit code. The completion
  // is only broadcast, so the thread channel carries it.
  let logged = read_events(&root.events_log())?;
  let persisted_terminal = logged.last().context("the events log ends with a terminal event")?;
  assert_eq!(persisted_terminal["type"], ET::SYSTEM);
  assert_eq!(persisted_terminal["subtype"], "hang_diagnostics");
  assert_eq!(persisted_terminal["exit_code"], exit_code);
  let mut broadcast = Vec::new();
  while let Ok(Some(frame)) = tokio::time::timeout(Duration::from_millis(200), frames.recv()).await
  {
    broadcast.push(serde_json::from_str::<Value>(&frame)?);
  }
  let completion = broadcast.last().context("the thread channel carries the completion")?;
  assert_eq!(completion["type"], ET::COMPLETE);
  assert_eq!(completion["exit_code"], exit_code);
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_reattached_silent_worker_uses_the_raw_log_budget_from_disk() -> anyhow::Result<()> {
  let root = Root::new()?;
  let scripts = Scripts::new(Vec::new());
  let config =
    config_text(&root, &[], &[option_yaml("worker", "worker_script", Some(&scripts.token))])?;
  let setup = Setup::new(&root, scripted_registry(&Arc::new(ClaudeAccountState::new()))?, &config)?;
  let data = root.data_dir();
  fs::create_dir_all(&data)?;
  let raw_path = data.join(RAW_LOG_NAME);
  fs::write(&raw_path, [])?;
  let _limit = charliebot_agents::transport::silence::test_silence_limit(
    &raw_path,
    Duration::from_millis(150),
  )?;
  let child = Command::new("/bin/sleep")
    .arg(HOLD_SECONDS.to_string())
    .env(CHARLIEBOT_HOME_ENV, root.home())
    .process_group(0)
    .spawn()?;
  let pid = child.id();
  setup.guard.track(pid);
  let child = Arc::new(Mutex::new(child));
  let identity = charliebot_agents::transport::identity::pin_process_identity(pid);
  let mut spec = setup.spec(&root, Some("worker"), None)?;
  spec.thread.pid = Some(pid);
  spec.thread.started_at = Some(UtcDateTime::now());
  spec.thread.pid_start = identity.pid_start;
  spec.thread.started_at = Some(UtcDateTime::now());
  tokio::time::sleep(Duration::from_millis(250)).await;

  let child_for_probe = Arc::clone(&child);
  let error = setup
    .worker(spec)?
    .resume(Arc::new(move || {
      child_for_probe
        .lock()
        .expect("the fake worker mutex is not poisoned")
        .try_wait()
        .expect("the fake worker exit status reads")
        .is_none()
    }))
    .await
    .expect_err("reattachment keeps the original raw-log silence budget");

  let message =
    error.downcast_ref::<SilentTurnError>().expect("the reattached silence ending keeps its type");
  assert!(message.to_string().contains("silence limit"), "{message}");
  assert!(message.to_string().contains("last progress at"), "{message}");
  assert_eq!(unsafe { libc::kill(-(pid as libc::pid_t), 0) }, -1);
  assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
  Ok(())
}

// ---------------------------------------------------------------------------
// The event line and the quota scan
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "integration"]
async fn test_error_event_with_quota_pattern_raises_and_persists() -> anyhow::Result<()> {
  let root = Root::new()?;
  let setup = Setup::new(
    &root,
    scripted_registry(&Arc::new(ClaudeAccountState::new()))?,
    &config_text(&root, &[], &[])?,
  )?;
  let task_worker = setup.worker(setup.spec(&root, None, None)?)?;
  let event =
    json!({"type": ET::ERROR, "message": "API Error: quota exceeded for project", "content": ""});

  let error = task_worker
    .process_event_for_test(event.clone(), None)
    .await
    .expect_err("the quota error ends the run");

  assert!(error.downcast_ref::<QuotaExhaustedError>().is_some());
  let logged = read_events(&root.events_log())?;
  assert_eq!(logged.len(), 1);
  assert_eq!(logged[0]["message"], event["message"]);
  Ok(())
}

/// The error event Antigravity's credits dialect emits ends the run as a spent quota the same way.
#[tokio::test]
#[ignore = "integration"]
async fn test_the_antigravity_credits_error_event_raises_quota_exhausted() -> anyhow::Result<()> {
  let root = Root::new()?;
  let setup = Setup::new(
    &root,
    scripted_registry(&Arc::new(ClaudeAccountState::new()))?,
    &config_text(&root, &[], &[])?,
  )?;
  let task_worker = setup.worker(setup.spec(&root, None, None)?)?;
  let message = "⚠ Your AI credits balance is too low to continue.";
  let event = json!({"type": ET::ERROR, "message": message, "content": message});

  let error = task_worker
    .process_event_for_test(event.clone(), None)
    .await
    .expect_err("the credits error ends the run");

  assert!(error.downcast_ref::<QuotaExhaustedError>().is_some());
  let logged = read_events(&root.events_log())?;
  assert_eq!(logged.len(), 1);
  assert_eq!(logged[0]["message"], event["message"]);
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn test_a_rejected_rate_limit_event_without_a_relay_watch_raises_with_its_reset()
-> anyhow::Result<()> {
  let root = Root::new()?;
  let setup = Setup::new(
    &root,
    scripted_registry(&Arc::new(ClaudeAccountState::new()))?,
    &config_text(&root, &[], &[])?,
  )?;
  let task_worker = setup.worker(setup.spec(&root, None, None)?)?;
  // 2030-01-01T05:00:00Z.
  let resets_at = 1_893_512_400_i64;
  let event = json!({
    "type": ET::RATE_LIMIT_EVENT,
    "rate_limit_info": {"status": "rejected", "rateLimitType": "five_hour", "resetsAt": resets_at},
  });

  let error =
    task_worker.process_event_for_test(event, None).await.expect_err("the rejection ends the run");

  let quota =
    error.downcast_ref::<QuotaExhaustedError>().context("the rejection is a quota error")?;
  assert_eq!(quota.resets_at, Some(OffsetDateTime::from_unix_timestamp(resets_at)?));
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn test_a_rejected_rate_limit_event_under_a_relay_watch_never_raises() -> anyhow::Result<()> {
  let root = Root::new()?;
  let setup = Setup::new(
    &root,
    scripted_registry(&Arc::new(ClaudeAccountState::new()))?,
    &config_text(&root, &[], &[])?,
  )?;
  let task_worker = setup.worker(setup.spec(&root, None, None)?)?;
  let event = json!({
    "type": ET::RATE_LIMIT_EVENT,
    "rate_limit_info": {"status": "rejected", "rateLimitType": "five_hour", "resetsAt": 1_893_512_400_i64},
  });
  let mut watch = RecordingWatch::default();

  let terminate = task_worker.process_event_for_test(event.clone(), Some(&mut watch)).await?;

  assert!(!terminate);
  let seen = watch.seen.lock().expect("seen mutex is not poisoned").clone();
  assert_eq!(seen.len(), 1);
  assert_eq!(seen[0]["rate_limit_info"], event["rate_limit_info"]);
  let logged = read_events(&root.events_log())?;
  assert_eq!(logged[0]["type"], ET::RATE_LIMIT_EVENT);
  Ok(())
}

// ---------------------------------------------------------------------------
// The task build for a non-Claude backend
// ---------------------------------------------------------------------------

#[test]
#[ignore = "integration"]
fn anthropic_compatible_option_requires_a_resolved_model_and_keeps_its_endpoint()
-> anyhow::Result<()> {
  let root = Root::new()?;
  fs::create_dir_all(root.home())?;
  let option = option_yaml("anthro", "cc-anthropic-compatible", None);
  fs::write(root.home().join("config.yaml"), config_text(&root, &[], &[option])?)?;
  let mut registry = RuntimeHooks::new();
  charliebot_tasks::test_support::empty_memory::register(&mut registry)
    .expect("the memory entries reader registers");
  registry.install_package("backends.anthropic_compatible", anthropic_compatible::register)?;
  let config = registry.load_config(&root.home())?;

  let refused =
    charliebot_tasks::spawner_backends::resolve_backend_option(&config, "anthro", Some(""));
  assert_eq!(refused.unwrap_err().to_string(), "resolved model is required");

  let option = charliebot_tasks::spawner_backends::resolve_backend_option(
    &config,
    "anthro",
    Some("resolved-model"),
  )?;

  assert_eq!(option.model, "resolved-model");
  assert_eq!(option.type_fields["api_base"].as_str(), Some("https://api.synthetic.example"));
  assert_eq!(option.type_fields["context_window"].as_u64(), Some(409_600));
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn test_non_claude_task_build_receives_no_claude_account() -> anyhow::Result<()> {
  for backend_type in ["codex", "cc-anthropic-compatible"] {
    let root = Root::new()?;
    let scripts = Scripts::new(vec![exits(&[assistant_text("done")], 0)]);
    let config =
      config_text(&root, &[], &[option_yaml("variant", backend_type, Some(&scripts.token))])?;
    let setup =
      Setup::new(&root, scripted_registry(&Arc::new(ClaudeAccountState::new()))?, &config)?;
    let task_worker = setup.worker(setup.spec(&root, Some("variant"), None)?)?;

    assert_eq!(task_worker.run().await?, 0, "{backend_type}");

    let builds = scripts.builds();
    assert!(builds[0].args.backend_kwargs.get("claude_account").is_none(), "{backend_type}");
  }
  Ok(())
}

// ---------------------------------------------------------------------------
// Devin rate-limit retries
// ---------------------------------------------------------------------------

/// The fake `devin` CLI: its print mode and its ACP server both answer from the staged responses.
const FAKE_DEVIN: &str = include_str!("../../../backends/all/tests/fixtures/fake_devin.sh");
/// The recorded incident: devin's `cognition.ai/retryable` rate-limit rejection with a 22-second reset, as the ACP
/// session/prompt error object carries it.
const DEVIN_INCIDENT: &str = r#"{"code":-32000,"message":"Reached free model rate limit. Upgrade to Max for higher limits, or switch to a different model. Your limit will reset in 22 seconds.","data":{"cognition.ai/errorKind":"unavailable","cognition.ai/retryable":true}}"#;

/// The JSON-RPC error object of a devin turn that hit a temporary gateway outage, as the incident's session recorded it.
const DEVIN_TEMPORARY: &str = r#"{"code":-32000,"message":"API Error: litellm.ServiceUnavailableError: Vertex_ai_betaException - UNAVAILABLE - The service is currently unavailable."}"#;

/// The fake `devin` binary in `dir`, with its staged-response contract.
fn stage_fake_devin(dir: &Path) -> anyhow::Result<()> {
  fs::create_dir_all(dir)?;
  write_executable(&dir.join("devin"), FAKE_DEVIN);
  Ok(())
}

/// Stages `responses/<call>/` of the fake devin: its ACP error object (`error.json`, when `error` is not empty), its exit
/// code and, on `succeeded`, its answer.
fn stage_devin_response(
  dir: &Path,
  call: usize,
  error: &str,
  exit_code: i32,
  succeeded: bool,
) -> anyhow::Result<()> {
  let response = dir.join("responses").join(call.to_string());
  fs::create_dir_all(&response)?;
  if !error.is_empty() {
    fs::write(response.join("error.json"), error)?;
  }
  fs::write(response.join("exit_code"), exit_code.to_string())?;
  if succeeded {
    fs::write(response.join("answer.txt"), "The number is 41.\n")?;
  }
  Ok(())
}

/// The fake-program helper of `charliebot-agents`.
fn fake_program_bin() -> PathBuf {
  charliebot_shell_harness::built_binary("fake_program")
}

/// A Setup whose registry serves the fake devin in `fake_bin` as the `devin` type and its only option.
fn devin_setup(root: &Root, fake_bin: &Path) -> anyhow::Result<Setup> {
  test_final_stdout::use_final_stdout_supervisor(fake_program_bin());
  DEVIN_HOST.with(|cell| {
    *cell.borrow_mut() = Some(CliHost { path: fake_bin.display().to_string(), home: root.home() })
  });
  let mut registry = RuntimeHooks::new();
  charliebot_tasks::test_support::empty_memory::register(&mut registry)
    .expect("the memory entries reader registers");
  registry.install_package("test.devin", register_test_devin)?;
  let config = config_text(root, &[], &[option_yaml("devin", "devin", None)])?;
  Setup::new(root, registry, &config)
}

/// A Setup whose registry serves the fake devin as `devin` and `devin2`, the two members of the pool `devins`.
fn devin_pool_setup(root: &Root, fake_bin: &Path) -> anyhow::Result<Setup> {
  test_final_stdout::use_final_stdout_supervisor(fake_program_bin());
  DEVIN_HOST.with(|cell| {
    *cell.borrow_mut() = Some(CliHost { path: fake_bin.display().to_string(), home: root.home() })
  });
  let mut registry = RuntimeHooks::new();
  charliebot_tasks::test_support::empty_memory::register(&mut registry)?;
  charliebot_agents::model_pool::register(&mut registry)?;
  registry.install_package("test.devin", register_test_devin)?;
  // The other member runs under a login of its own: a refusal holds its login's quota.
  let other = format!(
    "{}      data_home: {}\n",
    option_yaml("devin2", "devin", None),
    root.path().join("devin2-login").display()
  );
  let first = format!("{}      billing: payg\n", option_yaml("devin", "devin", None));
  let options = [first, format!("{other}      billing: payg\n")];
  let mut config = config_text(root, &[], &options)?;
  config.push_str("  pools:\n    - {id: devins, label: devins, members: [devin, devin2]}\n");
  Setup::new(root, registry, &config)
}

/// A devin run that recovery follows again, whose log then delivers a rate limit, holds its model until the stated
/// reset.
#[tokio::test]
#[ignore = "integration"]
async fn a_resumed_devin_worker_holds_its_model_until_the_stated_reset() -> anyhow::Result<()> {
  let root = Root::new()?;
  let fake_bin = root.path().join("fake-bin");
  stage_fake_devin(&fake_bin)?;
  let setup = devin_setup(&root, &fake_bin)?;
  let store = &setup.features.store;
  let session_id = store
    .create_task(
      CreateTask {
        request_id: "t1".to_string(),
        task_parent_id: None,
        profile: TaskProfile::Worker,
        task: Some(TaskSpec { goal: "t1".to_string(), ..TaskSpec::default() }),
        name: Some("S".to_string()),
        backend: Some("devin".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await?
    .id;
  let run = RunRecord {
    backend: Some("devin".to_string()),
    model: Some("test-model".to_string()),
    ..synthetic_run(&session_id, "t1", RunKind::Work)
  };
  let guard = store.control_lock().await;
  store.register_run_locked(&guard, &session_id, run, None).await?;
  drop(guard);
  let mut process =
    Command::new("/bin/sleep").arg(HOLD_SECONDS.to_string()).process_group(0).spawn()?;
  setup.guard.track(process.id());
  let pid_start = identity::pin_process_identity(process.id())
    .pid_start
    .context("the process has a stat line")?;
  store.record_launch(&session_id, "t1", process.id(), &pid_start).await?;
  process.kill()?;
  process.wait()?;
  let run_dir = store.run_dir(&session_id, "t1");
  fs::create_dir_all(&run_dir)?;
  // The log as a devin turn leaves it: the input log names the prompt, and the output answers it with the refusal.
  fs::write(run_dir.join(MIDTURN_INPUT_LOG_NAME), "{\"key\":\"4\",\"inputs\":[]}\n")?;
  let session = r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"devin-acp-fake"}}"#;
  let refusal = DEVIN_INCIDENT.replace("22 seconds", "600 seconds");
  let answer = format!(r#"{{"jsonrpc":"2.0","id":4,"error":{refusal}}}"#);
  fs::write(run_dir.join(RAW_LOG_NAME), format!("{session}\n{answer}\n"))?;
  let started = UtcDateTime::now();

  let mut counters = PassCounters::default();
  recovery::reconcile_node(
    &setup.features,
    &setup.tasks.adapter,
    &session_id,
    &mut counters,
    None,
    None,
  )
  .await?;
  settle_until(|| Ok(!setup.tasks.adapter.drives_a_run_of_for_test(&session_id))).await?;

  let held = setup
    .tasks
    .pool
    .ledger()
    .active(&QuotaBucketKey::Option { option_id: "devin".to_string() }, UtcDateTime::now())?
    .context("the refused model is held")?;
  let remaining = held.out_until.into_inner() - started.into_inner();
  assert!(
    remaining > TimeDuration::minutes(9) && remaining < TimeDuration::minutes(11),
    "{remaining}"
  );
  Ok(())
}

/// A run that recovery follows again, whose waits are all used, fails over to the pool's other member. The waits it made
/// before the restart count.
#[tokio::test]
#[ignore = "integration"]
async fn a_devin_run_with_used_up_waits_fails_over_to_the_next_member() -> anyhow::Result<()> {
  let root = Root::new()?;
  let fake_bin = root.path().join("fake-bin");
  stage_fake_devin(&fake_bin)?;
  stage_devin_response(&fake_bin, 1, "", 0, true)?;
  let setup = devin_pool_setup(&root, &fake_bin)?;
  let store = &setup.features.store;
  let session_id = store
    .create_task(
      CreateTask {
        request_id: "t1".to_string(),
        task_parent_id: None,
        profile: TaskProfile::Worker,
        task: Some(TaskSpec { goal: "t1".to_string(), ..TaskSpec::default() }),
        name: Some("S".to_string()),
        backend: Some("devins".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await?
    .id;
  let run = RunRecord {
    backend: Some("devin".to_string()),
    model: Some("test-model".to_string()),
    ..synthetic_run(&session_id, "t1", RunKind::Work)
  };
  let guard = store.control_lock().await;
  store.register_run_locked(&guard, &session_id, run, None).await?;
  drop(guard);
  let mut process =
    Command::new("/bin/sleep").arg(HOLD_SECONDS.to_string()).process_group(0).spawn()?;
  setup.guard.track(process.id());
  let pid_start = identity::pin_process_identity(process.id())
    .pid_start
    .context("the process has a stat line")?;
  store.record_launch(&session_id, "t1", process.id(), &pid_start).await?;
  process.kill()?;
  process.wait()?;
  let run_dir = store.run_dir(&session_id, "t1");
  fs::create_dir_all(&run_dir)?;
  let keys: String = (4..8).map(|id| format!("{{\"key\":\"{id}\",\"inputs\":[]}}\n")).collect();
  fs::write(run_dir.join(MIDTURN_INPUT_LOG_NAME), keys)?;
  let mut output =
    r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"devin-acp-fake"}}"#.to_string() + "\n";
  for id in 4..8 {
    output
      .push_str(&format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"error\":{DEVIN_REQUEST_LIMIT}}}\n"));
  }
  fs::write(run_dir.join(RAW_LOG_NAME), output)?;

  let mut counters = PassCounters::default();
  recovery::reconcile_node(
    &setup.features,
    &setup.tasks.adapter,
    &session_id,
    &mut counters,
    None,
    None,
  )
  .await?;
  settle_until(|| Ok(!setup.tasks.adapter.drives_a_run_of_for_test(&session_id))).await?;

  let runs = store.list_run_records_sync(&session_id)?;
  let retry = runs.iter().find(|run| run.retry_of_run_id.as_deref() == Some("t1"));
  assert_eq!(retry.and_then(|run| run.backend.as_deref()), Some("devin2"), "{runs:?}");
  Ok(())
}

/// The fake devin's call count after the run, read from `call-count`.
fn devin_call_count(fake_bin: &Path) -> anyhow::Result<String> {
  Ok(fs::read_to_string(fake_bin.join("call-count"))?.trim().to_string())
}

/// The request-limit refusal of a run of 2026-12-27.
const DEVIN_REQUEST_LIMIT: &str = r#"{"code":-32010,"message":"Reached request rate limit. Please switch to a different model or contact support. Your limit will reset in 15 seconds (at 05:40 UTC).","data":{"cognition.ai/errorKind":"unavailable","cognition.ai/retryable":true}}"#;

/// Stages the one process of a devin run whose first `refusals` prompts `error` refuses, and whose later prompt answers.
fn stage_refused_prompts(dir: &Path, error: &str, refusals: usize) -> anyhow::Result<()> {
  stage_devin_response(dir, 1, "", 0, true)?;
  for id in 4..4 + refusals {
    fs::write(dir.join("responses/1").join(format!("error.{id}.json")), error)?;
  }
  Ok(())
}

/// The prompts the fake devin's first process received.
fn devin_prompt_count(fake_bin: &Path) -> anyhow::Result<usize> {
  let requests = fs::read_to_string(fake_bin.join("call-1-requests.txt"))?;
  Ok(requests.lines().filter(|line| line.contains("\"session/prompt\"")).count())
}

/// A worker run on its own waits out up to twelve refusals in a row on one process and conversation, then ends well.
#[tokio::test(start_paused = true)]
#[ignore = "integration"]
async fn a_devin_worker_waits_out_the_request_limit_in_its_own_session() -> anyhow::Result<()> {
  for refusals in [4, 12] {
    let root = Root::new()?;
    let fake_bin = root.path().join("fake-bin");
    stage_fake_devin(&fake_bin)?;
    stage_refused_prompts(&fake_bin, DEVIN_REQUEST_LIMIT, refusals)?;
    let setup = devin_setup(&root, &fake_bin)?;
    let task_worker = setup.worker(setup.spec(&root, Some("devin"), None)?)?;

    assert_eq!(task_worker.run().await?, 0);
    assert_eq!(devin_call_count(&fake_bin)?, "1");
    assert_eq!(devin_prompt_count(&fake_bin)?, refusals + 1);
  }
  Ok(())
}

/// The thirteenth refusal in a row ends the run with the agent's error, and no new conversation starts.
#[tokio::test(start_paused = true)]
#[ignore = "integration"]
async fn a_devin_worker_fails_once_its_waits_are_used_up() -> anyhow::Result<()> {
  let root = Root::new()?;
  let fake_bin = root.path().join("fake-bin");
  stage_fake_devin(&fake_bin)?;
  stage_refused_prompts(&fake_bin, DEVIN_REQUEST_LIMIT, 13)?;
  let setup = devin_setup(&root, &fake_bin)?;
  let task_worker = setup.worker(setup.spec(&root, Some("devin"), None)?)?;

  let error = task_worker.run().await.expect_err("the run ends in the rate-limit failure");

  assert!(error.downcast_ref::<QuotaExhaustedError>().is_some(), "{error}");
  assert!(error.to_string().contains("Reached request rate limit"), "{error}");
  assert_eq!(devin_call_count(&fake_bin)?, "1");
  assert_eq!(devin_prompt_count(&fake_bin)?, 13);
  Ok(())
}

/// A free model's reset 31 minutes away is waited out by a worker on its own, in one process, and ends well. With
/// another pool member the refusal ends the turn at once, so that member can take over.
#[tokio::test(start_paused = true)]
#[ignore = "integration"]
async fn a_devin_worker_waits_a_far_free_model_reset_only_on_its_own() -> anyhow::Result<()> {
  let refusal = DEVIN_INCIDENT.replace("22 seconds", "31 minutes");
  for pooled in [false, true] {
    let root = Root::new()?;
    let fake_bin = root.path().join("fake-bin");
    stage_fake_devin(&fake_bin)?;
    stage_refused_prompts(&fake_bin, &refusal, 1)?;
    let setup =
      if pooled { devin_pool_setup(&root, &fake_bin)? } else { devin_setup(&root, &fake_bin)? };
    let mut spec = setup.spec(&root, Some("devin"), None)?;
    if pooled {
      spec.session_meta.as_mut().context("the spec has session metadata")?.backend =
        "devins".to_string();
    }
    let outcome = setup.worker(spec)?.run().await;

    assert_eq!(devin_call_count(&fake_bin)?, "1");
    if pooled {
      assert!(outcome.is_err(), "{outcome:?}");
      assert_eq!(devin_prompt_count(&fake_bin)?, 1);
    } else {
      assert_eq!(outcome?, 0);
      assert_eq!(devin_prompt_count(&fake_bin)?, 2);
    }
  }
  Ok(())
}

/// A free model's short reset is waited out in place, and new runs see the member as cooling meanwhile.
#[tokio::test(start_paused = true)]
#[ignore = "integration"]
async fn a_devin_worker_waiting_on_a_free_model_cools_it_for_other_runs() -> anyhow::Result<()> {
  let root = Root::new()?;
  let fake_bin = root.path().join("fake-bin");
  stage_fake_devin(&fake_bin)?;
  stage_refused_prompts(&fake_bin, &DEVIN_INCIDENT.replace("22 seconds", "4 minutes"), 1)?;
  let setup = devin_setup(&root, &fake_bin)?;
  let store = &setup.features.store;
  let session_id = store
    .create_task(
      CreateTask {
        request_id: "t1".to_string(),
        task_parent_id: None,
        profile: TaskProfile::Worker,
        task: Some(TaskSpec { goal: "t1".to_string(), ..TaskSpec::default() }),
        name: Some("S".to_string()),
        backend: Some("devin".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await?
    .id;
  let mut spec = setup.spec(&root, Some("devin"), None)?;
  spec.thread.session_id = session_id.clone();
  // The mid-turn registry is process-wide and keyed by run id, and this run takes live input.
  spec.thread.id = "run-free-model-wait".to_string();
  spec.session_meta = Some(store.load_task_meta(&session_id).await?);
  let mut task_worker = setup.worker(spec)?;
  task_worker.set_pool(Arc::clone(&setup.tasks.pool));

  assert_eq!(task_worker.run().await?, 0);

  setup
    .tasks
    .pool
    .ledger()
    .active(&QuotaBucketKey::Option { option_id: "devin".to_string() }, UtcDateTime::now())?
    .context("the refused model is held")?;
  Ok(())
}

/// A worker on a single backend whose attempt fails temporarily reruns the same input on that backend once, and the run
/// completes without an error.
#[tokio::test(start_paused = true)]
#[ignore = "integration"]
async fn a_devin_worker_reruns_a_temporary_failure_on_its_backend() -> anyhow::Result<()> {
  let root = Root::new()?;
  let fake_bin = root.path().join("fake-bin");
  stage_fake_devin(&fake_bin)?;
  stage_devin_response(&fake_bin, 1, DEVIN_TEMPORARY, 1, false)?;
  stage_devin_response(&fake_bin, 2, "", 0, true)?;
  let setup = devin_setup(&root, &fake_bin)?;
  let task_worker = setup.worker(setup.spec(&root, Some("devin"), None)?)?;

  assert_eq!(task_worker.run().await?, 0);
  assert_eq!(devin_call_count(&fake_bin)?, "2");
  Ok(())
}

/// After the initial attempt and its three temporary retries all fail, the run ends with the original error.
#[tokio::test(start_paused = true)]
#[ignore = "integration"]
async fn a_devin_worker_surfaces_a_temporary_failure_after_its_retries() -> anyhow::Result<()> {
  let root = Root::new()?;
  let fake_bin = root.path().join("fake-bin");
  stage_fake_devin(&fake_bin)?;
  for call in 1..=4 {
    stage_devin_response(&fake_bin, call, DEVIN_TEMPORARY, 1, false)?;
  }
  let setup = devin_setup(&root, &fake_bin)?;
  let task_worker = setup.worker(setup.spec(&root, Some("devin"), None)?)?;

  let error = task_worker.run().await.expect_err("the run ends in the temporary failure");

  assert!(error.to_string().contains("currently unavailable"), "{error}");
  assert_eq!(devin_call_count(&fake_bin)?, "4");
  Ok(())
}

/// A request error is not temporary: the run fails on its first attempt, with no rerun.
#[tokio::test(start_paused = true)]
#[ignore = "integration"]
async fn a_devin_worker_fails_a_request_error_on_its_first_attempt() -> anyhow::Result<()> {
  let root = Root::new()?;
  let fake_bin = root.path().join("fake-bin");
  stage_fake_devin(&fake_bin)?;
  stage_devin_response(
    &fake_bin,
    1,
    r#"{"code":-32000,"message":"API Error: 400 BadRequest: invalid model name"}"#,
    1,
    false,
  )?;
  stage_devin_response(&fake_bin, 2, "", 0, true)?;
  let setup = devin_setup(&root, &fake_bin)?;
  let task_worker = setup.worker(setup.spec(&root, Some("devin"), None)?)?;

  let outcome = task_worker.run().await;

  assert!(!matches!(outcome, Ok(0)), "a request error does not complete the run: {outcome:?}");
  assert_eq!(devin_call_count(&fake_bin)?, "1");
  Ok(())
}

/// A reset beyond the five-minute wait limit is not waited out, but it still reaches the error's `resets_at`. The
/// pool therefore cools at the reset the backend stated rather than the thirty-minute default.
#[tokio::test(start_paused = true)]
#[ignore = "integration"]
async fn a_devin_worker_keeps_a_reset_over_the_wait_limit_for_the_cooldown() -> anyhow::Result<()> {
  let root = Root::new()?;
  let fake_bin = root.path().join("fake-bin");
  stage_fake_devin(&fake_bin)?;
  stage_devin_response(
    &fake_bin,
    1,
    &DEVIN_INCIDENT.replace("22 seconds", "600 seconds"),
    1,
    false,
  )?;
  let setup = devin_setup(&root, &fake_bin)?;
  let task_worker = setup.worker(setup.spec(&root, Some("devin"), None)?)?;
  let started = OffsetDateTime::now_utc();

  let error = task_worker.run().await.expect_err("the run ends in the rate-limit failure");

  let quota =
    error.downcast_ref::<QuotaExhaustedError>().expect("the run failure keeps its quota error");
  let remaining = quota.resets_at.expect("the parsed reset reaches the cooldown") - started;
  assert!(
    remaining > TimeDuration::minutes(9) && remaining < TimeDuration::minutes(11),
    "{remaining}"
  );
  assert!(!quota.to_string().contains("automatic retries ran out"), "{quota}");
  assert_eq!(devin_call_count(&fake_bin)?, "1");
  Ok(())
}

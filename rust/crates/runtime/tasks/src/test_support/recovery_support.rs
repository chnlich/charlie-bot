#![allow(dead_code)]
//! Fixtures of the startup-recovery tests (`tests/recovery.rs`): the task-execution stack over a temporary home, the
//! scripted `/bin/sh` backend, a fault seam on the run-finish completion, and a capture of the node pass's log events.

use super::NoPendingTriggers;
use super::process_guard::ProcessGroupGuard;
use super::process_guard::report_cleanup_error as report_process_scan_error;
pub use super::synthetic_outputs::task_spec_markdown;
use super::synthetic_outputs::write_synthetic_conclusion;
use charliebot_store::test_doubles::{CopySessionAnchor, InertHooks};

use charliebot_core::git::{REMOTE_NAME, remote_ref};
use charliebot_core::running_release::BINARY_NAME;
pub use charliebot_core::test_support::LogCapture;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::OpenOptions;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use anyhow::Context;
use std::time::{Duration, Instant, SystemTime};

use crate::completion::{PendingTriggerCancel, TaskCompletion};
use crate::dispatch::{Dispatcher, RunFinishedCompletion};
use crate::execution::{FreeDiskProbe, TaskExecutionAdapter, free_disk_gib};
use crate::master_queue::MasterQueue;
use crate::recovery::{self, PassCounters};
use crate::task_runtime::TaskRuntime;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use charliebot_agents::backend_pool::{BackendPool, build_pool};
use charliebot_agents::quota_ledger::LedgerEntry;
use charliebot_agents::slot_reservation::herd_reservation_enabled;
use charliebot_agents::usage::SessionUsage;
use charliebot_compat::mimetypes_table::APPLICATION_JSON;
use charliebot_compat::responses::Failure;
use charliebot_core::accounts::AccountsConfig;
use charliebot_core::config::PoolBilling;
use charliebot_core::config::RemoteRunConfig;
use charliebot_core::config::{
  BackendOption, BackendsConfig, CONFIG_FILENAME, CallClass, CallTarget, CallsConfig,
  CharlieBotConfig, PathsConfig, PoolConfig, PoolMember, Sections, ServerConfig, UiConfig,
};
use charliebot_core::credentials::load_credentials;
use charliebot_core::event_types;
use charliebot_core::git::worktree_add_new_branch_args;
use charliebot_core::home::CHARLIEBOT_HOME_ENV;
use charliebot_core::hot_reload::HotReload;
use charliebot_core::proc_identity;
use charliebot_core::repo_root::RepoRoot;
use charliebot_core::run_token::{CALLER_SESSION_HEADER, SESSION_ID_ENV};
use charliebot_core::slot::QuotaBucketKey;
use charliebot_services::HookError;
use charliebot_services::RuntimeHooks;
use charliebot_services::RuntimeServices;
use charliebot_services::StartupStop;
use charliebot_services::backend::FinalStdoutOutcome;
use charliebot_services::backend::ReviewImageReads;
use charliebot_services::backend::{
  AgentBackend, BackendFactory, BackendLifecycle, BackendTraits, BackendTypeRegistration, Env,
  LaunchArgs, ResumeStyle, Translate, TransportKind,
};
use charliebot_services::child_env::AgentBaseEnvironment;
use charliebot_services::hooks::FeatureContext;
use charliebot_services::sequence::{
  QuotaFailure, SequenceBinding, SequenceCompletion, SequenceController, SequenceTree,
};
use charliebot_services::templating::Templating;
use charliebot_store::ChatEvent;
use charliebot_store::RuntimeEventHooks;
use charliebot_store::control_events::REPORT_TO_FIELD;
use charliebot_store::metadata::ColdReadSpec;
use charliebot_store::metadata::TaskType;
use charliebot_store::metadata::{
  COLD_READ_PAGE_PATH_FIELD, SessionMetadata, TASK_TYPE_FIELD, TaskProfile, TaskSpec, UtcDateTime,
};
use charliebot_store::run_records;
use charliebot_store::run_records::{RunKind, RunOutcome, RunOutcomeKind, RunRecord};
use charliebot_store::{
  CreateTask, EmptyRuntimeEventHooks, Store, StoreError, StoreHooks, StoreResult, TaskCaller,
};
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};
use serde_yaml::{Mapping, Value as YamlValue};
use tempfile::TempDir;
use tower::ServiceExt;

mod controllers;
mod disk_stacks;
mod scripted_stacks;
pub use controllers::*;
use controllers::{
  probe_log_path, read_marker_at, register_loop_controller, register_probe_controller,
  write_marker_at,
};
pub use scripted_stacks::{stack_serving, stack_with_pool};

/// The bound a wait for a session's runs uses. The integration runner shares its CPUs with the build and the other
/// selected tests, so a state that takes milliseconds locally can take seconds there.
const TEST_DEADLINE: Duration = Duration::from_secs(120);

/// The backend type every synthetic option of these tests uses.
pub const BACKEND_TYPE: &str = "recovery_script";

/// A scripted backend type whose resumed conversation keeps the instruction text of its first launch
/// (`BackendTraits::resume_reloads_instructions` is false).
pub const FIXED_INSTRUCTIONS_BACKEND_TYPE: &str = "recovery_script_fixed_instructions";

/// A scripted backend type named for an improve member kind (`codex`), so a keyed improve-host session
/// on it passes the improve member-kind rule. `BACKEND_TYPE` has no member kind and is refused there.
pub const IMPROVE_KIND_BACKEND_TYPE: &str = charliebot_core::backend_types::CODEX;
/// A scripted backend type whose resumed worker conversation receives the resuming launch's instructions.
pub const WORKER_RELOAD_BACKEND_TYPE: &str = "recovery_script_worker_reload";

/// The option the synthetic nodes are created with.
pub const BACKEND_ID: &str = "fake";

/// The option field of a fixed script (`script_option`).
const SCRIPT_FIELD: &str = "script";
/// The option field that names a test's script queue (`Scripts`).
pub const TOKEN_FIELD: &str = "token";

/// One test's scripted processes: the script each launched process takes, in order, and what each process was given.
#[derive(Default)]
struct ScriptRun {
  scripts: Mutex<VecDeque<String>>,
  builds: Mutex<Vec<Build>>,
}

static SCRIPT_RUNS: LazyLock<Mutex<BTreeMap<String, Arc<ScriptRun>>>> =
  LazyLock::new(Mutex::default);
static NEXT_TOKEN: AtomicUsize = AtomicUsize::new(0);

/// One build of a scripted backend: the launch it was given, and the prompt its process was sent.
#[derive(Clone)]
pub struct Build {
  pub launch: LaunchArgs,
  pub prompt: Arc<Mutex<Option<String>>>,
}

impl Build {
  /// Whether the prompt its process was sent contains `text`.
  pub fn prompt_contains(&self, text: &str) -> bool {
    self
      .prompt
      .lock()
      .expect("prompt mutex is not poisoned")
      .as_deref()
      .is_some_and(|prompt| prompt.contains(text))
  }
}

/// The scripts of one test: one script per launched process, taken in order by every option that names this queue's
/// token.
pub struct Scripts {
  token: String,
  run: Arc<ScriptRun>,
}

impl Scripts {
  pub fn new(scripts: Vec<String>) -> Self {
    let token = format!("recovery-test-{}", NEXT_TOKEN.fetch_add(1, Ordering::Relaxed));
    let run = Arc::new(ScriptRun { scripts: Mutex::new(scripts.into()), builds: Mutex::default() });
    SCRIPT_RUNS
      .lock()
      .expect("script registry is not poisoned")
      .insert(token.clone(), Arc::clone(&run));
    Self { token, run }
  }

  /// A backend option of `backend_type` whose builds take this queue's scripts.
  pub fn option(&self, id: &str, backend_type: &str) -> BackendOption {
    let mut type_fields = Mapping::new();
    type_fields
      .insert(YamlValue::String(TOKEN_FIELD.to_string()), YamlValue::String(self.token.clone()));
    BackendOption {
      id: id.to_string(),
      label: id.to_string(),
      prompt_overlay: None,
      billing: None,
      model: format!("{id}-model"),
      backend_type: backend_type.to_string(),
      type_fields,
      visible: true,
      manager_turns_only: false,
    }
  }

  pub fn builds(&self) -> Vec<Build> {
    self.run.builds.lock().expect("builds mutex is not poisoned").clone()
  }
}

/// Builds a scripted backend: from the option's fixed `script` field, or from the next script of the queue its token
/// names. A queue's process is recorded with its launch arguments when it launches.
pub struct ScriptFactory;

impl BackendFactory for ScriptFactory {
  fn build(
    &self,
    option: Option<&BackendOption>,
    _cfg: &CharlieBotConfig,
    launch: LaunchArgs,
  ) -> anyhow::Result<Box<dyn AgentBackend>> {
    let option = option.context("scripted backend requires an option")?;
    let prompt = Arc::new(Mutex::new(None));
    if let Some(script) = option.type_fields.get(YamlValue::String(SCRIPT_FIELD.to_string())) {
      let script = script.as_str().context("scripted option has a non-string script")?.to_string();
      return Ok(Box::new(ScriptBackend {
        script: Script::Fixed(script),
        launch,
        prompt,
        final_stdout: option
          .type_fields
          .get("final_stdout")
          .and_then(YamlValue::as_bool)
          .unwrap_or(false),
      }));
    }
    let token = option
      .type_fields
      .get(YamlValue::String(TOKEN_FIELD.to_string()))
      .and_then(YamlValue::as_str)
      .context("scripted option names neither a script nor a token")?;
    let run = SCRIPT_RUNS
      .lock()
      .expect("script registry is not poisoned")
      .get(token)
      .cloned()
      .with_context(|| format!("no scripts registered for token {token}"))?;
    Ok(Box::new(ScriptBackend { script: Script::Queue(run), launch, prompt, final_stdout: false }))
  }
}

/// Where a build's script comes from. A queue's next script is taken when the build launches a process; a build that
/// only translates output never launches one, as the worker's translator does.
enum Script {
  Fixed(String),
  Queue(Arc<ScriptRun>),
}

struct ScriptBackend {
  script: Script,
  launch: LaunchArgs,
  prompt: Arc<Mutex<Option<String>>>,
  final_stdout: bool,
}

impl AgentBackend for ScriptBackend {
  fn instructions_target(&self) -> Option<(&'static str, &'static str)> {
    None
  }

  fn prepare_transport(&mut self, _log_dir: &Path) -> anyhow::Result<()> {
    Ok(())
  }

  fn build_command(&self, prompt: &str) -> anyhow::Result<Vec<String>> {
    let script = match &self.script {
      Script::Fixed(script) => script.clone(),
      Script::Queue(run) => {
        let script = run.scripts.lock().expect("scripts mutex is not poisoned").pop_front();
        let script = script.context("the scripted backend ran out of scripts")?;
        run
          .builds
          .lock()
          .expect("builds mutex is not poisoned")
          .push(Build { launch: self.launch.clone(), prompt: Arc::clone(&self.prompt) });
        script
      }
    };
    *self.prompt.lock().expect("prompt mutex is not poisoned") = Some(prompt.to_string());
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
    if self.final_stdout { TransportKind::FinalStdout } else { TransportKind::RawLog }
  }

  /// A FinalStdout script has no Devin store. This path names none that exists, so its progress is `None` and the
  /// silence rule judges the turn from its start, as it does for a Devin store Devin has not created yet.
  fn session_store(&self) -> anyhow::Result<Option<PathBuf>> {
    Ok(Some(PathBuf::from("/synthetic/scripted/sessions.db")))
  }

  fn session_store_model(&self) -> Option<&str> {
    Some("scripted-model")
  }

  fn finish_final_stdout(
    &mut self,
    stdout: &str,
    _stderr: &str,
    exit_code: i32,
  ) -> FinalStdoutOutcome {
    let events = if exit_code == 0 {
      serde_json::from_str(stdout).expect("a scripted success writes its events as a JSON array")
    } else {
      vec![serde_json::json!({"type": "error", "message": format!("scripted exited {exit_code}")})]
    };
    FinalStdoutOutcome { events, exit_code, guard_error: None }
  }
}

struct IdentityTranslate;

impl Translate for IdentityTranslate {
  fn translate(&mut self, raw: Value) -> anyhow::Result<Vec<Value>> {
    Ok(vec![raw])
  }
}

/// Registers the scripted backend types. Their review runs read images unless an option sets
/// `enable_review_image_reads: false` (`script_option_without_image_reads`).
pub fn register_scripted_backend(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  for (type_name, resume_reloads_instructions, worker_resume_reloads_instructions) in [
    (BACKEND_TYPE, true, false),
    (FIXED_INSTRUCTIONS_BACKEND_TYPE, false, false),
    (IMPROVE_KIND_BACKEND_TYPE, true, false),
    (WORKER_RELOAD_BACKEND_TYPE, true, true),
  ] {
    registry.backend_type(BackendTypeRegistration {
      type_name,
      traits: BackendTraits {
        review_image_reads: ReviewImageReads::ReadTool { per_option: true },
        resume: ResumeStyle::CliFlag,
        restart_reattach: false,
        preassigned_session_id: false,
        family_prefix: None,
        manual_compact: false,
        compact_hint: None,
        resume_reloads_instructions,
        worker_resume_reloads_instructions,
      },
      option_model: |_| Ok(()),
      factory: Arc::new(ScriptFactory),
      lifecycle: None,
      translate_fallback: false,
    })?;
  }
  Ok(())
}

/// The recovery stack's registry: the scripted backend type, the synthetic loop controller and the backend pool's
pub type PackageRegistration = (&'static str, fn(&mut RuntimeHooks) -> Result<(), HookError>);

/// metadata slot (as the server registers it), plus the test's `extra` package when it has one.
fn registry(extra: Option<PackageRegistration>) -> anyhow::Result<RuntimeHooks> {
  let mut registry = RuntimeHooks::new();
  register_scripted_backend(&mut registry)?;
  registry.add_page_package("test.recovery_backend")?;
  register_loop_controller(&mut registry)?;
  registry.add_page_package("test.synthetic_loop")?;
  register_probe_controller(&mut registry)?;
  registry.add_page_package("test.synthetic_probe")?;
  charliebot_agents::backend_pool::register(&mut registry)?;
  registry.add_page_package(charliebot_agents::backend_pool::PACKAGE)?;
  // The `pool_member` session slot, which the server registers at startup: a pool-chosen delegation writes it.
  charliebot_agents::model_pool::register(&mut registry)?;
  registry.add_page_package("features.model_pool")?;
  // The worker's turn-end outputs check, which the tasks package registers at startup.
  crate::expected_outputs_turn::register(&mut registry)?;
  // The manager's memo-size check, which the tasks package registers at startup.
  crate::memo_size::register(&mut registry)?;
  // The review's turn-end verdict check, which the tasks package registers at startup.
  crate::review_verdict::register(&mut registry)?;
  // The taste hooks that a status set reads through its gloss gate, which the server registers at startup.
  super::passing_taste::register(&mut registry)?;
  registry.add_page_package("tests.taste")?;
  // The memory entries reader that the on-demand context reads on every turn, which the server registers at startup.
  super::empty_memory::register(&mut registry)?;
  // The plan-registry reader that an agent archive's plan blockers read, which the server registers at startup.
  super::plan_registry::register(&mut registry)?;
  if let Some((package, register)) = extra {
    register(&mut registry)?;
    registry.add_page_package(package)?;
  }
  Ok(registry)
}

/// A backend type over the scripted factory, for a test's own type names (the Claude account type takes its lifecycle).
pub fn scripted_type(
  type_name: &'static str,
  traits: BackendTraits,
  lifecycle: Option<Arc<dyn BackendLifecycle>>,
) -> BackendTypeRegistration {
  BackendTypeRegistration {
    type_name,
    traits,
    option_model: |_| Ok(()),
    factory: Arc::new(ScriptFactory),
    lifecycle,
    translate_fallback: false,
  }
}

/// A script that prints one successful result event carrying `text`.
pub fn result_script(text: &str) -> String {
  format!("printf '%s\\n' '{}'", json!({"type": "result", "subtype": "success", "result": text}))
}

/// The synthetic option a node runs on: a `/bin/sh` script that prints nothing.
/// A scripted option whose review runs cannot read images: its `enable_review_image_reads` is false.
pub fn script_option_without_image_reads(id: &str, script: &str) -> BackendOption {
  let mut option = script_option(id, script);
  option.type_fields.insert(
    YamlValue::String(charliebot_services::option_model::ENABLE_REVIEW_IMAGE_READS_KEY.to_string()),
    YamlValue::Bool(false),
  );
  option
}

pub fn script_option(id: &str, script: &str) -> BackendOption {
  let mut type_fields = Mapping::new();
  type_fields
    .insert(YamlValue::String("script".to_string()), YamlValue::String(script.to_string()));
  BackendOption {
    id: id.to_string(),
    label: id.to_string(),
    prompt_overlay: None,
    billing: None,
    model: format!("{id}-model"),
    backend_type: BACKEND_TYPE.to_string(),
    type_fields,
    visible: true,
    manager_turns_only: false,
  }
}

/// The id of the fixture's declared pool. The call classes the pool serves read it.
pub const DECLARED_POOL_ID: &str = "pool";

/// The pool named `pool` that `members` make up, and the call classes that read it. Without members
/// the fixture has no pool, and no call class reads one.
pub fn declared_pools(members: Vec<String>) -> (Vec<PoolConfig>, CallsConfig) {
  if members.is_empty() {
    return (Vec::new(), CallsConfig::default());
  }
  // A new session takes the first member, which `backends.calls.new_session` names here.
  let first = members[0].clone();
  let pools = vec![PoolConfig {
    id: DECLARED_POOL_ID.to_string(),
    label: "Pool".to_string(),
    members: members.into_iter().map(|backend| PoolMember { backend }).collect(),
    visible: true,
  }];
  let mut calls: Vec<(CallClass, CallTarget)> = [
    CallClass::Worker,
    CallClass::Improve,
    CallClass::Verify,
    CallClass::Review,
    CallClass::ColdRead,
    CallClass::Probe,
    CallClass::Autoname,
    CallClass::Triage,
  ]
  .map(|class| (class, CallTarget::Backend(DECLARED_POOL_ID.to_string())))
  .into_iter()
  .collect();
  calls.push((CallClass::NewSession, CallTarget::Backend(first)));
  (pools, calls.into_iter().collect())
}

fn config(
  home: &Path,
  options: Vec<BackendOption>,
  pool: Vec<String>,
  min_free_disk_gib: i64,
) -> CharlieBotConfig {
  let (pools, calls) = declared_pools(pool);
  CharlieBotConfig {
    charliebot_home: home.to_path_buf(),
    headless_chrome_bin: "/bin/false".to_string(),
    timezone: "UTC".to_string(),
    server: ServerConfig {
      host: "127.0.0.1".to_string(),
      port: 18650,
      subprocess_buffer_limit_mb: 1,
      session_memory_max_mb: 0,
      session_swap_max_mb: 0,
      public_url: None,
      session_tasks_max: 0,
      min_free_disk_gib,
      enable_session_cpu_weight: true,
      enable_session_io_weight: true,
      enable_local_work_guard: false,
      backend_check_exempt_files: Vec::new(),
      enable_foreground_guard_alert: false,
      enable_offline_shell: false,
    },
    paths: PathsConfig {
      workspace_dirs: Vec::new(),
      worktree_dir: home.join("worktrees").display().to_string(),
      scratch_dir: home.join("scripts").display().to_string(),
      secret_files: Vec::new(),
    },
    backends: BackendsConfig { entries: Default::default(), routing: None, options, pools, calls },
    ui: UiConfig { home_services: Vec::new(), user_name: None, known_terms: Vec::new() },
    remote_run: RemoteRunConfig::default(),
    github: Default::default(),
    linear: Default::default(),
    accounts: AccountsConfig::default(),
    sections: Sections::default(),
  }
}

/// The run-finish completion with a one-shot fault: the next successful finish's follow-up fails with the given
/// message, after the terminal fact and the run record have landed. Every other call delegates to the real completion.
pub struct FollowUpFault {
  inner: Arc<TaskCompletion>,
  remaining: AtomicUsize,
  message: Mutex<String>,
}

impl RunFinishedCompletion for FollowUpFault {
  fn after_run_finished<'a>(
    &'a self,
    session_id: &'a str,
    run_id: &'a str,
  ) -> BoxFuture<'a, StoreResult<()>> {
    Box::pin(async move {
      if self.remaining.load(Ordering::SeqCst) > 0 {
        self.remaining.fetch_sub(1, Ordering::SeqCst);
        return Err(StoreError::new(
          self.message.lock().expect("fault message is not poisoned").clone(),
        ));
      }
      RunFinishedCompletion::after_run_finished(self.inner.as_ref(), session_id, run_id).await
    })
  }
}

/// The task-execution stack a startup pass runs on: the store, the registry, the dispatcher with its adapter, and the
/// completion owner. The wiring matches `execution::pre_recovery_step`, with the run-finish completion wrapped.
pub struct Stack {
  /// Shared with a stack that boots on the same home (`Stack::start_on_home`).
  pub home: Arc<TempDir>,
  pub cfg: Arc<CharlieBotConfig>,
  /// The configuration the reload serves: the file holds no values, so a test changes the served copy through
  /// `set_min_free_disk_gib`.
  served: Arc<Mutex<CharlieBotConfig>>,
  pub features: Arc<FeatureContext>,
  /// The backend pool the adapter places its runs through.
  pub pool: Arc<BackendPool>,
  /// The task objects the routes read, built from the same parts as the stack's fields.
  pub tasks: Arc<TaskRuntime>,
  pub adapter: Arc<TaskExecutionAdapter>,
  pub dispatch: Arc<Dispatcher>,
  pub completion: Arc<TaskCompletion>,
  pub fault: Arc<FollowUpFault>,
  /// The free GiB every headroom check reads once a test sets it (`set_free_disk_gib`). Unset, the check reads the
  /// disk.
  free_gib: Arc<Mutex<Option<f64>>>,
  process_guard: ProcessGroupGuard,
}

impl Drop for Stack {
  fn drop(&mut self) {
    let mut session_ids = HashSet::new();
    match self.store().list_all_run_records_sync() {
      Ok(records) => {
        for (session_id, run) in records {
          session_ids.insert(session_id);
          if let (Some(pid), Some(pid_start)) = (run.pid, run.pid_start.as_deref()) {
            self.process_guard.track_if_start(pid, pid_start);
          }
        }
      }
      Err(error) => eprintln!("test process cleanup could not read run records: {error:#}"),
    }
    track_processes_for_sessions(&self.process_guard, &self.cfg.charliebot_home, &session_ids);
  }
}

fn track_processes_for_sessions(
  guard: &ProcessGroupGuard,
  home: &Path,
  session_ids: &HashSet<String>,
) {
  if session_ids.is_empty() {
    return;
  }
  let session_environment = session_ids
    .iter()
    .map(|session_id| format!("{SESSION_ID_ENV}={session_id}").into_bytes())
    .collect::<HashSet<_>>();
  let home_environment = format!("{CHARLIEBOT_HOME_ENV}={}", home.display()).into_bytes();
  let entries = match proc_identity::list_process_dirs(Path::new(proc_identity::PROC_ROOT)) {
    Ok(entries) => entries,
    Err(error) => {
      let message =
        format!("test process cleanup could not read {}: {error}", proc_identity::PROC_ROOT);
      if std::thread::panicking() {
        eprintln!("{message}");
      } else {
        panic!("{message}");
      }
      return;
    }
  };
  for entry in entries {
    let (pid, process_dir) = match entry {
      Ok(entry) => entry,
      Err(error) => {
        report_process_scan_error(format!(
          "test process cleanup could not read a /proc entry: {error}"
        ));
        return;
      }
    };
    let Some(stat) = proc_identity::read_pid_stat(pid) else { continue };
    let environment = match std::fs::read(process_dir.join("environ")) {
      Ok(environment) => environment,
      // Processes can exit during this scan, and other users' /proc entries are not readable.
      Err(error)
        if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::PermissionDenied)
          || matches!(
            error.raw_os_error(),
            Some(libc::ENOENT) | Some(libc::ESRCH) | Some(libc::EACCES) | Some(libc::EPERM)
          ) =>
      {
        continue;
      }
      Err(error) => {
        report_process_scan_error(format!(
          "test process cleanup could not read pid {pid} environment: {error}"
        ));
        return;
      }
    };
    let variables = environment.split(|byte| *byte == 0);
    if variables.clone().any(|variable| variable == home_environment)
      && variables.into_iter().any(|variable| session_environment.contains(variable))
    {
      guard.track_if_start(pid, &stat.pid_start);
    }
  }
}

impl Stack {
  /// A stack whose only backend option is `fake`, with the given script.
  pub async fn start(script: &str) -> anyhow::Result<Stack> {
    Stack::start_with(vec![script_option(BACKEND_ID, script)], vec![BACKEND_ID.to_string()]).await
  }

  pub async fn start_with(options: Vec<BackendOption>, pool: Vec<String>) -> anyhow::Result<Stack> {
    Stack::start_with_min_free_disk_gib(options, pool, 0).await
  }

  /// A stack with scripted backend options and one additional package registration.
  pub async fn start_with_package(
    options: Vec<BackendOption>,
    pool: Vec<String>,
    extra: PackageRegistration,
  ) -> anyhow::Result<Stack> {
    Stack::start_with_package_min_free_disk_gib(options, pool, 0, extra).await
  }

  pub async fn start_with_min_free_disk_gib(
    options: Vec<BackendOption>,
    pool: Vec<String>,
    min_free_disk_gib: i64,
  ) -> anyhow::Result<Stack> {
    let home = tempfile::tempdir()?;
    let cfg = config(home.path(), options, pool, min_free_disk_gib);
    Stack::assemble(Arc::new(home), cfg, registry(None)?).await
  }

  /// A recovery stack with a registered cron controller, used to exercise the recovery dispatch hook.
  pub async fn start_with_cron_controller(script: &str) -> anyhow::Result<Stack> {
    let home = tempfile::tempdir()?;
    let options = vec![script_option(BACKEND_ID, script)];
    let pool = vec![BACKEND_ID.to_string()];
    let cfg = config(home.path(), options, pool, 0);
    let registry = registry(Some(("test.cron_recovery", register_cron_recovery)))?;
    Stack::assemble(Arc::new(home), cfg, registry).await
  }

  /// A stack on the home of an earlier stack, as the next server boot finds it: the earlier stack's records and facts
  /// stay, and this stack's backend options replace the earlier ones.
  pub async fn start_on_home(
    home: Arc<TempDir>,
    options: Vec<BackendOption>,
    pool: Vec<String>,
  ) -> anyhow::Result<Stack> {
    Stack::start_on_home_with_min_free_disk_gib(home, options, pool, 0).await
  }

  /// The stack of the next boot on an earlier home, with the disk-headroom threshold `min_free_disk_gib`. A restart
  /// that finds the disk still low passes the low threshold again.
  pub async fn start_on_home_with_min_free_disk_gib(
    home: Arc<TempDir>,
    options: Vec<BackendOption>,
    pool: Vec<String>,
    min_free_disk_gib: i64,
  ) -> anyhow::Result<Stack> {
    let cfg = config(home.path(), options, pool, min_free_disk_gib);
    Stack::assemble(home, cfg, registry(None)?).await
  }

  /// A stack on `home` whose server is not ready yet: the listener is not bound, so its boot pass defers each landing
  /// read until `mark_ready` (see `deferred_landing`).
  pub async fn start_on_home_before_ready(
    home: Arc<TempDir>,
    options: Vec<BackendOption>,
    pool: Vec<String>,
  ) -> anyhow::Result<Stack> {
    let cfg = config(home.path(), options, pool, 0);
    Stack::assemble_with_hooks(
      home,
      cfg,
      Arc::new(registry(None)?),
      Arc::new(EmptyRuntimeEventHooks),
      StartupStop::default(),
    )
    .await
  }

  /// A stack whose backends carry the pool `auto`.
  pub async fn start_with_auto(
    options: Vec<BackendOption>,
    pool: Vec<String>,
    auto: PoolConfig,
  ) -> anyhow::Result<Stack> {
    let home = tempfile::tempdir()?;
    let mut cfg = config(home.path(), options, pool, 0);
    cfg.backends.pools.push(auto);
    Stack::assemble(Arc::new(home), cfg, registry(None)?).await
  }

  /// A stack whose `backends` section is `backends`, written to `config.yaml` and read back through the config loader
  /// as the server reads it. The other sections are this stack's own.
  pub async fn start_with_backends_file(backends: &Value) -> anyhow::Result<Stack> {
    let home = tempfile::tempdir()?;
    let file = serde_json::json!({ "backends": backends });
    std::fs::write(home.path().join(CONFIG_FILENAME), serde_json::to_string_pretty(&file)?)?;
    let registry = registry(None)?;
    let loaded = registry.load_config(home.path())?;
    let mut cfg = config(home.path(), Vec::new(), Vec::new(), 0);
    cfg.backends = loaded.backends;
    Stack::assemble(Arc::new(home), cfg, registry).await
  }

  /// The stack of the next boot on an earlier home, whose backends carry the pool `auto`.
  pub async fn start_on_home_with_auto(
    home: Arc<TempDir>,
    options: Vec<BackendOption>,
    pool: Vec<String>,
    auto: PoolConfig,
  ) -> anyhow::Result<Stack> {
    let mut cfg = config(home.path(), options, pool, 0);
    cfg.backends.pools.push(auto);
    Stack::assemble(home, cfg, registry(None)?).await
  }

  /// The agent base environment the server builds with `agent_environment`: `path` follows the checkout's `gh` wrapper
  /// and ssh guard, and the agent CLI is a stub under `home`.
  fn agent_base_env(home: &Path, checkout: &Path, path: &str) -> anyhow::Result<Env> {
    let server_bin_dir = home.join("release");
    std::fs::create_dir_all(&server_bin_dir)?;
    let cli = server_bin_dir.join(BINARY_NAME);
    charliebot_shell_harness::write_executable(&cli, "#!/bin/sh\n");
    let inherited = Env::from([("PATH".to_string(), path.to_string())]);
    let base = charliebot_agents::agent_environment::agent_environment(
      &inherited,
      &server_bin_dir,
      &charliebot_agents::gh_wrapper::dir_under(checkout),
      &charliebot_agents::ssh_guard::dir_under(checkout),
    )?;
    Ok(base.values)
  }

  /// A stack of a server that is ready, so a boot pass's replays run as they do once the listener is bound.
  async fn assemble(
    home: Arc<TempDir>,
    cfg: CharlieBotConfig,
    registry: RuntimeHooks,
  ) -> anyhow::Result<Stack> {
    let startup = StartupStop::default();
    startup.mark_ready();
    Stack::assemble_with_hooks(
      home,
      cfg,
      Arc::new(registry),
      Arc::new(EmptyRuntimeEventHooks),
      startup,
    )
    .await
  }

  async fn assemble_with_hooks(
    home: Arc<TempDir>,
    cfg: CharlieBotConfig,
    registry: Arc<RuntimeHooks>,
    runtime_events: Arc<dyn RuntimeEventHooks>,
    startup: StartupStop,
  ) -> anyhow::Result<Stack> {
    // Run-token signing reads the access key, and every agent launch of a stack signs one, so each stack has it.
    super::write_access_key_file(&cfg)?;
    let cfg = Arc::new(cfg);
    let hooks = Arc::new(InertHooks);
    let account_labels = registry.store_hooks().account_labels;
    let store = Store::new(
      (*cfg).clone(),
      registry.metadata_slots(),
      StoreHooks {
        account_labels,
        anchor_reconciler: Some(Arc::new(CopySessionAnchor)),
        sequence_listing: Some(hooks.clone()),
        sequence_archive: Some(hooks.clone()),
        sequence_binding_mover: Some(hooks),
        runtime_events: Some(runtime_events),
      },
    )?;
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR"))
      .ancestors()
      .nth(4)
      .context("tasks crate manifest has no repository root ancestor")?;
    let served_repo = super::served_checkout(checkout, &cfg.charliebot_home)?;
    let agent_base = AgentBaseEnvironment {
      values: Stack::agent_base_env(&cfg.charliebot_home, &served_repo, "/usr/bin")?,
    };
    let served = Arc::new(Mutex::new((*cfg).clone()));
    let config_source = Arc::clone(&served);
    let config_reload = HotReload::new(
      cfg.config_file(),
      "recovery_config_reload_failed",
      Box::new(move || {
        Ok(config_source.lock().expect("served configuration is not poisoned").clone())
      }),
    );
    let credential_home = cfg.charliebot_home.clone();
    let credentials_reload = HotReload::new(
      cfg.credentials_file(),
      "recovery_credentials_reload_failed",
      Box::new(move || load_credentials(&credential_home)),
    );
    let repo_root = RepoRoot::new(Some(served_repo.clone().into_os_string()))?;
    let templating =
      Arc::new(Templating::new(&served_repo, &served_repo, registry.page_packages(), None));
    let services =
      RuntimeServices::new(Arc::new(repo_root), templating, Arc::new(agent_base), startup);
    let features = Arc::new(FeatureContext::new(
      Arc::new(config_reload),
      Arc::new(credentials_reload),
      Arc::new(store),
      Arc::clone(&registry),
      services,
    ));
    // The objects `TaskRuntime::build` assembles, with the run-finish completion behind a fault seam.
    let pool = build_pool(&cfg.charliebot_home, Arc::clone(&registry), herd_reservation_enabled()?);
    let usage = Arc::new(SessionUsage::new(
      Arc::clone(&features.config),
      Arc::clone(&features.store),
      Arc::clone(&registry),
    ));
    let queue = Arc::new(MasterQueue::new(Arc::clone(&pool), Arc::clone(&usage)));
    let completion = Arc::new(TaskCompletion::new(Arc::clone(&features)));
    let fault = Arc::new(FollowUpFault {
      inner: Arc::clone(&completion),
      remaining: AtomicUsize::new(0),
      message: Mutex::new(String::new()),
    });
    let sequence_completion: Arc<dyn SequenceCompletion> = completion.clone();
    let run_completion: Arc<dyn RunFinishedCompletion> = fault.clone();
    let dispatch = Arc::new(Dispatcher::new(
      Arc::clone(&features.store),
      Arc::clone(&features),
      sequence_completion,
      run_completion,
    ));
    completion.set_dispatcher(Arc::clone(&dispatch));
    let pending_triggers: Arc<dyn PendingTriggerCancel> = Arc::new(NoPendingTriggers);
    completion.set_trigger_owner(pending_triggers);
    let free_gib: Arc<Mutex<Option<f64>>> = Arc::new(Mutex::new(None));
    let probe_gib = Arc::clone(&free_gib);
    let probe: FreeDiskProbe = Arc::new(move |path: &Path| {
      match *probe_gib.lock().expect("free disk reading is not poisoned") {
        Some(gib) => Ok(gib),
        None => free_disk_gib(path),
      }
    });
    let adapter = Arc::new(
      TaskExecutionAdapter::new(
        Arc::clone(&features),
        Arc::clone(&pool),
        Arc::clone(&completion),
        Arc::clone(&queue),
        Arc::clone(&dispatch),
      )
      .with_free_disk_probe(probe),
    );
    dispatch.set_executor(Some(adapter.clone()));
    let tasks = Arc::new(TaskRuntime {
      features: Arc::clone(&features),
      pool: Arc::clone(&pool),
      queue,
      completion: Arc::clone(&completion),
      dispatch: Arc::clone(&dispatch),
      adapter: Arc::clone(&adapter),
    });
    Ok(Stack {
      home,
      cfg,
      served,
      features,
      pool,
      tasks,
      adapter,
      dispatch,
      completion,
      fault,
      free_gib,
      process_guard: ProcessGroupGuard::new(),
    })
  }

  /// Change the served disk-headroom threshold. The config file carries the change as well, so the reload check sees a
  /// new fingerprint and re-runs the loader, which serves the new value.
  pub fn set_min_free_disk_gib(&self, min_free_disk_gib: i64) -> anyhow::Result<()> {
    self.served.lock().expect("served configuration is not poisoned").server.min_free_disk_gib =
      min_free_disk_gib;
    std::fs::write(
      self.cfg.config_file(),
      format!("server:\n  min_free_disk_gib: {min_free_disk_gib}\n"),
    )?;
    Ok(())
  }

  /// Set the free GiB that every headroom check reads, as a disk with that much room would show. A test holds a run
  /// at a low reading and releases it at a higher one, without a disk of that size.
  pub fn set_free_disk_gib(&self, gib: f64) {
    *self.free_gib.lock().expect("free disk reading is not poisoned") = Some(gib);
  }

  /// Rewrites the operator's access key on disk. Every stack writes it at start; this rewrites it for a test that
  /// changes the home's credentials file.
  pub fn write_access_key(&self) -> anyhow::Result<()> {
    super::write_access_key_file(&self.cfg)
  }

  pub fn store(&self) -> &Store {
    &self.features.store
  }

  /// Change the hot-reload source config and move its fingerprint so the next runtime read sees it.
  pub fn replace_config(&self, config: CharlieBotConfig) -> anyhow::Result<()> {
    *self.served.lock().expect("served configuration is not poisoned") = config;
    std::fs::write(self.cfg.config_file(), "synthetic test config generation\n")?;
    Ok(())
  }
  /// Make the next `times` successful finishes fail their follow-up with `message`.
  pub fn fail_follow_up(&self, times: usize, message: &str) {
    *self.fault.message.lock().expect("fault message is not poisoned") = message.to_string();
    self.fault.remaining.store(times, Ordering::SeqCst);
  }

  /// One create through the store, under the operator's caller.
  pub async fn node(
    &self,
    request_id: &str,
    parent: Option<&str>,
    profile: TaskProfile,
    task: Option<TaskSpec>,
  ) -> anyhow::Result<SessionMetadata> {
    self.node_on(request_id, parent, profile, task, BACKEND_ID).await
  }

  /// A session like `node`, on the backend `backend` names instead of the fixture's option. A worker with no task
  /// spec gets one named by its request id, as the store requires of every worker.
  pub async fn node_on(
    &self,
    request_id: &str,
    parent: Option<&str>,
    profile: TaskProfile,
    task: Option<TaskSpec>,
    backend: &str,
  ) -> anyhow::Result<SessionMetadata> {
    let task = task.or_else(|| {
      (profile == TaskProfile::Worker)
        .then(|| TaskSpec { goal: request_id.to_string(), ..TaskSpec::default() })
    });
    let meta = self
      .store()
      .create_task(
        CreateTask {
          request_id: request_id.to_string(),
          task_parent_id: parent.map(str::to_string),
          profile,
          task,
          name: Some(format!("Synthetic {request_id}")),
          backend: Some(backend.to_string()),
          group: None,
          session_id: None,
        },
        TaskCaller::Operator,
        Map::new(),
      )
      .await?;
    Ok(meta)
  }

  /// Persist a queued run on `session_id`, as the reservation of a launch does before any process exists.
  pub async fn queue_run(
    &self,
    session_id: &str,
    run_id: &str,
    kind: RunKind,
  ) -> anyhow::Result<RunRecord> {
    let record = RunRecord {
      backend: Some(BACKEND_ID.to_string()),
      model: Some(format!("{BACKEND_ID}-model")),
      ..synthetic_run(session_id, run_id, kind)
    };
    self.register(record).await
  }

  /// Persist a run record through the control lock, as a reservation does.
  /// One create through the store, under the operator's caller, with the task spec text recorded with it.
  pub async fn register_with_task_spec(
    &self,
    record: RunRecord,
    task_spec: &str,
  ) -> anyhow::Result<RunRecord> {
    let session_id = record.session_id.clone();
    let guard = self.store().control_lock().await;
    Ok(self.store().register_run_locked(&guard, &session_id, record, Some(task_spec)).await?)
  }
  pub async fn register(&self, record: RunRecord) -> anyhow::Result<RunRecord> {
    let session_id = record.session_id.clone();
    let guard = self.store().control_lock().await;
    Ok(self.store().register_run_locked(&guard, &session_id, record, None).await?)
  }

  /// Close a node the way the completion owner does: one durable `task_closed` fact.
  pub async fn close(&self, session_id: &str, request_id: &str) -> anyhow::Result<()> {
    let guard = self.store().control_lock().await;
    let event = charliebot_store::control_events::build_control_event(
      event_types::TASK_CLOSED,
      "agent",
      session_id,
      Some(&charliebot_store::control_events::stable_close_event_id(session_id, request_id)),
      None,
      [
        (event_types::REQUEST_ID.to_string(), json!(request_id)),
        ("outcome".to_string(), json!("completed")),
        ("summary".to_string(), json!("synthetic close")),
        (event_types::RESULT_REFS.to_string(), json!([])),
        (event_types::RUN_IDS.to_string(), json!([])),
        (REPORT_TO_FIELD.to_string(), Value::Null),
      ],
    );
    self.store().append_control_fact(&guard, session_id, event).await?;
    Ok(())
  }

  /// Claim the node's pending inputs for a queued run, as the dispatcher does before a launch.
  pub async fn claim(&self, session_id: &str, run_id: &str) -> anyhow::Result<Vec<String>> {
    let guard = self.store().control_lock().await;
    Ok(self.dispatch.claim_input_batch_locked(&guard, session_id, run_id, None)?)
  }

  /// Record the launched process identity of a run, as the launch does once the process exists.
  pub async fn launch(
    &self,
    session_id: &str,
    run_id: &str,
    pid: u32,
    pid_start: &str,
  ) -> anyhow::Result<RunRecord> {
    Ok(self.store().record_launch(session_id, run_id, pid, pid_start).await?)
  }

  /// Persist a run's terminal fact through the dispatcher's finish path.
  pub async fn finish(
    &self,
    session_id: &str,
    run_id: &str,
    outcome: RunOutcomeKind,
  ) -> anyhow::Result<RunRecord> {
    if outcome == RunOutcomeKind::Success {
      write_synthetic_conclusion(self.store(), session_id, run_id)?;
    }
    Ok(self.dispatch.finish_run(session_id, run_id, RunOutcome::new(outcome)).await?)
  }

  /// Persist a failed run's terminal fact with the error that ended it, through the dispatcher's finish path.
  pub async fn finish_with_error(
    &self,
    session_id: &str,
    run_id: &str,
    error: &str,
  ) -> anyhow::Result<RunRecord> {
    let mut outcome = RunOutcome::new(RunOutcomeKind::Failed);
    outcome.error = Some(error.to_string());
    Ok(self.dispatch.finish_run(session_id, run_id, outcome).await?)
  }

  /// A run's terminal fact as a crash leaves it: the store's finish, with no dispatcher follow-up behind it.
  pub async fn record_terminal(
    &self,
    session_id: &str,
    run_id: &str,
    outcome: RunOutcomeKind,
  ) -> anyhow::Result<RunRecord> {
    if outcome == RunOutcomeKind::Success {
      write_synthetic_conclusion(self.store(), session_id, run_id)?;
    }
    let guard = self.store().control_lock().await;
    Ok(
      self
        .store()
        .record_finish_locked(guard, session_id, run_id, RunOutcome::new(outcome))
        .await?,
    )
  }

  /// The boot pass: every node of this home, through the startup step the server runs.
  pub async fn boot(&self) -> anyhow::Result<PassCounters> {
    recovery::reconcile_task_tree(&self.features, &self.adapter).await
  }

  /// One node's pass with no driver in this process, as the boot pass runs it.
  pub async fn node_pass(&self, session_id: &str) -> anyhow::Result<PassCounters> {
    let mut counters = PassCounters::default();
    recovery::reconcile_node(&self.features, &self.adapter, session_id, &mut counters, None, None)
      .await?;
    Ok(counters)
  }

  pub fn run_events(&self, session_id: &str) -> anyhow::Result<Vec<ChatEvent>> {
    Ok(self.store().load_all_facts(session_id)?)
  }

  pub fn run_event_values(&self, session_id: &str) -> anyhow::Result<Vec<Value>> {
    Ok(self.run_events(session_id)?.iter().map(|event| event.to_value()).collect())
  }

  pub fn run_records(&self, session_id: &str) -> anyhow::Result<Vec<RunRecord>> {
    Ok(self.store().list_run_records_sync(session_id)?)
  }
}

/// A run record with only the identity fields set, as `process_guard`'s tests and the launch path build one.
pub struct SyntheticRepo {
  pub _dir: TempDir,
  pub repo: PathBuf,
  pub origin: PathBuf,
}

impl SyntheticRepo {
  /// Create a repo with one published seed commit and an up-to-date `origin/main` tracking ref.
  pub fn create() -> anyhow::Result<SyntheticRepo> {
    let dir = tempfile::tempdir()?;
    let repo = dir.path().join("repo");
    let origin = dir.path().join("origin.git");
    run_git(
      dir.path(),
      &[
        "init",
        "--bare",
        "--initial-branch=main",
        origin.to_str().context("origin path is UTF-8")?,
      ],
    )?;
    run_git(
      dir.path(),
      &["init", "--initial-branch=main", repo.to_str().context("repo path is UTF-8")?],
    )?;
    run_git(&repo, &["config", "user.email", "synthetic@example.com"])?;
    run_git(&repo, &["config", "user.name", "Synthetic"])?;
    std::fs::write(repo.join("README.md"), "synthetic repository\n")?;
    run_git(&repo, &["add", "README.md"])?;
    run_git(&repo, &["commit", "-m", "synthetic seed"])?;
    run_git(
      &repo,
      &["remote", "add", REMOTE_NAME, origin.to_str().context("origin path is UTF-8")?],
    )?;
    run_git(&repo, &["push", "-u", REMOTE_NAME, "main"])?;
    Ok(SyntheticRepo { _dir: dir, repo, origin })
  }

  /// Add a named branch as a worktree based at the published main tip.
  pub fn add_worktree(&self, path: &Path, branch: &str) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
      std::fs::create_dir_all(parent)?;
    }
    run_git(
      &self.repo,
      &worktree_add_new_branch_args(
        branch,
        path.to_str().context("worktree path is UTF-8")?,
        &remote_ref("main"),
      ),
    )?;
    Ok(())
  }

  /// Name the origin as a GitHub repository, as a landing record requires: the configured URL names GitHub while
  /// `insteadOf` sends the transport to the synthetic origin.
  pub fn name_origin_as_github(&self) -> anyhow::Result<()> {
    const GITHUB_ORIGIN: &str = "https://github.com/synthetic/repo.git";
    run_git(&self.repo, &["config", "remote.origin.url", GITHUB_ORIGIN])?;
    run_git(
      &self.repo,
      &["config", &format!("url.{}.insteadOf", self.origin.display()), GITHUB_ORIGIN],
    )
  }

  /// Push the current worktree's branch tip to the published `main` ref.
  pub fn publish_worktree(&self, path: &Path) -> anyhow::Result<()> {
    run_git(path, &["push", REMOTE_NAME, "HEAD:main"])?;
    Ok(())
  }
}

fn run_git(cwd: &Path, args: &[&str]) -> anyhow::Result<()> {
  let output = charliebot_core::git::output(cwd, args, &[])?;
  anyhow::ensure!(
    output.status.success(),
    "git {args:?} failed in {}: {}",
    cwd.display(),
    String::from_utf8_lossy(&output.stderr)
  );
  Ok(())
}

pub fn synthetic_run(session_id: &str, run_id: &str, kind: RunKind) -> RunRecord {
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

/// A synthetic sitrep page in `dir`, the file a cold-read delegation names.
pub fn write_sitrep(dir: &Path) -> anyhow::Result<PathBuf> {
  let page = dir.join("sitrep.html");
  std::fs::write(&page, "<html><body><p>sitrep body</p></body></html>")?;
  Ok(page)
}

/// The cold-read delegation body over `page`: its genre and the trigger message the reader answers.
pub fn cold_read_body(session_id: &str, page: &Path) -> Value {
  json!({
    "session_id": session_id,
    "description": task_spec_markdown(&format!("cold read of {}", page.display())),
    (TASK_TYPE_FIELD): "cold-read",
    "cold_read": {
      (COLD_READ_PAGE_PATH_FIELD): page.display().to_string(),
      "genre": "sitrep",
      "trigger": "where are we?"
    },
  })
}

/// The newest child report the manager has received.
pub fn last_child_report(stack: &Stack, manager_id: &str) -> anyhow::Result<Value> {
  stack.child_reports(manager_id)?.pop().context("the manager has received a child report")
}

/// A cold-read task spec over a page that the replay never reads: the named-error paths stop before the page.
pub fn cold_read_spec(page: &Path) -> TaskSpec {
  TaskSpec {
    goal: task_spec_markdown("synthetic cold read"),
    task_type: Some(TaskType::ColdRead),
    cold_read: Some(ColdReadSpec {
      page_path: page.display().to_string(),
      genre: "sitrep".to_string(),
      trigger: "where are we?".to_string(),
    }),
    ..TaskSpec::default()
  }
}

/// A worker task spec with a repository, as an implement node carries.
pub fn implement_spec(repo: &Path) -> TaskSpec {
  TaskSpec {
    goal: task_spec_markdown("synthetic implement"),
    repo_path: Some(repo.display().to_string()),
    base_branch: Some("main".to_string()),
    task_type: Some(TaskType::Implement),
    ..TaskSpec::default()
  }
}

impl Stack {
  /// The probe controller's calls on one session, in call order; empty when it was never called.
  pub fn probe_calls(&self, session_id: &str) -> anyhow::Result<Vec<String>> {
    let path = probe_log_path(&self.cfg, session_id);
    if !path.is_file() {
      return Ok(Vec::new());
    }
    Ok(std::fs::read_to_string(&path)?.lines().map(str::to_string).collect())
  }
}

struct CronRecoveryProbe;

impl SequenceController for CronRecoveryProbe {
  fn sequence_kind(&self) -> &'static str {
    "cron"
  }

  fn redrive<'a>(
    &'a self,
    _session_id: &'a str,
    _tree: &'a dyn SequenceTree,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async { Ok(()) })
  }

  fn launch_context<'a>(
    &'a self,
    _meta: &'a SessionMetadata,
    _run: &'a RunRecord,
    _launch_text: &'a str,
  ) -> BoxFuture<'a, anyhow::Result<Option<String>>> {
    Box::pin(async { Ok(None) })
  }

  fn after_run<'a>(
    &'a self,
    _session_id: &'a str,
    _run: &'a RunRecord,
    _quota: Option<&'a QuotaFailure>,
    _tree: &'a dyn SequenceTree,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async { Ok(()) })
  }

  fn recover_run<'a>(
    &'a self,
    _session_id: &'a str,
    run: &'a RunRecord,
    _outcome: Option<&'a str>,
    _tree: &'a dyn SequenceTree,
  ) -> BoxFuture<'a, anyhow::Result<bool>> {
    Box::pin(async move {
      Ok(run.sequence_ref.as_ref().is_some_and(|sequence| sequence.kind == "cron"))
    })
  }

  fn reconcile_interrupted<'a>(
    &'a self,
    _tree: &'a dyn SequenceTree,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async { Ok(()) })
  }

  fn binding(&self, _session_id: &str) -> Option<Arc<dyn SequenceBinding>> {
    None
  }

  fn owns_session(&self, _meta: &SessionMetadata) -> bool {
    false
  }

  fn listing_fields(
    &self,
    _session_ids: &[String],
    _now: UtcDateTime,
  ) -> HashMap<String, Map<String, Value>> {
    HashMap::new()
  }
}

fn register_cron_recovery(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.sequence_controller("cron", Arc::new(CronRecoveryProbe))
}

impl Stack {
  /// Write a loop child's marker, as the loop's own state write leaves it on disk.
  pub fn write_marker(&self, session_id: &str, marker: &LoopMarker) -> anyhow::Result<()> {
    write_marker_at(&self.cfg, session_id, marker)
  }

  pub fn read_marker(&self, session_id: &str) -> anyhow::Result<LoopMarker> {
    read_marker_at(&self.cfg, session_id)?.context("the loop child has no marker")
  }
}

/// Stage a raw log whose last line is the result event `result`, with the cursor at the start of that line, as a run
/// whose process died unseen leaves it. The log's write time is `age` before now, and the function returns that time.
pub fn stage_raw_error(
  run_dir: &Path,
  result: &Value,
  age: Duration,
) -> anyhow::Result<SystemTime> {
  std::fs::create_dir_all(run_dir)?;
  let prefix = format!(
    "{}\n",
    serde_json::json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": "working"}]}})
  );
  let raw = run_dir.join(run_records::RAW_LOG_NAME);
  std::fs::write(&raw, format!("{prefix}{result}\n"))?;
  std::fs::write(run_dir.join(run_records::CURSOR_NAME), prefix.len().to_string())?;
  let stamped = SystemTime::now() - age;
  OpenOptions::new().write(true).open(&raw)?.set_modified(stamped)?;
  Ok(stamped)
}

/// Poll until `condition` holds, failing after ten seconds.
pub async fn settle_until(
  mut condition: impl FnMut() -> anyhow::Result<bool>,
) -> anyhow::Result<()> {
  let deadline = Instant::now() + Duration::from_secs(10);
  while !condition()? {
    anyhow::ensure!(Instant::now() < deadline, "the condition did not hold within ten seconds");
    tokio::time::sleep(Duration::from_millis(20)).await;
  }
  Ok(())
}

impl Stack {
  /// Poll one run until its terminal fact and its end record both landed (the launch is fire-and-forget), then return
  /// the fact's outcome.
  pub async fn wait_terminal(
    &self,
    session_id: &str,
    run_id: &str,
  ) -> anyhow::Result<RunOutcomeKind> {
    settle_until(|| {
      let landed =
        self.store().read_run_sync(session_id, run_id)?.is_some_and(|run| run.ended_at.is_some());
      Ok(landed && run_records::terminal_outcome(&self.run_events(session_id)?, run_id)?.is_some())
    })
    .await?;
    Ok(
      run_records::terminal_outcome(&self.run_events(session_id)?, run_id)?
        .expect("the wait saw a terminal fact"),
    )
  }

  /// The `child_report` facts a manager node holds, in order.
  pub fn child_reports(&self, manager_id: &str) -> anyhow::Result<Vec<Value>> {
    Ok(
      self
        .run_event_values(manager_id)?
        .into_iter()
        .filter(|event| event["type"] == event_types::CHILD_REPORT)
        .collect(),
    )
  }

  /// The `task_closed` facts of one node, in order.
  pub fn closes(&self, session_id: &str) -> anyhow::Result<Vec<Value>> {
    Ok(
      self
        .run_events(session_id)?
        .iter()
        .map(|event| event.to_value())
        .filter(|event| event["type"] == event_types::TASK_CLOSED)
        .collect(),
    )
  }

  /// The ids of the node's runs of one kind, in record order.
  pub fn run_ids_of_kind(&self, session_id: &str, kind: RunKind) -> anyhow::Result<Vec<String>> {
    Ok(
      self
        .run_records(session_id)?
        .into_iter()
        .filter(|run| run.kind == kind)
        .map(|run| run.id)
        .collect(),
    )
  }
}

/// A synthetic repository and its bare `origin`, both on `main` with one seed commit (`init_repo_with_origin`).
pub fn init_repo_with_origin(dir: &Path) -> anyhow::Result<(PathBuf, PathBuf)> {
  let origin = dir.join("origin.git");
  let repo = dir.join("repo");
  synthetic_git(dir, &["init", "-q", "--bare", "-b", "main", &origin.display().to_string()])?;
  synthetic_git(dir, &["clone", "-q", &origin.display().to_string(), &repo.display().to_string()])?;
  synthetic_git(&repo, &["config", "user.email", "t@example.com"])?;
  synthetic_git(&repo, &["config", "user.name", "t"])?;
  std::fs::write(repo.join("seed.txt"), "seed\n")?;
  synthetic_git(&repo, &["add", "."])?;
  synthetic_git(&repo, &["commit", "-q", "-m", "seed"])?;
  synthetic_git(&repo, &["push", "-q", REMOTE_NAME, "main"])?;
  Ok((repo, origin))
}

/// Run one git command in `dir`, failing on a non-zero exit.
pub fn synthetic_git(dir: &Path, args: &[&str]) -> anyhow::Result<String> {
  let output = charliebot_core::git::output(dir, args, &[])?;
  anyhow::ensure!(
    output.status.success(),
    "git {args:?} failed in {}: {}",
    dir.display(),
    String::from_utf8_lossy(&output.stderr)
  );
  Ok(String::from_utf8(output.stdout)?.trim().to_string())
}

/// One JSON request to the delegated-worker route, authenticated as the synthetic operator.
pub async fn post_delegate(router: &Router, body: Value) -> anyhow::Result<(StatusCode, Value)> {
  post_delegate_as(router, body, "Bearer synthetic-access-key").await
}

/// One JSON request to the delegated-worker route under the given `Authorization` header: the operator key, or a run
/// token signed with it.
pub async fn post_delegate_as(
  router: &Router,
  body: Value,
  authorization: &str,
) -> anyhow::Result<(StatusCode, Value)> {
  post_internal(router, "/api/internal/delegate", body, authorization).await
}

/// One JSON POST to the internal route `path` under the given `Authorization` header.
pub async fn post_internal(
  router: &Router,
  path: &str,
  body: Value,
  authorization: &str,
) -> anyhow::Result<(StatusCode, Value)> {
  post_json(router, path, body, authorization, None).await
}

/// One JSON POST to the internal route `path` under the access key. With `caller_session` the call comes from a process
/// of that session; without it the call is the user's.
pub async fn post_internal_with_key(
  router: &Router,
  path: &str,
  body: Value,
  caller_session: Option<&str>,
) -> anyhow::Result<(StatusCode, Value)> {
  post_json(router, path, body, "Bearer synthetic-access-key", caller_session).await
}

async fn post_json(
  router: &Router,
  path: &str,
  body: Value,
  authorization: &str,
  caller_session: Option<&str>,
) -> anyhow::Result<(StatusCode, Value)> {
  let mut request = Request::builder()
    .method("POST")
    .uri(path)
    .header(header::AUTHORIZATION, authorization)
    .header(header::CONTENT_TYPE, APPLICATION_JSON);
  if let Some(caller_session) = caller_session {
    request = request.header(CALLER_SESSION_HEADER, caller_session);
  }
  let response =
    router.clone().oneshot(request.body(Body::from(serde_json::to_vec(&body)?))?).await?;
  let status = response.status();
  // A plain-text failure carries its kind and detail as an extension (`responses::internal_error`).
  let failure = response
    .extensions()
    .get::<Failure>()
    .map(|failure| format!(" ({}: {})", failure.kind, failure.detail))
    .unwrap_or_default();
  let bytes = to_bytes(response.into_body(), usize::MAX).await?;
  let json = serde_json::from_slice(&bytes)
    .with_context(|| format!("{status}{failure}: {}", String::from_utf8_lossy(&bytes)))?;
  Ok((status, json))
}

/// Wait until every registered run has a terminal fact.
pub async fn settle(stack: &Stack, session_id: &str) -> anyhow::Result<Vec<RunRecord>> {
  let deadline = Instant::now() + TEST_DEADLINE;
  loop {
    let events = stack.run_events(session_id)?;
    let runs = stack.run_records(session_id)?;
    let open = runs
      .iter()
      .map(|run| run_records::terminal_outcome(&events, &run.id))
      .collect::<charliebot_store::StoreResult<Vec<_>>>()?
      .into_iter()
      .any(|outcome| outcome.is_none());
    if !open && !runs.is_empty() {
      return Ok(runs);
    }
    anyhow::ensure!(Instant::now() < deadline, "the session's runs did not settle");
    // A run settles in tens of milliseconds, and the 0.15 s unit-test budget counts this sleep's
    // full length.
    tokio::time::sleep(Duration::from_millis(2)).await;
  }
}

/// A string field of a response body.
pub fn body_text(body: &Value, key: &str) -> anyhow::Result<String> {
  Ok(
    body[key]
      .as_str()
      .ok_or_else(|| anyhow::anyhow!("the body names no {key}: {body}"))?
      .to_string(),
  )
}

/// A process script that prints each event as one JSON line and exits with `code`.
pub fn events_script(events: &[Value], code: i32) -> String {
  let mut lines: Vec<String> = events
    .iter()
    .map(|event| {
      format!("printf '%s\\n' {}", charliebot_core::shell_word::quoted(&event.to_string()))
    })
    .collect();
  lines.push(format!("exit {code}"));
  lines.join("\n")
}

pub fn script_run_spec() -> TaskSpec {
  TaskSpec {
    goal: task_spec_markdown("synthetic worker task"),
    task_type: Some(TaskType::ScriptRun),
    ..TaskSpec::default()
  }
}

/// The option's own quota bucket as the pool's ledger holds it at this instant, if it is out.
pub fn option_bucket(pool: &BackendPool, option: &str) -> anyhow::Result<Option<LedgerEntry>> {
  pool
    .ledger()
    .active(&QuotaBucketKey::Option { option_id: option.to_string() }, UtcDateTime::now())
}

/// One scripted process that prints `events` and exits with `exit_code`.
pub fn scripted_process(events: &[Value], exit_code: i32) -> String {
  let lines = events.iter().map(Value::to_string).collect::<Vec<_>>().join("\n");
  format!("cat <<'CB_EVENTS'\n{lines}\nCB_EVENTS\nexit {exit_code}\n")
}

/// A scripted option billed as a subscription, the billing the Auto pool's members have.
pub fn subscription(id: &str, script: &str) -> BackendOption {
  BackendOption { billing: Some(PoolBilling::Subscription), ..script_option(id, script) }
}

/// A manager turn of `session_id` that started now.
pub fn manager_turn_record(session_id: &str, run_id: &str) -> RunRecord {
  serde_json::from_value(json!({
    "id": run_id,
    "session_id": session_id,
    "kind": "manager_turn",
    (event_types::INPUT_EVENT_IDS): [],
    "started_at": UtcDateTime::now().to_str(),
  }))
  .expect("the run record deserializes")
}

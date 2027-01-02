mod fakes;
use charliebot_agents::start_gate::StartRefusedByStop;
use charliebot_agents::transport::cgroup::use_fake_cgroup_hierarchy;
use charliebot_core::cgroup::{
  CPU_WEIGHT_FILE_NAME, agents_slice_dir, session_cgroup_path, use_test_cgroup_base_dir,
};
use charliebot_store::test_doubles::{CopySessionAnchor, InertHooks};
use charliebot_tasks::test_support::recovery_support::manager_turn_record;
use fakes::FallbackLifecycle;
use std::cell::RefCell;
use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode, header};
use charliebot_agents::backend_pool::BackendPool;
use charliebot_agents::cli_base::CliHost;
use charliebot_agents::quota_ledger::QuotaLedger;
use charliebot_agents::slot_reservation::ReservationTable;
use charliebot_agents::test_final_stdout;
use charliebot_core::accounts::AccountsConfig;
use charliebot_core::config::CREDENTIALS_FILENAME;
use charliebot_core::config::CallClass;
use charliebot_core::config::RemoteRunConfig;
use charliebot_core::config::{
  BackendOption, BackendsConfig, CharlieBotConfig, PathsConfig, PoolConfig, PoolMember, Sections,
  ServerConfig, UiConfig,
};
use charliebot_core::credentials::load_credentials;
use charliebot_core::event_types;
use charliebot_core::hot_reload::HotReload;
use charliebot_core::repo_root::RepoRoot;
use charliebot_core::run_token::{RunTokenClaims, SESSION_ID_ENV, sign_run_token};
use charliebot_core::test_support::LogCapture;
use charliebot_services::HookError;
use charliebot_services::RuntimeHooks;
use charliebot_services::backend::ReviewImageReads;
use charliebot_services::backend::{
  AgentBackend, BackendFactory, BackendLifecycle, BackendTraits, BackendTypeRegistration, Env,
  LaunchArgs, ResumeStyle, Translate, TransportKind,
};
use charliebot_services::caller::{self};
use charliebot_services::caller_identity::CallerIdentity;
use charliebot_services::child_env::AgentBaseEnvironment;
use charliebot_services::held_run_hooks::{HeldRunReason, HeldRunsReader};
use charliebot_services::hooks::FeatureContext;
use charliebot_services::templating::Templating;
use charliebot_services::turn::{CheckResult, TurnContribution, TurnInput};
use charliebot_services::{RuntimeServices, StartupStop};
use charliebot_shell_harness::write_executable;
use charliebot_store::ChatEvent;
use charliebot_store::compact::CompactValue;
use charliebot_store::metadata::{
  NATIVE_BACKEND, SessionMetadata, TaskProfile, TaskSpec, UtcDateTime,
};
use charliebot_store::run_records;
use charliebot_store::{
  CreateTask, EmptyRuntimeEventHooks, RunKind, RunOutcomeKind, RunRecord, Store, StoreHooks,
  TaskCaller,
};
use charliebot_tasks::master_queue::MasterQueue;
use charliebot_tasks::master_queue::{
  MarkUnreadFn, PersistAccountLabelFn, PersistAndBroadcastFn, PersistNativeIdFn, SessionCallbacks,
};
use charliebot_tasks::master_state::{
  MasterResumeRecord, MasterResumeRequest, MasterTurnRequest, TaskFinishCallback, TaskRunBinding,
  TaskSpawnCallback,
};
use charliebot_tasks::task_runtime::TaskRuntime;
use charliebot_tasks::test_support::task_runtime_over;
use charliebot_tasks::{routes, task_sessions};
use futures_util::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use serde_yaml::{Mapping, Value as YamlValue};
use std::fs::OpenOptions;
use std::io::ErrorKind;
use tempfile::TempDir;
use tokio::sync::oneshot;
use tower::ServiceExt;

const CASE_COUNT: usize = 12;
/// The bound every wait in this file uses. The integration runner shares its CPUs with the build and the other
/// selected tests, so a state that takes milliseconds locally can take seconds there; a wait reaches this bound only
/// when the state never arrives, and a wait that reaches it names the state it awaited.
const TEST_DEADLINE: Duration = Duration::from_secs(120);
const GOLDEN_FIXTURE: &str = include_str!("fixtures/turn_golden.json");
/// The fake `devin` CLI: its print mode and its ACP server both answer from the staged responses.
const FAKE_DEVIN: &str = include_str!("../../../backends/all/tests/fixtures/fake_devin.sh");
/// The recorded incident: devin's `cognition.ai/retryable` rate-limit rejection with a 22-second reset, as the ACP
/// session/prompt error object carries it.
const DEVIN_INCIDENT: &str = r#"{"code":-32000,"message":"Reached free model rate limit. Upgrade to Max for higher limits, or switch to a different model. Your limit will reset in 22 seconds.","data":{"cognition.ai/errorKind":"unavailable","cognition.ai/retryable":true}}"#;

/// The JSON-RPC error object of a devin turn that hit a temporary gateway outage, as the incident's session recorded it.
const DEVIN_TEMPORARY: &str = r#"{"code":-32000,"message":"API Error: litellm.ServiceUnavailableError: Vertex_ai_betaException - UNAVAILABLE - The service is currently unavailable."}"#;

mod process_guard;
use process_guard::ProcessGroupGuard;
static CANCEL_ROUTE_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

thread_local! {
  static DEVIN_HOST: RefCell<Option<CliHost>> = const { RefCell::new(None) };
}

#[derive(Deserialize)]
struct GoldenCase {
  name: String,
  mode: String,
  session_kind: String,
  events: Vec<Value>,
  exit_code: i32,
  stderr: String,
  session_id: String,
  persisted: Vec<Value>,
  mark_unread: Vec<String>,
}

struct ScriptFactory;

impl BackendFactory for ScriptFactory {
  fn build(
    &self,
    option: Option<&BackendOption>,
    _cfg: &CharlieBotConfig,
    _launch: LaunchArgs,
  ) -> anyhow::Result<Box<dyn AgentBackend>> {
    let option = option.context("script backend requires an option")?;
    let key = YamlValue::String("script".to_string());
    let script = option
      .type_fields
      .get(&key)
      .and_then(YamlValue::as_str)
      .context("scripted option has no script")?
      .to_string();
    let response_key = YamlValue::String("one_shot_response".to_string());
    let one_shot_response =
      option.type_fields.get(&response_key).and_then(YamlValue::as_str).map(str::to_string);
    let prompt_capture_key = YamlValue::String("prompt_capture".to_string());
    let prompt_capture =
      option.type_fields.get(&prompt_capture_key).and_then(YamlValue::as_str).map(PathBuf::from);
    let translation_error = option.backend_type == "translation_error_script";
    Ok(Box::new(ScriptBackend { script, one_shot_response, prompt_capture, translation_error }))
  }
}

struct ScriptBackend {
  script: String,
  one_shot_response: Option<String>,
  prompt_capture: Option<PathBuf>,
  translation_error: bool,
}

impl AgentBackend for ScriptBackend {
  fn instructions_target(&self) -> Option<(&'static str, &'static str)> {
    None
  }

  fn prepare_transport(&mut self, _log_dir: &Path) -> anyhow::Result<()> {
    Ok(())
  }

  fn build_command(&self, prompt: &str) -> anyhow::Result<Vec<String>> {
    if let Some(path) = &self.prompt_capture {
      let mut capture = OpenOptions::new().create(true).append(true).open(path)?;
      writeln!(capture, "{}", serde_json::to_string(prompt)?)?;
    }
    Ok(vec!["/bin/sh".to_string(), "-c".to_string(), self.script.clone()])
  }

  fn prepare_env(&self, env: Env) -> anyhow::Result<Env> {
    Ok(env)
  }

  fn stdin_prompt(&self, _prompt: &str) -> Option<String> {
    None
  }

  fn translator(&self) -> Box<dyn Translate> {
    if self.translation_error { Box::new(FailingTranslate) } else { Box::new(IdentityTranslate) }
  }

  fn transport(&self) -> TransportKind {
    TransportKind::RawLog
  }

  fn one_shot_text<'a>(
    &'a mut self,
    base_env: &'a Env,
    _prompt: &'a str,
    _system: &'a str,
    _timeout: Option<Duration>,
  ) -> Option<BoxFuture<'a, anyhow::Result<String>>> {
    // `$session` in the answer is the session that the call's environment names.
    let session = base_env.get(SESSION_ID_ENV).map_or("no session", String::as_str);
    let response = self.one_shot_response.as_ref().map(|text| text.replace("$session", session));
    Some(Box::pin(async move { response.context("scripted backend has no one-shot response") }))
  }
}

struct IdentityTranslate;

impl Translate for IdentityTranslate {
  fn translate(&mut self, raw: Value) -> anyhow::Result<Vec<Value>> {
    Ok(vec![raw])
  }
}

struct FailingTranslate;

impl Translate for FailingTranslate {
  fn translate(&mut self, raw: Value) -> anyhow::Result<Vec<Value>> {
    if raw.get("type").and_then(Value::as_str) == Some("translate_error") {
      anyhow::bail!("synthetic translator failure");
    }
    Ok(vec![raw])
  }
}

fn register_scripted_backend(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  for (type_name, restart_reattach, lifecycle) in [
    ("codex", false, None),
    ("covered_script", true, None),
    ("uncovered_script", false, None),
    ("native_id_script", false, None),
    ("translation_error_script", false, None),
    ("fallback_script", false, Some(Arc::new(FallbackLifecycle) as Arc<dyn BackendLifecycle>)),
  ] {
    registry.backend_type(BackendTypeRegistration {
      type_name,
      traits: BackendTraits {
        resume: if type_name == "native_id_script" {
          ResumeStyle::NativeId
        } else {
          ResumeStyle::CliFlag
        },
        restart_reattach,
        preassigned_session_id: false,
        family_prefix: None,
        manual_compact: false,
        compact_hint: None,
        resume_reloads_instructions: true,
        worker_resume_reloads_instructions: false,
        review_image_reads: ReviewImageReads::None,
      },
      option_model: |_| Ok(()),
      factory: Arc::new(ScriptFactory),
      lifecycle,
      translate_fallback: false,
    })?;
  }
  Ok(())
}

fn registry() -> Arc<RuntimeHooks> {
  Arc::new(base_registry())
}

fn base_registry() -> RuntimeHooks {
  let mut registry = RuntimeHooks::new();
  charliebot_tasks::test_support::empty_memory::register(&mut registry)
    .expect("the memory entries reader registers");
  registry.install_package("test.scripted_backend", register_scripted_backend).unwrap();
  registry
    .install_package("charliebot_agents.claude_code", |hooks| {
      charliebot_backends::drivers::claude_code::register(hooks).map(|_| ())
    })
    .unwrap();
  registry.install_package("charliebot.web_reply", charliebot_web_reply::register).unwrap();
  registry
}

/// The bound-next-fire reader of these tests: no scheduled task binds a session, so the pending-wake check reads an
/// empty set.
fn no_bound_next_fire(
  _features: &Arc<FeatureContext>,
  _now: UtcDateTime,
) -> anyhow::Result<HashSet<String>> {
  Ok(HashSet::new())
}

/// The held-run reader of these tests: no run is held.
struct NoHeldRuns;

impl HeldRunsReader for NoHeldRuns {
  fn held_run_reasons(&self) -> anyhow::Result<Vec<HeldRunReason>> {
    Ok(Vec::new())
  }
}

/// The standard registry plus the readers the pending-wake check needs. Without them the check errors on its missing
/// readers, and an error ends the turn where a block would continue it.
fn registry_with_wake_readers() -> Arc<RuntimeHooks> {
  let mut registry = base_registry();
  registry.bound_next_fire(no_bound_next_fire).expect("the bound next fire reader registers once");
  registry.register_held_runs(Arc::new(NoHeldRuns)).expect("the held run reader registers once");
  Arc::new(registry)
}

/// The turn-end check `gate` of `a_reattach_queued_while_its_manager_run_is_live_drops_at_dequeue`: it owns the
/// sessions that carry the `gate_check` marker, and it blocks a turn that holds a `run_finished` fact, the way the
/// re-attach's own checkpoint finds one.
struct GateCheck;

impl TurnContribution for GateCheck {
  fn applies_to_turn(
    &self,
    _features: &FeatureContext,
    meta: &SessionMetadata,
  ) -> anyhow::Result<bool> {
    Ok(meta.extra("gate_check").is_some())
  }

  fn turn_end_check_names(&self) -> &'static [&'static str] {
    &["gate"]
  }

  fn run_turn_end_check<'a>(
    &'a self,
    _name: &'a str,
    _features: &'a Arc<FeatureContext>,
    input: &'a TurnInput,
  ) -> BoxFuture<'a, anyhow::Result<CheckResult>> {
    Box::pin(async move {
      let ended = input.turn.iter().any(|event| event["type"] == event_types::RUN_FINISHED);
      Ok(if ended {
        CheckResult::Block("the run ended again".to_string())
      } else {
        CheckResult::Pass
      })
    })
  }
}

/// The standard registry with the gate ahead of the web contribution, so the gate owns the sessions it marks.
fn registry_with_gate() -> Arc<RuntimeHooks> {
  let mut registry = RuntimeHooks::new();
  charliebot_tasks::test_support::empty_memory::register(&mut registry)
    .expect("the memory entries reader registers");
  registry.install_package("test.scripted_backend", register_scripted_backend).unwrap();
  registry
    .install_package("charliebot_agents.claude_code", |hooks| {
      charliebot_backends::drivers::claude_code::register(hooks).map(|_| ())
    })
    .unwrap();
  registry
    .install_package("test.gate", |registry| {
      registry.turn_contribution("gate", Arc::new(GateCheck))?;
      Ok(())
    })
    .unwrap();
  registry.install_package("charliebot.web_reply", charliebot_web_reply::register).unwrap();
  Arc::new(registry)
}

fn register_test_devin(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  let host = DEVIN_HOST
    .with(|cell| cell.borrow_mut().take().expect("the fake Devin host is set before registration"));
  charliebot_backends::drivers::devin::register_with_host(registry, host)
}

fn registry_with_devin(fake_bin: &Path, fake_home: &Path) -> Arc<RuntimeHooks> {
  DEVIN_HOST.with(|cell| {
    *cell.borrow_mut() =
      Some(CliHost { path: fake_bin.to_string_lossy().into_owned(), home: fake_home.to_path_buf() })
  });
  let mut registry = RuntimeHooks::new();
  charliebot_tasks::test_support::empty_memory::register(&mut registry)
    .expect("the memory entries reader registers");
  registry.install_package("test.scripted_backend", register_scripted_backend).unwrap();
  registry
    .install_package("charliebot_agents.claude_code", |hooks| {
      charliebot_backends::drivers::claude_code::register(hooks).map(|_| ())
    })
    .unwrap();
  registry.install_package("charliebot.web_reply", charliebot_web_reply::register).unwrap();
  registry.install_package("test.devin", register_test_devin).unwrap();
  Arc::new(registry)
}

fn devin_option() -> BackendOption {
  BackendOption {
    id: "devin".to_string(),
    label: "Devin".to_string(),
    model: "swe-2-test".to_string(),
    prompt_overlay: None,
    billing: None,
    backend_type: "devin".to_string(),
    type_fields: Mapping::new(),
    visible: true,
    manager_turns_only: false,
  }
}

fn stage_fake_devin(bin_dir: &Path) -> anyhow::Result<()> {
  std::fs::create_dir_all(bin_dir)?;
  write_executable(&bin_dir.join("devin"), FAKE_DEVIN);
  Ok(())
}

/// Stages `responses/<call>/` of the fake devin: its ACP error object (`error.json`, when `error` is not empty), its exit
/// code and, on `succeeded`, its answer.
fn stage_devin_response(
  bin_dir: &Path,
  call: usize,
  error: &str,
  exit_code: i32,
  succeeded: bool,
) -> anyhow::Result<()> {
  let response = bin_dir.join("responses").join(call.to_string());
  std::fs::create_dir_all(&response)?;
  if !error.is_empty() {
    std::fs::write(response.join("error.json"), error)?;
  }
  std::fs::write(response.join("exit_code"), exit_code.to_string())?;
  if succeeded {
    std::fs::write(response.join("answer.txt"), "The number is 41.\n")?;
  }
  Ok(())
}

/// The fake-program helper of `charliebot-agents`.
fn fake_program_bin() -> PathBuf {
  charliebot_shell_harness::built_binary("fake_program")
}

async fn run_fake_devin_manager_turn(
  home: &Path,
  fake_bin: &Path,
  session_id: &str,
  native_session_id: Option<&str>,
) -> anyhow::Result<(Option<String>, Arc<FeatureContext>, Vec<ChatEvent>)> {
  test_final_stdout::use_final_stdout_supervisor(fake_program_bin());
  let option = devin_option();
  let registry = registry_with_devin(fake_bin, home);
  let (cfg, tasks) = config_with_features(home, Some(option.clone()), registry.clone())?;
  let features = &tasks.features;
  let mut meta = SessionMetadata::new(session_id, "Devin retry", TaskProfile::Manager);
  meta.backend = option.id.clone();
  meta.cc_session_id = native_session_id.map(str::to_string);
  save_session_metadata(features, registry.as_ref(), &meta)?;
  let queue = Arc::clone(&tasks.queue);
  let result = run_turn(
    Arc::clone(&queue),
    cfg,
    meta.clone(),
    callbacks(&tasks, Arc::new(Mutex::new(Vec::new()))),
    format!("{session_id}-input"),
    option,
  )
  .await?;
  queue.shutdown().await?;
  let events = features.store.load_chat_events_sync(session_id)?;
  Ok((result, Arc::clone(features), events))
}

fn config(home: &Path, option: Option<BackendOption>) -> CharlieBotConfig {
  let options = option.into_iter().collect::<Vec<_>>();
  let pool: Vec<String> = options.iter().map(|backend| backend.id.clone()).collect();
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
      min_free_disk_gib: 0,
      enable_session_cpu_weight: true,
      enable_session_io_weight: true,
      enable_local_work_guard: false,
      backend_check_exempt_files: Vec::new(),
      enable_foreground_guard_alert: false,
      enable_offline_shell: false,
    },
    paths: PathsConfig {
      workspace_dirs: Vec::new(),
      worktree_dir: "/synthetic/worktrees".to_string(),
      scratch_dir: "/synthetic/scripts".to_string(),
      secret_files: Vec::new(),
    },
    backends: BackendsConfig {
      entries: Default::default(),
      routing: None,
      options,
      pools: charliebot_tasks::test_support::recovery_support::declared_pools(pool.clone()).0,
      calls: charliebot_tasks::test_support::recovery_support::declared_pools(pool).1,
    },
    ui: UiConfig { home_services: Vec::new(), user_name: None, known_terms: Vec::new() },
    remote_run: RemoteRunConfig::default(),
    github: Default::default(),
    linear: Default::default(),
    accounts: AccountsConfig::default(),
    sections: Sections::default(),
  }
}

fn backend_option(script: String) -> BackendOption {
  backend_option_for("fake", "codex", script, None)
}

fn backend_option_with_response(script: String, one_shot_response: Option<&str>) -> BackendOption {
  backend_option_for("fake", "codex", script, one_shot_response)
}

fn backend_option_for(
  id: &str,
  backend_type: &str,
  script: String,
  one_shot_response: Option<&str>,
) -> BackendOption {
  let mut type_fields = Mapping::new();
  type_fields.insert(YamlValue::String("script".to_string()), YamlValue::String(script));
  if let Some(response) = one_shot_response {
    type_fields.insert(
      YamlValue::String("one_shot_response".to_string()),
      YamlValue::String(response.to_string()),
    );
  }
  BackendOption {
    id: id.to_string(),
    label: "Fake".to_string(),
    prompt_overlay: None,
    billing: None,
    model: "fake-model".to_string(),
    backend_type: backend_type.to_string(),
    type_fields,
    visible: true,
    manager_turns_only: false,
  }
}

fn save_session_metadata(
  features: &FeatureContext,
  registry: &RuntimeHooks,
  meta: &SessionMetadata,
) -> anyhow::Result<()> {
  std::fs::create_dir_all(features.store.session_dir(&meta.id))?;
  std::fs::write(
    features.store.metadata_path(&meta.id),
    meta.to_json_string(&registry.metadata_slots(), true),
  )?;
  Ok(())
}

fn config_with_features(
  home: &Path,
  option: Option<BackendOption>,
  registry: Arc<RuntimeHooks>,
) -> anyhow::Result<(Arc<CharlieBotConfig>, Arc<TaskRuntime>)> {
  let cfg = Arc::new(config(home, option));
  config_with_features_from_config(cfg, registry)
}

fn config_with_features_from_config(
  cfg: Arc<CharlieBotConfig>,
  registry: Arc<RuntimeHooks>,
) -> anyhow::Result<(Arc<CharlieBotConfig>, Arc<TaskRuntime>)> {
  let repo = Path::new(env!("CARGO_MANIFEST_DIR"))
    .ancestors()
    .nth(4)
    .context("tasks crate manifest has no repository root ancestor")?;
  let checkout = turn_test_checkout(repo, &cfg.charliebot_home)?;
  config_with_features_from_config_and_agent_path(cfg, registry, "/usr/bin".to_string(), &checkout)
}

/// A checkout for a turn test: the repository's files, and an empty turn-end hook list, so the test's persisted
/// event stream carries the turn's own events and not the served list's checks.
fn turn_test_checkout(repo: &Path, home: &Path) -> anyhow::Result<PathBuf> {
  charliebot_tasks::test_support::served_checkout(repo, home)
}

fn config_with_features_at_checkout(
  home: &Path,
  option: Option<BackendOption>,
  registry: Arc<RuntimeHooks>,
  checkout: &Path,
) -> anyhow::Result<(Arc<CharlieBotConfig>, Arc<TaskRuntime>)> {
  config_with_features_from_config_and_agent_path(
    Arc::new(config(home, option)),
    registry,
    "/usr/bin".to_string(),
    checkout,
  )
}

fn config_with_features_from_config_and_agent_path(
  cfg: Arc<CharlieBotConfig>,
  registry: Arc<RuntimeHooks>,
  agent_path: String,
  checkout: &Path,
) -> anyhow::Result<(Arc<CharlieBotConfig>, Arc<TaskRuntime>)> {
  std::fs::create_dir_all(&cfg.charliebot_home)?;
  let config_value = Arc::clone(&cfg);
  let config_file = cfg.config_file();
  let config_reload = HotReload::new(
    config_file,
    "golden_config_reload_failed",
    Box::new(move || Ok((*config_value).clone())),
  );
  let credential_home = cfg.charliebot_home.clone();
  let credentials_reload = HotReload::new(
    cfg.credentials_file(),
    "golden_credentials_reload_failed",
    Box::new(move || load_credentials(&credential_home)),
  );
  let test_hooks = Arc::new(InertHooks);
  let store = Store::new(
    (*cfg).clone(),
    registry.metadata_slots(),
    StoreHooks {
      account_labels: Some(test_hooks.clone()),
      anchor_reconciler: Some(Arc::new(CopySessionAnchor)),
      sequence_listing: Some(test_hooks.clone()),
      sequence_archive: Some(test_hooks.clone()),
      sequence_binding_mover: Some(test_hooks),
      runtime_events: Some(Arc::new(EmptyRuntimeEventHooks)),
    },
  )?;
  let mut agent_env =
    charliebot_agents::gh_wrapper::stub_environment(&cfg.charliebot_home, &agent_path);
  agent_env.insert("CLAUDECODE".to_string(), "stale-parent".to_string());
  agent_env.insert(
    charliebot_agents::launch_loop::SESSION_ID_ENV.to_string(),
    "stale-session".to_string(),
  );
  let templating = Arc::new(Templating::new(checkout, checkout, registry.page_packages(), None));
  let services = RuntimeServices::new(
    Arc::new(RepoRoot::new(Some(checkout.as_os_str().to_os_string()))?),
    templating,
    Arc::new(AgentBaseEnvironment { values: agent_env }),
    StartupStop::default(),
  );
  let features = Arc::new(FeatureContext::new(
    Arc::new(config_reload),
    Arc::new(credentials_reload),
    Arc::new(store),
    registry,
    services,
  ));
  Ok((Arc::clone(&cfg), task_runtime_over(features)))
}

fn session_meta(session_id: &str, session_kind: &str, mode: &str) -> SessionMetadata {
  charliebot_services::thread_origin::register_origin_field("slack", "slack_origin");
  let mut meta = SessionMetadata::new(session_id, "Session 1", TaskProfile::Manager);
  if mode == "unknown_id" {
    meta.backend = "deleted-id".to_string();
  } else if mode != "refused" {
    meta.backend = "fake".to_string();
  }
  if session_kind == "thread" {
    meta.extra.insert(
      "slack_origin".to_string(),
      json!({
        "team_id": "synthetic-team",
        "channel_id": "synthetic-channel",
        "thread_ts": "1700000000.000100"
      }),
    );
  }
  meta
}

fn callbacks(tasks: &TaskRuntime, unread: Arc<Mutex<Vec<String>>>) -> SessionCallbacks {
  let features = Arc::clone(&tasks.features);
  let persist_features = Arc::clone(&features);
  let persist_and_broadcast: PersistAndBroadcastFn = Arc::new(move |session_id, event| {
    let store = Arc::clone(&persist_features.store);
    Box::pin(async move {
      store.persist_and_broadcast(&session_id, event).await?;
      Ok(())
    })
  });
  let unread_features = Arc::clone(&features);
  let mark_unread: MarkUnreadFn = Arc::new(move |session_id| {
    let store = Arc::clone(&unread_features.store);
    let unread = Arc::clone(&unread);
    Box::pin(async move {
      unread.lock().expect("golden unread mutex is not poisoned").push(session_id.clone());
      store.mark_unread(&session_id).await?;
      Ok(())
    })
  });
  let persist_cc_session_id: PersistNativeIdFn =
    Arc::new(move |_session_id, value, _backend| Box::pin(async move { Ok(Some(value)) }));
  let persist_account_label: PersistAccountLabelFn =
    Arc::new(move |_session_id, label| Box::pin(async move { Ok(Some(label)) }));
  SessionCallbacks {
    features,
    completion: Arc::clone(&tasks.completion),
    pool: Arc::clone(&tasks.pool),
    persist_and_broadcast,
    mark_unread,
    persist_cc_session_id,
    persist_account_label: Some(persist_account_label),
    context_state: Some(Arc::new(move |_session_id, _session_meta| {
      Box::pin(async { Ok((None, None)) })
    })),
    task_tree_activity: Arc::new(|_session_id| Ok((false, "".to_string()))),
    after_round: None,
  }
}

fn scripted_process(events: &[Value], exit_code: i32, stderr: &str) -> anyhow::Result<String> {
  let lines = events.iter().map(serde_json::to_string).collect::<Result<Vec<_>, _>>()?;
  let mut script = format!("cat <<'CB_EVENTS'\n{}\nCB_EVENTS\n", lines.join("\n"));
  if !stderr.is_empty() {
    script.push_str(&format!("cat <<'CB_STDERR' >&2\n{stderr}\nCB_STDERR\n"));
  }
  script.push_str(&format!("exit {exit_code}\n"));
  Ok(script)
}

async fn run_fresh_case(
  case: &GoldenCase,
  temp: &TempDir,
  index: usize,
  registry: Arc<RuntimeHooks>,
) -> anyhow::Result<(Vec<ChatEvent>, Vec<String>)> {
  let configured_option = if case.mode == "unknown_id" {
    Some(backend_option(String::new()))
  } else if case.mode == "refused" {
    None
  } else {
    Some(backend_option(scripted_process(&case.events, case.exit_code, &case.stderr)?))
  };
  let turn_option = if case.mode == "unknown_id" { None } else { configured_option.clone() };
  let home = temp.path().join(format!("home-{index}"));
  let slots = registry.metadata_slots();
  let (cfg, tasks) = config_with_features(&home, configured_option, Arc::clone(&registry))?;
  let features = &tasks.features;
  let meta = session_meta(&case.session_id, &case.session_kind, &case.mode);
  std::fs::create_dir_all(features.store.session_dir(&meta.id))?;
  std::fs::write(features.store.metadata_path(&meta.id), meta.to_json_string(&slots, true))?;
  let unread = Arc::new(Mutex::new(Vec::new()));
  let callbacks = callbacks(&tasks, Arc::clone(&unread));
  let queue = Arc::clone(&tasks.queue);
  let run_id = format!("golden-run-{index}");
  let transport_dir = home.join("runs").join(&meta.id).join(&run_id);
  std::fs::create_dir_all(&transport_dir)?;
  let on_task_spawn: TaskSpawnCallback = Arc::new(|_pid, _start| Box::pin(async { Ok(()) }));
  let on_task_finish: TaskFinishCallback =
    Arc::new(|_native_id, _exit_code, _extras, _done_event, _run_error| {
      Box::pin(async { Ok(false) })
    });
  queue
    .run_message(MasterTurnRequest {
      cfg,
      session_meta: meta.clone(),
      user_content: "hi".to_string(),
      callbacks,
      user_event_ids: Vec::new(),
      task_instructions: "instructions".to_string(),
      task_run: TaskRunBinding {
        session_id: meta.id.clone(),
        run_id,
        transport_dir,
        fresh_native_context: false,
      },
      on_task_spawn,
      on_task_finish,
      backend_option: turn_option,
      extra_claude_flags: None,
      uploaded_files: None,
      extra_env: None,
    })
    .await?;
  queue.shutdown().await?;
  let events = features.store.load_chat_events_sync(&case.session_id)?;
  let unread = unread.lock().expect("golden unread mutex is not poisoned").clone();
  Ok((events, unread))
}

async fn run_resume_case(
  case: &GoldenCase,
  temp: &TempDir,
  index: usize,
  registry: Arc<RuntimeHooks>,
) -> anyhow::Result<(Vec<ChatEvent>, Vec<String>)> {
  let option = backend_option(String::new());
  let home = temp.path().join(format!("home-{index}"));
  let slots = registry.metadata_slots();
  let (cfg, tasks) = config_with_features(&home, Some(option.clone()), Arc::clone(&registry))?;
  let features = &tasks.features;
  let meta = session_meta(&case.session_id, &case.session_kind, &case.mode);
  std::fs::create_dir_all(features.store.session_dir(&meta.id))?;
  std::fs::write(features.store.metadata_path(&meta.id), meta.to_json_string(&slots, true))?;
  let unread = Arc::new(Mutex::new(Vec::new()));
  let callbacks = callbacks(&tasks, Arc::clone(&unread));
  let queue = Arc::clone(&tasks.queue);
  let raw_path = home.join("resume").join("agent.raw.ndjson");
  std::fs::create_dir_all(raw_path.parent().context("resume log parent is missing")?)?;
  let raw =
    case.events.iter().map(serde_json::to_string).collect::<Result<Vec<_>, _>>()?.join("\n");
  std::fs::write(&raw_path, format!("{raw}\n"))?;
  let record = MasterResumeRecord {
    pid: None,
    pid_start: None,
    started_at: UtcDateTime::now(),
    raw_log: raw_path,
    native_session_id: None,
    user_event_ids: Vec::new(),
  };
  let run_id = format!("golden-resume-{index}");
  let transport_dir = home.join("runs").join(&meta.id).join(&run_id);
  std::fs::create_dir_all(&transport_dir)?;
  let on_task_spawn: TaskSpawnCallback = Arc::new(|_pid, _start| Box::pin(async { Ok(()) }));
  let on_task_finish: TaskFinishCallback =
    Arc::new(|_native_id, _exit_code, _extras, _done_event, _run_error| {
      Box::pin(async { Ok(false) })
    });
  let receiver = queue
    .enqueue_master_resume(MasterResumeRequest {
      cfg,
      session_meta: meta,
      record,
      callbacks,
      is_alive: Arc::new(|| false),
      task_run: TaskRunBinding {
        session_id: case.session_id.clone(),
        run_id,
        transport_dir,
        fresh_native_context: false,
      },
      on_task_spawn,
      on_task_finish,
      extra_env: None,
      backend_option: option.clone(),
    })
    .await?;
  receiver.await.context("resume consumer closed the turn result")??;
  queue.shutdown().await?;
  let events = features.store.load_chat_events_sync(&case.session_id)?;
  let unread = unread.lock().expect("golden unread mutex is not poisoned").clone();
  Ok((events, unread))
}

fn normalize_event(event: &Value) -> Value {
  let mut event = event.clone();
  let Some(fields) = event.as_object_mut() else { return event };
  for key in ["id", "timestamp", "event_index"] {
    fields.remove(key);
  }
  if fields.get("type").and_then(Value::as_str) == Some("master_done") {
    fields.remove("run_id");
    for key in ["total_ms", "spawn_to_first_event_ms", "first_assistant_ms", "thinking_seconds"] {
      if fields.contains_key(key) {
        fields.insert(key.to_string(), json!("<elapsed>"));
      }
    }
  }
  event
}

fn noop_task_spawn() -> TaskSpawnCallback {
  Arc::new(|_pid, _start| Box::pin(async { Ok(()) }))
}

fn noop_task_finish() -> TaskFinishCallback {
  Arc::new(|_native_id, _exit_code, _extras, _done_event, _run_error| Box::pin(async { Ok(false) }))
}

async fn run_turn(
  queue: Arc<MasterQueue>,
  cfg: Arc<CharlieBotConfig>,
  meta: SessionMetadata,
  callbacks: SessionCallbacks,
  event_id: String,
  option: BackendOption,
) -> anyhow::Result<Option<String>> {
  run_turn_with_spawn(queue, cfg, meta, callbacks, event_id, Some(option), noop_task_spawn()).await
}

/// Runs one manager turn. `backend_option` is the turn's member; `None` is the item of a re-attached run, which names
/// no option and reads the session's member.
async fn run_turn_with_spawn(
  queue: Arc<MasterQueue>,
  cfg: Arc<CharlieBotConfig>,
  meta: SessionMetadata,
  callbacks: SessionCallbacks,
  event_id: String,
  backend_option: Option<BackendOption>,
  on_task_spawn: TaskSpawnCallback,
) -> anyhow::Result<Option<String>> {
  let run_id = format!("run-{event_id}");
  let transport_dir = cfg.sessions_dir().join(&meta.id).join("data").join("runs").join(&run_id);
  std::fs::create_dir_all(&transport_dir)?;
  queue
    .run_message(MasterTurnRequest {
      cfg,
      session_meta: meta.clone(),
      user_content: "synthetic prompt".to_string(),
      callbacks,
      user_event_ids: vec![event_id],
      task_instructions: "synthetic instructions".to_string(),
      task_run: TaskRunBinding {
        session_id: meta.id,
        run_id,
        transport_dir,
        fresh_native_context: false,
      },
      on_task_spawn,
      on_task_finish: noop_task_finish(),
      backend_option,
      extra_claude_flags: None,
      uploaded_files: None,
      extra_env: None,
    })
    .await
}

fn golden_cases() -> anyhow::Result<Vec<GoldenCase>> {
  let fixture: Value = serde_json::from_str(GOLDEN_FIXTURE)?;
  anyhow::ensure!(fixture["base_commit"] == "a572e7ca71858d9ba52f0abc2726fa44213210ac");
  let mut expected = fixture["expected"].clone();
  replace_fixture_times(&mut expected);
  Ok(serde_json::from_value(expected)?)
}

fn replace_fixture_times(value: &mut Value) {
  match value {
    Value::String(text) => *text = text.replace("$TIME", "2026-01-01T00:00:00Z"),
    Value::Array(values) => values.iter_mut().for_each(replace_fixture_times),
    Value::Object(fields) => fields.values_mut().for_each(replace_fixture_times),
    _ => {}
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn manager_turn_matches_recorded_event_stream_matrix() -> anyhow::Result<()> {
  let cases = golden_cases()?;
  assert_eq!(cases.len(), CASE_COUNT, "turn golden matrix size changed");
  let temp = tempfile::tempdir()?;
  let numbered_cases = cases.iter().enumerate();
  for (zero_index, case) in numbered_cases {
    // Each case binds its own startup, and a registry binds its lifecycles once, so each case has a registry of its own.
    let registry = registry();
    let index = zero_index + 1;
    let (actual, unread) = if case.mode == "resume" {
      run_resume_case(case, &temp, index, Arc::clone(&registry)).await?
    } else {
      run_fresh_case(case, &temp, index, Arc::clone(&registry)).await?
    };
    let actual = actual.iter().map(|event| normalize_event(&event.to_value())).collect::<Vec<_>>();
    let expected = case.persisted.iter().map(normalize_event).collect::<Vec<_>>();
    assert_eq!(actual, expected, "persisted events differ for {}", case.name);
    assert_eq!(unread, case.mark_unread, "unread calls differ for {}", case.name);
  }
  Ok(())
}

/// Runs one manager turn of `run_id` on `queue`, with `on_task_spawn` as its spawn gate.
async fn run_manager_turn_for(
  queue: &Arc<MasterQueue>,
  cfg: Arc<CharlieBotConfig>,
  meta: &SessionMetadata,
  callbacks: SessionCallbacks,
  option: BackendOption,
  run_id: &str,
  on_task_spawn: TaskSpawnCallback,
) -> anyhow::Result<()> {
  let transport_dir = cfg.sessions_dir().join(&meta.id).join("data").join("runs").join(run_id);
  std::fs::create_dir_all(&transport_dir)?;
  queue
    .run_message(MasterTurnRequest {
      cfg,
      session_meta: meta.clone(),
      user_content: "synthetic prompt".to_string(),
      callbacks,
      user_event_ids: Vec::new(),
      task_instructions: "synthetic instructions".to_string(),
      task_run: TaskRunBinding {
        session_id: meta.id.clone(),
        run_id: run_id.to_string(),
        transport_dir,
        fresh_native_context: false,
      },
      on_task_spawn,
      on_task_finish: noop_task_finish(),
      backend_option: Some(option),
      extra_claude_flags: None,
      uploaded_files: None,
      extra_env: None,
    })
    .await?;
  Ok(())
}

/// A manager launch that the store refuses for a stop request ends its turn as a stop: the refusal records the run as
/// interrupted, logs no crash and no task failure, and persists no agent error. The next turn of the session launches.
#[tokio::test]
#[ignore = "integration"]
async fn a_stopped_launch_ends_the_turn_as_a_stop_and_the_master_keeps_running()
-> anyhow::Result<()> {
  let logs = LogCapture::default();
  let _capture = logs.install();
  let temp = tempfile::tempdir()?;
  let home = temp.path().join("home");
  let option = backend_option(scripted_process(
    &[json!({"type": "system", "subtype": "init", "session_id": "stop-refusal-native-session"})],
    0,
    "",
  )?);
  let registry = registry();
  let (cfg, tasks) = config_with_features(&home, Some(option.clone()), Arc::clone(&registry))?;
  let features = &tasks.features;
  let meta = session_meta("synthetic-stop-refusal-session", "root", "");
  save_session_metadata(features, &registry, &meta)?;
  let queue = Arc::clone(&tasks.queue);
  let unread = Arc::new(Mutex::new(Vec::new()));

  let refused_run = "run-stop-refused";
  let guard = features.store.control_lock().await;
  features
    .store
    .register_run_locked(&guard, &meta.id, manager_turn_record(&meta.id, refused_run), None)
    .await?;
  drop(guard);
  features.store.request_stop(&meta.id, refused_run, "synthetic-stop").await?;

  let spawns = Arc::new(AtomicUsize::new(0));
  let refuse_launch: TaskSpawnCallback = {
    let store = Arc::clone(&features.store);
    let session_id = meta.id.clone();
    let run_id = refused_run.to_string();
    let spawns = Arc::clone(&spawns);
    Arc::new(move |pid, pid_start| {
      let store = Arc::clone(&store);
      let session_id = session_id.clone();
      let run_id = run_id.clone();
      let spawns = Arc::clone(&spawns);
      Box::pin(async move {
        spawns.fetch_add(1, Ordering::SeqCst);
        let pid_start = pid_start.context("the spawned process has no pinned pid_start")?;
        store.record_launch(&session_id, &run_id, pid, &pid_start).await?;
        Ok(())
      })
    })
  };
  run_manager_turn_for(
    &queue,
    Arc::clone(&cfg),
    &meta,
    callbacks(&tasks, Arc::clone(&unread)),
    option,
    refused_run,
    refuse_launch,
  )
  .await?;

  assert_eq!(spawns.load(Ordering::SeqCst), 1, "the refused launch reached the spawn gate once");
  let facts = features.store.node_state(&meta.id)?;
  assert_eq!(facts.runs.terminal_outcome(refused_run)?, Some(RunOutcomeKind::Interrupted));
  let logged = logs.text();
  assert!(logged.contains("master_cc_launch_stopped"), "{logged}");
  assert!(!logged.contains("master_cc_crashed"), "{logged}");
  assert!(!logged.contains("task_run_failed"), "{logged}");
  let events = features.store.load_chat_events_sync(&meta.id)?;
  assert!(
    events.iter().all(|event| event.to_value()["type"] != event_types::ASSISTANT_ERROR),
    "a stopped launch persists no agent error"
  );

  let marker = temp.path().join("next-turn-launched");
  let next_option = backend_option(format!("touch '{}'\nexit 0\n", marker.display()));
  run_manager_turn_for(
    &queue,
    cfg,
    &meta,
    callbacks(&tasks, unread),
    next_option,
    "run-after-stop",
    noop_task_spawn(),
  )
  .await?;
  queue.shutdown().await?;
  assert!(marker.exists(), "the master launched the session's next turn after the stopped launch");
  Ok(())
}

/// A start that fails for its own reason ends the turn as a crash with its text. A start that the server's stop refused
/// ends no turn: it logs no crash, persists no error or turn end, and leaves the run queued for the next boot.
#[tokio::test]
#[ignore = "integration"]
async fn a_start_refused_by_the_server_stop_is_no_crash_and_another_start_error_is()
-> anyhow::Result<()> {
  let logs = LogCapture::default();
  let _capture = logs.install();
  let temp = tempfile::tempdir()?;
  let home = temp.path().join("home");
  let option = backend_option("exit 0\n".to_string());
  let registry = registry();
  let (cfg, tasks) = config_with_features(&home, Some(option.clone()), Arc::clone(&registry))?;
  let features = &tasks.features;
  let meta = session_meta("synthetic-server-stop-session", "root", "");
  save_session_metadata(features, &registry, &meta)?;
  let queue = Arc::clone(&tasks.queue);
  let unread = Arc::new(Mutex::new(Vec::new()));
  let turn_events = || -> anyhow::Result<Vec<Value>> {
    Ok(
      features
        .store
        .load_chat_events_sync(&meta.id)?
        .iter()
        .map(|event| event.to_value())
        .filter(|event| {
          event["type"] == event_types::ASSISTANT_ERROR || event["type"] == event_types::MASTER_DONE
        })
        .collect(),
    )
  };

  let failing_launch: TaskSpawnCallback =
    Arc::new(|_, _| Box::pin(async { Err(anyhow::anyhow!("synthetic start failure")) }));
  run_manager_turn_for(
    &queue,
    Arc::clone(&cfg),
    &meta,
    callbacks(&tasks, Arc::clone(&unread)),
    option.clone(),
    "run-start-failed",
    failing_launch,
  )
  .await?;
  let logged = logs.text();
  assert!(logged.contains("master_cc_crashed"), "{logged}");
  let failed_events = turn_events()?;
  assert!(
    failed_events.iter().any(|event| event.to_string().contains("synthetic start failure")),
    "{failed_events:?}"
  );

  let held_run = "run-held-back";
  features
    .store
    .persist_and_broadcast(
      &meta.id,
      json!({"id":"held-back","type":event_types::USER,"content":"synthetic prompt"}),
    )
    .await?;
  let mut run = manager_turn_record(&meta.id, held_run);
  run.input_event_ids.push("held-back".to_string());
  let guard = features.store.control_lock().await;
  features.store.register_run_locked(&guard, &meta.id, run, None).await?;
  drop(guard);
  // A turn-end continuation of a re-attached turn finds the old process's identity on the run, and no launcher of its
  // own clears it.
  features.store.record_launch(&meta.id, held_run, 4242, "synthetic-pid-start").await?;
  features.services.startup_stop.cancel();
  let refused = run_turn(
    Arc::clone(&queue),
    cfg,
    meta.clone(),
    callbacks(&tasks, unread),
    "held-back".to_string(),
    option,
  )
  .await
  .expect_err("a refused start ends no turn");
  queue.shutdown().await?;

  assert!(refused.downcast_ref::<StartRefusedByStop>().is_some(), "{refused:#}");
  let logged = logs.text();
  assert!(logged.contains("master_cc_launch_stopped"), "{logged}");
  assert_eq!(logged.matches("master_cc_crashed").count(), 1, "{logged}");
  assert!(!logged.contains("session_consumer_item_error"), "{logged}");
  assert_eq!(turn_events()?, failed_events, "the held-back turn persists no error and no turn end");
  let facts = features.store.node_state(&meta.id)?;
  assert_eq!(facts.runs.terminal_outcome(held_run)?, None);
  assert!(!facts.runs.stop_requested(held_run, None));
  let held = features.store.newest_run_record_sync(&meta.id)?.unwrap();
  assert_eq!(held.id, held_run);
  assert_eq!(held.pid, None);
  assert_eq!(held.error, None);
  assert_eq!(held.input_event_ids, ["held-back"]);
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn turn_end_block_continues_through_run_launches() -> anyhow::Result<()> {
  let temp = tempfile::tempdir()?;
  let checkout = web_checks_checkout(temp.path())?;

  let prompt_capture = temp.path().join("backend-prompts.jsonl");
  let script = scripted_process(
    &[
      json!({"type":"system","subtype":"init","session_id":"synthetic-native-session"}),
      json!({"type":"assistant","message":{"content":[{"type":"text","text":"synthetic answer"}]}}),
      json!({"type":"result","subtype":"success","result":"","usage":{"input_tokens":1,"output_tokens":1}}),
    ],
    0,
    "",
  )?;
  let mut option = backend_option(script);
  option.type_fields.insert(
    YamlValue::String("prompt_capture".to_string()),
    YamlValue::String(prompt_capture.to_string_lossy().into_owned()),
  );
  let registry = registry();
  let home = temp.path().join("home");
  let (cfg, tasks) = config_with_features_at_checkout(
    &home,
    Some(option.clone()),
    Arc::clone(&registry),
    &checkout,
  )?;
  let features = &tasks.features;
  let meta = session_meta("turn-hook-continuation", "web", "fresh");
  save_session_metadata(features, &registry, &meta)?;
  let unread = Arc::new(Mutex::new(Vec::new()));
  let callbacks = callbacks(&tasks, unread);
  let queue = Arc::clone(&tasks.queue);
  features
    .store
    .persist_and_broadcast(
      &meta.id,
      json!({"id":"hook-block","type":event_types::USER,"content":"the question"}),
    )
    .await?;
  let mut run = charliebot_tasks::test_support::recovery_support::synthetic_run(
    &meta.id,
    "run-hook-block",
    RunKind::ManagerTurn,
  );
  run.input_event_ids.push("hook-block".to_string());
  run.started_at = Some(UtcDateTime::now());
  let guard = features.store.control_lock().await;
  features.store.register_run_locked(&guard, &meta.id, run, None).await?;
  drop(guard);

  run_turn(queue.clone(), cfg, meta.clone(), callbacks, "hook-block".to_string(), option).await?;
  queue.shutdown().await?;

  let prompts = std::fs::read_to_string(prompt_capture)?
    .lines()
    .map(serde_json::from_str::<String>)
    .collect::<Result<Vec<_>, _>>()?;
  assert_eq!(prompts.len(), 2, "the blocked turn must launch one continuation process");
  assert!(prompts[1].contains("web-reply: ") && prompts[1].contains("web-status: "), "{prompts:?}");

  let events = features.store.load_chat_events_sync(&meta.id)?;
  let hook_records: Vec<Value> = events
    .iter()
    .map(|event| event.to_value())
    .filter(|event| event["type"] == event_types::TURN_HOOKS)
    .collect();
  assert_eq!(
    hook_records.len(),
    2,
    "the initial run and its continuation each reach the checkpoint"
  );
  assert_eq!(hook_records[0]["results"][0]["name"], "web-reply");
  assert_eq!(hook_records[0]["results"][0]["result"], "block");
  assert_eq!(hook_records[0]["results"][1]["name"], "web-status");
  assert_eq!(hook_records[0]["results"][1]["result"], "block");
  assert_eq!(hook_records[1]["results"][0]["name"], "web-reply");
  assert_eq!(hook_records[1]["results"][0]["result"], "pass");
  let notice = events
    .iter()
    .map(|event| event.to_value())
    .find(|event| {
      event["type"] == event_types::WEB_REPLY_NOTICE
        && event[event_types::WEB_REPLY_NOTICE][event_types::INPUT_EVENT_ID] == "hook-block"
    })
    .context("the second web-reply check delivers its notice")?;
  assert_eq!(hook_records[1]["results"][0]["system_message"], notice["content"]);
  Ok(())
}

/// A message written while the previous turn ran, which replied on the web after it and ended. The turn that takes the
/// message answers in final text only: the check hands the turn back with the message, and the continuation's web reply
/// ends it.
#[tokio::test]
#[ignore = "integration"]
async fn a_message_that_waited_for_the_turn_is_handed_back_until_its_web_reply()
-> anyhow::Result<()> {
  let temp = tempfile::tempdir()?;
  let checkout = checks_checkout(temp.path(), &["web-reply"])?;
  let prompt_capture = temp.path().join("backend-prompts.jsonl");
  let script = scripted_process(
    &[
      json!({"type":"system","subtype":"init","session_id":"synthetic-native-session"}),
      json!({"type":"assistant","message":{"content":[{"type":"text","text":"synthetic answer"}]}}),
      json!({"type":"result","subtype":"success","result":"","usage":{"input_tokens":1,"output_tokens":1}}),
    ],
    0,
    "",
  )?;
  let mut option = backend_option(script);
  option.type_fields.insert(
    YamlValue::String("prompt_capture".to_string()),
    YamlValue::String(prompt_capture.to_string_lossy().into_owned()),
  );
  let registry = registry();
  let home = temp.path().join("home");
  let (cfg, tasks) = config_with_features_at_checkout(
    &home,
    Some(option.clone()),
    Arc::clone(&registry),
    &checkout,
  )?;
  let features = &tasks.features;
  let meta = session_meta("turn-hook-waited", "web", "fresh");
  save_session_metadata(features, &registry, &meta)?;
  for event in [
    json!({"id":"waited-input","type":event_types::USER,"content":"the waiting question"}),
    json!({"id":"earlier-reply","type":event_types::WEB_REPLY,"content":"an earlier answer"}),
    json!({"id":"earlier-done","type":event_types::MASTER_DONE}),
  ] {
    features.store.persist_and_broadcast(&meta.id, event).await?;
  }
  let mut run = charliebot_tasks::test_support::recovery_support::synthetic_run(
    &meta.id,
    "run-waited-input",
    RunKind::ManagerTurn,
  );
  run.input_event_ids.push("waited-input".to_string());
  run.started_at = Some(UtcDateTime::now());
  let guard = features.store.control_lock().await;
  features.store.register_run_locked(&guard, &meta.id, run, None).await?;
  drop(guard);

  // The second launch, the continuation, posts the web reply.
  let launches = Arc::new(AtomicUsize::new(0));
  let spawn_features = Arc::clone(features);
  let session_id = meta.id.clone();
  let on_spawn: TaskSpawnCallback =
    Arc::new(move |_, _| -> BoxFuture<'static, anyhow::Result<()>> {
      let launch = launches.fetch_add(1, Ordering::SeqCst) + 1;
      let features = Arc::clone(&spawn_features);
      let session_id = session_id.clone();
      Box::pin(async move {
        if launch == 2 {
          let reply = json!({"type": event_types::WEB_REPLY, "content": "the answer"});
          features.store.persist_and_broadcast(&session_id, reply).await?;
        }
        Ok(())
      })
    });
  let queue = Arc::clone(&tasks.queue);
  run_turn_with_spawn(
    queue.clone(),
    cfg,
    meta.clone(),
    callbacks(&tasks, Arc::new(Mutex::new(Vec::new()))),
    "waited-input".to_string(),
    Some(option),
    on_spawn,
  )
  .await?;
  queue.shutdown().await?;

  let prompts = std::fs::read_to_string(prompt_capture)?
    .lines()
    .map(serde_json::from_str::<String>)
    .collect::<Result<Vec<_>, _>>()?;
  assert_eq!(prompts.len(), 2, "the turn is handed back once: {prompts:?}");
  assert!(prompts[1].contains("the waiting question"), "{prompts:?}");
  let records = hook_records(features, &meta.id)?;
  assert_eq!(records.len(), 2);
  assert_eq!(entry_result(&records[0], "web-reply")["result"], "block");
  assert_eq!(entry_result(&records[1], "web-reply")["result"], "pass");
  let events = features.store.load_chat_events_sync(&meta.id)?;
  assert!(events.iter().all(|event| {
    event.get("type").and_then(CompactValue::as_str) != Some(event_types::WEB_REPLY_NOTICE)
  }));
  Ok(())
}

/// The status-reread loop through the real launch path: the status is over a day old and the input turn stored no set
/// after its message, so the first miss blocks and its continuation runs as a second process. The second miss passes with the items left as the
/// notice, and the check writes no status: the stored set is the one the session held before the turn.
#[tokio::test]
#[ignore = "integration"]
async fn status_reread_blocks_once_then_passes_with_its_notice_through_run_launches()
-> anyhow::Result<()> {
  let temp = tempfile::tempdir()?;
  let checkout = web_checks_checkout(temp.path())?;

  let prompt_capture = temp.path().join("backend-prompts.jsonl");
  let script = scripted_process(
    &[
      json!({"type":"system","subtype":"init","session_id":"synthetic-native-session"}),
      json!({"type":"assistant","message":{"content":[{"type":"text","text":"synthetic answer"}]}}),
      json!({"type":"result","subtype":"success","result":"","usage":{"input_tokens":1,"output_tokens":1}}),
    ],
    0,
    "",
  )?;
  let mut option = backend_option(script);
  option.type_fields.insert(
    YamlValue::String("prompt_capture".to_string()),
    YamlValue::String(prompt_capture.to_string_lossy().into_owned()),
  );
  let registry = registry();
  let home = temp.path().join("home");
  let (cfg, tasks) = config_with_features_at_checkout(
    &home,
    Some(option.clone()),
    Arc::clone(&registry),
    &checkout,
  )?;
  let features = &tasks.features;
  let meta = session_meta("turn-hook-status-reread", "web", "fresh");
  save_session_metadata(features, &registry, &meta)?;
  // An earlier turn stored one Waiting on you item and ended; this turn starts after its master_done.
  features
    .store
    .persist_and_broadcast(
      &meta.id,
      json!({"id":"status-before","type":event_types::WEB_STATUS,"web_status_changed":["waiting"],
             "timestamp":"2026-01-01T00:00:00+00:00",
             event_types::WEB_STATUS:{"waiting":[{"text":"Pick a layout"}]}}),
    )
    .await?;
  features
    .store
    .persist_and_broadcast(&meta.id, json!({"id":"done-before","type":event_types::MASTER_DONE}))
    .await?;
  let unread = Arc::new(Mutex::new(Vec::new()));
  let callbacks = callbacks(&tasks, unread);
  let queue = Arc::clone(&tasks.queue);
  features
    .store
    .persist_and_broadcast(
      &meta.id,
      json!({"id":"hook-block","type":event_types::USER,"content":"the question"}),
    )
    .await?;
  let mut run = charliebot_tasks::test_support::recovery_support::synthetic_run(
    &meta.id,
    "run-hook-reread",
    RunKind::ManagerTurn,
  );
  run.input_event_ids.push("hook-block".to_string());
  run.started_at = Some(UtcDateTime::now());
  let guard = features.store.control_lock().await;
  features.store.register_run_locked(&guard, &meta.id, run, None).await?;
  drop(guard);

  run_turn(queue.clone(), cfg, meta.clone(), callbacks, "hook-block".to_string(), option).await?;
  queue.shutdown().await?;

  let prompts = std::fs::read_to_string(prompt_capture)?
    .lines()
    .map(serde_json::from_str::<String>)
    .collect::<Result<Vec<_>, _>>()?;
  assert_eq!(prompts.len(), 2, "the first miss must launch one continuation process");

  let events = features.store.load_chat_events_sync(&meta.id)?;
  let events: Vec<Value> = events.iter().map(|event| event.to_value()).collect();
  let hook_records: Vec<&Value> =
    events.iter().filter(|event| event["type"] == event_types::TURN_HOOKS).collect();
  assert_eq!(
    hook_records.len(),
    2,
    "the initial run and its continuation each reach the checkpoint"
  );
  assert_eq!(entry_result(hook_records[0], "status-reread")["result"], "block");
  let second = entry_result(hook_records[1], "status-reread");
  assert_eq!(second["result"], "pass");
  let notice =
    second["system_message"].as_str().context("the second miss notices the items left")?;
  assert!(notice.contains("Pick a layout"), "{notice}");
  assert!(
    events
      .iter()
      .any(|event| event["type"] == event_types::WEB_REPLY_NOTICE && event["content"] == notice),
    "the notice reaches the session"
  );
  assert_eq!(
    events.iter().filter(|event| event["type"] == event_types::WEB_STATUS).count(),
    1,
    "the check writes no status: only the stored set is in the session"
  );
  Ok(())
}

/// One turn through the real launch path of a session that stored a Waiting on you item long ago: `confirmed` adds a
/// `web status confirm` to the earlier turn, at the time the store stamps, which is now. An agent message wakes the
/// turn, and the turn runs no status command. Returns the session's events and the count of processes launched.
async fn turn_after_an_old_status(
  session_id: &str,
  confirmed: bool,
) -> anyhow::Result<(Vec<Value>, usize)> {
  let temp = tempfile::tempdir()?;
  let checkout = web_checks_checkout(temp.path())?;
  let prompt_capture = temp.path().join("backend-prompts.jsonl");
  let script = scripted_process(
    &[
      json!({"type":"system","subtype":"init","session_id":"synthetic-native-session"}),
      json!({"type":"assistant","message":{"content":[{"type":"text","text":"synthetic answer"}]}}),
      json!({"type":"result","subtype":"success","result":"","usage":{"input_tokens":1,"output_tokens":1}}),
    ],
    0,
    "",
  )?;
  let mut option = backend_option(script);
  option.type_fields.insert(
    YamlValue::String("prompt_capture".to_string()),
    YamlValue::String(prompt_capture.to_string_lossy().into_owned()),
  );
  let registry = registry();
  let home = temp.path().join("home");
  let (cfg, tasks) = config_with_features_at_checkout(
    &home,
    Some(option.clone()),
    Arc::clone(&registry),
    &checkout,
  )?;
  let features = &tasks.features;
  let meta = session_meta(session_id, "web", "fresh");
  save_session_metadata(features, &registry, &meta)?;
  let store = &features.store;
  store
    .persist_and_broadcast(
      &meta.id,
      json!({"id":"status-before","type":event_types::WEB_STATUS,"web_status_changed":["waiting"],
             "timestamp":"2026-01-01T00:00:00+00:00",
             event_types::WEB_STATUS:{"waiting":[{"text":"Pick a layout"}]}}),
    )
    .await?;
  if confirmed {
    store
      .persist_and_broadcast(
        &meta.id,
        json!({"id":"confirm-before","type":event_types::WEB_STATUS_CONFIRMED}),
      )
      .await?;
  }
  store
    .persist_and_broadcast(&meta.id, json!({"id":"done-before","type":event_types::MASTER_DONE}))
    .await?;
  let callbacks = callbacks(&tasks, Arc::new(Mutex::new(Vec::new())));
  let queue = Arc::clone(&tasks.queue);
  store
    .persist_and_broadcast(
      &meta.id,
      json!({"id":"wake","type":event_types::AGENT_MESSAGE,"content":"a note"}),
    )
    .await?;
  let mut run = charliebot_tasks::test_support::recovery_support::synthetic_run(
    &meta.id,
    "run-old-status",
    RunKind::ManagerTurn,
  );
  run.input_event_ids.push("wake".to_string());
  run.started_at = Some(UtcDateTime::now());
  let guard = store.control_lock().await;
  store.register_run_locked(&guard, &meta.id, run, None).await?;
  drop(guard);

  run_turn(queue.clone(), cfg, meta.clone(), callbacks, "wake".to_string(), option).await?;
  queue.shutdown().await?;

  let launches = std::fs::read_to_string(prompt_capture)?.lines().count();
  let events =
    store.load_chat_events_sync(&meta.id)?.iter().map(|event| event.to_value()).collect();
  Ok((events, launches))
}

/// A status confirmed within the day owes no status command: a turn that an agent message wakes, and that runs none,
/// passes both status checks in one process, and no check sends the session a reminder. The same turn without the
/// confirm reads a status over a day old, so both checks block and their reminders start a continuation.
#[tokio::test]
#[ignore = "integration"]
async fn a_status_confirmed_within_the_day_ends_the_turn_without_a_status_reminder()
-> anyhow::Result<()> {
  let (events, launches) = turn_after_an_old_status("turn-hook-status-fresh", true).await?;
  assert_eq!(launches, 1, "a fresh status launches no continuation");
  let records: Vec<&Value> =
    events.iter().filter(|event| event["type"] == event_types::TURN_HOOKS).collect();
  assert_eq!(records.len(), 1);
  for name in ["web-status", "status-reread"] {
    let mut result = entry_result(records[0], name).clone();
    assert!(result["duration_ms"].is_u64(), "each result carries its duration: {result}");
    result.as_object_mut().expect("a result is an object").remove("duration_ms");
    assert_eq!(result, json!({"name": name, "result": "pass"}));
  }
  let messages = events.iter().filter(|event| event["type"] == event_types::AGENT_MESSAGE).count();
  assert_eq!(messages, 1, "the waking message is the session's only agent message: {events:?}");
  assert!(events.iter().all(|event| event["type"] != event_types::WEB_REPLY_NOTICE));

  let (events, launches) = turn_after_an_old_status("turn-hook-status-stale", false).await?;
  assert_eq!(
    launches, 2,
    "a status over a day old blocks, and the block launches one continuation"
  );
  let records: Vec<&Value> =
    events.iter().filter(|event| event["type"] == event_types::TURN_HOOKS).collect();
  for name in ["web-status", "status-reread"] {
    assert_eq!(entry_result(records[0], name)["result"], "block", "{name}");
  }
  let reminders = events
    .iter()
    .filter(|event| {
      event["type"] == event_types::AGENT_MESSAGE && event[event_types::TURN_HOOKS_ID].is_string()
    })
    .count();
  assert_eq!(reminders, 2, "each blocking status check sends its reminder");
  Ok(())
}

/// One manager turn through the real launch path on the web-reply and pending-wake checks, whose user message
/// carries `request_id` when one is given and whose session stores `status_checks` as given. Returns the prompts the
/// backend launches saw, the `turn_hooks` records and the session's events.
async fn web_check_turn(
  session_id: &str,
  request_id: Option<&str>,
  status_checks: bool,
) -> anyhow::Result<(Vec<String>, Vec<Value>, Vec<Value>)> {
  let temp = tempfile::tempdir()?;
  let checkout = checks_checkout(temp.path(), &["web-reply", "pending-wake"])?;
  let prompt_capture = temp.path().join("backend-prompts.jsonl");
  let script = scripted_process(
    &[
      json!({"type":"system","subtype":"init","session_id":"synthetic-native-session"}),
      json!({"type":"assistant","message":{"content":[{"type":"text","text":"synthetic answer"}]}}),
      json!({"type":"result","subtype":"success","result":"","usage":{"input_tokens":1,"output_tokens":1}}),
    ],
    0,
    "",
  )?;
  let mut option = backend_option(script);
  option.type_fields.insert(
    YamlValue::String("prompt_capture".to_string()),
    YamlValue::String(prompt_capture.to_string_lossy().into_owned()),
  );
  let registry = registry_with_wake_readers();
  let home = temp.path().join("home");
  let (cfg, tasks) = config_with_features_at_checkout(
    &home,
    Some(option.clone()),
    Arc::clone(&registry),
    &checkout,
  )?;
  let features = &tasks.features;
  let mut meta = session_meta(session_id, "web", "fresh");
  meta.extra.insert(event_types::STATUS_CHECKS.to_string(), json!(status_checks));
  save_session_metadata(features, &registry, &meta)?;
  let mut input = json!({"id":"hook-input","type":event_types::USER,"content":"the question"});
  if let Some(request_id) = request_id {
    input[event_types::REQUEST_ID] = json!(request_id);
  }
  features.store.persist_and_broadcast(&meta.id, input).await?;
  let mut run = charliebot_tasks::test_support::recovery_support::synthetic_run(
    &meta.id,
    "run-hook-input",
    RunKind::ManagerTurn,
  );
  run.input_event_ids.push("hook-input".to_string());
  run.started_at = Some(UtcDateTime::now());
  let guard = features.store.control_lock().await;
  features.store.register_run_locked(&guard, &meta.id, run, None).await?;
  drop(guard);
  let queue = Arc::clone(&tasks.queue);
  run_turn(
    queue.clone(),
    cfg,
    meta.clone(),
    callbacks(&tasks, Arc::new(Mutex::new(Vec::new()))),
    "hook-input".to_string(),
    option,
  )
  .await?;
  queue.shutdown().await?;
  let prompts = std::fs::read_to_string(prompt_capture)?
    .lines()
    .map(serde_json::from_str::<String>)
    .collect::<Result<Vec<_>, _>>()?;
  let events: Vec<Value> =
    features.store.load_chat_events_sync(&meta.id)?.iter().map(|event| event.to_value()).collect();
  let records: Vec<Value> =
    events.iter().filter(|event| event["type"] == event_types::TURN_HOOKS).cloned().collect();
  Ok((prompts, records, events))
}

/// The turn the switch's probe wakes ends with its one answer: the probe's request id marks the turn, and the
/// web-reply and pending-wake checks stand down for it, so no follow-up prompt continues the run. The session keeps
/// the probe's own shape, with its status checks off as `scripts/switch-server.sh` creates it.
#[tokio::test]
#[ignore = "integration"]
async fn a_switch_probe_turn_ends_without_the_web_follow_ups() -> anyhow::Result<()> {
  let (prompts, records, events) =
    web_check_turn("turn-hook-probe", Some("switch-server-probe:turn-hook-probe"), false).await?;
  assert_eq!(prompts.len(), 1, "the probe turn launches no continuation: {prompts:?}");
  assert_eq!(records.len(), 1, "the turn reaches its checkpoint once");
  for name in ["web-reply", "pending-wake"] {
    assert_eq!(entry_result(&records[0], name)["result"], "pass", "{name}");
  }
  let follow_ups = events
    .iter()
    .filter(|event| {
      event["type"] == event_types::AGENT_MESSAGE && event[event_types::TURN_HOOKS_ID].is_string()
    })
    .count();
  assert_eq!(follow_ups, 0, "no check follow-up reaches the session: {events:?}");
  assert!(events.iter().any(|event| event["type"] == event_types::MASTER_DONE));
  Ok(())
}

/// The same turn without the probe's request id is an ordinary web turn: both checks block, their reasons continue
/// the conversation once, and the continuation's checkpoint passes with the notices.
#[tokio::test]
#[ignore = "integration"]
async fn an_unmarked_web_turn_still_gets_the_web_follow_ups() -> anyhow::Result<()> {
  let (prompts, records, _events) =
    web_check_turn("turn-hook-web", Some("browser-send-1"), true).await?;
  assert_eq!(prompts.len(), 2, "the blocked turn launches one continuation: {prompts:?}");
  assert_eq!(records.len(), 2, "the initial run and its continuation each reach the checkpoint");
  for name in ["web-reply", "pending-wake"] {
    assert_eq!(entry_result(&records[0], name)["result"], "block", "{name}");
    assert_eq!(entry_result(&records[1], name)["result"], "pass", "{name}");
  }
  assert!(
    prompts[1].contains("web-reply: ") && prompts[1].contains("pending-wake: "),
    "{prompts:?}"
  );
  Ok(())
}

/// The id of the pool that the pool tests name, and of its one member.
const PRIORITY_POOL_ID: &str = "human-communication";
const POOL_MEMBER_ID: &str = "pool-member";

/// The member option of the pool tests. Each launch appends its prompt to `capture`, then answers with a synthetic
/// reply. With `fail_continuation`, the second launch exits with an error instead.
fn pool_member(capture: &Path, fail_continuation: bool) -> anyhow::Result<BackendOption> {
  let answer = scripted_process(
    &[
      json!({"type":"system","subtype":"init","session_id":"synthetic-native-session"}),
      json!({"type":"assistant","message":{"content":[{"type":"text","text":"synthetic answer"}]}}),
      json!({"type":"result","subtype":"success","result":"","usage":{"input_tokens":1,"output_tokens":1}}),
    ],
    0,
    "",
  )?;
  let script = if fail_continuation {
    format!(
      "if [ \"$(wc -l < '{}')\" -ge 2 ]; then printf 'synthetic continuation failure\\n' >&2; exit 1; fi\n{answer}",
      capture.display()
    )
  } else {
    answer
  };
  let mut option = backend_option_for(POOL_MEMBER_ID, "codex", script, None);
  option.type_fields.insert(
    YamlValue::String("prompt_capture".to_string()),
    YamlValue::String(capture.to_string_lossy().into_owned()),
  );
  Ok(option)
}

/// A checkout whose turn-end list is the served web checks, and whose prompts are the repository's. The list names the
/// checks that `registry()` answers in process, so the checks run are this tree's whatever the host's PATH holds.
fn web_checks_checkout(temp: &Path) -> anyhow::Result<PathBuf> {
  checks_checkout(temp, &["web-reply", "web-status", "status-reread"])
}

/// A checkout whose turn-end list is `names`, the checks the registries of this file answer in process.
fn checks_checkout(temp: &Path, names: &[&str]) -> anyhow::Result<PathBuf> {
  let checkout = temp.join("checkout");
  std::fs::create_dir_all(checkout.join("hooks"))?;
  std::fs::create_dir_all(checkout.join("prompts"))?;
  std::fs::write(checkout.join("prompts/web_reply.md"), "Synthetic web reply rules")?;
  std::fs::write(checkout.join("hooks/turn_end.json"), json!(names).to_string())?;
  Ok(checkout)
}

/// The config of the pool tests: one option, the member, and a pool that names it.
fn priority_pool_config(home: &Path, member: BackendOption) -> CharlieBotConfig {
  let mut cfg = config(home, Some(member));
  cfg.backends.pools = vec![PoolConfig {
    id: PRIORITY_POOL_ID.to_string(),
    label: "Human communication".to_string(),
    members: vec![PoolMember { backend: POOL_MEMBER_ID.to_string() }],
    visible: true,
  }];
  cfg
}

/// A web session on the pool, with its member recorded and one user message, `hook-block`, in a
/// registered run.
async fn pool_block_session(
  features: &Arc<FeatureContext>,
  registry: &RuntimeHooks,
) -> anyhow::Result<SessionMetadata> {
  let mut meta = session_meta("turn-hook-pool", "web", "fresh");
  meta.backend = PRIORITY_POOL_ID.to_string();
  meta.extra.insert("pool_member".to_string(), json!(POOL_MEMBER_ID));
  save_session_metadata(features, registry, &meta)?;
  features
    .store
    .persist_and_broadcast(
      &meta.id,
      json!({"id":"hook-block","type":event_types::USER,"content":"the question"}),
    )
    .await?;
  let mut run = charliebot_tasks::test_support::recovery_support::synthetic_run(
    &meta.id,
    "run-hook-block",
    RunKind::ManagerTurn,
  );
  run.input_event_ids.push("hook-block".to_string());
  run.started_at = Some(UtcDateTime::now());
  let guard = features.store.control_lock().await;
  features.store.register_run_locked(&guard, &meta.id, run, None).await?;
  Ok(meta)
}

/// The `turn_hooks` records of a session, in order.
fn hook_records(features: &FeatureContext, session_id: &str) -> anyhow::Result<Vec<Value>> {
  Ok(
    features
      .store
      .load_chat_events_sync(session_id)?
      .iter()
      .map(|event| event.to_value())
      .filter(|event| event["type"] == event_types::TURN_HOOKS)
      .collect(),
  )
}

/// The result of the entry `name` in a `turn_hooks` record.
fn entry_result<'a>(record: &'a Value, name: &str) -> &'a Value {
  record["results"]
    .as_array()
    .into_iter()
    .flatten()
    .find(|result| result["name"] == name)
    .expect("the entry has a result")
}

/// A process-spawn callback that stores the session's status when the run's second process spawns, as the
/// continuation's `charliebot web status confirm` does.
fn confirm_status_on_continuation(
  features: &Arc<FeatureContext>,
  session_id: &str,
) -> TaskSpawnCallback {
  let spawned = Arc::new(AtomicUsize::new(0));
  let features = Arc::clone(features);
  let session_id = session_id.to_string();
  Arc::new(move |_pid: u32, _start: Option<String>| -> BoxFuture<'static, anyhow::Result<()>> {
    let launch = spawned.fetch_add(1, Ordering::SeqCst) + 1;
    let features = Arc::clone(&features);
    let session_id = session_id.clone();
    Box::pin(async move {
      if launch == 2 {
        features
          .store
          .persist_and_broadcast(
            &session_id,
            json!({"type": event_types::WEB_STATUS_CONFIRMED, "content": "Status confirmed"}),
          )
          .await?;
      }
      Ok(())
    })
  })
}

/// A turn-end block on a pool session whose run is re-attached: its item names no option. The
/// continuation reads the session's recorded member, launches on it, and stores the status, so the
/// status check passes.
#[tokio::test]
#[ignore = "integration"]
async fn turn_end_block_on_a_priority_pool_continues_on_its_member() -> anyhow::Result<()> {
  let temp = tempfile::tempdir()?;
  let checkout = web_checks_checkout(temp.path())?;
  let prompt_capture = temp.path().join("backend-prompts.jsonl");
  let member = pool_member(&prompt_capture, false)?;
  let registry = registry();
  let (cfg, tasks) = config_with_features_from_config_and_agent_path(
    Arc::new(priority_pool_config(&temp.path().join("home"), member)),
    Arc::clone(&registry),
    "/usr/bin".to_string(),
    &checkout,
  )?;
  let features = &tasks.features;
  let meta = pool_block_session(features, &registry).await?;
  let queue = Arc::clone(&tasks.queue);
  let on_spawn = confirm_status_on_continuation(features, &meta.id);
  let callbacks = callbacks(&tasks, Arc::new(Mutex::new(Vec::new())));

  run_turn_with_spawn(
    queue.clone(),
    cfg,
    meta.clone(),
    callbacks,
    "hook-block".to_string(),
    None,
    on_spawn,
  )
  .await?;
  queue.shutdown().await?;

  let events: Vec<Value> =
    features.store.load_chat_events_sync(&meta.id)?.iter().map(|event| event.to_value()).collect();
  assert!(
    events.iter().all(|event| event["type"] != event_types::ASSISTANT_ERROR),
    "the continuation must not refuse"
  );
  let records = hook_records(features, &meta.id)?;
  assert_eq!(records.len(), 2, "the initial run and its continuation each reach the checkpoint");
  assert_eq!(entry_result(&records[0], "web-status")["result"], "block");
  assert_eq!(entry_result(&records[1], "web-status")["result"], "pass");
  let launches = std::fs::read_to_string(prompt_capture)?.lines().count();
  assert_eq!(launches, 2, "the block launches one continuation process");
  let done = events
    .iter()
    .rev()
    .find(|event| event["type"] == event_types::MASTER_DONE)
    .context("the turn records its master_done")?;
  assert_eq!(done[NATIVE_BACKEND], POOL_MEMBER_ID, "the continuation launched on the pool member");
  Ok(())
}

/// A turn-end block whose continuation exits with an error: each blocking entry counts that run as its second miss and
/// shows its notice, so the block does not end in a silent pass.
#[tokio::test]
#[ignore = "integration"]
async fn a_failed_continuation_gives_its_blocking_entries_the_second_miss_notice()
-> anyhow::Result<()> {
  let temp = tempfile::tempdir()?;
  let checkout = web_checks_checkout(temp.path())?;
  let prompt_capture = temp.path().join("backend-prompts.jsonl");
  let member = pool_member(&prompt_capture, true)?;
  let registry = registry();
  let (cfg, tasks) = config_with_features_from_config_and_agent_path(
    Arc::new(priority_pool_config(&temp.path().join("home"), member)),
    Arc::clone(&registry),
    "/usr/bin".to_string(),
    &checkout,
  )?;
  let features = &tasks.features;
  let meta = pool_block_session(features, &registry).await?;
  let queue = Arc::clone(&tasks.queue);
  let callbacks = callbacks(&tasks, Arc::new(Mutex::new(Vec::new())));

  run_turn_with_spawn(
    queue.clone(),
    cfg,
    meta.clone(),
    callbacks,
    "hook-block".to_string(),
    None,
    noop_task_spawn(),
  )
  .await?;
  queue.shutdown().await?;

  let launches = std::fs::read_to_string(prompt_capture)?.lines().count();
  assert_eq!(launches, 2, "the block launches one continuation process, which fails");
  let records = hook_records(features, &meta.id)?;
  assert_eq!(records.len(), 2, "the failed continuation reaches the checkpoint");
  for name in ["web-reply", "web-status"] {
    assert_eq!(entry_result(&records[0], name)["result"], "block", "{name}");
    let second = entry_result(&records[1], name);
    assert!(
      second.get("system_message").and_then(Value::as_str).is_some_and(|text| !text.is_empty()),
      "{name} must show its second-miss notice: {second}"
    );
  }
  Ok(())
}

#[tokio::test(start_paused = true)]
#[ignore = "integration"]
async fn manager_waits_out_a_devin_rate_limit_in_the_resumed_native_session() -> anyhow::Result<()>
{
  let temp = tempfile::tempdir()?;
  let fake_bin = temp.path().join("fake-bin");
  stage_fake_devin(&fake_bin)?;
  stage_devin_response(&fake_bin, 1, "", 0, true)?;
  std::fs::write(fake_bin.join("responses/1/error.4.json"), DEVIN_INCIDENT)?;
  let native_session_id = "devin-native-original";

  let (outcome, _features, events) = run_fake_devin_manager_turn(
    &temp.path().join("manager-home"),
    &fake_bin,
    "manager-devin-retry",
    Some(native_session_id),
  )
  .await?;

  assert!(outcome.is_some(), "the manager turn returns its native session id");
  let values = events.iter().map(|event| event.to_value()).collect::<Vec<_>>();
  assert!(values.iter().any(|event| event.get(event_types::COOLS_UNTIL).is_some()));
  assert!(values.iter().any(|event| event["type"] == event_types::MASTER_DONE));
  assert!(!values.iter().any(|event| event["type"] == event_types::ASSISTANT_ERROR));
  let requests = std::fs::read_to_string(fake_bin.join("call-1-requests.txt"))?;
  assert_eq!(requests.matches(r#""method":"session/prompt""#).count(), 2, "{requests}");
  assert!(!fake_bin.join("call-2-requests.txt").exists(), "one process serves the turn");
  Ok(())
}

/// A manager turn on a single backend whose attempt fails temporarily reruns the same input once, and the turn completes
/// without an error event.
#[tokio::test(start_paused = true)]
#[ignore = "integration"]
async fn manager_reruns_a_devin_temporary_failure_on_its_backend() -> anyhow::Result<()> {
  let temp = tempfile::tempdir()?;
  let fake_bin = temp.path().join("fake-bin");
  stage_fake_devin(&fake_bin)?;
  stage_devin_response(&fake_bin, 1, DEVIN_TEMPORARY, 1, false)?;
  stage_devin_response(&fake_bin, 2, "", 0, true)?;

  let (_outcome, _features, events) = run_fake_devin_manager_turn(
    &temp.path().join("manager-home"),
    &fake_bin,
    "manager-devin-temporary",
    None,
  )
  .await?;

  let values = events.iter().map(|event| event.to_value()).collect::<Vec<_>>();
  let notices = values
    .iter()
    .filter(|event| {
      event["type"] == event_types::SYSTEM && event["subtype"] == event_types::COMMAND_PROGRESS
    })
    .count();
  assert_eq!(notices, 1, "one notice marks the one temporary retry");
  assert!(values.iter().any(|event| event["type"] == event_types::MASTER_DONE));
  assert!(!values.iter().any(|event| event["type"] == event_types::ASSISTANT_ERROR));
  assert_eq!(std::fs::read_to_string(fake_bin.join("call-count"))?.trim(), "2");
  Ok(())
}

/// After the initial attempt and its three temporary retries all fail, the manager turn shows the original error.
#[tokio::test(start_paused = true)]
#[ignore = "integration"]
async fn manager_surfaces_a_devin_temporary_failure_after_its_retries() -> anyhow::Result<()> {
  let temp = tempfile::tempdir()?;
  let fake_bin = temp.path().join("fake-bin");
  stage_fake_devin(&fake_bin)?;
  for call in 1..=4 {
    stage_devin_response(&fake_bin, call, DEVIN_TEMPORARY, 1, false)?;
  }

  let (_outcome, _features, events) = run_fake_devin_manager_turn(
    &temp.path().join("manager-home"),
    &fake_bin,
    "manager-devin-temporary-exhausted",
    None,
  )
  .await?;

  let values = events.iter().map(|event| event.to_value()).collect::<Vec<_>>();
  let error = values
    .iter()
    .find(|event| event["type"] == event_types::ASSISTANT_ERROR)
    .context("the exhausted manager turn reports its error")?;
  assert!(error["content"].as_str().unwrap().contains("currently unavailable"));
  assert_eq!(std::fs::read_to_string(fake_bin.join("call-count"))?.trim(), "4");
  Ok(())
}

/// A Claude Code synthetic API-error assistant event + `result` (`is_error: true`) on a single-backend manager turn
/// retries, drops the failed attempt's synthetic error message from chat history, captures the winning attempt's native
/// session id, and succeeds without surfacing an error.
#[tokio::test(start_paused = true)]
#[ignore = "integration"]
async fn manager_reruns_synthetic_api_error_and_records_winning_native_session()
-> anyhow::Result<()> {
  let temp = tempfile::tempdir()?;
  let home = temp.path().join("manager-synthetic-retry-home");
  let count_file = temp.path().join("call-count");
  let message = "API Error: litellm.ServiceUnavailableError: Vertex_ai_betaException - UNAVAILABLE - The service is currently unavailable.";
  let attempt1 = scripted_process(
    &[
      json!({"type": "system", "subtype": "init", "session_id": "failed-native-id"}),
      json!({
        "type": "assistant",
        "message": {"model": "<synthetic>", "content": [{"type": "text", "text": message}]},
        "is_api_error_message": true,
      }),
      json!({"type": "result", "is_error": true, "api_error_status": null, "result": message}),
    ],
    1,
    "",
  )?;
  let attempt2 = scripted_process(
    &[
      json!({"type": "system", "subtype": "init", "session_id": "winning-native-id"}),
      json!({"type": "assistant", "message": {"model": "fake-model", "content": [{"type": "text", "text": "all good"}]}}),
      json!({"type": "result", "subtype": "success", "result": "all good", "usage": {"input_tokens": 1, "output_tokens": 1}}),
    ],
    0,
    "",
  )?;
  let script = format!(
    "count=0\nif [ -f '{cf}' ]; then count=$(cat '{cf}'); fi\ncount=$((count + 1))\nprintf '%s' \"$count\" > '{cf}'\n\
     if [ \"$count\" -eq 1 ]; then\n{attempt1}\nelse\n{attempt2}\nfi\n",
    cf = count_file.display(),
  );
  let option = backend_option(script);
  let cfg = config(&home, Some(option.clone()));
  let registry = registry();
  let (cfg, tasks) = config_with_features_from_config(Arc::new(cfg), Arc::clone(&registry))?;
  let features = &tasks.features;
  let meta = features
    .store
    .create_task(
      CreateTask {
        request_id: "manager-synthetic-retry".to_string(),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: None,
        name: Some("Synthetic retry".to_string()),
        backend: Some("fake".to_string()),
        group: None,
        session_id: Some("manager-synthetic-retry-session".to_string()),
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await?;
  let queue = Arc::clone(&tasks.queue);
  let callbacks = callbacks(&tasks, Arc::new(Mutex::new(Vec::new())));
  let outcome =
    run_turn(queue.clone(), cfg, meta.clone(), callbacks, "retry me".to_string(), option).await?;
  queue.shutdown().await?;

  assert_eq!(outcome.as_deref(), Some("winning-native-id"));
  assert_eq!(std::fs::read_to_string(&count_file)?.trim(), "2");
  let values = features
    .store
    .load_chat_events_sync(&meta.id)?
    .into_iter()
    .map(|event| event.to_value())
    .collect::<Vec<_>>();
  assert!(!values.iter().any(|event| event["type"] == event_types::ASSISTANT_ERROR));
  assert!(
    !values
      .iter()
      .any(|event| event.get("is_api_error_message").and_then(Value::as_bool) == Some(true)),
    "the retried attempt's synthetic API error must not persist to chat history: {values:?}"
  );
  assert!(values.iter().any(|event| event["type"] == event_types::MASTER_DONE));
  Ok(())
}

/// A manager turn that already produced assistant text before a temporary failure is NOT retried, and a 400 BadRequest
/// mentioning Bad Gateway fails on its first attempt.
#[tokio::test(start_paused = true)]
#[ignore = "integration"]
async fn manager_does_not_retry_after_output_or_on_400_bad_request() -> anyhow::Result<()> {
  let temp = tempfile::tempdir()?;
  for (name, events) in [
    (
      "after-output",
      vec![
        json!({"type": "system", "subtype": "init", "session_id": "s1"}),
        json!({"type": "assistant", "message": {"model": "fake-model", "content": [{"type": "text", "text": "partial reply"}]}}),
        json!({"type": "result", "is_error": true, "api_error_status": null, "result": "API Error: litellm.ServiceUnavailableError: unavailable"}),
      ],
    ),
    (
      "bad-request-400",
      vec![
        json!({"type": "system", "subtype": "init", "session_id": "s2"}),
        json!({"type": "result", "is_error": true, "api_error_status": 400, "result": "API Error: 400 litellm.BadRequestError: upstream reported Bad Gateway"}),
      ],
    ),
  ] {
    let home = temp.path().join(format!("manager-{name}-home"));
    let count_file = temp.path().join(format!("call-count-{name}"));
    let body = scripted_process(&events, 1, "")?;
    let script = format!(
      "count=0\nif [ -f '{cf}' ]; then count=$(cat '{cf}'); fi\ncount=$((count + 1))\nprintf '%s' \"$count\" > '{cf}'\n{body}\n",
      cf = count_file.display(),
    );
    let option = backend_option(script);
    let cfg = config(&home, Some(option.clone()));
    let registry = registry();
    let (cfg, tasks) = config_with_features_from_config(Arc::new(cfg), Arc::clone(&registry))?;
    let features = &tasks.features;
    let meta = features
      .store
      .create_task(
        CreateTask {
          request_id: format!("manager-{name}"),
          task_parent_id: None,
          profile: TaskProfile::Manager,
          task: None,
          name: Some(name.to_string()),
          backend: Some("fake".to_string()),
          group: None,
          session_id: Some(format!("manager-{name}-session")),
        },
        TaskCaller::Operator,
        Map::new(),
      )
      .await?;
    let queue = Arc::clone(&tasks.queue);
    let callbacks = callbacks(&tasks, Arc::new(Mutex::new(Vec::new())));
    let _outcome =
      run_turn(queue.clone(), cfg, meta.clone(), callbacks, "fail fast".to_string(), option)
        .await?;
    queue.shutdown().await?;

    assert_eq!(std::fs::read_to_string(&count_file)?.trim(), "1", "{name} must run only once");
    let values = features
      .store
      .load_chat_events_sync(&meta.id)?
      .into_iter()
      .map(|event| event.to_value())
      .collect::<Vec<_>>();
    assert!(
      values.iter().any(|event| event["type"] == event_types::ASSISTANT_ERROR),
      "{name} must surface error"
    );
  }
  Ok(())
}

#[tokio::test(start_paused = true)]
#[ignore = "integration"]
async fn manager_stops_after_three_automatic_retries_and_posts_no_error_of_its_own()
-> anyhow::Result<()> {
  let temp = tempfile::tempdir()?;
  let fake_bin = temp.path().join("fake-bin");
  stage_fake_devin(&fake_bin)?;
  // A limit that no run waits out on its own session, so the turn reruns it.
  let refusal = DEVIN_INCIDENT.replace("free model", "message");
  for call in 1..=4 {
    stage_devin_response(&fake_bin, call, &refusal, 1, false)?;
  }

  let (_outcome, _features, events) = run_fake_devin_manager_turn(
    &temp.path().join("manager-home"),
    &fake_bin,
    "manager-devin-exhausted",
    None,
  )
  .await?;

  let values = events.iter().map(|event| event.to_value()).collect::<Vec<_>>();
  let notices = values
    .iter()
    .filter(|event| {
      event["type"] == event_types::SYSTEM && event["subtype"] == event_types::COMMAND_PROGRESS
    })
    .collect::<Vec<_>>();
  assert_eq!(notices.len(), 3);
  assert!(
    notices[2]["content"]
      .as_str()
      .unwrap()
      .contains("devin rate limited, retrying automatically in 22 s (retry 3/3)")
  );
  // The model is out after the retries, so the turn leaves its error to the finish recorder, which runs the input again.
  assert!(!values.iter().any(|event| event["type"] == event_types::ASSISTANT_ERROR), "{values:?}");
  assert_eq!(std::fs::read_to_string(fake_bin.join("call-count"))?.trim(), "4");
  Ok(())
}

#[tokio::test(start_paused = true)]
#[ignore = "integration"]
async fn manager_does_not_wait_for_a_reset_over_five_minutes() -> anyhow::Result<()> {
  let temp = tempfile::tempdir()?;
  let fake_bin = temp.path().join("fake-bin");
  stage_fake_devin(&fake_bin)?;
  let long_reset = DEVIN_INCIDENT.replace("22 seconds", "600 seconds");
  stage_devin_response(&fake_bin, 1, &long_reset, 1, false)?;

  let (_outcome, _features, _events) = run_fake_devin_manager_turn(
    &temp.path().join("manager-home"),
    &fake_bin,
    "manager-devin-long-reset",
    None,
  )
  .await?;

  assert_eq!(std::fs::read_to_string(fake_bin.join("call-count"))?.trim(), "1");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn dispatcher_launches_manager_turns_with_registered_identity_and_serializes_pending_inputs()
-> anyhow::Result<()> {
  const ACCESS_KEY: &str = "synthetic-manager-access-key";
  let temp = tempfile::tempdir()?;
  let guard = ProcessGroupGuard::new();
  let home = temp.path().join("manager-adapter-home");
  std::fs::create_dir_all(&home)?;
  std::fs::write(
    home.join(CREDENTIALS_FILENAME),
    format!("charliebot:\n  access_key: {ACCESS_KEY}\n"),
  )?;

  let first_started = home.join("first-started");
  let second_started = home.join("second-started");
  let release_first = home.join("release-first");
  let mut script =
    "printf '%s\\n' \"$CHARLIEBOT_RUN_TOKEN\" >> \"$CHARLIEBOT_HOME/run-tokens\"\n".to_string();
  script.push_str(&format!(
    "if [ ! -e '{}' ]; then touch '{}'; while [ ! -e '{}' ] && [ -d '{}' ]; do /bin/sleep 0.01; done; else touch '{}'; fi\n",
    first_started.display(),
    first_started.display(),
    release_first.display(),
    temp.path().display(),
    second_started.display(),
  ));
  script.push_str(&scripted_process(
    &[
      json!({"type":"system","subtype":"init","session_id":"synthetic-native-session"}),
      json!({"type":"assistant","message":{"content":[{"type":"text","text":"synthetic answer"}]}}),
      json!({"type":"result","subtype":"success","result":"","usage":{"input_tokens":1,"output_tokens":1}}),
    ],
    0,
    "",
  )?);
  let option = backend_option(script);
  let mut cfg = config(&home, Some(option));
  cfg.server.min_free_disk_gib = i64::MAX;
  let registry = registry();
  let (cfg, tasks) = config_with_features_from_config(Arc::new(cfg), Arc::clone(&registry))?;
  let features = &tasks.features;

  let meta = features
    .store
    .create_task(
      CreateTask {
        request_id: "synthetic-manager-adapter".to_string(),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: None,
        name: Some("Synthetic manager".to_string()),
        backend: Some("fake".to_string()),
        group: None,
        session_id: Some("synthetic-manager-adapter-session".to_string()),
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await?;
  let dispatcher = Arc::clone(&tasks.dispatch);
  let first_input = dispatcher
    .admit_input(
      &meta.id,
      event_types::USER,
      "first synthetic input",
      "user",
      json!({"input_id":"first-input"}),
    )
    .await?;
  let first_decision = dispatcher.dispatch_pending(&meta.id).await?;
  assert_eq!(first_decision["launch"], true);
  let first_run_id =
    first_decision["run_id"].as_str().context("first dispatch has no run id")?.to_string();
  assert_eq!(
    features
      .store
      .read_run_sync(&meta.id, &first_run_id)?
      .context("first run record was not registered")?
      .input_event_ids,
    [first_input["id"].as_str().context("first input has no id")?.to_string()]
  );

  tokio::time::timeout(TEST_DEADLINE, async {
    while !first_started.exists() {
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
  })
  .await
  .context("first manager child did not reach its gate")?;
  let launched = features
    .store
    .read_run_sync(&meta.id, &first_run_id)?
    .context("first run record disappeared after launch")?;
  guard.track(launched.pid.context("first manager child did not persist a pid")?);
  assert!(launched.pid_start.is_some());
  let token = std::fs::read_to_string(home.join("run-tokens"))?;
  let token = token.lines().next().context("manager child did not receive a run token")?;
  let mut headers = HeaderMap::new();
  headers.insert(header::AUTHORIZATION, HeaderValue::from_str(&format!("Bearer {token}"))?);
  assert!(matches!(caller::resolve_caller(&headers, features), Ok(CallerIdentity::Agent { .. })));

  let second_input = dispatcher
    .admit_input(
      &meta.id,
      event_types::USER,
      "second synthetic input",
      "user",
      json!({"input_id":"second-input"}),
    )
    .await?;
  let waiting_decision = dispatcher.dispatch_pending(&meta.id).await?;
  assert_eq!(waiting_decision["launch"], false);
  std::fs::write(&release_first, b"continue")?;

  tokio::time::timeout(TEST_DEADLINE, async {
    loop {
      let facts = features.store.load_all_facts(&meta.id)?;
      let finished = facts
        .iter()
        .filter(|event| event["type"] == event_types::RUN_FINISHED)
        .filter_map(|event| event["run_id"].as_str())
        .collect::<Vec<_>>();
      if finished.len() == 2 && second_started.exists() {
        break anyhow::Ok(());
      }
      tokio::time::sleep(Duration::from_millis(20)).await;
    }
  })
  .await
  .context("the manager adapter did not dispatch the input queued during the first turn")??;

  let records = features.store.list_run_records_sync(&meta.id)?;
  assert_eq!(records.len(), 2, "the two durable inputs must produce exactly two manager runs");
  let second_run =
    records.iter().find(|run| run.id != first_run_id).context("second run was not registered")?;
  assert_eq!(
    second_run.input_event_ids,
    [second_input["id"].as_str().context("second input has no id")?.to_string()]
  );
  let finished = features
    .store
    .load_all_facts(&meta.id)?
    .into_iter()
    .filter(|event| event["type"] == event_types::RUN_FINISHED)
    .collect::<Vec<_>>();
  assert_eq!(finished.len(), 2);
  assert!(finished.iter().all(|event| event["outcome"] == "success"));
  tasks.queue.shutdown().await?;
  drop(cfg);
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_silent_manager_run_fails_once_and_dispatches_its_queued_input() -> anyhow::Result<()> {
  let temp = tempfile::tempdir()?;
  let guard = ProcessGroupGuard::new();
  let home = temp.path().join("silence-manager-home");
  std::fs::create_dir_all(&home)?;
  std::fs::write(
    home.join(CREDENTIALS_FILENAME),
    "charliebot:\n  access_key: synthetic-silence-access-key\n",
  )?;
  let first_started = home.join("first-started");
  let second_started = home.join("second-started");
  let mut script = format!(
    "if [ ! -e '{}' ]; then touch '{}'; exec /bin/sleep 30; fi\ntouch '{}'\n",
    first_started.display(),
    first_started.display(),
    second_started.display(),
  );
  script.push_str(&scripted_process(
    &[
      json!({"type":"system","subtype":"init","session_id":"synthetic-silent-session"}),
      json!({"type":"assistant","message":{"content":[{"type":"text","text":"next input handled"}]}}),
      json!({"type":"result","subtype":"success","result":"","usage":{"input_tokens":1,"output_tokens":1}}),
    ],
    0,
    "",
  )?);
  let option = backend_option(script);
  let mut cfg = config(&home, Some(option));
  cfg.server.min_free_disk_gib = i64::MAX;
  let registry = registry();
  let (cfg, tasks) = config_with_features_from_config(Arc::new(cfg), Arc::clone(&registry))?;
  let features = &tasks.features;
  let meta = features
    .store
    .create_task(
      CreateTask {
        request_id: "synthetic-silent-manager".to_string(),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: None,
        name: Some("Synthetic silent manager".to_string()),
        backend: Some("fake".to_string()),
        group: None,
        session_id: Some("synthetic-silent-manager-session".to_string()),
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await?;
  let dispatcher = Arc::clone(&tasks.dispatch);
  let first_input = dispatcher
    .admit_input(
      &meta.id,
      event_types::USER,
      "silent first input",
      "user",
      json!({"input_id":"silent-first"}),
    )
    .await?;
  let decision = dispatcher.dispatch_pending(&meta.id).await?;
  assert_eq!(decision["launch"], true);
  let first_run_id =
    decision["run_id"].as_str().context("first silence run has no id")?.to_string();
  let raw_log = features.store.run_dir(&meta.id, &first_run_id).join(run_records::RAW_LOG_NAME);
  let _limit =
    charliebot_agents::transport::silence::test_silence_limit(&raw_log, Duration::from_secs(2))?;
  let launched = tokio::time::timeout(TEST_DEADLINE, async {
    while !first_started.exists() {
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
    features.store.read_run_sync(&meta.id, &first_run_id)
  })
  .await
  .context("the silent manager child did not start")??
  .context("the first run record disappeared")?;
  assert_eq!(
    launched.input_event_ids,
    [first_input["id"].as_str().context("first input has no id")?.to_string()]
  );
  let pid = launched.pid.context("the silent manager did not persist its pid")?;
  guard.track(pid);

  let second_input = dispatcher
    .admit_input(
      &meta.id,
      event_types::USER,
      "queued follow-up",
      "user",
      json!({"input_id":"silent-second"}),
    )
    .await?;
  assert_eq!(dispatcher.dispatch_pending(&meta.id).await?["launch"], false);

  tokio::time::timeout(TEST_DEADLINE, async {
    loop {
      let facts = features.store.load_all_facts(&meta.id)?;
      let finished =
        facts.iter().filter(|event| event["type"] == event_types::RUN_FINISHED).count();
      if finished == 2 && second_started.exists() {
        break anyhow::Ok(());
      }
      tokio::time::sleep(Duration::from_millis(20)).await;
    }
  })
  .await
  .context("silence finalization did not dispatch the queued manager input")??;

  let finishes = features
    .store
    .load_all_facts(&meta.id)?
    .into_iter()
    .filter(|event| event["type"] == event_types::RUN_FINISHED)
    .collect::<Vec<_>>();
  assert_eq!(finishes.len(), 2, "both manager turns finish exactly once: {finishes:?}");
  let first_finish = finishes
    .iter()
    .find(|event| event["run_id"] == first_run_id)
    .context("first run did not finish")?;
  assert_eq!(first_finish["outcome"], "failed");
  let second_finish = finishes
    .iter()
    .find(|event| event["run_id"] != first_run_id)
    .context("queued run did not finish")?;
  assert_eq!(second_finish["outcome"], "success");
  assert_eq!(
    features
      .store
      .read_run_sync(
        &meta.id,
        second_finish["run_id"].as_str().context("queued finish has no run id")?
      )?
      .context("queued run record disappeared")?
      .input_event_ids,
    [second_input["id"].as_str().context("queued input has no id")?.to_string()]
  );
  let events = features.store.load_chat_events_sync(&meta.id)?;
  assert!(events.iter().any(|event| {
    let event = event.to_value();
    event["type"] == event_types::ASSISTANT_ERROR
      && event["content"].as_str().is_some_and(|content| content.contains("silence limit"))
  }));
  tokio::time::timeout(Duration::from_secs(2), async {
    while unsafe { libc::kill(-(pid as libc::pid_t), 0) } == 0 {
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
    anyhow::ensure!(
      std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH),
      "probing the silenced process group"
    );
    anyhow::Ok(())
  })
  .await
  .context("the silenced manager process group remained alive")??;

  tasks.queue.shutdown().await?;
  drop(cfg);
  Ok(())
}

async fn cancel_gated_manager_runs_through_route(chat_cancel: bool) -> anyhow::Result<()> {
  let _serial = CANCEL_ROUTE_TEST_LOCK.lock().await;
  const ACCESS_KEY: &str = "synthetic-cancel-route-access-key";
  const SESSION_ID: &str = "synthetic-cancel-loop-session";
  const ITERATIONS: usize = 50;

  let temp = tempfile::tempdir()?;
  let guard = ProcessGroupGuard::new();
  let home = temp.path().join("home");
  std::fs::create_dir_all(&home)?;
  std::fs::write(
    home.join(CREDENTIALS_FILENAME),
    format!("charliebot:\n  access_key: {ACCESS_KEY}\n"),
  )?;
  let control_dir = temp.path().join("fake-agent-control");
  std::fs::create_dir_all(&control_dir)?;
  // The fake agent runs inline through `/bin/sh -c`, like the other scripted backends of this file. It waits
  // until its release file appears or its control directory is removed.
  let script = format!(
    "counter=0; if [ -f '{0}/count' ]; then counter=$(/bin/cat '{0}/count'); fi; counter=$((counter + 1)); printf '%s' \"$counter\" > '{0}/count'; touch '{0}/started-'\"$counter\"; printf '%s\\n' '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"synthetic-native-session\"}}'; while [ ! -e '{0}/release-'\"$counter\" ] && [ -d '{0}' ]; do /bin/sleep 0.01; done",
    control_dir.display()
  );
  let option = backend_option(script);
  let cfg = Arc::new(config(&home, Some(option)));
  let registry = registry();
  let (cfg, tasks) = config_with_features_from_config(cfg, Arc::clone(&registry))?;
  let features = &tasks.features;
  features
    .store
    .create_task(
      CreateTask {
        request_id: "synthetic-cancel-loop-task".to_string(),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: None,
        name: Some("Synthetic cancellation loop".to_string()),
        backend: Some("fake".to_string()),
        group: None,
        session_id: Some(SESSION_ID.to_string()),
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await?;
  let dispatcher = Arc::clone(&tasks.dispatch);
  let app = routes::routes(&tasks);

  for iteration in 1..=ITERATIONS {
    let request_id = format!("synthetic-cancel-input-{iteration}");
    let admitted = dispatcher
      .admit_input(
        SESSION_ID,
        event_types::USER,
        "Hold this synthetic manager turn for cancellation.",
        "user",
        json!({"input_id": request_id}),
      )
      .await?;
    let input_event_id =
      admitted["id"].as_str().context("admitted manager input has no id")?.to_string();
    let decision = dispatcher.dispatch_pending(SESSION_ID).await?;
    assert_eq!(decision["launch"], true, "iteration {iteration} did not launch");
    let run_id = decision["run_id"]
      .as_str()
      .context("manager dispatch did not return its run id")?
      .to_string();
    let started = control_dir.join(format!("started-{iteration}"));
    tokio::time::timeout(TEST_DEADLINE, async {
      while !started.exists() {
        tokio::time::sleep(Duration::from_millis(10)).await;
      }
    })
    .await
    .with_context(|| format!("fake agent {iteration} did not reach its gate"))?;
    let run = features
      .store
      .read_run_sync(SESSION_ID, &run_id)?
      .context("iteration {iteration} lost its run record before its gate")?;
    guard.track(
      run.pid.context("iteration {iteration} did not persist the child pid before its gate")?,
    );

    let (uri, body) = if chat_cancel {
      (format!("/api/chat/{SESSION_ID}/cancel"), String::new())
    } else {
      (
        format!("/api/sessions/{SESSION_ID}/runs/{run_id}/cancel"),
        format!(r#"{{"request_id":"synthetic-cancel-request-{iteration}"}}"#),
      )
    };
    let response = app
      .clone()
      .oneshot(
        Request::builder()
          .method("POST")
          .uri(uri)
          .header(header::AUTHORIZATION, format!("Bearer {ACCESS_KEY}"))
          .header(header::CONTENT_TYPE, "application/json")
          .body(Body::from(body))?,
      )
      .await?;
    assert_eq!(response.status(), StatusCode::OK, "cancel failed on iteration {iteration}");
    if !chat_cancel {
      let body = to_bytes(response.into_body(), usize::MAX).await?;
      assert_eq!(serde_json::from_slice::<Value>(&body)?["stop_requested"], true);
    }

    let mut seen_events = (false, false, 0);
    tokio::time::timeout(TEST_DEADLINE, async {
      loop {
        let facts = features.store.load_all_facts(SESSION_ID)?;
        // The two writes are not ordered. The master queue persists MASTER_DONE when the CC round ends, and the stop
        // path records the interrupted run_finished only after the child process exits. The chat cancel takes the same
        // stop path, so the two writers race, so accept either order and check both events once both exist.
        let done = facts.iter().position(|event| {
          event["type"] == event_types::MASTER_DONE
            && event["input_event_ids"].to_value() == json!([input_event_id])
        });
        let done_count = facts
          .iter()
          .filter(|event| event["type"] == event_types::MASTER_DONE && event["run_id"] == run_id)
          .count();
        let finished = facts.iter().position(|event| {
          event["type"] == event_types::RUN_FINISHED && event["run_id"] == run_id
        });
        seen_events = (done.is_some(), finished.is_some(), done_count);
        if let (Some(_), Some(finished_index)) = (done, finished) {
          assert_eq!(done_count, 1, "iteration {iteration} recorded more than one master_done");
          assert_eq!(facts[finished_index]["outcome"], "interrupted", "iteration {iteration}");
          break anyhow::Ok(());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
      }
    })
    .await
    .with_context(|| {
      format!(
        "manager run {run_id} in iteration {iteration} did not finish with both required events \
         (master_done={}, run_finished={}, master_done_count={})",
        seen_events.0, seen_events.1, seen_events.2
      )
    })??;
  }

  drop(guard);
  tokio::time::timeout(TEST_DEADLINE, async {
    loop {
      if !has_process_for_home_and_session(&home, SESSION_ID)? {
        break anyhow::Ok(());
      }
      tokio::time::sleep(Duration::from_millis(50)).await;
    }
  })
  .await
  .context("fake agents outlived the guard")??;

  tasks.queue.shutdown().await?;
  drop(cfg);
  Ok(())
}

fn has_process_for_home_and_session(home: &Path, session_id: &str) -> anyhow::Result<bool> {
  let home_environment = format!("CHARLIEBOT_HOME={}", home.display());
  let session_environment = format!("CHARLIEBOT_SESSION_ID={session_id}");
  for entry in std::fs::read_dir("/proc")? {
    let entry = entry?;
    if entry.file_name().to_str().and_then(|name| name.parse::<u32>().ok()).is_none() {
      continue;
    }
    let environment = match std::fs::read(entry.path().join("environ")) {
      Ok(environment) => environment,
      Err(error)
        if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::PermissionDenied)
          || matches!(
            error.raw_os_error(),
            Some(libc::ENOENT) | Some(libc::ESRCH) | Some(libc::EACCES) | Some(libc::EPERM)
          ) =>
      {
        continue;
      }
      Err(error) => return Err(error.into()),
    };
    let variables = environment.split(|byte| *byte == 0).collect::<Vec<_>>();
    if variables.contains(&home_environment.as_bytes())
      && variables.contains(&session_environment.as_bytes())
    {
      return Ok(true);
    }
  }
  Ok(false)
}

#[tokio::test]
#[ignore = "integration"]
async fn chat_cancel_records_master_done_and_an_interrupted_finish_for_50_gated_manager_runs()
-> anyhow::Result<()> {
  cancel_gated_manager_runs_through_route(true).await
}

#[tokio::test]
#[ignore = "integration"]
async fn run_cancel_records_master_done_and_an_interrupted_finish_for_50_gated_manager_runs()
-> anyhow::Result<()> {
  cancel_gated_manager_runs_through_route(false).await
}

#[tokio::test]
#[ignore = "integration"]
async fn worker_execution_requires_a_registered_run() -> anyhow::Result<()> {
  let home = tempfile::tempdir()?;
  let option =
    backend_option(scripted_process(&[json!({"type":"result","subtype":"success"})], 0, "")?);
  let registry = registry();
  let (_cfg, tasks) = config_with_features(home.path(), Some(option), Arc::clone(&registry))?;
  let features = &tasks.features;
  let worker = features
    .store
    .create_task(
      CreateTask {
        request_id: "synthetic-worker-refusal".to_string(),
        task_parent_id: None,
        profile: TaskProfile::Worker,
        task: Some(TaskSpec { goal: "Synthetic worker".to_string(), ..TaskSpec::default() }),
        name: Some("Synthetic worker".to_string()),
        backend: Some("fake".to_string()),
        group: None,
        session_id: Some("synthetic-worker-refusal-session".to_string()),
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await?;
  let before = features.store.load_all_facts(&worker.id)?;
  let adapter = Arc::clone(&tasks.adapter);
  assert!(adapter.call(&worker.id, &[], None).await?.is_none());
  let error =
    adapter.execute_run(&worker.id, "synthetic-unknown-run").await.unwrap_err().to_string();
  assert!(error.contains("synthetic-unknown-run"), "{error}");
  assert!(error.contains("not found"), "{error}");
  assert!(features.store.list_run_records_sync(&worker.id)?.is_empty());
  assert_eq!(features.store.load_all_facts(&worker.id)?, before);
  tasks.queue.shutdown().await?;
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn agent_run_caller_cannot_retry_or_cancel_another_run() -> anyhow::Result<()> {
  const ACCESS_KEY: &str = "synthetic-route-access-key";
  let home = tempfile::tempdir()?;
  std::fs::write(
    home.path().join(CREDENTIALS_FILENAME),
    format!("charliebot:\n  access_key: {ACCESS_KEY}\n"),
  )?;
  let option = backend_option(String::new());
  let registry = registry();
  let (_cfg, tasks) = config_with_features(home.path(), Some(option), Arc::clone(&registry))?;
  let features = &tasks.features;
  let session_id = "synthetic-agent-route-session";
  features
    .store
    .create_task(
      CreateTask {
        request_id: "synthetic-agent-route-node".to_string(),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: None,
        name: Some("Synthetic route node".to_string()),
        backend: Some("fake".to_string()),
        group: None,
        session_id: Some(session_id.to_string()),
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await?;
  let claims = RunTokenClaims {
    session_id: session_id.to_string(),
    run_id: "synthetic-own-run".to_string(),
    agent: "synthetic-agent".to_string(),
  };
  let run = RunRecord {
    charliebot_home: None,
    id: claims.run_id.clone(),
    session_id: claims.session_id.clone(),
    kind: RunKind::ManagerTurn,
    input_event_ids: Vec::new(),
    task_spec_hash: None,
    task_spec_ref: None,
    prompt_snapshot_ref: None,
    retry_of_run_id: None,
    review_of_run_id: None,
    backend: Some("fake".to_string()),
    model: Some("fake-model".to_string()),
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
  };
  let guard = features.store.control_lock().await;
  features.store.register_run_locked(&guard, session_id, run, None).await?;
  drop(guard);
  features.store.record_launch(session_id, &claims.run_id, 424242, "12345").await?;

  let token = sign_run_token(&claims, ACCESS_KEY)?;
  let app = routes::routes(&tasks);
  let retry = app
    .clone()
    .oneshot(
      Request::builder()
        .method("POST")
        .uri(format!("/api/sessions/{session_id}/retry"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
          r#"{"request_id":"synthetic-agent-retry","run_id":"synthetic-own-run"}"#,
        ))?,
    )
    .await?;
  assert_eq!(retry.status(), StatusCode::FORBIDDEN);

  let cancel = app
    .oneshot(
      Request::builder()
        .method("POST")
        .uri(format!("/api/sessions/{session_id}/runs/synthetic-other-run/cancel"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"request_id":"synthetic-agent-cancel"}"#))?,
    )
    .await?;
  assert_eq!(cancel.status(), StatusCode::FORBIDDEN);
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn retry_record_reuses_the_request_and_preserves_the_manager_input_batch()
-> anyhow::Result<()> {
  let home = tempfile::tempdir()?;
  let option = backend_option(String::new());
  let registry = registry();
  let (cfg, tasks) = config_with_features(home.path(), Some(option), Arc::clone(&registry))?;
  let features = &tasks.features;
  let session_id = "synthetic-retry-session";
  features
    .store
    .create_task(
      CreateTask {
        request_id: "synthetic-retry-node".to_string(),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: None,
        name: Some("Synthetic retry node".to_string()),
        backend: Some("fake".to_string()),
        group: None,
        session_id: Some(session_id.to_string()),
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await?;
  let original = RunRecord {
    charliebot_home: None,
    id: "synthetic-failed-manager-run".to_string(),
    session_id: session_id.to_string(),
    kind: RunKind::ManagerTurn,
    input_event_ids: vec!["synthetic-manager-input".to_string()],
    task_spec_hash: None,
    task_spec_ref: None,
    prompt_snapshot_ref: None,
    retry_of_run_id: None,
    review_of_run_id: None,
    backend: Some("fake".to_string()),
    model: Some("fake-model".to_string()),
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
  };
  let guard = features.store.control_lock().await;
  features.store.register_run_locked(&guard, session_id, original, None).await?;
  drop(guard);

  let first = task_sessions::create_retry(
    &features.store,
    &cfg,
    session_id,
    "synthetic-retry-request",
    "synthetic-failed-manager-run",
    None,
    None,
  )
  .await?;
  let replay = task_sessions::create_retry(
    &features.store,
    &cfg,
    session_id,
    "synthetic-retry-request",
    "synthetic-failed-manager-run",
    None,
    None,
  )
  .await?;
  assert_eq!(first.id, replay.id);
  assert_eq!(first.retry_of_run_id.as_deref(), Some("synthetic-failed-manager-run"));
  assert_eq!(first.kind, RunKind::ManagerTurn);
  assert_eq!(first.input_event_ids, ["synthetic-manager-input"]);
  assert_eq!(first.backend.as_deref(), Some("fake"));
  assert_eq!(first.model.as_deref(), Some("fake-model"));
  let miss = task_sessions::create_retry(
    &features.store,
    &cfg,
    session_id,
    "synthetic-retry-request",
    "synthetic-missing-run",
    None,
    None,
  )
  .await
  .expect_err("retrying an unknown run refuses");
  assert_eq!(miss.to_string(), format!("run synthetic-missing-run not found in task {session_id}"));
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn queue_serializes_enqueues_and_reports_the_session_busy() -> anyhow::Result<()> {
  let temp = tempfile::tempdir()?;
  let registry = registry();
  let assistant =
    json!({"type":"assistant","message":{"content":[{"type":"text","text":"synthetic answer"}]}});
  let result = json!({
    "type":"result",
    "result":"",
    "usage":{"input_tokens":1,"output_tokens":1,"cache_read_input_tokens":0,"cache_creation_input_tokens":0},
    "total_cost_usd":0
  });
  let first_line = serde_json::to_string(&assistant)?;
  let last_line = serde_json::to_string(&result)?;
  let script = format!(
    "cat <<'CB_FIRST'\n{first_line}\nCB_FIRST\n/bin/sleep 0.7\ncat <<'CB_LAST'\n{last_line}\nCB_LAST\n"
  );
  let option = backend_option(script);
  let home = temp.path().join("queue-home");
  let (cfg, tasks) = config_with_features(&home, Some(option.clone()), Arc::clone(&registry))?;
  let features = &tasks.features;
  let meta = session_meta("serialized-session", "web", "fresh");
  save_session_metadata(features, &registry, &meta)?;
  let queue = Arc::clone(&tasks.queue);
  let first_callbacks = callbacks(&tasks, Arc::new(Mutex::new(Vec::new())));
  let first = tokio::spawn(run_turn(
    Arc::clone(&queue),
    Arc::clone(&cfg),
    meta.clone(),
    first_callbacks,
    "first-input".to_string(),
    option.clone(),
  ));
  wait_until_busy(&tasks.queue, &meta.id).await?;
  assert!(features.store.busy_since(&meta.id).is_some());

  let second_callbacks = callbacks(&tasks, Arc::new(Mutex::new(Vec::new())));
  let second = tokio::spawn(run_turn(
    Arc::clone(&queue),
    Arc::clone(&cfg),
    meta.clone(),
    second_callbacks,
    "second-input".to_string(),
    option,
  ));
  // The second enqueue joins the busy interval the first opened; there is no queue-depth reader to wait on.
  tokio::time::sleep(Duration::from_millis(50)).await;
  assert!(tasks.queue.session_is_busy(&meta.id), "the queued turn keeps the session busy");
  first.await??;
  second.await??;
  queue.shutdown().await?;
  assert!(features.store.busy_since(&meta.id).is_none());
  assert!(!tasks.queue.session_is_busy(&meta.id), "the drained queue leaves the session idle");
  Ok(())
}

/// Wait until the master queue reports the session busy, or fail at the file's deadline.
async fn wait_until_busy(queue: &MasterQueue, session_id: &str) -> anyhow::Result<()> {
  tokio::time::timeout(TEST_DEADLINE, async {
    loop {
      if queue.session_is_busy(session_id) {
        break anyhow::Ok(());
      }
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
  })
  .await
  .context("the master queue never reported the session busy")?
}

/// A re-attach queued while its manager run is live (the boot pass does this on a restart) runs after the turn's own
/// item. The run has ended by then, so the re-attach drops at dequeue: the turn ends once, with one checkpoint, one
/// `master_done` and one backend process, and the server log names the session and the run that was dropped. Without
/// the dequeue check, the re-attach's checkpoint blocks on the run's fact, and its continuation starts a second process.
#[tokio::test]
#[ignore = "integration"]
async fn a_reattach_queued_while_its_manager_run_is_live_drops_at_dequeue() -> anyhow::Result<()> {
  let logs = LogCapture::default();
  let _capture = logs.install();
  let temp = tempfile::tempdir()?;
  let guard = Arc::new(ProcessGroupGuard::new());
  let home = temp.path().join("home");
  let launches = temp.path().join("launches.txt");
  let native_session = "reattach-native-session";
  let events = [
    json!({"type":"system","subtype":"init","session_id":native_session}),
    json!({"type":"assistant","message":{"content":[{"type":"text","text":"in-flight answer"}]}}),
  ];
  let lines = events.iter().map(serde_json::to_string).collect::<Result<Vec<_>, _>>()?.join("\n");
  let script = format!(
    "echo launch >> '{}'\ncat <<'CB_FIRST'\n{lines}\nCB_FIRST\n/bin/sleep 1\n",
    launches.display()
  );
  let option = backend_option(script);
  let resume_option = option.clone();
  let registry = registry_with_gate();
  let (cfg, tasks) = config_with_features(&home, Some(option.clone()), Arc::clone(&registry))?;
  let features = &tasks.features;
  // A turn-end check that blocks a checkpoint whose turn holds a run_finished fact. The turn's own checkpoint holds
  // none, so only a re-attach that runs its checkpoint after the run ended is blocked.
  std::fs::write(home.join("checkout").join("hooks/turn_end.json"), json!(["gate"]).to_string())?;
  let mut meta = session_meta("reattach-session", "web", "fresh");
  meta.set_extra("gate_check", json!(true));
  save_session_metadata(features, &registry, &meta)?;
  let queue = Arc::clone(&tasks.queue);
  let mut callbacks = callbacks(&tasks, Arc::new(Mutex::new(Vec::new())));
  // The terminal fact is written right after the turn's `master_done`, as it is on a live server, so the re-attach's
  // turn opens with run_finished.
  let persist = Arc::clone(&callbacks.persist_and_broadcast);
  let finish_store = Arc::clone(&features.store);
  let finish_persist: PersistAndBroadcastFn = Arc::new(move |session_id: String, event: Value| {
    let persist = Arc::clone(&persist);
    let store = Arc::clone(&finish_store);
    Box::pin(async move {
      let done_run = (event["type"] == event_types::MASTER_DONE).then(|| event["run_id"].clone());
      persist(session_id.clone(), event).await?;
      if let Some(run_id) = done_run {
        let fact =
          json!({"type": event_types::RUN_FINISHED, "run_id": run_id, "outcome": "success"});
        store.append_chat_event(&session_id, fact).await?;
      }
      Ok(())
    })
  });
  callbacks.persist_and_broadcast = finish_persist;
  let run_id = "reattach-run".to_string();
  let transport_dir = cfg.sessions_dir().join(&meta.id).join("runs").join(&run_id);
  std::fs::create_dir_all(&transport_dir)?;

  let (spawned_sender, spawned_receiver) = oneshot::channel();
  let spawned_sender = Arc::new(Mutex::new(Some(spawned_sender)));
  let spawn_guard = Arc::clone(&guard);
  let on_task_spawn: TaskSpawnCallback = Arc::new(move |pid, pid_start| {
    let sender = Arc::clone(&spawned_sender);
    let spawn_guard = Arc::clone(&spawn_guard);
    Box::pin(async move {
      spawn_guard.track(pid);
      let sender = sender
        .lock()
        .expect("spawn signal mutex is not poisoned")
        .take()
        .context("spawn signal sent twice")?;
      let pid_start = pid_start.context("the spawned manager process has no pinned start time")?;
      sender.send((pid, pid_start)).map_err(|_| anyhow::anyhow!("spawn signal receiver closed"))?;
      Ok(())
    })
  });
  let turn = tokio::spawn({
    let queue = Arc::clone(&queue);
    let cfg = Arc::clone(&cfg);
    let session = meta.clone();
    let callbacks = callbacks.clone();
    let run_id = run_id.clone();
    let transport_dir = transport_dir.clone();
    async move {
      queue
        .run_message(MasterTurnRequest {
          cfg,
          session_meta: session.clone(),
          user_content: "synthetic prompt".to_string(),
          callbacks,
          user_event_ids: vec!["reattach-input".to_string()],
          task_instructions: "synthetic instructions".to_string(),
          task_run: TaskRunBinding {
            session_id: session.id,
            run_id,
            transport_dir,
            fresh_native_context: false,
          },
          on_task_spawn,
          on_task_finish: noop_task_finish(),
          backend_option: Some(option),
          extra_claude_flags: None,
          uploaded_files: None,
          extra_env: None,
        })
        .await
    }
  });
  let (pid, pid_start) = tokio::time::timeout(TEST_DEADLINE, spawned_receiver)
    .await
    .context("the scripted manager process did not spawn")?
    .context("the manager process spawn signal was dropped")?;

  // The restart's re-attach of the live run: the resume item that `resume_run_checked` queues behind the turn. It
  // carries the conversation the turn persists, which a re-attach reads from the session store.
  let mut resumed = meta.clone();
  resumed.cc_session_id = Some(native_session.to_string());
  let receiver = queue
    .enqueue_master_resume(MasterResumeRequest {
      cfg: Arc::clone(&cfg),
      session_meta: resumed,
      record: MasterResumeRecord {
        pid: Some(pid),
        pid_start: Some(pid_start),
        started_at: UtcDateTime::now(),
        raw_log: transport_dir.join(run_records::RAW_LOG_NAME),
        native_session_id: None,
        user_event_ids: Vec::new(),
      },
      callbacks: callbacks.clone(),
      // The item dequeues after the process has exited.
      is_alive: Arc::new(|| false),
      task_run: TaskRunBinding {
        session_id: meta.id.clone(),
        run_id: run_id.clone(),
        transport_dir: transport_dir.clone(),
        fresh_native_context: false,
      },
      on_task_spawn: noop_task_spawn(),
      on_task_finish: noop_task_finish(),
      extra_env: None,
      backend_option: resume_option,
    })
    .await?;

  turn.await.context("the manager turn task panicked")??;
  let resumed = receiver.await.context("the queued re-attach closed its result")??;
  queue.shutdown().await?;

  assert_eq!(
    resumed, None,
    "a re-attach of an ended run runs no turn, so it names no conversation"
  );
  assert_eq!(
    std::fs::read_to_string(&launches)?.lines().count(),
    1,
    "the turn is the only backend process"
  );
  assert_eq!(hook_records(features, &meta.id)?.len(), 1, "the turn ends after one checkpoint");
  let done: Vec<Value> = features
    .store
    .load_chat_events_sync(&meta.id)?
    .iter()
    .map(|event| event.to_value())
    .filter(|event| event["type"] == event_types::MASTER_DONE)
    .collect();
  assert_eq!(done.len(), 1, "the turn writes one master_done: {done:?}");
  assert_eq!(done[0][event_types::INPUT_EVENT_IDS], json!(["reattach-input"]));
  let logged = logs.text();
  assert!(
    logged.lines().any(|line| {
      line.contains("master_resume_dropped_ended_run")
        && line.contains(&meta.id)
        && line.contains(&run_id)
    }),
    "the dropped re-attach is logged with its session and run: {logged}"
  );
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn translation_failure_reports_the_turn_and_keeps_the_session_consumer_alive()
-> anyhow::Result<()> {
  let temp = tempfile::tempdir()?;
  let guard = Arc::new(ProcessGroupGuard::new());
  let spawn_guard = Arc::clone(&guard);
  let registry = registry();
  let home = temp.path().join("translate-error-home");
  let gate = home.join("release-translation-error");
  let gate_text = gate.to_str().context("synthetic gate path is not UTF-8")?;
  let home_text = home.to_str().context("synthetic home path is not UTF-8")?;
  let thinking = json!({"type":"thinking","content":"private thought"});
  let result = json!({"type":"result","usage":{"input_tokens":1,"output_tokens":1}});
  let translation_error = json!({"type":"translate_error"});
  let first_script = format!(
    "cat <<'CB_EVENTS'\n{}\n{}\nCB_EVENTS\nwhile [ ! -e '{gate}' ] && [ -d '{home}' ]; do /bin/sleep 0.01; done\ncat <<'CB_FAILURE'\n{}\nCB_FAILURE\n",
    serde_json::to_string(&thinking)?,
    serde_json::to_string(&result)?,
    serde_json::to_string(&translation_error)?,
    gate = gate_text,
    home = home_text,
  );
  let assistant =
    json!({"type":"assistant","message":{"content":[{"type":"text","text":"next turn answer"}]}});
  let next_result = json!({"type":"result","subtype":"success"});
  let second_script = scripted_process(&[assistant, next_result], 0, "")?;
  let failing_option =
    backend_option_for("translation-error", "translation_error_script", first_script, None);
  let next_option =
    backend_option_for("next-turn", "translation_error_script", second_script, None);
  let (cfg, tasks) =
    config_with_features(&home, Some(failing_option.clone()), Arc::clone(&registry))?;
  let features = &tasks.features;
  let mut meta = session_meta("translation-error-session", "web", "fresh");
  meta.backend = failing_option.id.clone();
  save_session_metadata(features, &registry, &meta)?;
  let queue = Arc::clone(&tasks.queue);
  let unread = Arc::new(Mutex::new(Vec::new()));
  let callback_guard = Arc::clone(&spawn_guard);
  let first_spawn: TaskSpawnCallback = Arc::new(move |pid, _start| {
    let spawn_guard = Arc::clone(&callback_guard);
    Box::pin(async move {
      spawn_guard.track(pid);
      Ok(())
    })
  });
  let first = tokio::spawn(run_turn_with_spawn(
    Arc::clone(&queue),
    Arc::clone(&cfg),
    meta.clone(),
    callbacks(&tasks, Arc::clone(&unread)),
    "failing-input".to_string(),
    Some(failing_option),
    first_spawn,
  ));
  wait_until_busy(&tasks.queue, &meta.id).await?;

  let second = tokio::spawn(run_turn(
    Arc::clone(&queue),
    Arc::clone(&cfg),
    meta.clone(),
    callbacks(&tasks, Arc::clone(&unread)),
    "next-input".to_string(),
    next_option,
  ));
  // The second enqueue joins the busy interval the first opened; there is no queue-depth reader to wait on.
  tokio::time::sleep(Duration::from_millis(50)).await;
  std::fs::write(gate, b"release")?;
  tokio::time::timeout(TEST_DEADLINE, first)
    .await
    .context("translator failure left the first turn blocked")???;
  tokio::time::timeout(TEST_DEADLINE, second)
    .await
    .context("the session consumer did not process the queued turn")???;
  queue.shutdown().await?;

  let events = features.store.load_chat_events_sync(&meta.id)?;
  let error_events = events
    .iter()
    .filter(|event| {
      event.get("type").and_then(CompactValue::as_str) == Some(event_types::ASSISTANT_ERROR)
    })
    .collect::<Vec<_>>();
  assert_eq!(error_events.len(), 1);
  assert!(error_events[0]["content"].as_str().unwrap().contains("synthetic translator failure"));
  assert_eq!(events.iter().filter(|event| event["type"] == "master_done").count(), 2);
  assert!(events.iter().any(|event| event["type"] == "thinking"));
  assert!(events.iter().any(|event| event["type"] == "result"));
  let event_values = events.iter().map(|event| event.to_value()).collect::<Vec<_>>();
  let assistant_text = event_values
    .iter()
    .filter_map(|event| event.pointer("/message/content/0/text").and_then(Value::as_str))
    .collect::<Vec<_>>();
  assert_eq!(assistant_text, ["next turn answer"]);
  assert_eq!(
    unread.lock().expect("golden unread mutex is not poisoned").as_slice(),
    [meta.id.as_str()]
  );
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn manager_persists_backend_session_anchor_from_init_event() -> anyhow::Result<()> {
  let temp = tempfile::tempdir()?;
  let registry = registry();
  let init = json!({"type":"system","subtype":"init","session_id":"native-synthetic"});
  let result = json!({
    "type":"result",
    "result":"",
    "usage":{"input_tokens":1,"output_tokens":1,"cache_read_input_tokens":0,"cache_creation_input_tokens":0},
    "total_cost_usd":0
  });
  let option = backend_option(scripted_process(&[init, result], 0, "")?);
  let home = temp.path().join("anchor-home");
  let (cfg, tasks) = config_with_features(&home, Some(option.clone()), Arc::clone(&registry))?;
  let features = &tasks.features;
  let meta = session_meta("anchor-session", "web", "fresh");
  save_session_metadata(features, &registry, &meta)?;
  let queue = Arc::clone(&tasks.queue);
  let session_callbacks = queue.session_callbacks(
    Arc::clone(&tasks.features),
    Arc::clone(&tasks.completion),
    Arc::new(|_session_id| Ok((false, "".to_string()))),
  );
  run_turn(
    Arc::clone(&queue),
    cfg,
    meta.clone(),
    session_callbacks,
    "anchor-input".to_string(),
    option,
  )
  .await?;
  queue.shutdown().await?;
  let saved =
    features.store.get_session(&meta.id).await?.context("session metadata disappeared")?;
  assert_eq!(saved.cc_session_id.as_deref(), Some("native-synthetic"));
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn manager_child_environment_uses_current_session_and_inherited_path() -> anyhow::Result<()> {
  let temp = tempfile::tempdir()?;
  let registry = registry();
  let result = json!({
    "type":"result",
    "result":"",
    "usage":{"input_tokens":1,"output_tokens":1,"cache_read_input_tokens":0,"cache_creation_input_tokens":0},
    "total_cost_usd":0
  });
  let mut script = r#"printf '{"type":"system","subtype":"environment_probe","session":"%s","path":"%s","ceiling":"%s","claudecode":"%s","auto_memory":"%s"}\n' "$CHARLIEBOT_SESSION_ID" "$PATH" "$GIT_CEILING_DIRECTORIES" "${CLAUDECODE:-unset}" "${CLAUDE_CODE_DISABLE_AUTO_MEMORY:-unset}"
cat <<'CB_RESULT'
"#
  .to_string();
  script.push_str(&serde_json::to_string(&result)?);
  script.push_str("\nCB_RESULT\n");
  let option = backend_option(script);
  let home = temp.path().join("environment-home");
  let (cfg, tasks) = config_with_features(&home, Some(option.clone()), Arc::clone(&registry))?;
  let features = &tasks.features;
  let meta = session_meta("environment-session", "web", "fresh");
  save_session_metadata(features, &registry, &meta)?;
  let queue = Arc::clone(&tasks.queue);
  run_turn(
    Arc::clone(&queue),
    cfg,
    meta.clone(),
    callbacks(&tasks, Arc::new(Mutex::new(Vec::new()))),
    "environment-input".to_string(),
    option,
  )
  .await?;
  queue.shutdown().await?;
  let events = features.store.load_chat_events_sync(&meta.id)?;
  let environment = events
    .iter()
    .find(|event| event.get("subtype").and_then(CompactValue::as_str) == Some("environment_probe"))
    .context("scripted backend did not report its child environment")?;
  assert_eq!(
    environment.get("session").and_then(CompactValue::as_str),
    Some("environment-session")
  );
  // The child inherits the agent environment's PATH unchanged; no session-specific directory is prepended.
  let inherited_path = tasks.features.services.agent_base.values["PATH"].clone();
  assert_eq!(environment.get("path").and_then(CompactValue::as_str), Some(inherited_path.as_str()));
  assert_eq!(
    environment.get("ceiling").and_then(CompactValue::as_str),
    Some(home.to_string_lossy().as_ref())
  );
  assert_eq!(environment.get("claudecode").and_then(CompactValue::as_str), Some("unset"));
  assert_eq!(environment.get("auto_memory").and_then(CompactValue::as_str), Some("1"));
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn after_round_names_default_session_and_reuses_group_case() -> anyhow::Result<()> {
  let temp = tempfile::tempdir()?;
  let registry = registry();
  let events = [
    json!({"type":"assistant","message":{"content":[{"type":"text","text":"Synthetic planning summary."}]}}),
    json!({
      "type":"result",
      "result":"",
      "usage":{"input_tokens":1,"output_tokens":1,"cache_read_input_tokens":0,"cache_creation_input_tokens":0},
      "total_cost_usd":0
    }),
  ];
  let option = backend_option_with_response(
    scripted_process(&events, 0, "")?,
    Some(r#"{"name":"Planning in $session","group":"engineering"}"#),
  );
  let home = temp.path().join("naming-home");
  let (cfg, tasks) = config_with_features(&home, Some(option.clone()), Arc::clone(&registry))?;
  let features = &tasks.features;
  let mut meta = session_meta("naming-session", "web", "fresh");
  meta.name = "Session 7".to_string();
  save_session_metadata(features, &registry, &meta)?;
  let group_meta = SessionMetadata {
    group: Some("Engineering".to_string()),
    ..SessionMetadata::new("existing-group", "Grouped", TaskProfile::Manager)
  };
  save_session_metadata(features, &registry, &group_meta)?;
  features
    .store
    .persist_and_broadcast(&meta.id, json!({"type":"user","content":"Plan the synthetic project."}))
    .await?;
  let queue = Arc::clone(&tasks.queue);
  let session_callbacks = queue.session_callbacks(
    Arc::clone(&tasks.features),
    Arc::clone(&tasks.completion),
    Arc::new(|_session_id| Ok((false, "".to_string()))),
  );
  run_turn(
    Arc::clone(&queue),
    Arc::clone(&cfg),
    meta.clone(),
    session_callbacks,
    "naming-input".to_string(),
    option,
  )
  .await?;
  tokio::time::timeout(TEST_DEADLINE, async {
    loop {
      let current =
        features.store.get_session(&meta.id).await?.context("naming session disappeared")?;
      if current.name == "7: Planning in naming-session"
        && current.group.as_deref() == Some("Engineering")
      {
        break anyhow::Ok(());
      }
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
  })
  .await
  .context("the session naming did not land before the test deadline")??;
  queue.shutdown().await?;
  Ok(())
}

#[test]
fn autonamer_iterates_a_synthetic_pool_with_the_shared_backend_pool() -> anyhow::Result<()> {
  let first = backend_option_for("light-a", "codex", String::new(), None);
  let second = backend_option_for("light-b", "codex", String::new(), None);
  let mut cfg = config(Path::new("/synthetic/home"), Some(first));
  cfg.backends.options.push(second);
  let (pools, calls) = charliebot_tasks::test_support::recovery_support::declared_pools(vec![
    "light-a".to_string(),
    "light-b".to_string(),
  ]);
  cfg.backends.pools = pools;
  cfg.backends.calls = calls;
  let home = tempfile::tempdir().unwrap();
  let pool = Arc::new(BackendPool::new(
    Arc::new(RuntimeHooks::new()),
    Arc::new(QuotaLedger::open(home.path())),
    Arc::new(ReservationTable::new(true)),
  ));
  let selected = charliebot_agents::backend_pool::one_shot_members(
    &cfg,
    pool,
    "autoname",
    cfg.backends.calls.get(CallClass::Autoname),
  )
  .collect::<anyhow::Result<Vec<_>>>()?
  .into_iter()
  .map(|choice| choice.option.id)
  .collect::<Vec<_>>();
  assert_eq!(selected, ["light-a", "light-b"]);
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn shutdown_detaches_covered_turns_and_terminates_uncovered_turns() -> anyhow::Result<()> {
  let temp = tempfile::tempdir()?;
  let guard = Arc::new(ProcessGroupGuard::new());
  for (index, backend_type, backend_id, expected_unread) in [
    (1, "covered_script", "covered-option", false),
    (2, "uncovered_script", "uncovered-option", true),
  ] {
    // Each case binds its own startup, and a registry binds its lifecycles once, so each case has a registry of its own.
    let registry = registry();
    let assistant =
      json!({"type":"assistant","message":{"content":[{"type":"text","text":"in-flight answer"}]}});
    let line = serde_json::to_string(&assistant)?;
    let script = format!("cat <<'CB_FIRST'\n{line}\nCB_FIRST\n/bin/sleep 1\n");
    let option = backend_option_for(backend_id, backend_type, script, None);
    let home = temp.path().join(format!("cancel-home-{index}"));
    let (cfg, tasks) = config_with_features(&home, Some(option.clone()), Arc::clone(&registry))?;
    let features = &tasks.features;
    let mut meta = session_meta(&format!("cancel-session-{index}"), "web", "fresh");
    meta.backend = backend_id.to_string();
    save_session_metadata(features, &registry, &meta)?;
    let queue = Arc::clone(&tasks.queue);
    let unread = Arc::new(Mutex::new(Vec::new()));
    let callbacks = callbacks(&tasks, Arc::clone(&unread));
    let run_id = format!("cancel-run-{index}");
    let transport_dir = home.join("runs").join(&run_id);
    std::fs::create_dir_all(&transport_dir)?;
    let (spawned_sender, spawned_receiver) = oneshot::channel();
    let spawned_sender = Arc::new(Mutex::new(Some(spawned_sender)));
    let spawn_guard = Arc::clone(&guard);
    let on_task_spawn: TaskSpawnCallback = Arc::new(move |pid, _start| {
      let sender = Arc::clone(&spawned_sender);
      let spawn_guard = Arc::clone(&spawn_guard);
      Box::pin(async move {
        spawn_guard.track(pid);
        let sender = sender
          .lock()
          .expect("spawn signal mutex is not poisoned")
          .take()
          .context("spawn signal sent twice")?;
        sender.send(()).map_err(|_| anyhow::anyhow!("spawn signal receiver closed"))?;
        Ok(())
      })
    });
    let on_task_finish = noop_task_finish();
    let turn = tokio::spawn({
      let queue = Arc::clone(&queue);
      let cfg = Arc::clone(&cfg);
      let meta = meta.clone();
      async move {
        queue
          .run_message(MasterTurnRequest {
            cfg,
            session_meta: meta.clone(),
            user_content: "cancel this turn".to_string(),
            callbacks,
            user_event_ids: vec!["cancel-input".to_string()],
            task_instructions: "synthetic instructions".to_string(),
            task_run: TaskRunBinding {
              session_id: meta.id,
              run_id,
              transport_dir,
              fresh_native_context: false,
            },
            on_task_spawn,
            on_task_finish,
            backend_option: Some(option),
            extra_claude_flags: None,
            uploaded_files: None,
            extra_env: None,
          })
          .await
      }
    });
    tokio::time::timeout(TEST_DEADLINE, spawned_receiver)
      .await
      .context("scripted manager process did not spawn")?
      .context("manager process spawn signal was dropped")?;
    tokio::time::sleep(Duration::from_millis(25)).await;
    queue.shutdown().await?;
    assert!(turn.await?.is_err(), "shutdown should cancel the waiting turn");
    let events = features.store.load_chat_events_sync(&meta.id)?;
    assert!(
      events
        .iter()
        .all(|event| event.get("type").and_then(CompactValue::as_str) != Some("master_done"))
    );
    assert_eq!(
      !unread.lock().expect("golden unread mutex is not poisoned").is_empty(),
      expected_unread
    );
    if !expected_unread {
      tokio::time::sleep(Duration::from_millis(1_050)).await;
    }
  }
  Ok(())
}

async fn assert_task_run_shutdown_shape(
  backend_type: &str,
  expected_unread: bool,
) -> anyhow::Result<()> {
  let temp = tempfile::tempdir()?;
  let groups = ProcessGroupGuard::new();
  let home = temp.path().join("home");
  std::fs::create_dir_all(&home)?;
  std::fs::write(
    home.join(CREDENTIALS_FILENAME),
    "charliebot:\n  access_key: synthetic-shutdown-access-key\n",
  )?;
  let started = temp.path().join("agent-started");
  let release = temp.path().join("release-agent");
  let exited = temp.path().join("agent-exited");
  let event_lines = [
    json!({"type":"system","subtype":"init","session_id":"synthetic-shutdown-session"}),
    json!({"type":"assistant","message":{"content":[{"type":"text","text":"in-flight answer"}]}}),
  ]
  .iter()
  .map(serde_json::to_string)
  .collect::<Result<Vec<_>, _>>()?
  .join("\n");
  let result_line = serde_json::to_string(
    &json!({"type":"result","subtype":"success","result":"","usage":{"input_tokens":1,"output_tokens":1}}),
  )?;
  let script = format!(
    "touch '{}'\ncat <<'CB_EVENTS'\n{}\nCB_EVENTS\nwhile [ ! -e '{}' ]; do /bin/sleep 0.01; done\ncat <<'CB_RESULT'\n{}\nCB_RESULT\ntouch '{}'\n",
    started.display(),
    event_lines,
    release.display(),
    result_line,
    exited.display(),
  );
  let option = backend_option_for("fake", backend_type, script, None);
  let registry = registry();
  let (cfg, tasks) = config_with_features(&home, Some(option), Arc::clone(&registry))?;
  let features = &tasks.features;
  let meta = features
    .store
    .create_task(
      CreateTask {
        request_id: "synthetic-shutdown-task".to_string(),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: None,
        name: Some("Synthetic shutdown task".to_string()),
        backend: Some("fake".to_string()),
        group: None,
        session_id: Some("synthetic-shutdown-task-session".to_string()),
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await?;
  let dispatcher = Arc::clone(&tasks.dispatch);
  dispatcher.admit_input(&meta.id, event_types::USER, "in-flight input", "user", json!({})).await?;
  let run_id = "synthetic-shutdown-run";
  let guard = features.store.control_lock().await;
  features
    .store
    .register_run_locked(
      &guard,
      &meta.id,
      RunRecord {
        charliebot_home: None,
        id: run_id.to_string(),
        session_id: meta.id.clone(),
        kind: RunKind::ManagerTurn,
        input_event_ids: Vec::new(),
        task_spec_hash: None,
        task_spec_ref: None,
        prompt_snapshot_ref: None,
        retry_of_run_id: None,
        review_of_run_id: None,
        backend: Some("fake".to_string()),
        model: Some("fake-model".to_string()),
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
      },
      None,
    )
    .await?;
  dispatcher.claim_input_batch_locked(&guard, &meta.id, run_id, None)?;
  drop(guard);

  let adapter = Arc::clone(&tasks.adapter);
  let queue = Arc::clone(&tasks.queue);
  let task_session = meta.id.clone();
  let task = tokio::spawn(async move { adapter.execute_run(&task_session, run_id).await });
  // Record the group as soon as the launch callback persists the pid. A failure to reach the script's gate must still
  // leave the drop guard able to kill the process.
  let pid = tokio::time::timeout(TEST_DEADLINE, async {
    loop {
      if let Some(pid) = features.store.read_run_sync(&meta.id, run_id)?.and_then(|run| run.pid) {
        break anyhow::Ok(pid);
      }
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
  })
  .await
  .context("task manager agent's pid was not persisted")??;
  groups.track(pid);
  let started_result = tokio::time::timeout(TEST_DEADLINE, async {
    while !started.exists() {
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
  })
  .await;
  if started_result.is_err() {
    let _ = queue.shutdown().await;
    let _ = task.await;
    anyhow::bail!("task manager agent did not reach its shutdown gate");
  }
  tokio::time::timeout(TEST_DEADLINE, async {
    loop {
      if features.store.load_chat_events_sync(&meta.id)?.iter().any(|event| {
        event.get("type").and_then(CompactValue::as_str) == Some(event_types::ASSISTANT)
      }) {
        break anyhow::Ok(());
      }
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
  })
  .await
  .context("task manager agent's in-flight event was not persisted")??;
  let shutdown_result = queue.shutdown().await;
  let task_result = task.await?;
  let events = features.store.load_chat_events_sync(&meta.id)?;
  let facts = features.store.load_all_facts(&meta.id)?;
  let run =
    features.store.read_run_sync(&meta.id, run_id)?.context("shutdown run record disappeared")?;
  let host_boot = charliebot_agents::transport::identity::read_host_boot_time()?;
  let alive = charliebot_agents::runs::run_alive_probe(
    run.pid,
    run.pid_start.clone(),
    run.started_at.map(UtcDateTime::into_inner),
    host_boot,
  )();
  let has_unread = features
    .store
    .load_meta(&meta.id)
    .await?
    .context("shutdown task metadata disappeared")?
    .has_unread;
  std::fs::write(&release, "continue")?;
  if alive {
    tokio::time::timeout(TEST_DEADLINE, async {
      while !exited.exists() {
        tokio::time::sleep(Duration::from_millis(10)).await;
      }
    })
    .await
    .context("detached task manager agent did not finish after the test released it")?;
  }
  shutdown_result?;
  let task_error = task_result.unwrap_err().to_string();
  assert!(task_error.contains("manager turn"), "{task_error}");
  assert_eq!(
    alive, !expected_unread,
    "the process state must match the covered/uncovered backend trait"
  );
  assert_eq!(has_unread, expected_unread, "only an uncovered run marks the task unread");
  assert!(run.ended_at.is_none(), "shutdown must leave end metadata for startup recovery");
  assert!(
    run_records::terminal_outcome(&facts, run_id)?.is_none(),
    "shutdown must not write a terminal run fact"
  );
  assert!(events.iter().all(|event| {
    !matches!(
      event.get("type").and_then(CompactValue::as_str),
      Some(event_types::MASTER_DONE | event_types::ASSISTANT_ERROR | event_types::RUN_FINISHED)
    )
  }));
  drop(cfg);
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn execution_shutdown_cancellation_keeps_both_run_shapes_nonterminal() -> anyhow::Result<()> {
  // The execution adapter must also avoid turning an uncovered shutdown into a launch failure.
  assert_task_run_shutdown_shape("covered_script", false).await?;
  assert_task_run_shutdown_shape("uncovered_script", true).await?;
  Ok(())
}

// ---------------------------------------------------------------------------
// The model fallback notice: a manager turn whose process falls back writes one
// `model_fallback_notice` while the turn runs, and a cancelled turn keeps it.
// ---------------------------------------------------------------------------

/// Lines 1-18 of the captured Claude Code fallback stream: a session-scope refusal fallback to
/// `claude-opus-4-8` and the substitute's answer.
const FALLBACK_EVENTS: &str = include_str!("fixtures/cli_fallback_events.ndjson");

/// The captured stream as events.
fn fallback_events() -> anyhow::Result<Vec<Value>> {
  FALLBACK_EVENTS.lines().map(|line| Ok(serde_json::from_str(line)?)).collect()
}

/// A `fallback_script` option printing `events`, then running `tail`, on the configured model the capture falls
/// back from.
fn fallback_option(events: &[Value], tail: &str) -> anyhow::Result<BackendOption> {
  let lines = events.iter().map(serde_json::to_string);
  let mut script =
    format!("cat <<'CB_EVENTS'\n{}\nCB_EVENTS\n", lines.collect::<Result<Vec<_>, _>>()?.join("\n"));
  script.push_str(tail);
  let mut option = backend_option_for("fake", "fallback_script", script, None);
  option.model = "claude-opus-5-6".to_string();
  Ok(option)
}

/// The `model_fallback_notice` facts of a session's stored chat events.
fn fallback_notices(events: &[ChatEvent]) -> Vec<Value> {
  events
    .iter()
    .map(|event| event.to_value())
    .filter(|event| event["type"] == event_types::MODEL_FALLBACK_NOTICE)
    .collect()
}

/// A manager turn whose process falls back writes one `model_fallback_notice` while the turn runs: the notice is
/// stored before the substitute's first message and before the turn ends.
#[tokio::test]
#[ignore = "integration"]
async fn a_manager_turn_writes_the_fallback_notice_before_the_substitute_answers()
-> anyhow::Result<()> {
  let temp = tempfile::tempdir()?;
  let home = temp.path().join("home");
  let option = fallback_option(&fallback_events()?, "exit 0\n")?;
  let registry = registry();
  let (cfg, tasks) = config_with_features(&home, Some(option.clone()), Arc::clone(&registry))?;
  let features = &tasks.features;
  let meta = session_meta("synthetic-fallback-session", "web", "fresh");
  save_session_metadata(features, &registry, &meta)?;
  let unread = Arc::new(Mutex::new(Vec::new()));

  run_manager_turn_for(
    &tasks.queue,
    cfg,
    &meta,
    callbacks(&tasks, unread),
    option,
    "run-fallback",
    noop_task_spawn(),
  )
  .await?;
  tasks.queue.shutdown().await?;

  let stored = features.store.load_chat_events_sync(&meta.id)?;
  let notices = fallback_notices(&stored);
  assert_eq!(notices.len(), 1, "one fallback pair announces once: {stored:?}");
  let notice = &notices[0];
  assert_eq!(notice["configured_model"], "claude-opus-5-6");
  assert_eq!(notice["served_models"], json!(["claude-opus-4-8"]));
  assert_eq!(notice["reason"], "safeguard refusal (cyber)");
  assert!(notice.get("subagent").is_none());
  let values: Vec<Value> = stored.iter().map(|event| event.to_value()).collect();
  let notice_at =
    values.iter().position(|event| event["type"] == event_types::MODEL_FALLBACK_NOTICE).unwrap();
  let first_substitute = values
    .iter()
    .position(|event| {
      event["type"] == "assistant" && event["message"]["model"] == "claude-opus-4-8"
    })
    .context("the substitute answers in the turn's stream")?;
  assert!(
    notice_at < first_substitute,
    "the notice is stored before the substitute's first message"
  );
  Ok(())
}

/// A manager turn cancelled while its process still runs keeps the fallback notice the live stream already wrote.
#[tokio::test]
#[ignore = "integration"]
async fn a_cancelled_manager_turn_keeps_the_fallback_notice() -> anyhow::Result<()> {
  let temp = tempfile::tempdir()?;
  let home = temp.path().join("home");
  // The stream ends before its `result` event and the process sleeps on, so the turn is live when the cancel lands.
  let events = fallback_events()?;
  let before_result = events.iter().position(|event| event["type"] == "result").unwrap();
  let option = fallback_option(&events[..before_result], "sleep 300\n")?;
  let registry = registry();
  let (cfg, tasks) = config_with_features(&home, Some(option.clone()), Arc::clone(&registry))?;
  let features = &tasks.features;
  let meta = session_meta("synthetic-fallback-cancel-session", "web", "fresh");
  save_session_metadata(features, &registry, &meta)?;
  let unread = Arc::new(Mutex::new(Vec::new()));

  let notice_seen = async {
    tokio::time::timeout(TEST_DEADLINE, async {
      loop {
        let events = features.store.load_chat_events_sync(&meta.id)?;
        if fallback_notices(&events).len() == 1 {
          return anyhow::Ok(());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
      }
    })
    .await
    .context("the fallback notice never reached the store")?
  };
  let (turn_result, shutdown_result) = tokio::join!(
    run_manager_turn_for(
      &tasks.queue,
      cfg,
      &meta,
      callbacks(&tasks, Arc::clone(&unread)),
      option,
      "run-cancelled",
      noop_task_spawn(),
    ),
    async {
      notice_seen.await?;
      tasks.queue.shutdown().await
    }
  );
  shutdown_result?;
  assert!(turn_result.is_err(), "the cancelled turn reports its cancellation");

  let stored = features.store.load_chat_events_sync(&meta.id)?;
  assert_eq!(fallback_notices(&stored).len(), 1, "the cancelled turn keeps its notice: {stored:?}");
  Ok(())
}

/// The cpu weight of a manager turn's session cgroup: raised while a turn with a message of the user runs, and back at
/// the session weight after every way that turn ends.
#[tokio::test]
#[ignore = "integration"]
async fn a_turn_that_answers_the_user_holds_the_raised_cpu_weight_until_it_ends()
-> anyhow::Result<()> {
  use_fake_cgroup_hierarchy();
  let temp = TempDir::new()?;
  let base = temp.path().join("cgroups");
  let slice = agents_slice_dir(&base);
  std::fs::create_dir_all(&slice)?;
  std::fs::write(slice.join("cgroup.subtree_control"), "")?;
  let _base = use_test_cgroup_base_dir(base);
  // Each case: the input's type, the switch, the process's way out, and the weight during and after the turn.
  let cases = [
    ("user", "user", true, "exit 0", "1000", "100"),
    ("failed", "user", true, "exit 1", "1000", "100"),
    ("cancel", "user", true, "exec sleep 30", "1000", "100"),
    ("agent", "agent_message", true, "exit 0", "100", "100"),
    ("trigger", "scheduled_trigger", true, "exit 0", "100", "100"),
    ("report", "child_report", true, "exit 0", "100", "100"),
    ("off", "user", false, "exit 0", "", ""),
  ];
  for (name, event_type, enable_cpu_weight, way_out, during, after) in cases {
    let session_id = format!("{name:-<8}-weight-session");
    let session_id = session_id.as_str();
    let weight_file = session_cgroup_path(&slice, session_id).join(CPU_WEIGHT_FILE_NAME);
    let seen = temp.path().join(format!("{name}-seen"));
    let script = format!(
      "{{ cat '{}'; echo; echo read; }} > '{}'; {way_out}",
      weight_file.display(),
      seen.display()
    );
    let option = backend_option(script);
    let mut cfg = config(&temp.path().join(name), Some(option.clone()));
    cfg.server.session_memory_max_mb = 64;
    cfg.server.enable_session_cpu_weight = enable_cpu_weight;
    cfg.server.enable_session_io_weight = false;
    let registry = registry();
    let (cfg, tasks) = config_with_features_from_config(Arc::new(cfg), Arc::clone(&registry))?;
    let features = &tasks.features;
    let meta = session_meta(session_id, "plain", "fresh");
    save_session_metadata(features, &registry, &meta)?;
    features
      .store
      .persist_and_broadcast(session_id, json!({"type": event_type, "id": name, "content": "hi"}))
      .await?;
    let queue = Arc::clone(&tasks.queue);
    let turn = tokio::spawn(run_turn(
      Arc::clone(&queue),
      cfg,
      meta,
      callbacks(&tasks, Arc::default()),
      name.to_string(),
      option,
    ));
    let read_seen = || std::fs::read_to_string(&seen).unwrap_or_default();
    if name == "cancel" {
      while !read_seen().ends_with("read\n") {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
      }
      queue.shutdown().await?;
      assert!(turn.await?.is_err(), "{name}: a cancelled turn has no result");
    } else {
      turn.await??;
      queue.shutdown().await?;
    }
    assert_eq!(read_seen().replace("read", "").trim(), during, "{name}: during the turn");
    assert_eq!(std::fs::read_to_string(&weight_file)?.trim(), after, "{name}: after the turn");
  }
  Ok(())
}

//! Fixtures shared by the session route tests: a feature context over a temporary home.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::thread::ThreadId;

use anyhow::bail;
use axum::body::{Body, to_bytes};
use axum::http::header::{CONTENT_TYPE, HeaderValue};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use charliebot_core::config::CREDENTIALS_FILENAME;
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::credentials::load_credentials;
use charliebot_core::hot_reload::HotReload;
use charliebot_core::metadata_slot::{MetadataFile, MetadataSlot, SlotField};
use charliebot_core::slot::QuotaBucketKey;
use charliebot_registry::account_usage::{AccountProvider, AccountUsageReading, ProviderAccount, option_bucket};
use charliebot_registry::backend::{
  AgentBackend, BackendFactory, BackendLifecycle, BackendTraits, BackendTypeRegistration, CLAUDE_CONFIG_DIR_ENV, Env,
  LaunchArgs, ResumeStyle,
};
use charliebot_registry::sequence::{
  QuotaFailure, RestoreOutcome, SequenceBinding, SequenceCompletion, SequenceController, SequenceTree,
};
use charliebot_registry::store_hooks;
use charliebot_registry::{FeatureContext, Registry, StartupState};
use charliebot_store::metadata::{SessionMetadata, TaskProfile, UtcDateTime};
use charliebot_store::{ControlGuard, CreateTask, RunRecord, Store, StoreError, StoreResult, TaskCaller};
use charliebot_tasks::completion::TaskCompletion;
use charliebot_tasks::dispatch::{Dispatcher, RunFinishedCompletion};
use charliebot_triggers::triggers::TriggerManager;
use charliebot_usage::{ExtUsageSnapshot, SessionUsage};
use futures_util::future::BoxFuture;
use serde_json::{Map, Value};

struct TestBackendFactory;

struct TestAccountProvider;

impl AccountProvider for TestAccountProvider {
  fn provider_id(&self) -> &'static str {
    "test"
  }

  fn accounts_for_option(
    &self,
    _cfg: &CharlieBotConfig,
    option: &BackendOption,
  ) -> anyhow::Result<Vec<ProviderAccount>> {
    Ok(if option.id == "accounted" {
      vec![ProviderAccount { label: "main".to_string(), config_dir: None }]
    } else {
      Vec::new()
    })
  }

  fn quota_buckets(
    &self,
    _cfg: &CharlieBotConfig,
    option: &BackendOption,
    label: Option<&str>,
  ) -> anyhow::Result<Vec<QuotaBucketKey>> {
    Ok(match label {
      Some(label) => vec![QuotaBucketKey::Account {
        provider: self.provider_id().to_string(),
        account: label.to_string(),
        scope: "*".to_string(),
      }],
      None => option_bucket(option),
    })
  }

  fn read_usage(
    &self,
    _cfg: &CharlieBotConfig,
    _option: &BackendOption,
    _label: &str,
    _now: UtcDateTime,
  ) -> anyhow::Result<Option<AccountUsageReading>> {
    Ok(None)
  }

  fn account_env(&self, _cfg: &CharlieBotConfig, _label: &str) -> anyhow::Result<Env> {
    Ok(Env::from([(CLAUDE_CONFIG_DIR_ENV.to_string(), "/synthetic/account".to_string())]))
  }
}

/// The lifecycle of the `twin` test options, which holds no launch state of its own.
struct TwinLifecycle;

impl BackendLifecycle for TwinLifecycle {}

struct TestSequenceController;

impl SequenceController for TestSequenceController {
  fn sequence_kind(&self) -> &'static str {
    "session_api_test"
  }

  fn redrive<'a>(&'a self, _session_id: &'a str, _tree: &'a dyn SequenceTree) -> BoxFuture<'a, anyhow::Result<()>> {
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
    _run: &'a RunRecord,
    _outcome: Option<&'a str>,
    _tree: &'a dyn SequenceTree,
  ) -> BoxFuture<'a, anyhow::Result<bool>> {
    Box::pin(async { Ok(false) })
  }

  fn reconcile_interrupted<'a>(&'a self, _tree: &'a dyn SequenceTree) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async { Ok(()) })
  }

  fn binding(&self, _session_id: &str) -> Option<Arc<dyn SequenceBinding>> {
    None
  }

  /// A synthetic session whose id starts with `sequence-owned-` belongs to this sequence, as a scheduled task's
  /// session belongs to the cron sequence. Sidebar listings leave it out.
  fn owns_session(&self, meta: &SessionMetadata) -> bool {
    meta.id.starts_with("sequence-owned-")
  }

  fn listing_fields(&self, _session_ids: &[String], _now: UtcDateTime) -> HashMap<String, Map<String, Value>> {
    HashMap::new()
  }
}

impl BackendFactory for TestBackendFactory {
  fn build(
    &self,
    _option: Option<&BackendOption>,
    _cfg: &CharlieBotConfig,
    _launch: LaunchArgs,
  ) -> anyhow::Result<Box<dyn AgentBackend>> {
    bail!("the session API test backend is not launched")
  }
}

fn register_test_backend(registry: &mut Registry) -> Result<(), charliebot_registry::RegistryError> {
  registry.backend_type(BackendTypeRegistration {
    type_name: "synthetic",
    traits: BackendTraits {
      resume: ResumeStyle::CliFlag,
      restart_reattach: false,
      preassigned_session_id: false,
      family_prefix: None,
      manual_compact: false,
      compact_hint: None,
    },
    option_model: |_| Ok(()),
    factory: Arc::new(TestBackendFactory),
    lifecycle: None,
    translate_fallback: false,
  })?;
  registry.account_provider("synthetic", Arc::new(TestAccountProvider))?;
  registry.sequence_controller("session_api_test", Arc::new(TestSequenceController))?;
  registry.backend_type(BackendTypeRegistration {
    type_name: "twin",
    traits: BackendTraits {
      resume: ResumeStyle::CliFlag,
      restart_reattach: false,
      preassigned_session_id: false,
      family_prefix: None,
      manual_compact: false,
      compact_hint: None,
    },
    option_model: |_| Ok(()),
    factory: Arc::new(TestBackendFactory),
    lifecycle: Some(Arc::new(TwinLifecycle)),
    translate_fallback: false,
  })?;
  registry.metadata_slot_with_validator(
    MetadataSlot {
      owner: "session_api_test",
      on: MetadataFile::Session,
      after: None,
      fields: vec![SlotField { name: "test_session_value", default: Value::Null }],
    },
    validate_test_session_fields,
  )
}

fn validate_test_session_fields(values: &mut Map<String, Value>) -> Option<String> {
  values
    .get("test_session_value")
    .is_some_and(|value| !value.is_null() && !value.is_string())
    .then(|| "test_session_value must be a string or null".to_string())
}

/// The process-wide gate over the sidebar state that this crate's tests share.
///
/// The sidebar snapshots, their generation, the poll counters and the two corpus memos of `listing.rs` live for the
/// whole process. Every metadata write and sidebar probe any test makes moves them. A test that compares two
/// reads against one corpus they built only holds while no other test of this binary runs beside it. Each fixture
/// whose tests can move that state therefore holds one gate permit for as long as its feature context lives. The
/// store-backed tests of the crate then run one at a time. A new fixture whose tests write sessions or read the
/// sidebar must hold the gate too, or its test shares its read window with the movers again.
static SIDEBAR_GATE: LazyLock<SidebarGate> = LazyLock::new(SidebarGate::default);

/// The gate itself: one holder at a time, re-entered by a thread that builds a second fixture while it holds one.
#[derive(Default)]
struct SidebarGate {
  holder: Mutex<Option<(ThreadId, usize)>>,
  released: Condvar,
}

impl SidebarGate {
  fn acquire(&'static self) -> SidebarGatePermit {
    let me = std::thread::current().id();
    let mut holder = self.holder.lock().expect("the sidebar gate mutex is not poisoned");
    if matches!(&*holder, Some((thread, _)) if *thread == me) {
      holder.as_mut().expect("the gate records its holder").1 += 1;
    } else {
      while holder.is_some() {
        holder = self.released.wait(holder).expect("the sidebar gate mutex is not poisoned");
      }
      *holder = Some((me, 1));
    }
    SidebarGatePermit { gate: self }
  }
}

/// One held sidebar gate permit. Dropping it lets the next fixture in.
pub(crate) struct SidebarGatePermit {
  gate: &'static SidebarGate,
}

impl Drop for SidebarGatePermit {
  fn drop(&mut self) {
    let mut holder = self.gate.holder.lock().expect("the sidebar gate mutex is not poisoned");
    let (_, depth) = holder.as_mut().expect("the gate records its holder while a permit drops");
    *depth -= 1;
    if *depth == 0 {
      *holder = None;
      self.gate.released.notify_one();
    }
  }
}

/// The sidebar gate permit, held until it drops.
pub(crate) fn hold_sidebar_gate() -> SidebarGatePermit {
  SIDEBAR_GATE.acquire()
}

/// A test home that holds one sidebar gate permit for as long as the test keeps it.
///
/// The permit rides with the home and not with the feature context because the context can leak. The dispatcher
/// hooks a test installs hold it through the startup state, which never lets it go.
pub(crate) struct GatedHome {
  home: tempfile::TempDir,
  _permit: SidebarGatePermit,
}

impl std::ops::Deref for GatedHome {
  type Target = tempfile::TempDir;

  fn deref(&self) -> &tempfile::TempDir {
    &self.home
  }
}

impl GatedHome {
  /// Gate `home` for the test that keeps it.
  pub(crate) fn hold(home: tempfile::TempDir, permit: SidebarGatePermit) -> Self {
    Self { home, _permit: permit }
  }
}

pub(crate) fn feature_context() -> (GatedHome, Arc<FeatureContext>) {
  feature_context_with_config(
    "backends:\n  options:\n    - {id: synthetic-a, label: Synthetic A, type: synthetic, model: model-a}\n    - {id: synthetic-b, label: Synthetic B, type: synthetic, model: model-b}\n  calls:\n    new_session: synthetic-a\n",
  )
}

/// A test home whose `config.yaml` is `config_body`, for the tests that need a section the shared fixture leaves out.
pub(crate) fn feature_context_with_config(config_body: &str) -> (GatedHome, Arc<FeatureContext>) {
  feature_context_with(config_body, false, false)
}

/// A test home with the runtime task slots registered, for the create-validation cases.
pub(crate) fn feature_context_with_tasks(config_body: &str) -> (GatedHome, Arc<FeatureContext>) {
  feature_context_with(config_body, false, true)
}

/// The pool session fixture: `config_body` plus the production `pool_member` slot that `model_pool` registers.
pub(crate) fn feature_context_with_auto(config_body: &str) -> (GatedHome, Arc<FeatureContext>) {
  feature_context_with(config_body, true, false)
}

fn feature_context_with(config_body: &str, auto_backend: bool, task_slots: bool) -> (GatedHome, Arc<FeatureContext>) {
  // This context's tests move the shared sidebar state, so they hold the gate for the context's lifetime.
  let permit = hold_sidebar_gate();
  let home = tempfile::tempdir().expect("temporary home");
  std::fs::write(home.path().join(CREDENTIALS_FILENAME), "charliebot: {}\n").expect("credentials file");
  std::fs::write(home.path().join("config.yaml"), config_body).expect("backend config file");
  let mut registry = Registry::new();
  registry.register_package("session_api_test", register_test_backend).expect("register synthetic backend");
  if auto_backend {
    registry
      .register_package("session_api_test.model_pool", charliebot_agents::model_pool::register)
      .expect("register the pool_member slot");
  }
  if task_slots {
    registry.register_package("runtime.tasks", charliebot_tasks::register).expect("register the task metadata slots");
  }
  let registry = Arc::new(registry);
  let config_value = registry.load_config(home.path()).expect("test config");
  let store = Arc::new(
    Store::new(config_value.clone(), registry.metadata_slots(), store_hooks::store_hooks(Arc::clone(&registry)))
      .expect("test store"),
  );
  let config_registry = Arc::clone(&registry);
  let config_home = home.path().to_path_buf();
  let config = Arc::new(HotReload::new(
    config_value.config_file(),
    "session_api_test_config_reload_failed",
    Box::new(move || config_registry.load_config(&config_home)),
  ));
  let credential_home = home.path().to_path_buf();
  let credentials = Arc::new(HotReload::new(
    home.path().join(CREDENTIALS_FILENAME),
    "session_api_test_credentials_reload_failed",
    Box::new(move || load_credentials(&credential_home)),
  ));
  let startup = Arc::new(StartupState::default());
  let features = Arc::new(FeatureContext { config, credentials, store, registry, startup });
  install_live_state_services(&features);
  (GatedHome::hold(home, permit), features)
}

/// The services a bootstrap payload reads for its live state, registered as the server registers them at startup: the
/// session usage owner, the trigger manager, and an external-usage snapshot that answers the panel's empty body.
fn install_live_state_services(features: &Arc<FeatureContext>) {
  let usage =
    SessionUsage::new(Arc::clone(&features.config), Arc::clone(&features.store), Arc::clone(&features.registry));
  features.startup.insert(usage).expect("one session usage owner per startup");
  features
    .startup
    .insert(Arc::new(TriggerManager::new(Arc::clone(features))))
    .expect("one trigger manager per startup");
  let ext_usage: Arc<dyn ExtUsageSnapshot> = Arc::new(EmptyExtUsage);
  features.startup.insert(ext_usage).expect("one external-usage snapshot per startup");
}

/// The external-usage snapshot of a test home whose panel holds no entry.
struct EmptyExtUsage;

impl ExtUsageSnapshot for EmptyExtUsage {
  fn body(&self, _now: UtcDateTime) -> anyhow::Result<serde_json::Value> {
    Ok(serde_json::json!({"error": "Usage data not yet available"}))
  }
}

/// Completion hooks for the route tests, which never finish a run or a sequence child: any call is a test error.
struct NoCompletion;

impl SequenceCompletion for NoCompletion {
  fn evaluate_automatic_completion<'a>(
    &'a self,
    _session_id: &'a str,
    _run_id: &'a str,
    _summary: Option<&'a str>,
    _result_refs: Option<&'a [String]>,
    _request_id: Option<&'a str>,
  ) -> BoxFuture<'a, StoreResult<(usize, Value)>> {
    Box::pin(async { Err(StoreError::new("unused sequence completion")) })
  }

  fn close_sequence_child<'a>(
    &'a self,
    _session_id: &'a str,
    _request_id: &'a str,
    _outcome: &'a str,
    _evidence: &'a Value,
  ) -> BoxFuture<'a, StoreResult<(usize, Value)>> {
    Box::pin(async { Err(StoreError::new("unused sequence completion")) })
  }

  fn restore_chain<'a>(
    &'a self,
    _session_id: &'a str,
    _request_id: &'a str,
    _reason: &'a str,
  ) -> BoxFuture<'a, StoreResult<Vec<String>>> {
    Box::pin(async { Err(StoreError::new("unused sequence completion")) })
  }

  fn restore_chain_locked<'a>(
    &'a self,
    _guard: &'a ControlGuard,
    _session_id: &'a str,
    _request_id: &'a str,
    _reason: &'a str,
  ) -> BoxFuture<'a, StoreResult<RestoreOutcome>> {
    Box::pin(async { Err(StoreError::new("unused sequence completion")) })
  }

  fn archive_unsuccessful_worker<'a>(
    &'a self,
    _session_id: &'a str,
    _run_id: &'a str,
    _outcome: &'a str,
  ) -> BoxFuture<'a, StoreResult<bool>> {
    Box::pin(async { Err(StoreError::new("unused sequence completion")) })
  }
}

impl RunFinishedCompletion for NoCompletion {
  fn after_run_finished<'a>(&'a self, _session_id: &'a str, _run_id: &'a str) -> BoxFuture<'a, StoreResult<()>> {
    Box::pin(async { Err(StoreError::new("unused run completion")) })
  }
}

pub(crate) fn install_dispatcher(features: &Arc<FeatureContext>) {
  features.startup.insert(TaskCompletion::new(Arc::clone(features))).expect("one completion per startup");
  let dispatcher =
    Dispatcher::new(Arc::clone(&features.store), Arc::clone(features), Arc::new(NoCompletion), Arc::new(NoCompletion));
  features.startup.insert(dispatcher).expect("one dispatcher per startup");
}

pub(crate) async fn create_node(
  store: &Store,
  request_id: &str,
  parent: Option<&str>,
  profile: TaskProfile,
) -> SessionMetadata {
  let request = CreateTask {
    request_id: request_id.to_string(),
    task_parent_id: parent.map(str::to_string),
    profile,
    task: None,
    name: Some(request_id.to_string()),
    backend: Some("synthetic-a".to_string()),
    group: None,
    session_id: None,
  };
  store.create_task(request, TaskCaller::System, Map::new()).await.expect("synthetic task node")
}

pub(crate) fn json_request(body: Value) -> (HeaderMap, Body) {
  let mut headers = HeaderMap::new();
  headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
  (headers, Body::from(body.to_string()))
}

pub(crate) async fn answer(response: Response) -> (StatusCode, Value) {
  let status = response.status();
  let bytes = to_bytes(response.into_body(), usize::MAX).await.expect("response body");
  (status, serde_json::from_slice(&bytes).expect("JSON response"))
}

/// The access key the run-token tests sign with and write into the home's credentials.
pub(crate) const ACCESS_KEY: &str = "synthetic-access-key";

/// A colleague gate that refuses every agent caller's work request, so the route guard alone decides each entry.
pub(crate) struct RefuseAgentWork;

impl charliebot_registry::colleague_gate::ColleagueGate for RefuseAgentWork {
  fn run_read_only<'a>(
    &'a self,
    _features: &'a charliebot_registry::FeatureContext,
    _session_id: &'a str,
    _run_id: &'a str,
  ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> {
    Box::pin(async { false })
  }

  fn refuse_agent_work<'a>(
    &'a self,
    _features: &'a FeatureContext,
    _caller: &'a charliebot_registry::caller::CallerIdentity,
  ) -> futures_util::future::BoxFuture<'a, Option<&'static str>> {
    Box::pin(async { Some("refused: synthetic colleague thread") })
  }
}

/// Writes the access key into the home's credentials, launches run `run_id` of `session_id`, and returns the run token
/// an agent sends for that run.
pub(crate) fn launched_agent_token(
  home: &GatedHome,
  features: &FeatureContext,
  session_id: &str,
  run_id: &str,
) -> String {
  std::fs::write(
    home.path().join(charliebot_core::config::CREDENTIALS_FILENAME),
    format!("charliebot:\n  access_key: {ACCESS_KEY}\n"),
  )
  .expect("credentials file");
  let run_path = features.store.run_metadata_path(session_id, run_id);
  std::fs::create_dir_all(run_path.parent().expect("run directory")).expect("run directory");
  let run = serde_json::json!({"id": run_id, "session_id": session_id, "kind": "manager_turn", "pid": 424242, "pid_start": "1"});
  std::fs::write(&run_path, run.to_string()).expect("launched run record");
  let claims = charliebot_core::run_token::RunTokenClaims {
    session_id: session_id.to_string(),
    run_id: run_id.to_string(),
    agent: "synthetic".to_string(),
  };
  charliebot_core::run_token::sign_run_token(&claims, ACCESS_KEY).expect("run token")
}

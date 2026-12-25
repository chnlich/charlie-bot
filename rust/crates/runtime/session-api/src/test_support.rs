//! Fixtures shared by the session route tests: a feature context over a temporary home.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::thread::ThreadId;

use crate::{Handles, build_handles};
use anyhow::bail;
use axum::body::{Body, to_bytes};
use axum::http::header::{CONTENT_TYPE, HeaderValue};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use charliebot_agents::backend_pool::build_pool;
use charliebot_agents::usage::SessionUsage;
use charliebot_core::config::CREDENTIALS_FILENAME;
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::metadata_slot::{MetadataFile, MetadataSlot, SlotField};
use charliebot_core::slot::QuotaBucketKey;
use charliebot_services::account_usage::{
  AccountProvider, AccountUsageReading, ProviderAccount, option_bucket,
};
use charliebot_services::backend::{
  AgentBackend, BackendFactory, BackendLifecycle, BackendTraits, BackendTypeRegistration,
  CLAUDE_CONFIG_DIR_ENV, Env, LaunchArgs, ResumeStyle,
};
use charliebot_services::listener::ListenerPlatform;
use charliebot_services::sequence::{
  QuotaFailure, SequenceBinding, SequenceController, SequenceTree,
};
use charliebot_services::sidebar::SidebarContribution;
use charliebot_services::{FeatureContext, Late, RuntimeHooks, test_home};
use charliebot_store::metadata::{SessionMetadata, TaskProfile, UtcDateTime};
use charliebot_store::sidebar_state::HAS_WAITING_ITEMS;
use charliebot_store::{CreateTask, RunRecord, Store, TaskCaller};
use charliebot_tasks::task_runtime::TaskRuntime;
use charliebot_triggers::triggers::TriggerManager;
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
    _run: &'a RunRecord,
    _outcome: Option<&'a str>,
    _tree: &'a dyn SequenceTree,
  ) -> BoxFuture<'a, anyhow::Result<bool>> {
    Box::pin(async { Ok(false) })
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

  /// A synthetic session whose id starts with `sequence-owned-` belongs to this sequence, as a scheduled task's
  /// session belongs to the cron sequence. Sidebar listings leave it out.
  fn owns_session(&self, meta: &SessionMetadata) -> bool {
    meta.id.starts_with("sequence-owned-")
  }

  fn listing_fields(
    &self,
    _session_ids: &[String],
    _now: UtcDateTime,
  ) -> HashMap<String, Map<String, Value>> {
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

/// The plan answer the shared fixtures register: the session's `plans.json` as written, or the empty
/// answer when it has none. The artifacts feature's own reader owns the answer's shape; this reader
/// serves the bootstrap wiring.
fn register_test_plan_answer(
  registry: &mut RuntimeHooks,
) -> Result<(), charliebot_services::HookError> {
  registry.plan_answer(charliebot_services::hooks::PlanAnswer {
    read: read_test_plan_answer,
    files: &["plans.json"],
  })
}

/// The file whose presence marks a test session's row as waiting: the source the marker contribution's probe reads.
pub(crate) const WAITING_MARKER: &str = "waiting.marker";

/// A waiting contribution for the search tests. A row whose session directory holds `WAITING_MARKER` is waiting, so a
/// test sets a row's state with one file write, and the probe reads that file as the production contribution reads
/// the session's status and history.
struct MarkerWaiting;

impl SidebarContribution for MarkerWaiting {
  fn watched_files(&self) -> &'static [&'static str] {
    &[WAITING_MARKER]
  }

  fn row_flags(&self, store: &Store, session_id: &str) -> Vec<(&'static str, bool)> {
    let waiting = store.session_dir(session_id).join(WAITING_MARKER).exists();
    vec![(HAS_WAITING_ITEMS, waiting)]
  }
}

/// The plan answer the production wiring registers: the artifacts feature's reader of the session's registry, the
/// reader the `/plans` path and the bootstrap both read through.
fn register_production_plan_answer(
  registry: &mut RuntimeHooks,
) -> Result<(), charliebot_services::HookError> {
  registry.plan_answer(charliebot_services::hooks::PlanAnswer {
    read: charliebot_artifacts::plans::read_plan_answer,
    files: &[charliebot_artifacts::plans::PLANS_FILE],
  })
}

fn read_test_plan_answer(
  session_dir: &std::path::Path,
  _session_id: &str,
) -> anyhow::Result<serde_json::Value> {
  let path = session_dir.join("plans.json");
  match std::fs::read_to_string(&path) {
    Ok(text) => Ok(serde_json::from_str(&text)?),
    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
      Ok(serde_json::json!({"plans": [], "errors": []}))
    }
    Err(error) => Err(anyhow::anyhow!("{}: {error}", path.display())),
  }
}

fn register_test_backend(
  registry: &mut RuntimeHooks,
) -> Result<(), charliebot_services::HookError> {
  registry.backend_type(BackendTypeRegistration {
    type_name: "synthetic",
    traits: BackendTraits {
      resume: ResumeStyle::CliFlag,
      restart_reattach: false,
      preassigned_session_id: false,
      family_prefix: None,
      manual_compact: false,
      compact_hint: None,
      resume_reloads_instructions: true,
      worker_resume_reloads_instructions: false,
      review_image_reads: charliebot_services::backend::ReviewImageReads::ReadTool {
        per_option: true,
      },
    },
    option_model: |_| Ok(()),
    factory: Arc::new(TestBackendFactory),
    lifecycle: None,
    translate_fallback: false,
  })?;
  registry.account_provider("synthetic", Arc::new(TestAccountProvider))?;
  registry.sequence_controller("session_api_test", Arc::new(TestSequenceController))?;
  // The `improve_review` resolution keeps only members whose type has an improve member kind, so the fixture serves
  // one under its real type name.
  registry.backend_type(BackendTypeRegistration {
    type_name: charliebot_core::backend_types::CC_CLAUDE,
    traits: BackendTraits {
      resume: ResumeStyle::CliFlag,
      restart_reattach: false,
      preassigned_session_id: false,
      family_prefix: None,
      manual_compact: false,
      compact_hint: None,
      resume_reloads_instructions: true,
      worker_resume_reloads_instructions: false,
      review_image_reads: charliebot_services::backend::ReviewImageReads::ReadTool {
        per_option: true,
      },
    },
    option_model: |_| Ok(()),
    factory: Arc::new(TestBackendFactory),
    lifecycle: None,
    translate_fallback: false,
  })?;
  registry.backend_type(BackendTypeRegistration {
    type_name: "twin",
    traits: BackendTraits {
      resume: ResumeStyle::CliFlag,
      restart_reattach: false,
      preassigned_session_id: false,
      family_prefix: None,
      manual_compact: false,
      compact_hint: None,
      resume_reloads_instructions: true,
      worker_resume_reloads_instructions: false,
      review_image_reads: charliebot_services::backend::ReviewImageReads::None,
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

pub(crate) fn feature_context() -> (GatedHome, Arc<Handles>) {
  feature_context_with(SHARED_CONFIG, false, false, None, register_test_plan_answer)
}

/// The shared fixture with the artifacts feature's plan reader registered, as production wires it, for the tests whose
/// bootstrap answer carries the plan registry's served shape.
pub(crate) fn feature_context_with_production_plans() -> (GatedHome, Arc<Handles>) {
  feature_context_with(SHARED_CONFIG, false, false, None, register_production_plan_answer)
}

/// The shared fixture with the listener platform `name` registered on its hooks, for the tests that read a listener
/// overlay through a route.
pub(crate) fn feature_context_with_listener(
  name: &'static str,
  platform: Arc<dyn ListenerPlatform>,
) -> (GatedHome, Arc<Handles>) {
  feature_context_with(
    SHARED_CONFIG,
    false,
    false,
    Some((name, platform)),
    register_test_plan_answer,
  )
}

/// The config of the shared fixture: two synthetic backends, with `synthetic-a` the new-session default.
const SHARED_CONFIG: &str = concat!(
  "backends:\n",
  "  options:\n",
  "    - {id: synthetic-a, label: Synthetic A, type: synthetic, model: model-a}\n",
  "    - {id: synthetic-b, label: Synthetic B, type: synthetic, model: model-b}\n",
  "  calls:\n",
  "    new_session: synthetic-a\n",
);

/// A test home whose `config.yaml` is `config_body`, for the tests that need a section the shared fixture leaves out.
pub(crate) fn feature_context_with_config(config_body: &str) -> (GatedHome, Arc<Handles>) {
  feature_context_with(config_body, false, false, None, register_test_plan_answer)
}

/// A test home with the runtime task slots registered, for the create-validation cases.
pub(crate) fn feature_context_with_tasks(config_body: &str) -> (GatedHome, Arc<Handles>) {
  feature_context_with(config_body, false, true, None, register_test_plan_answer)
}

/// The pool session fixture: `config_body` plus the production `pool_member` slot that `model_pool` registers.
pub(crate) fn feature_context_with_auto(config_body: &str) -> (GatedHome, Arc<Handles>) {
  feature_context_with(config_body, true, false, None, register_test_plan_answer)
}

fn feature_context_with(
  config_body: &str,
  auto_backend: bool,
  task_slots: bool,
  listener: Option<(&'static str, Arc<dyn ListenerPlatform>)>,
  plan_answer: fn(&mut RuntimeHooks) -> Result<(), charliebot_services::HookError>,
) -> (GatedHome, Arc<Handles>) {
  // This context's tests move the shared sidebar state, so they hold the gate for the context's lifetime.
  let permit = hold_sidebar_gate();
  let home = tempfile::tempdir().expect("temporary home");
  std::fs::write(home.path().join(CREDENTIALS_FILENAME), "charliebot: {}\n")
    .expect("credentials file");
  std::fs::write(home.path().join("config.yaml"), config_body).expect("backend config file");
  let mut hooks = RuntimeHooks::new();
  if let Some((name, platform)) = listener {
    hooks.listener_platform(name, platform).expect("the listener platform registers once");
  }
  hooks
    .install_package("session_api_test", register_test_backend)
    .expect("register synthetic backend");
  hooks.install_package("session_api_test.plans", plan_answer).expect("register the plan answer");
  hooks
    .sidebar_contribution("session_api_test.waiting", Arc::new(MarkerWaiting))
    .expect("register the marker waiting source");
  if auto_backend {
    hooks
      .install_package("session_api_test.model_pool", charliebot_agents::model_pool::register)
      .expect("register the pool_member slot");
    hooks
      .install_package(
        charliebot_agents::backend_pool::PACKAGE,
        charliebot_agents::backend_pool::register,
      )
      .expect("register the backend pool slots");
  }
  if task_slots {
    hooks
      .install_package("runtime.tasks", |hooks| charliebot_tasks::register(hooks, &Late::default()))
      .expect("register the task metadata slots");
  }
  let features = test_home::features_over(home.path(), Arc::new(hooks));
  (GatedHome::hold(home, permit), handles_over(features))
}

/// The handles over a recovery stack's task objects, for the route tests that drive a stack. The stack's completion
/// keeps the trigger owner it was built with.
pub(crate) fn stack_handles(
  features: &Arc<FeatureContext>,
  tasks: &Arc<TaskRuntime>,
) -> Arc<Handles> {
  let usage = Arc::new(SessionUsage::new(
    Arc::clone(&features.config),
    Arc::clone(&features.store),
    Arc::clone(&features.hooks),
  ));
  let triggers = Arc::new(TriggerManager::new(Arc::clone(features), Arc::clone(&tasks.dispatch)));
  Arc::new(Handles { features: Arc::clone(features), tasks: Arc::clone(tasks), triggers, usage })
}

/// The handles over `features`, built as the server builds them, over the backend pool of the features' home.
pub(crate) fn handles_over(features: Arc<FeatureContext>) -> Arc<Handles> {
  let home = features.config.get().expect("the synthetic config loads").charliebot_home.clone();
  let pool = build_pool(&home, Arc::clone(&features.hooks), false);
  build_handles(features, pool)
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
    task: (profile == TaskProfile::Worker).then(|| charliebot_store::metadata::TaskSpec {
      goal: request_id.to_string(),
      ..Default::default()
    }),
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
  let failure = response
    .extensions()
    .get::<charliebot_compat::responses::Failure>()
    .map(|failure| format!("{}: {}", failure.kind, failure.detail))
    .unwrap_or_default();
  let bytes = to_bytes(response.into_body(), usize::MAX).await.expect("response body");
  let body = serde_json::from_slice(&bytes).unwrap_or_else(|error| {
    panic!(
      "status {status} ({failure}): the body is not JSON ({error}): {}",
      String::from_utf8_lossy(&bytes)
    )
  });
  (status, body)
}

/// The access key the run-token tests sign with and write into the home's credentials.
pub(crate) const ACCESS_KEY: &str = "synthetic-access-key";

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

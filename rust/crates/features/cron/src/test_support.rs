use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use axum::http::StatusCode;
use charliebot_core::config::{
  BackendOption, CONFIG_FILENAME, CharlieBotConfig, ConfigSection, GithubConfig,
  HOST_AUTH_SECTION_KEY, HostAuthConfig, PoolBilling, PoolConfig, PoolMember, SectionError,
  SectionValue, parse_section_value,
};
use charliebot_core::credentials::load_credentials;
use charliebot_core::hot_reload::HotReload;
use charliebot_core::repo_root::RepoRoot;
use charliebot_services::Late;
use charliebot_services::backend::{
  AgentBackend, BackendFactory, BackendTraits, BackendTypeRegistration, Env, LaunchArgs,
  ResumeStyle, ReviewImageReads, Translate, TransportKind,
};
use charliebot_services::hooks::FeatureContext;
use charliebot_services::hooks::HostLogin;
use charliebot_services::hooks::HostRowReaders;
use charliebot_services::host_row::{Finding, HostLoginRow, RowState};
use charliebot_services::test_home::{ConfigLoader, features_with_config_reload};
use charliebot_services::{HookError, RuntimeHooks};
use charliebot_store::CompactValue;
use charliebot_store::metadata::{SessionMetadata, TaskApprover, TaskProfile, TaskSpec};
use charliebot_store::run_records::RunRecord;
use charliebot_store::{CreateTask, TaskCaller};
use charliebot_tasks::task_runtime::TaskRuntime;
use charliebot_tasks::test_support::recovery_support::declared_pools;
use charliebot_tasks::test_support::{served_checkout, task_runtime_over};
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};
use serde_yaml::Mapping;
use tempfile::TempDir;
use tokio::sync::Notify;

use crate::config::{ScheduledTaskConfig, TaskMode};

mod failure_wake;
mod owner_dm;

pub use failure_wake::{HeldExecutor, SCRIPTED_FAILURE_FILE, hold_launches, record_turns};
pub(crate) use owner_dm::{OWNER_DM_FAILS_FILE, owner_dms};

static SLOW_HANDLER_STARTED: OnceLock<Notify> = OnceLock::new();
static SLOW_HANDLER_RELEASE: OnceLock<Notify> = OnceLock::new();
/// The release of `blocking_synthetic_handler`, which no other test waits on.
static BLOCKING_HANDLER_RELEASE: OnceLock<Notify> = OnceLock::new();
static HELD_HANDLER_STARTED: OnceLock<Notify> = OnceLock::new();
static HELD_HANDLER_RELEASE: OnceLock<Notify> = OnceLock::new();
static ABORTED_FIRST_CALLS: AtomicUsize = AtomicUsize::new(0);
static ABORTED_FIRST_STARTED: OnceLock<Notify> = OnceLock::new();
/// The gates of `gated_synthetic_handler`, by the gate name a task passes in its `handler_args`.
static HANDLER_GATES: Mutex<BTreeMap<String, Arc<HandlerGate>>> = Mutex::new(BTreeMap::new());

/// The id of the pool that the Auto-style tests of this crate name.
pub const AUTO_POOL_ID: &str = "auto";
/// The `cc-claude` option of the login-host fixtures. A keyed round runs only on a member kind that the improve launcher
/// accepts, so a keyed task's session must hold this option.
pub const KEYED_BACKEND_ID: &str = "claude";
/// The `gemini` option of the login-host fixtures, a type that no keyed round may run on.
pub const NON_KEYED_BACKEND_ID: &str = "gemini";
/// The `cc-openai-compatible` option of the login-host fixtures: a Claude Code member that reaches its model through this
/// server's proxy route, so no keyed round may run on it.
pub const PROXY_BACKEND_ID: &str = "proxy";

/// The pool `auto` over `members`, each billed as a subscription, in config order.
fn auto_pool(members: &[&str]) -> PoolConfig {
  PoolConfig {
    id: AUTO_POOL_ID.to_string(),
    label: "Auto".to_string(),
    members: members.iter().map(|id| PoolMember { backend: id.to_string() }).collect(),
    visible: true,
  }
}

pub fn feature_context() -> (TempDir, Arc<TaskRuntime>) {
  feature_context_with_extra_backends(&[])
}

/// A feature context whose config holds no backend option: a host with no backend for a new session.
pub fn feature_context_without_backends() -> (TempDir, Arc<TaskRuntime>) {
  feature_context_with_entries(&[], None, &[])
}

pub fn feature_context_with_extra_backends(
  extra_backend_ids: &[&str],
) -> (TempDir, Arc<TaskRuntime>) {
  let entries: Vec<(&str, &str, Mapping)> = std::iter::once("synthetic")
    .chain(extra_backend_ids.iter().copied())
    .map(|id| (id, "synthetic", Mapping::new()))
    .collect();
  feature_context_with_entries(&entries, None, &[])
}

/// A feature context whose `backends.pools` holds the pool `auto` over `members`, each a synthetic
/// backend option in config order.
pub fn feature_context_with_auto(members: &[&str]) -> (TempDir, Arc<TaskRuntime>) {
  feature_context_with_auto_login_hosts(members, &[])
}

/// A feature context whose config names `hosts` as browser-login hosts (`host_auth.browser_logins[].host`), so that a
/// task's `improve_host` may name any of them.
/// The second option is `claude`, a `cc-claude` type: the member kind that a keyed task's session holds (see
/// [`keyed_manager`]). The third is `gemini`, a type no keyed round may run on. The fourth is [`PROXY_BACKEND_ID`].
pub fn feature_context_with_login_hosts(hosts: &[&str]) -> (TempDir, Arc<TaskRuntime>) {
  feature_context_with_entries(
    &[
      ("synthetic", "synthetic", Mapping::new()),
      (KEYED_BACKEND_ID, "cc-claude", Mapping::new()),
      (NON_KEYED_BACKEND_ID, "gemini", Mapping::new()),
      (PROXY_BACKEND_ID, "cc-openai-compatible", Mapping::new()),
    ],
    None,
    hosts,
  )
}

/// [`feature_context_with_auto`] with the browser-login hosts of [`feature_context_with_login_hosts`].
pub fn feature_context_with_auto_login_hosts(
  members: &[&str],
  hosts: &[&str],
) -> (TempDir, Arc<TaskRuntime>) {
  let entries: Vec<(&str, &str, Mapping)> =
    members.iter().map(|id| (*id, "synthetic", Mapping::new())).collect();
  feature_context_with_entries(&entries, Some(auto_pool(members)), hosts)
}

/// A manager session on `auto` that records no member yet, the shape of a bound session before its first turn start.
pub async fn auto_session(
  features: &FeatureContext,
  request_id: &str,
) -> anyhow::Result<SessionMetadata> {
  let session = features
    .store
    .create_task(
      CreateTask {
        request_id: request_id.to_string(),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: None,
        name: Some("Synthetic Auto manager".to_string()),
        backend: Some(AUTO_POOL_ID.to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await?;
  Ok(session)
}

/// A manager session on `auto` whose current member is `member`, the shape a turn start leaves.
pub async fn auto_manager(
  features: &FeatureContext,
  request_id: &str,
  member: &str,
) -> anyhow::Result<SessionMetadata> {
  let session = auto_session(features, request_id).await?;
  features
    .store
    .update_slot_fields(
      &session.id,
      charliebot_agents::model_pool::OWNER,
      Map::from_iter([(
        charliebot_agents::model_pool::POOL_MEMBER_FIELD.to_string(),
        Value::String(member.to_string()),
      )]),
    )
    .await?;
  Ok(session)
}

/// A feature context with one backend option per entry, each `(id, type fields)` of the synthetic type. The declared
/// pool `pool` holds every entry, and the call classes name it. `auto` adds one more pool.
/// A feature context whose repo root is the checkout, so the session templates of the fires resolve.
fn feature_context_with_entries(
  entries: &[(&str, &str, Mapping)],
  auto: Option<PoolConfig>,
  login_hosts: &[&str],
) -> (TempDir, Arc<TaskRuntime>) {
  let home = tempfile::tempdir().expect("temporary cron home");
  let checkout = served_repo_checkout(&home);
  feature_context_at(
    home,
    entries,
    auto,
    login_hosts,
    checkout,
    &DiskFloor::default(),
    GithubConfig::default(),
  )
}

/// A feature context whose repo root is `repo`, for a test that reads templates from a checkout of its own.
pub fn feature_context_with_repo_root(repo: &Path) -> (TempDir, Arc<TaskRuntime>) {
  // The test's own checkout reads an empty turn-end check list, as the served checkout of the real repo does.
  std::fs::create_dir_all(repo.join("hooks")).expect("hooks directory provisions");
  std::fs::write(repo.join("hooks/turn_end.json"), "[]").expect("empty check list writes");
  // The tick reads the repo's default task names, so the checkout holds the defaults file; empty, it names none.
  std::fs::create_dir_all(repo.join("configs")).expect("configs directory provisions");
  std::fs::write(repo.join("configs/cron.default.yaml"), "").expect("empty defaults file writes");
  feature_context_at(
    tempfile::tempdir().expect("temporary cron home"),
    &[("synthetic", "synthetic", Mapping::new())],
    None,
    &[],
    repo.to_path_buf(),
    &DiskFloor::default(),
    GithubConfig::default(),
  )
}

/// A feature context whose config holds the `github` section.
pub fn feature_context_with_github(github: GithubConfig) -> (TempDir, Arc<TaskRuntime>) {
  let home = tempfile::tempdir().expect("temporary cron home");
  let checkout = served_repo_checkout(&home);
  let entries = [("synthetic", "synthetic", Mapping::new())];
  feature_context_at(home, &entries, None, &[], checkout, &DiskFloor::default(), github)
}

/// The disk floor a test feature context serves. The served configuration reads it at each reload, and `set` rewrites
/// the config file so the reload sees the change.
#[derive(Clone, Default)]
pub struct DiskFloor(Arc<AtomicI64>);

impl DiskFloor {
  pub fn new(min_free_disk_gib: i64) -> DiskFloor {
    DiskFloor(Arc::new(AtomicI64::new(min_free_disk_gib)))
  }

  /// Serve `min_free_disk_gib` from now on: a launch after this checks that floor.
  pub fn set(&self, tasks: &TaskRuntime, min_free_disk_gib: i64) -> anyhow::Result<()> {
    self.0.store(min_free_disk_gib, Ordering::SeqCst);
    let config_file = tasks.features.config.get()?.config_file();
    std::fs::write(config_file, format!("server:\n  min_free_disk_gib: {min_free_disk_gib}\n"))?;
    Ok(())
  }

  fn get(&self) -> i64 {
    self.0.load(Ordering::SeqCst)
  }
}

/// A disk floor that refuses every launch: far above any disk, so each queued run waits.
pub const LOW_DISK_FLOOR_GIB: i64 = 1_000_000_000;

/// The synthetic feature context over `home` serving the disk floor `floor`. A restart builds the next server's context
/// this way, over the home of the earlier one.
pub fn feature_context_on_home(home: TempDir, floor: &DiskFloor) -> (TempDir, Arc<TaskRuntime>) {
  let checkout = served_repo_checkout(&home);
  feature_context_at(
    home,
    &[("synthetic", "synthetic", Mapping::new())],
    None,
    &[],
    checkout,
    floor,
    GithubConfig::default(),
  )
}

/// A synthetic feature context whose disk floor is `min_free_disk_gib`, with the handle that changes the floor.
pub fn feature_context_with_disk_floor(
  min_free_disk_gib: i64,
) -> (TempDir, Arc<TaskRuntime>, DiskFloor) {
  let floor = DiskFloor::new(min_free_disk_gib);
  let (home, tasks) =
    feature_context_on_home(tempfile::tempdir().expect("temporary cron home"), &floor);
  (home, tasks, floor)
}

/// The checkout of the real repo that the fixture's runs read, served from `home`: the repo's files, with an empty
/// turn-end check list. The production checks are the server's contributions, which this fixture does not register.
fn served_repo_checkout(home: &TempDir) -> PathBuf {
  served_checkout(&repo_root(), home.path()).expect("served checkout provisions")
}

fn feature_context_at(
  home: TempDir,
  entries: &[(&str, &str, Mapping)],
  auto: Option<PoolConfig>,
  login_hosts: &[&str],
  repo: PathBuf,
  floor: &DiskFloor,
  github: GithubConfig,
) -> (TempDir, Arc<TaskRuntime>) {
  std::fs::create_dir_all(home.path().join("sessions")).expect("session directory provisions");
  std::fs::create_dir_all(home.path().join("config.d/cron.d")).expect("cron directory provisions");
  std::fs::create_dir_all(home.path().join("state")).expect("state directory provisions");
  if !login_hosts.is_empty() {
    std::fs::write(home.path().join(CONFIG_FILENAME), host_auth_config(login_hosts))
      .expect("config file writes");
  }
  let late_tasks = Late::default();
  let mut registry = RuntimeHooks::new();
  registry
    .install_package("features.cron", |hooks| crate::register(hooks, &late_tasks))
    .expect("cron registration");
  registry
    .install_package("test.cron_handlers", register_test_handler)
    .expect("handler registration");
  registry.install_package("test.owner_dm", owner_dm::register).expect("owner DM registration");
  registry
    .install_package("test.cron_backend", register_test_backend)
    .expect("backend registration");
  registry
    .install_package("test.host_auth", register_host_auth_stub)
    .expect("host auth registration");
  registry
    .install_package("features.model_pool", charliebot_agents::model_pool::register)
    .expect("auto backend registration");
  registry
    .install_package(
      charliebot_agents::backend_pool::PACKAGE,
      charliebot_agents::backend_pool::register,
    )
    .expect("backend pool registration");
  charliebot_tasks::test_support::plan_registry::register(&mut registry)
    .expect("the plan registry reader registers");
  let registry = Arc::new(registry);
  let mut cfg = registry.load_config(home.path()).expect("default config loads");
  cfg.paths.worktree_dir = home.path().join("worktrees").display().to_string();
  // A manager turn scans each workspace directory and is refused when one is missing. The default is the `~/workspace` of
  // the host that runs the test, so the fixture names an empty directory of its own.
  let workspace = home.path().join("workspace");
  std::fs::create_dir_all(&workspace).expect("workspace directory provisions");
  cfg.paths.workspace_dirs = vec![workspace.display().to_string()];
  // The synthetic sessions have no metadata; a zero cap starts no session cgroup, so no spawn walks the task-parent
  // chain.
  cfg.server.session_memory_max_mb = 0;
  // A worker launch is held below `server.min_free_disk_gib`. The fixture serves the floor it is given, 0 unless a test
  // asks for one, so the check is off by default: the production default of 10 GiB can exceed a CI runner's free disk.
  cfg.server.min_free_disk_gib = floor.get();
  cfg.github = github;
  for (id, backend_type, type_fields) in entries {
    cfg.backends.options.push(BackendOption {
      id: id.to_string(),
      label: id.to_string(),
      prompt_overlay: None,
      // The members of the Auto fixtures are subscriptions; the other fixtures' options never reach a pool.
      billing: Some(PoolBilling::Subscription),
      model: format!("{id}-model"),
      backend_type: backend_type.to_string(),
      type_fields: type_fields.clone(),
      visible: true,
    });
  }
  let (pools, calls) = declared_pools(entries.iter().map(|(id, _, _)| id.to_string()).collect());
  cfg.backends.pools = pools;
  cfg.backends.calls = calls;
  cfg.backends.pools.extend(auto);
  std::fs::write(cfg.credentials_file(), "charliebot:\n  access_key: synthetic-access-key\n")
    .expect("credentials file writes");
  let credential_home = cfg.charliebot_home.clone();
  let _credentials = Arc::new(HotReload::new(
    cfg.credentials_file(),
    "cron_test_credentials_reload_failed",
    Box::new(move || load_credentials(&credential_home)),
  ));
  let agent_env = charliebot_agents::gh_wrapper::stub_environment(home.path(), "/usr/bin");
  // The served config reads the floor at each reload, so a `DiskFloor::set` reaches the next read of the config.
  let config_value = cfg.clone();
  let served_floor = floor.clone();
  let reload: ConfigLoader = Box::new(move || {
    let mut served = config_value.clone();
    served.server.min_free_disk_gib = served_floor.get();
    Ok(served)
  });
  let features = features_with_config_reload(home.path(), &repo, agent_env, cfg, registry, reload);
  let tasks = task_runtime_over(features);
  late_tasks.set(Arc::clone(&tasks));
  (home, tasks)
}

pub fn repo_root() -> PathBuf {
  Path::new(env!("CARGO_MANIFEST_DIR"))
    .ancestors()
    .nth(4)
    .expect("crate is nested under rust/crates")
    .to_path_buf()
}

/// The checkout at `path` as the server's repo root. The test binary's directory holds no served directory, so the
/// checkout serves every path it names.
pub fn checkout_at(path: &Path) -> RepoRoot {
  RepoRoot::new(Some(path.as_os_str().to_owned())).expect("a test checkout is a valid repo root")
}

fn register_test_handler(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.scheduled_handler("synthetic_handler", |_features, _args| {
    Box::pin(async { Ok("synthetic result".to_string()) })
  })?;
  registry.scheduled_handler("slow_synthetic_handler", slow_synthetic_handler)?;
  registry.scheduled_handler("waiting_synthetic_handler", waiting_synthetic_handler)?;
  registry.scheduled_handler("blocking_synthetic_handler", blocking_synthetic_handler)?;
  registry.scheduled_handler("silent_synthetic_handler", silent_synthetic_handler)?;
  registry.scheduled_handler("aborted_first_synthetic_handler", aborted_first_synthetic_handler)?;
  registry.scheduled_handler("failing_chain_synthetic_handler", failing_chain_synthetic_handler)?;
  registry.scheduled_handler("held_synthetic_handler", held_synthetic_handler)?;
  failure_wake::register(registry)?;
  registry.scheduled_handler("disk_sweep", |_features, _args| {
    Box::pin(async { Ok("synthetic disk sweep result".to_string()) })
  })?;
  registry.scheduled_handler("gated_synthetic_handler", gated_synthetic_handler)?;
  registry.scheduled_handler("panicking_synthetic_handler", panicking_synthetic_handler)
}

/// Hangs on its first fire, so a stop aborts that fire, and returns on each later fire.
fn aborted_first_synthetic_handler(
  _features: Arc<FeatureContext>,
  _args: Map<String, Value>,
) -> BoxFuture<'static, anyhow::Result<String>> {
  Box::pin(async {
    if ABORTED_FIRST_CALLS.fetch_add(1, Ordering::SeqCst) == 0 {
      ABORTED_FIRST_STARTED.get_or_init(Notify::new).notify_one();
      std::future::pending::<()>().await;
    }
    Ok("aborted-first synthetic result".to_string())
  })
}

/// Waits until the first fire of `aborted_first_synthetic_handler` has started.
pub(crate) async fn aborted_first_handler_started() {
  ABORTED_FIRST_STARTED.get_or_init(Notify::new).notified().await;
}

fn held_synthetic_handler(
  _features: Arc<FeatureContext>,
  _args: Map<String, Value>,
) -> BoxFuture<'static, anyhow::Result<String>> {
  Box::pin(async {
    HELD_HANDLER_STARTED.get_or_init(Notify::new).notify_one();
    HELD_HANDLER_RELEASE.get_or_init(Notify::new).notified().await;
    Ok("held synthetic result".to_string())
  })
}

/// Waits until a fire of `held_synthetic_handler` has started.
pub(crate) async fn held_handler_started() {
  HELD_HANDLER_STARTED.get_or_init(Notify::new).notified().await;
}

/// Releases the held `held_synthetic_handler` fire. A release sent before the fire waits keeps a permit.
pub(crate) fn release_held_handler() {
  HELD_HANDLER_RELEASE.get_or_init(Notify::new).notify_one();
}

/// The two signals of one gate: a fire marks `started` and then waits on `release`.
#[derive(Default)]
struct HandlerGate {
  started: Notify,
  release: Notify,
}

fn handler_gate(name: &str) -> Arc<HandlerGate> {
  let mut gates = HANDLER_GATES.lock().expect("handler gates mutex is not poisoned");
  Arc::clone(gates.entry(name.to_string()).or_default())
}

/// Marks its gate's `started` and waits on its gate's `release`. The gate is `handler_args.gate`, so each test holds its
/// own fire and no other test's fire.
fn gated_synthetic_handler(
  _features: Arc<FeatureContext>,
  args: Map<String, Value>,
) -> BoxFuture<'static, anyhow::Result<String>> {
  let gate_name = args
    .get("gate")
    .and_then(Value::as_str)
    .expect("a gated task names its gate in handler_args")
    .to_string();
  Box::pin(async move {
    let gate = handler_gate(&gate_name);
    gate.started.notify_one();
    gate.release.notified().await;
    Ok(format!("gated result {gate_name}"))
  })
}

/// Waits until a fire of the gate `name` has started. A start before the wait keeps its permit.
pub(crate) async fn gated_handler_started(name: &str) {
  handler_gate(name).started.notified().await;
}

/// Releases the fire of the gate `name` that waits, or the next one. A release sent before a fire waits keeps a permit.
pub(crate) fn release_gated_handler(name: &str) {
  handler_gate(name).release.notify_one();
}

/// Panics inside the run, so the run's task ends without an output for a reason no stop explains.
fn panicking_synthetic_handler(
  _features: Arc<FeatureContext>,
  _args: Map<String, Value>,
) -> BoxFuture<'static, anyhow::Result<String>> {
  Box::pin(async { panic!("the panicking synthetic handler") })
}

/// Fails with a cause under a context. The cause names the access key of this fixture's credentials file, so a test
/// reads both the whole chain and its redaction.
fn failing_chain_synthetic_handler(
  _features: Arc<FeatureContext>,
  _args: Map<String, Value>,
) -> BoxFuture<'static, anyhow::Result<String>> {
  Box::pin(async {
    let cause = anyhow::anyhow!("the synthetic store refused the key synthetic-access-key");
    Err(cause.context("capturing run 35f85aba-5ddb-5fde-a290-b7ba5c2ff001"))
  })
}

/// Returns an empty summary when its task passes `silent` in `handler_args`, and fails when it passes none.
fn silent_synthetic_handler(
  _features: Arc<FeatureContext>,
  args: Map<String, Value>,
) -> BoxFuture<'static, anyhow::Result<String>> {
  Box::pin(async move {
    if args.contains_key("silent") {
      Ok(String::new())
    } else {
      Err(anyhow::anyhow!("the silent handler got no handler_args"))
    }
  })
}

fn slow_synthetic_handler(
  _features: Arc<FeatureContext>,
  _args: Map<String, Value>,
) -> BoxFuture<'static, anyhow::Result<String>> {
  Box::pin(async {
    SLOW_HANDLER_STARTED.get_or_init(Notify::new).notify_one();
    SLOW_HANDLER_RELEASE.get_or_init(Notify::new).notified().await;
    Ok("slow synthetic result".to_string())
  })
}

/// Releases the held `slow_synthetic_handler` fire, whose result the test has already inspected. A fire released before
/// it waits keeps a permit, so the call order between the test and the handler does not matter.
pub(crate) fn release_slow_handler() {
  SLOW_HANDLER_RELEASE.get_or_init(Notify::new).notify_one();
}

fn blocking_synthetic_handler(
  _features: Arc<FeatureContext>,
  _args: Map<String, Value>,
) -> BoxFuture<'static, anyhow::Result<String>> {
  Box::pin(async {
    BLOCKING_HANDLER_RELEASE.get_or_init(Notify::new).notified().await;
    Ok("blocking synthetic result".to_string())
  })
}

/// Releases the held `blocking_synthetic_handler` fire. A release before the fire waits keeps a permit.
pub(crate) fn release_blocking_handler() {
  BLOCKING_HANDLER_RELEASE.get_or_init(Notify::new).notify_one();
}

fn waiting_synthetic_handler(
  _features: Arc<FeatureContext>,
  _args: Map<String, Value>,
) -> BoxFuture<'static, anyhow::Result<String>> {
  Box::pin(async {
    SLOW_HANDLER_STARTED.get_or_init(Notify::new).notified().await;
    Ok("waiting synthetic result".to_string())
  })
}

/// The goal of a task whose rounds stay running until the test ends them. The synthetic backend holds a launch that
/// carries this text open with `sleep`; every other launch prints a result and exits.
pub const HELD_ROUND_GOAL: &str = "Synthetic held round\n\n## Expected Outputs\n- (none)";

struct TestBackendFactory;

impl BackendFactory for TestBackendFactory {
  fn build(
    &self,
    _option: Option<&BackendOption>,
    _cfg: &CharlieBotConfig,
    _launch: LaunchArgs,
  ) -> anyhow::Result<Box<dyn AgentBackend>> {
    Ok(Box::new(TestBackend))
  }
}

struct TestBackend;

impl AgentBackend for TestBackend {
  fn instructions_target(&self) -> Option<(&'static str, &'static str)> {
    None
  }

  fn prepare_transport(&mut self, _log_dir: &Path) -> anyhow::Result<()> {
    Ok(())
  }

  fn build_command(&self, prompt: &str) -> anyhow::Result<Vec<String>> {
    if prompt.contains(HELD_ROUND_GOAL) {
      return Ok(vec!["/bin/sh".to_string(), "-c".to_string(), "exec sleep 600".to_string()]);
    }
    Ok(vec![
      "/bin/sh".to_string(),
      "-c".to_string(),
      r#"printf '%s\n' '{"type":"result","subtype":"success","result":"synthetic migration completed"}'"#.to_string(),
    ])
  }

  fn prepare_env(&self, env: Env) -> anyhow::Result<Env> {
    Ok(env)
  }

  fn stdin_prompt(&self, _prompt: &str) -> Option<String> {
    None
  }

  fn translator(&self) -> Box<dyn Translate> {
    Box::new(TestTranslate)
  }

  fn transport(&self) -> TransportKind {
    TransportKind::RawLog
  }
}

struct TestTranslate;

impl Translate for TestTranslate {
  fn translate(&mut self, raw: Value) -> anyhow::Result<Vec<Value>> {
    Ok(vec![raw])
  }
}

fn register_test_backend(registry: &mut RuntimeHooks) -> Result<(), HookError> {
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
      review_image_reads: ReviewImageReads::None,
    },
    option_model: |_| Ok(()),
    factory: Arc::new(TestBackendFactory),
    lifecycle: None,
    translate_fallback: false,
  })?;
  Ok(())
}

/// A `config.yaml` whose `host_auth.browser_logins` holds one login per host, each renewing that host.
fn host_auth_config(hosts: &[&str]) -> String {
  let logins: String = hosts
    .iter()
    .map(|host| {
      format!(
        "    - name: {host}\n      label: {host}\n      host: {host}\n      login_command: [synthetic-login]\n      \
         approval_url_pattern: synthetic\n      readback_command: [synthetic-readback]\n      input_prompt: \
         synthetic-code\n      lifetime_sec: 86400\n"
      )
    })
    .collect();
  format!("host_auth:\n  browser_logins:\n{logins}")
}

/// The host verdicts the stub host readers serve, each with the profile home it belongs to, and each probe the stub
/// ran. Tests set a verdict per home and alias, so parallel tests never share one.
static HOST_VERDICTS: Mutex<Vec<(PathBuf, HostLogin)>> = Mutex::new(Vec::new());
static HOST_PROBES: Mutex<Vec<(PathBuf, String)>> = Mutex::new(Vec::new());

/// One home's stub-host verdict for `login.alias`, replacing the verdict an earlier call set.
pub fn set_host_login(home: &Path, login: HostLogin) {
  let mut verdicts = HOST_VERDICTS.lock().expect("the verdict list is not poisoned");
  verdicts.retain(|(owner, existing)| !(owner == home && existing.alias == login.alias));
  verdicts.push((home.to_path_buf(), login));
}

/// How many times the stub probed `alias` for the profile home.
pub fn host_probe_count(home: &Path, alias: &str) -> usize {
  HOST_PROBES
    .lock()
    .expect("the probe log is not poisoned")
    .iter()
    .filter(|(owner, probed)| owner == home && probed == alias)
    .count()
}

fn register_host_auth_stub(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.config_section(ConfigSection {
    key: HOST_AUTH_SECTION_KEY,
    parse: parse_host_auth,
    dump: dump_host_auth,
  })?;
  registry.host_logins(host_logins_stub)?;
  registry.host_probe(host_probe_stub)?;
  registry.host_rows(HostRowReaders {
    attention: |_| Ok(Vec::new()),
    rows: host_rows_stub,
    check: host_row_check_stub,
    watch_check: host_row_check_stub,
  })
}

/// The stub's login catalog: one row per browser login that the config names, bound to that login's host.
fn host_rows_stub(features: &FeatureContext) -> anyhow::Result<Vec<HostLoginRow>> {
  let cfg = features.config.get()?;
  let Some(value) = cfg.section_value(HOST_AUTH_SECTION_KEY) else { return Ok(Vec::new()) };
  let settings =
    value.downcast_ref::<HostAuthConfig>().expect("host_auth is parsed as HostAuthConfig");
  Ok(
    settings
      .browser_logins
      .iter()
      .map(|login| HostLoginRow {
        name: login.name.clone(),
        label: login.label.clone(),
        alias: login.host.clone(),
        state: RowState::NeedsUser,
        detail: String::new(),
        approved_at: None,
      })
      .collect(),
  )
}

/// The stub row check. The cron tests never check a row, so a call is a test error.
fn host_row_check_stub<'a>(
  _: &'a FeatureContext,
  _: &'a str,
) -> BoxFuture<'a, anyhow::Result<Option<(RowState, Finding)>>> {
  Box::pin(async { anyhow::bail!("the cron tests run no row check") })
}

/// The `host_auth` section as the cron loader reads it: its browser logins name the hosts a task may use.
fn parse_host_auth(raw: &serde_yaml::Value) -> Result<SectionValue, SectionError> {
  let settings: HostAuthConfig = parse_section_value(raw.clone())?;
  Ok(Arc::new(settings))
}

fn dump_host_auth(value: &SectionValue) -> Result<Value, String> {
  let settings = value
    .downcast_ref::<HostAuthConfig>()
    .ok_or("the host_auth section holds an unexpected value")?;
  serde_json::to_value(settings).map_err(|error| error.to_string())
}

fn host_logins_stub(features: &FeatureContext) -> anyhow::Result<Vec<HostLogin>> {
  let home = features.config.get()?.charliebot_home.clone();
  let verdicts = HOST_VERDICTS.lock().expect("the verdict list is not poisoned");
  Ok(verdicts.iter().filter(|(owner, _)| *owner == home).map(|(_, login)| login.clone()).collect())
}

/// The stub's probe answers with the verdict set for the alias. An alias with no verdict is an error, as an alias the
/// ssh config does not name is for the real probe.
fn host_probe_stub<'a>(
  features: &'a FeatureContext,
  alias: &'a str,
) -> BoxFuture<'a, anyhow::Result<HostLogin>> {
  Box::pin(async move {
    let home = features.config.get()?.charliebot_home.clone();
    HOST_PROBES
      .lock()
      .expect("the probe log is not poisoned")
      .push((home.clone(), alias.to_string()));
    let verdicts = HOST_VERDICTS.lock().expect("the verdict list is not poisoned");
    verdicts
      .iter()
      .find(|(owner, login)| *owner == home && login.alias == alias)
      .map(|(_, login)| login.clone())
      .ok_or_else(|| anyhow::anyhow!("no verdict is set for host {alias}"))
  })
}

/// The commit SHA the fake origin's `main` points at.
const FAKE_TIP: &str = "1111111111111111111111111111111111111111";

/// The lock that serializes the tests that spawn git through the core git module. The program override is
/// process-global: a [`FakeGit`] that one test installs takes every other test's git call in the same process. A
/// test that installs a [`FakeGit`], launches a repo-backed run, or calls git holds this lock before its first git
/// call.
pub static GIT_PROGRAM_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A `git` stand-in for the repo-backed cron tests. A `/bin/sh` script records the calls' argv. It answers the
/// calls `prepare_worktree` makes for origin's `main` and a new local branch, plus the delivery cleanup that archives
/// the worktree's files (no untracked file and no tracked change) and removes the worktree. Every other call fails, so
/// the test reports it. The reads that a worktree add makes first (is the branch there, which commit is the start point)
/// are answered without a record. The core git module's `test-hooks` program override routes its git spawns through
/// the script.
pub struct FakeGit {
  dir: TempDir,
}

impl FakeGit {
  /// The installed fake, kept until the returned value drops; the call log starts empty.
  pub fn install() -> Self {
    let dir = tempfile::tempdir().expect("fake git directory is available");
    let calls = dir.path().join("calls");
    std::fs::write(&calls, "").expect("fake git call log is written");
    // The script goes in with `-c`: a git call may still run it after this directory is gone.
    let script = fake_git_script(&calls);
    charliebot_core::git::set_git_program_override("/bin/sh", &["-c", &script, "git"]);
    Self { dir }
  }

  /// The argv of each recorded call, space-joined, in call order.
  pub fn calls(&self) -> Vec<String> {
    let log = std::fs::read_to_string(self.dir.path().join("calls"))
      .expect("fake git call log is readable");
    log.lines().map(str::to_string).collect()
  }
}

impl Drop for FakeGit {
  fn drop(&mut self) {
    charliebot_core::git::clear_git_program_override();
  }
}

fn fake_git_script(calls: &Path) -> String {
  format!(
    r#"# The reads before a worktree add stay out of the call log.
case "$*" in
  "show-ref --verify --quiet refs/heads/"*)
    exit 1 ;;
  "rev-parse --verify --quiet origin/main^{{commit}}")
    echo '{tip}'
    exit 0 ;;
esac
echo "$*" >> '{calls}'
case "$*" in
  "-c protocol.version=0 ls-remote --symref origin")
    printf 'ref: refs/heads/main\tHEAD\n{tip}\tHEAD\n{tip}\trefs/heads/main\n' ;;
  "rev-parse --verify --quiet refs/remotes/origin/main")
    echo '{tip}' ;;
  "worktree add --no-checkout --no-track -b "*)
    mkdir -p "$7/.record" && echo "gitdir: .record" > "$7/.git" && echo ../.git > "$7/.record/gitdir" ;;
  *" reset --hard "* | *" charliebot-post-checkout "*)
    : ;;
  "rev-parse --verify --quiet HEAD^{{commit}}")
    echo '{tip}' ;;
  "ls-files -z --others --exclude-standard" | "ls-files -z --others --ignored --exclude-standard" | \
  "ls-files -z --stage" | "diff --binary HEAD")
    : ;;
  "worktree remove --force "*)
    rm -rf "$4" ;;
  "worktree prune")
    : ;;
  *)
    echo "fake git: unexpected call: $*" >&2
    exit 97 ;;
esac
"#,
    calls = calls.display(),
    tip = FAKE_TIP,
  )
}

pub async fn manager(
  features: &FeatureContext,
  request_id: &str,
) -> anyhow::Result<SessionMetadata> {
  task_manager(features, None, request_id, "synthetic").await
}

/// A manager session on the keyed backend, the shape a session of a task with `improve_host` holds in a login-host
/// fixture.
pub async fn keyed_manager(
  features: &FeatureContext,
  request_id: &str,
) -> anyhow::Result<SessionMetadata> {
  task_manager(features, None, request_id, KEYED_BACKEND_ID).await
}

/// A child manager session on the keyed backend under `parent_id`.
pub async fn keyed_child_manager(
  features: &FeatureContext,
  parent_id: &str,
  request_id: &str,
) -> anyhow::Result<SessionMetadata> {
  task_manager(features, Some(parent_id), request_id, KEYED_BACKEND_ID).await
}

/// A manager session under `parent_id`, the shape a task tree gives a child.
pub async fn child_manager(
  features: &FeatureContext,
  parent_id: &str,
  request_id: &str,
) -> anyhow::Result<SessionMetadata> {
  task_manager(features, Some(parent_id), request_id, "synthetic").await
}

/// One task session archived as the completion owner's archive writes it: one closed fact on the session.
pub async fn archive_task(features: &FeatureContext, session_id: &str) {
  let guard = features.store.control_lock().await;
  let event = charliebot_store::control_events::archived_close_event(
    session_id,
    "synthetic-cron-archive",
    "archived by the user",
    None,
    None,
    None,
    charliebot_store::control_events::ACTOR_USER,
    &[],
    &[],
  );
  features
    .store
    .append_control_fact(&guard, session_id, event)
    .await
    .expect("the archive fact appends");
  drop(guard);
  features.store.invalidate_tree_index();
}

/// The path of one cron task file written under the home's `config.d/cron.d`, where the task loader reads it.
pub fn write_task(home: &Path, name: &str, body: &Value) -> PathBuf {
  let path = home.join("config.d/cron.d").join(format!("{name}.yaml"));
  std::fs::create_dir_all(path.parent().unwrap()).unwrap();
  std::fs::write(&path, crate::yaml::dump(body).unwrap()).unwrap();
  path
}

/// The path of one worker task whose prompt is `HELD_ROUND_GOAL`, written to a prompt file the task points to
/// through `prompt_file`. A cron.d host file may not carry an inline `prompt`, so the loader would isolate it
/// as broken.
pub fn write_prompted_task(home: &Path, name: &str, body: &Value) -> PathBuf {
  let prompt = home.join(format!("{name}-prompt.md"));
  std::fs::write(&prompt, format!("{HELD_ROUND_GOAL}\n")).unwrap();
  let mut body = body.clone();
  body["prompt_file"] = Value::String(prompt.display().to_string());
  write_task(home, name, &body)
}

async fn task_manager(
  features: &FeatureContext,
  parent_id: Option<&str>,
  request_id: &str,
  backend: &str,
) -> anyhow::Result<SessionMetadata> {
  Ok(
    features
      .store
      .create_task(
        CreateTask {
          request_id: request_id.to_string(),
          task_parent_id: parent_id.map(str::to_string),
          profile: TaskProfile::Manager,
          task: Some(TaskSpec {
            goal: "Synthetic cron manager".to_string(),
            repo_path: None,
            base_branch: None,
            task_type: None,
            keep_worktree: false,
            cold_read: None,
            approver: TaskApprover::User,
            improve_host: None,
            needs_images: false,
            force_push_branch: None,
          }),
          name: Some("Synthetic cron manager".to_string()),
          backend: Some(backend.to_string()),
          group: None,
          session_id: None,
        },
        TaskCaller::Operator,
        Map::new(),
      )
      .await?,
  )
}

/// Write the cron.d host file of `task`, with its prompt in a prompt file that the file points to. The file holds the
/// task's fields as the loader reads them back.
pub fn write_task_file(home: &Path, task: &ScheduledTaskConfig) -> PathBuf {
  let mut body = Map::new();
  body.insert("cron".to_string(), Value::String(task.cron.clone()));
  body.insert("timezone".to_string(), Value::String(task.timezone.clone()));
  body.insert("enabled".to_string(), Value::Bool(task.enabled));
  if let Some(session_id) = &task.session_id {
    body.insert("session_id".to_string(), Value::String(session_id.clone()));
  }
  if let Some(repo) = &task.repo {
    body.insert("repo".to_string(), Value::String(repo.clone()));
  }
  if let Some(host) = &task.improve_host {
    body.insert("improve_host".to_string(), Value::String(host.clone()));
  }
  if let Some(mode) = task.mode {
    let mode = match mode {
      TaskMode::Master => "master",
      TaskMode::Worker => "worker",
    };
    body.insert("mode".to_string(), Value::String(mode.to_string()));
  }
  let prompt = home.join(format!("{}-prompt.md", task.name));
  std::fs::write(&prompt, format!("{}\n", task.prompt.as_deref().unwrap_or_default())).unwrap();
  body.insert("prompt_file".to_string(), Value::String(prompt.display().to_string()));
  write_task(home, &task.name, &Value::Object(body))
}

/// Start a round of the task `task_name` in `session_id` through the tasks route, as a bound delegation whose note is
/// `note` (empty for none). Returns the HTTP status and the response body.
pub async fn bound_delegate(
  tasks: &Arc<TaskRuntime>,
  session_id: &str,
  task_name: &str,
  note: &str,
) -> (StatusCode, Value) {
  let body = json!({
    "session_id": session_id,
    "description": note,
    (charliebot_tasks::routes::DELEGATE_BOUND_TASK_FIELD): task_name,
  });
  post_bound_delegation(tasks, body).await
}

/// Post a bound delegation body to the tasks route, as `bound_delegate` does, for a test that adds fields to it.
pub async fn post_bound_delegation(tasks: &Arc<TaskRuntime>, body: Value) -> (StatusCode, Value) {
  use axum::body::Body;
  use axum::http::{Method, Request, header};
  use tower::ServiceExt;
  let body = body.to_string();
  let request = Request::builder()
    .method(Method::POST)
    .uri(charliebot_tasks::routes::DELEGATE_PATH)
    .header(header::AUTHORIZATION, "Bearer synthetic-access-key")
    .header(header::CONTENT_TYPE, "application/json")
    .body(Body::from(body))
    .unwrap();
  let router = charliebot_tasks::routes::routes(tasks);
  let response = router.oneshot(request).await.unwrap();
  let status = response.status();
  let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
  (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

/// The worker leaf and its work run that a bound delegation starts for `task`, whose file is written first. Panics
/// unless the delegation is accepted.
pub async fn bound_round_leaf(
  tasks: &Arc<TaskRuntime>,
  task: &ScheduledTaskConfig,
  note: &str,
) -> (SessionMetadata, RunRecord) {
  let features = &tasks.features;
  let home = features.config.get().unwrap().charliebot_home.clone();
  write_task_file(&home, task);
  let session_id = task.session_id.as_deref().expect("a bound task names its session");
  let (status, body) = bound_delegate(tasks, session_id, &task.name, note).await;
  assert_eq!(status, StatusCode::OK, "{body}");
  let leaf_id = body["session_id"].as_str().expect("the response names the worker").to_string();
  let leaf = features.store.get_session(&leaf_id).await.unwrap().expect("the worker exists");
  let run = features
    .store
    .list_run_records_sync(&leaf_id)
    .unwrap()
    .into_iter()
    .next()
    .expect("the worker has a run");
  (leaf, run)
}

/// Provision the task execution of `tasks`: the access key the bound delegations read, and no dispatch executor, so a
/// launched run stays queued in the test.
pub async fn install_execution(tasks: &TaskRuntime) {
  std::fs::write(
    tasks.features.config.get().unwrap().credentials_file(),
    "charliebot:\n  access_key: synthetic-access-key\n",
  )
  .unwrap();
  tasks.dispatch.set_executor(None);
}

/// The trigger inputs that are pending in `session_id`.
pub(crate) fn pending_inputs(tasks: &Arc<TaskRuntime>, session_id: &str) -> Vec<CompactValue> {
  tasks.dispatch.pending_inputs(session_id).unwrap()
}

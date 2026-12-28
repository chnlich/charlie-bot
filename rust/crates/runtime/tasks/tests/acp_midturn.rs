//! End-to-end ACP mid-turn tests against a scripted POSIX-shell `agy` binary: server restart mid-turn, worker
//! queuing, turn-close timing, error deferral, handshake failure, and usage accounting.
//!
//! The turn futures await the boot pass's launch steps inline, so their layout query
//! overflows the default depth of 128.

// The test futures in this file exceed rustc's default query depth; without the raised limit rustc stops with "queries
// overflow the depth limit".
#![recursion_limit = "256"]

mod process_guard;

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
use charliebot_agents::agent_environment::agent_environment;
use charliebot_agents::backend_types;
use charliebot_agents::cli_base::CliHost;
use charliebot_agents::runner::{AgentRunner, RunRequest};
use charliebot_agents::transport::cgroup::SessionCgroupConfig;
use charliebot_agents::transport::identity;
use charliebot_core::config::{
  BackendOption, BackendsConfig, CallClass, CallTarget, CallsConfig, CharlieBotConfig, PathsConfig,
  PoolConfig, PoolMember, PoolRule, Sections, ServerConfig, TelegramConfig, UiConfig,
};
use charliebot_core::credentials::load_credentials;
use charliebot_core::event_types;
use charliebot_core::hot_reload::HotReload;
use charliebot_core::repo_root::RepoRoot;
use charliebot_services::FeatureContext;
use charliebot_services::backend::{Env, LaunchArgs};
use charliebot_services::templating::Templating;
use charliebot_services::{Late, RuntimeHooks, RuntimeServices, StartupStop};
use charliebot_shell_harness::write_executable;
use charliebot_store::compact::CompactValue;
use charliebot_store::metadata::{SessionMetadata, TaskProfile, TaskSpec, TaskType, UtcDateTime};
use charliebot_store::run_records::{MIDTURN_INPUT_FIFO_NAME, MIDTURN_INPUT_LOG_NAME};
use charliebot_store::{
  AccountLabelKeeper, AnchorFieldReconciler, CreateTask, EmptyRuntimeEventHooks,
  SequenceArchiveHook, SequenceBindingMover, SequenceListingFields, Store, StoreHookFuture,
  StoreHooks, StoreResult, TaskCaller,
};
use charliebot_tasks::dispatch::Dispatcher;
use charliebot_tasks::execution::TaskExecutionAdapter;
use charliebot_tasks::master_queue::MasterQueue;
use charliebot_tasks::recovery::{self, PassCounters};
use charliebot_tasks::session_turn::turn_text;
use charliebot_tasks::test_support::{served_checkout, task_runtime_over};
use process_guard::ProcessGroupGuard;
use serde_json::{Map, Value, json};
use serde_yaml::Mapping;
use tempfile::TempDir;

const TEST_DEADLINE: Duration = Duration::from_secs(10);
const AGY_OPTION_ID: &str = "agy-test";

thread_local! {
  static TEST_HOST: RefCell<Option<CliHost>> = const { RefCell::new(None) };
}

fn register_test_antigravity(reg: &mut RuntimeHooks) -> Result<(), charliebot_services::HookError> {
  let host = TEST_HOST.with(|slot| slot.borrow().clone().expect("TEST_HOST set before register"));
  charliebot_backends::drivers::antigravity::register_with_host(reg, host)
}

#[derive(Default)]
struct TestHooks;

impl AccountLabelKeeper for TestHooks {
  fn record_account_label(
    &self,
    _meta: &mut SessionMetadata,
    _label: Option<&str>,
  ) -> StoreResult<bool> {
    Ok(false)
  }

  fn account_label(&self, _meta: &SessionMetadata) -> Option<String> {
    None
  }
}

impl AnchorFieldReconciler for TestHooks {
  fn reconcile(&self, disk: &SessionMetadata, attempted: &mut SessionMetadata) -> StoreResult<()> {
    attempted.cc_session_id = disk.cc_session_id.clone();
    attempted.cc_session_started_at = disk.cc_session_started_at;
    attempted.native_backend = disk.native_backend.clone();
    Ok(())
  }
}

impl SequenceArchiveHook for TestHooks {
  fn on_archive<'a>(&'a self, _session_id: &'a str) -> StoreHookFuture<'a, ()> {
    Box::pin(async { Ok(()) })
  }
}

impl SequenceBindingMover for TestHooks {
  fn move_bindings<'a>(
    &'a self,
    _source_session_id: &'a str,
    _new_session_id: &'a str,
  ) -> StoreHookFuture<'a, bool> {
    Box::pin(async { Ok(false) })
  }
}

impl SequenceListingFields for TestHooks {
  fn owns_session(&self, _meta: &SessionMetadata) -> bool {
    false
  }

  fn listing_fields(
    &self,
    _session_ids: &[String],
    _now: UtcDateTime,
  ) -> StoreResult<HashMap<String, Map<String, Value>>> {
    Ok(HashMap::new())
  }

  fn sequence_subtree_roots(
    &self,
    _metas: &[Arc<SessionMetadata>],
  ) -> StoreResult<HashMap<String, String>> {
    Ok(HashMap::new())
  }

  fn view_subtree_roots(
    &self,
    _metas: &[Arc<SessionMetadata>],
  ) -> StoreResult<HashMap<String, HashMap<String, String>>> {
    Ok(HashMap::new())
  }
}

fn agy_option(model: &str) -> BackendOption {
  agy_option_with_id(AGY_OPTION_ID, model)
}

fn agy_option_with_id(id: &str, model: &str) -> BackendOption {
  BackendOption {
    id: id.to_string(),
    label: "Antigravity Test".to_string(),
    model: model.to_string(),
    prompt_overlay: None,
    billing: None,
    backend_type: "antigravity".to_string(),
    type_fields: Mapping::new(),
    visible: true,
  }
}

fn test_config(home: &Path, options: Vec<BackendOption>, calls: CallsConfig) -> CharlieBotConfig {
  test_config_with_pools(home, options, calls, Vec::new())
}

fn test_config_with_pools(
  home: &Path,
  options: Vec<BackendOption>,
  calls: CallsConfig,
  pools: Vec<PoolConfig>,
) -> CharlieBotConfig {
  CharlieBotConfig {
    charliebot_home: home.to_path_buf(),
    headless_chrome_bin: "/bin/false".to_string(),
    timezone: "UTC".to_string(),
    server: ServerConfig {
      host: "127.0.0.1".to_string(),
      port: 18651,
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
      worktree_dir: home.join("worktrees").display().to_string(),
      scratch_dir: home.join("scripts").display().to_string(),
    },
    backends: BackendsConfig { entries: Default::default(), routing: None, options, pools, calls },
    ui: UiConfig { home_services: Vec::new(), user_name: None, known_terms: Vec::new() },
    telegram: TelegramConfig { chat_id: None },
    remote_run: charliebot_core::config::RemoteRunConfig::default(),
    github: Default::default(),
    linear: Default::default(),
    accounts: charliebot_core::accounts::AccountsConfig::default(),
    sections: Sections::default(),
  }
}

struct AcpStack {
  _home: Arc<TempDir>,
  _bin_dir: PathBuf,
  _cfg: Arc<CharlieBotConfig>,
  features: Arc<FeatureContext>,
  _adapter: Arc<TaskExecutionAdapter>,
  dispatch: Arc<Dispatcher>,
  queue: Arc<MasterQueue>,
}

impl AcpStack {
  async fn start(home: Arc<TempDir>, bin_dir: PathBuf, script: &str) -> anyhow::Result<Self> {
    fs::create_dir_all(&bin_dir)?;
    let agy_path = bin_dir.join("agy");
    write_executable(&agy_path, script);
    Self::assemble(home, bin_dir).await
  }

  async fn start_with_backends(
    home: Arc<TempDir>,
    bin_dir: PathBuf,
    script: &str,
    options: Vec<BackendOption>,
    calls: CallsConfig,
    pools: Vec<PoolConfig>,
  ) -> anyhow::Result<Self> {
    fs::create_dir_all(&bin_dir)?;
    write_executable(&bin_dir.join("agy"), script);
    Self::assemble_with_backends(home, bin_dir, options, calls, pools).await
  }

  async fn assemble(home: Arc<TempDir>, bin_dir: PathBuf) -> anyhow::Result<Self> {
    let calls = CallsConfig::from_iter([
      (CallClass::NewSession, CallTarget::Backend(AGY_OPTION_ID.to_string())),
      (CallClass::Worker, CallTarget::Backend(AGY_OPTION_ID.to_string())),
    ]);
    Self::assemble_with_backends(
      home,
      bin_dir,
      vec![agy_option("gemini-3.8-flash-low")],
      calls,
      Vec::new(),
    )
    .await
  }

  async fn assemble_with_backends(
    home: Arc<TempDir>,
    bin_dir: PathBuf,
    options: Vec<BackendOption>,
    calls: CallsConfig,
    pools: Vec<PoolConfig>,
  ) -> anyhow::Result<Self> {
    let cfg = Arc::new(test_config_with_pools(home.path(), options, calls, pools));
    let late_tasks = Late::default();
    let mut registry = RuntimeHooks::new();
    charliebot_tasks::test_support::empty_memory::register(&mut registry)
      .expect("the memory entries reader registers");
    charliebot_agents::backend_pool::register(&mut registry)?;
    charliebot_agents::model_pool::register(&mut registry)?;
    let host = CliHost {
      path: format!("{}:/usr/bin:/bin", bin_dir.display()),
      home: home.path().to_path_buf(),
    };
    TEST_HOST.with(|slot| *slot.borrow_mut() = Some(host));
    register_test_antigravity(&mut registry)?;
    let devin_host =
      TEST_HOST.with(|slot| slot.borrow().clone().expect("TEST_HOST set before register"));
    charliebot_backends::drivers::devin::register_with_host(&mut registry, devin_host)?;
    registry.add_page_package(charliebot_backends::drivers::devin::PACKAGE)?;
    registry.add_page_package(charliebot_backends::drivers::antigravity::PACKAGE)?;
    charliebot_web_reply::register(&mut registry)?;
    registry.add_page_package("features.web_reply")?;
    charliebot_tasks::register(&mut registry, &late_tasks)?;
    registry.add_page_package("runtime.tasks")?;
    let registry = Arc::new(registry);
    let hooks = Arc::new(TestHooks);
    let store = Arc::new(Store::new(
      (*cfg).clone(),
      registry.metadata_slots(),
      StoreHooks {
        account_labels: Some(hooks.clone()),
        anchor_reconciler: Some(hooks.clone()),
        sequence_listing: Some(hooks.clone()),
        sequence_archive: Some(hooks.clone()),
        sequence_binding_mover: Some(hooks),
        runtime_events: Some(Arc::new(EmptyRuntimeEventHooks)),
      },
    )?);
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR"))
      .ancestors()
      .nth(4)
      .context("tasks crate manifest has no repository root ancestor")?;
    let served_repo = served_checkout(checkout, &cfg.charliebot_home)?;
    let server_bin_dir = home.path().join("release");
    fs::create_dir_all(&server_bin_dir)?;
    let cli = server_bin_dir.join("charliebot");
    write_executable(&cli, "#!/bin/sh\n");
    let base_env = agent_environment(
      &Env::from([("PATH".to_string(), format!("{}:/usr/bin:/bin", bin_dir.display()))]),
      &server_bin_dir,
      &charliebot_agents::gh_wrapper::dir_under(&served_repo),
      &charliebot_agents::ssh_guard::dir_under(&served_repo),
    )?;
    let templating =
      Arc::new(Templating::new(&served_repo, &served_repo, registry.page_packages(), None));
    let services = RuntimeServices::new(
      Arc::new(RepoRoot::new(Some(served_repo.into_os_string()))?),
      templating,
      Arc::new(base_env),
      StartupStop::default(),
    );
    let cfg_copy = (*cfg).clone();
    let config_reload =
      HotReload::new(cfg.config_file(), "acp_test_cfg", Box::new(move || Ok(cfg_copy.clone())));
    fs::write(cfg.credentials_file(), "charliebot:\n  access_key: test-access-key\n")?;
    let cred_home = cfg.charliebot_home.clone();
    let credentials_reload = HotReload::new(
      cfg.credentials_file(),
      "acp_test_creds",
      Box::new(move || load_credentials(&cred_home)),
    );
    let features = Arc::new(FeatureContext::new(
      Arc::new(config_reload),
      Arc::new(credentials_reload),
      Arc::clone(&store),
      Arc::clone(&registry),
      services,
    ));
    let tasks = task_runtime_over(Arc::clone(&features));
    late_tasks.set(Arc::clone(&tasks));
    Ok(Self {
      _home: home,
      _bin_dir: bin_dir,
      _cfg: cfg,
      features,
      _adapter: Arc::clone(&tasks.adapter),
      dispatch: Arc::clone(&tasks.dispatch),
      queue: Arc::clone(&tasks.queue),
    })
  }

  async fn create_session(
    &self,
    id: &str,
    profile: TaskProfile,
    task: Option<TaskSpec>,
  ) -> anyhow::Result<()> {
    self.create_session_with_backend(id, profile, task, AGY_OPTION_ID).await
  }

  async fn create_session_with_backend(
    &self,
    id: &str,
    profile: TaskProfile,
    task: Option<TaskSpec>,
    backend: &str,
  ) -> anyhow::Result<()> {
    self
      .features
      .store
      .create_task(
        CreateTask {
          request_id: uuid::Uuid::new_v4().to_string(),
          task_parent_id: None,
          profile,
          task,
          name: Some(id.to_string()),
          backend: Some(backend.to_string()),
          group: None,
          session_id: Some(id.to_string()),
        },
        TaskCaller::System,
        Map::new(),
      )
      .await?;
    Ok(())
  }

  async fn send_user(&self, session_id: &str, content: &str) -> anyhow::Result<Value> {
    let event = self
      .features
      .store
      .append_chat_event(
        session_id,
        json!({
          "id": uuid::Uuid::new_v4().to_string(),
          "type": event_types::USER,
          "content": content,
        }),
      )
      .await?;
    let decision = self.dispatch.dispatch_pending(session_id).await?;
    Ok(json!({"event_id": event.get("id").and_then(CompactValue::as_str), "decision": decision}))
  }
}

async fn wait_until<F>(label: &str, mut predicate: F) -> anyhow::Result<()>
where
  F: FnMut() -> anyhow::Result<bool>,
{
  let deadline = Instant::now() + TEST_DEADLINE;
  while Instant::now() < deadline {
    if predicate()? {
      return Ok(());
    }
    tokio::time::sleep(Duration::from_millis(20)).await;
  }
  anyhow::bail!("timed out waiting for {label}")
}

fn chat_events(store: &Store, session_id: &str) -> anyhow::Result<Vec<Value>> {
  Ok(store.load_chat_events_sync(session_id)?.into_iter().map(|event| event.to_value()).collect())
}

async fn release_gate(
  store: &Store,
  session_id: &str,
  run_id: &str,
  state_dir: &Path,
) -> anyhow::Result<()> {
  use tokio::io::AsyncWriteExt;
  fs::write(state_dir.join("finish.gate"), "")?;
  let fifo = store.run_dir(session_id, run_id).join(MIDTURN_INPUT_FIFO_NAME);
  if let Ok(mut writer) = charliebot_agents::transport::spawn::open_fifo_writer(&fifo) {
    let _ = writer.write_all(b"{\"method\":\"test/finish\"}\n").await;
  }
  Ok(())
}

fn dump_state(store: &Store, session_id: &str, run_id: &str, state_dir: &Path) -> String {
  let run_dir = store.run_dir(session_id, run_id);
  let events = chat_events(store, session_id).unwrap_or_default();
  let run = store.read_run_sync(session_id, run_id).ok().flatten();
  let input_log = fs::read_to_string(run_dir.join(MIDTURN_INPUT_LOG_NAME)).unwrap_or_default();
  let reqs = fs::read_to_string(state_dir.join("requests.log")).unwrap_or_default();
  let raw = fs::read_to_string(run_dir.join(charliebot_store::run_records::RAW_LOG_NAME))
    .unwrap_or_default();
  let err = fs::read_to_string(run_dir.join(charliebot_store::run_records::STDERR_LOG_NAME))
    .unwrap_or_default();
  let run_events = fs::read_to_string(run_dir.join(charliebot_store::run_records::RUN_EVENTS_NAME))
    .unwrap_or_default();
  format!(
    "run={run:?}\nreqs={reqs:?}\ninput_log={input_log:?}\nraw={raw:?}\nstderr={err:?}\nrun_events={run_events:?}\nevents={events:?}"
  )
}

/// Scripted `agy` ACP server supporting `initialize`, `session/new`, `session/set_model`, and `session/prompt`.
///
/// Logs each received `session/prompt` request id to `$LOG`, records marker files per prompt (`prompt.<id>`), answers
/// `id=5` with an error when `$REJECT` exists, and holds final answers until `$GATE` exists. Once all prompts are
/// answered, it blocks on `sleep` until stopped by CharlieBot (simulating `O_RDWR` FIFO survival).
fn scripted_acp_script(state_dir: &Path) -> String {
  format!(
    r#"#!/bin/sh
set -u
STATE='{state}'
GATE="$STATE/finish.gate"
LOG="$STATE/requests.log"
REJECT="$STATE/reject_id5"
pending=""
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  method=$(printf '%s' "$line" | sed -n 's/.*"method":"\([^"]*\)".*/\1/p')
  case "$method" in
    initialize)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":1}}}}\n' "$id"
      ;;
    session/new|session/load)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"acp-sess-1"}}}}\n' "$id"
      ;;
    session/set_model)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
      ;;
    session/prompt)
      printf '%s\n' "$id" >> "$LOG"
      : > "$STATE/prompt.$id"
      if [ "$id" = "5" ] && [ -e "$REJECT" ]; then
        printf '{{"jsonrpc":"2.0","id":5,"error":{{"code":-32000,"message":"midturn rejected"}}}}\n'
        break
      fi
      if [ -n "$pending" ]; then
        printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"end_turn","usage":{{"inputTokens":10,"outputTokens":5,"cachedReadTokens":0,"cachedWriteTokens":0,"thoughtTokens":2,"totalTokens":15}}}}}}\n' "$pending"
      fi
      pending="$id"
      if [ -e "$GATE" ]; then
        printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"acp-sess-1","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"done"}}}}}}}}\n'
        printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"end_turn","usage":{{"inputTokens":20,"outputTokens":12,"cachedReadTokens":4,"cachedWriteTokens":0,"thoughtTokens":7,"totalTokens":36}}}}}}\n' "$pending"
        pending=""
      fi
      ;;
    test/finish)
      if [ -e "$GATE" ] && [ -n "$pending" ]; then
        printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"acp-sess-1","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"done"}}}}}}}}\n'
        printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"end_turn","usage":{{"inputTokens":20,"outputTokens":12,"cachedReadTokens":4,"cachedWriteTokens":0,"thoughtTokens":7,"totalTokens":36}}}}}}\n' "$pending"
        pending=""
      fi
      ;;
  esac
done
while [ ! -e "$GATE" ]; do
  sleep 0.02
done
if [ -n "$pending" ]; then
  printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"acp-sess-1","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"done"}}}}}}}}\n'
  printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"end_turn","usage":{{"inputTokens":20,"outputTokens":12,"cachedReadTokens":4,"cachedWriteTokens":0,"thoughtTokens":7,"totalTokens":36}}}}}}\n' "$pending"
fi
while :; do
  sleep 1
done
"#,
    state = state_dir.display()
  )
}

/// An ACP server that refuses model selection for the first `fail_attempts` processes, before later requests succeed.
fn catalog_retry_acp_script(
  state_dir: &Path,
  fail_attempts: usize,
  catalog_on_failure: bool,
  prompt_fail_attempts: usize,
) -> String {
  r#"#!/bin/sh
set -u
STATE='STATE_DIR'
COUNT="$STATE/process-count"
if [ -f "$COUNT" ]; then attempt=$(cat "$COUNT"); else attempt=0; fi
attempt=$((attempt + 1))
printf '%s\n' "$attempt" > "$COUNT"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  method=$(printf '%s' "$line" | sed -n 's/.*"method":"\([^"]*\)".*/\1/p')
  case "$method" in
    initialize)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1}}\n' "$id"
      ;;
    session/new|session/load)
      if [ "$attempt" -le FAIL_ATTEMPTS ] && [ CATALOG_ON_FAILURE -eq 0 ]; then
        printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"catalog-session"}}\n' "$id"
      else
        printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"catalog-session","models":{"availableModels":[{"modelId":"gemini-3.8-flash-low"}]}}}\n' "$id"
      fi
      ;;
    session/set_model)
      if [ "$attempt" -le FAIL_ATTEMPTS ]; then
        printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32602,"message":"Unknown model ID: gemini-3.8-flash-low"}}\n' "$id"
        exit 1
      fi
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
      ;;
    session/prompt)
      printf '%s\n' "$line" >> "$STATE/prompts"
      if [ "$attempt" -le PROMPT_FAIL_ATTEMPTS ]; then
        printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32000,"message":"Bad Gateway"}}\n' "$id"
        exit 1
      fi
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"catalog-session","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"catalog retry succeeded"}}}}\n'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn","usage":{"inputTokens":1,"outputTokens":1,"cachedReadTokens":0,"cachedWriteTokens":0,"thoughtTokens":0,"totalTokens":2}}}\n' "$id"
      exit 0
      ;;
  esac
done
"#
  .replace("STATE_DIR", &state_dir.display().to_string())
  .replace("PROMPT_FAIL_ATTEMPTS", &prompt_fail_attempts.to_string())
  .replace("FAIL_ATTEMPTS", &fail_attempts.to_string())
  .replace("CATALOG_ON_FAILURE", if catalog_on_failure { "1" } else { "0" })
}

async fn manager_catalog_retry_run(
  fail_attempts: usize,
  catalog_on_failure: bool,
) -> anyhow::Result<(AcpStack, String, String, PathBuf)> {
  let home = Arc::new(tempfile::tempdir()?);
  let state_dir = home.path().join("catalog-retry-state");
  fs::create_dir_all(&state_dir)?;
  let stack = AcpStack::start(
    Arc::clone(&home),
    home.path().join("bin"),
    &catalog_retry_acp_script(&state_dir, fail_attempts, catalog_on_failure, 0),
  )
  .await?;
  let session_id = "agy-catalog-manager".to_string();
  stack.create_session(&session_id, TaskProfile::Manager, None).await?;
  let input = stack.send_user(&session_id, "Run after catalog startup").await?;
  let run_id =
    input["decision"]["run_id"].as_str().context("manager decision has a run id")?.to_string();
  wait_until("manager catalog retry run to finish", || {
    Ok(stack.features.store.run_has_terminal_outcome(&session_id, &run_id)?)
  })
  .await
  .with_context(|| dump_state(&stack.features.store, &session_id, &run_id, &state_dir))?;
  Ok((stack, session_id, run_id, state_dir))
}

#[tokio::test(start_paused = true)]
#[ignore = "integration"]
async fn an_agy_manager_retries_an_unknown_model_after_empty_catalog_startup() -> anyhow::Result<()>
{
  let (stack, session, run, state) = manager_catalog_retry_run(1, false).await?;
  let events = chat_events(&stack.features.store, &session)?;
  let retry_notices = events
    .iter()
    .filter(|event| {
      event["type"] == event_types::SYSTEM && event["subtype"] == event_types::COMMAND_PROGRESS
    })
    .count();
  assert_eq!(retry_notices, 1);
  assert!(!events.iter().any(|event| event["type"] == event_types::ASSISTANT_ERROR));
  assert_eq!(fs::read_to_string(state.join("process-count"))?.trim(), "2");
  assert!(stack.features.store.read_run_sync(&session, &run)?.unwrap().exit_code == Some(0));
  stack.queue.shutdown().await?;
  Ok(())
}

#[tokio::test(start_paused = true)]
#[ignore = "integration"]
async fn an_agy_manager_surfaces_the_catalog_error_after_four_attempts() -> anyhow::Result<()> {
  let (stack, session, _run, state) = manager_catalog_retry_run(4, false).await?;
  let events = chat_events(&stack.features.store, &session)?;
  let retry_notices = events
    .iter()
    .filter(|event| {
      event["type"] == event_types::SYSTEM && event["subtype"] == event_types::COMMAND_PROGRESS
    })
    .count();
  let error = events
    .iter()
    .find(|event| event["type"] == event_types::ASSISTANT_ERROR)
    .context("exhausted startup retries surface an error")?;
  assert_eq!(retry_notices, 3);
  assert!(error["content"].as_str().unwrap().contains("startup model catalog did not load"));
  assert_eq!(fs::read_to_string(state.join("process-count"))?.trim(), "4");
  stack.queue.shutdown().await?;
  Ok(())
}

#[tokio::test(start_paused = true)]
#[ignore = "integration"]
async fn an_agy_manager_does_not_retry_a_model_refused_with_a_loaded_catalog() -> anyhow::Result<()>
{
  let (stack, session, _run, state) = manager_catalog_retry_run(1, true).await?;
  let events = chat_events(&stack.features.store, &session)?;
  assert!(!events.iter().any(|event| event["type"] == event_types::SYSTEM
    && event["subtype"] == event_types::COMMAND_PROGRESS));
  assert!(events.iter().any(|event| event["type"] == event_types::ASSISTANT_ERROR));
  assert_eq!(fs::read_to_string(state.join("process-count"))?.trim(), "1");
  stack.queue.shutdown().await?;
  Ok(())
}

/// A manager on a two-member pool, woken by a scheduled trigger, whose first `catalog_fails` processes fail the
/// handshake on an unloaded model catalog and whose first `prompt_fails` processes answer the prompt with a Bad
/// Gateway. A temporary failure records no member out, so the pool switches nothing and the turn reruns itself.
async fn assert_pool_manager_reruns_a_trigger_wake(
  catalog_fails: usize,
  prompt_fails: usize,
  error_text: &str,
) -> anyhow::Result<()> {
  const MODEL: &str = "synthetic-model-high";
  const WAKE: &str = "synthetic trigger wake";
  let failures = catalog_fails + prompt_fails;
  let succeeds = failures <= 3;
  let home = Arc::new(tempfile::tempdir()?);
  let state_dir = home.path().join("catalog-retry-state");
  fs::create_dir_all(&state_dir)?;
  let pool = PoolConfig {
    fallback: Vec::new(),
    id: "pool-a".to_string(),
    label: "Pool A".to_string(),
    rule: PoolRule::Priority,
    members: vec![
      PoolMember { backend: AGY_OPTION_ID.to_string() },
      PoolMember { backend: "agy-test-next".to_string() },
    ],
    visible: true,
  };
  let stack = AcpStack::start_with_backends(
    Arc::clone(&home),
    home.path().join("bin"),
    &catalog_retry_acp_script(&state_dir, catalog_fails, false, prompt_fails)
      .replace("gemini-3.8-flash-low", MODEL),
    vec![agy_option_with_id(AGY_OPTION_ID, MODEL), agy_option_with_id("agy-test-next", MODEL)],
    CallsConfig::from_iter([(CallClass::NewSession, CallTarget::Backend("pool-a".to_string()))]),
    vec![pool],
  )
  .await?;
  let session = "agy-pool-manager";
  stack.create_session_with_backend(session, TaskProfile::Manager, None, "pool-a").await?;
  stack
    .dispatch
    .admit_input(session, event_types::SCHEDULED_TRIGGER, WAKE, "system", json!({}))
    .await?;
  stack.dispatch.dispatch_pending(session).await?;
  wait_until("pool manager turn to finish", || {
    let runs = stack.features.store.list_run_records_sync(session)?;
    Ok(runs.len() == 1 && runs.iter().all(|run| run.exit_code.is_some()))
  })
  .await?;

  let events = chat_events(&stack.features.store, session)?;
  let notices = events
    .iter()
    .filter(|event| {
      event["type"] == event_types::SYSTEM && event["subtype"] == event_types::COMMAND_PROGRESS
    })
    .count();
  assert_eq!(notices, failures.min(3));
  let attempts = failures.min(3) + 1;
  assert_eq!(fs::read_to_string(state_dir.join("process-count"))?.trim(), attempts.to_string());
  let error = events.iter().find(|event| event["type"] == event_types::ASSISTANT_ERROR);
  if succeeds {
    assert!(error.is_none(), "{error:?}");
  } else {
    let content = error.context("the spent retries surface an error")?["content"].to_string();
    assert!(content.contains(error_text), "{content}");
    assert!(content.contains("automatic retries ran out"), "{content}");
  }
  if succeeds || prompt_fails > 0 {
    let prompts = fs::read_to_string(state_dir.join("prompts"))?;
    assert_eq!(prompts.lines().count(), attempts - catalog_fails.min(attempts));
    assert!(prompts.lines().all(|prompt| prompt.contains(WAKE)), "{prompts}");
  }
  stack.queue.shutdown().await?;
  Ok(())
}

#[tokio::test(start_paused = true)]
#[ignore = "integration"]
async fn an_agy_pool_manager_reruns_a_trigger_wake_after_a_catalog_failure() -> anyhow::Result<()> {
  assert_pool_manager_reruns_a_trigger_wake(1, 0, "").await
}

#[tokio::test(start_paused = true)]
#[ignore = "integration"]
async fn an_agy_pool_manager_reruns_a_trigger_wake_after_a_bad_gateway() -> anyhow::Result<()> {
  assert_pool_manager_reruns_a_trigger_wake(0, 1, "").await
}

#[tokio::test(start_paused = true)]
#[ignore = "integration"]
async fn an_agy_pool_manager_reports_spent_retries_of_a_catalog_failure() -> anyhow::Result<()> {
  assert_pool_manager_reruns_a_trigger_wake(4, 0, "startup model catalog did not load").await
}

#[tokio::test(start_paused = true)]
#[ignore = "integration"]
async fn an_agy_pool_manager_reports_spent_retries_of_a_bad_gateway() -> anyhow::Result<()> {
  assert_pool_manager_reruns_a_trigger_wake(0, 4, "Bad Gateway").await
}

#[tokio::test(start_paused = true)]
#[ignore = "integration"]
async fn an_agy_worker_retries_an_unknown_model_after_empty_catalog_startup() -> anyhow::Result<()>
{
  let home = Arc::new(tempfile::tempdir()?);
  let state_dir = home.path().join("catalog-retry-state");
  fs::create_dir_all(&state_dir)?;
  let stack = AcpStack::start(
    Arc::clone(&home),
    home.path().join("bin"),
    &catalog_retry_acp_script(&state_dir, 1, false, 0),
  )
  .await?;
  let session = "agy-catalog-worker";
  let task = TaskSpec {
    goal: "Retry worker startup".to_string(),
    task_type: Some(TaskType::ScriptRun),
    ..TaskSpec::default()
  };
  stack.create_session(session, TaskProfile::Worker, Some(task)).await?;
  let input = stack.send_user(session, "Run the worker").await?;
  let run =
    input["decision"]["run_id"].as_str().context("worker decision has a run id")?.to_string();
  wait_until("worker catalog retry run to finish", || {
    Ok(stack.features.store.run_has_terminal_outcome(session, &run)?)
  })
  .await?;
  assert_eq!(fs::read_to_string(state_dir.join("process-count"))?.trim(), "2");
  assert_eq!(stack.features.store.read_run_sync(session, &run)?.unwrap().exit_code, Some(0));
  stack.queue.shutdown().await?;
  Ok(())
}

#[tokio::test(start_paused = true)]
#[ignore = "integration"]
async fn an_agy_worker_fails_over_after_catalog_startup_failure() -> anyhow::Result<()> {
  let home = Arc::new(tempfile::tempdir()?);
  let state_dir = home.path().join("catalog-retry-state");
  fs::create_dir_all(&state_dir)?;
  let first = AGY_OPTION_ID;
  let second = "agy-test-next";
  let pool_id = "agy-test-pool";
  let pool = PoolConfig {
    fallback: Vec::new(),
    id: pool_id.to_string(),
    label: "Antigravity test pool".to_string(),
    rule: PoolRule::Rotate,
    members: vec![
      PoolMember { backend: first.to_string() },
      PoolMember { backend: second.to_string() },
    ],
    visible: true,
  };
  let calls = CallsConfig::from_iter([
    (CallClass::NewSession, CallTarget::Backend(pool_id.to_string())),
    (CallClass::Worker, CallTarget::Backend(pool_id.to_string())),
  ]);
  let stack = AcpStack::start_with_backends(
    Arc::clone(&home),
    home.path().join("bin"),
    &catalog_retry_acp_script(&state_dir, 1, false, 0),
    vec![
      agy_option_with_id(first, "gemini-3.8-flash-low"),
      agy_option_with_id(second, "gemini-3.8-flash-low"),
    ],
    calls,
    vec![pool],
  )
  .await?;
  let session = "agy-catalog-pool-worker";
  let task = TaskSpec {
    goal: "Fail over worker startup".to_string(),
    task_type: Some(TaskType::ScriptRun),
    ..TaskSpec::default()
  };
  stack.create_session_with_backend(session, TaskProfile::Worker, Some(task), pool_id).await?;
  let input = stack.send_user(session, "Run the pooled worker").await?;
  let first_run =
    input["decision"]["run_id"].as_str().context("worker decision has a run id")?.to_string();
  wait_until("worker catalog failover to finish", || {
    let runs = stack.features.store.list_run_records_sync(session)?;
    Ok(runs.len() == 2 && runs.iter().all(|run| run.exit_code.is_some()))
  })
  .await?;
  let runs = stack.features.store.list_run_records_sync(session)?;
  assert_eq!(runs[0].id, first_run);
  assert_eq!(runs[0].backend.as_deref(), Some(first));
  assert_ne!(runs[0].exit_code, Some(0));
  assert_eq!(runs[1].backend.as_deref(), Some(second));
  assert_eq!(runs[1].exit_code, Some(0));
  assert_eq!(fs::read_to_string(state_dir.join("process-count"))?.trim(), "2");
  stack.queue.shutdown().await?;
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn acp_manager_restart_midturn_delivers_before_and_after_restart_once() -> anyhow::Result<()>
{
  let guard = ProcessGroupGuard::new();
  let home = Arc::new(tempfile::tempdir()?);
  let state_dir = home.path().join("acp-state");
  fs::create_dir_all(&state_dir)?;
  let bin_dir = home.path().join("bin");
  let stack =
    AcpStack::start(Arc::clone(&home), bin_dir.clone(), &scripted_acp_script(&state_dir)).await?;
  let session_id = "acp-restart-mgr";
  stack.create_session(session_id, TaskProfile::Manager, None).await?;

  let first = stack.send_user(session_id, "Start turn").await?;
  assert_eq!(first["decision"]["launch"], json!(true));
  let run_id = first["decision"]["run_id"].as_str().unwrap().to_string();

  wait_until("initial prompt 4 reached agy", || Ok(state_dir.join("prompt.4").exists()))
    .await
    .with_context(|| dump_state(&stack.features.store, session_id, &run_id, &state_dir))?;
  let run = stack.features.store.read_run_sync(session_id, &run_id)?.context("run recorded")?;
  let pid = run.pid.context("run recorded pid")?;
  let pid_start = run.pid_start.clone().context("run recorded pid_start")?;
  guard.track(pid);

  // Mid-turn message before restart (`id=5`).
  let m2 = stack.send_user(session_id, "Midturn before restart").await?;
  assert_eq!(m2["decision"]["launch"], json!(false));
  let m2_id = m2["event_id"].as_str().unwrap().to_string();
  wait_until("prompt 5 reached agy", || Ok(state_dir.join("prompt.5").exists()))
    .await
    .with_context(|| {
      format!("m2={m2}\n{}", dump_state(&stack.features.store, session_id, &run_id, &state_dir))
    })?;
  wait_until("m2 input_delivered persisted", || {
    Ok(chat_events(&stack.features.store, session_id)?.iter().any(|event| {
      event["type"] == event_types::INPUT_DELIVERED && event[event_types::INPUT_EVENT_ID] == m2_id
    }))
  })
  .await?;

  // Simulate server shutdown (`let_go`) keeping the agy process alive on its O_RDWR FIFO.
  recovery::let_go_step(Arc::clone(&stack._adapter)).await?;
  stack.queue.shutdown().await?;
  drop(stack);
  let stat = identity::read_pid_stat(pid).context("agy survived shutdown")?;
  assert_eq!(stat.pid_start, pid_start);
  assert!(!stat.has_ended());

  // Boot server 2 on the same home and reattach.
  let stack2 = AcpStack::assemble(Arc::clone(&home), bin_dir).await?;
  let mut counters = PassCounters::default();
  recovery::reconcile_node(&stack2.features, &stack2._adapter, session_id, &mut counters, None)
    .await?;
  assert_eq!(counters.resumed, 1, "reattach resumed the live ACP turn: {counters:?}");

  // Send a post-restart mid-turn message (`id=6`); retry dispatch until `resume_cc` binds `DeliveryState`.
  let m3 = stack2.send_user(session_id, "Midturn after restart").await?;
  assert_eq!(m3["decision"]["launch"], json!(false));
  let m3_id = m3["event_id"].as_str().unwrap().to_string();
  let deadline = Instant::now() + TEST_DEADLINE;
  while !state_dir.join("prompt.6").exists() && Instant::now() < deadline {
    let _ = stack2.dispatch.dispatch_pending(session_id).await?;
    tokio::time::sleep(Duration::from_millis(25)).await;
  }
  assert!(
    state_dir.join("prompt.6").exists(),
    "post-restart prompt 6 reached agy over reopened FIFO"
  );
  wait_until("m3 input_delivered persisted", || {
    Ok(chat_events(&stack2.features.store, session_id)?.iter().any(|event| {
      event["type"] == event_types::INPUT_DELIVERED && event[event_types::INPUT_EVENT_ID] == m3_id
    }))
  })
  .await?;

  // Release finish gate -> agy emits final answer and response 6, then server stops agy cleanly.
  release_gate(&stack2.features.store, session_id, &run_id, &state_dir).await?;
  wait_until("resumed run finished successfully", || {
    let events = chat_events(&stack2.features.store, session_id)?;
    Ok(
      events
        .iter()
        .any(|event| event["type"] == event_types::RUN_FINISHED && event["run_id"] == run_id),
    )
  })
  .await?;
  wait_until("agy process exited within grace period", || {
    Ok(identity::read_pid_stat(pid).is_none_or(|s| s.pid_start != pid_start || s.has_ended()))
  })
  .await?;

  let runs = stack2.features.store.list_run_records_sync(session_id)?;
  assert_eq!(runs.len(), 1, "no second turn launched: {runs:?}");
  assert_eq!(runs[0].exit_code, Some(0));

  let events = chat_events(&stack2.features.store, session_id)?;
  let m2_delivered = events
    .iter()
    .filter(|e| {
      e["type"] == event_types::INPUT_DELIVERED && e[event_types::INPUT_EVENT_ID] == m2_id
    })
    .count();
  let m3_delivered = events
    .iter()
    .filter(|e| {
      e["type"] == event_types::INPUT_DELIVERED && e[event_types::INPUT_EVENT_ID] == m3_id
    })
    .count();
  assert_eq!(m2_delivered, 1, "m2 delivered once");
  assert_eq!(m3_delivered, 1, "m3 delivered once");
  let result =
    events.iter().find(|e| e["type"] == event_types::RESULT).context("result persisted")?;
  assert_eq!(result["usage"][event_types::USAGE_INPUT_TOKENS], 40);
  assert_eq!(
    result["usage"][event_types::USAGE_OUTPUT_TOKENS],
    22,
    "thoughtTokens are not double-counted"
  );
  assert_eq!(
    fs::read_to_string(state_dir.join("requests.log"))?.lines().collect::<Vec<_>>(),
    ["4", "5", "6"]
  );
  stack2.queue.shutdown().await?;
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn acp_worker_message_during_run_reaches_the_work_before_the_run_ends() -> anyhow::Result<()>
{
  let guard = ProcessGroupGuard::new();
  let home = Arc::new(tempfile::tempdir()?);
  let state_dir = home.path().join("acp-worker-state");
  fs::create_dir_all(&state_dir)?;
  let bin_dir = home.path().join("bin");
  let stack = AcpStack::start(Arc::clone(&home), bin_dir, &scripted_acp_script(&state_dir)).await?;
  let session_id = "acp-worker-session";
  let spec = TaskSpec {
    goal: "Run worker over ACP".to_string(),
    task_type: Some(TaskType::ScriptRun),
    ..TaskSpec::default()
  };
  stack.create_session(session_id, TaskProfile::Worker, Some(spec)).await?;

  let first = stack.send_user(session_id, "First worker input").await?;
  assert_eq!(first["decision"]["launch"], json!(true));
  let run_1 = first["decision"]["run_id"].as_str().unwrap().to_string();

  wait_until("worker prompt 4 reached agy", || {
    if state_dir.join("prompt.4").exists() {
      return Ok(true);
    }
    let events = chat_events(&stack.features.store, session_id)?;
    if events.iter().any(|e| e["type"] == event_types::RUN_FINISHED) {
      let run_dir = stack.features.store.run_dir(session_id, &run_1);
      let run = stack.features.store.read_run_sync(session_id, &run_1)?;
      let run_events =
        fs::read_to_string(run_dir.join(charliebot_store::run_records::RUN_EVENTS_NAME)).unwrap_or_default();
      let raw = fs::read_to_string(run_dir.join(charliebot_store::run_records::RAW_LOG_NAME)).unwrap_or_default();
      let err = fs::read_to_string(run_dir.join(charliebot_store::run_records::STDERR_LOG_NAME)).unwrap_or_default();
      anyhow::bail!(
        "worker finished early! run={run:?} run_events={run_events:?} events={events:?} raw={raw:?} stderr={err:?}"
      );
    }
    Ok(false)
  })
  .await?;
  let run =
    stack.features.store.read_run_sync(session_id, &run_1)?.context("worker run recorded")?;
  let pid = run.pid.context("worker run pid")?;
  let pid_start = run.pid_start.clone().context("worker run pid_start")?;
  guard.track(pid);

  let second = stack.send_user(session_id, "Mid-run message").await?;
  assert_eq!(second["decision"]["launch"], json!(false));
  let second_id = second["event_id"].as_str().unwrap().to_string();
  wait_until("mid-run message reached agy", || Ok(state_dir.join("prompt.5").exists()))
    .await
    .with_context(|| {
      format!(
        "second={second}\n{}",
        dump_state(&stack.features.store, session_id, &run_1, &state_dir)
      )
    })?;
  wait_until("mid-run message input_delivered persisted", || {
    Ok(chat_events(&stack.features.store, session_id)?.iter().any(|event| {
      event["type"] == event_types::INPUT_DELIVERED
        && event[event_types::INPUT_EVENT_ID] == second_id
    }))
  })
  .await
  .with_context(|| dump_state(&stack.features.store, session_id, &run_1, &state_dir))?;
  let run_dir = stack.features.store.run_dir(session_id, &run_1);
  let logged = fs::read_to_string(run_dir.join(MIDTURN_INPUT_LOG_NAME))?;
  assert_eq!(
    logged.lines().count(),
    2,
    "the run logged its initial prompt and the mid-run message"
  );
  assert!(
    !stack.features.store.run_has_terminal_outcome(session_id, &run_1)?,
    "the message was taken while the run was still open"
  );

  release_gate(&stack.features.store, session_id, &run_1, &state_dir).await?;
  wait_until("worker run finished", || {
    Ok(stack.features.store.run_has_terminal_outcome(session_id, &run_1)?)
  })
  .await?;
  wait_until("worker agy exited", || {
    Ok(identity::read_pid_stat(pid).is_none_or(|s| s.pid_start != pid_start || s.has_ended()))
  })
  .await?;
  let runs = stack.features.store.list_run_records_sync(session_id)?;
  assert_eq!(runs.len(), 1, "the mid-run message starts no run: {runs:?}");
  assert_eq!(runs[0].exit_code, Some(0));
  assert_eq!(
    fs::read_to_string(state_dir.join("requests.log"))?.lines().collect::<Vec<_>>(),
    ["4", "5"]
  );
  stack.queue.shutdown().await?;
  Ok(())
}

/// A worker's message during its run reaches the work before a server restart, and one after the restart reaches the
/// reattached work. Each is delivered once and starts no run.
#[tokio::test]
#[ignore = "integration"]
async fn acp_worker_restart_midrun_delivers_before_and_after_restart_once() -> anyhow::Result<()> {
  let guard = ProcessGroupGuard::new();
  let home = Arc::new(tempfile::tempdir()?);
  let state_dir = home.path().join("acp-worker-midrun-restart-state");
  fs::create_dir_all(&state_dir)?;
  let bin_dir = home.path().join("bin");
  let stack =
    AcpStack::start(Arc::clone(&home), bin_dir.clone(), &scripted_acp_script(&state_dir)).await?;
  let session_id = "acp-worker-midrun-restart";
  let spec = TaskSpec {
    goal: "Run worker over ACP".to_string(),
    task_type: Some(TaskType::ScriptRun),
    ..TaskSpec::default()
  };
  stack.create_session(session_id, TaskProfile::Worker, Some(spec)).await?;

  let first = stack.send_user(session_id, "Worker task").await?;
  let run_id = first["decision"]["run_id"].as_str().unwrap().to_string();
  wait_until("worker prompt 4 reached agy", || Ok(state_dir.join("prompt.4").exists()))
    .await
    .with_context(|| dump_state(&stack.features.store, session_id, &run_id, &state_dir))?;
  let run =
    stack.features.store.read_run_sync(session_id, &run_id)?.context("worker run recorded")?;
  let pid = run.pid.context("worker pid")?;
  let pid_start = run.pid_start.clone().context("worker pid_start")?;
  guard.track(pid);

  // A message during the run, before the restart (`id=5`).
  let m2 = stack.send_user(session_id, "Mid-run before restart").await?;
  assert_eq!(m2["decision"]["launch"], json!(false));
  let m2_id = m2["event_id"].as_str().unwrap().to_string();
  wait_until("prompt 5 reached agy", || Ok(state_dir.join("prompt.5").exists()))
    .await
    .with_context(|| {
      format!("m2={m2}\n{}", dump_state(&stack.features.store, session_id, &run_id, &state_dir))
    })?;
  wait_until("m2 input_delivered persisted", || {
    Ok(chat_events(&stack.features.store, session_id)?.iter().any(|event| {
      event["type"] == event_types::INPUT_DELIVERED && event[event_types::INPUT_EVENT_ID] == m2_id
    }))
  })
  .await?;

  // Simulate server shutdown keeping the agy process alive on its O_RDWR FIFO.
  recovery::let_go_step(Arc::clone(&stack._adapter)).await?;
  stack.queue.shutdown().await?;
  drop(stack);
  let stat = identity::read_pid_stat(pid).context("agy survived shutdown")?;
  assert_eq!(stat.pid_start, pid_start);
  assert!(!stat.has_ended());

  // Boot server 2 on the same home and reattach the worker's live work.
  let stack2 = AcpStack::assemble(Arc::clone(&home), bin_dir).await?;
  let mut counters = PassCounters::default();
  recovery::reconcile_node(&stack2.features, &stack2._adapter, session_id, &mut counters, None)
    .await?;
  assert_eq!(counters.resumed, 1, "reattach resumed the live ACP worker: {counters:?}");

  // A message after the restart (`id=6`) reaches the reattached work.
  let m3 = stack2.send_user(session_id, "Mid-run after restart").await?;
  assert_eq!(m3["decision"]["launch"], json!(false));
  let m3_id = m3["event_id"].as_str().unwrap().to_string();
  let deadline = Instant::now() + TEST_DEADLINE;
  while !state_dir.join("prompt.6").exists() && Instant::now() < deadline {
    let _ = stack2.dispatch.dispatch_pending(session_id).await?;
    tokio::time::sleep(Duration::from_millis(25)).await;
  }
  assert!(
    state_dir.join("prompt.6").exists(),
    "post-restart prompt 6 reached agy over reopened FIFO"
  );
  wait_until("m3 input_delivered persisted", || {
    Ok(chat_events(&stack2.features.store, session_id)?.iter().any(|event| {
      event["type"] == event_types::INPUT_DELIVERED && event[event_types::INPUT_EVENT_ID] == m3_id
    }))
  })
  .await
  .with_context(|| {
    format!("m3={m3}\n{}", dump_state(&stack2.features.store, session_id, &run_id, &state_dir))
  })?;

  release_gate(&stack2.features.store, session_id, &run_id, &state_dir).await?;
  wait_until("resumed worker run finished", || {
    Ok(stack2.features.store.run_has_terminal_outcome(session_id, &run_id)?)
  })
  .await?;
  wait_until("resumed worker agy exited", || {
    Ok(identity::read_pid_stat(pid).is_none_or(|s| s.pid_start != pid_start || s.has_ended()))
  })
  .await?;

  let runs = stack2.features.store.list_run_records_sync(session_id)?;
  assert_eq!(runs.len(), 1, "no second run launched: {runs:?}");
  assert_eq!(runs[0].exit_code, Some(0));
  let events = chat_events(&stack2.features.store, session_id)?;
  for message_id in [m2_id.as_str(), m3_id.as_str()] {
    let delivered = events
      .iter()
      .filter(|e| {
        e["type"] == event_types::INPUT_DELIVERED && e[event_types::INPUT_EVENT_ID] == message_id
      })
      .count();
    assert_eq!(delivered, 1, "{message_id} delivered once");
  }
  assert_eq!(
    fs::read_to_string(state_dir.join("requests.log"))?.lines().collect::<Vec<_>>(),
    ["4", "5", "6"]
  );
  stack2.queue.shutdown().await?;
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn acp_midturn_error_response_shows_error_and_defers_to_next_turn() -> anyhow::Result<()> {
  let guard = ProcessGroupGuard::new();
  let home = Arc::new(tempfile::tempdir()?);
  let state_dir = home.path().join("acp-error-state");
  fs::create_dir_all(&state_dir)?;
  fs::write(state_dir.join("reject_id5"), "")?;
  let bin_dir = home.path().join("bin");
  let stack = AcpStack::start(Arc::clone(&home), bin_dir, &scripted_acp_script(&state_dir)).await?;
  let session_id = "acp-error-mgr";
  stack.create_session(session_id, TaskProfile::Manager, None).await?;

  let first = stack.send_user(session_id, "Start turn").await?;
  let run_1 = first["decision"]["run_id"].as_str().unwrap().to_string();
  wait_until("prompt 4 reached agy", || Ok(state_dir.join("prompt.4").exists())).await?;
  let run = stack.features.store.read_run_sync(session_id, &run_1)?.context("run recorded")?;
  guard.track(run.pid.context("run pid")?);

  let m2 = stack.send_user(session_id, "Will be rejected mid-turn").await?;
  let m2_id = m2["event_id"].as_str().unwrap().to_string();
  wait_until("error event shown in session", || {
    Ok(chat_events(&stack.features.store, session_id)?.iter().any(|event| {
      event["type"] == event_types::ERROR
        && event["message"].as_str().is_some_and(|message| message.contains("midturn rejected"))
    }))
  })
  .await?;

  // Allow turn 1 to complete; remove rejection before turn 2 runs m2.
  fs::remove_file(state_dir.join("reject_id5"))?;
  fs::write(state_dir.join("finish.gate"), "")?;

  wait_until("turn 2 finishes for deferred message", || {
    let runs = stack.features.store.list_run_records_sync(session_id)?;
    Ok(runs.len() == 2 && runs.iter().all(|r| r.exit_code == Some(0)))
  })
  .await?;
  let events = chat_events(&stack.features.store, session_id)?;
  assert!(
    !events.iter().any(|e| e["type"] == event_types::INPUT_DELIVERED && e[event_types::INPUT_EVENT_ID] == m2_id),
    "errored mid-turn request was not marked delivered in turn 1"
  );
  let runs = stack.features.store.list_run_records_sync(session_id)?;
  assert!(runs[1].input_event_ids.contains(&m2_id), "deferred message claimed by turn 2: {runs:?}");
  stack.queue.shutdown().await?;
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn acp_message_during_turn_close_is_never_lost_or_duplicated() -> anyhow::Result<()> {
  let guard = ProcessGroupGuard::new();
  let home = Arc::new(tempfile::tempdir()?);
  let state_dir = home.path().join("acp-close-state");
  fs::create_dir_all(&state_dir)?;
  let bin_dir = home.path().join("bin");
  let stack = AcpStack::start(Arc::clone(&home), bin_dir, &scripted_acp_script(&state_dir)).await?;
  let session_id = "acp-close-mgr";
  stack.create_session(session_id, TaskProfile::Manager, None).await?;

  let first = stack.send_user(session_id, "Start turn").await?;
  let run_1 = first["decision"]["run_id"].as_str().unwrap().to_string();
  wait_until("prompt 4 reached agy", || Ok(state_dir.join("prompt.4").exists())).await?;
  let run = stack.features.store.read_run_sync(session_id, &run_1)?.context("run recorded")?;
  guard.track(run.pid.context("run pid")?);

  // Trigger turn close concurrently with sending a message.
  release_gate(&stack.features.store, session_id, &run_1, &state_dir).await?;
  let m2 = stack.send_user(session_id, "Arrived at close").await?;
  let m2_id = m2["event_id"].as_str().unwrap().to_string();

  wait_until("m2 is claimed by either turn 1 or turn 2", || {
    let runs = stack.features.store.list_run_records_sync(session_id)?;
    let claimed_count: usize = runs
      .iter()
      .filter(|r| r.exit_code == Some(0))
      .map(|r| r.input_event_ids.iter().filter(|id| *id == &m2_id).count())
      .sum();
    let pending = stack.dispatch.pending_inputs(session_id)?;
    Ok(claimed_count == 1 && pending.is_empty())
  })
  .await?;
  stack.queue.shutdown().await?;
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn acp_handshake_refusal_fails_promptly_and_stops_process() -> anyhow::Result<()> {
  let root = tempfile::tempdir()?;
  let bin = root.path().join("bin");
  fs::create_dir_all(&bin)?;
  let agy = bin.join("agy");
  write_executable(
    &agy,
    r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  method=$(printf '%s' "$line" | sed -n 's/.*"method":"\([^"]*\)".*/\1/p')
  case "$method" in
    initialize) printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1}}\n' "$id" ;;
    session/new) printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"s1","models":{"availableModels":[{"modelId":"listed-model"}]}}}\n' "$id" ;;
    session/set_model)
      printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32602,"message":"Unknown model ID"}}\n' "$id"
      while :; do sleep 1; done
      ;;
  esac
done
"#,
  );
  let mut registry = RuntimeHooks::new();
  charliebot_tasks::test_support::empty_memory::register(&mut registry)
    .expect("the memory entries reader registers");
  let host =
    CliHost { path: format!("{}:/usr/bin:/bin", bin.display()), home: root.path().to_path_buf() };
  TEST_HOST.with(|slot| *slot.borrow_mut() = Some(host));
  registry.install_package(
    charliebot_backends::drivers::antigravity::PACKAGE,
    register_test_antigravity,
  )?;
  let registry = Arc::new(registry);
  let option = agy_option("no-such-model");
  let cfg = test_config(root.path(), vec![option.clone()], CallsConfig::default());
  let log_dir = root.path().join("run");
  let built = backend_types::build_backend(
    Arc::clone(&registry),
    &option,
    &cfg,
    LaunchArgs { log_dir: Some(log_dir), ..Default::default() },
  )?;
  let runner = AgentRunner::new(&built.backend_type, built.backend, built.launch);
  let mut request = RunRequest::new(
    "hi".to_string(),
    root.path().to_path_buf(),
    charliebot_services::child_env::AgentBaseEnvironment {
      values: charliebot_agents::gh_wrapper::stub_environment(
        root.path(),
        &format!("{}:/usr/bin:/bin", bin.display()),
      ),
    },
    SessionCgroupConfig::disabled(),
    registry,
  );
  request.cleanup_timeout = Duration::from_secs(2);
  let err = tokio::time::timeout(Duration::from_secs(10), runner.run(request))
    .await
    .context("handshake refusal did not hang")?
    .expect_err("handshake refusal failed the run");
  assert!(format!("{err:#}").contains("refused request 3"), "{err:#}");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn acp_worker_restart_reattaches_and_finishes_cleanly_without_hang_diagnostics()
-> anyhow::Result<()> {
  let guard = ProcessGroupGuard::new();
  let home = Arc::new(tempfile::tempdir()?);
  let state_dir = home.path().join("acp-worker-restart-state");
  fs::create_dir_all(&state_dir)?;
  let bin_dir = home.path().join("bin");
  let stack =
    AcpStack::start(Arc::clone(&home), bin_dir.clone(), &scripted_acp_script(&state_dir)).await?;
  let session_id = "acp-worker-restart";
  let spec = TaskSpec {
    goal: "Run worker over ACP".to_string(),
    task_type: Some(TaskType::ScriptRun),
    ..TaskSpec::default()
  };
  stack.create_session(session_id, TaskProfile::Worker, Some(spec)).await?;

  let first = stack.send_user(session_id, "Worker task").await?;
  let run_id = first["decision"]["run_id"].as_str().unwrap().to_string();
  wait_until("worker prompt 4 reached agy", || Ok(state_dir.join("prompt.4").exists())).await?;
  let run =
    stack.features.store.read_run_sync(session_id, &run_id)?.context("worker run recorded")?;
  let pid = run.pid.context("worker pid")?;
  let pid_start = run.pid_start.clone().context("worker pid_start")?;
  guard.track(pid);

  recovery::let_go_step(Arc::clone(&stack._adapter)).await?;
  stack.queue.shutdown().await?;
  drop(stack);

  let stack2 = AcpStack::assemble(Arc::clone(&home), bin_dir).await?;
  let mut counters = PassCounters::default();
  recovery::reconcile_node(&stack2.features, &stack2._adapter, session_id, &mut counters, None)
    .await?;
  assert_eq!(counters.resumed, 1, "reattach resumed the live ACP worker: {counters:?}");

  release_gate(&stack2.features.store, session_id, &run_id, &state_dir).await?;
  wait_until("resumed worker finished", || {
    Ok(stack2.features.store.run_has_terminal_outcome(session_id, &run_id)?)
  })
  .await?;
  wait_until("resumed worker agy exited", || {
    Ok(identity::read_pid_stat(pid).is_none_or(|s| s.pid_start != pid_start || s.has_ended()))
  })
  .await?;

  let run = stack2.features.store.read_run_sync(session_id, &run_id)?.context("worker run")?;
  assert_eq!(run.exit_code, Some(0));
  let run_dir = stack2.features.store.run_dir(session_id, &run_id);
  assert!(
    !run_dir.join("hang_diagnostics.json").exists(),
    "clean ACP stop writes no hang diagnostics"
  );
  stack2.queue.shutdown().await?;
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn acp_crash_without_turn_ended_stays_a_failure() -> anyhow::Result<()> {
  let guard = ProcessGroupGuard::new();
  let home = Arc::new(tempfile::tempdir()?);
  let state_dir = home.path().join("acp-crash-state");
  fs::create_dir_all(&state_dir)?;
  let bin_dir = home.path().join("bin");
  let stack = AcpStack::start(Arc::clone(&home), bin_dir, &scripted_acp_script(&state_dir)).await?;
  let session_id = "acp-crash-mgr";
  stack.create_session(session_id, TaskProfile::Manager, None).await?;

  let first = stack.send_user(session_id, "Start and crash").await?;
  let run_id = first["decision"]["run_id"].as_str().unwrap().to_string();
  wait_until("prompt 4 reached agy", || Ok(state_dir.join("prompt.4").exists())).await?;
  let run = stack.features.store.read_run_sync(session_id, &run_id)?.context("run recorded")?;
  let pid = run.pid.context("run pid")?;
  guard.track(pid);

  // Kill agy before TurnEnded is signaled.
  charliebot_agents::transport::kill::kill_process_group(pid, nix::sys::signal::Signal::SIGKILL);
  wait_until("crashed run finished", || {
    let events = chat_events(&stack.features.store, session_id)?;
    Ok(events.iter().any(|e| e["type"] == event_types::RUN_FINISHED && e["run_id"] == run_id))
  })
  .await?;

  let run = stack.features.store.read_run_sync(session_id, &run_id)?.context("run recorded")?;
  assert_ne!(run.exit_code, Some(0), "crash without TurnEnded must fail: {run:?}");
  let events = chat_events(&stack.features.store, session_id)?;
  let finished = events
    .iter()
    .find(|e| e["type"] == event_types::RUN_FINISHED && e["run_id"] == run_id)
    .unwrap();
  assert_eq!(finished["outcome"], "failed");
  stack.queue.shutdown().await?;
  Ok(())
}

/// Scripted `devin acp` server: it answers the handshake, then on the prompt streams a sentence in chunks and calls one
/// `exec` command in its call-line form. It holds the turn open until `$GATE` exists, then streams more chunks and exits
/// without answering the prompt.
fn devin_unanswered_turn_script(state_dir: &Path) -> String {
  let command = charliebot_agents::foreground::call_command("pytest -q");
  r#"#!/bin/sh
set -u
STATE='STATE_DIR'
update() {
  printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"devin-sess","update":%s}}\n' "$1"
}
chunk() {
  update "{\"sessionUpdate\":\"agent_message_chunk\",\"content\":{\"type\":\"text\",\"text\":\"$1\"}}"
}
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  method=$(printf '%s' "$line" | sed -n 's/.*"method":"\([^"]*\)".*/\1/p')
  case "$method" in
    initialize)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1}}\n' "$id"
      ;;
    session/new)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"devin-sess"}}\n' "$id"
      ;;
    session/set_config_option)
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
      ;;
    session/prompt)
      chunk 'I will '
      update '{"sessionUpdate":"usage_update","used":1,"size":2}'
      chunk 'run the tests.'
      update '{"sessionUpdate":"tool_call","toolCallId":"call-1","rawInput":{"command":"CALL_LINE"},"_meta":{"cognition.ai/inferenceToolName":"exec"}}'
      while [ ! -e "$STATE/finish.gate" ]; do
        sleep 0.02
      done
      chunk 'The agent stops '
      chunk 'here.'
      exit 1
      ;;
  esac
done
"#
  .replace("STATE_DIR", &state_dir.display().to_string())
  .replace("CALL_LINE", &command)
}

#[tokio::test]
#[ignore = "integration"]
async fn a_devin_turn_stores_the_sentence_and_the_command_while_unfinished() -> anyhow::Result<()> {
  let home = Arc::new(tempfile::tempdir()?);
  let state_dir = home.path().join("acp-state");
  fs::create_dir_all(&state_dir)?;
  let bin_dir = home.path().join("bin");
  fs::create_dir_all(&bin_dir)?;
  write_executable(&bin_dir.join("devin"), devin_unanswered_turn_script(&state_dir));
  let calls = CallsConfig::from_iter([
    (CallClass::NewSession, CallTarget::Backend("devin-test".to_string())),
    (CallClass::Worker, CallTarget::Backend("devin-test".to_string())),
  ]);
  let option = BackendOption {
    id: "devin-test".to_string(),
    label: "Devin Test".to_string(),
    model: "swe-test".to_string(),
    prompt_overlay: None,
    billing: None,
    backend_type: "devin".to_string(),
    type_fields: Mapping::new(),
    visible: true,
  };
  let stack =
    AcpStack::assemble_with_backends(Arc::clone(&home), bin_dir, vec![option], calls, Vec::new())
      .await?;
  let session_id = "devin-rows-mgr";
  stack.create_session_with_backend(session_id, TaskProfile::Manager, None, "devin-test").await?;

  let first = stack.send_user(session_id, "Run the tests").await?;
  let run_id = first["decision"]["run_id"].as_str().context("the turn launched")?.to_string();
  wait_until("the tool call is stored", || {
    Ok(
      chat_events(&stack.features.store, session_id)?
        .iter()
        .any(|event| event["type"] == "tool_use"),
    )
  })
  .await
  .with_context(|| dump_state(&stack.features.store, session_id, &run_id, &state_dir))?;
  let record = turn_text(&chat_events(&stack.features.store, session_id)?);
  assert!(record.contains("agent: I will run the tests.\n"), "{record}");
  assert!(record.contains(r#"tool call exec: {"command": "pytest -q"}"#), "{record}");

  fs::write(state_dir.join("finish.gate"), "")?;
  wait_until("the run finished", || {
    Ok(
      chat_events(&stack.features.store, session_id)?
        .iter()
        .any(|event| event["type"] == event_types::RUN_FINISHED && event["run_id"] == run_id),
    )
  })
  .await
  .with_context(|| dump_state(&stack.features.store, session_id, &run_id, &state_dir))?;
  let record = turn_text(&chat_events(&stack.features.store, session_id)?);
  assert_eq!(record.matches("agent: The agent stops here.").count(), 1, "{record}");
  stack.queue.shutdown().await?;
  Ok(())
}

/// A `devin acp` stand-in that answers each prompt at once. As the live CLI does, its `session/load` answer names no
/// session id. It logs the session requests it gets to `$STATE/sessions.log`.
fn devin_resuming_script(state_dir: &Path) -> String {
  r#"#!/bin/sh
set -u
STATE='STATE_DIR'
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  method=$(printf '%s' "$line" | sed -n 's/.*"method":"\([^"]*\)".*/\1/p')
  case "$method" in
    initialize)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1}}\n' "$id"
      ;;
    session/new)
      echo new >>"$STATE/sessions.log"
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"devin-sess"}}\n' "$id"
      ;;
    session/load)
      loaded=$(printf '%s' "$line" | sed -n 's/.*"sessionId":"\([^"]*\)".*/\1/p')
      echo "load $loaded" >>"$STATE/sessions.log"
      printf '{"jsonrpc":"2.0","id":%s,"result":{"modes":{},"configOptions":[]}}\n' "$id"
      ;;
    session/set_config_option)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"configOptions":[]}}\n' "$id"
      ;;
    session/prompt)
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"devin-sess","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"done"}}}}\n'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn","usage":{"inputTokens":1,"outputTokens":1,"cachedReadTokens":0}}}\n' "$id"
      ;;
  esac
done
"#
  .replace("STATE_DIR", &state_dir.display().to_string())
}

/// A resumed Devin run records the conversation it loaded, so the follow-up after it resumes it too.
#[tokio::test]
#[ignore = "integration"]
async fn a_resumed_devin_worker_run_records_the_conversation_it_loaded() -> anyhow::Result<()> {
  let home = Arc::new(tempfile::tempdir()?);
  let state_dir = home.path().join("devin-state");
  fs::create_dir_all(&state_dir)?;
  let bin_dir = home.path().join("bin");
  fs::create_dir_all(&bin_dir)?;
  write_executable(&bin_dir.join("devin"), devin_resuming_script(&state_dir));
  // The store a real Devin leaves behind: a reopened task resumes only a conversation that it still holds.
  let data_home = home.path().join("devin-data");
  let database = charliebot_store::devin_store::database_in(&data_home);
  fs::create_dir_all(database.parent().context("the database has a directory")?)?;
  rusqlite::Connection::open(&database)?.execute_batch(
    "CREATE TABLE sessions (id TEXT PRIMARY KEY, last_activity_at INTEGER);
     INSERT INTO sessions VALUES ('devin-sess', 1);",
  )?;
  let calls = CallsConfig::from_iter([
    (CallClass::NewSession, CallTarget::Backend("devin-test".to_string())),
    (CallClass::Worker, CallTarget::Backend("devin-test".to_string())),
  ]);
  let option = BackendOption {
    id: "devin-test".to_string(),
    label: "Devin Test".to_string(),
    model: "swe-test".to_string(),
    prompt_overlay: None,
    billing: None,
    backend_type: "devin".to_string(),
    type_fields: Mapping::from_iter([("data_home".into(), data_home.display().to_string().into())]),
    visible: true,
  };
  let stack =
    AcpStack::assemble_with_backends(Arc::clone(&home), bin_dir, vec![option], calls, Vec::new())
      .await?;
  let session_id = "devin-follow-ups";
  let spec = TaskSpec {
    goal: "Run worker over ACP".to_string(),
    task_type: Some(TaskType::ScriptRun),
    ..TaskSpec::default()
  };
  stack
    .create_session_with_backend(session_id, TaskProfile::Worker, Some(spec), "devin-test")
    .await?;

  for content in ["first input", "second input", "third input"] {
    // A successful script worker closes its task, so each follow-up reopens it.
    if content != "first input" {
      stack.dispatch.reopen_chain_for_input(session_id, content, "user message").await?;
    }
    let sent = stack.send_user(session_id, content).await?;
    let run_id = sent["decision"]["run_id"]
      .as_str()
      .with_context(|| format!("{content} launched no run: {sent}"))?
      .to_string();
    wait_until("the run finished", || {
      Ok(stack.features.store.run_has_terminal_outcome(session_id, &run_id)?)
    })
    .await
    .with_context(|| dump_state(&stack.features.store, session_id, &run_id, &state_dir))?;
    let run = stack.features.store.read_run_sync(session_id, &run_id)?.context("run recorded")?;
    assert_eq!(run.native_session_id.as_deref(), Some("devin-sess"), "{content}");
  }
  assert_eq!(
    fs::read_to_string(state_dir.join("sessions.log"))?.lines().collect::<Vec<_>>(),
    ["new", "load devin-sess", "load devin-sess"]
  );
  stack.queue.shutdown().await?;
  Ok(())
}

//! The light-backend probe's tests: the attempts it records and the member it sets aside, and a cold read whose models
//! never answer, which ends at the read's total limit.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use charliebot_core::config::{
  BackendOption, BackendsConfig, CharlieBotConfig, PathsConfig, Sections, ServerConfig, TelegramConfig, UiConfig,
};
use charliebot_services::backend::{
  AgentBackend, BackendFactory, BackendTraits, BackendTypeRegistration, Env, LaunchArgs, ResumeStyle, Translate,
  TransportKind,
};
use charliebot_services::{HookError, RuntimeHooks};
use charliebot_store::metadata::UtcDateTime;
use futures_util::future::BoxFuture;
use serde_json::Value;
use serde_yaml::Mapping;

use super::*;
use charliebot_agents::slot_selector::SelectionContext;

/// A backend whose one-shot answers with `message` as an error; nothing starts a process.
struct FailingBackend {
  message: String,
  /// Whether the one-shot never answers: it waits out its timeout and then fails.
  hang: bool,
}

impl AgentBackend for FailingBackend {
  fn instructions_target(&self) -> Option<(&'static str, &'static str)> {
    None
  }

  fn prepare_transport(&mut self, _log_dir: &Path) -> anyhow::Result<()> {
    Ok(())
  }

  fn build_command(&self, _prompt: &str) -> anyhow::Result<Vec<String>> {
    panic!("a failing one-shot never builds a command")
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

  fn one_shot_text<'a>(
    &'a mut self,
    _base_env: &'a Env,
    _prompt: &'a str,
    _system: &'a str,
    timeout: Option<Duration>,
  ) -> Option<BoxFuture<'a, anyhow::Result<String>>> {
    if self.hang {
      return Some(Box::pin(async move {
        tokio::time::sleep(timeout.expect("a probe attempt has a timeout")).await;
        Err(anyhow!("no answer before the timeout"))
      }));
    }
    let message = self.message.clone();
    Some(Box::pin(async move { Err(anyhow!(message)) }))
  }
}

struct IdentityTranslate;

impl Translate for IdentityTranslate {
  fn translate(&mut self, event: Value) -> anyhow::Result<Vec<Value>> {
    Ok(vec![event])
  }
}

/// Builds one failing backend per option: a `failing-probe` option fails with the option's message, and a
/// `refused-probe` option fails with the gateway's model-access refusal.
struct FailingFactory;

impl BackendFactory for FailingFactory {
  fn build(
    &self,
    option: Option<&BackendOption>,
    _cfg: &CharlieBotConfig,
    _launch: LaunchArgs,
  ) -> anyhow::Result<Box<dyn AgentBackend>> {
    let option = option.expect("the probe builds a configured backend");
    let message = if option.backend_type == REFUSED_PROBE_TYPE {
      "Failed to authenticate. API Error: 401 Not allowed to access model due to tags configuration.".to_string()
    } else if option.id == "alpha" {
      String::new()
    } else {
      "kaput".to_string()
    };
    Ok(Box::new(FailingBackend { message, hang: option.id.starts_with("hang") }))
  }
}

fn register_failing(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.backend_type(BackendTypeRegistration {
    type_name: "failing-probe",
    traits: BackendTraits {
      resume: ResumeStyle::NativeId,
      restart_reattach: false,
      preassigned_session_id: false,
      family_prefix: None,
      manual_compact: false,
      compact_hint: None,
      resume_reloads_instructions: true,
      review_image_reads: charliebot_services::backend::ReviewImageReads::None,
    },
    option_model: |_| Ok(()),
    factory: Arc::new(FailingFactory),
    lifecycle: None,
    translate_fallback: false,
  })?;
  registry.backend_type(BackendTypeRegistration {
    type_name: REFUSED_PROBE_TYPE,
    traits: BackendTraits {
      resume: ResumeStyle::NativeId,
      restart_reattach: false,
      preassigned_session_id: false,
      family_prefix: None,
      manual_compact: false,
      compact_hint: None,
      resume_reloads_instructions: true,
      review_image_reads: charliebot_services::backend::ReviewImageReads::None,
    },
    option_model: |_| Ok(()),
    factory: Arc::new(FailingFactory),
    lifecycle: None,
    translate_fallback: false,
  })
}

/// The backend type whose one-shot answers with the review run's model-access refusal.
const REFUSED_PROBE_TYPE: &str = "refused-probe";

fn probe_cfg(ids: [&str; 2]) -> CharlieBotConfig {
  let options = ids
    .into_iter()
    .map(|id| BackendOption {
      id: id.to_string(),
      label: id.to_string(),
      model: "synthetic-model".to_string(),
      prompt_overlay: None,
      billing: None,
      backend_type: "failing-probe".to_string(),
      type_fields: Mapping::new(),
      visible: true,
    })
    .collect();
  CharlieBotConfig {
    charliebot_home: PathBuf::from("/synthetic/home"),
    headless_chrome_bin: "/synthetic/chrome".to_string(),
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
      enable_foreground_guard_alert: false,
      enable_offline_shell: false,
    },
    paths: PathsConfig {
      workspace_dirs: Vec::new(),
      worktree_dir: "/synthetic/worktrees".to_string(),
      scratch_dir: "/synthetic/scripts".to_string(),
    },
    backends: BackendsConfig {
      routing: None,
      options,
      pools: crate::test_support::recovery_support::rotation_pools(ids.map(str::to_string).to_vec()).0,
      calls: crate::test_support::recovery_support::rotation_pools(ids.map(str::to_string).to_vec()).1,
    },
    ui: UiConfig { home_services: Vec::new() },
    telegram: TelegramConfig { chat_id: None },
    remote_run: charliebot_core::config::RemoteRunConfig::default(),
    github: Default::default(),
    linear: Default::default(),
    accounts: charliebot_core::accounts::AccountsConfig::default(),
    sections: Sections::default(),
  }
}

#[tokio::test]
async fn test_probe_records_each_failed_attempt_with_its_exception_type() {
  // The probe records both failures as `RuntimeError`, the first with an empty message.
  let mut registry = RuntimeHooks::new();
  registry.install_package("tests.cold_read", register_failing).unwrap();
  let registry = Arc::new(registry);
  let home = tempfile::tempdir().unwrap();
  let host = CliHost {
    cfg: probe_cfg(["alpha", "beta"]),
    registry: Arc::clone(&registry),
    repo_root: PathBuf::from("/synthetic/repo"),
    base_env: charliebot_services::child_env::AgentBaseEnvironment {
      values: Env::from([
        ("PATH".to_string(), "/synthetic/gh-wrapper:/bin:/usr/bin".to_string()),
        (charliebot_agents::gh_wrapper::WRAPPER_PATH_VAR.to_string(), "/synthetic/gh-wrapper/gh".to_string()),
      ]),
    },
    pool: std::sync::Arc::new(charliebot_agents::backend_pool::BackendPool::new(
      Arc::clone(&registry),
      Arc::new(charliebot_agents::quota_ledger::QuotaLedger::open(home.path())),
      Arc::new(charliebot_agents::slot_reservation::ReservationTable::new(true)),
      Arc::new(charliebot_agents::slot_selector::RotationPositions::default()),
    )),
  };

  let probe = run_probe(&host, "prompt", "system").await.unwrap();

  assert_eq!(
    probe.attempts,
    [("alpha".to_string(), "RuntimeError: ".to_string()), ("beta".to_string(), "RuntimeError: kaput".to_string())]
  );
  assert_eq!(probe.backend_id, None);
  assert_eq!(probe.answer, None);
}

#[tokio::test]
async fn test_probe_records_a_refused_member_with_the_refusal_reason() {
  let mut registry = RuntimeHooks::new();
  registry.install_package("tests.cold_read", register_failing).unwrap();
  let registry = Arc::new(registry);
  let home = tempfile::tempdir().unwrap();
  let mut cfg = probe_cfg(["alpha", "beta"]);
  for option in &mut cfg.backends.options {
    option.backend_type = REFUSED_PROBE_TYPE.to_string();
  }
  let pool = std::sync::Arc::new(charliebot_agents::backend_pool::BackendPool::new(
    Arc::clone(&registry),
    Arc::new(charliebot_agents::quota_ledger::QuotaLedger::open(home.path())),
    Arc::new(charliebot_agents::slot_reservation::ReservationTable::new(true)),
    Arc::new(charliebot_agents::slot_selector::RotationPositions::default()),
  ));
  let host = CliHost {
    cfg,
    registry,
    repo_root: PathBuf::from("/synthetic/repo"),
    base_env: charliebot_services::child_env::AgentBaseEnvironment {
      values: Env::from([
        ("PATH".to_string(), "/synthetic/gh-wrapper:/bin:/usr/bin".to_string()),
        (charliebot_agents::gh_wrapper::WRAPPER_PATH_VAR.to_string(), "/synthetic/gh-wrapper/gh".to_string()),
      ]),
    },
    pool: std::sync::Arc::clone(&pool),
  };

  let probe = run_probe(&host, "prompt", "system").await.unwrap();

  assert_eq!(
    probe.attempts.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(),
    ["alpha", "beta"],
    "the probe tries every member after a refusal"
  );
  assert!(probe.attempts.iter().all(|(_, error)| error.contains("Failed to authenticate")));
  let state =
    pool.selector(&host.cfg).member_state_reason("alpha", &SelectionContext::new(UtcDateTime::now())).unwrap();
  assert!(state.starts_with("access_refused"), "the refused member is recorded out: {state}");
  assert_eq!(probe.backend_id, None);
  assert_eq!(probe.answer, None);
}

// The clock is paused: the budget and each hung attempt's wait pass in virtual time, so the test takes no wall time.
#[tokio::test(start_paused = true)]
async fn a_cold_read_whose_models_never_answer_ends_at_the_total_limit() {
  let mut registry = RuntimeHooks::new();
  registry.install_package("tests.cold_read_probe", register_failing).unwrap();
  let registry = Arc::new(registry);
  let home = tempfile::tempdir().unwrap();
  let host = CliHost {
    cfg: probe_cfg(["hang-a", "hang-b"]),
    registry: Arc::clone(&registry),
    repo_root: PathBuf::from("/synthetic/repo"),
    base_env: charliebot_services::child_env::AgentBaseEnvironment {
      values: Env::from([("PATH".to_string(), "/bin:/usr/bin".to_string())]),
    },
    pool: Arc::new(charliebot_agents::backend_pool::BackendPool::new(
      Arc::clone(&registry),
      Arc::new(charliebot_agents::quota_ledger::QuotaLedger::open(home.path())),
      Arc::new(charliebot_agents::slot_reservation::ReservationTable::new(true)),
      Arc::new(charliebot_agents::slot_selector::RotationPositions::default()),
    )),
  };
  let budget = ReadBudget::new(Duration::from_millis(200));
  let started = tokio::time::Instant::now();

  let error = run_probe_within(&host, "prompt", "system", &budget).await.err().expect("the probe ends at the limit");

  let message = format!("{error:#}");
  assert!(message.contains("total limit of 0.2 s"), "{message}");
  assert!(message.contains("hang-a: RuntimeError: no answer before the timeout"), "{message}");
  let waited = started.elapsed();
  assert!(waited >= budget.total(), "the probe gave up before its limit: {waited:?}");
  assert!(waited < PROBE_TIMEOUT, "the probe waited {waited:?}, past one member's own timeout");
}

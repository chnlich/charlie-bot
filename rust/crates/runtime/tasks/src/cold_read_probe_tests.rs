//! The light-backend probe's tests: the attempts it records and the member it sets aside, and a cold read whose models
//! never answer, which ends at the read's total limit.

use charliebot_agents::backend_pool::BackendPool;
use charliebot_agents::quota_ledger::QuotaLedger;
use charliebot_agents::slot_reservation::ReservationTable;
use charliebot_core::accounts::AccountsConfig;
use charliebot_core::config::RemoteRunConfig;
use charliebot_services::StartupStop;
use charliebot_services::backend::ReviewImageReads;
use charliebot_services::child_env::AgentBaseEnvironment;
use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::time::Instant;

use anyhow::anyhow;
use charliebot_core::config::{
  BackendOption, BackendsConfig, CharlieBotConfig, PathsConfig, Sections, ServerConfig, UiConfig,
};
use charliebot_core::repo_root::RepoRoot;
use charliebot_services::backend::{
  AgentBackend, BackendFactory, BackendTraits, BackendTypeRegistration, Env, LaunchArgs,
  ResumeStyle, Translate, TransportKind,
};
use charliebot_services::{HookError, RuntimeHooks};
use charliebot_store::metadata::UtcDateTime;
use futures_util::future::BoxFuture;
use serde_json::Value;
use serde_yaml::Mapping;

use super::cold_read_probe_failure::is_standalone_quota_error;
use super::*;
use charliebot_agents::provider_refusal::{reset_duration_span, resets_at};
use charliebot_agents::slot_selector::SelectionContext;

/// A backend whose one-shot answers with `message` as an error; nothing starts a process.
struct FailingBackend {
  message: String,
  answer: Option<String>,
  /// Whether the one-shot never answers: it waits out its timeout and then fails.
  hang: bool,
  /// Whether the backend has no one-shot of its own, so the check runs it as an agent process that answers.
  agent_run: bool,
  /// The script the agent run prints its event stream with; the default answers "agent answer".
  agent_script: Option<String>,
}

impl AgentBackend for FailingBackend {
  fn instructions_target(&self) -> Option<(&'static str, &'static str)> {
    None
  }

  fn prepare_transport(&mut self, _log_dir: &Path) -> anyhow::Result<()> {
    Ok(())
  }

  fn build_command(&self, _prompt: &str) -> anyhow::Result<Vec<String>> {
    assert!(self.agent_run, "a failing one-shot never builds a command");
    let script = self
      .agent_script
      .clone()
      .unwrap_or_else(|| r#"printf '{"type":"result","result":"agent answer"}\n'"#.to_string());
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

  fn one_shot_text<'a>(
    &'a mut self,
    _base_env: &'a Env,
    _prompt: &'a str,
    _system: &'a str,
    timeout: Option<Duration>,
  ) -> Option<BoxFuture<'a, anyhow::Result<String>>> {
    if self.agent_run {
      return None;
    }
    if self.hang {
      return Some(Box::pin(async move {
        tokio::time::sleep(timeout.expect("a probe attempt has a timeout")).await;
        Err(anyhow!("no answer before the timeout"))
      }));
    }
    if let Some(answer) = self.answer.clone() {
      return Some(Box::pin(async move { Ok(answer) }));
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
    let answer = match option.id.as_str() {
      "quota-answer" => Some(
        "⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 1h15m47s."
          .to_string(),
      ),
      "healthy-answer" => Some("healthy answer".to_string()),
      "discussion-quota" => Some("FAIL: 页面提到 Individual quota reached 和 quota 限制未作解释".to_string()),
      "discussion-reset" => Some("1. 无\n2. 提到 Resets in 54m34s 的说明不够清楚".to_string()),
      "discussion-quota-word" => Some("quota".to_string()),
      "discussion-rate-limit" => Some("rate limit".to_string()),
      _ => None,
    };
    // A refused turn whose error result carries no text: the provider's refusal is the error event before it.
    let agent_script = (option.id == "spent-turn").then(|| {
      concat!(
        "printf '%s\\n' ",
        "'{\"type\":\"error\",\"message\":\"Your AI credits balance is too low to continue.\",\"content\":\"Your AI credits balance is too low to continue.\"}' ",
        "'{\"type\":\"result\",\"result\":\"\",\"is_error\":true}'\n"
      )
      .to_string()
    });
    Ok(Box::new(FailingBackend {
      message,
      answer,
      hang: option.id.starts_with("hang"),
      agent_run: agent_script.is_some(),
      agent_script,
    }))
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
      worker_resume_reloads_instructions: false,
      review_image_reads: ReviewImageReads::None,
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
      worker_resume_reloads_instructions: false,
      review_image_reads: ReviewImageReads::None,
    },
    option_model: |_| Ok(()),
    factory: Arc::new(FailingFactory),
    lifecycle: None,
    translate_fallback: false,
  })?;
  registry.backend_type(BackendTypeRegistration {
    type_name: NO_ONE_SHOT_TYPE,
    traits: BackendTraits {
      resume: ResumeStyle::NativeId,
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
    factory: Arc::new(NoOneShotFactory),
    lifecycle: None,
    translate_fallback: false,
  })
}

/// The backend type that has no one-shot of its own.
const NO_ONE_SHOT_TYPE: &str = "no-one-shot-probe";

struct NoOneShotFactory;

impl BackendFactory for NoOneShotFactory {
  fn build(
    &self,
    _option: Option<&BackendOption>,
    _cfg: &CharlieBotConfig,
    _launch: LaunchArgs,
  ) -> anyhow::Result<Box<dyn AgentBackend>> {
    Ok(Box::new(FailingBackend {
      message: String::new(),
      answer: None,
      hang: false,
      agent_run: true,
      agent_script: None,
    }))
  }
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
      manager_turns_only: false,
    })
    .collect();
  CharlieBotConfig {
    charliebot_home: PathBuf::from("/synthetic/home"),
    headless_chrome_bin: "/synthetic/chrome".to_string(),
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
      pools: crate::test_support::recovery_support::declared_pools(
        ids.map(str::to_string).to_vec(),
      )
      .0,
      calls: crate::test_support::recovery_support::declared_pools(
        ids.map(str::to_string).to_vec(),
      )
      .1,
    },
    ui: UiConfig { home_services: Vec::new(), user_name: None, known_terms: Vec::new() },
    remote_run: RemoteRunConfig::default(),
    github: Default::default(),
    linear: Default::default(),
    accounts: AccountsConfig::default(),
    sections: Sections::default(),
  }
}

fn probe_host(ids: [&str; 2]) -> (TempDir, CliHost) {
  let mut registry = RuntimeHooks::new();
  registry.install_package("tests.cold_read", register_failing).unwrap();
  let registry = Arc::new(registry);
  let home = tempfile::tempdir().unwrap();
  let host = CliHost {
    cfg: probe_cfg(ids),
    registry: Arc::clone(&registry),
    repo_root: RepoRoot::new(Some("/synthetic/repo".into())).expect("repo root is valid"),
    base_env: AgentBaseEnvironment {
      values: Env::from([
        ("PATH".to_string(), "/synthetic/gh-wrapper:/bin:/usr/bin".to_string()),
        (
          charliebot_agents::gh_wrapper::WRAPPER_PATH_VAR.to_string(),
          "/synthetic/gh-wrapper/gh".to_string(),
        ),
      ]),
    },
    pool: Arc::new(BackendPool::new(
      Arc::clone(&registry),
      Arc::new(QuotaLedger::open(home.path())),
      Arc::new(ReservationTable::new(true)),
    )),
    startup_stop: StartupStop::default(),
  };
  (home, host)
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
    repo_root: RepoRoot::new(Some("/synthetic/repo".into())).expect("repo root is valid"),
    base_env: AgentBaseEnvironment {
      values: Env::from([
        ("PATH".to_string(), "/synthetic/gh-wrapper:/bin:/usr/bin".to_string()),
        (
          charliebot_agents::gh_wrapper::WRAPPER_PATH_VAR.to_string(),
          "/synthetic/gh-wrapper/gh".to_string(),
        ),
      ]),
    },
    pool: Arc::new(BackendPool::new(
      Arc::clone(&registry),
      Arc::new(QuotaLedger::open(home.path())),
      Arc::new(ReservationTable::new(true)),
    )),
    startup_stop: StartupStop::default(),
  };

  let probe = run_probe(&host, CallClass::Probe, "prompt", "system").await.unwrap();

  assert_eq!(
    probe.attempts,
    [
      ("alpha".to_string(), "RuntimeError: ".to_string()),
      ("beta".to_string(), "RuntimeError: kaput".to_string())
    ]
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
  let pool = Arc::new(BackendPool::new(
    Arc::clone(&registry),
    Arc::new(QuotaLedger::open(home.path())),
    Arc::new(ReservationTable::new(true)),
  ));
  let host = CliHost {
    cfg,
    registry,
    repo_root: RepoRoot::new(Some("/synthetic/repo".into())).expect("repo root is valid"),
    base_env: AgentBaseEnvironment {
      values: Env::from([
        ("PATH".to_string(), "/synthetic/gh-wrapper:/bin:/usr/bin".to_string()),
        (
          charliebot_agents::gh_wrapper::WRAPPER_PATH_VAR.to_string(),
          "/synthetic/gh-wrapper/gh".to_string(),
        ),
      ]),
    },
    pool: Arc::clone(&pool),
    startup_stop: StartupStop::default(),
  };

  let probe = run_probe(&host, CallClass::Probe, "prompt", "system").await.unwrap();

  assert_eq!(
    probe.attempts.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(),
    ["alpha", "beta"],
    "the probe tries every member after a refusal"
  );
  assert!(probe.attempts.iter().all(|(_, error)| error.contains("Failed to authenticate")));
  let state = pool
    .selector(&host.cfg)
    .member_state_reason("alpha", &SelectionContext::new(UtcDateTime::now()))
    .unwrap();
  assert!(state.starts_with("access_refused"), "the refused member is recorded out: {state}");
  assert_eq!(probe.backend_id, None);
  assert_eq!(probe.answer, None);
}

#[tokio::test]
async fn standalone_quota_answer_cools_the_member_and_uses_the_next_one() {
  let (_home, host) = probe_host(["quota-answer", "healthy-answer"]);
  let started = UtcDateTime::now();

  let probe = run_probe(&host, CallClass::Probe, "prompt", "system").await.unwrap();

  assert_eq!(probe.attempts.len(), 1);
  assert_eq!(probe.attempts[0].0, "quota-answer");
  assert!(probe.attempts[0].1.contains("Individual quota reached"));
  assert_eq!(probe.backend_id.as_deref(), Some("healthy-answer"));
  assert_eq!(probe.answer.as_deref(), Some("healthy answer"));

  let selector = host.pool.selector(&host.cfg);
  let out_until = selector
    .cooling_until("quota-answer", &SelectionContext::new(UtcDateTime::now()))
    .unwrap()
    .expect("the standalone quota error cools its member");
  let remaining = (out_until.into_inner() - started.into_inner()).whole_seconds();
  assert!(
    (4_546..=4_549).contains(&remaining),
    "cooldown ends in {remaining}s instead of near 4547s"
  );
}

/// A `cold_read` pool that holds a member without a one-shot of its own answers from that member, which records no
/// failure.
#[tokio::test]
async fn a_member_without_a_one_shot_answers_and_records_no_failure() {
  let (home, mut host) = probe_host(["no-one-shot", "unused"]);
  host.cfg.backends.options[0].backend_type = NO_ONE_SHOT_TYPE.to_string();
  // An agent process starts only when `gh` on its PATH is the agent wrapper.
  let gh = home.path().join("gh");
  std::fs::write(&gh, "#!/bin/sh\n").unwrap();
  std::fs::set_permissions(&gh, Permissions::from_mode(0o755)).unwrap();
  host.base_env.values = Env::from([
    ("PATH".to_string(), format!("{}:/bin:/usr/bin", home.path().display())),
    (charliebot_agents::gh_wrapper::WRAPPER_PATH_VAR.to_string(), gh.display().to_string()),
  ]);

  let probe = run_probe(&host, CallClass::ColdRead, "prompt", "system").await.unwrap();

  assert_eq!(probe.backend_id.as_deref(), Some("no-one-shot"), "{:?}", probe.attempts);
  assert_eq!(probe.answer.as_deref(), Some("agent answer"));
  assert!(probe.attempts.is_empty(), "{:?}", probe.attempts);
  assert!(
    host
      .pool
      .selector(&host.cfg)
      .cooling_until("no-one-shot", &SelectionContext::new(UtcDateTime::now()))
      .unwrap()
      .is_none()
  );
}

/// A member whose turn ends in an error event and an empty error result is held out by the refusal text the error
/// event carries, and a second probe on the same home does not select it.
#[tokio::test]
async fn a_member_refused_by_an_error_event_and_empty_result_is_held_out() {
  let (home, mut host) = probe_host(["spent-turn", "healthy-answer"]);
  // An agent process starts only when `gh` on its PATH is the agent wrapper.
  let gh = home.path().join("gh");
  std::fs::write(&gh, "#!/bin/sh\n").unwrap();
  std::fs::set_permissions(&gh, Permissions::from_mode(0o755)).unwrap();
  host.base_env.values = Env::from([
    ("PATH".to_string(), format!("{}:/bin:/usr/bin", home.path().display())),
    (charliebot_agents::gh_wrapper::WRAPPER_PATH_VAR.to_string(), gh.display().to_string()),
  ]);

  let probe = run_probe(&host, CallClass::Probe, "prompt", "system").await.unwrap();

  assert_eq!(probe.backend_id.as_deref(), Some("healthy-answer"), "{:?}", probe.attempts);
  assert_eq!(probe.attempts.len(), 1, "{:?}", probe.attempts);
  assert!(probe.attempts[0].1.contains("credits balance is too low"), "{:?}", probe.attempts);
  let selector = host.pool.selector(&host.cfg);
  let state =
    selector.member_state_reason("spent-turn", &SelectionContext::new(UtcDateTime::now())).unwrap();
  assert!(state.starts_with("quota_error"), "the refused member is recorded out: {state}");
  assert!(
    selector
      .cooling_until("spent-turn", &SelectionContext::new(UtcDateTime::now()))
      .unwrap()
      .is_some(),
    "the refusal left no cooldown"
  );

  let probe = run_probe(&host, CallClass::Probe, "prompt", "system").await.unwrap();
  assert_eq!(probe.backend_id.as_deref(), Some("healthy-answer"));
  assert!(probe.attempts.is_empty(), "the held member was tried again: {:?}", probe.attempts);
}

#[tokio::test]
async fn quota_discussion_in_a_normal_answer_does_not_cool_its_member() {
  let answers = [
    ("discussion-quota", "FAIL: 页面提到 Individual quota reached 和 quota 限制未作解释"),
    ("discussion-reset", "1. 无\n2. 提到 Resets in 54m34s 的说明不够清楚"),
    ("discussion-quota-word", "quota"),
    ("discussion-rate-limit", "rate limit"),
  ];

  for (id, answer) in answers {
    let (_home, host) = probe_host([id, "unused"]);
    let probe = run_probe(&host, CallClass::Probe, "prompt", "system").await.unwrap();

    assert_eq!(probe.backend_id.as_deref(), Some(id));
    assert_eq!(probe.answer.as_deref(), Some(answer));
    assert!(
      host
        .pool
        .selector(&host.cfg)
        .cooling_until(id, &SelectionContext::new(UtcDateTime::now()))
        .unwrap()
        .is_none(),
      "normal answer {answer:?} unexpectedly cooled its member"
    );
  }
}

/// A host whose two probe members hang: each one-shot waits out the attempt's timeout, then fails.
fn hanging_host(home: &Path) -> CliHost {
  let mut registry = RuntimeHooks::new();
  registry.install_package("tests.cold_read_probe", register_failing).unwrap();
  let registry = Arc::new(registry);
  CliHost {
    cfg: probe_cfg(["hang-a", "hang-b"]),
    registry: Arc::clone(&registry),
    repo_root: RepoRoot::new(Some("/synthetic/repo".into())).expect("repo root is valid"),
    base_env: AgentBaseEnvironment {
      values: Env::from([("PATH".to_string(), "/bin:/usr/bin".to_string())]),
    },
    pool: Arc::new(BackendPool::new(
      Arc::clone(&registry),
      Arc::new(QuotaLedger::open(home)),
      Arc::new(ReservationTable::new(true)),
    )),
    startup_stop: StartupStop::default(),
  }
}

// The clock is paused: the budget and each hung attempt's wait pass in virtual time, so the test takes no wall time.
#[tokio::test(start_paused = true)]
async fn a_cold_read_whose_models_never_answer_ends_at_the_total_limit() {
  let home = tempfile::tempdir().unwrap();
  let host = hanging_host(home.path());
  let budget = ReadBudget::new(Duration::from_millis(200));
  let started = Instant::now();

  let error = run_probe_within(&host, CallClass::Probe, "prompt", "system", &budget)
    .await
    .err()
    .expect("the probe ends at the limit");

  let message = format!("{error:#}");
  assert!(error.is::<ReadBudgetSpent>(), "{message}");
  assert!(message.contains("total limit of 0.2 s"), "{message}");
  assert!(message.contains("hang-a: RuntimeError: no answer before the timeout"), "{message}");
  let waited = started.elapsed();
  assert!(waited >= budget.total(), "the probe gave up before its limit: {waited:?}");
  assert!(waited < PROBE_TIMEOUT, "the probe waited {waited:?}, past one member's own timeout");
}

// The Remaining read's attempt runs to its own 150 s limit; the member after a stopped attempt gets the rest of
// the total.
#[tokio::test(start_paused = true)]
async fn a_remaining_attempt_runs_to_its_limit_and_the_next_member_gets_the_rest_of_the_total() {
  let home = tempfile::tempdir().unwrap();
  let host = hanging_host(home.path());
  let budget = ReadBudget::new(COLD_READ_TOTAL_TIMEOUT);
  let started = Instant::now();

  let error = run_probe_within_limit(
    &host,
    CallClass::Probe,
    "prompt",
    "system",
    &budget,
    REMAINING_PROBE_TIMEOUT,
  )
  .await
  .err()
  .expect("both members hang past the total limit");

  let message = format!("{error:#}");
  assert!(error.is::<ReadBudgetSpent>(), "{message}");
  assert!(message.contains("total limit of 300 s"), "{message}");
  assert!(message.contains("hang-a: RuntimeError: no answer before the timeout"), "{message}");
  assert!(message.contains("hang-b: RuntimeError: no answer before the timeout"), "{message}");
  assert_eq!(
    message.matches("hang-a: ").count(),
    1,
    "hang-a ran again before the total: {message}"
  );
  assert_eq!(
    message.matches("hang-b: ").count(),
    1,
    "hang-b ran again before the total: {message}"
  );
  assert_eq!(started.elapsed(), COLD_READ_TOTAL_TIMEOUT);
}

// An attempt gets less than its limit when less of the total is left: the first member spends the 100 s that remain.
#[tokio::test(start_paused = true)]
async fn a_remaining_attempt_gets_only_the_time_left_in_the_total() {
  let home = tempfile::tempdir().unwrap();
  let host = hanging_host(home.path());
  let budget = ReadBudget::new(Duration::from_secs(100));
  let started = Instant::now();

  let error = run_probe_within_limit(
    &host,
    CallClass::Probe,
    "prompt",
    "system",
    &budget,
    REMAINING_PROBE_TIMEOUT,
  )
  .await
  .err()
  .expect("the first member spends the total");

  let message = format!("{error:#}");
  assert!(error.is::<ReadBudgetSpent>(), "{message}");
  assert!(message.contains("hang-a: RuntimeError: no answer before the timeout"), "{message}");
  assert!(
    !message.contains("hang-b"),
    "the second member ran after the total was spent: {message}"
  );
  assert_eq!(started.elapsed(), Duration::from_secs(100));
}

// The other cold reads keep their own 60 s attempt limit: each hung member is stopped at 60 s.
#[tokio::test(start_paused = true)]
async fn a_cold_read_attempt_still_runs_to_its_60_second_limit() {
  let home = tempfile::tempdir().unwrap();
  let host = hanging_host(home.path());
  let budget = ReadBudget::new(COLD_READ_TOTAL_TIMEOUT);
  let started = Instant::now();

  let probe = run_probe_within(&host, CallClass::Probe, "prompt", "system", &budget).await.unwrap();

  assert_eq!(probe.attempts.len(), 2, "both members were tried");
  assert!(probe.answer.is_none());
  assert_eq!(started.elapsed(), 2 * PROBE_TIMEOUT);
}

/// The duration `text` states, without its trailing text.
fn parse_reset_duration(text: &str) -> Option<Duration> {
  reset_duration_span(text).map(|(duration, _)| duration)
}

#[test]
fn reset_duration_parser_reads_provider_formats() {
  let examples = [
    ("1h15m47s", 4_547),
    ("1h0m16s", 3_616),
    ("54m34s", 3_274),
    ("45s", 45),
    ("2h", 7_200),
    ("1d2h3m4s", 93_784),
  ];
  for (text, seconds) in examples {
    assert_eq!(
      parse_reset_duration(&format!("Resets in {text}.")),
      Some(Duration::from_secs(seconds))
    );
  }

  assert_eq!(parse_reset_duration("rEsEtS   iN  1 H 15 M 47 S."), Some(Duration::from_secs(4_547)));
  assert_eq!(parse_reset_duration("Resets in 1h then try again"), Some(Duration::from_secs(3_600)));
}

#[test]
fn reset_duration_parser_rejects_missing_invalid_and_zero_values() {
  for text in ["no reset time", "Resets in 3w", "Resets in 0s", "Resets in 1h5q", "Resets in 1m2h"]
  {
    assert_eq!(resets_at(text, UtcDateTime::now()), None, "{text}");
  }
}

#[test]
fn reset_duration_becomes_an_absolute_utc_time() {
  let now = UtcDateTime::parse("2026-12-12T10:00:00Z").unwrap();
  let expected = UtcDateTime::from(now.into_inner() + time::Duration::seconds(4_547));

  assert_eq!(resets_at("Resets in 1h15m47s.", now), Some(expected));
}

#[test]
fn each_no_verdict_error_gives_its_own_reason() {
  let spent = budget_left(
    &ReadBudget::new(Duration::ZERO),
    &[("probe".to_string(), "timed out".to_string())],
  )
  .expect_err("a spent budget ends the read");
  let timed_out = no_verdict_reason(&spent);
  assert!(
    timed_out.starts_with("did not answer in time: cold read reached its total limit"),
    "{timed_out}"
  );
  assert!(timed_out.contains("probe: timed out"), "{timed_out}");

  let Err(off_form) = read_until_answer(
    |_| {
      Ok(LightProbe {
        attempts: Vec::new(),
        backend_id: Some("probe".to_string()),
        answer: Some("off".to_string()),
      })
    },
    |_: &str| -> anyhow::Result<()> { Err(anyhow!("answer 5 is not a list")) },
  ) else {
    panic!("three off-form answers end the read");
  };
  assert_eq!(no_verdict_reason(&off_form), "gave three answers the reader could not read");

  let configuration = anyhow!("no probe backend resolvable: backends.calls.probe is unset");
  assert_eq!(
    no_verdict_reason(&configuration),
    "could not start a reader: no probe backend resolvable: backends.calls.probe is unset"
  );
}

#[test]
fn only_the_whole_provider_quota_error_answer_matches() {
  let error = "⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 1h15m47s.";
  assert!(is_standalone_quota_error(error));
  assert!(is_standalone_quota_error(
    "Warning: Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 45s"
  ));
  assert!(is_standalone_quota_error(
    "Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 0s!"
  ));
  assert!(!is_standalone_quota_error(
    "The answer quotes: Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 45s."
  ));
  assert!(!is_standalone_quota_error(
    "Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 45s. More text."
  ));
}

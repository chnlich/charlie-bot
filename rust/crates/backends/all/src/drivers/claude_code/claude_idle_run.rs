//! The compaction run that an idle timer starts, shared by the manager and the worker sessions.

use charliebot_core::logging::AGENTS_LOG_TARGET;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Context;
use charliebot_agents::launch_loop::ChildEnvPolicy;
use charliebot_core::accounts::{CONFIG_DIR_FIELD, ClaudeAccount};
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::model_id;
use charliebot_services::RuntimeHooks;
use charliebot_services::backend::{
  CLAUDE_ACCOUNT_KWARG, CompactionOutcome, CompactionRun, CompactionRunFn, EmitFn, Env,
  IdleStartGate, LaunchArgs,
};
use charliebot_store::run_records::RunKind;
use futures_util::future::BoxFuture;
use serde_json::{Map, json};

use super::{EXCLUDE_DYNAMIC_SECTIONS_FLAG, claude_compaction};

/// The start of a timer's run: the compaction a fired timer runs once its gates hold.
pub type RunFn = Arc<dyn Fn() -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;
/// The fire-time busy check of a timer: `true` when a turn or another run holds the session.
pub type BusyFn = Arc<dyn Fn(&str) -> anyhow::Result<bool> + Send + Sync>;

/// Session identity and turn kind used to construct the resumed Claude process.
pub struct IdleProcessIdentity {
  pub session_id: String,
  pub cc_session_id: String,
  pub run_kind: RunKind,
}

/// Builds the session's resumed Claude command and its selected-account environment.
pub fn build_idle_process(
  registry: Arc<RuntimeHooks>,
  cfg: &CharlieBotConfig,
  option: &BackendOption,
  account: &ClaudeAccount,
  identity: IdleProcessIdentity,
  base_env: &Env,
) -> anyhow::Result<(Vec<String>, Env)> {
  let mut backend_kwargs = Map::new();
  backend_kwargs.insert(
    CLAUDE_ACCOUNT_KWARG.to_string(),
    json!({"label": account.label, (CONFIG_DIR_FIELD): account.config_dir}),
  );
  backend_kwargs.insert("run_kind".to_string(), json!(identity.run_kind));
  backend_kwargs.insert("use_pre_tool_use_guards".to_string(), json!(false));
  let launch = LaunchArgs {
    extra_flags: vec![
      "--resume".to_string(),
      identity.cc_session_id,
      EXCLUDE_DYNAMIC_SECTIONS_FLAG.to_string(),
    ],
    buffer_limit: None,
    instructions_content: None,
    instructions_file: None,
    resume_session_id: None,
    log_dir: None,
    cgroup_session_id: Some(identity.session_id.clone()),
    remote_launch: None,
    backend_kwargs,
    manager_turn: false,
  };
  let built =
    charliebot_agents::backend_types::build_backend(Arc::clone(&registry), option, cfg, launch)?;
  let argv = built.backend.build_command("/compact\n")?;
  let child_env = charliebot_agents::launch_loop::build_child_env(
    base_env,
    &registry,
    ChildEnvPolicy::RegisteredEdits,
    Some(&identity.session_id),
    &Env::new(),
  );
  let env = built.backend.prepare_env(child_env)?;
  Ok((argv, env))
}

/// Arguments and account metadata for one idle compaction.
pub struct IdleRunOptions {
  pub config_dir: String,
  pub cwd: PathBuf,
  pub pre_tokens: Option<i64>,
  pub argv: Vec<String>,
  pub env: Env,
  pub trigger: String,
  pub failure_trigger: Option<String>,
  pub model: String,
  pub family: String,
}

/// Describes the idle event and model identity alongside the built command.
pub fn idle_run_options(
  option: &BackendOption,
  account: &ClaudeAccount,
  cwd: &Path,
  pre_tokens: Option<i64>,
  argv: Vec<String>,
  env: Env,
) -> IdleRunOptions {
  IdleRunOptions {
    config_dir: account.config_dir.clone(),
    cwd: cwd.to_path_buf(),
    pre_tokens,
    argv,
    env,
    trigger: "idle".to_string(),
    failure_trigger: Some("idle".to_string()),
    model: option.model.clone(),
    family: model_id::family(Some(&option.model)),
  }
}

/// The runner the idle hook uses when the queue holds none.
pub fn compaction_runner() -> CompactionRunFn {
  Arc::new(run_real_compaction)
}

fn run_real_compaction<'a>(
  run: CompactionRun<'a>,
) -> BoxFuture<'a, anyhow::Result<CompactionOutcome>> {
  Box::pin(claude_compaction::run_compaction(run))
}

/// The start reservation that an inspection of a timer's session took for its candidate.
pub type ReservationSlot = Arc<Mutex<Option<Arc<AtomicBool>>>>;

/// Gives the candidate that an inspection just made a fresh reservation flag, and returns that flag.
pub fn candidate_reservation(slot: &ReservationSlot) -> Arc<AtomicBool> {
  let reservation = Arc::new(AtomicBool::new(false));
  *slot.lock().expect("idle reservation slot is not poisoned") = Some(Arc::clone(&reservation));
  reservation
}

/// The fire-time busy check: takes the start reservation for the session's candidate, and reads busy when the gate
/// refuses it. The compaction run releases the reservation when it starts.
pub fn busy_check(gate: Arc<dyn IdleStartGate>, slot: ReservationSlot) -> BusyFn {
  Arc::new(move |session_id: &str| {
    let reservation = slot
      .lock()
      .expect("idle reservation slot is not poisoned")
      .clone()
      .context("idle compaction candidate has no reservation state")?;
    let reserved = gate.reserve(session_id)?;
    if reserved {
      reservation.store(true, Ordering::Release);
    }
    Ok(!reserved)
  })
}

/// Everything one compaction run needs, captured when its candidate is inspected.
pub struct IdleRunSpec {
  pub registry: Arc<RuntimeHooks>,
  pub cfg: Arc<CharlieBotConfig>,
  pub option: BackendOption,
  /// The account whose config directory holds the transcript. A candidate that reaches its run has one.
  pub account: Option<ClaudeAccount>,
  pub session_id: String,
  /// The Claude session id that the compaction resumes. A candidate that reaches its run has one.
  pub cc_session_id: Option<String>,
  pub run_kind: RunKind,
  pub cwd: PathBuf,
  pub base_env: Env,
  pub emit: EmitFn,
  pub pre_tokens: Option<i64>,
  pub compaction: CompactionRunFn,
  pub gate: Arc<dyn IdleStartGate>,
  pub reserved: Arc<AtomicBool>,
}

/// The run a fired timer starts: it releases the reservation the fire took, then compacts the session's transcript.
pub fn compaction_run(spec: IdleRunSpec) -> RunFn {
  let spec = Arc::new(spec);
  Arc::new(move || {
    let spec = Arc::clone(&spec);
    Box::pin(async move {
      if spec.reserved.swap(false, Ordering::AcqRel) {
        spec.gate.release(&spec.session_id)?;
      }
      let account = spec.account.as_ref().expect("a compaction candidate has an account");
      let cc_session_id =
        spec.cc_session_id.as_deref().expect("a compaction candidate has a resume id");
      let (argv, env) = build_idle_process(
        Arc::clone(&spec.registry),
        &spec.cfg,
        &spec.option,
        account,
        IdleProcessIdentity {
          session_id: spec.session_id.clone(),
          cc_session_id: cc_session_id.to_string(),
          run_kind: spec.run_kind,
        },
        &spec.base_env,
      )?;
      let run = idle_run_options(&spec.option, account, &spec.cwd, spec.pre_tokens, argv, env);
      let outcome = (spec.compaction)(CompactionRun {
        argv: run.argv,
        env: run.env,
        cwd: &run.cwd,
        config_dir: Path::new(&run.config_dir),
        // The compaction looks the transcript up by the Claude session id. The CharlieBot one stays in
        // `session_cgroup_id` and the `session` log fields.
        session_id: cc_session_id,
        family: &run.family,
        model: &run.model,
        trigger: &run.trigger,
        failure_trigger: run.failure_trigger.as_deref(),
        pre_tokens: run.pre_tokens,
        emit: &spec.emit,
        cfg: &spec.cfg,
        session_cgroup_id: Some(&spec.session_id),
        account_label: &account.label,
        timeout_duration: claude_compaction::CLAUDE_COMPACTION_TIMEOUT,
      })
      .await?;
      if outcome.ok {
        tracing::info!(
          target: AGENTS_LOG_TARGET,
          session = %spec.session_id,
          pre_tokens = ?spec.pre_tokens,
          post_tokens = ?outcome.post_tokens,
          cache_read_tokens = ?outcome.cache_read_tokens,
          account = account.label,
          "claude_idle_compaction_done"
        );
      }
      Ok(())
    }) as BoxFuture<'static, anyhow::Result<()>>
  })
}

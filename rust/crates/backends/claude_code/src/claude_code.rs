//! The cc-claude command, environment, translator, and context reading.

use charliebot_core::logging::AGENTS_LOG_TARGET;
use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context, bail};
use charliebot_registry::backend::{
  AgentBackend, CLAUDE_INSTRUCTIONS_FILE_NAME, CLAUDE_SESSION_ID_FIELD, ContextLimits, Env, ExitedProbe, LaunchArgs,
  Translate, TransportKind,
};
use charliebot_store::run_records::RunKind;
use futures_util::future::BoxFuture;
use nix::sys::signal::Signal;
use serde_json::{Map, Value};
use tokio::io::{AsyncWrite, AsyncWriteExt};

use charliebot_agents::cli_base::{CapturedEvents, SKIP_PERMISSIONS_FLAG};
use charliebot_agents::transport::cgroup::SessionCgroupConfig;
use charliebot_agents::transport::kill::kill_process_group;
use charliebot_agents::transport::spawn::{ChildStdin, SpawnSetup, SpawnSpec, spawn_with_setup};
use charliebot_core::event_types;
use charliebot_core::headers::AUTHORIZATION;
use charliebot_core::int_text;
use charliebot_core::paths::HOME_ENV;
use charliebot_core::proc_status;
use charliebot_core::run_token;
use charliebot_core::subagent::AGENT_TOOL;
use charliebot_core::tempdir::{TempDir, mkdtemp};
use charliebot_core::text_repr::is_truthy;
use charliebot_core::web_search::{MCP_PATH, MCP_SERVER_NAME, TOOL_NAME};

use super::claude_debug_log;
use super::claude_launch;
use super::login_dirs;
use super::midturn_delivery::ClaudeMidturnCodec;
use super::options;
use charliebot_registry::backend::MidturnTranslate;
use charliebot_registry::midturn_delivery::{BACKEND_KWARG, DeliveryState, RUN_ID_KWARG};

pub const HEADLESS_DISALLOWED_TOOLS: &str = concat!(
  "Monitor,ScheduleWakeup,CronCreate,CronDelete,CronList,Workflow,SendMessage,ListAgents,",
  "ShareOnboardingGuide,RemoteTrigger"
);
pub const DISALLOWED_TOOLS_FLAG: &str = "--disallowed-tools";
pub const MCP_CONFIG_FLAG: &str = "--mcp-config";
pub const INSTRUCTIONS_WRITTEN_EVENT: &str = "claude_code_wrote_claude_md";
pub const EXCLUDE_DYNAMIC_SECTIONS_FLAG: &str = "--exclude-dynamic-system-prompt-sections";
const SYNTHETIC_MODEL: &str = "<synthetic>";

/// The run kinds that receive Claude Code's `Agent` tool when subagents are enabled are the manager turn, work runs
/// and improve iterations. Work runs are implement, quick-edit, script-run, verify, cold read and unstepped cron
/// tasks. Review, scheduled steps, one-shot runs and compaction never receive it.
fn receives_agent_tool(run_kind: RunKind) -> bool {
  matches!(run_kind, RunKind::ManagerTurn | RunKind::Work | RunKind::Iteration)
}

/// The `--disallowed-tools` value of one headless run kind. `Agent` is disallowed unless `enable_subagents` is set
/// and the run kind receives it. A review run's list comes from `claude_launch::review_disallowed_tools`, which denies
/// `Read` of image and PDF files unless the backend takes them.
fn headless_disallowed_tools(run_kind: RunKind, enable_subagents: bool, enable_review_image_reads: bool) -> String {
  let mut tools = vec![HEADLESS_DISALLOWED_TOOLS.to_string()];
  match run_kind {
    RunKind::Review => tools.extend(claude_launch::review_disallowed_tools(enable_review_image_reads)),
    RunKind::ManagerTurn | RunKind::Work | RunKind::Iteration | RunKind::ScheduledStep => {
      tools.push("ReportFindings".to_string())
    }
  }
  if !(enable_subagents && receives_agent_tool(run_kind)) {
    tools.push(AGENT_TOOL.to_string());
  }
  tools.join(",")
}

/// Append `tool` to the command's `--disallowed-tools` value.
fn disallow_tool(command: &mut [String], tool: &str) {
  let index = command
    .iter()
    .position(|value| value == DISALLOWED_TOOLS_FLAG)
    .expect("every agent command names its disallowed tools");
  let value = command.get_mut(index + 1).expect("--disallowed-tools always carries a value");
  value.push(',');
  value.push_str(tool);
}

fn headless_command(run_kind: RunKind, enable_subagents: bool, enable_review_image_reads: bool) -> Vec<String> {
  vec![
    "claude".to_string(),
    "-p".to_string(),
    "--output-format".to_string(),
    "stream-json".to_string(),
    "--verbose".to_string(),
    SKIP_PERMISSIONS_FLAG.to_string(),
    DISALLOWED_TOOLS_FLAG.to_string(),
    headless_disallowed_tools(run_kind, enable_subagents, enable_review_image_reads),
  ]
}

/// The `--disallowed-tools` value the headless command carries, for the setup check (`setup_check::setup_step`).
/// It is the work run's list with the subagent switch on, which leaves `Agent` allowed. The errors name the flag
/// and `BASE_COMMAND` in their text.
pub fn base_disallowed_tools() -> Result<String, String> {
  let command = headless_command(RunKind::Work, true, options::ENABLE_REVIEW_IMAGE_READS_DEFAULT);
  let index = command
    .iter()
    .position(|value| value == DISALLOWED_TOOLS_FLAG)
    .ok_or_else(|| "missing --disallowed-tools in BASE_COMMAND".to_string())?;
  command.get(index + 1).cloned().ok_or_else(|| "--disallowed-tools has no value in BASE_COMMAND".to_string())
}

static DECLARED_WINDOW_WARNINGS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

/// Apply the common Claude child edits registered for every agent backend.
pub fn claude_child_env(env: &mut Env) {
  env.remove("CLAUDECODE");
  env.insert("CLAUDE_CODE_DISABLE_AUTO_MEMORY".to_string(), "1".to_string());
}

/// Return Claude's declared window and the reserve used to derive its compact point.
pub fn claude_reading_limits(run_kind: RunKind) -> ContextLimits {
  let mut source = Env::new();
  for name in claude_launch::HEADLESS_FORWARDED_ENV {
    if let Ok(value) = env::var(name) {
      source.insert(name.to_string(), value);
    }
  }
  claude_reading_limits_from(run_kind, &source)
}

/// Return Claude's reading limits for a supplied host environment.
pub fn claude_reading_limits_from(run_kind: RunKind, source: &Env) -> ContextLimits {
  let env = claude_launch::headless_claude_env(run_kind, source);
  let raw_window =
    env.get(claude_launch::AUTO_COMPACT_WINDOW_ENV).expect("headless environment always carries the compact window");
  let window = match parse_positive_integer(raw_window) {
    Some(value) => value,
    None => {
      warn_unparseable_window(raw_window);
      claude_launch::declared_window_by_run_kind(run_kind)
    }
  };
  for name in [claude_launch::AUTOCOMPACT_PCT_OVERRIDE_ENV, claude_launch::MAX_CONTEXT_TOKENS_ENV] {
    if let Some(value) = env.get(name) {
      warn_degraded_window(name, value);
      return ContextLimits { declared_window: Some(window), compact_reserve: None };
    }
  }
  ContextLimits {
    declared_window: Some(window),
    compact_reserve: Some(claude_launch::COMPACT_OUTPUT_RESERVE + claude_launch::COMPACT_CONTEXT_RESERVE),
  }
}

fn parse_positive_integer(raw: &str) -> Option<u64> {
  let (negative, digits) = int_text::int_digits(raw)?;
  if negative {
    return None;
  }
  digits.parse::<u64>().ok().filter(|number| *number > 0)
}

fn warn_unparseable_window(window: &str) {
  let key = format!("window:{window}");
  if remember_warning(key) {
    tracing::warn!(
      target: AGENTS_LOG_TARGET,
      variable = claude_launch::AUTO_COMPACT_WINDOW_ENV,
      window,
      "claude_declared_window_unparseable_window"
    );
  }
}

fn warn_degraded_window(variable: &str, value: &str) {
  let key = format!("degraded:{variable}:{value}");
  if remember_warning(key) {
    tracing::warn!(
      target: AGENTS_LOG_TARGET,
      variable,
      value,
      reason = "forwarded but semantics not modelled; returning declared window without compaction point",
      "claude_declared_window_degraded"
    );
  }
}

fn remember_warning(key: String) -> bool {
  DECLARED_WINDOW_WARNINGS
    .get_or_init(|| Mutex::new(HashSet::new()))
    .lock()
    .expect("declared window warning registry is not poisoned")
    .insert(key)
}

/// The per-process Claude Code CLI backend.
pub struct ClaudeCodeBackend {
  model: Option<String>,
  effort: Option<String>,
  fast_mode: bool,
  enable_subagents: bool,
  /// Whether a review run may read image and PDF files: the backend option's `enable_review_image_reads`.
  enable_review_image_reads: bool,
  use_pre_tool_use_guards: bool,
  run_kind: RunKind,
  claude_session_id: Option<String>,
  claude_config_dir: Option<String>,
  cgroup_session_id: Option<String>,
  cgroup_config: SessionCgroupConfig,
  extra_flags: Vec<String>,
  instructions_file: Option<PathBuf>,
  midturn_delivery: bool,
  midturn_run_id: Option<String>,
  /// The live-input state of this process: its codec and its writes. `None` unless the turn takes live input.
  midturn_state: Option<Arc<DeliveryState>>,
  /// The CharlieBot run id of this manager turn. The read-budget hook entries name it.
  run_id: Option<String>,
  can_delegate: bool,
  /// The run directory that holds the debug record. `prepare_transport` sets it; a launch without a run directory
  /// has no debug flags.
  debug_run_dir: Option<PathBuf>,
}

impl ClaudeCodeBackend {
  #[allow(clippy::too_many_arguments)]
  pub(crate) fn from_launch(
    model: Option<String>,
    effort: Option<String>,
    fast_mode: bool,
    enable_subagents: bool,
    claude_config_dir: Option<String>,
    launch: LaunchArgs,
    cgroup_config: SessionCgroupConfig,
  ) -> anyhow::Result<Self> {
    let run_kind = match launch.backend_kwargs.get("run_kind") {
      None => RunKind::Work,
      Some(Value::String(_)) => serde_json::from_value(launch.backend_kwargs["run_kind"].clone())
        .context("backend_kwargs.run_kind must name a known run kind")?,
      Some(_) => bail!("backend_kwargs.run_kind must be a string"),
    };
    let claude_session_id = launch.backend_kwargs.get(CLAUDE_SESSION_ID_FIELD);
    let claude_session_id = match claude_session_id {
      None | Some(Value::Null) => None,
      Some(Value::String(value)) => Some(value.clone()),
      Some(_) => bail!("claude_session_id must be a string"),
    }
    .filter(|value| !value.is_empty());
    let midturn_delivery = match launch.backend_kwargs.get(BACKEND_KWARG) {
      None | Some(Value::Null) => false,
      Some(Value::Bool(value)) => *value,
      Some(_) => bail!("midturn_delivery must be a boolean"),
    };
    let midturn_run_id = match launch.backend_kwargs.get(RUN_ID_KWARG) {
      None | Some(Value::Null) => None,
      Some(Value::String(value)) => Some(value.clone()),
      Some(_) => bail!("{RUN_ID_KWARG} must be a string"),
    }
    .filter(|value| !value.is_empty());
    let midturn_state = match &midturn_run_id {
      Some(run_id) if midturn_delivery => Some(DeliveryState::new(run_id, Box::new(ClaudeMidturnCodec::new(run_id)))),
      _ => None,
    };
    let run_id = match launch.backend_kwargs.get(event_types::RUN_ID) {
      None | Some(Value::Null) => None,
      Some(Value::String(value)) => Some(value.clone()),
      Some(_) => bail!("backend_kwargs.run_id must be a string"),
    }
    .filter(|value| !value.is_empty());
    let can_delegate = match launch.backend_kwargs.get("can_delegate") {
      None | Some(Value::Null) => false,
      Some(Value::Bool(value)) => *value,
      Some(_) => bail!("backend_kwargs.can_delegate must be a boolean"),
    };
    let use_pre_tool_use_guards = match launch.backend_kwargs.get("use_pre_tool_use_guards") {
      None => true,
      Some(Value::Bool(value)) => *value,
      Some(_) => bail!("backend_kwargs.use_pre_tool_use_guards must be a boolean"),
    };
    Ok(Self {
      model,
      effort: effort.filter(|value| !value.is_empty()),
      fast_mode,
      enable_subagents,
      enable_review_image_reads: options::ENABLE_REVIEW_IMAGE_READS_DEFAULT,
      use_pre_tool_use_guards,
      run_kind,
      claude_session_id,
      claude_config_dir: claude_config_dir.filter(|value| !value.is_empty()),
      cgroup_session_id: launch.cgroup_session_id,
      cgroup_config,
      extra_flags: launch.extra_flags,
      instructions_file: launch.instructions_file,
      midturn_delivery,
      midturn_run_id,
      midturn_state,
      run_id,
      can_delegate,
      debug_run_dir: None,
    })
  }

  /// Set whether a review run may read image and PDF files: the backend option's `enable_review_image_reads`.
  pub fn with_enable_review_image_reads(mut self, enable_review_image_reads: bool) -> Self {
    self.enable_review_image_reads = enable_review_image_reads;
    self
  }

  /// Build the Claude command used by the raw-log runner.
  pub fn build_command(&self, _prompt: &str) -> anyhow::Result<Vec<String>> {
    let mut command = headless_command(self.run_kind, self.enable_subagents, self.enable_review_image_reads);
    if let Some(run_dir) = &self.debug_run_dir {
      command.extend(claude_debug_log::debug_file_flags(run_dir));
    }
    if let Some(session_id) = &self.claude_session_id {
      command.extend(["--session-id".to_string(), session_id.clone()]);
    }
    if let Some(model) = &self.model {
      command.extend(["--model".to_string(), model.clone()]);
    }
    if let Some(effort) = &self.effort {
      command.extend(["--effort".to_string(), effort.clone()]);
    }
    let agent_tool = self.enable_subagents && receives_agent_tool(self.run_kind);
    let mut settings = match self.use_pre_tool_use_guards {
      true => claude_launch::headless_claude_settings(
        self.run_kind,
        self.cgroup_session_id.as_deref(),
        self.run_id.as_deref(),
        agent_tool,
        self.can_delegate,
      )?,
      false => claude_launch::headless_claude_settings_without_guards(
        self.run_kind,
        self.cgroup_session_id.as_deref(),
        self.run_id.as_deref(),
      )?,
    };
    if self.fast_mode {
      settings.insert(claude_launch::FAST_MODE_SETTINGS_KEY.to_string(), Value::Bool(true));
    }
    command.extend(["--settings".to_string(), Value::Object(settings).to_string()]);
    command.extend(self.extra_flags.clone());
    if self.midturn_delivery {
      command.extend(["--input-format".to_string(), "stream-json".to_string(), "--replay-user-messages".to_string()]);
    }
    if let Some(path) = &self.instructions_file {
      command.extend(["--append-system-prompt-file".to_string(), path.to_string_lossy().into_owned()]);
    }
    Ok(command)
  }

  fn prepare_env(&self, env: Env) -> anyhow::Result<Env> {
    let headless = claude_launch::headless_claude_env(self.run_kind, &env);
    let mut env = without_gateway_env(&env);
    env.extend(headless);
    insert_config_dir(self.claude_config_dir.as_deref(), &mut env)?;
    Ok(env)
  }

  /// The model-selection flags of this backend's one-shot: a cc-claude entry names its model with `--model`.
  fn one_shot_model_args(&self) -> Vec<String> {
    match self.model.as_deref().filter(|value| !value.is_empty()) {
      Some(model) => vec!["--model".to_string(), model.to_string()],
      None => Vec::new(),
    }
  }

  fn one_shot_command(&self, system_file: &str) -> Vec<String> {
    one_shot_argv(&self.one_shot_model_args(), system_file)
  }

  async fn run_one_shot(
    &self,
    base_env: &Env,
    prompt: &str,
    system: &str,
    timeout: Option<Duration>,
  ) -> anyhow::Result<String> {
    let system_file = SystemPromptFile::write(system)?;
    let command = self.one_shot_command(&system_file.path);
    let env = one_shot_env_from(self.claude_config_dir.as_deref(), base_env)?;
    run_one_shot_process(&command, &env, prompt, timeout, self.cgroup_session_id.as_deref(), &self.cgroup_config).await
  }
}

/// Run a `claude -p` text one-shot to completion and return its trimmed stdout. The process group is killed on
/// timeout, and a non-zero exit reports the child's stderr.
async fn run_one_shot_process(
  command: &[String],
  env: &Env,
  prompt: &str,
  timeout: Option<Duration>,
  cgroup_session_id: Option<&str>,
  cgroup_config: &SessionCgroupConfig,
) -> anyhow::Result<String> {
  let spec = SpawnSpec::new(
    &command[0],
    command[1..].iter().map(OsString::from).collect(),
    None,
    env.iter().map(|(name, value)| (OsString::from(name), OsString::from(value))).collect::<HashMap<_, _>>(),
    cgroup_session_id.map(str::to_string),
    cgroup_config.clone(),
  );
  let mut child = spawn_with_setup(&spec, None, ChildStdin::Piped, SpawnSetup::ChildSideTurnTree).await?.child;
  let pid = child.id().context("claude CLI did not expose its process id")?;
  let mut stdin = child.stdin.take().context("claude CLI stdin was not piped")?;
  let prompt = prompt.as_bytes().to_vec();
  let stdin_task = tokio::spawn(async move {
    stdin.write_all(&prompt).await?;
    stdin.shutdown().await
  });
  let output_future = child.wait_with_output();
  tokio::pin!(output_future);
  let output = match timeout {
    Some(limit) => match tokio::time::timeout(limit, &mut output_future).await {
      Ok(result) => result?,
      Err(error) => {
        kill_process_group(pid, Signal::SIGKILL);
        let _ = output_future.await;
        stdin_task.abort();
        let _ = stdin_task.await;
        return Err(error.into());
      }
    },
    None => output_future.await?,
  };
  stdin_task.await.context("waiting for claude CLI stdin writer failed")??;
  let exit_code = proc_status::code_of(output.status).expect("an exit status has a code or signal");
  if exit_code != 0 {
    let stderr = String::from_utf8(output.stderr)?;
    bail!("claude CLI failed (exit {exit_code}): {}", stderr.trim());
  }
  Ok(String::from_utf8(output.stdout)?.trim().to_string())
}

/// The `--disallowed-tools` value of a text one-shot: every built-in tool.
fn one_shot_disallowed_tools() -> String {
  "*".to_string()
}

/// The argv of a `claude -p` text one-shot: no session persistence, no built-in or inherited MCP tools, the caller's
/// model flags, and the system prompt file that `--system-prompt-file` reads. The prompt goes to stdin.
fn one_shot_argv(model_args: &[String], system_file: &str) -> Vec<String> {
  let mut command = vec![
    "claude".to_string(),
    "-p".to_string(),
    "--output-format".to_string(),
    "text".to_string(),
    "--no-session-persistence".to_string(),
  ];
  command.extend(model_args.iter().cloned());
  command.extend([
    "--system-prompt-file".to_string(),
    system_file.to_string(),
    "--tools".to_string(),
    String::new(),
    "--strict-mcp-config".to_string(),
    DISALLOWED_TOOLS_FLAG.to_string(),
    one_shot_disallowed_tools(),
  ]);
  command
}

/// The system prompt of one text one-shot, written to a file for `--system-prompt-file`. The file lives in its own
/// temporary directory, which is removed when this guard drops, after the one-shot's process has ended.
struct SystemPromptFile {
  _directory: TempDir,
  path: String,
}

impl SystemPromptFile {
  fn write(system: &str) -> anyhow::Result<Self> {
    let directory = mkdtemp("charliebot-claude-system-")?;
    let file = directory.path().join("system-prompt.txt");
    fs::write(&file, system).with_context(|| format!("writing the claude system prompt file {}", file.display()))?;
    let path = file.into_os_string().into_string().map_err(|path| {
      anyhow::anyhow!("the claude system prompt path is not valid Unicode: {}", Path::new(&path).display())
    })?;
    Ok(Self { _directory: directory, path })
  }
}

impl AgentBackend for ClaudeCodeBackend {
  fn instructions_target(&self) -> Option<(&'static str, &'static str)> {
    Some((CLAUDE_INSTRUCTIONS_FILE_NAME, INSTRUCTIONS_WRITTEN_EVENT))
  }

  fn prepare_transport(&mut self, log_dir: &Path) -> anyhow::Result<()> {
    self.debug_run_dir = Some(log_dir.to_path_buf());
    Ok(())
  }

  fn build_command(&self, prompt: &str) -> anyhow::Result<Vec<String>> {
    ClaudeCodeBackend::build_command(self, prompt)
  }

  fn prepare_env(&self, env: Env) -> anyhow::Result<Env> {
    ClaudeCodeBackend::prepare_env(self, env)
  }

  fn stdin_prompt(&self, prompt: &str) -> Option<String> {
    Some(prompt.to_string())
  }

  fn midturn_run_id(&self) -> Option<String> {
    self.midturn_delivery.then(|| self.midturn_run_id.clone()).flatten()
  }

  fn midturn_state(&self) -> Option<Arc<DeliveryState>> {
    self.midturn_state.clone()
  }

  fn write_stdin_prompt(
    &self,
    stdin: Box<dyn AsyncWrite + Send + Unpin>,
    exited: ExitedProbe,
    prompt: &str,
    _cwd: &Path,
  ) -> Option<BoxFuture<'static, anyhow::Result<()>>> {
    let state = self.midturn_state.clone()?;
    let prompt = prompt.to_string();
    Some(Box::pin(async move { state.write_prompt(stdin, exited, &prompt).await }))
  }

  fn on_event<'a>(&'a self, _event: &'a Value) -> Option<BoxFuture<'a, anyhow::Result<()>>> {
    let state = self.midturn_state.clone()?;
    Some(Box::pin(async move { state.settle_turn().await }))
  }

  fn translator(&self) -> Box<dyn Translate> {
    match self.midturn_state.clone() {
      Some(state) => Box::new(MidturnTranslate(state)),
      None => Box::new(CapturedEvents),
    }
  }

  fn transport(&self) -> TransportKind {
    TransportKind::RawLog
  }

  fn one_shot_text<'a>(
    &'a mut self,
    base_env: &'a Env,
    prompt: &'a str,
    system: &'a str,
    timeout: Option<Duration>,
  ) -> Option<BoxFuture<'a, anyhow::Result<String>>> {
    Some(Box::pin(async move { self.run_one_shot(base_env, prompt, system, timeout).await }))
  }
}

/// One home for every gateway endpoint and model variable. Endpoint backends write the first two names, may write the
/// extra-body and custom-headers names, and `claude_model_env` pins the final five. `CLAUDE_CODE_EXTRA_BODY` is
/// gateway-only: `without_gateway_env` strips it because the official Anthropic API must never receive it.
pub const GATEWAY_ENDPOINT_ENV_NAMES: [&str; 9] = [
  "ANTHROPIC_BASE_URL",
  "ANTHROPIC_AUTH_TOKEN",
  "ANTHROPIC_CUSTOM_HEADERS",
  "CLAUDE_CODE_EXTRA_BODY",
  "ANTHROPIC_MODEL",
  "ANTHROPIC_DEFAULT_OPUS_MODEL",
  "ANTHROPIC_DEFAULT_SONNET_MODEL",
  "ANTHROPIC_DEFAULT_HAIKU_MODEL",
  "CLAUDE_CODE_SUBAGENT_MODEL",
];
pub const GATEWAY_BASE_URL_ENV: &str = GATEWAY_ENDPOINT_ENV_NAMES[0];
pub const GATEWAY_AUTH_TOKEN_ENV: &str = GATEWAY_ENDPOINT_ENV_NAMES[1];
pub const GATEWAY_CUSTOM_HEADERS_ENV: &str = GATEWAY_ENDPOINT_ENV_NAMES[2];
pub const GATEWAY_EXTRA_BODY_ENV: &str = GATEWAY_ENDPOINT_ENV_NAMES[3];
pub const CLAUDE_MODEL_ENV_NAMES: [&str; 5] = [
  GATEWAY_ENDPOINT_ENV_NAMES[4],
  GATEWAY_ENDPOINT_ENV_NAMES[5],
  GATEWAY_ENDPOINT_ENV_NAMES[6],
  GATEWAY_ENDPOINT_ENV_NAMES[7],
  GATEWAY_ENDPOINT_ENV_NAMES[8],
];

/// Every Claude Code model-selection variable pinned to one model: the main model, the opus, sonnet and haiku slot
/// defaults, and the subagent model. An unset slot falls back to a CLI default, so the endpoint backend sets all five.
pub fn claude_model_env(model: &str) -> Env {
  CLAUDE_MODEL_ENV_NAMES.iter().map(|name| (name.to_string(), model.to_string())).collect()
}

/// A copy of `env` without the cc-anthropic-compatible gateway variables.
pub fn without_gateway_env(env: &Env) -> Env {
  env
    .iter()
    .filter(|(name, _)| !GATEWAY_ENDPOINT_ENV_NAMES.contains(&name.as_str()))
    .map(|(name, value)| (name.clone(), value.clone()))
    .collect()
}

/// The one-shot environment of an entry whose account directory is `claude_config_dir`: the base environment without
/// the gateway variables, with the request variables of every Claude Code launch, on that account directory, so a
/// one-shot answers from the account its runs use.
pub fn one_shot_env_from(claude_config_dir: Option<&str>, base_env: &Env) -> anyhow::Result<Env> {
  let mut env = without_gateway_env(base_env);
  claude_launch::insert_request_env(&mut env);
  insert_config_dir(claude_config_dir, &mut env)?;
  Ok(env)
}

/// Point `CLAUDE_CONFIG_DIR` at an entry's account directory, when the entry names one.
fn insert_config_dir(claude_config_dir: Option<&str>, env: &mut Env) -> anyhow::Result<()> {
  if let Some(config_dir) = claude_config_dir {
    let home = env.get(HOME_ENV).map(String::as_str);
    env.insert(
      login_dirs::CLAUDE_CONFIG_DIR_ENV.to_string(),
      login_dirs::config_dir_path(config_dir, home)?.to_string_lossy().into_owned(),
    );
  }
  Ok(())
}

/// The `--mcp-config` value that mounts the server's web search tool over HTTP. The bearer names the run-token
/// variable, which Claude Code expands from the run's environment, so the token stays out of the argv.
pub fn web_search_mcp_config(server_port: u16) -> String {
  let bearer = format!("Bearer ${{{}}}", run_token::RUN_TOKEN_ENV);
  let mut headers = Map::new();
  headers.insert(AUTHORIZATION.to_string(), Value::String(bearer));
  let mut server = Map::new();
  server.insert("type".to_string(), Value::String("http".to_string()));
  server.insert("url".to_string(), Value::String(format!("http://localhost:{server_port}{MCP_PATH}")));
  server.insert("headers".to_string(), Value::Object(headers));
  let mut servers = Map::new();
  servers.insert(MCP_SERVER_NAME.to_string(), Value::Object(server));
  let mut config = Map::new();
  config.insert("mcpServers".to_string(), Value::Object(servers));
  Value::Object(config).to_string()
}

/// Claude Code pointed at an Anthropic-compatible endpoint by environment. The endpoint URL and bearer token ride
/// `ANTHROPIC_BASE_URL` and `ANTHROPIC_AUTH_TOKEN`, and `claude_model_env` pins every model-selection variable, so the
/// command carries no `--model` flag. The command disallows the endpoint's built-in web search and mounts the server's
/// web search tool in its place. Each backend type that names its endpoint builds one of these.
pub struct AnthropicEndpointBackend {
  backend: ClaudeCodeBackend,
  base_url: String,
  auth_token: String,
  model: String,
  server_port: u16,
  context_window: Option<u64>,
  headers: Vec<(String, String)>,
  extra_body: Map<String, Value>,
}

impl AnthropicEndpointBackend {
  /// The backend for `model` at `base_url`, authenticated with `auth_token`. `server_port` is the port of the
  /// CharlieBot server that serves the web search MCP tool. `effort` is the `--effort` level the command carries when
  /// it is set, and `enable_subagents` is the `claude_code.enable_subagents` switch. `launch` carries the per-launch
  /// arguments of [`ClaudeCodeBackend`], such as the session id and the instructions file.
  #[allow(clippy::too_many_arguments)]
  pub fn new(
    base_url: String,
    auth_token: String,
    model: String,
    context_window: Option<u64>,
    effort: Option<String>,
    enable_subagents: bool,
    claude_config_dir: Option<String>,
    server_port: u16,
    launch: LaunchArgs,
    cgroup_config: SessionCgroupConfig,
  ) -> anyhow::Result<Self> {
    let backend =
      ClaudeCodeBackend::from_launch(None, effort, false, enable_subagents, claude_config_dir, launch, cgroup_config)?;
    Ok(Self {
      backend,
      base_url,
      auth_token,
      model,
      server_port,
      context_window,
      headers: Vec::new(),
      extra_body: Map::new(),
    })
  }

  /// Set whether a review run may read image and PDF files: the backend option's `enable_review_image_reads`.
  pub fn with_enable_review_image_reads(mut self, enable_review_image_reads: bool) -> Self {
    self.backend.enable_review_image_reads = enable_review_image_reads;
    self
  }

  /// Route `headers` as `ANTHROPIC_CUSTOM_HEADERS` lines, in the option's order.
  pub fn with_headers(mut self, headers: Vec<(String, String)>) -> Self {
    self.headers = headers;
    self
  }

  /// Merge `extra_body` into every request body as `CLAUDE_CODE_EXTRA_BODY`.
  pub fn with_extra_body(mut self, extra_body: Map<String, Value>) -> Self {
    self.extra_body = extra_body;
    self
  }

  /// The one-shot environment: the environment of this entry's runs, so the one-shot reaches the same endpoint,
  /// model, headers and request body.
  fn one_shot_env(&self, base_env: &Env) -> anyhow::Result<Env> {
    self.prepare_env(base_env.clone())
  }

  /// No `--model` — the model variables select the model — and the entry's `effort` rides `--effort`. The built-in
  /// web search is disallowed in both commands, because the endpoint answers it with a refusal or no search.
  fn one_shot_model_args(&self) -> Vec<String> {
    match self.backend.effort.as_deref() {
      Some(effort) => vec!["--effort".to_string(), effort.to_string()],
      None => Vec::new(),
    }
  }

  fn one_shot_command(&self, system_file: &str) -> Vec<String> {
    let mut command = one_shot_argv(&self.one_shot_model_args(), system_file);
    disallow_tool(&mut command, TOOL_NAME);
    command
  }
}

impl AgentBackend for AnthropicEndpointBackend {
  fn instructions_target(&self) -> Option<(&'static str, &'static str)> {
    self.backend.instructions_target()
  }

  fn prepare_transport(&mut self, log_dir: &Path) -> anyhow::Result<()> {
    self.backend.prepare_transport(log_dir)
  }

  fn build_command(&self, prompt: &str) -> anyhow::Result<Vec<String>> {
    let mut command = self.backend.build_command(prompt)?;
    disallow_tool(&mut command, TOOL_NAME);
    command.extend([MCP_CONFIG_FLAG.to_string(), web_search_mcp_config(self.server_port)]);
    Ok(command)
  }

  fn prepare_env(&self, env: Env) -> anyhow::Result<Env> {
    let mut env = self.backend.prepare_env(env)?;
    env.insert(GATEWAY_BASE_URL_ENV.to_string(), self.base_url.clone());
    env.insert(GATEWAY_AUTH_TOKEN_ENV.to_string(), self.auth_token.clone());
    env.extend(claude_model_env(&self.model));
    if !self.headers.is_empty() {
      env.insert(
        GATEWAY_CUSTOM_HEADERS_ENV.to_string(),
        self.headers.iter().map(|(name, value)| format!("{name}: {value}")).collect::<Vec<_>>().join("\n"),
      );
    }
    if !self.extra_body.is_empty() {
      env.insert(GATEWAY_EXTRA_BODY_ENV.to_string(), Value::Object(self.extra_body.clone()).to_string());
    }
    if let Some(context_window) = self.context_window {
      let window = context_window.to_string();
      env.insert(claude_launch::AUTO_COMPACT_WINDOW_ENV.to_string(), window.clone());
      env.insert(claude_launch::MAX_CONTEXT_TOKENS_ENV.to_string(), window);
      env.remove(claude_launch::AUTOCOMPACT_PCT_OVERRIDE_ENV);
      env.remove(claude_launch::ANTHROPIC_API_KEY_ENV);
      env.remove(claude_launch::CLAUDE_CODE_OAUTH_TOKEN_ENV);
      env.insert(claude_launch::THINKING_DISPLAY_UPDATES_ENV.to_string(), "0".to_string());
    }
    Ok(env)
  }

  fn stdin_prompt(&self, prompt: &str) -> Option<String> {
    self.backend.stdin_prompt(prompt)
  }

  fn midturn_run_id(&self) -> Option<String> {
    self.backend.midturn_run_id()
  }

  fn midturn_state(&self) -> Option<Arc<DeliveryState>> {
    self.backend.midturn_state()
  }

  fn write_stdin_prompt(
    &self,
    stdin: Box<dyn AsyncWrite + Send + Unpin>,
    exited: ExitedProbe,
    prompt: &str,
    cwd: &Path,
  ) -> Option<BoxFuture<'static, anyhow::Result<()>>> {
    self.backend.write_stdin_prompt(stdin, exited, prompt, cwd)
  }

  fn on_event<'a>(&'a self, event: &'a Value) -> Option<BoxFuture<'a, anyhow::Result<()>>> {
    self.backend.on_event(event)
  }

  fn translator(&self) -> Box<dyn Translate> {
    self.backend.translator()
  }

  fn transport(&self) -> TransportKind {
    self.backend.transport()
  }

  fn one_shot_text<'a>(
    &'a mut self,
    base_env: &'a Env,
    prompt: &'a str,
    system: &'a str,
    timeout: Option<Duration>,
  ) -> Option<BoxFuture<'a, anyhow::Result<String>>> {
    Some(Box::pin(async move {
      let system_file = SystemPromptFile::write(system)?;
      let command = self.one_shot_command(&system_file.path);
      let env = self.one_shot_env(base_env)?;
      run_one_shot_process(
        &command,
        &env,
        prompt,
        timeout,
        self.backend.cgroup_session_id.as_deref(),
        &self.backend.cgroup_config,
      )
      .await
    }))
  }
}

/// Detect visible replies authored by a model outside the configured model family.
pub fn out_of_family_served_models(events: &[Value], configured_model: &str) -> Vec<String> {
  if configured_model.is_empty() {
    return Vec::new();
  }
  let mut seen = HashSet::new();
  let mut served = Vec::new();
  for event in events {
    if event.get(event_types::PARENT_TOOL_USE_ID).is_some_and(is_truthy)
      || event.get("type").and_then(Value::as_str) != Some(event_types::ASSISTANT)
    {
      continue;
    }
    let Some(message) = event.get("message").and_then(Value::as_object) else {
      continue;
    };
    let Some(model) = message.get("model").and_then(Value::as_str) else {
      continue;
    };
    if model.is_empty() || model == SYNTHETIC_MODEL {
      continue;
    }
    let Some(blocks) = message.get("content").and_then(Value::as_array) else {
      continue;
    };
    if !blocks.iter().any(|block| block.get("type").and_then(Value::as_str) == Some("text")) {
      continue;
    }
    if same_model_family(model, configured_model) || !seen.insert(model.to_string()) {
      continue;
    }
    served.push(model.to_string());
  }
  served
}

fn same_model_family(served: &str, configured: &str) -> bool {
  let served = strip_date_suffix(served);
  let configured = strip_date_suffix(configured);
  let (shorter, longer) = if served.len() <= configured.len() { (served, configured) } else { (configured, served) };
  longer == shorter || longer.strip_prefix(shorter).is_some_and(|tail| tail.starts_with('-'))
}

fn strip_date_suffix(model: &str) -> &str {
  if let Some((prefix, suffix)) = model.rsplit_once('-')
    && suffix.len() == 8
    && suffix.bytes().all(|byte| byte.is_ascii_digit())
  {
    prefix
  } else {
    model
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::test_support::{inherited_env, recorded_env, recorded_lines, stage_fake_claude};
  use charliebot_core::event_types::SKILL_TOOL;

  /// The launch kwargs of a worker run `worker-run`, which its compaction-context hook names.
  fn worker_run_kwargs() -> Map<String, Value> {
    serde_json::json!({"run_id": "worker-run"}).as_object().unwrap().clone()
  }

  /// The SessionStart entry of the worker run in session `worker-session`: one compaction-context command per slot.
  fn worker_session_start_json() -> String {
    let slots: Vec<String> = (1..=claude_launch::COMPACTION_CONTEXT_SLOTS)
      .map(|slot| {
        let command = format!("charliebot compaction-context --session worker-session --slot {slot} --run worker-run");
        format!(r#"{{"type":"command","command":"{command}"}}"#)
      })
      .collect();
    format!(r#""SessionStart":[{{"matcher":"compact","hooks":[{}]}}]"#, slots.join(","))
  }

  #[test]
  fn command_has_headless_settings_and_stdin_prompt() {
    let backend = ClaudeCodeBackend::from_launch(
      Some("claude-fable-5-1".to_string()),
      Some("high".to_string()),
      true,
      false,
      None,
      LaunchArgs {
        extra_flags: vec!["--resume".to_string(), "resume-id".to_string()],
        buffer_limit: None,
        instructions_content: None,
        instructions_file: None,
        resume_session_id: None,
        log_dir: None,
        cgroup_session_id: Some("worker-session".to_string()),
        remote_launch: None,
        backend_kwargs: worker_run_kwargs(),
        manager_turn: false,
      },
      SessionCgroupConfig::disabled(),
    )
    .unwrap();
    let command = backend.build_command("prompt").unwrap();
    let settings = command[command.iter().position(|value| value == "--settings").unwrap() + 1].clone();
    assert_eq!(command[0], "claude");
    assert!(command.windows(2).any(|pair| pair == ["--model", "claude-fable-5-1"]));
    assert!(command.windows(2).any(|pair| pair == ["--effort", "high"]));
    assert!(command.windows(2).any(|pair| pair == ["--resume", "resume-id"]));
    assert_eq!(
      settings,
      format!(
        concat!(
          r#"{{"disableClaudeAiConnectors":true,"syncClaudeAiSkills":false,"disableBundledSkills":true,"hooks":{{{}"#,
          r#","PreToolUse":[{{"matcher":"Bash","hooks":[{{"type":"command","command":"charliebot wait-guard"}}"#,
          r#",{{"type":"command","command":"charliebot scan-guard"}}"#,
          r#",{{"type":"command","command":"charliebot kill-guard"}},{{"type":"command","command":"charliebot foreground-cap"}}]}},{{"matcher":"Write|Edit|MultiEdit|NotebookEdit","hooks":[{{"type":"command","command":"charliebot scan-guard"}}]}}]}},"fastMode":true}}"#
        ),
        worker_session_start_json()
      )
    );
    assert_eq!(AgentBackend::stdin_prompt(&backend, "prompt").as_deref(), Some("prompt"));
  }

  #[test]
  fn manager_turn_settings_install_six_compaction_context_slots_and_the_read_budget_hooks() {
    let backend = ClaudeCodeBackend::from_launch(
      None,
      None,
      false,
      true,
      None,
      LaunchArgs {
        extra_flags: Vec::new(),
        buffer_limit: None,
        instructions_content: None,
        instructions_file: None,
        resume_session_id: None,
        log_dir: None,
        cgroup_session_id: Some("manager-session".to_string()),
        remote_launch: None,
        backend_kwargs: serde_json::json!({"run_kind": "manager_turn", "run_id": "manager-run", "can_delegate": true})
          .as_object()
          .unwrap()
          .clone(),
        manager_turn: false,
      },
      SessionCgroupConfig::disabled(),
    )
    .unwrap();
    let command = backend.build_command("hi").unwrap();
    let settings = command[command.iter().position(|value| value == "--settings").unwrap() + 1].clone();
    assert_eq!(command.iter().filter(|value| **value == "--settings").count(), 1);
    let settings: Value = serde_json::from_str(&settings).unwrap();
    let mut without_hooks = settings.as_object().unwrap().clone();
    without_hooks.remove("hooks");
    assert_eq!(
      without_hooks,
      serde_json::json!({"disableClaudeAiConnectors": true, "syncClaudeAiSkills": false}).as_object().unwrap().clone()
    );
    let [compaction, read_budget] = settings["hooks"]["SessionStart"].as_array().unwrap().as_slice() else {
      panic!("the compaction-context entry and the read-budget entry");
    };
    assert_eq!(compaction["matcher"], "compact");
    let hooks = compaction["hooks"].as_array().unwrap();
    assert!(hooks.iter().all(|hook| hook["type"] == "command"));
    let commands: Vec<&str> = hooks.iter().map(|hook| hook["command"].as_str().unwrap()).collect();
    let expected: Vec<String> =
      (1..=6).map(|slot| format!("charliebot compaction-context --session manager-session --slot {slot}")).collect();
    assert_eq!(commands, expected);
    let read_budget_command =
      "charliebot read-budget --session manager-session --run manager-run --agent-tool --can-delegate";
    assert_eq!(
      read_budget,
      &serde_json::json!({"matcher": "compact", "hooks": [{"type": "command", "command": read_budget_command}]})
    );
    assert_eq!(
      settings["hooks"]["PreToolUse"],
      serde_json::json!([{
        "matcher": "Bash",
        "hooks": [
          {"type": "command", "command": "charliebot wait-guard"},
          {"type": "command", "command": "charliebot scan-guard"},
          {"type": "command", "command": "charliebot kill-guard"},
          {"type": "command", "command": "charliebot foreground-cap"}
        ]
      }, {"matcher": "Write|Edit|MultiEdit|NotebookEdit", "hooks": [
        {"type": "command", "command": "charliebot scan-guard"}
      ]}])
    );
    let per_result =
      serde_json::json!([{"matcher": "*", "hooks": [{"type": "command", "command": read_budget_command}]}]);
    assert_eq!(&settings["hooks"]["PostToolUse"], &per_result);
    assert_eq!(&settings["hooks"]["PostToolUseFailure"], &per_result);
  }

  #[test]
  fn manager_turn_settings_require_the_charliebot_run_id() {
    let error =
      claude_launch::headless_claude_settings(RunKind::ManagerTurn, Some("manager-session"), None, false, false)
        .unwrap_err();
    assert!(error.to_string().contains("require a CharlieBot run id"), "{error}");
  }

  #[test]
  fn headless_settings_install_guards_by_run_kind() {
    let both = serde_json::json!([{
      "matcher": "Bash",
      "hooks": [
        {"type": "command", "command": "charliebot wait-guard"},
        {"type": "command", "command": "charliebot scan-guard"},
        {"type": "command", "command": "charliebot kill-guard"},
        {"type": "command", "command": "charliebot foreground-cap"}
      ]
    }, {"matcher": "Write|Edit|MultiEdit|NotebookEdit", "hooks": [
      {"type": "command", "command": "charliebot scan-guard"}
    ]}]);
    for run_kind in [RunKind::ManagerTurn, RunKind::Work, RunKind::Review, RunKind::Iteration] {
      let settings =
        claude_launch::headless_claude_settings(run_kind, Some("manager-session"), Some("manager-run"), false, false)
          .unwrap();
      assert_eq!(settings["hooks"]["PreToolUse"], both, "{run_kind:?}");
    }
    let scan_only = serde_json::json!([{
      "matcher": "Bash",
      "hooks": [
        {"type": "command", "command": "charliebot scan-guard"},
        {"type": "command", "command": "charliebot kill-guard"},
        {"type": "command", "command": "charliebot foreground-cap"}
      ]
    }, {"matcher": "Write|Edit|MultiEdit|NotebookEdit", "hooks": [
      {"type": "command", "command": "charliebot scan-guard"}
    ]}]);
    let settings = claude_launch::headless_claude_settings(
      RunKind::ScheduledStep,
      Some("scheduled-session"),
      Some("scheduled-run"),
      false,
      false,
    )
    .unwrap();
    assert_eq!(settings["hooks"]["PreToolUse"], scan_only);
    let settings = claude_launch::headless_claude_settings_without_guards(
      RunKind::ScheduledStep,
      Some("scheduled-session"),
      Some("scheduled-run"),
    )
    .unwrap();
    assert_eq!(
      settings["hooks"]["PreToolUse"],
      serde_json::json!([{
        "matcher": "Bash",
        "hooks": [{"type": "command", "command": "charliebot foreground-cap"}]
      }]),
      "a run without guards still carries the foreground cap"
    );
  }

  /// A worker run's settings name its run id in the compaction-context hook, on both launch paths, and a worker run
  /// without a run id does not start.
  #[test]
  fn worker_settings_name_the_run_in_the_compaction_context_hook_and_require_it() {
    for run_kind in [RunKind::Work, RunKind::Review, RunKind::Iteration, RunKind::ScheduledStep] {
      let guarded =
        claude_launch::headless_claude_settings(run_kind, Some("worker-session"), Some("worker-run"), false, false)
          .unwrap();
      let unguarded =
        claude_launch::headless_claude_settings_without_guards(run_kind, Some("worker-session"), Some("worker-run"))
          .unwrap();
      for settings in [guarded, unguarded] {
        let command = &settings["hooks"]["SessionStart"][0]["hooks"][5]["command"];
        assert_eq!(
          command, "charliebot compaction-context --session worker-session --slot 6 --run worker-run",
          "{run_kind:?}"
        );
      }
    }
    assert!(
      claude_launch::headless_claude_settings(RunKind::Work, Some("worker-session"), None, false, false).is_err(),
      "a worker launch without a run id must not start"
    );
    assert!(
      claude_launch::headless_claude_settings_without_guards(RunKind::Work, Some("worker-session"), None).is_err()
    );
  }

  #[test]
  fn manager_turn_settings_require_the_charliebot_session_id() {
    let backend = ClaudeCodeBackend::from_launch(
      None,
      None,
      false,
      false,
      None,
      LaunchArgs {
        extra_flags: Vec::new(),
        buffer_limit: None,
        instructions_content: None,
        instructions_file: None,
        resume_session_id: None,
        log_dir: None,
        cgroup_session_id: None,
        remote_launch: None,
        backend_kwargs: serde_json::json!({"run_kind": "manager_turn"}).as_object().unwrap().clone(),
        manager_turn: false,
      },
      SessionCgroupConfig::disabled(),
    )
    .unwrap();
    let error = backend.build_command("hi").unwrap_err();
    assert!(format!("{error:#}").contains("require a CharlieBot session id"), "{error:#}");
  }

  #[test]
  fn anthropic_endpoint_sets_the_endpoint_and_pins_every_model_variable_without_a_flag() {
    let backend = AnthropicEndpointBackend::new(
      "http://localhost:8123/api/anthropic-proxy/openai-compatible/cc-synthetic".to_string(),
      "synthetic-token".to_string(),
      "synthetic/model-1".to_string(),
      Some(409_600),
      None,
      false,
      None,
      8123,
      LaunchArgs {
        extra_flags: vec!["--resume".to_string(), "resume-id".to_string()],
        buffer_limit: None,
        instructions_content: None,
        instructions_file: None,
        resume_session_id: None,
        log_dir: None,
        cgroup_session_id: Some("worker-session".to_string()),
        remote_launch: None,
        backend_kwargs: worker_run_kwargs(),
        manager_turn: false,
      },
      SessionCgroupConfig::disabled(),
    )
    .unwrap();
    let command = backend.build_command("prompt").unwrap();
    assert!(!command.iter().any(|value| value == "--model"));
    assert!(command.windows(2).any(|pair| pair == ["--resume", "resume-id"]));

    let env = backend
      .prepare_env(Env::from([
        ("PATH".to_string(), "/synthetic/bin".to_string()),
        (claude_launch::AUTO_COMPACT_WINDOW_ENV.to_string(), "345000".to_string()),
        (claude_launch::AUTOCOMPACT_PCT_OVERRIDE_ENV.to_string(), "80".to_string()),
        (claude_launch::MAX_CONTEXT_TOKENS_ENV.to_string(), "100000".to_string()),
        ("CLAUDE_CODE_THINKING_DISPLAY_UPDATES".to_string(), "1".to_string()),
        ("ANTHROPIC_API_KEY".to_string(), "inherited-value".to_string()),
        ("CLAUDE_CODE_OAUTH_TOKEN".to_string(), "inherited-value".to_string()),
      ]))
      .unwrap();
    assert_eq!(env["ANTHROPIC_BASE_URL"], "http://localhost:8123/api/anthropic-proxy/openai-compatible/cc-synthetic");
    assert_eq!(env["ANTHROPIC_AUTH_TOKEN"], "synthetic-token");
    for name in ["ANTHROPIC_MODEL", "ANTHROPIC_DEFAULT_OPUS_MODEL", "ANTHROPIC_DEFAULT_SONNET_MODEL"] {
      assert_eq!(env[name], "synthetic/model-1");
    }
    assert_eq!(env["ANTHROPIC_DEFAULT_HAIKU_MODEL"], "synthetic/model-1");
    assert_eq!(env["CLAUDE_CODE_SUBAGENT_MODEL"], "synthetic/model-1");
    assert_eq!(env[claude_launch::AUTO_COMPACT_WINDOW_ENV], "409600");
    assert_eq!(env[claude_launch::MAX_CONTEXT_TOKENS_ENV], "409600");
    assert!(!env.contains_key(claude_launch::AUTOCOMPACT_PCT_OVERRIDE_ENV));
    assert!(!env.contains_key("ANTHROPIC_API_KEY"));
    assert!(!env.contains_key("CLAUDE_CODE_OAUTH_TOKEN"));
    assert_eq!(env["CLAUDE_CODE_THINKING_DISPLAY_UPDATES"], "0");
    assert_eq!(env["PATH"], "/synthetic/bin");
  }

  #[test]
  fn prepare_env_strips_an_inherited_cc_anthropic_compatible_worker_env() {
    let backend = ClaudeCodeBackend::from_launch(
      Some("claude-opus-4-8".to_string()),
      None,
      false,
      false,
      None,
      LaunchArgs {
        extra_flags: Vec::new(),
        buffer_limit: None,
        instructions_content: None,
        instructions_file: None,
        resume_session_id: None,
        log_dir: None,
        cgroup_session_id: None,
        remote_launch: None,
        backend_kwargs: Map::new(),
        manager_turn: false,
      },
      SessionCgroupConfig::disabled(),
    )
    .unwrap();
    let mut inherited = Env::new();
    for name in GATEWAY_ENDPOINT_ENV_NAMES {
      inherited.insert(name.to_string(), "inherited-gateway-value".to_string());
    }
    inherited.insert("PATH".to_string(), "/usr/bin".to_string());
    inherited.insert("UNRELATED".to_string(), "kept".to_string());

    let env = AgentBackend::prepare_env(&backend, inherited).unwrap();

    for name in GATEWAY_ENDPOINT_ENV_NAMES {
      assert!(!env.contains_key(name), "{name} survived the preparation");
    }
    assert_eq!(env["PATH"], "/usr/bin");
    assert_eq!(env["UNRELATED"], "kept");
  }

  #[ignore = "integration"]
  #[tokio::test]
  async fn one_shot_text_spawns_claude_without_the_gateway_variables() {
    let root = tempfile::tempdir().unwrap();
    let (bin, argv, env_file) = stage_fake_claude(root.path());
    let mut base_env = inherited_env(&bin);
    for name in GATEWAY_ENDPOINT_ENV_NAMES {
      base_env.insert(name.to_string(), "inherited-gateway-value".to_string());
    }
    base_env.insert("CLAUDE_CODE_EXTRA_BODY".to_string(), "inherited-gateway-value".to_string());
    base_env.insert("UNRELATED_INHERITED_VAR".to_string(), "kept".to_string());
    let mut backend = ClaudeCodeBackend::from_launch(
      Some("claude-haiku-5-5".to_string()),
      None,
      false,
      false,
      None,
      LaunchArgs {
        extra_flags: Vec::new(),
        buffer_limit: None,
        instructions_content: None,
        instructions_file: None,
        resume_session_id: None,
        log_dir: None,
        cgroup_session_id: None,
        remote_launch: None,
        backend_kwargs: Map::new(),
        manager_turn: false,
      },
      zero_limits(),
    )
    .unwrap();

    assert_eq!(backend.one_shot_text(&base_env, "prompt", "system", None).unwrap().await.unwrap(), "ok");

    let args = recorded_lines(&argv);
    assert_eq!(args[args.iter().position(|value| value == "--model").unwrap() + 1], "claude-haiku-5-5");
    let env = recorded_env(&env_file);
    for name in GATEWAY_ENDPOINT_ENV_NAMES {
      assert!(!env.contains_key(name), "{name} reached the one-shot spawn");
    }
    assert!(!env.contains_key("CLAUDE_CODE_EXTRA_BODY"));
    assert_eq!(env["UNRELATED_INHERITED_VAR"], "kept");
  }

  /// The one-shot spawns on the entry's account directory, the one its runs use, so a resolved account is not dropped.
  #[ignore = "integration"]
  #[tokio::test]
  async fn one_shot_text_runs_on_the_entry_account_dir() {
    let root = tempfile::tempdir().unwrap();
    let (bin, _argv, env_file) = stage_fake_claude(root.path());
    let base_env = inherited_env(&bin);
    let mut backend = ClaudeCodeBackend::from_launch(
      Some("claude-haiku-5-5".to_string()),
      None,
      false,
      false,
      Some("/synthetic/account-dir".to_string()),
      LaunchArgs::default(),
      zero_limits(),
    )
    .unwrap();

    assert_eq!(backend.one_shot_text(&base_env, "prompt", "system", None).unwrap().await.unwrap(), "ok");
    assert_eq!(recorded_env(&env_file)["CLAUDE_CONFIG_DIR"], "/synthetic/account-dir");
  }

  /// A 200 KiB prompt reaches claude on stdin, and a 200 KiB system prompt is named by a file. No argv element is over
  /// 128 KiB. The stub records stdin to `stdin.txt` under the same root.
  #[ignore = "integration"]
  #[tokio::test]
  async fn one_shot_text_sends_a_200_kib_prompt_on_stdin_and_the_system_prompt_by_file() {
    const MAX_ARGUMENT_BYTES: usize = 128 * 1024;
    let root = tempfile::tempdir().unwrap();
    let (bin, argv, _env_file) = stage_fake_claude(root.path());
    let base_env = inherited_env(&bin);
    let mut backend = ClaudeCodeBackend::from_launch(
      Some("claude-haiku-5-5".to_string()),
      None,
      false,
      false,
      None,
      LaunchArgs {
        extra_flags: Vec::new(),
        buffer_limit: None,
        instructions_content: None,
        instructions_file: None,
        resume_session_id: None,
        log_dir: None,
        cgroup_session_id: None,
        remote_launch: None,
        backend_kwargs: Map::new(),
        manager_turn: false,
      },
      zero_limits(),
    )
    .unwrap();
    let prompt = "\u{fc}".repeat(100 * 1024);
    let system = "\u{e9}".repeat(100 * 1024);

    assert_eq!(backend.one_shot_text(&base_env, &prompt, &system, None).unwrap().await.unwrap(), "ok");

    let args = recorded_lines(&argv);
    assert!(args.iter().all(|argument| argument.len() <= MAX_ARGUMENT_BYTES), "{args:?}");
    assert!(args.contains(&"--system-prompt-file".to_string()), "{args:?}");
    assert_eq!(fs::read_to_string(root.path().join("stdin.txt")).unwrap(), prompt);
  }

  fn zero_limits() -> SessionCgroupConfig {
    SessionCgroupConfig::disabled()
  }

  #[test]
  fn endpoint_env_overrides_every_inherited_gateway_variable() {
    let backend = AnthropicEndpointBackend::new(
      "http://localhost:8123/api/anthropic-proxy".to_string(),
      "no-auth".to_string(),
      "synthetic/model-1".to_string(),
      None,
      None,
      false,
      None,
      8123,
      LaunchArgs {
        extra_flags: Vec::new(),
        buffer_limit: None,
        instructions_content: None,
        instructions_file: None,
        resume_session_id: None,
        log_dir: None,
        cgroup_session_id: None,
        remote_launch: None,
        backend_kwargs: Map::new(),
        manager_turn: false,
      },
      SessionCgroupConfig::disabled(),
    )
    .unwrap();
    let mut inherited = Env::new();
    for name in GATEWAY_ENDPOINT_ENV_NAMES {
      inherited.insert(name.to_string(), "inherited-gateway-value".to_string());
    }

    let env = AgentBackend::prepare_env(&backend, inherited).unwrap();

    assert_eq!(env[GATEWAY_BASE_URL_ENV], "http://localhost:8123/api/anthropic-proxy");
    assert_eq!(env[GATEWAY_AUTH_TOKEN_ENV], "no-auth");
    for name in CLAUDE_MODEL_ENV_NAMES {
      assert_eq!(env[name], "synthetic/model-1");
    }
    // The headers variable is stripped too: an inherited one must not survive the preparation.
    assert!(!env.contains_key(GATEWAY_CUSTOM_HEADERS_ENV));
  }

  #[test]
  fn claude_model_env_sets_exactly_five_model_variables() {
    assert_eq!(
      claude_model_env("synthetic/model-1"),
      Env::from([
        ("ANTHROPIC_MODEL".to_string(), "synthetic/model-1".to_string()),
        ("ANTHROPIC_DEFAULT_OPUS_MODEL".to_string(), "synthetic/model-1".to_string()),
        ("ANTHROPIC_DEFAULT_SONNET_MODEL".to_string(), "synthetic/model-1".to_string()),
        ("ANTHROPIC_DEFAULT_HAIKU_MODEL".to_string(), "synthetic/model-1".to_string()),
        ("CLAUDE_CODE_SUBAGENT_MODEL".to_string(), "synthetic/model-1".to_string()),
      ])
    );
  }

  #[test]
  fn headless_environment_forwards_host_settings_and_pins_defaults() {
    let source = Env::from([
      ("PATH".to_string(), "/synthetic/bin".to_string()),
      (claude_launch::AUTO_COMPACT_WINDOW_ENV.to_string(), "300000".to_string()),
      ("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE".to_string(), "0.7".to_string()),
    ]);
    let result = claude_launch::headless_claude_env(RunKind::Work, &source);
    assert_eq!(result["CLAUDE_CODE_DISABLE_BACKGROUND_TASKS"], "1");
    assert_eq!(result["BASH_DEFAULT_TIMEOUT_MS"], "900000");
    assert_eq!(result["BASH_MAX_TIMEOUT_MS"], "900000");
    assert_eq!(result["API_TIMEOUT_MS"], "600000");
    assert_eq!(result["CLAUDE_CODE_DISABLE_NONSTREAMING_FALLBACK"], "1");
    assert_eq!(result["CLAUDE_CODE_DISABLE_ADVISOR_TOOL"], "1");
    assert_eq!(result[claude_launch::AUTO_COMPACT_WINDOW_ENV], "300000");
    assert_eq!(result["CLAUDE_AUTOCOMPACT_PCT_OVERRIDE"], "0.7");
    assert!(!result.contains_key(claude_launch::SIMPLE_SYSTEM_PROMPT_ENV));
  }

  /// A one-shot `claude -p` call reads the request variables of every Claude Code launch from the same owner as a
  /// run, so a stream break ends it with an error instead of a non-streamed re-send.
  #[test]
  fn one_shot_environment_carries_the_request_variables_of_every_launch() {
    let env = one_shot_env_from(None, &Env::from([("PATH".to_string(), "/synthetic/bin".to_string())])).unwrap();
    assert_eq!(env["API_TIMEOUT_MS"], "600000");
    assert_eq!(env["CLAUDE_CODE_DISABLE_NONSTREAMING_FALLBACK"], "1");
    assert_eq!(env["PATH"], "/synthetic/bin");
  }

  #[test]
  fn reading_limits_use_host_window_and_drop_unknown_compact_reserve() {
    let source = Env::from([
      (claude_launch::AUTO_COMPACT_WINDOW_ENV.to_string(), "300000".to_string()),
      (claude_launch::MAX_CONTEXT_TOKENS_ENV.to_string(), "200000".to_string()),
    ]);
    assert_eq!(
      claude_reading_limits_from(RunKind::Work, &source),
      ContextLimits { declared_window: Some(300_000), compact_reserve: None }
    );
  }

  #[test]
  fn reading_limits_parse_integer_whitespace_sign_and_separators() {
    let source = Env::from([(claude_launch::AUTO_COMPACT_WINDOW_ENV.to_string(), " +300_000 ".to_string())]);
    assert_eq!(
      claude_reading_limits_from(RunKind::Work, &source),
      ContextLimits { declared_window: Some(300_000), compact_reserve: Some(33_000) }
    );
  }

  #[test]
  fn out_of_family_detector_uses_visible_main_chain_text_models_once() {
    let events = [
      serde_json::json!({"type":"assistant","message":{"model":"claude-fable-5-1","content":[{"type":"text"}]}}),
      serde_json::json!({"type":"assistant","message":{"model":"claude-opus-4-8","content":[{"type":"text"}]}}),
      serde_json::json!({"type":"assistant","message":{"model":"claude-opus-4-8","content":[{"type":"text"}]}}),
      serde_json::json!({"type":"assistant","parent_tool_use_id":"tool","message":{"model":"claude-haiku-4-5","content":[{"type":"text"}]}}),
      serde_json::json!({"type":"assistant","message":{"model":"<synthetic>","content":[{"type":"text"}]}}),
    ];
    assert_eq!(out_of_family_served_models(&events, "claude-fable-5-1"), ["claude-opus-4-8"]);
  }

  #[test]
  fn cli_native_one_shot_uses_text_mode_and_no_session_persistence() {
    let command = one_shot_argv(&["--model".to_string(), "claude-fable-5-1".to_string()], "/synthetic/system.txt");
    let disallowed = one_shot_disallowed_tools();
    assert_eq!(
      command,
      [
        "claude",
        "-p",
        "--output-format",
        "text",
        "--no-session-persistence",
        "--model",
        "claude-fable-5-1",
        "--system-prompt-file",
        "/synthetic/system.txt",
        "--tools",
        "",
        "--strict-mcp-config",
        "--disallowed-tools",
        disallowed.as_str()
      ]
    );
  }

  /// A 200 KiB system prompt reaches claude through its file: the argv carries the path, and the file holds the text.
  #[test]
  fn a_200_kib_system_prompt_is_read_from_a_file_and_no_argv_element_carries_it() {
    const MAX_ARGUMENT_BYTES: usize = 128 * 1024;
    let system = "\u{fc}".repeat(100 * 1024);
    let file = SystemPromptFile::write(&system).unwrap();
    assert_eq!(fs::read_to_string(&file.path).unwrap(), system);
    let command = one_shot_argv(&[], &file.path);
    assert!(command.iter().all(|argument| argument.len() <= MAX_ARGUMENT_BYTES), "{command:?}");
  }

  /// The two commands of `cc-claude`: the built-in web search stays available, and the endpoint backend's extra
  /// tool changes neither command.
  #[test]
  fn claude_code_commands_carry_the_headless_and_one_shot_tool_lists() {
    let backend = ClaudeCodeBackend::from_launch(
      None,
      None,
      false,
      false,
      None,
      LaunchArgs {
        extra_flags: Vec::new(),
        buffer_limit: None,
        instructions_content: None,
        instructions_file: None,
        resume_session_id: None,
        log_dir: None,
        cgroup_session_id: Some("worker-session".to_string()),
        remote_launch: None,
        backend_kwargs: worker_run_kwargs(),
        manager_turn: false,
      },
      SessionCgroupConfig::disabled(),
    )
    .unwrap();
    let worker_settings = format!(
      concat!(
        r#"{{"disableClaudeAiConnectors":true,"syncClaudeAiSkills":false,"disableBundledSkills":true,"hooks":{{{}"#,
        r#","PreToolUse":[{{"matcher":"Bash","hooks":[{{"type":"command","command":"charliebot wait-guard"}}"#,
        r#",{{"type":"command","command":"charliebot scan-guard"}}"#,
        r#",{{"type":"command","command":"charliebot kill-guard"}},{{"type":"command","command":"charliebot foreground-cap"}}]}},{{"matcher":"Write|Edit|MultiEdit|NotebookEdit","hooks":[{{"type":"command","command":"charliebot scan-guard"}}]}}]}}}}"#
      ),
      worker_session_start_json()
    );
    assert_eq!(
      backend.build_command("prompt").unwrap(),
      [
        "claude",
        "-p",
        "--output-format",
        "stream-json",
        "--verbose",
        "--dangerously-skip-permissions",
        "--disallowed-tools",
        "Monitor,ScheduleWakeup,CronCreate,CronDelete,CronList,Workflow,SendMessage,ListAgents,\
         ShareOnboardingGuide,RemoteTrigger,ReportFindings,Agent",
        "--settings",
        worker_settings.as_str(),
      ]
    );
    let disallowed = one_shot_disallowed_tools();
    assert_eq!(
      one_shot_argv(&[], "/synthetic/system.txt"),
      [
        "claude",
        "-p",
        "--output-format",
        "text",
        "--no-session-persistence",
        "--system-prompt-file",
        "/synthetic/system.txt",
        "--tools",
        "",
        "--strict-mcp-config",
        "--disallowed-tools",
        disallowed.as_str()
      ]
    );
  }

  /// The switch's rule, name by name: one-shot, compaction, review and scheduled-step lists always disallow `Agent`.
  /// The manager turn, work runs and improve iterations disallow it only with the switch off.
  #[test]
  fn only_the_manager_work_and_iteration_lists_lose_agent_with_the_switch_on() {
    let one_shot = one_shot_argv(&[], "/synthetic/system.txt");
    assert_eq!(disallowed_tools_value(&one_shot), "*", "the one-shot list");
    let compaction = crate::claude_compaction::compaction_command("cc-session", "charlie-session", "claude-sonnet-5");
    assert!(disallowed_tools_value(&compaction).split(',').any(|tool| tool == AGENT_TOOL), "the compaction list");

    let run_kinds = [RunKind::ManagerTurn, RunKind::Work, RunKind::Review, RunKind::Iteration, RunKind::ScheduledStep];
    for enable_subagents in [false, true] {
      for run_kind in run_kinds {
        let command = headless_command(run_kind, enable_subagents, true);
        let tools = disallowed_tools_value(&command);
        assert!(tools.split(',').any(|tool| tool == "RemoteTrigger"), "{run_kind:?}: {tools}");
        let switch_opens =
          enable_subagents && matches!(run_kind, RunKind::ManagerTurn | RunKind::Work | RunKind::Iteration);
        assert_eq!(
          tools.split(',').any(|tool| tool == AGENT_TOOL),
          !switch_opens,
          "{run_kind:?} with enable_subagents {enable_subagents}: {tools}"
        );
      }
    }
  }

  /// A review run whose backend rejects image and PDF content denies `Read` of those files and keeps the rest of its
  /// list. No other run kind carries a `Read` rule, whatever the review switch says.
  #[test]
  fn only_the_review_list_denies_reading_image_and_pdf_files() {
    let review = disallowed_tools_value(&headless_command(RunKind::Review, false, false));
    let rest = review.split(',').filter(|tool| !tool.starts_with("Read(")).collect::<Vec<_>>().join(",");
    assert_eq!(rest, format!("{HEADLESS_DISALLOWED_TOOLS},{SKILL_TOOL},{AGENT_TOOL}"));
    assert!(review.contains("Read(//**/*.png)"), "{review}");
    for run_kind in [RunKind::ManagerTurn, RunKind::Work, RunKind::Iteration, RunKind::ScheduledStep] {
      assert!(!disallowed_tools_value(&headless_command(run_kind, false, true)).contains("Read("), "{run_kind:?}");
    }
  }

  #[test]
  fn endpoint_backend_disallows_the_built_in_web_search_in_both_commands() {
    let backend = AnthropicEndpointBackend::new(
      "http://localhost:8123/api/anthropic-proxy".to_string(),
      "synthetic-token".to_string(),
      "synthetic/model-1".to_string(),
      None,
      None,
      false,
      None,
      8123,
      LaunchArgs {
        extra_flags: Vec::new(),
        buffer_limit: None,
        instructions_content: None,
        instructions_file: None,
        resume_session_id: None,
        log_dir: None,
        cgroup_session_id: Some("worker-session".to_string()),
        remote_launch: None,
        backend_kwargs: worker_run_kwargs(),
        manager_turn: false,
      },
      SessionCgroupConfig::disabled(),
    )
    .unwrap();
    let session = backend.build_command("prompt").unwrap();
    assert_eq!(
      disallowed_tools_value(&session),
      format!("{},{}", headless_disallowed_tools(RunKind::Work, false, true), TOOL_NAME)
    );
    let one_shot = backend.one_shot_command("/synthetic/system.txt");
    assert_eq!(disallowed_tools_value(&one_shot), format!("{},{}", one_shot_disallowed_tools(), TOOL_NAME));
  }

  #[test]
  fn endpoint_backend_mounts_the_server_web_search_with_the_run_token_variable() {
    let backend = AnthropicEndpointBackend::new(
      "http://localhost:8123/api/anthropic-proxy".to_string(),
      "synthetic-token".to_string(),
      "synthetic/model-1".to_string(),
      None,
      None,
      false,
      None,
      18498,
      LaunchArgs {
        extra_flags: Vec::new(),
        buffer_limit: None,
        instructions_content: None,
        instructions_file: None,
        resume_session_id: None,
        log_dir: None,
        cgroup_session_id: Some("worker-session".to_string()),
        remote_launch: None,
        backend_kwargs: worker_run_kwargs(),
        manager_turn: false,
      },
      SessionCgroupConfig::disabled(),
    )
    .unwrap();
    let command = backend.build_command("prompt").unwrap();
    let index = command.iter().position(|value| value == MCP_CONFIG_FLAG).expect("the command carries --mcp-config");
    let config: Value = serde_json::from_str(&command[index + 1]).expect("the --mcp-config value is JSON");
    assert_eq!(
      config,
      serde_json::json!({"mcpServers": {"charliebot-web": {
        "type": "http",
        "url": "http://localhost:18498/api/web-search/mcp",
        "headers": {"Authorization": "Bearer ${CHARLIEBOT_RUN_TOKEN}"},
      }}})
    );
    assert!(
      command.iter().all(|value| !value.contains("synthetic-token")),
      "no argument carries a credential: {command:?}"
    );
    let one_shot = backend.one_shot_command("/synthetic/system.txt");
    assert!(!one_shot.iter().any(|value| value == MCP_CONFIG_FLAG), "a one-shot mounts no MCP tool");
  }

  fn disallowed_tools_value(command: &[String]) -> String {
    let index = command.iter().position(|value| value == DISALLOWED_TOOLS_FLAG).expect("the flag is in the command");
    command[index + 1].clone()
  }
}

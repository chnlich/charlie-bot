//! The codex command, child environment, and CLI-native one-shot text.

use crate::shared::ndjson::{NdjsonEvents, NdjsonTranslator};
use charliebot_agents::hook_commands::{
  COMPACTION_CONTEXT_COMMAND, FOREGROUND_CAP_COMMAND, KILL_GUARD_COMMAND, SCAN_GUARD_COMMAND,
};
use charliebot_core::logging::AGENTS_LOG_TARGET;
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, bail};
use charliebot_core::event_types;
use charliebot_core::home::{CODEX_HOME_ENV, codex_home_dir};
use charliebot_core::paths::HOME_ENV;
use charliebot_core::proc_status;
use charliebot_core::str_methods;
use charliebot_core::text_repr::value_str;
use charliebot_services::backend::{
  AGENTS_INSTRUCTIONS_FILE_NAME, CLAUDE_INSTRUCTIONS_FILE_NAME, Env, LaunchArgs, Translate,
  TransportKind,
};
use futures_util::future::BoxFuture;
use nix::sys::signal::Signal;
use serde::Serialize;
use serde_json::Value;
use tempfile::Builder;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use toml::ser::ValueSerializer;
use uuid::Uuid;

use super::options::CodexOptions;
use super::project_doc;
use super::read_ahead;
use super::text::is_truthy;
use super::translate::{CodexTranslator, FILE_WRITE};
use crate::shared::cli_driver::{CliBackend, CliDriver};
use charliebot_agents::cli_base::prepend_path_dir;
use charliebot_agents::gh_wrapper;
use charliebot_agents::one_shot::{assistant_text, frame_system_prompt};
use charliebot_agents::one_shot_dir::one_shot_dir;
use charliebot_agents::transport::cgroup::SessionCgroupConfig;
use charliebot_agents::transport::kill::{KillGroupOnDrop, kill_process_group};
use charliebot_agents::transport::pipe_writer::AgentPipeWriter;
use charliebot_agents::transport::spawn::{
  AgentChild, AgentPipeReader, ChildStdin, SpawnSetup, SpawnSpec, SpawnedChild, parse_backend_line,
  spawn_with_setup,
};

/// The log event that reports writing the instructions file.
pub const INSTRUCTIONS_WRITTEN_EVENT: &str = "codex_wrote_agents_md";

/// The prompt argument that makes `codex exec` read the prompt from stdin. The prompt is not an argv element, so its
/// size is not bound by the kernel's per-argument limit of 128 KiB.
const STDIN_PROMPT_ARG: &str = "-";

/// The stderr a one-shot keeps for its error message. Later bytes are read and dropped.
const MAX_ONE_SHOT_STDERR_BYTES: usize = 4 * 1024;

/// The scan-guard and kill-guard `PreToolUse` hooks, and the foreground cap that rewrites each Bash command into the call
/// entry, for a streaming run's Bash calls, given on the command line. The run passes
/// `--dangerously-bypass-hook-trust` with them, because the hooks are charlie-bot's own commands and the run already
/// bypasses approvals, so the hooks run without a review stop. The scan guard also checks apply_patch targets.
fn bash_guard_hook_args() -> [String; 3] {
  [
    "--config".to_string(),
    format!(
      r#"hooks.PreToolUse=[{{matcher="{shell}",hooks=[{{type="command",command="{scan}"}},{{type="command",command="{kill}"}},{{type="command",command="{cap}"}}]}},{{matcher="{patch}",hooks=[{{type="command",command="{scan}"}}]}}]"#,
      shell = event_types::SHELL_TOOL,
      scan = SCAN_GUARD_COMMAND,
      kill = KILL_GUARD_COMMAND,
      cap = FOREGROUND_CAP_COMMAND,
      patch = event_types::APPLY_PATCH_TOOL
    ),
    "--dangerously-bypass-hook-trust".to_string(),
  ]
}

/// The `SessionStart` compact hook of a manager turn, given on the command line: Codex compacts on its own, and the
/// hook puts the session memo sentence at the top of the context the compaction builds. Codex re-attaches no skills, so
/// the command prints the sentence alone. A worker run carries no memo and keeps no such hook.
fn session_memo_hook_args() -> [String; 2] {
  [
    "--config".to_string(),
    format!(
      r#"hooks.SessionStart=[{{matcher="compact",hooks=[{{type="command",command="{COMPACTION_CONTEXT_COMMAND} --memo-only"}}]}}]"#
    ),
  ]
}

/// The `codex exec --json` backend of one launch.
pub struct CodexBackend {
  model: String,
  codex_bin: String,
  model_reasoning_effort: String,
  model_auto_compact_token_limit: Option<i64>,
  user_local_bin: String,
  /// The `CODEX_HOME` of the option's `accounts.codex` login; `None` leaves the child environment's own.
  login_home: Option<PathBuf>,
  cgroup_session_id: Option<String>,
  cgroup_config: SessionCgroupConfig,
  extra_flags: Vec<String>,
  instructions_content: Option<String>,
  instructions_file: Option<PathBuf>,
  instructions_profile_name: Option<String>,
  instructions_profile_file: Mutex<Option<DeveloperInstructionsProfileFile>>,
  manager_turn: bool,
  resume_session_id: Option<String>,
}

impl CodexBackend {
  /// The backend of one launch. `codex_bin` is the resolved binary, and `user_local_bin` the directory the child PATH
  /// gains when it lacks it.
  pub fn from_launch(
    codex_bin: PathBuf,
    user_local_bin: &Path,
    model: &str,
    options: &CodexOptions,
    login_home: Option<PathBuf>,
    launch: LaunchArgs,
    cgroup_config: SessionCgroupConfig,
  ) -> anyhow::Result<CliBackend<Self>> {
    let transport_dir = launch.log_dir.clone();
    let codex_bin = codex_bin.into_os_string().into_string().map_err(|path| {
      anyhow::anyhow!("the codex binary path is not valid Unicode: {}", Path::new(&path).display())
    })?;
    let manager_turn = launch.manager_turn;
    if launch.instructions_file.is_none()
      && let Some(instructions) = &launch.instructions_content
    {
      project_doc::require_within_budget(instructions)?;
    }
    let instructions_profile_name = launch
      .instructions_file
      .as_ref()
      .and(launch.instructions_content.as_ref())
      .map(|_| format!("charliebot-{}", Uuid::new_v4().simple()));
    Ok(CliBackend::new(
      Self {
        model: model.to_string(),
        codex_bin,
        model_reasoning_effort: options
          .model_reasoning_effort
          .clone()
          .unwrap_or_else(|| "xhigh".to_string()),
        model_auto_compact_token_limit: options.model_auto_compact_token_limit,
        user_local_bin: user_local_bin.to_string_lossy().into_owned(),
        login_home,
        cgroup_session_id: launch.cgroup_session_id,
        cgroup_config,
        extra_flags: launch.extra_flags,
        instructions_content: launch.instructions_content,
        instructions_file: launch.instructions_file,
        instructions_profile_name,
        instructions_profile_file: Mutex::new(None),
        manager_turn,
        resume_session_id: launch.resume_session_id.filter(|id| !id.is_empty()),
      },
      transport_dir,
    ))
  }

  /// The config flags that carry a worker or review run's instructions. A manager turn carries none.
  ///
  /// When `instructions_content` is present, its text goes into a `--profile` before `exec`'s subcommand, so this
  /// helper emits only `project_doc_fallback_filenames` (plus `developer_instructions=null` when content is absent).
  /// `project_doc_fallback_filenames` lets Codex read the repository's CLAUDE.md when its worktree has no AGENTS.md.
  fn instructions_config_args(&self) -> Vec<String> {
    if self.instructions_file.is_none() {
      return Vec::new();
    }
    let mut args = match &self.instructions_profile_name {
      Some(_) => Vec::new(),
      None => vec!["--config".to_string(), "developer_instructions=null".to_string()],
    };
    args.extend([
      "--config".to_string(),
      format!(r#"project_doc_fallback_filenames=["{CLAUDE_INSTRUCTIONS_FILE_NAME}"]"#),
    ]);
    args
  }

  fn model_config_args(&self) -> Vec<String> {
    let mut args = vec![
      "--config".to_string(),
      format!("model_reasoning_effort=\"{}\"", self.model_reasoning_effort),
    ];
    if let Some(limit) = self.model_auto_compact_token_limit {
      args.push("--config".to_string());
      args.push(format!("model_auto_compact_token_limit={limit}"));
    }
    args
  }

  /// The argv shared by streaming, resume and one-shot `codex exec` runs. Disable sub-agents so each run's tool calls
  /// stay in its record; the v2 feature override must also be off for `agents.enabled` to override model presets.
  /// The project-instruction budget lets Codex read a manager turn's whole AGENTS.md. Codex's
  /// `omit_skill_descriptions` feature is on by default and leaves the model only skill names and paths, so it is
  /// off. ChatGPT plugins are off: they make every start load a catalog of over 200 MB, more than a second before the
  /// request leaves, and take with them only plugin skills and app tools. CharlieBot's skills are not plugins.
  fn exec_args(&self) -> Vec<String> {
    let mut args: Vec<String> = [
      "--json",
      "--skip-git-repo-check",
      "--dangerously-bypass-approvals-and-sandbox",
      "--config",
      "agents.enabled=false",
      "--disable",
      "multi_agent_v2",
      "--disable",
      "omit_skill_descriptions",
      "--disable",
      "plugins",
      "--model",
    ]
    .iter()
    .map(|flag| flag.to_string())
    .collect();
    args.push(self.model.clone());
    args.extend(project_doc::config_args());
    args.extend(self.model_config_args());
    args
  }

  /// The `codex exec` head of the one-shot path.
  fn exec_command_head(&self) -> Vec<String> {
    let mut command = vec![self.codex_bin.clone(), "exec".to_string()];
    command.extend(self.exec_args());
    command
  }

  /// The streaming command. The prompt goes to stdin (`stdin_prompt`), and the command ends with the `-` prompt
  /// argument. `--profile` is an `exec` option (not accepted after `resume`), so it precedes `resume` when present.
  /// A resume places `resume` after `exec` (and `--profile`) and the session id after the exec flags, which is the
  /// form `codex exec [--profile <name>] resume <flags> <session-id>` takes.
  pub fn build_command(&self) -> anyhow::Result<Vec<String>> {
    let mut command = vec![self.codex_bin.clone(), "exec".to_string()];
    if let Some(profile_name) = &self.instructions_profile_name {
      command.extend(["--profile".to_string(), profile_name.clone()]);
    }
    if self.resume_session_id.is_some() {
      command.push("resume".to_string());
    }
    command.extend(self.exec_args());
    command.extend(self.instructions_config_args());
    if let Some(session_id) = &self.resume_session_id {
      command.push(session_id.clone());
    }
    command.extend(bash_guard_hook_args());
    if self.manager_turn {
      command.extend(session_memo_hook_args());
    }
    command.extend(self.extra_flags.iter().cloned());
    command.push(STDIN_PROMPT_ARG.to_string());
    Ok(command)
  }

  /// `codex exec fork` with the manager turn's model, effort and prefix flags, less the sandbox bypass.
  pub(super) fn exec_fork_head(&self) -> Vec<String> {
    let mut command = vec![self.codex_bin.clone(), "exec".to_string(), "fork".to_string()];
    command.extend(self.exec_args());
    command.retain(|flag| flag != "--dangerously-bypass-approvals-and-sandbox");
    command.extend(self.extra_flags.iter().cloned());
    command
  }

  pub(super) fn prepare_env(&self, mut env: Env) -> anyhow::Result<Env> {
    prepend_path_dir(&mut env, &self.user_local_bin);
    if let Some(home) = &self.login_home {
      let home = home
        .to_str()
        .with_context(|| format!("the Codex home {} is not valid Unicode", home.display()))?;
      env.insert(CODEX_HOME_ENV.to_string(), home.to_string());
    }
    Ok(env)
  }

  /// Writes the Codex profile under the child environment's CODEX_HOME so `--profile` reads the full instructions.
  fn prepare_instructions_profile(&self, env: &Env) -> anyhow::Result<()> {
    let Some(profile_name) = &self.instructions_profile_name else { return Ok(()) };
    let home = codex_home(env)?;
    let path = home.join(format!("{profile_name}.config.toml"));
    let mut profile = self
      .instructions_profile_file
      .lock()
      .expect("Codex instructions profile lock is not poisoned");
    if let Some(existing) = profile.as_ref() {
      if existing.path != path {
        bail!(
          "Codex instructions profile was prepared under {}, but the child CODEX_HOME resolves to {}",
          existing.path.display(),
          path.display()
        );
      }
      return Ok(());
    }

    let instructions =
      self.instructions_content.as_deref().context("Codex instructions profile has no text")?;
    let contents = format!("developer_instructions = {}\n", toml_string_value(instructions));
    fs::create_dir_all(&home)
      .with_context(|| format!("creating the Codex home directory {}", home.display()))?;
    let mut temporary =
      Builder::new().prefix(".charliebot-codex-profile-").tempfile_in(&home).with_context(
        || format!("creating a temporary Codex instructions profile under {}", home.display()),
      )?;
    temporary.write_all(contents.as_bytes()).with_context(|| {
      format!("writing the temporary Codex instructions profile for {}", path.display())
    })?;
    temporary.persist_noclobber(&path).map_err(|error| error.error).with_context(|| {
      format!("installing the temporary Codex instructions profile at {}", path.display())
    })?;
    *profile = Some(DeveloperInstructionsProfileFile { path });
    Ok(())
  }

  /// `codex exec --json` with the configured model and effort, for one prompt and no tools. Codex has no system-prompt
  /// flag, so the system prompt is framed into the prompt, which goes to stdin. The text is the assistant messages of
  /// the agent_message items. A structured error event, a nonzero exit or an empty answer fails the call.
  async fn run_one_shot(
    &self,
    base_env: &Env,
    prompt: &str,
    system: &str,
    timeout: Option<Duration>,
  ) -> anyhow::Result<String> {
    let mut command = self.exec_command_head();
    command.push(STDIN_PROMPT_ARG.to_string());
    let framed = frame_system_prompt(system, prompt);
    // The one-shot runs codex with its shell tools, so it takes the runner's spawn check: `prepare_env` puts the
    // user's `~/.local/bin` first, where the personal gh lives.
    let mut env = self.prepare_env(base_env.clone())?;
    gh_wrapper::require_gh_wrapper(&mut env)?;
    codex_home(&env).ok().map(|home| read_ahead::start(&home));
    // The one-shot starts in an empty directory, so codex reads no AGENTS.md of the caller's directory.
    let work_dir = one_shot_dir()?;
    let spec = SpawnSpec::new(
      command[0].clone(),
      command[1..].iter().map(OsString::from).collect(),
      Some(work_dir.path().to_path_buf()),
      env
        .into_iter()
        .map(|(name, value)| (OsString::from(name), OsString::from(value)))
        .collect::<HashMap<_, _>>(),
      self.cgroup_session_id.clone(),
      self.cgroup_config.clone(),
    );
    let SpawnedChild { mut child, cgroup: _cgroup, .. } =
      spawn_with_setup(&spec, None, ChildStdin::Piped, SpawnSetup::ParentSideTurnTree)
        .await
        .context("spawning the codex one-shot")?;
    let pid = child.id().context("codex one-shot did not expose its process id")?;
    let mut kill_on_cancel = KillGroupOnDrop::new(pid);
    let stdin = child.stdin.take().context("codex one-shot stdin was not piped")?;
    let stdout = child.stdout.take().context("codex one-shot stdout was not piped")?;
    let stderr = child.stderr.take().context("codex one-shot stderr was not piped")?;
    let stdin_task = tokio::spawn(write_prompt(stdin, framed));
    let stderr_task = tokio::spawn(read_bounded_stderr(stderr));
    let mut translator = CodexTranslator::new(&self.model);

    let collected = match timeout {
      Some(limit) => {
        match tokio::time::timeout(limit, collect(&mut child, stdout, &mut translator)).await {
          Ok(result) => result,
          Err(elapsed) => {
            kill_process_group(pid, Signal::SIGKILL);
            stdin_task.abort();
            let wait_result = child.wait().await.context("reaping the timed-out codex one-shot");
            stderr_task.abort();
            let stderr_result = match stderr_task.await {
              Ok(Ok(_)) => Ok(()),
              Ok(Err(error)) => Err(error).context("reading the timed-out codex one-shot stderr"),
              Err(error) if error.is_cancelled() => Ok(()),
              Err(error) => {
                Err(error).context("waiting for the timed-out codex one-shot stderr reader")
              }
            };
            wait_result?;
            stderr_result?;
            return Err(elapsed.into());
          }
        }
      }
      None => collect(&mut child, stdout, &mut translator).await,
    };
    kill_on_cancel.disarm();
    // The child has exited by now, so the writer has finished or failed on a broken pipe. That writer error is reported
    // after the child's own failure, because an early exit is what breaks the pipe.
    let stdin_result = stdin_task.await.context("waiting for the codex one-shot stdin writer")?;
    let (text, structured_error, returncode) = collected?;
    let stderr = stderr_task.await.context("waiting for the codex one-shot stderr reader")??;
    let stderr_text = str_methods::strip(&String::from_utf8_lossy(&stderr)).to_string();
    let detail = if stderr_text.is_empty() { String::new() } else { format!(": {stderr_text}") };
    if let Some(error) = structured_error.filter(|error| !error.is_empty()) {
      bail!("Codex one-shot failed: {error}");
    }
    if returncode != 0 {
      bail!("Codex one-shot failed (exit {returncode}){detail}");
    }
    if text.is_empty() {
      bail!("Codex one-shot returned no assistant text{detail}");
    }
    stdin_result.context("writing the codex one-shot prompt to stdin")?;
    Ok(text)
  }
}

impl CliDriver for CodexBackend {
  fn instructions_target(&self) -> Option<(&'static str, &'static str)> {
    Some((AGENTS_INSTRUCTIONS_FILE_NAME, INSTRUCTIONS_WRITTEN_EVENT))
  }

  fn command(&self, _prompt: &str, _transport_dir: Option<&Path>) -> anyhow::Result<Vec<String>> {
    CodexBackend::build_command(self)
  }

  fn child_env(&self, env: Env) -> anyhow::Result<Env> {
    let env = CodexBackend::prepare_env(self, env)?;
    self.prepare_instructions_profile(&env)?;
    codex_home(&env).ok().map(|home| read_ahead::start(&home));
    Ok(env)
  }

  fn stdin_prompt(&self, prompt: &str) -> Option<String> {
    Some(prompt.to_string())
  }

  fn translator(&self) -> Box<dyn Translate> {
    Box::new(NdjsonTranslator(CodexTranslator::new(&self.model)))
  }

  fn transport(&self) -> TransportKind {
    TransportKind::RawLog
  }

  fn one_shot_text<'a>(
    &'a self,
    base_env: &'a Env,
    prompt: &'a str,
    system: &'a str,
    timeout: Option<Duration>,
  ) -> Option<BoxFuture<'a, anyhow::Result<String>>> {
    Some(Box::pin(async move { self.run_one_shot(base_env, prompt, system, timeout).await }))
  }
}

/// The codex value of a string: `toml`'s serialization of the text as a TOML value. Codex reads the `-c` value as TOML,
/// so the text it reads is the decoded string, whatever quoting the serializer chose.
pub fn toml_string_value(text: &str) -> String {
  let mut value = String::new();
  text.serialize(ValueSerializer::new(&mut value)).expect("a string serializes as a TOML value");
  value
}

/// The Codex home the child reads profiles from, following its CODEX_HOME then HOME/.codex resolution.
fn codex_home(env: &Env) -> anyhow::Result<PathBuf> {
  codex_home_dir(env.get(CODEX_HOME_ENV).map(Path::new), env.get(HOME_ENV).map(Path::new))
    .context("the Codex child environment has neither CODEX_HOME nor HOME")
}

/// A per-run Codex profile, removed when its backend is dropped.
struct DeveloperInstructionsProfileFile {
  path: PathBuf,
}

impl Drop for DeveloperInstructionsProfileFile {
  fn drop(&mut self) {
    if let Err(error) = fs::remove_file(&self.path) {
      tracing::warn!(target: AGENTS_LOG_TARGET, path = %self.path.display(), error = %error, "codex_profile_remove_failed");
    }
  }
}

/// The assistant text, the first structured error and the exit code: the first two read from the one-shot's stdout
/// to its end, the last from the child's wait.
async fn collect(
  child: &mut AgentChild,
  stdout: AgentPipeReader,
  translator: &mut CodexTranslator,
) -> anyhow::Result<(String, Option<String>, i32)> {
  let mut parts = Vec::new();
  let mut structured_error: Option<String> = None;
  let mut lines = BufReader::new(stdout).lines();
  while let Some(line) = lines.next_line().await? {
    // `lines` yields UTF-8, so a line blank in Unicode terms is skipped before the byte parse sees it.
    if line.trim().is_empty() {
      continue;
    }
    let Some(event) = parse_backend_line(line.as_bytes()) else {
      continue;
    };
    for translated in translator.translate_event(&event)? {
      fold_translated(&event, &translated, &mut parts, &mut structured_error)?;
    }
  }
  let status = child.wait().await?;
  let exit_code = proc_status::code_of(status).expect("an exit status has a code or signal");
  Ok((str_methods::strip(&parts.concat()).to_string(), structured_error, exit_code))
}

/// Folds one translated event of a live run into the answer parts and the first structured error. Each type the
/// translator emits has its own arm, so an arm that is missing fails the run and names the type.
fn fold_translated(
  event: &Value,
  translated: &Value,
  parts: &mut Vec<String>,
  structured_error: &mut Option<String>,
) -> anyhow::Result<()> {
  match translated.get("type").and_then(Value::as_str) {
    Some(event_types::ERROR) => {
      let message =
        translated.get("message").filter(|value| is_truthy(*value)).or(translated.get("content"));
      if let Some(message) = message.filter(|value| is_truthy(*value))
        && structured_error.is_none()
      {
        *structured_error = Some(str_methods::strip(&value_str(message)).to_string());
      }
    }
    Some(event_types::ASSISTANT)
      if event.get("item").and_then(|item| item.get("type")).and_then(Value::as_str)
        == Some("agent_message") =>
    {
      parts.push(assistant_text(translated));
    }
    // A todo list's text is progress, not the answer.
    Some(event_types::ASSISTANT) => {}
    // Reasoning is the model's thinking, not answer text.
    Some(event_types::THINKING) => {}
    // A tool step and its output are not answer text.
    Some(event_types::TOOL_USE | event_types::TOOL_RESULT) => {}
    // A file write is not answer text.
    Some(FILE_WRITE) => {}
    // The result repeats the run's last agent message, which the parts already hold.
    Some(event_types::RESULT) => {}
    // The session notice carries no answer text.
    Some(event_types::SESSION_ATTACHED) => {}
    // An item-level error is a non-fatal notice, and the turn goes on past it.
    Some(event_types::SYSTEM) => {}
    other => bail!(
      "codex translator emitted an event type that the one-shot fold does not name: {}",
      other.unwrap_or("<missing>")
    ),
  }
  Ok(())
}

/// Writes the whole prompt to a child's stdin and closes it, so `codex exec` reads the prompt to its end.
async fn write_prompt(mut stdin: AgentPipeWriter, prompt: String) -> std::io::Result<()> {
  stdin.write_all(prompt.as_bytes()).await?;
  stdin.shutdown().await
}

/// The child's first bytes of stderr, read to the end so it never blocks on a full pipe.
async fn read_bounded_stderr(mut stderr: AgentPipeReader) -> anyhow::Result<Vec<u8>> {
  let mut captured = Vec::new();
  let mut chunk = [0u8; 8192];
  loop {
    let read = stderr.read(&mut chunk).await?;
    if read == 0 {
      return Ok(captured);
    }
    let room = MAX_ONE_SHOT_STDERR_BYTES - captured.len().min(MAX_ONE_SHOT_STDERR_BYTES);
    captured.extend_from_slice(&chunk[..room.min(read)]);
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use charliebot_agents::event_builders::make_text_event;
  use serde_json::json;
  use toml::Table;

  /// The codex backend on the `binary` and `local_bin` paths, with the default options and no session cgroup.
  fn backend_with(binary: PathBuf, local_bin: &Path, launch: LaunchArgs) -> CodexBackend {
    CodexBackend::from_launch(
      binary,
      local_bin,
      "gpt-5.5",
      &CodexOptions::default(),
      None,
      launch,
      SessionCgroupConfig::disabled(),
    )
    .unwrap()
    .into_driver()
  }

  #[test]
  fn only_an_agent_message_adds_to_the_answer() {
    let mut parts = Vec::new();
    let mut structured_error = None;
    let agent_message = json!({"type": "item.completed", "item": {"type": "agent_message"}});
    fold_translated(&agent_message, &make_text_event("answer"), &mut parts, &mut structured_error)
      .unwrap();
    let todo_list = json!({"type": "item.updated", "item": {"type": "todo_list"}});
    fold_translated(
      &todo_list,
      &make_text_event("- [ ] progress"),
      &mut parts,
      &mut structured_error,
    )
    .unwrap();
    assert_eq!(parts, ["answer"]);
    assert!(structured_error.is_none());
  }

  #[test]
  fn each_named_translated_type_folds_to_nothing() {
    let mut parts = Vec::new();
    let mut structured_error = None;
    let raw = json!({"type": "item.completed", "item": {"type": "command_execution"}});
    for name in [
      event_types::THINKING,
      event_types::TOOL_USE,
      event_types::TOOL_RESULT,
      FILE_WRITE,
      event_types::RESULT,
      event_types::SESSION_ATTACHED,
      event_types::SYSTEM,
    ] {
      fold_translated(&raw, &json!({"type": name}), &mut parts, &mut structured_error).unwrap();
    }
    assert!(parts.is_empty());
    assert!(structured_error.is_none());
  }

  #[test]
  fn a_translated_type_the_fold_does_not_name_fails_and_is_named() {
    let error = fold_translated(&json!({}), &json!({"type": "plan"}), &mut Vec::new(), &mut None)
      .unwrap_err();
    assert!(error.to_string().contains("plan"), "{error}");
  }

  #[test]
  fn toml_string_value_decodes_to_the_same_text() {
    for text in [
      "plain",
      "a\"b\n\u{7f}é",
      "tab\tcr\rff\u{c}bs\u{8}ctrl\u{1}",
      "null\0",
      "back\\slash",
      "\nleading\n\nend",
      "'''\"\"\"",
    ] {
      let decoded: Table =
        toml::from_str(&format!("developer_instructions = {}", toml_string_value(text))).unwrap();
      assert_eq!(decoded["developer_instructions"].as_str(), Some(text));
    }
  }

  #[test]
  fn child_path_gains_the_user_bin_once() {
    let mut env = Env::from([("PATH".to_string(), "/usr/bin:/home/a/.local/bin".to_string())]);
    prepend_path_dir(&mut env, "/home/a/.local/bin");
    assert_eq!(env["PATH"], "/usr/bin:/home/a/.local/bin");
    prepend_path_dir(&mut env, "/home/a/bin");
    assert_eq!(env["PATH"], "/home/a/bin:/usr/bin:/home/a/.local/bin");
  }

  #[test]
  fn one_shot_disables_sub_agents() {
    let backend = backend_with(
      PathBuf::from("/synthetic/codex"),
      Path::new("/synthetic/bin"),
      LaunchArgs::default(),
    );
    let command = backend.exec_command_head();
    assert!(
      command.windows(2).any(|args| args == ["--config", "agents.enabled=false"]),
      "{command:?}"
    );
    assert!(command.windows(2).any(|args| args == ["--disable", "multi_agent_v2"]), "{command:?}");
    assert!(
      command.windows(2).any(|args| args == ["--disable", "omit_skill_descriptions"]),
      "{command:?}"
    );
    assert!(command.windows(2).any(|args| args == ["--disable", "plugins"]), "{command:?}");
  }

  /// A manager turn's context names the session memo after a compaction. A worker run carries no memo and no hook.
  #[test]
  fn a_manager_turn_installs_the_session_memo_hook_and_a_worker_run_does_not() {
    let root = tempfile::tempdir().unwrap();
    let backend = |launch: LaunchArgs| {
      backend_with(root.path().join("codex"), Path::new("/synthetic/home/.local/bin"), launch)
    };

    let manager_argv =
      backend(LaunchArgs { manager_turn: true, ..Default::default() }).build_command().unwrap();
    let hooks: Vec<&String> =
      manager_argv.iter().filter(|argument| argument.starts_with("hooks.SessionStart=")).collect();
    assert_eq!(hooks.len(), 1, "{manager_argv:?}");
    assert!(hooks[0].contains(r#"matcher="compact""#), "{}", hooks[0]);
    assert!(
      hooks[0].contains(r#"command="charliebot compaction-context --memo-only""#),
      "{}",
      hooks[0]
    );

    let worker_launch = LaunchArgs {
      instructions_file: Some(PathBuf::from("/synthetic/instructions.md")),
      ..Default::default()
    };
    let worker_argv = backend(worker_launch).build_command().unwrap();
    assert!(
      !worker_argv.iter().any(|argument| argument.contains("SessionStart")),
      "{worker_argv:?}"
    );
  }

  #[test]
  fn instructions_file_without_content_keeps_the_null_override() {
    let root = tempfile::tempdir().unwrap();
    let codex_home = root.path().join(".codex");
    fs::create_dir(&codex_home).unwrap();
    let launch = LaunchArgs {
      instructions_file: Some(PathBuf::from("/synthetic/instructions.md")),
      ..Default::default()
    };
    let backend = backend_with(
      PathBuf::from("/synthetic/bin/codex"),
      Path::new("/synthetic/home/.local/bin"),
      launch,
    );
    let command = backend.build_command().unwrap();
    assert!(
      command.iter().any(|argument| argument == "developer_instructions=null"),
      "{command:?}"
    );
    assert!(!command.iter().any(|argument| argument == "--profile"), "{command:?}");

    CliDriver::child_env(
      &backend,
      Env::from([
        ("HOME".to_string(), root.path().to_string_lossy().into_owned()),
        ("CODEX_HOME".to_string(), codex_home.display().to_string()),
        ("PATH".to_string(), "/usr/bin".to_string()),
      ]),
    )
    .unwrap();

    assert!(fs::read_dir(&codex_home).unwrap().next().is_none());
  }

  #[test]
  fn a_200_kib_developer_instruction_uses_a_profile_file_and_no_argv_element_carries_it() {
    const MAX_ARGUMENT_BYTES: usize = 128 * 1024;
    let root = tempfile::tempdir().unwrap();
    let codex_home = root.path().join(".codex");
    fs::create_dir(&codex_home).unwrap();
    let instructions = "\u{fc}".repeat(100 * 1024);
    let backend = backend_with(
      PathBuf::from("/synthetic/bin/codex"),
      Path::new("/synthetic/home/.local/bin"),
      LaunchArgs {
        instructions_content: Some(instructions.clone()),
        instructions_file: Some(PathBuf::from("/synthetic/instructions.md")),
        ..Default::default()
      },
    );
    let command = backend.build_command().unwrap();
    CliDriver::child_env(
      &backend,
      Env::from([
        ("HOME".to_string(), root.path().to_string_lossy().into_owned()),
        ("CODEX_HOME".to_string(), codex_home.display().to_string()),
        ("PATH".to_string(), "/usr/bin".to_string()),
      ]),
    )
    .unwrap();

    let profile_index = command.iter().position(|argument| argument == "--profile").unwrap();
    let profile_name = &command[profile_index + 1];
    let profile_path = codex_home.join(format!("{profile_name}.config.toml"));
    let profile: Table = toml::from_str(&fs::read_to_string(profile_path).unwrap()).unwrap();
    assert!(command.iter().all(|argument| argument.len() <= MAX_ARGUMENT_BYTES), "{command:?}");
    assert!(command.iter().all(|argument| !argument.contains(&instructions)), "{command:?}");
    assert_eq!(profile["developer_instructions"].as_str(), Some(instructions.as_str()));
  }

  /// A manager turn's instructions reach Codex as the session cwd's AGENTS.md. Each launch, fresh or resumed, sets a
  /// project-instruction budget that holds a text over Codex's 32 KiB default, so Codex reads it whole. A text over that
  /// budget fails the launch with an error that names the budget.
  #[test]
  fn a_manager_agents_md_over_32_kib_fits_the_codex_budget_and_one_over_the_budget_fails() {
    let instructions = format!("{}MARK-PAST-100000", "rule line\n".repeat(12 * 1024));
    let resume = LaunchArgs {
      resume_session_id: Some("0195c4f2-3c1a-7b0e-9d2e-1a2b3c4d5e6f".to_string()),
      ..Default::default()
    };
    for launch in [LaunchArgs::default(), resume] {
      let launch = LaunchArgs {
        instructions_content: Some(instructions.clone()),
        manager_turn: true,
        ..launch
      };
      let backend = backend_with(
        PathBuf::from("/synthetic/bin/codex"),
        Path::new("/synthetic/home/.local/bin"),
        launch,
      );
      assert_eq!(
        CliDriver::instructions_target(&backend).map(|(name, _)| name),
        Some(AGENTS_INSTRUCTIONS_FILE_NAME)
      );
      let command = backend.build_command().unwrap();
      let budget: usize = command
        .windows(2)
        .find_map(|args| {
          (args[0] == "--config").then(|| args[1].strip_prefix("project_doc_max_bytes=")).flatten()
        })
        .unwrap_or_else(|| panic!("no project_doc_max_bytes flag: {command:?}"))
        .parse()
        .unwrap();
      assert!(
        budget >= instructions.len(),
        "budget {budget} cuts a {}-byte text",
        instructions.len()
      );
    }

    let over_budget = LaunchArgs {
      instructions_content: Some("x".repeat(project_doc::PROJECT_DOC_MAX_BYTES + 1)),
      manager_turn: true,
      ..Default::default()
    };
    let error = match CodexBackend::from_launch(
      PathBuf::from("/synthetic/bin/codex"),
      Path::new("/synthetic/home/.local/bin"),
      "gpt-5.5",
      &CodexOptions::default(),
      None,
      over_budget,
      SessionCgroupConfig::disabled(),
    ) {
      Ok(_) => panic!("a manager text over the budget built a backend"),
      Err(error) => error.to_string(),
    };
    assert!(error.contains("project_doc_max_bytes"), "{error}");
  }

  /// `codex exec resume` rejects `--profile` after `resume`, so a resumed run with developer instructions emits
  /// `--profile <name>` on `codex exec` before `resume`.
  #[test]
  fn resumed_run_with_instructions_places_profile_before_resume() {
    let session_id = "0195c4f2-3c1a-7b0e-9d2e-1a2b3c4d5e6f";
    let backend = backend_with(
      PathBuf::from("/synthetic/bin/codex"),
      Path::new("/synthetic/home/.local/bin"),
      LaunchArgs {
        instructions_content: Some("Worker rules.".to_string()),
        instructions_file: Some(PathBuf::from("/synthetic/instructions.md")),
        resume_session_id: Some(session_id.to_string()),
        ..Default::default()
      },
    );

    let command = backend.build_command().unwrap();
    let profile_index = command.iter().position(|argument| argument == "--profile").unwrap();
    let resume_index = command.iter().position(|argument| argument == "resume").unwrap();
    let session_index = command.iter().position(|argument| argument == session_id).unwrap();
    assert_eq!(command[1], "exec");
    assert_eq!(profile_index, 2);
    assert_eq!(resume_index, 4);
    assert!(session_index > resume_index, "{command:?}");
    assert_eq!(command.last().map(String::as_str), Some("-"), "{command:?}");
  }

  /// A prompt past Linux's per-argument limit reaches codex on stdin, and no argv element carries it. The check covers
  /// a fresh run and a resume, the two streaming forms.
  #[test]
  fn a_200_kib_prompt_is_read_from_stdin_and_no_argv_element_carries_it() {
    const MAX_ARGUMENT_BYTES: usize = 128 * 1024;
    let prompt = "\u{fc}".repeat(100 * 1024);
    assert_eq!(prompt.len(), 200 * 1024);
    let resume = LaunchArgs {
      resume_session_id: Some("0195c4f2-3c1a-7b0e-9d2e-1a2b3c4d5e6f".to_string()),
      ..Default::default()
    };
    for launch in [LaunchArgs::default(), resume] {
      let backend = backend_with(
        PathBuf::from("/synthetic/bin/codex"),
        Path::new("/synthetic/home/.local/bin"),
        launch,
      );
      let argv = CliDriver::command(&backend, &prompt, None).unwrap();
      assert_eq!(argv.last().map(String::as_str), Some("-"), "{argv:?}");
      assert!(
        argv.iter().all(|argument| argument.len() <= MAX_ARGUMENT_BYTES),
        "an argv element is over 128 KiB"
      );
      assert_eq!(CliDriver::stdin_prompt(&backend, &prompt).as_deref(), Some(prompt.as_str()));
    }
  }

  /// The one-shot writes the framed prompt to the child's stdin unchanged. The stub records its argv and stdin.
  #[ignore = "integration"]
  #[tokio::test]
  async fn one_shot_sends_a_200_kib_prompt_on_stdin() {
    use std::fs;

    const MAX_ARGUMENT_BYTES: usize = 128 * 1024;
    let root = tempfile::tempdir().unwrap();
    let wrapper_dir = root.path().join("wrapper");
    let local_bin = root.path().join("local-bin");
    fs::create_dir_all(&wrapper_dir).unwrap();
    fs::create_dir_all(&local_bin).unwrap();
    let gh = wrapper_dir.join("gh");
    charliebot_shell_harness::write_executable(&gh, "#!/bin/sh\n");
    let recorded_argv = root.path().join("argv");
    let recorded_stdin = root.path().join("stdin");
    let codex = root.path().join("codex");
    let script = format!(
      r#"#!/bin/sh
printf '%s\n' "$@" > '{}'
cat > '{}'
printf '%s\n' '{{"type":"item.completed","item":{{"id":"m1","type":"agent_message","text":"ok"}}}}'
"#,
      recorded_argv.display(),
      recorded_stdin.display()
    );
    charliebot_shell_harness::write_executable(&codex, script);
    let base_env = Env::from([
      ("PATH".to_string(), format!("{}:/usr/bin:/bin", wrapper_dir.display())),
      (gh_wrapper::WRAPPER_PATH_VAR.to_string(), gh.display().to_string()),
    ]);
    let backend = backend_with(codex, &local_bin, LaunchArgs::default());
    let prompt = "\u{fc}".repeat(100 * 1024);
    let system = "Reply with ok.";

    assert_eq!(
      backend.one_shot_text(&base_env, &prompt, system, None).unwrap().await.unwrap(),
      "ok"
    );

    let argv = fs::read_to_string(&recorded_argv).unwrap();
    let arguments: Vec<&str> = argv.lines().collect();
    assert_eq!(arguments.last(), Some(&"-"), "{arguments:?}");
    assert!(
      arguments.iter().all(|argument| argument.len() <= MAX_ARGUMENT_BYTES),
      "an argv element is over 128 KiB"
    );
    assert_eq!(fs::read_to_string(&recorded_stdin).unwrap(), frame_system_prompt(system, &prompt));
  }

  #[ignore = "integration"]
  /// The one-shot's child keeps the agent gh wrapper first on PATH, ahead of the user's `~/.local/bin` that
  /// `prepare_env` prepends.
  #[tokio::test]
  async fn one_shot_keeps_the_gh_wrapper_first_on_path() {
    use std::fs;

    let root = tempfile::tempdir().unwrap();
    let wrapper_dir = root.path().join("wrapper");
    let local_bin = root.path().join("local-bin");
    fs::create_dir_all(&wrapper_dir).unwrap();
    fs::create_dir_all(&local_bin).unwrap();
    for dir in [&wrapper_dir, &local_bin] {
      let gh = dir.join("gh");
      charliebot_shell_harness::write_executable(&gh, "#!/bin/sh\n");
    }
    let recorded_path = root.path().join("child-path");
    let codex = root.path().join("codex");
    let script = format!(
      r#"#!/bin/sh
# codex reads its prompt from stdin before it answers.
cat > /dev/null
printf '%s\n' "$PATH" > '{}'
printf '%s\n' '{{"type":"item.completed","item":{{"id":"m1","type":"agent_message","text":"ok"}}}}'
"#,
      recorded_path.display()
    );
    charliebot_shell_harness::write_executable(&codex, script);
    let base_env = Env::from([
      ("PATH".to_string(), format!("{}:/usr/bin:/bin", wrapper_dir.display())),
      (gh_wrapper::WRAPPER_PATH_VAR.to_string(), wrapper_dir.join("gh").display().to_string()),
    ]);
    let backend = backend_with(codex, &local_bin, LaunchArgs::default());

    assert_eq!(
      backend.one_shot_text(&base_env, "prompt", "system", None).unwrap().await.unwrap(),
      "ok"
    );

    let child_path = fs::read_to_string(&recorded_path).unwrap();
    let entries: Vec<&str> = child_path.trim_end().split(':').collect();
    assert_eq!(
      entries,
      [wrapper_dir.to_str().unwrap(), local_bin.to_str().unwrap(), "/usr/bin", "/bin"]
    );
  }

  #[ignore = "integration"]
  /// The hook-trust notices codex-cli 0.164.0 emits before `turn.started` are item-level errors, so they translate to
  /// system events and the one-shot answers instead of failing on the notice text.
  #[tokio::test]
  async fn one_shot_answers_through_the_hook_trust_item_notices() {
    use std::fs;

    let root = tempfile::tempdir().unwrap();
    let wrapper_dir = root.path().join("wrapper");
    let local_bin = root.path().join("local-bin");
    fs::create_dir_all(&wrapper_dir).unwrap();
    fs::create_dir_all(&local_bin).unwrap();
    let gh = wrapper_dir.join("gh");
    charliebot_shell_harness::write_executable(&gh, "#!/bin/sh\n");
    let codex = root.path().join("codex");
    let notice = "`--dangerously-bypass-hook-trust` is enabled. Enabled hooks may run without review for this invocation.";
    let script = format!(
      r#"#!/bin/sh
# codex reads its prompt from stdin before it answers.
cat > /dev/null
printf '%s\n' '{{"type":"item.completed","item":{{"id":"item_0","type":"error","message":"{notice}"}}}}'
printf '%s\n' '{{"type":"item.completed","item":{{"id":"item_1","type":"error","message":"{notice}"}}}}'
printf '%s\n' '{{"type":"item.completed","item":{{"id":"m1","type":"agent_message","text":"ok"}}}}'
"#
    );
    charliebot_shell_harness::write_executable(&codex, script);
    let base_env = Env::from([
      ("PATH".to_string(), format!("{}:/usr/bin:/bin", wrapper_dir.display())),
      (gh_wrapper::WRAPPER_PATH_VAR.to_string(), gh.display().to_string()),
    ]);
    let backend = backend_with(codex, &local_bin, LaunchArgs::default());

    assert_eq!(
      backend.one_shot_text(&base_env, "prompt", "system", None).unwrap().await.unwrap(),
      "ok"
    );
  }
}

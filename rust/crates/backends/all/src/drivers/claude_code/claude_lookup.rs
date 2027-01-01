//! The lookup run of a Claude Code backend: one headless `claude -p` that reads files, code, commits, pull requests and
//! sessions to answer one prompt, and can change nothing.
//!
//! Three layers hold that. `--restricted` with `dontAsk` runs only Claude Code's own read-only commands and the listed
//! ones. `charliebot read-only-guard --lookups` judges the words of every Bash command and denies all but the lookups; it
//! is the layer that quoting does not pass. Deny rules keep the file tools off the credential files. The run also carries
//! the secret mask and the scan guard of other headless runs. Its transcript is kept, so usage accounting counts it.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::PathBuf;

use anyhow::{Context, bail};
use charliebot_agents::hook_commands::{
  READ_ONLY_GUARD_COMMAND, SCAN_GUARD_COMMAND, SECRET_MASK_COMMAND,
};
use charliebot_agents::one_shot_dir::one_shot_dir;
use charliebot_agents::transport::kill::KillGroupOnDrop;
use charliebot_agents::transport::spawn::{
  ChildStdin, SpawnSetup, SpawnSpec, SpawnedChild, spawn_with_setup,
};
use charliebot_core::accounts::GEMINI_DIR_NAME;
use charliebot_core::config::CREDENTIALS_FILENAME;
use charliebot_core::event_types::{IS_ERROR, MESSAGE_CONTENT_POINTER, SHELL_TOOL, TOOL_USE_ID};
use charliebot_core::home::CREDENTIALS_FILE;
use charliebot_core::proc_status;
use charliebot_core::run_token::RUN_TOKEN_ENV;
use charliebot_core::ssh::ssh_dir;
use charliebot_services::backend::{Env, LookupRequest, LookupStep};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

use super::{
  ClaudeCodeBackend, DISALLOWED_TOOLS_FLAG, HEADLESS_DISALLOWED_TOOLS, SystemPromptFile,
};
use crate::drivers::claude_code::claude_launch;

const TOOLS: &str = "Read,Grep,Glob,Bash";
/// Claude Code's own environment contract for the Grep and Glob time limit, in seconds.
const GLOB_TIMEOUT_ENV: &str = "CLAUDE_CODE_GLOB_TIMEOUT_SECONDS";
const LOOKUP_SEARCH_SECONDS: &str = "5";
/// The commands that run without a prompt besides Claude Code's own read-only ones. The guard narrows their arguments.
const ALLOWED_COMMANDS: [&str; 29] = [
  "charliebot git-read",
  "charliebot session dialog",
  "charliebot session conclusion",
  "charliebot session find",
  "charliebot session pending-triggers",
  "charliebot session tree",
  "charliebot memory query",
  "charliebot taste query",
  "charliebot slack request GET",
  "charliebot feishu request GET",
  "charliebot google request GET",
  "charliebot linear read",
  "gh pr view",
  "gh pr list",
  "gh pr diff",
  "gh issue view",
  "gh issue list",
  "gh run view",
  "gh run list",
  "gh release view",
  "gh release list",
  "gh repo view",
  "gh repo list",
  "gh workflow view",
  "gh workflow list",
  "gh search code",
  "gh search commits",
  "gh search issues",
  "gh search prs",
];
/// The credential files and directories under the home directory, besides the SSH keys and the files that
/// [`SECRET_NAMES`] names.
const HOME_SECRETS: [&str; 20] = [
  ".aws/**",
  ".azure/**",
  ".charliebot*/**/browser-profiles/**",
  ".charliebot*/**/credentials*.yaml",
  ".charliebot*/**/credentials*.yml",
  ".claude*.json",
  ".claude*/.claude.json",
  ".config/gcloud/**",
  ".config/gh/**",
  ".config/google-chrome*/**",
  ".config/hibe/token",
  ".databricks/**",
  ".databrickscfg*",
  ".docker/.token_seed",
  ".docker/config.json",
  ".git-credentials",
  ".gnupg/**",
  ".kube/**",
  ".netrc",
  ".terraform.d/**",
];
/// Endings of files under the home directory that hold a key wherever they sit.
const HOME_KEY_FILES: [&str; 3] = ["**/*.env", "**/*.key", "**/*.pem"];
/// File names that hold a login or a token in any directory: CLI token files, and the saved logins and cookies of a
/// browser profile. Each pattern covers the file name from its start, so source files and documents whose names merely
/// contain such a word stay readable.
const SECRET_NAMES: [&str; 13] = [
  "auth.json",
  "credentials.json",
  "credentials.toml",
  CREDENTIALS_FILENAME,
  "credentials.yml",
  CREDENTIALS_FILE,
  "Login Data*",
  "Cookies",
  "Cookies-journal",
  "cookies.sqlite*",
  "key4.db",
  "logins.db",
  "logins.json",
];

/// The `permissions.deny` rules: the credential files of the home directory, of this host's configuration and, by name,
/// of any directory, and `/proc`, whose `environ` files hold the tokens of running processes.
fn deny_rules(secret_files: &[PathBuf]) -> Vec<String> {
  let home = HOME_SECRETS.iter().chain(&HOME_KEY_FILES).map(|path| format!("Read(~/{path})"));
  // A rule with a `//` prefix names an absolute path.
  let named = SECRET_NAMES.iter().map(|name| format!("Read(//**/{name})"));
  let own = [format!("Read(~/{GEMINI_DIR_NAME}/**)"), format!("Read(/{}/**)", ssh_dir().display())];
  let listed = secret_files.iter().map(|path| format!("Read(/{})", path.display()));
  home.chain(named).chain(own).chain(listed).chain(["Read(//proc/**)".to_string()]).collect()
}

fn settings(secret_files: &[PathBuf]) -> Value {
  let hook = |command: &str| json!({"type": "command", "command": command});
  // The guard denies the call when it fails for any reason.
  let guard_command = format!("{READ_ONLY_GUARD_COMMAND} --lookups || exit 2");
  json!({
    claude_launch::DISABLE_CONNECTOR_SETTINGS_KEY: true,
    claude_launch::SYNC_CLAUDE_AI_SKILLS_SETTINGS_KEY: false,
    "permissions": {"deny": deny_rules(secret_files)},
    "hooks": {
      claude_launch::PRE_TOOL_USE_HOOK_EVENT: [
        {"matcher": "*", "hooks": [hook(&guard_command)]},
        {"matcher": SHELL_TOOL, "hooks": [hook(SCAN_GUARD_COMMAND)]},
      ],
      claude_launch::POST_TOOL_USE_HOOK_EVENT: [{"matcher": "*", "hooks": [hook(SECRET_MASK_COMMAND)]}],
    },
  })
}

fn lookup_argv(
  model_args: Vec<String>,
  system_file: &str,
  secret_files: &[PathBuf],
) -> Vec<String> {
  let mut command: Vec<String> = [
    "claude",
    "-p",
    "--output-format",
    "stream-json",
    "--verbose",
    "--restricted",
    "--strict-mcp-config",
    "--add-dir",
    "/",
    "--tools",
    TOOLS,
    "--permission-mode",
    "dontAsk",
  ]
  .map(str::to_string)
  .to_vec();
  command.push("--allowedTools".to_string());
  command.extend(ALLOWED_COMMANDS.iter().map(|allowed| format!("Bash({allowed}:*)")));
  command.extend(model_args);
  command.extend([
    DISALLOWED_TOOLS_FLAG.to_string(),
    HEADLESS_DISALLOWED_TOOLS.to_string(),
    "--settings".to_string(),
    settings(secret_files).to_string(),
    "--append-system-prompt-file".to_string(),
    system_file.to_string(),
  ]);
  command
}

/// Reports the tool calls and the agent's texts of one `stream-json` line and returns the line's event when it is the run's result.
fn read_line(line: &str, request: &LookupRequest<'_>) -> Option<Value> {
  let mut event: Value = serde_json::from_str(line).ok()?;
  if event["type"] == "result" {
    return Some(event);
  }
  // A `user` event also carries text blocks, which the agent did not write.
  let from_agent = event["type"] == "assistant";
  // Some events carry `message` as a plain string.
  let Some(Value::Array(blocks)) = event.pointer_mut(MESSAGE_CONTENT_POINTER).map(Value::take)
  else {
    return None;
  };
  for mut block in blocks {
    let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
    let step = match block["type"].as_str() {
      Some("text") if from_agent => match text(&block["text"]).trim() {
        "" => continue,
        written => LookupStep::Wrote(written.to_string()),
      },
      Some("tool_use") => LookupStep::Started {
        id: text(&block["id"]),
        tool: text(&block["name"]),
        input: block["input"].take(),
      },
      Some("tool_result") => LookupStep::Ended {
        id: text(&block[TOOL_USE_ID]),
        refused: block[IS_ERROR] == Value::Bool(true),
      },
      _ => continue,
    };
    (request.on_step)(step);
  }
  None
}

impl ClaudeCodeBackend {
  /// Runs `request` with `env`, the environment of this backend's runs, to the final answer. Dropping the future kills
  /// the process group.
  pub(super) async fn run_lookup(
    &self,
    env: Env,
    model_args: Vec<String>,
    request: LookupRequest<'_>,
  ) -> anyhow::Result<String> {
    let system_file = SystemPromptFile::write(request.system)?;
    let command = lookup_argv(model_args, &system_file.path, request.secret_files);
    let work_dir = one_shot_dir()?;
    let mut env = claude_launch::one_shot_launch_env(&env);
    env.remove(RUN_TOKEN_ENV);
    for pager in ["PAGER", "GH_PAGER"] {
      env.insert(pager.to_string(), "cat".to_string());
    }
    // A lookup's searches end near the run's budget instead of at each tool's longer default.
    env.insert(GLOB_TIMEOUT_ENV.to_string(), LOOKUP_SEARCH_SECONDS.to_string());
    let spec = SpawnSpec::new(
      &command[0],
      command[1..].iter().map(OsString::from).collect(),
      Some(work_dir.path().to_path_buf()),
      env
        .iter()
        .map(|(name, value)| (OsString::from(name), OsString::from(value)))
        .collect::<HashMap<_, _>>(),
      self.cgroup_session_id.clone(),
      self.cgroup_config.clone(),
    );
    let SpawnedChild { mut child, prompt, .. } = spawn_with_setup(
      &spec,
      None,
      ChildStdin::Prompt(request.prompt.as_bytes().to_vec()),
      SpawnSetup::ChildSideTurnTree,
    )
    .await?;
    let pid = child.id().context("claude CLI did not expose its process id")?;
    let mut kill_on_drop = KillGroupOnDrop::new(pid);
    let stdout = child.stdout.take().context("the claude CLI spawn has no stdout")?;
    let mut stderr = child.stderr.take().context("the claude CLI spawn has no stderr")?;
    let read_events = async {
      let mut lines = BufReader::new(stdout).lines();
      let mut result = None;
      while let Some(line) = lines.next_line().await? {
        result = read_line(&line, &request).or(result);
      }
      anyhow::Ok(result)
    };
    let mut errors = Vec::new();
    let (result, read, status) =
      tokio::join!(read_events, stderr.read_to_end(&mut errors), child.wait());
    let (result, _, status) = (result?, read?, status?);
    kill_on_drop.disarm();
    // A CLI that ends early leaves the prompt unread; its own exit and stderr name the fault.
    if let Some(prompt) = prompt {
      let _ = prompt.finish().await;
    }
    let exit_code = proc_status::code_of(status).expect("an exit status has a code or signal");
    let answer = result.as_ref().and_then(|event| event["result"].as_str()).map(str::trim);
    match (answer, result.as_ref().is_some_and(|event| event[IS_ERROR] == Value::Bool(true))) {
      (Some(answer), false) if exit_code == 0 && !answer.is_empty() => Ok(answer.to_string()),
      (Some(answer), true) => bail!("claude CLI failed: {answer}"),
      _ => {
        bail!("claude CLI failed (exit {exit_code}): {}", String::from_utf8_lossy(&errors).trim())
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use std::sync::{Arc, Mutex};

  use super::*;

  #[test]
  fn a_recorded_stream_gives_the_agents_texts_between_its_tool_calls_and_then_the_result() {
    let assistant =
      |block: Value| json!({"type": "assistant", "message": {"content": [block]}}).to_string();
    let user = |block: Value| json!({"type": "user", "message": {"content": [block]}}).to_string();
    let call = json!({"type": "tool_use", "id": "t1", "name": "Read", "input": {}});
    let ended = json!({"type": "tool_result", "tool_use_id": "t1", "content": "flour"});
    let lines = [
      json!({"type": "system", "message": "started"}).to_string(),
      assistant(json!({"type": "text", "text": "The switch is off by default.\n"})),
      assistant(call.clone()),
      user(ended.clone()),
      user(json!({"type": "text", "text": "not the agent's words"})),
      assistant(json!({"type": "text", "text": " "})),
      assistant(json!({"type": "text", "text": "The run leaves it off."})),
      assistant(call),
      user(ended),
      json!({"type": "result", "result": "It is off.", "is_error": false}).to_string(),
    ];
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let record = Arc::clone(&seen);
    let request = LookupRequest {
      prompt: "",
      system: "",
      secret_files: &[],
      on_step: Arc::new(move |step| {
        record.lock().unwrap().push(match step {
          LookupStep::Started { .. } => "start".to_string(),
          LookupStep::Ended { .. } => "end".to_string(),
          LookupStep::Wrote(text) => text,
        });
      }),
    };
    let results: Vec<Value> = lines.iter().filter_map(|line| read_line(line, &request)).collect();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["result"], "It is off.");
    assert_eq!(
      *seen.lock().unwrap(),
      ["The switch is off by default.", "start", "end", "The run leaves it off.", "start", "end"]
    );
  }
}

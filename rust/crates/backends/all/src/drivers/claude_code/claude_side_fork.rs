//! The side question fork of a Claude Code conversation: the resumed session's own launch, forked, unsaved and
//! read-only, so it reads the conversation's prompt cache and leaves the conversation alone.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, bail};
use charliebot_agents::agent_environment;
use charliebot_agents::cli_base::CapturedEvents;
use charliebot_core::accounts::ClaudeAccount;
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::event_types::{
  IS_ERROR, USAGE_CACHE_CREATION_INPUT_TOKENS, USAGE_CACHE_READ_INPUT_TOKENS, USAGE_INPUT_TOKENS,
  USAGE_OUTPUT_TOKENS,
};
use charliebot_core::home::{CHARLIEBOT_HOME_ENV, CLAUDE_CONFIG_DIR_NAME};
use charliebot_core::hooks::PRE_TOOL_USE_HOOK_EVENT;
use charliebot_core::list_price::{self, TokenCounts};
use charliebot_core::paths::HOME_ENV;
use charliebot_core::run_token::RUN_TOKEN_ENV;
use charliebot_services::backend::{
  Env, RecordedRequest, SideAnswer, SideCommand, SideFork, SideForkRequest, SideRefusal, SideUsage,
  Translate,
};
use charliebot_services::usage::cache_write_1h_split;
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::run_records::RunKind;
use serde_json::{Map, Value, json};

use super::claude_idle_run::{self, IdleProcessIdentity};
use super::gateway_usage::RequestUsageTranslate;
use super::{claude_accounts, claude_compaction, claude_recorded_request, login_dirs, options};

/// The flags that make the resumed conversation a side fork: a new conversation id, and no transcript of its own.
const FORK_FLAGS: [&str; 2] = ["--fork-session", "--no-session-persistence"];

/// The `PreToolUse` command of a side fork: it lets `Read` through and denies every other tool. A command that fails
/// for any reason exits 2, which Claude Code reads as a denial.
pub const READ_ONLY_GUARD_COMMAND: &str = "charliebot read-only-guard || exit 2";

/// Where the forked conversation lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaudeSideFork {
  /// A cc-claude option: the transcript sits in the directory of the login that holds the conversation.
  Login,
  /// An option that names its own endpoint and credential: it has no login, and the CLI keeps the transcript in its own
  /// config directory. `limit` is how long its gateway keeps a conversation, as the host configuration states.
  Endpoint { limit: Duration },
}

impl SideFork for ClaudeSideFork {
  fn command(
    &self,
    request: SideForkRequest<'_>,
  ) -> anyhow::Result<Result<SideCommand, SideRefusal>> {
    if self.cache_expired(request.last_request_at) {
      return Ok(Err(SideRefusal::CacheExpired));
    }
    let account = match self {
      ClaudeSideFork::Login => {
        // A login pool holds each conversation in one login's directory. A home without a pool uses the CLI's own.
        let account = claude_accounts::account_by_label(request.cfg, request.account_label)?;
        if account.is_none() && !request.cfg.accounts.claude.is_empty() {
          return Ok(Err(SideRefusal::NoConversation));
        }
        account
      }
      ClaudeSideFork::Endpoint { .. } => None,
    };
    let account =
      account.unwrap_or_else(|| ClaudeAccount { label: String::new(), config_dir: String::new() });
    let identity = IdleProcessIdentity {
      session_id: request.session_id.to_string(),
      cc_session_id: request.native_id.to_string(),
      run_kind: RunKind::ManagerTurn,
    };
    // The variables a manager turn's environment carries that the launch builder does not add.
    let mut base_env = request.base_env.clone();
    agent_environment::confine_git_to_home(&mut base_env, request.cfg);
    base_env.insert(
      CHARLIEBOT_HOME_ENV.to_string(),
      request.cfg.charliebot_home.to_string_lossy().into_owned(),
    );
    let (mut argv, mut env) = claude_idle_run::build_idle_process(
      request.registry,
      request.cfg,
      request.option,
      &account,
      identity,
      &base_env,
    )?;
    let transcript_dir = match (self, account.config_dir.as_str()) {
      // The CLI of an endpoint option keeps the conversation where this launch's environment points it.
      (ClaudeSideFork::Endpoint { .. }, _) => cli_config_dir(&env)?,
      (ClaudeSideFork::Login, "") => login_dirs::claude_config_dir()?,
      (ClaudeSideFork::Login, dir) => PathBuf::from(dir),
    };
    if claude_accounts::transcript_matches(&transcript_dir, request.native_id)?.is_empty() {
      return Ok(Err(SideRefusal::NoConversation));
    }
    env.remove(RUN_TOKEN_ENV);
    env.remove(charliebot_core::cgroup::SESSION_CGROUP_ENV);
    deny_all_but_read(&mut argv)?;
    argv.extend(FORK_FLAGS.map(str::to_string));
    Ok(Ok(SideCommand { argv, env }))
  }

  fn tools_note(&self) -> &'static str {
    "Only the Read tool works here: change nothing, run nothing, and leave the main task alone."
  }

  fn pinned_login(&self, option: &BackendOption) -> anyhow::Result<Option<String>> {
    options::account(&option.type_fields).map_err(anyhow::Error::msg)
  }

  fn held_login(
    &self,
    _option: &BackendOption,
    recorded: Option<String>,
  ) -> anyhow::Result<Option<String>> {
    Ok(recorded)
  }

  fn records_requests(&self) -> bool {
    true
  }

  fn recorded_request(
    &self,
    cfg: &CharlieBotConfig,
    option: &BackendOption,
    native_id: &str,
    base_env: &Env,
  ) -> anyhow::Result<Option<RecordedRequest>> {
    // An option pins no login only in a home without a login list: it runs on the CLI's current one, which no file names.
    match self {
      ClaudeSideFork::Login => match self.pinned_login(option)? {
        Some(_) => claude_recorded_request::read(cfg, native_id),
        None => Ok(None),
      },
      ClaudeSideFork::Endpoint { .. } => {
        claude_recorded_request::read_without_login(&cli_config_dir(base_env)?, native_id)
      }
    }
  }

  fn cache_ttl(&self) -> Duration {
    match self {
      ClaudeSideFork::Login => claude_compaction::CACHE_TTL,
      ClaudeSideFork::Endpoint { limit } => *limit,
    }
  }

  fn cache_expired(&self, last_request_at: Option<UtcDateTime>) -> bool {
    claude_compaction::older_than(last_request_at, None, self.cache_ttl())
  }

  fn answer(&self, stdout: &str, model: &str) -> anyhow::Result<SideAnswer> {
    parse_answer(stdout, model)
  }
}

/// The config directory a CLI with this environment reads: `CLAUDE_CONFIG_DIR`, else `HOME/.claude`.
fn cli_config_dir(env: &Env) -> anyhow::Result<PathBuf> {
  match env.get(login_dirs::CLAUDE_CONFIG_DIR_ENV).filter(|value| !value.is_empty()) {
    Some(dir) => Ok(PathBuf::from(dir)),
    None => {
      let home = env.get(HOME_ENV).context("the fork environment has no HOME")?;
      Ok(PathBuf::from(home).join(CLAUDE_CONFIG_DIR_NAME))
    }
  }
}

/// Replaces the `--settings` object's `PreToolUse` hooks with the read-only guard. `disableAllHooks` is set false so a
/// user or project setting cannot switch the guard off.
fn deny_all_but_read(argv: &mut [String]) -> anyhow::Result<()> {
  let index = argv.iter().position(|value| value == "--settings").context("no --settings flag")?;
  let value = argv.get_mut(index + 1).context("--settings has no value")?;
  let mut settings: Map<String, Value> = serde_json::from_str(value)?;
  settings.insert("disableAllHooks".to_string(), Value::Bool(false));
  let hooks = settings.entry("hooks").or_insert_with(|| json!({}));
  hooks.as_object_mut().context("the hook settings are not an object")?.insert(
    PRE_TOOL_USE_HOOK_EVENT.to_string(),
    json!([{"matcher": "*", "hooks": [{"type": "command", "command": READ_ONLY_GUARD_COMMAND}]}]),
  );
  *value = Value::Object(settings).to_string();
  Ok(())
}

/// The token counts of one request's `usage` object.
fn request_counts(usage: &Map<String, Value>) -> anyhow::Result<TokenCounts> {
  let count = |name: &str| usage.get(name).and_then(Value::as_i64).unwrap_or(0);
  let cache_write = count(USAGE_CACHE_CREATION_INPUT_TOKENS);
  // Claude Code writes the one-hour cache; a usage object without the split is priced that way.
  let cache_write_1h =
    cache_write_1h_split(usage, cache_write, "side question")?.unwrap_or(cache_write);
  Ok(TokenCounts {
    input: count(USAGE_INPUT_TOKENS) as f64,
    cache_read: count(USAGE_CACHE_READ_INPUT_TOKENS) as f64,
    cache_write: cache_write as f64,
    cache_write_1h: cache_write_1h as f64,
    output: count(USAGE_OUTPUT_TOKENS) as f64,
  })
}

/// Reads the answer, the usage of each request and the final output count from the stream-json output.
fn parse_answer(stdout: &str, model: &str) -> anyhow::Result<SideAnswer> {
  let mut requests: HashMap<String, TokenCounts> = HashMap::new();
  let mut order = Vec::new();
  let mut result = None;
  // A gateway reports each request's usage in the stream event that closes it; the translator puts it on the request.
  let mut translator = RequestUsageTranslate::new(Box::new(CapturedEvents));
  let mut events = Vec::new();
  for line in stdout.lines() {
    let Ok(event) = serde_json::from_str::<Value>(line) else { continue };
    events.extend(translator.translate(event)?);
  }
  for event in events {
    match event["type"].as_str() {
      Some("assistant") => {
        let message = &event["message"];
        if let (Some(id), Some(usage)) = (message["id"].as_str(), message["usage"].as_object()) {
          if !requests.contains_key(id) {
            order.push(id.to_string());
          }
          requests.insert(id.to_string(), request_counts(usage)?);
        }
      }
      Some("result") => result = Some(event),
      _ => {}
    }
  }
  let result = result.context("the Claude process ended without a result")?;
  let answer = result["result"].as_str().unwrap_or_default().to_string();
  if result[IS_ERROR].as_bool() == Some(true) || answer.is_empty() {
    bail!("Claude could not answer: {}", if answer.is_empty() { "no text" } else { &answer });
  }
  let mut usage = SideUsage::default();
  for counts in requests.values() {
    usage.cache_read += counts.cache_read as u64;
    usage.cache_write += counts.cache_write as u64;
    usage.input += counts.input as u64;
  }
  // An assistant event's output count is the one at the start of its request; the result's is the whole call's.
  usage.output =
    result["usage"][USAGE_OUTPUT_TOKENS].as_u64().context("the result has no output")?;
  let counts = order.iter().map(|id| requests[id]).collect::<Vec<_>>();
  let cost_usd = price(model, &counts, usage.output as f64);
  Ok(SideAnswer { answer, usage: Some(usage), cost_usd })
}

/// The list price of the call: each request at its own tier, with the call's output priced at the last one's.
fn price(model: &str, requests: &[TokenCounts], output: f64) -> Option<f64> {
  let row = list_price::lookup(model)?;
  let mut total = 0.0;
  for (index, request) in requests.iter().enumerate() {
    let output = if index + 1 == requests.len() { output } else { 0.0 };
    // A rate the table lacks leaves the call without a dollar figure.
    let Ok(usd) = row.usd(TokenCounts { output, ..*request }) else { return None };
    total += usd;
  }
  Some(total)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_answer_sums_each_request_once_and_takes_the_result_output() {
    let line = |id: &str, read: u64| {
      json!({"type": "assistant", "message": {"id": id, "usage": {
        "input_tokens": 2, "cache_read_input_tokens": read, "cache_creation_input_tokens": 10,
        "output_tokens": 1}}})
      .to_string()
    };
    let result = json!({"type": "result", "result": "hi", "usage": {"output_tokens": 40}});
    let stdout = [line("a", 100), line("a", 100), line("b", 200), result.to_string()].join("\n");

    let parsed = parse_answer(&stdout, "no-such-model").unwrap();

    assert_eq!(parsed.answer, "hi");
    assert_eq!(
      parsed.usage,
      Some(SideUsage { cache_read: 300, cache_write: 20, input: 4, output: 40 })
    );
    assert_eq!(parsed.cost_usd, None);
  }

  #[test]
  fn a_gateway_request_takes_its_usage_from_the_stream_event_that_closes_it() {
    let zero = json!({"input_tokens": 0, "output_tokens": 0});
    let stdout = [
      json!({"type": "stream_event", "event": {"type": "message_start", "message": {"usage": zero}}}),
      json!({"type": "assistant", "message": {"id": "a", "usage": zero}}),
      json!({"type": "stream_event", "event": {"type": "message_delta",
        "usage": {"input_tokens": 7, "cache_read_input_tokens": 90, "output_tokens": 5}}}),
      json!({"type": "result", "result": "hi", "usage": {"output_tokens": 5}}),
    ]
    .map(|line| line.to_string())
    .join("\n");

    let parsed = parse_answer(&stdout, "gemini-4-hydrogen").unwrap();

    assert_eq!(
      parsed.usage,
      Some(SideUsage { cache_read: 90, cache_write: 0, input: 7, output: 5 })
    );
    assert!(parsed.cost_usd.is_some_and(|cost| cost > 0.0));
  }

  #[test]
  fn a_process_without_a_result_or_with_an_error_result_is_an_error() {
    assert!(parse_answer("", "m").is_err());
    let error = json!({"type": "result", "is_error": true, "result": "limit", "usage": {}});
    assert!(parse_answer(&error.to_string(), "m").is_err());
  }
}

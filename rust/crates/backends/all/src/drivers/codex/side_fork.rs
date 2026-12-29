//! The side question fork of a Codex conversation: `codex exec fork --ephemeral` on the thread, launched like a manager
//! turn so that it reads the thread's prompt cache, with every tool refused and no rollout of its own.
//!
//! One [`CodexSideFork`] serves one question: `command` notes how long the thread's rollout is, and `answer` needs that
//! to take the thread's earlier tokens out of the fork's usage.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, bail};
use charliebot_agents::agent_environment;
use charliebot_agents::launch_loop::{ChildEnvPolicy, build_child_env};
use charliebot_core::accounts::DEFAULT_ACCOUNT_LABEL;
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::event_types;
use charliebot_core::home::CHARLIEBOT_HOME_ENV;
use charliebot_core::list_price::PriceError;
use charliebot_core::run_token::RUN_TOKEN_ENV;
use charliebot_services::backend::{
  Env, LaunchArgs, RecordedRequest, SideAnswer, SideCommand, SideFork, SideForkRequest,
  SideRefusal, SideUsage,
};
use charliebot_services::usage::CODEX_TURN_COMPLETED;
use charliebot_store::metadata::UtcDateTime;
use serde_json::{Map, Value};

use super::backend;
use super::factory::CodexFactory;
use super::host::{CodexHost, codex_home};
use super::rollout::{self, CODEX_SESSIONS_DIR_NAME, TURN_CONTEXT};
use super::{logins, options, pricing, usage_fields};

/// How long after its last request a thread's prompt cache is taken to live.
const CACHE_TTL: Duration = Duration::from_secs(3600);

/// The record that replaces a thread's history. No request has cached the prefix it leaves.
const COMPACTED: &str = "compacted";

const CACHE_WRITE_INPUT_TOKENS: &str = "cache_write_input_tokens";

/// The `PreToolUse` command of a side fork, which refuses every tool. Codex lets a call through when its hook fails or
/// prints no reason, so the command is shell builtins alone and writes the reason that exit code 2 needs.
const REFUSE_TOOL_COMMAND: &str = "echo 'Side question: no tool runs here.' >&2; exit 2";

/// What a side fork adds to a manager turn's flags. Two layers, and each holds without the other's help:
///
/// - The hook refuses every tool call. Codex lets a call through when its hook cannot start or times out, so the rest
///   must leave nothing that can change.
/// - `--ignore-user-config`: the login's config.toml starts no MCP server, `notify` program or profile of its own.
///   `--ignore-rules`: no execpolicy rule lets a command out of the sandbox.
/// - The read-only sandbox with approval policy `never`: no command or patch writes a file or reaches the network.
/// - No code mode host: a code-mode model's nested tools (commands, patches, image generation, web) fail closed.
///   These act from the Codex process, where the sandbox does not reach.
/// - Connected apps, goals, subagents and skill MCP installs are off: each writes outside the sandbox.
///
/// A model that is not `code_mode_only` calls web search and image generation as hosted tools, which reach no hook and
/// no code mode host, so they are off for it. Turning them off for a code-mode model would cost the fork part of the
/// cached prefix.
fn side_fork_guard_args(code_mode_only: bool) -> Vec<String> {
  let hook = format!(
    r#"hooks.PreToolUse=[{{matcher="*",hooks=[{{type="command",command={}}}]}}]"#,
    backend::toml_string_value(REFUSE_TOOL_COMMAND)
  );
  let hosted_off: &[&str] = if code_mode_only {
    &[]
  } else {
    &["--config", r#"web_search="disabled""#, "--disable", "image_generation"]
  };
  let guards = [
    "--ignore-user-config",
    "--ignore-rules",
    "--config",
    r#"sandbox_mode="read-only""#,
    "--config",
    r#"approval_policy="never""#,
    "--disable",
    "code_mode_host",
    "--disable",
    "apps",
    "--disable",
    "goals",
    "--disable",
    "multi_agent",
    "--disable",
    "skill_mcp_dependency_install",
    "--enable",
    "hooks",
    "--config",
    &hook,
    "--dangerously-bypass-hook-trust",
  ];
  hosted_off.iter().chain(&guards).map(ToString::to_string).collect()
}

/// Whether the model list that Codex keeps in `home` marks `model` as calling every tool from its code tool. A list
/// that is missing or does not say so reads as no.
fn is_code_mode_only(home: &Path, model: &str) -> bool {
  let list = fs::read(home.join("models_cache.json")).ok();
  let list = list.and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
  list.as_ref().and_then(|list| list["models"].as_array()).is_some_and(|models| {
    models.iter().any(|entry| entry["slug"] == model && entry["tool_mode"] == "code_mode_only")
  })
}

pub struct CodexSideFork {
  host: CodexHost,
  /// The thread's rollout and its length when the fork started.
  started_on: Mutex<Option<(PathBuf, usize)>>,
}

impl CodexSideFork {
  pub fn new(host: CodexHost) -> Self {
    Self { host, started_on: Mutex::new(None) }
  }

  fn rollout_of(
    &self,
    cfg: &CharlieBotConfig,
    option: &BackendOption,
    native_id: &str,
  ) -> anyhow::Result<Option<PathBuf>> {
    let home = logins::option_login(cfg, option, &codex_home(&self.host))?.home;
    rollout::newest_rollout(&home.join(CODEX_SESSIONS_DIR_NAME), native_id)
  }
}

impl SideFork for CodexSideFork {
  fn command(
    &self,
    request: SideForkRequest<'_>,
  ) -> anyhow::Result<Result<SideCommand, SideRefusal>> {
    if self.cache_expired(request.last_request_at) {
      return Ok(Err(SideRefusal::CacheExpired));
    }
    let Some(path) = self.rollout_of(request.cfg, request.option, request.native_id)? else {
      return Ok(Err(SideRefusal::NoConversation));
    };
    let length = fs::metadata(&path)
      .with_context(|| format!("statting rollout {}", path.display()))?
      .len()
      .try_into()?;
    *self.started_on.lock().expect("the side fork mutex is not poisoned") = Some((path, length));

    let driver = CodexFactory::new(self.host.clone()).driver(
      Some(request.option),
      request.cfg,
      LaunchArgs { cgroup_session_id: None, manager_turn: true, ..Default::default() },
    )?;
    let mut argv = driver.exec_fork_head();
    let home = logins::option_login(request.cfg, request.option, &codex_home(&self.host))?.home;
    argv.extend(side_fork_guard_args(is_code_mode_only(&home, &request.option.model)));
    argv.extend(["--ephemeral", request.native_id, "-"].map(str::to_string));
    let mut base_env: Env = request.base_env.clone();
    agent_environment::confine_git_to_home(&mut base_env, request.cfg);
    base_env.insert(
      CHARLIEBOT_HOME_ENV.to_string(),
      request.cfg.charliebot_home.to_string_lossy().into_owned(),
    );
    let child_env = build_child_env(
      &base_env,
      &request.registry,
      ChildEnvPolicy::RegisteredEdits,
      Some(request.session_id),
      &Env::new(),
    );
    let mut env = driver.prepare_env(child_env)?;
    env.remove(RUN_TOKEN_ENV);
    env.remove(charliebot_core::cgroup::SESSION_CGROUP_ENV);
    Ok(Ok(SideCommand { argv, env }))
  }

  fn tools_note(&self) -> &'static str {
    "No tool works here: answer from the conversation alone, change nothing, run nothing, and leave the main task \
     alone."
  }

  fn pinned_login(&self, option: &BackendOption) -> anyhow::Result<Option<String>> {
    let account = options::parse(&option.type_fields).map_err(anyhow::Error::msg)?.account;
    Ok(Some(account.unwrap_or_else(|| DEFAULT_ACCOUNT_LABEL.to_string())))
  }

  /// A thread lives in the Codex home of its option's login.
  fn held_login(
    &self,
    option: &BackendOption,
    _recorded: Option<String>,
  ) -> anyhow::Result<Option<String>> {
    self.pinned_login(option)
  }

  fn records_requests(&self) -> bool {
    false
  }

  fn recorded_request(
    &self,
    cfg: &CharlieBotConfig,
    option: &BackendOption,
    native_id: &str,
    _base_env: &Env,
  ) -> anyhow::Result<Option<RecordedRequest>> {
    let Some(path) = self.rollout_of(cfg, option, native_id)? else { return Ok(None) };
    let account_label = logins::option_login(cfg, option, &codex_home(&self.host))?.label;
    Ok(newest_request(&path)?.map(|(model, at)| RecordedRequest {
      account_label: Some(account_label),
      model,
      at,
    }))
  }

  fn cache_ttl(&self) -> Duration {
    CACHE_TTL
  }

  fn cache_expired(&self, last_request_at: Option<UtcDateTime>) -> bool {
    last_request_at.is_some_and(|at| {
      UtcDateTime::now().into_inner() - at.into_inner()
        > time::Duration::seconds(CACHE_TTL.as_secs() as i64)
    })
  }

  fn answer(&self, stdout: &str, model: &str) -> anyhow::Result<SideAnswer> {
    let (answer, total) = parse_output(stdout)?;
    let started_on = self.started_on.lock().expect("the side fork mutex is not poisoned").clone();
    let (path, length) = started_on.context("the side fork has started no process")?;
    let Some(before) = tokens_before(&path, length, total.input)? else {
      return Ok(SideAnswer { answer, usage: None, cost_usd: None });
    };
    let own = total.minus(before)?;
    let usage = SideUsage {
      cache_read: own.cached,
      cache_write: own.cache_write,
      input: own.input.saturating_sub(own.cached + own.cache_write),
      output: own.output,
    };
    let cost_usd =
      match pricing::cost_usd(model, own.input as f64, own.cached as f64, own.output as f64) {
        Ok(cost) => Some(cost),
        Err(PriceError::NoRow { .. }) => None,
        Err(error) => return Err(error.into()),
      };
    Ok(SideAnswer { answer, usage: Some(usage), cost_usd })
  }
}

/// One Codex usage object. `input` includes the cached and cache-write tokens.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Tokens {
  input: u64,
  cached: u64,
  cache_write: u64,
  output: u64,
}

impl Tokens {
  fn of(usage: &Map<String, Value>) -> Self {
    let count = |name: &str| usage.get(name).and_then(Value::as_u64).unwrap_or(0);
    Self {
      input: count(usage_fields::INPUT_TOKENS),
      cached: count(usage_fields::CACHED_INPUT_TOKENS),
      cache_write: count(CACHE_WRITE_INPUT_TOKENS),
      output: count(usage_fields::OUTPUT_TOKENS),
    }
  }

  fn minus(self, earlier: Self) -> anyhow::Result<Self> {
    let less = |total: u64, part: u64| {
      total.checked_sub(part).context("the fork reports fewer tokens than the thread it forked")
    };
    Ok(Self {
      input: less(self.input, earlier.input)?,
      cached: less(self.cached, earlier.cached)?,
      cache_write: less(self.cache_write, earlier.cache_write)?,
      output: less(self.output, earlier.output)?,
    })
  }
}

/// The last agent message and the usage of the finished turn, which counts the forked thread's earlier tokens too.
fn parse_output(stdout: &str) -> anyhow::Result<(String, Tokens)> {
  let mut answer = None;
  let mut total = None;
  let mut failure = None;
  for line in stdout.lines() {
    let Ok(event) = serde_json::from_str::<Value>(line) else { continue };
    match event["type"].as_str() {
      Some(event_types::CODEX_ITEM_COMPLETED) if event["item"]["type"] == "agent_message" => {
        answer = event["item"]["text"].as_str().map(str::to_string);
      }
      Some(kind) if kind == CODEX_TURN_COMPLETED => {
        total = event["usage"].as_object().map(Tokens::of);
      }
      Some("turn.failed") => failure = event["error"]["message"].as_str().map(str::to_string),
      _ => {}
    }
  }
  if let Some(failure) = failure {
    bail!("Codex could not answer: {failure}");
  }
  let total = total.context("the Codex process ended without a completed turn")?;
  let answer = answer.filter(|text| !text.is_empty()).context("Codex answered with no text")?;
  Ok((answer, total))
}

/// The rollout's records, newest first.
fn visit_newest_first(
  bytes: &[u8],
  path: &Path,
  mut visit: impl FnMut(Map<String, Value>) -> anyhow::Result<bool>,
) -> anyhow::Result<()> {
  for line in bytes.rsplit(|byte| *byte == b'\n') {
    let Some(event) = rollout::parse_event_line(line, path, "codex_side_fork_parse_skip")? else {
      continue;
    };
    if !visit(event)? {
      break;
    }
  }
  Ok(())
}

/// The cumulative and latest-request usage of a `token_count` record, or `None` for any other record.
fn counted(event: &Map<String, Value>) -> anyhow::Result<Option<(Tokens, Tokens)>> {
  let Some(payload) = rollout::token_count_payload(event)? else { return Ok(None) };
  let part = |name: &str| payload.get("info").and_then(|info| info.get(name)?.as_object());
  Ok(
    part(usage_fields::TOTAL_TOKEN_USAGE)
      .zip(part(usage_fields::LAST_TOKEN_USAGE))
      .map(|(total, last)| (Tokens::of(total), Tokens::of(last))),
  )
}

/// The thread's cumulative usage that the fork loaded, or `None` when the rollout does not tell which. With no other
/// count after the first `length` bytes, that is their newest one. A running turn may have written more while the fork
/// started or ran. Each of these counts, and the one before them, is a possible base when the fork's input holds, on
/// top of it, at least the context of its request; only a single possible base is taken. A fork that made several
/// requests can fit a base that is too late, so a second one is never chosen between.
fn tokens_before(path: &Path, length: usize, fork_input: u64) -> anyhow::Result<Option<Tokens>> {
  let bytes = fs::read(path).with_context(|| format!("reading rollout {}", path.display()))?;
  let (earlier, later) = bytes.split_at(length.min(bytes.len()));
  // A thread without a count, such as a new one, has used nothing.
  let mut at_start = (Tokens::default(), Tokens::default());
  visit_newest_first(earlier, path, |event| {
    let count = counted(&event)?;
    at_start = count.unwrap_or(at_start);
    Ok(count.is_none())
  })?;
  let mut since = Vec::new();
  visit_newest_first(later, path, |event| {
    // Codex repeats a count that did not move, to report other limits.
    since.extend(counted(&event)?.filter(|(total, _)| *total != at_start.0));
    Ok(true)
  })?;
  since.dedup_by(|a, b| a.0 == b.0);
  if since.is_empty() {
    return Ok(Some(at_start.0));
  }
  since.push(at_start);
  let mut fitting = since.into_iter().filter(|(total, last)| {
    fork_input.checked_sub(total.input).is_some_and(|own| own >= last.input)
  });
  let base = fitting.next().filter(|_| fitting.next().is_none());
  Ok(base.map(|(total, _)| total))
}

/// The model and time of the thread's newest request. `None` when the rollout records none since its last compaction.
fn newest_request(path: &Path) -> anyhow::Result<Option<(String, UtcDateTime)>> {
  let bytes = fs::read(path).with_context(|| format!("reading rollout {}", path.display()))?;
  let mut at = None;
  let mut model = None;
  visit_newest_first(&bytes, path, |event| {
    let kind = event.get("type").and_then(Value::as_str);
    if at.is_none() {
      if kind == Some(COMPACTED) {
        return Ok(false);
      }
      if counted(&event)?.is_some() {
        let time = event.get("timestamp").and_then(Value::as_str).context("no timestamp")?;
        at = Some(UtcDateTime::parse(time)?);
      }
    } else if kind == Some(TURN_CONTEXT) {
      // The turn that made the request opened with this record.
      model =
        event.get("payload").and_then(|payload| payload["model"].as_str()).map(str::to_string);
      return Ok(false);
    }
    Ok(true)
  })?;
  Ok(model.zip(at))
}

/// The lifecycle's fork, one per question.
pub fn side_fork(host: &CodexHost) -> Arc<dyn SideFork> {
  Arc::new(CodexSideFork::new(host.clone()))
}

#[cfg(test)]
mod tests {
  use serde_json::json;
  use tempfile::TempDir;

  use super::*;

  fn usage(input: u64, cached: u64, output: u64) -> Value {
    json!({"input_tokens": input, "cached_input_tokens": cached, "output_tokens": output})
  }

  fn count(total: Value, last: Value) -> String {
    json!({"timestamp": "2026-10-18T11:59:00Z", "type": "event_msg", "payload": {"type": "token_count",
      "info": {"total_token_usage": total, "last_token_usage": last}}})
    .to_string()
  }

  fn turn(model: &str) -> String {
    json!({"type": "turn_context", "payload": {"model": model}}).to_string()
  }

  fn output(total: Value) -> String {
    [
      json!({"type": "thread.started", "thread_id": "t"}),
      json!({"type": "item.completed", "item": {"type": "error", "message": "a notice"}}),
      json!({"type": "item.completed", "item": {"type": "agent_message", "text": "hi"}}),
      json!({"type": "turn.completed", "usage": total}),
    ]
    .map(|event| event.to_string())
    .join("\n")
  }

  fn started(rollout: &str, later: &str) -> (TempDir, CodexSideFork) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rollout.jsonl");
    fs::write(&path, format!("{rollout}{later}")).unwrap();
    let host = CodexHost { home: dir.path().to_path_buf(), path: String::new() };
    let fork = CodexSideFork::new(host);
    *fork.started_on.lock().unwrap() = Some((path, rollout.len()));
    (dir, fork)
  }

  #[test]
  fn hosted_tools_stay_on_only_for_a_model_the_list_marks_code_mode_only() {
    let home = tempfile::tempdir().unwrap();
    assert!(!is_code_mode_only(home.path(), "a"), "no list");
    let list = json!({"models": [{"slug": "a", "tool_mode": "code_mode_only"}, {"slug": "b"}]});
    fs::write(home.path().join("models_cache.json"), list.to_string()).unwrap();
    assert!(is_code_mode_only(home.path(), "a"));
    assert!(!is_code_mode_only(home.path(), "b") && !is_code_mode_only(home.path(), "c"));
    let off = |code_mode_only| {
      side_fork_guard_args(code_mode_only).contains(&r#"web_search="disabled""#.to_string())
    };
    assert!(off(false) && !off(true));
  }

  const OWN: SideUsage = SideUsage { cache_read: 19_900, cache_write: 0, input: 200, output: 40 };

  /// A thread with one counted request, and the same thread after the running turn counted its next one.
  fn thread_and_later() -> (String, String) {
    let first = count(usage(30_000, 10_000, 500), usage(20_000, 9_000, 400));
    let next = count(usage(50_000, 29_000, 800), usage(20_000, 19_000, 300));
    (format!("{first}\n"), format!("{next}\n"))
  }

  #[test]
  fn with_no_later_count_the_base_is_exact() {
    let (thread, _) = thread_and_later();
    // A fork of several requests, and a repeat of the last count, leave the base as it is.
    let repeated = thread.clone();
    for later in ["", repeated.as_str()] {
      let (_dir, fork) = started(&thread, later);
      let answer = fork.answer(&output(usage(50_100, 29_900, 540)), "no-such-model").unwrap();
      assert_eq!(answer.answer, "hi");
      assert_eq!(answer.usage, Some(OWN));
      assert_eq!(answer.cost_usd, None);
      let (_dir, fork) = started(&thread, later);
      let several = fork.answer(&output(usage(90_100, 58_900, 540)), "m").unwrap();
      assert_eq!(several.usage.unwrap().cache_read, 48_900);
    }
  }

  #[test]
  fn a_later_count_that_the_fork_cannot_have_loaded_changes_nothing() {
    let (thread, later) = thread_and_later();
    let (_dir, fork) = started(&thread, &later);
    let answer = fork.answer(&output(usage(50_100, 29_900, 540)), "m").unwrap();
    assert_eq!(answer.usage, Some(OWN));
  }

  #[test]
  fn two_fitting_bases_give_the_answer_without_usage() {
    let (thread, later) = thread_and_later();
    let (_dir, fork) = started(&thread, &later);
    let answer = fork.answer(&output(usage(70_100, 48_900, 840)), "gpt-6-astra").unwrap();
    assert_eq!(answer.answer, "hi");
    assert_eq!(answer.usage, None);
    assert_eq!(answer.cost_usd, None);
  }

  #[test]
  fn a_failed_or_unfinished_turn_is_an_error() {
    let (_dir, fork) = started("", "");
    assert!(fork.answer("", "m").is_err());
    let failed = json!({"type": "turn.failed", "error": {"message": "limit"}}).to_string();
    assert!(fork.answer(&failed, "m").unwrap_err().to_string().contains("limit"));
  }

  #[test]
  fn the_newest_request_names_the_model_of_its_own_turn() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rollout.jsonl");
    let read = |lines: &[String]| {
      fs::write(&path, lines.join("\n")).unwrap();
      newest_request(&path).unwrap().map(|(model, _)| model)
    };
    let counted = count(usage(1, 0, 1), usage(1, 0, 1));
    // A turn that has opened and made no request yet proves nothing about its model.
    assert_eq!(read(&[turn("old"), counted.clone(), turn("new")]).as_deref(), Some("old"));
    assert_eq!(read(&[turn("old")]), None);
    let compacted = json!({"type": "compacted", "payload": {}}).to_string();
    assert_eq!(read(&[turn("old"), counted, compacted]), None);
  }
}

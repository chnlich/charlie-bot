//! Cold-cache compaction of an account's Claude transcript, on the model of the `backends.calls.compaction` option.

use charliebot_core::logging::AGENTS_LOG_TARGET;
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::File;
use std::io::{BufRead, BufReader, ErrorKind};
use std::path::Path;
use std::time::Duration as StdDuration;

use anyhow::Context;
use charliebot_core::config::{BackendOption, CallClass, CharlieBotConfig};
use charliebot_core::event_types::{
  COMPACT_BOUNDARY, COMPACT_POST_TOKENS, COMPACT_PRE_TOKENS, COST_STATE, EDIT_TOOL, GLOB_TOOL,
  GREP_TOOL, IS_ERROR, MODEL_USAGE, NOTEBOOK_EDIT_TOOL, READ_TOOL, SHELL_TOOL, SKILL_TOOL,
  WRITE_TOOL,
};
use charliebot_core::model_id;
use charliebot_core::subagent::AGENT_TOOL;
use charliebot_core::text_repr::is_truthy;
use charliebot_core::web_search::TOOL_NAME;
use charliebot_services::backend::{EmitFn, Env};
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::run_records::RunKind;
use nix::sys::signal::Signal;
use serde_json::{Map, Value, json};
use time::Duration;
use tokio::io::AsyncReadExt;
use tokio::time::timeout;

use charliebot_agents::transport::cgroup::SessionCgroupConfig;
use charliebot_agents::transport::kill;
use charliebot_agents::transport::spawn::{
  ChildStdin, SpawnSetup, SpawnSpec, SpawnedChild, spawn_with_setup,
};
use charliebot_agents::transport::unread_prompt;
use charliebot_core::proc_status;

use super::{
  DISALLOWED_TOOLS_FLAG, HEADLESS_DISALLOWED_TOOLS, claude_accounts, claude_launch, login_dirs,
};

pub const CACHE_TTL: StdDuration = StdDuration::from_secs(60 * 60);
pub const CLAUDE_COMPACTION_TIMEOUT: StdDuration = StdDuration::from_secs(900);
const COMPACT_PROMPT: &[u8] = b"/compact\n";
const USAGE_COUNTERS: [&str; 4] =
  ["inputTokens", "outputTokens", "cacheReadInputTokens", "cacheCreationInputTokens"];

/// The quoted `COMPACT_BOUNDARY` word that selects a transcript line carrying a compaction boundary, so
/// `read_transcript_rows` parses only the selected lines.
fn boundary_marker() -> String {
  format!("\"{COMPACT_BOUNDARY}\"")
}

/// The quoted `COST_STATE` word that selects a transcript line carrying a per-model cost state, so
/// `read_transcript_rows` parses only the selected lines.
fn cost_state_marker() -> String {
  format!("\"{COST_STATE}\"")
}

/// The tools the compaction command disallows in addition to `HEADLESS_DISALLOWED_TOOLS`.
fn extra_compaction_tools() -> String {
  [
    SHELL_TOOL,
    READ_TOOL,
    WRITE_TOOL,
    EDIT_TOOL,
    NOTEBOOK_EDIT_TOOL,
    GLOB_TOOL,
    GREP_TOOL,
    TOOL_NAME,
    "WebFetch",
    SKILL_TOOL,
    "ToolSearch",
    "KillShell",
    AGENT_TOOL,
  ]
  .join(",")
}

pub use charliebot_services::backend::{CompactionOutcome, CompactionRun};

/// The option `backends.calls.compaction` names, or `None` when the key is unset: an unset key compacts nothing.
fn compaction_option(cfg: &CharlieBotConfig) -> Option<&BackendOption> {
  cfg.backends.call_option(CallClass::Compaction)
}

/// Whether the model's family is one `accounts.claude_compaction.families` lists. A configured compaction with no
/// families list is an error that names the key, so no session is compacted on a guessed family.
fn family_is_compacted(cfg: &CharlieBotConfig, model: Option<&str>) -> anyhow::Result<bool> {
  let families = cfg.accounts.claude_compaction.families.as_ref().context(
    "accounts.claude_compaction.families is unset while backends.calls.compaction is set",
  )?;
  Ok(families.contains(&model_id::family(model)))
}

/// Whether a session on `model` may compact at all: `backends.calls.compaction` is set and the family is listed.
fn compaction_applies(cfg: &CharlieBotConfig, model: Option<&str>) -> anyhow::Result<bool> {
  Ok(compaction_option(cfg).is_some() && family_is_compacted(cfg, model)?)
}

pub fn cache_expired(last_request_at: Option<UtcDateTime>, now: Option<UtcDateTime>) -> bool {
  older_than(last_request_at, now, CACHE_TTL)
}

/// Whether the last request is more than `limit` before `now`; false without one.
pub fn older_than(
  last_request_at: Option<UtcDateTime>,
  now: Option<UtcDateTime>,
  limit: StdDuration,
) -> bool {
  let Some(last_request_at) = last_request_at else {
    return false;
  };
  let now = claude_accounts::now_or(now);
  now.into_inner() - last_request_at.into_inner()
    > Duration::seconds(i64::try_from(limit.as_secs()).unwrap_or(i64::MAX))
}

pub fn expired_cache_compaction_wanted(
  cfg: &CharlieBotConfig,
  model: Option<&str>,
  context_tokens: Option<i64>,
  last_request_at: Option<UtcDateTime>,
  now: Option<UtcDateTime>,
) -> anyhow::Result<bool> {
  if !compaction_applies(cfg, model)? {
    return Ok(false);
  }
  Ok(
    context_tokens.is_some_and(|tokens| {
      u64::try_from(tokens)
        .is_ok_and(|tokens| tokens >= cfg.accounts.claude_compaction.expired_cache_tokens)
    }) && cache_expired(last_request_at, now),
  )
}

pub fn relay_compaction_wanted(
  cfg: &CharlieBotConfig,
  model: Option<&str>,
  context_tokens: Option<i64>,
) -> anyhow::Result<bool> {
  if !compaction_applies(cfg, model)? {
    return Ok(false);
  }
  Ok(context_tokens.is_some_and(|tokens| {
    u64::try_from(tokens).is_ok_and(|tokens| tokens >= cfg.accounts.claude_compaction.relay_tokens)
  }))
}

/// The object rows of the transcript's lines that contain any of `markers`.
pub(crate) fn read_transcript_rows(path: &Path, markers: &[&str]) -> anyhow::Result<Vec<Value>> {
  let file = File::open(path).with_context(|| format!("opening transcript {}", path.display()))?;
  let mut file = BufReader::new(file);
  let mut rows = Vec::new();
  let mut bytes = Vec::new();
  loop {
    bytes.clear();
    if file.read_until(b'\n', &mut bytes)? == 0 {
      break;
    }
    let line = String::from_utf8_lossy(&bytes);
    if !markers.iter().any(|marker| line.contains(marker)) {
      continue;
    }
    if let Ok(row) = serde_json::from_str::<Value>(&line)
      && row.is_object()
    {
      rows.push(row);
    }
  }
  Ok(rows)
}

/// What one pass over a transcript tells a compaction run.
#[derive(Debug, PartialEq)]
struct CompactionReading {
  boundaries: usize,
  /// `modelUsage` of the newest cost-state row.
  model_usage: Map<String, Value>,
  /// `compactMetadata` of the newest boundary row, with snake-case keys.
  boundary_metadata: Option<Value>,
}

fn read_compaction_state(path: &Path) -> anyhow::Result<CompactionReading> {
  let mut reading =
    CompactionReading { boundaries: 0, model_usage: Map::new(), boundary_metadata: None };
  for row in read_transcript_rows(path, &[&boundary_marker(), &cost_state_marker()])? {
    if row.get("subtype").and_then(Value::as_str) == Some(COMPACT_BOUNDARY) {
      reading.boundaries += 1;
      reading.boundary_metadata = row
        .get("compactMetadata")
        .and_then(Value::as_object)
        .map(|meta| Value::Object(snake_case_keys(meta)));
    }
    if row.get("type").and_then(Value::as_str) == Some(COST_STATE) {
      reading.model_usage =
        row.get(MODEL_USAGE).and_then(Value::as_object).cloned().unwrap_or_default();
    }
  }
  Ok(reading)
}

fn snake_case_keys(meta: &Map<String, Value>) -> Map<String, Value> {
  meta
    .iter()
    .map(|(key, value)| {
      let mut converted = String::new();
      let characters = key.chars().collect::<Vec<_>>();
      let indexed = characters.iter().enumerate();
      for (index, character) in indexed {
        if character.is_ascii_uppercase()
          && index > 0
          && (characters[index - 1].is_ascii_lowercase() || characters[index - 1].is_ascii_digit())
        {
          converted.push('_');
        }
        converted.push(character.to_ascii_lowercase());
      }
      (converted, value.clone())
    })
    .collect()
}

pub fn compaction_command(
  session_id: &str,
  charliebot_session_id: &str,
  model: &str,
) -> Vec<String> {
  let mut settings = Map::new();
  settings.insert(claude_launch::DISABLE_CONNECTOR_SETTINGS_KEY.to_string(), Value::Bool(true));
  settings.extend(claude_launch::compaction_context_hook_settings(charliebot_session_id));
  vec![
    "claude".to_string(),
    "-p".to_string(),
    "--resume".to_string(),
    session_id.to_string(),
    "--model".to_string(),
    model.to_string(),
    "--output-format".to_string(),
    "json".to_string(),
    DISALLOWED_TOOLS_FLAG.to_string(),
    format!("{},{}", HEADLESS_DISALLOWED_TOOLS, extra_compaction_tools()),
    "--settings".to_string(),
    Value::Object(settings).to_string(),
  ]
}

/// Build the compaction environment from the launch environment, the selected account directory and the compacted
/// session's option window.
pub fn compaction_env_from(
  config_dir: &Path,
  inherited: &Env,
  run_kind: RunKind,
  context_window: Option<u64>,
) -> anyhow::Result<Env> {
  let mut env = inherited.clone();
  env.remove(charliebot_agents::launch_loop::SESSION_ID_ENV);
  super::claude_child_env(&mut env);
  let headless = claude_launch::headless_claude_env(run_kind, context_window, &env);
  env.extend(headless);
  env.remove(login_dirs::CLAUDE_CONFIG_DIR_ENV);
  let path = login_dirs::config_dir_path(
    &config_dir.to_string_lossy(),
    inherited.get(charliebot_core::paths::HOME_ENV).map(String::as_str),
  )?;
  env.insert(login_dirs::CLAUDE_CONFIG_DIR_ENV.to_string(), path.to_string_lossy().into_owned());
  Ok(env)
}

fn models_that_grew(result: &Value, baseline: &Map<String, Value>) -> Vec<String> {
  result
    .get(MODEL_USAGE)
    .and_then(Value::as_object)
    .into_iter()
    .flat_map(|usage| usage.iter())
    .filter_map(|(name, counters)| {
      let restored = baseline.get(name).and_then(Value::as_object);
      USAGE_COUNTERS
        .iter()
        .any(|counter| {
          let current = counters.get(*counter).and_then(Value::as_f64).unwrap_or(0.0);
          let previous =
            restored.and_then(|values| values.get(*counter)).and_then(Value::as_f64).unwrap_or(0.0);
          current > previous
        })
        .then(|| name.clone())
    })
    .collect()
}

fn result_object(stdout: &[u8]) -> Option<Value> {
  String::from_utf8_lossy(stdout)
    .lines()
    .rev()
    .find(|line| !line.trim().is_empty())
    .and_then(|line| serde_json::from_str::<Value>(line).ok())
    .filter(Value::is_object)
}

fn cache_read_growth(result: &Value, baseline: &Map<String, Value>, models: &[String]) -> i64 {
  models
    .iter()
    .map(|name| {
      let current = result
        .pointer(&format!("/{MODEL_USAGE}/{name}/cacheReadInputTokens"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
      let previous = baseline
        .get(name)
        .and_then(|value| value.get("cacheReadInputTokens"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
      current - previous
    })
    .sum()
}

pub fn judge(
  returncode: i32,
  stdout: &[u8],
  baseline: &Map<String, Value>,
  before: usize,
  after: usize,
  family: &str,
) -> CompactionOutcome {
  let Some(result) = result_object(stdout) else {
    return CompactionOutcome {
      ok: false,
      error: Some(format!("exit {returncode}, no JSON result on stdout")),
      models: vec![],
      post_tokens: None,
      cache_read_tokens: None,
    };
  };
  let models = models_that_grew(&result, baseline);
  if returncode != 0 || result.get(IS_ERROR).and_then(Value::as_bool) == Some(true) {
    let detail = result
      .get("result")
      .filter(|value| is_truthy(*value))
      .map_or_else(String::new, |value| {
        value.as_str().map(str::to_string).unwrap_or_else(|| value.to_string())
      })
      .trim()
      .chars()
      .take(200)
      .collect::<String>();
    // The fallback applies to the stripped text, so a blank result reads as no result.
    let detail = if detail.is_empty() { "run reported an error".to_string() } else { detail };
    return CompactionOutcome {
      ok: false,
      error: Some(format!("exit {returncode}: {detail}")),
      models,
      post_tokens: None,
      cache_read_tokens: None,
    };
  }
  if after <= before {
    return CompactionOutcome {
      ok: false,
      error: Some("transcript gained no compact_boundary row".to_string()),
      models,
      post_tokens: None,
      cache_read_tokens: None,
    };
  }
  if models.is_empty() || models.iter().any(|model| model_id::family(Some(model)) != family) {
    return CompactionOutcome {
      ok: false,
      error: Some(format!(
        "compaction served by {}",
        if models.is_empty() { "no model".to_string() } else { models.join(", ") }
      )),
      models,
      post_tokens: None,
      cache_read_tokens: None,
    };
  }
  CompactionOutcome {
    ok: true,
    error: None,
    cache_read_tokens: Some(cache_read_growth(&result, baseline, &models)),
    models,
    post_tokens: None,
  }
}

#[allow(clippy::too_many_arguments)]
pub async fn compact_with_sonnet(
  session_id: &str,
  cwd: &Path,
  config_dir: &Path,
  base_env: &Env,
  pre_tokens: Option<i64>,
  emit: &EmitFn,
  cfg: &CharlieBotConfig,
  session_cgroup_id: &str,
  account_label: &str,
  trigger: &str,
  timeout_duration: StdDuration,
  run_kind: RunKind,
  context_window: Option<u64>,
) -> anyhow::Result<bool> {
  compact_with_sonnet_inner(
    CompactionInput {
      session_id,
      cwd,
      config_dir,
      pre_tokens,
      emit,
      cfg,
      session_cgroup_id,
      account_label,
      trigger,
      timeout_duration,
    },
    |config_dir| compaction_env_from(config_dir, base_env, run_kind, context_window),
  )
  .await
}

struct CompactionInput<'a> {
  session_id: &'a str,
  cwd: &'a Path,
  config_dir: &'a Path,
  pre_tokens: Option<i64>,
  emit: &'a EmitFn,
  cfg: &'a CharlieBotConfig,
  session_cgroup_id: &'a str,
  account_label: &'a str,
  trigger: &'a str,
  timeout_duration: StdDuration,
}

async fn compact_with_sonnet_inner(
  input: CompactionInput<'_>,
  make_env: impl FnOnce(&Path) -> anyhow::Result<Env>,
) -> anyhow::Result<bool> {
  let CompactionInput {
    session_id,
    cwd,
    config_dir,
    pre_tokens,
    emit,
    cfg,
    session_cgroup_id,
    account_label,
    trigger,
    timeout_duration,
  } = input;
  let Some(option) = compaction_option(cfg) else {
    return Ok(false);
  };
  let env = make_env(config_dir)?;
  let family = model_id::family(Some(&option.model));
  let outcome = run_compaction_inner(CompactionRun {
    argv: compaction_command(session_id, session_cgroup_id, &option.model),
    env,
    cwd,
    config_dir,
    session_id,
    family: &family,
    model: &option.model,
    trigger: "manual",
    failure_trigger: None,
    pre_tokens,
    emit,
    cfg,
    session_cgroup_id: Some(session_cgroup_id),
    account_label,
    timeout_duration,
  })
  .await?;
  if !outcome.ok {
    tracing::warn!(target: AGENTS_LOG_TARGET, session = %session_id, account = account_label, trigger, "claude_compaction_failed");
  }
  Ok(outcome.ok)
}

/// Run the supplied Claude CLI line with `/compact`, judge its final JSON result, and emit the caller's event triggers.
pub async fn run_compaction(run: CompactionRun<'_>) -> anyhow::Result<CompactionOutcome> {
  run_compaction_inner(run).await
}

async fn run_compaction_inner(run: CompactionRun<'_>) -> anyhow::Result<CompactionOutcome> {
  let CompactionRun {
    argv,
    env,
    cwd,
    config_dir,
    session_id,
    family,
    model,
    trigger,
    failure_trigger,
    pre_tokens,
    emit,
    cfg,
    session_cgroup_id,
    account_label,
    timeout_duration,
  } = run;
  let log_session_id = if trigger == "idle" {
    session_cgroup_id.context("idle compaction has no CharlieBot session id")?
  } else {
    session_id
  };
  let program = argv.first().context("compaction argv is empty")?;
  let searched_dir = config_dir.to_path_buf();
  let searched_id = session_id.to_string();
  let found = claude_accounts::on_blocking_pool(move || {
    let Some(transcript) = claude_accounts::transcript_path(&searched_dir, &searched_id)? else {
      return Ok(None);
    };
    let reading = read_compaction_state(&transcript)?;
    Ok(Some((transcript, reading)))
  })
  .await?;
  let Some((transcript, before)) = found else {
    let error = format!("no transcript for {session_id} under {}", config_dir.display());
    return fail(emit, &error, log_session_id, account_label, model, failure_trigger).await;
  };
  tracing::info!(target: AGENTS_LOG_TARGET, cc_session_id = session_id, pre_tokens, session = %log_session_id, account = account_label, trigger, "claude_compaction_starting");
  let spec = SpawnSpec::new(
    program,
    argv.iter().skip(1).map(OsString::from).collect(),
    Some(cwd.to_path_buf()),
    env
      .into_iter()
      .map(|(name, value)| (OsString::from(name), OsString::from(value)))
      .collect::<HashMap<_, _>>(),
    session_cgroup_id.map(str::to_string),
    SessionCgroupConfig::from_config(cfg),
  );
  let SpawnedChild { mut child, prompt, .. } = match spawn_with_setup(
    &spec,
    None,
    ChildStdin::Prompt(COMPACT_PROMPT.to_vec()),
    SpawnSetup::ChildSideCgroup,
  )
  .await
  {
    Ok(spawned) => spawned,
    Err(error) => {
      let error = format!("could not start {program}: {error}");
      return fail(emit, &error, log_session_id, account_label, model, failure_trigger).await;
    }
  };
  let pid = child.id().expect("spawned compaction process has a pid");
  let prompt = prompt.expect("a prompt spawn returns its prompt write");
  let (_, written) = prompt.finish().await;
  // A CLI that closed its stdin is judged by its exit below.
  let unread = match written {
    Err(error) if error.kind() == ErrorKind::BrokenPipe => Some(error),
    written => {
      written?;
      None
    }
  };
  let mut stdout = child.stdout.take().expect("compaction stdout is piped");
  let mut stderr = child.stderr.take().expect("compaction stderr is piped");
  let stdout_reader = tokio::spawn(async move {
    let mut output = Vec::new();
    AsyncReadExt::read_to_end(&mut stdout, &mut output).await?;
    Ok::<_, std::io::Error>(output)
  });
  let stderr_reader = tokio::spawn(async move {
    let mut output = Vec::new();
    AsyncReadExt::read_to_end(&mut stderr, &mut output).await?;
    Ok::<_, std::io::Error>(output)
  });
  let status = match timeout(timeout_duration, child.wait()).await {
    Ok(result) => result?,
    Err(_) => {
      kill::kill_process_group(pid, Signal::SIGKILL);
      child.wait().await?;
      stdout_reader.await.context("joining timed-out compaction stdout reader")??;
      stderr_reader.await.context("joining timed-out compaction stderr reader")??;
      if let Some(error) = unread {
        return Err(error.into());
      }
      let error = format!("timed out after {} s", timeout_duration.as_secs());
      return fail(emit, &error, log_session_id, account_label, model, failure_trigger).await;
    }
  };
  let stdout = stdout_reader.await.context("joining compaction stdout reader")??;
  let stderr = stderr_reader.await.context("joining compaction stderr reader")??;
  let after = claude_accounts::on_blocking_pool(move || read_compaction_state(&transcript)).await?;
  let exit_code = proc_status::code_of(status).expect("an exit status has a code or signal");
  if let Some(error) = unread {
    unread_prompt::judge(error, Some(exit_code))?;
  }
  let mut outcome =
    judge(exit_code, &stdout, &before.model_usage, before.boundaries, after.boundaries, family);
  if !outcome.ok {
    let stderr = String::from_utf8_lossy(&stderr);
    let stderr = stderr.trim();
    let stderr_tail =
      stderr.chars().rev().take(300).collect::<String>().chars().rev().collect::<String>();
    let error = outcome.error.as_deref().expect("failed compaction has an error");
    tracing::warn!(
      target: AGENTS_LOG_TARGET,
      cc_session_id = session_id,
      error,
      models = ?outcome.models,
      stderr = %stderr_tail,
      session = %log_session_id,
      account = account_label,
      trigger,
      "claude_compaction_failed"
    );
    emit(charliebot_agents::event_builders::make_context_compact_failed_event(
      Some(error),
      Some(model),
      failure_trigger,
    ))
    .await?;
    return Ok(outcome);
  }
  let mut metadata = after.boundary_metadata;
  if let Some(pre_tokens) = pre_tokens {
    let object = metadata
      .get_or_insert_with(|| Value::Object(Map::new()))
      .as_object_mut()
      .expect("compact metadata is an object");
    object.insert(COMPACT_PRE_TOKENS.to_string(), json!(pre_tokens));
  }
  outcome.post_tokens = metadata
    .as_ref()
    .and_then(|metadata| metadata.get(COMPACT_POST_TOKENS))
    .and_then(Value::as_i64);
  tracing::info!(
    target: AGENTS_LOG_TARGET,
    cc_session_id = session_id,
    pre_tokens = ?metadata.as_ref().and_then(|value| value.get(COMPACT_PRE_TOKENS)),
    post_tokens = ?outcome.post_tokens,
    cache_read_tokens = ?outcome.cache_read_tokens,
    models = ?outcome.models,
    session = %log_session_id,
    account = account_label,
    trigger,
    "claude_compaction_done"
  );
  emit(charliebot_agents::event_builders::make_context_compacted_event(
    trigger,
    metadata,
    Some(model),
  ))
  .await?;
  Ok(outcome)
}

async fn fail(
  emit: &EmitFn,
  error: &str,
  log_session_id: &str,
  account_label: &str,
  model: &str,
  trigger: Option<&str>,
) -> anyhow::Result<CompactionOutcome> {
  tracing::warn!(target: AGENTS_LOG_TARGET, error, session = %log_session_id, account = account_label, trigger, "claude_compaction_failed");
  emit(charliebot_agents::event_builders::make_context_compact_failed_event(
    Some(error),
    Some(model),
    trigger,
  ))
  .await?;
  Ok(CompactionOutcome {
    ok: false,
    error: Some(error.to_string()),
    models: Vec::new(),
    post_tokens: None,
    cache_read_tokens: None,
  })
}

#[cfg(test)]
mod transcript_read_tests;

#[cfg(test)]
mod tests {
  use std::fs;
  use std::os::unix::fs::symlink;
  use std::sync::{Arc, Mutex};

  use charliebot_services::RuntimeHooks;

  use super::*;
  use crate::drivers::claude_code::test_support::fake_program_bin;

  #[test]
  fn compaction_command_disables_skills_and_installs_the_compaction_context_hook() {
    let command = compaction_command("claude-session", "charlie-session", "claude-sonnet-5");
    let disallowed_index =
      command.iter().position(|value| *value == DISALLOWED_TOOLS_FLAG).unwrap();
    assert_eq!(
      command[disallowed_index + 1],
      concat!(
        "Monitor,ScheduleWakeup,CronCreate,CronDelete,CronList,Workflow,SendMessage,ListAgents,",
        "ShareOnboardingGuide,RemoteTrigger,PublishPlugin,SavePlugin,PushNotification,Bash,Read,Write,Edit,NotebookEdit,Glob,Grep,WebSearch,WebFetch,",
        "Skill,ToolSearch,KillShell,Agent"
      )
    );
    assert!(command[disallowed_index + 1].split(',').any(|tool| tool == "Skill"));
    assert_eq!(command.iter().filter(|value| **value == "--settings").count(), 1);
    let settings =
      command[command.iter().position(|value| value == "--settings").unwrap() + 1].clone();
    assert_eq!(
      settings,
      concat!(
        r#"{"disableClaudeAiConnectors":true,"hooks":{"SessionStart":[{"matcher":"compact","hooks":["#,
        r#"{"type":"command","command":"charliebot compaction-context --session charlie-session --slot 1"},"#,
        r#"{"type":"command","command":"charliebot compaction-context --session charlie-session --slot 2"},"#,
        r#"{"type":"command","command":"charliebot compaction-context --session charlie-session --slot 3"},"#,
        r#"{"type":"command","command":"charliebot compaction-context --session charlie-session --slot 4"},"#,
        r#"{"type":"command","command":"charliebot compaction-context --session charlie-session --slot 5"},"#,
        r#"{"type":"command","command":"charliebot compaction-context --session charlie-session --slot 6"}]}]}}"#,
      )
    );
    let settings: Value = serde_json::from_str(&settings).unwrap();
    assert_eq!(settings["disableClaudeAiConnectors"], json!(true));
    let [session_start] = settings["hooks"]["SessionStart"].as_array().unwrap().as_slice() else {
      panic!("one SessionStart entry");
    };
    assert_eq!(session_start["matcher"], "compact");
    let commands: Vec<&str> = session_start["hooks"]
      .as_array()
      .unwrap()
      .iter()
      .map(|hook| hook["command"].as_str().unwrap())
      .collect();
    let expected: Vec<String> = (1..=6)
      .map(|slot| format!("charliebot compaction-context --session charlie-session --slot {slot}"))
      .collect();
    assert_eq!(commands, expected);
  }

  const SONNET_OPTION: &str =
    "  - {id: claude-sonnet, label: Sonnet, type: cc-claude, model: claude-sonnet-5}\n";

  fn load(home: &Path, yaml: &str) -> CharlieBotConfig {
    fs::create_dir_all(home).unwrap();
    fs::write(home.join("config.yaml"), yaml).unwrap();
    let mut registry = RuntimeHooks::new();
    registry
      .install_package("backends.claude_code", |hooks| {
        crate::drivers::claude_code::register(hooks).map(|_| ())
      })
      .unwrap();
    registry.load_config(home).unwrap()
  }

  /// A home whose compaction runs on the Sonnet option, for the families that Fable sessions name.
  pub(super) fn config(home: &Path) -> CharlieBotConfig {
    load(
      home,
      &format!(
        "server:\n  session_memory_max_mb: 0\naccounts:\n  claude: []\n  claude_compaction:\n    families: [fable]\n\
         backends:\n  options:\n{SONNET_OPTION}  calls:\n    compaction: claude-sonnet\n"
      ),
    )
  }

  #[test]
  fn an_unset_compaction_key_compacts_nothing_and_an_unset_families_list_names_its_key() {
    let root = tempfile::tempdir().unwrap();
    let fable = Some("claude-fable-5-2");
    let unset = load(
      &root.path().join("unset"),
      "server:\n  session_memory_max_mb: 0\naccounts:\n  claude: []\n",
    );
    assert!(!relay_compaction_wanted(&unset, fable, Some(200_000)).unwrap());
    assert!(!expired_cache_compaction_wanted(&unset, fable, Some(200_000), None, None).unwrap());

    let no_families = load(
      &root.path().join("families"),
      &format!(
        "server:\n  session_memory_max_mb: 0\nbackends:\n  options:\n{SONNET_OPTION}  calls:\n    compaction: claude-sonnet\n"
      ),
    );
    let error = relay_compaction_wanted(&no_families, fable, Some(200_000)).unwrap_err();
    assert!(error.to_string().contains("accounts.claude_compaction.families"), "{error}");
  }

  #[test]
  fn a_fable_session_compacts_on_the_configured_option_and_other_families_do_not() {
    let root = tempfile::tempdir().unwrap();
    let cfg = config(root.path());
    assert_eq!(
      compaction_option(&cfg).map(|option| option.model.as_str()),
      Some("claude-sonnet-5")
    );
    assert!(relay_compaction_wanted(&cfg, Some("claude-fable-5-2"), Some(100_000)).unwrap());
    assert!(!relay_compaction_wanted(&cfg, Some("claude-fable-5-2"), Some(99_999)).unwrap());
    assert!(!relay_compaction_wanted(&cfg, Some("claude-opus-5-5"), Some(200_000)).unwrap());
  }

  fn fake_env(bin: &Path, home: &Path, config_dir: &Path) -> Env {
    let inherited = Env::from([
      ("HOME".to_string(), home.to_string_lossy().into_owned()),
      ("PATH".to_string(), format!("{}:/usr/bin:/bin", bin.display())),
      ("CLAUDECODE".to_string(), "nested".to_string()),
      ("CLAUDE_CONFIG_DIR".to_string(), "/synthetic/inherited".to_string()),
      (charliebot_agents::launch_loop::SESSION_ID_ENV.to_string(), "parent-session".to_string()),
    ]);
    let env = compaction_env_from(config_dir, &inherited, RunKind::ManagerTurn, None).unwrap();
    assert!(!env.contains_key("CLAUDECODE"));
    assert!(!env.contains_key(charliebot_agents::launch_loop::SESSION_ID_ENV));
    assert_eq!(env.get("CLAUDE_CONFIG_DIR").unwrap(), &config_dir.to_string_lossy());
    assert_eq!(env.get("CLAUDE_CODE_DISABLE_AUTO_MEMORY").unwrap(), "1");
    assert!(inherited.contains_key("CLAUDECODE"));
    env
  }

  /// Stages the fake `claude` for one run: it records its argv and stdin under `root`, then plays the steps of `mode`.
  fn stage_claude(bin: &Path, root: &Path, mode: Vec<Value>) {
    let mut steps = vec![
      json!({"record_argv": root.join("arguments.txt")}),
      json!({"record_stdin": root.join("prompt.txt")}),
    ];
    steps.extend(mode);
    fs::write(
      bin.join(charliebot_core::paths::PROBE_FILE_NAME),
      json!({"claude": steps}).to_string(),
    )
    .unwrap();
  }

  pub(super) fn emit_sink() -> (EmitFn, Arc<Mutex<Vec<Value>>>) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&events);
    (
      Arc::new(move |event| {
        let sink = Arc::clone(&sink);
        Box::pin(async move {
          sink.lock().unwrap().push(event);
          Ok(())
        })
      }),
      events,
    )
  }

  fn call<'a>(
    session_id: &'a str,
    cwd: &'a Path,
    config_dir: &'a Path,
    emit: &'a EmitFn,
    cfg: &'a CharlieBotConfig,
    timeout_duration: StdDuration,
  ) -> CompactionInput<'a> {
    CompactionInput {
      session_id,
      cwd,
      config_dir,
      pre_tokens: Some(125_000),
      emit,
      cfg,
      session_cgroup_id: "synthetic-session",
      account_label: "synthetic-account",
      trigger: "expired_cache",
      timeout_duration,
    }
  }

  #[ignore = "integration"]
  #[tokio::test]
  async fn fake_claude_compaction_checks_env_argv_success_failure_and_timeout_notices() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let cfg = config(&home);
    let account = root.path().join("account");
    let bin = root.path().join("bin");
    let cwd = root.path().join("work");
    let transcript = account.join("projects/work/session-id.jsonl");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    fs::create_dir_all(&cwd).unwrap();
    fs::write(&transcript, "{\"type\":\"user\",\"message\":{}}\n").unwrap();
    symlink(fake_program_bin(), bin.join("claude")).unwrap();
    let (emit, events) = emit_sink();
    let inherited = fake_env(&bin, &home, &account);

    stage_claude(
      &bin,
      root.path(),
      vec![
        json!({"append": {"path": transcript, "text": "{\"type\":\"system\",\"subtype\":\"compact_boundary\"}\n"}}),
        json!({"stdout": "{\"is_error\":false,\"modelUsage\":{\"claude-sonnet-5\":{\"inputTokens\":1}}}\n"}),
        json!({"exit": 0}),
      ],
    );
    let success_env = inherited.clone();
    let succeeded = compact_with_sonnet_inner(
      call("session-id", &cwd, &account, &emit, &cfg, StdDuration::from_secs(30)),
      move |path| compaction_env_from(path, &success_env, RunKind::ManagerTurn, None),
    )
    .await
    .unwrap();
    assert!(succeeded);
    assert_eq!(fs::read_to_string(root.path().join("prompt.txt")).unwrap(), "/compact\n");
    let args = fs::read_to_string(root.path().join("arguments.txt")).unwrap();
    assert!(args.contains("--resume\nsession-id\n--model\nclaude-sonnet-5"));
    assert!(args
      .contains(concat!(
        "--settings\n{\"disableClaudeAiConnectors\":true,\"hooks\":{\"SessionStart\":[{\"matcher\":\"compact\",\"hooks\":[",
        "{\"type\":\"command\",\"command\":\"charliebot compaction-context --session synthetic-session --slot 1\"},",
        "{\"type\":\"command\",\"command\":\"charliebot compaction-context --session synthetic-session --slot 2\"},",
        "{\"type\":\"command\",\"command\":\"charliebot compaction-context --session synthetic-session --slot 3\"},",
        "{\"type\":\"command\",\"command\":\"charliebot compaction-context --session synthetic-session --slot 4\"},",
        "{\"type\":\"command\",\"command\":\"charliebot compaction-context --session synthetic-session --slot 5\"},",
        "{\"type\":\"command\",\"command\":\"charliebot compaction-context --session synthetic-session --slot 6\"}]}]}}"
      )));
    assert_eq!(events.lock().unwrap()[0]["type"], charliebot_core::event_types::CONTEXT_COMPACTED);
    assert_eq!(events.lock().unwrap()[0]["compact_metadata"]["pre_tokens"], 125_000);

    fs::write(&transcript, "{\"type\":\"user\",\"message\":{}}\n").unwrap();
    stage_claude(
      &bin,
      root.path(),
      vec![
        json!({"stdout": "{\"is_error\":true,\"result\":\"synthetic compaction failure\"}\n"}),
        json!({"exit": 7}),
      ],
    );
    let failure_env = inherited.clone();
    let failed = compact_with_sonnet_inner(
      call("session-id", &cwd, &account, &emit, &cfg, StdDuration::from_secs(30)),
      move |path| compaction_env_from(path, &failure_env, RunKind::ManagerTurn, None),
    )
    .await
    .unwrap();
    assert!(!failed);
    assert_eq!(
      events.lock().unwrap()[1]["type"],
      charliebot_core::event_types::CONTEXT_COMPACT_FAILED
    );

    fs::write(&transcript, "{\"type\":\"user\",\"message\":{}}\n").unwrap();
    stage_claude(&bin, root.path(), vec![json!({"sleep_ms": 5000}), json!({"exit": 0})]);
    let timeout_env = inherited;
    let timed_out = compact_with_sonnet_inner(
      call("session-id", &cwd, &account, &emit, &cfg, StdDuration::from_millis(100)),
      move |path| compaction_env_from(path, &timeout_env, RunKind::ManagerTurn, None),
    )
    .await
    .unwrap();
    assert!(!timed_out);
    assert_eq!(
      events.lock().unwrap()[2]["type"],
      charliebot_core::event_types::CONTEXT_COMPACT_FAILED
    );
  }

  #[ignore = "integration"]
  #[tokio::test]
  async fn generic_runner_judges_the_last_stream_json_result_and_returns_post_readings() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let cfg = config(&home);
    let account = root.path().join("account");
    let bin = root.path().join("bin");
    let cwd = root.path().join("work");
    let transcript = account.join("projects/work/session-id.jsonl");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    fs::create_dir_all(&cwd).unwrap();
    fs::write(
      &transcript,
      "{\"type\":\"cost-state\",\"modelUsage\":{\"claude-fable-5-1\":{\"inputTokens\":50,\"cacheReadInputTokens\":10}}}\n",
    )
    .unwrap();
    symlink(fake_program_bin(), bin.join("claude")).unwrap();
    let (emit, events) = emit_sink();
    let env = Env::from([
      ("HOME".to_string(), home.to_string_lossy().into_owned()),
      ("PATH".to_string(), format!("{}:/usr/bin:/bin", bin.display())),
    ]);
    stage_claude(
      &bin,
      root.path(),
      vec![
        json!({
          "append": {
            "path": transcript,
            "text": "{\"type\":\"system\",\"subtype\":\"compact_boundary\",\"compactMetadata\":{\"postTokens\":9111}}\n"
          }
        }),
        json!({
          "stdout": "{\"type\":\"assistant\",\"message\":{}}\n{\"type\":\"result\",\"is_error\":false,\"modelUsage\":{\"claude-fable-5-1\":{\"inputTokens\":51,\"cacheReadInputTokens\":128}}}\n"
        }),
        json!({"exit": 0}),
      ],
    );

    let outcome = run_compaction(CompactionRun {
      argv: vec![
        "claude".to_string(),
        "-p".to_string(),
        "--output-format".to_string(),
        "stream-json".to_string(),
      ],
      env,
      cwd: &cwd,
      config_dir: &account,
      session_id: "session-id",
      family: "fable",
      model: "claude-fable-5-1",
      trigger: "idle",
      failure_trigger: Some("idle"),
      pre_tokens: Some(120_000),
      emit: &emit,
      cfg: &cfg,
      session_cgroup_id: Some("synthetic-session"),
      account_label: "acct-a",
      timeout_duration: StdDuration::from_secs(30),
    })
    .await
    .unwrap();

    assert!(outcome.ok);
    assert_eq!(outcome.post_tokens, Some(9_111));
    assert_eq!(outcome.cache_read_tokens, Some(118));
    assert_eq!(events.lock().unwrap()[0]["trigger"], "idle");
    assert_eq!(events.lock().unwrap()[0]["compact_metadata"]["pre_tokens"], 120_000);
  }

  #[test]
  fn a_failed_run_whose_result_is_blank_reports_the_fallback_text() {
    let outcome = judge(1, br#"{"is_error":true,"result":"   "}"#, &Map::new(), 0, 0, "fable");

    assert_eq!(outcome.error.as_deref(), Some("exit 1: run reported an error"));
  }
}

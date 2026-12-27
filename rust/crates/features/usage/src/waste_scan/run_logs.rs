use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::hash::{DefaultHasher, Hasher};
use std::io::{BufRead, BufReader, ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, anyhow};
use charliebot_agents::foreground::{call_line_hex, decode_hex};
use charliebot_core::event_types::{
  EDIT_TOOL, IS_ERROR, NOTEBOOK_EDIT_TOOL, PARENT_TOOL_USE_ID, READ_TOOL, SHELL_TOOL,
  TOOL_INPUT_FILE_PATH, TOOL_USE_ID, USAGE_CACHE_CREATION, USAGE_CACHE_CREATION_INPUT_TOKENS,
  USAGE_CACHE_READ_INPUT_TOKENS, USAGE_EPHEMERAL_1H_INPUT_TOKENS, USAGE_INPUT_TOKENS,
  USAGE_OUTPUT_TOKENS, WRITE_TOOL,
};
use charliebot_core::list_price::TokenCounts;
use charliebot_core::model_id::SYNTHETIC_MODEL;
use charliebot_core::web_search;
use charliebot_services::usage::{
  CODEX_AGGREGATED_OUTPUT, CODEX_COMMAND_EXECUTION, CODEX_FILE_CHANGE, CODEX_ITEM_COMPLETED,
  CODEX_MCP_TOOL_CALL,
};
use charliebot_store::run_logs::{self, COMPRESSED_SUFFIX, RAW_LOG_NAME};
use charliebot_store::run_records::{CHAR_COUNT_FIELD, LAUNCH_TEXT_FILENAME, SNAPSHOT_FILENAME};
use jiff::Timestamp;
use regex::Regex;
use serde_json::Value;
use zstd::stream::read::Decoder;

use super::scheduled::Kind;
use super::shell_code::executed_code;
use super::types::{CostParts, RunMeta, price_parts};

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub(crate) enum ToolClass {
  Sleep,
  CiPolling,
  QueuePolling,
  StatusSet,
  ReplySet,
  MemoRead,
  Read,
}

#[derive(Clone)]
pub(crate) struct ToolResult {
  pub chars: usize,
  pub hash: u64,
  pub is_error: bool,
  pub held: bool,
  pub done: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
  None,
  Trigger,
  Outward,
}

impl Action {
  pub fn is_outward(self, trigger_wake: bool) -> bool {
    match self {
      Self::None => false,
      Self::Trigger => !trigger_wake,
      Self::Outward => true,
    }
  }
}

#[derive(Clone)]
pub(crate) struct ToolUse {
  pub classes: Vec<ToolClass>,
  pub action: Action,
  pub result: Option<ToolResult>,
}

#[derive(Clone)]
pub(crate) struct LoggedCall {
  pub id: String,
  pub model: String,
  pub timestamp: Option<Timestamp>,
  pub counts: TokenCounts,
  pub parts: CostParts,
  pub subagent: bool,
  pub tools: Vec<ToolUse>,
}

pub(crate) struct RunLogSummary {
  pub run_id: String,
  pub calls: Vec<LoggedCall>,
  pub compactions: Vec<Option<Timestamp>>,
  pub result_error: bool,
  pub launch_prompt_chars: Option<usize>,
  pub prompt_snapshot_chars: Option<f64>,
  pub user_wake: bool,
  pub schedule: Option<Kind>,
}

pub(crate) fn scan_runs(runs: &[&RunMeta]) -> anyhow::Result<Vec<RunLogSummary>> {
  if runs.is_empty() {
    return Ok(Vec::new());
  }
  let parallelism =
    std::thread::available_parallelism().context("reading available CPU parallelism")?.get();
  let worker_count = parallelism.min(4).min(runs.len());
  let next_job = AtomicUsize::new(0);
  let mut summaries = std::thread::scope(|scope| {
    let mut handles = Vec::with_capacity(worker_count);
    for _ in 0..worker_count {
      handles.push(scope.spawn(|| -> anyhow::Result<Vec<RunLogSummary>> {
        let mut summaries = Vec::new();
        loop {
          let index = next_job.fetch_add(1, Ordering::Relaxed);
          let Some(run) = runs.get(index) else { break };
          summaries.push(scan_run(run)?);
        }
        Ok(summaries)
      }));
    }
    handles
      .into_iter()
      .map(|handle| handle.join().map_err(|_| anyhow!("a run-log scanner thread panicked"))?)
      .collect::<anyhow::Result<Vec<_>>>()
  })?
  .into_iter()
  .flatten()
  .collect::<Vec<_>>();
  summaries.sort_by(|left, right| left.run_id.cmp(&right.run_id));
  Ok(summaries)
}

fn scan_run(run: &RunMeta) -> anyhow::Result<RunLogSummary> {
  let parts = raw_parts(&run.directory)?;
  let mut calls = Vec::<LoggedCall>::new();
  let mut call_indices = HashMap::<String, usize>::new();
  let mut tool_indices = HashMap::<String, (usize, usize)>::new();
  let mut compactions = Vec::new();
  let mut result_error = false;
  for path in parts {
    let reader = open_log(&path)?;
    let mut reader = BufReader::with_capacity(64 * 1024, reader);
    let mut line = Vec::new();
    loop {
      line.clear();
      if reader
        .read_until(b'\n', &mut line)
        .with_context(|| format!("reading {}", path.display()))?
        == 0
      {
        break;
      }
      if line.last() != Some(&b'\n') || !is_relevant_event(&line) {
        continue;
      }
      // A writer killed mid-line leaves a torn record that the next append completes with its newline.
      let event: Value = match serde_json::from_slice(&line) {
        Ok(event) => event,
        Err(error) => {
          eprintln!("usage scan: skipped a malformed line in {}: {error}", path.display());
          continue;
        }
      };
      match event.get("type").and_then(Value::as_str) {
        Some("assistant") => {
          assistant_event(&event, &mut calls, &mut call_indices, &mut tool_indices)?
        }
        Some("user") => user_event(&event, &mut calls, &tool_indices)?,
        Some("system")
          if event.get("subtype").and_then(Value::as_str) == Some("compact_boundary") =>
        {
          compactions.push(event_timestamp(&event)?);
        }
        Some("result") => {
          result_error |= event.get(IS_ERROR).and_then(Value::as_bool).unwrap_or(false)
        }
        Some(CODEX_ITEM_COMPLETED) => codex_item_event(&event, &run.id, &mut calls),
        _ => {}
      }
    }
  }
  let launch_prompt = optional_read(&run.directory.join(LAUNCH_TEXT_FILENAME))?;
  let prompt_snapshot = optional_read(&run.directory.join(SNAPSHOT_FILENAME))?;
  let prompt_snapshot_chars = prompt_snapshot
    .as_deref()
    .map(|bytes| serde_json::from_slice::<Value>(bytes).context("parsing prompt_snapshot.json"))
    .transpose()?
    .and_then(|value| value.get(CHAR_COUNT_FIELD).and_then(Value::as_f64));
  let launch =
    launch_prompt.as_deref().and_then(|bytes| std::str::from_utf8(bytes).ok()).unwrap_or_default();
  let user_wake = user_wake_regex().is_match(launch);
  let schedule = only_triggers(launch, run.input_count).then(|| Kind::from_launch(launch));
  Ok(RunLogSummary {
    run_id: run.id.clone(),
    calls,
    compactions,
    result_error,
    launch_prompt_chars: launch_prompt.map(|bytes| String::from_utf8_lossy(&bytes).chars().count()),
    prompt_snapshot_chars,
    user_wake,
    schedule,
  })
}

fn raw_parts(directory: &Path) -> anyhow::Result<Vec<PathBuf>> {
  let mut parts = BTreeMap::<u64, PathBuf>::new();
  for entry in fs::read_dir(directory)
    .with_context(|| format!("listing run directory {}", directory.display()))?
  {
    let entry = entry.with_context(|| format!("reading an entry in {}", directory.display()))?;
    if !entry.file_type()?.is_file() {
      continue;
    }
    let stored = entry.path();
    let stored_name = entry.file_name();
    let Some(name) = stored_name.to_str() else { continue };
    let plain_name = name.strip_suffix(COMPRESSED_SUFFIX).unwrap_or(name);
    if !plain_name.starts_with(RAW_LOG_NAME) {
      continue;
    }
    let sequence = if plain_name == RAW_LOG_NAME {
      u64::MAX
    } else {
      run_logs::rotated_raw_index(plain_name)
        .ok_or_else(|| anyhow!("unexpected raw log file name {name:?}"))?
    };
    let plain_path = directory.join(plain_name);
    let resolved = run_logs::resolve(&plain_path)
      .ok_or_else(|| anyhow!("raw log {} disappeared", stored.display()))?;
    parts.insert(sequence, resolved.stored_path().to_path_buf());
  }
  Ok(parts.into_values().collect())
}

fn open_log(path: &Path) -> anyhow::Result<Box<dyn Read + Send>> {
  let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
  if path.extension().and_then(|extension| extension.to_str()) == Some("zst") {
    let decoder = Decoder::new(BufReader::new(file))
      .with_context(|| format!("decompressing {}", path.display()))?;
    Ok(Box::new(decoder))
  } else {
    Ok(Box::new(BufReader::new(file)))
  }
}

fn is_relevant_event(line: &[u8]) -> bool {
  let Some(rest) = line.strip_prefix(b"{\"type\":\"") else { return false };
  ["assistant", "user", "system", "result", CODEX_ITEM_COMPLETED]
    .iter()
    .any(|kind| rest.strip_prefix(kind.as_bytes()).is_some_and(|tail| tail.starts_with(b"\"")))
}

fn assistant_event(
  event: &Value,
  calls: &mut Vec<LoggedCall>,
  call_indices: &mut HashMap<String, usize>,
  tool_indices: &mut HashMap<String, (usize, usize)>,
) -> anyhow::Result<()> {
  let Some(message) = event.get("message") else { return Ok(()) };
  let Some(id) = message.get("id").and_then(Value::as_str) else { return Ok(()) };
  let model = message.get("model").and_then(Value::as_str).unwrap_or("");
  if model == SYNTHETIC_MODEL {
    return Ok(());
  }
  let null = Value::Null;
  let usage = message.get("usage").unwrap_or(&null);
  let cache_creation = usage.get(USAGE_CACHE_CREATION).unwrap_or(&null);
  let counts = TokenCounts {
    input: number(usage.get(USAGE_INPUT_TOKENS)),
    cache_read: number(usage.get(USAGE_CACHE_READ_INPUT_TOKENS)),
    cache_write: number(usage.get(USAGE_CACHE_CREATION_INPUT_TOKENS)),
    cache_write_1h: number(cache_creation.get(USAGE_EPHEMERAL_1H_INPUT_TOKENS)),
    output: number(usage.get(USAGE_OUTPUT_TOKENS)),
  };
  let (parts, _) = price_parts(model, counts, 0.0, false)?;
  let call_index = match call_indices.get(id) {
    Some(index) => {
      calls[*index].model = model.to_string();
      calls[*index].timestamp = event_timestamp(event)?;
      calls[*index].counts = counts;
      calls[*index].parts = parts;
      *index
    }
    None => {
      let index = calls.len();
      calls.push(LoggedCall {
        id: id.to_string(),
        model: model.to_string(),
        timestamp: event_timestamp(event)?,
        counts,
        parts,
        subagent: event.get(PARENT_TOOL_USE_ID).and_then(Value::as_str).is_some(),
        tools: Vec::new(),
      });
      call_indices.insert(id.to_string(), index);
      index
    }
  };
  if let Some(content) = message.get("content").and_then(Value::as_array) {
    for block in content {
      if block.get("type").and_then(Value::as_str) != Some("tool_use") {
        continue;
      }
      let Some(tool_id) = block.get("id").and_then(Value::as_str) else { continue };
      if tool_indices.contains_key(tool_id) {
        continue;
      }
      let name = block.get("name").and_then(Value::as_str).unwrap_or("");
      let raw_input = selected_input(block.get("input").unwrap_or(&Value::Null));
      let tool_index = calls[call_index].tools.len();
      calls[call_index].tools.push(tool_use(name, &raw_input, None));
      tool_indices.insert(tool_id.to_string(), (call_index, tool_index));
    }
  }
  Ok(())
}

fn user_event(
  event: &Value,
  calls: &mut [LoggedCall],
  tool_indices: &HashMap<String, (usize, usize)>,
) -> anyhow::Result<()> {
  let Some(content) =
    event.get("message").and_then(|message| message.get("content")).and_then(Value::as_array)
  else {
    return Ok(());
  };
  for block in content {
    if block.get("type").and_then(Value::as_str) != Some("tool_result") {
      continue;
    }
    let Some(tool_id) = block.get(TOOL_USE_ID).and_then(Value::as_str) else { continue };
    let Some((call_index, tool_index)) = tool_indices.get(tool_id).copied() else { continue };
    let result = result_summary(
      block.get("content").unwrap_or(&Value::Null),
      block.get(IS_ERROR).and_then(Value::as_bool).unwrap_or(false),
    );
    calls[call_index].tools[tool_index].result = Some(result);
  }
  Ok(())
}

/// Records each tool item of a `codex exec --json` log as one call. The log carries no model-call boundary, message
/// id, timestamp or per-call usage, so the call has zero tokens and takes its run's start time.
fn codex_item_event(event: &Value, run_id: &str, calls: &mut Vec<LoggedCall>) {
  let Some(item) = event.get("item") else { return };
  let text = |key: &str| item.get(key).and_then(Value::as_str).unwrap_or("");
  let tools = match text("type") {
    CODEX_COMMAND_EXECUTION => {
      let failed = item.get("exit_code").and_then(Value::as_i64).is_some_and(|code| code != 0);
      let output = item.get(CODEX_AGGREGATED_OUTPUT).unwrap_or(&Value::Null);
      let result = result_summary(output, failed || text("status") == "failed");
      vec![tool_use(SHELL_TOOL, &codex_command(text("command")), Some(result))]
    }
    CODEX_FILE_CHANGE => item
      .get("changes")
      .and_then(Value::as_array)
      .into_iter()
      .flatten()
      .filter_map(|change| change.get("path").and_then(Value::as_str))
      .map(|path| tool_use(EDIT_TOOL, path, None))
      .collect(),
    "web_search" => vec![tool_use(web_search::TOOL_NAME, text("query"), None)],
    CODEX_MCP_TOOL_CALL => vec![tool_use("mcp", "", None)],
    _ => return,
  };
  calls.push(LoggedCall {
    id: format!("codex:{run_id}:{:06}", calls.len()),
    model: String::new(),
    timestamp: None,
    counts: TokenCounts::default(),
    parts: CostParts::default(),
    subagent: false,
    tools,
  });
}

/// The command the model wrote. Codex logs the shell line that ran, which the foreground hook had rewritten to a
/// hex-encoded call line.
fn codex_command(logged: &str) -> String {
  logged
    .strip_prefix("/bin/bash -lc '")
    .and_then(|rest| rest.strip_suffix('\''))
    .and_then(call_line_hex)
    .and_then(|hex| decode_hex(hex).ok())
    .unwrap_or_else(|| logged.to_string())
}

fn tool_use(name: &str, input: &str, result: Option<ToolResult>) -> ToolUse {
  let classes = classify_tool(name, input);
  let action = if name == SHELL_TOOL {
    shell_action(input, &classes)
  } else if is_outward_action(name, input, &classes) {
    Action::Outward
  } else {
    Action::None
  };
  ToolUse { classes, action, result }
}

fn result_summary(content: &Value, is_error: bool) -> ToolResult {
  let mut hasher = DefaultHasher::new();
  let mut chars = 0;
  let mut sample = String::new();
  hash_text(content, &mut hasher, &mut chars, &mut sample);
  ToolResult {
    chars,
    hash: hasher.finish(),
    is_error,
    held: held_regex().is_match(&sample),
    done: !held_regex().is_match(&sample) && done_regex().is_match(&sample),
  }
}

fn hash_text(value: &Value, hasher: &mut DefaultHasher, chars: &mut usize, sample: &mut String) {
  match value {
    Value::String(text) => {
      hasher.write(text.as_bytes());
      let count = text.chars().count();
      let remaining = 20_000usize.saturating_sub(sample.chars().count());
      sample.extend(text.chars().take(remaining));
      *chars += count;
    }
    Value::Array(blocks) => {
      for block in blocks {
        if block.get("type").and_then(Value::as_str) == Some("text") {
          hash_text(block.get("text").unwrap_or(&Value::Null), hasher, chars, sample);
        }
      }
    }
    _ => {}
  }
}

fn classify_tool(name: &str, input: &str) -> Vec<ToolClass> {
  let mut classes = Vec::new();
  if name == READ_TOOL {
    classes.push(ToolClass::Read);
  }
  if (name == READ_TOOL || name == SHELL_TOOL) && memo_regex().is_match(input) {
    classes.push(ToolClass::MemoRead);
  }
  if name == SHELL_TOOL {
    if sleep_regex().is_match(input) {
      classes.push(ToolClass::Sleep);
    }
    if ci_regex().is_match(input) {
      classes.push(ToolClass::CiPolling);
    }
    if queue_regex().is_match(input) {
      classes.push(ToolClass::QueuePolling);
    }
    if status_regex().is_match(input) {
      classes.push(ToolClass::StatusSet);
    }
    if reply_regex().is_match(input) {
      classes.push(ToolClass::ReplySet);
    }
  }
  classes
}

fn is_outward_action(name: &str, input: &str, classes: &[ToolClass]) -> bool {
  if name == READ_TOOL || classes.iter().any(|class| matches!(class, ToolClass::MemoRead)) {
    return false;
  }
  if [EDIT_TOOL, WRITE_TOOL, NOTEBOOK_EDIT_TOOL].contains(&name) {
    return !input.contains("/tmp/") && !input.contains("/sessions/") && !input.contains("memo");
  }
  true
}

/// A shell line is an outward action when any of its segments acts: an acting command counts
/// whatever read commands surround it. A line made only of help invocations did nothing.
fn shell_action(input: &str, classes: &[ToolClass]) -> Action {
  let code = executed_code(input);
  if shell_only_help(&code) {
    return Action::None;
  }
  let mut trigger = false;
  for segment in shell_segments(&code).map(str::trim) {
    if segment.is_empty() || help_regex().is_match(segment) {
      continue;
    }
    if acting_command_regex().is_match(segment) || reply_regex().is_match(segment) {
      return Action::Outward;
    }
    trigger |= session_trigger_regex().is_match(segment) && trigger_write_regex().is_match(segment);
  }
  if trigger {
    return Action::Trigger;
  }
  if classes.iter().any(|class| matches!(class, ToolClass::MemoRead)) {
    return Action::None;
  }
  if read_only_command_regex().is_match(input) || read_command_regex().is_match(input) {
    return Action::None;
  }
  if classes.iter().any(|class| {
    matches!(
      class,
      ToolClass::Sleep | ToolClass::CiPolling | ToolClass::QueuePolling | ToolClass::StatusSet
    )
  }) {
    return Action::None;
  }
  Action::Outward
}

/// The segments of a shell line: what stands between `|`, `&`, `;` and newlines.
fn shell_segments(input: &str) -> impl Iterator<Item = &str> {
  input.split(['|', '&', ';', '\n'])
}

/// Whether every command segment of the line is a help invocation.
fn shell_only_help(input: &str) -> bool {
  let mut saw_segment = false;
  for segment in shell_segments(input) {
    if segment.trim().is_empty() {
      continue;
    }
    saw_segment = true;
    if !help_regex().is_match(segment) {
      return false;
    }
  }
  saw_segment
}

fn selected_input(value: &Value) -> String {
  ["command", TOOL_INPUT_FILE_PATH, "skill", "query", "url"]
    .iter()
    .find_map(|key| value.get(*key).and_then(Value::as_str))
    .map(str::to_string)
    .unwrap_or_default()
}

fn number(value: Option<&Value>) -> f64 {
  value.and_then(Value::as_f64).unwrap_or(0.0)
}

fn event_timestamp(event: &Value) -> anyhow::Result<Option<Timestamp>> {
  event
    .get("written_at")
    .or_else(|| event.get("timestamp"))
    .and_then(Value::as_str)
    .map(|stamp| stamp.parse().with_context(|| format!("parsing run-log timestamp {stamp:?}")))
    .transpose()
}

fn optional_read(path: &Path) -> anyhow::Result<Option<Vec<u8>>> {
  match fs::read(path) {
    Ok(bytes) => Ok(Some(bytes)),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
    Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
  }
}

// User input can be unlabelled, and a context reset can precede the first event.
fn only_triggers(launch: &str, input_count: usize) -> bool {
  input_count > 0
    && launch.lines().filter(|line| line.starts_with("[Scheduled trigger] ")).count() == input_count
}

fn user_wake_regex() -> &'static Regex {
  static REGEX: OnceLock<Regex> = OnceLock::new();
  REGEX.get_or_init(|| {
    Regex::new(r"(?m)^\[User message\]").expect("the user-wake expression is valid")
  })
}

fn memo_regex() -> &'static Regex {
  static REGEX: OnceLock<Regex> = OnceLock::new();
  REGEX.get_or_init(|| Regex::new(r"memo[\w.-]*\.md").expect("the memo path expression is valid"))
}

fn sleep_regex() -> &'static Regex {
  static REGEX: OnceLock<Regex> = OnceLock::new();
  REGEX.get_or_init(|| Regex::new(r"\bsleep\s+\d").expect("the sleep expression is valid"))
}

fn ci_regex() -> &'static Regex {
  static REGEX: OnceLock<Regex> = OnceLock::new();
  REGEX.get_or_init(|| {
    Regex::new(r"gh (?:pr checks|run (?:watch|view|list))|gh api [^|]*(?:runs|check)")
      .expect("the CI polling expression is valid")
  })
}

fn queue_regex() -> &'static Regex {
  static REGEX: OnceLock<Regex> = OnceLock::new();
  REGEX.get_or_init(|| {
    Regex::new(r"\b(?:squeue|sacct)\b").expect("the queue polling expression is valid")
  })
}

fn status_regex() -> &'static Regex {
  static REGEX: OnceLock<Regex> = OnceLock::new();
  REGEX.get_or_init(|| {
    Regex::new(r"charliebot web status set\b").expect("the status expression is valid")
  })
}

fn reply_regex() -> &'static Regex {
  static REGEX: OnceLock<Regex> = OnceLock::new();
  REGEX
    .get_or_init(|| Regex::new(r"charliebot web reply\b").expect("the reply expression is valid"))
}

fn help_regex() -> &'static Regex {
  static REGEX: OnceLock<Regex> = OnceLock::new();
  REGEX
    .get_or_init(|| Regex::new(r"(?:^|\s)(?:--help|-h)\b").expect("the help expression is valid"))
}

/// The commands whose run acts outside the session: charliebot writes, Git commits and pushes, `gh` and
/// `kubectl` writes, and job submission or cancellation. Reads of the same tools stay out.
fn acting_command_regex() -> &'static Regex {
  static REGEX: OnceLock<Regex> = OnceLock::new();
  REGEX.get_or_init(|| {
    Regex::new(concat!(
      r"\bcharliebot\s+delegate\b",
      r"|\bcharliebot\s+session\s+(?:send|create|cancel|archive|set-approver|set-brief|retry|reparent|acknowledge|conclusion-backfill)\b",
      r"|\bcharliebot\s+slack\s+(?:reply|auto-?reply|ack|listen|request|draft)\b",
      r"|\bcharliebot\s+github\s+draft\b",
      r"|\bcharliebot\s+discord\s+(?:reply|listen)\b",
      r"|\bcharliebot\s+feishu\s+(?:reply|listen|request|exchange-code)\b",
      r"|\bcharliebot\s+plan\s+(?:present|amend|approve|close)\b",
      r"|\bcharliebot\s+memory\s+(?:add|proposal\s+(?:commit|land))\b",
      r"|\bcharliebot\s+(?:publish|land)\b",
      r"|\bgit\s+(?:-{1,2}[\w-]+(?:=\S+|\s+\S+)?\s+)*(?:push|commit)\b",
      r"|\bgh\s+pr\s+(?:create|merge|comment|close|edit|review|ready|lock|reopen)\b",
      r"|\bgh\s+issue\s+(?:create|edit|close|comment|delete|lock|pin|transfer|reopen|develop)\b",
      r"|\bgh\s+(?:run\s+(?:rerun|cancel|delete)|workflow\s+(?:run|enable|disable))\b",
      r"|(?:^|[\s(`{])(?:sbatch|scancel|srun|salloc)(?:$|[\s)<>])",
      r"|\bscontrol\s+(?:update|create|delete|requeue|suspend|resume|reboot)\b",
      r"|\bkubectl\s+(?:-{1,2}[\w-]+(?:=\S+|\s+[^-\s]\S*)?\s+)*(?:apply|create|delete|edit|patch|replace|scale|label|annotate|drain|cordon|uncordon|exec|cp|run|expose|set|taint|autoscale|attach|port-forward|proxy|rollout\s+(?:restart|pause|resume|undo))\b",
    ))
    .expect("the acting command expression is valid")
  })
}

fn session_trigger_regex() -> &'static Regex {
  static REGEX: OnceLock<Regex> = OnceLock::new();
  REGEX.get_or_init(|| {
    Regex::new(r"\bcharliebot\s+session\s+trigger\b")
      .expect("the session trigger expression is valid")
  })
}

/// The `session trigger` flags and subcommand that register or cancel a trigger; a bare
/// `session trigger` only prints its usage.
fn trigger_write_regex() -> &'static Regex {
  static REGEX: OnceLock<Regex> = OnceLock::new();
  REGEX.get_or_init(|| {
    Regex::new(r"\bcancel\b|--max-wait\b|--message\b|--watch\b|--cmd\b")
      .expect("the trigger write expression is valid")
  })
}

fn read_only_command_regex() -> &'static Regex {
  static REGEX: OnceLock<Regex> = OnceLock::new();
  REGEX.get_or_init(|| {
    Regex::new(
      r"charliebot (?:memory query|taste query|session (?:show|tree|conclusion|dialog|pending-triggers|trigger)|web status|config get|plan list|backend check)\b",
    )
    .expect("the read-only command expression is valid")
  })
}

fn read_command_regex() -> &'static Regex {
  static REGEX: OnceLock<Regex> = OnceLock::new();
  REGEX.get_or_init(|| {
    Regex::new(
      r"\b(?:cat|sed -n|head|tail|grep|rg|ls|jq|find|awk|wc|git status|git diff|git log|gh pr view|scontrol show)\b",
    )
    .expect("the read command expression is valid")
  })
}

fn held_regex() -> &'static Regex {
  static REGEX: OnceLock<Regex> = OnceLock::new();
  REGEX.get_or_init(|| {
    Regex::new(r"Nothing was (?:stored|posted)|(?:exit|rc|EXIT|RC)[ =:]*[34]\b")
      .expect("the held-result expression is valid")
  })
}

fn done_regex() -> &'static Regex {
  static REGEX: OnceLock<Regex> = OnceLock::new();
  REGEX.get_or_init(|| {
    Regex::new(r#""posted": ?true|"updated_at"|\bstored\b|\bposted\b|(?:exit|rc)[ =:]*0\b"#)
      .expect("the completed-result expression is valid")
  })
}

#[cfg(test)]
mod tests {
  use charliebot_agents::foreground::call_command;

  use super::*;

  fn run_in(directory: &Path) -> RunMeta {
    RunMeta {
      id: "run".to_string(),
      session_id: "session".to_string(),
      kind: Default::default(),
      input_count: 1,
      started_at: None,
      ended_at: None,
      exit_code: None,
      retry_of: None,
      review_of: None,
      native_session_id: None,
      directory: directory.to_path_buf(),
    }
  }

  #[test]
  fn raw_logs_are_sorted_oldest_to_newest_with_compressed_parts() {
    let dir = tempfile::tempdir().expect("temporary directory created");
    fs::write(dir.path().join("agent.raw.ndjson"), b"live").expect("live log written");
    fs::write(dir.path().join("agent.raw.ndjson.1.zst"), b"rotated").expect("rotated log written");
    assert_eq!(raw_parts(dir.path()).expect("log parts listed").len(), 2);
  }

  #[test]
  fn a_malformed_line_is_skipped_and_the_lines_around_it_are_read() {
    let dir = tempfile::tempdir().expect("temporary directory created");
    let log = concat!(
      r#"{"type":"assistant","message":{"id":"before","model":"claude-sonnet-4-5"}}"#,
      "\n",
      r#"{"type":"assistant","message":{"id":"torn"{"type":"user"}"#,
      "\n",
      r#"{"type":"assistant","message":{"id":"after","model":"claude-sonnet-4-5"}}"#,
      "\n",
      r#"{"type":"result","is_error":true}"#,
      "\n",
    );
    fs::write(dir.path().join(RAW_LOG_NAME), log).expect("log written");
    let summary = scan_run(&run_in(dir.path())).expect("the run is scanned");
    let ids = summary.calls.iter().map(|call| call.id.as_str()).collect::<Vec<_>>();
    assert_eq!(ids, ["before", "after"]);
    assert!(summary.result_error);
  }

  #[test]
  fn command_classes_detect_sleep_ci_queue_status_reply_and_memo_reads() {
    let cases = [
      ("Bash", "sleep 30", ToolClass::Sleep),
      ("Bash", "gh pr checks 42", ToolClass::CiPolling),
      ("Bash", "squeue --me", ToolClass::QueuePolling),
      ("Bash", "charliebot web status set --text ready", ToolClass::StatusSet),
      ("Bash", "charliebot web reply --text ready", ToolClass::ReplySet),
      ("Read", "/sessions/example/memo.md", ToolClass::MemoRead),
    ];
    for (name, input, expected) in cases {
      assert!(classify_tool(name, input).contains(&expected), "{input}");
    }
  }

  #[test]
  fn single_operational_commands_are_not_polling() {
    for input in ["sbatch job.sh", "scancel 42", "scontrol show job 42", "gh pr view 42"] {
      assert!(classify_tool(SHELL_TOOL, input).is_empty(), "{input}");
    }
    let polls = [
      "while squeue -j 42 | grep -q R; do sleep 60; done",
      "gh run watch 7",
      "gh pr checks 42 --watch",
    ];
    for input in polls {
      assert!(!classify_tool(SHELL_TOOL, input).is_empty(), "{input}");
    }
  }

  #[test]
  fn an_acting_command_counts_despite_the_reads_around_it() {
    let outward = |input: &str| tool_use(SHELL_TOOL, input, None).action != Action::None;
    for input in [
      "charliebot delegate --task-spec-file x.md 2>&1 | tail -c 300",
      "git push origin b && git log -1",
      "git push origin HEAD\nmake test",
      "sbatch job.sh && squeue --me",
      "charliebot session send target --file msg.txt | tail -5",
      "charliebot session trigger --max-wait 60 --message wake | tail -5",
      "charliebot session trigger cancel trig-1",
      "charliebot web reply --file reply.md 2>&1 | tail -5",
      "gh pr create --title x --body-file b.md | tail -5",
      "kubectl apply -f deploy.yaml | tail -20",
      "kubectl -n ns delete pod p | tail -5",
      "kubectl --context=c -n ns rollout restart deploy/d && kubectl get pods | grep d",
      "charliebot plan present --file plan.md | tail -5",
      "charliebot memory add --file capture.md | tail -5",
      "charliebot slack reply --text hi | tail -3",
      "ssh host 'cd run && sbatch job.sh' | tail -3",
      "bash <<'EOF'\ngit push origin b | tail -1\nEOF",
      "out=\"$(charliebot session create --name x)\"; echo \"$out\" | head",
    ] {
      assert!(outward(input), "{input}");
    }
    for input in [
      "grep -rn pattern src/ | head -20",
      "cat memo.md && sed -n '1,40p' memo.md",
      "printf '%s\\n' note >> memo.md",
      "git status && git diff | head",
      "squeue --me",
      "kubectl -n ns get pods | grep run",
      "charliebot web status set --text waiting && git status",
      "charliebot delegate --help",
      "charliebot delegate --help | tail -5",
      "charliebot session trigger",
      "charliebot session pending-triggers | jq .",
      "charliebot plan list | grep plan",
      "charliebot delegate --help 2>&1",
      "cat >> memo.md <<'EOF'\n- then `charliebot delegate` and git push\nEOF",
      "python3 - <<'E'\nopen('memo.md','a').write('charliebot session send')\nE",
      "grep -E 'charliebot land|git push' notes.txt",
      "cat train.sbatch  # git push later",
    ] {
      assert!(!outward(input), "{input}");
    }
  }

  #[test]
  fn trigger_writes_only_stay_internal_on_scheduled_wakes() {
    let alarm = "[Scheduled trigger] fired";
    assert!(only_triggers(&format!("[Context reset]\n\n{alarm}\n\n{alarm}"), 2));
    assert!(!only_triggers("", 0));
    for command in
      ["charliebot session trigger --max-wait 60", "charliebot session trigger cancel t"]
    {
      let action = tool_use(SHELL_TOOL, command, None).action;
      assert!(!action.is_outward(only_triggers(alarm, 1)));
      for other in [
        "user text",
        "[User message] hi",
        "[Message from session a] hi",
        "[Report from task b] done",
      ] {
        assert!(action.is_outward(only_triggers(other, 1)));
        assert!(action.is_outward(only_triggers(&format!("{alarm}\n\n{other}"), 2)));
        assert!(action.is_outward(only_triggers(&format!("{other}\n\n{alarm}"), 2)));
      }
      for act in [
        "charliebot delegate",
        "charliebot session send",
        "charliebot web reply",
        "git -C repo commit",
        "sbatch job.sh",
        "git push",
        "gh run rerun --job 1",
        "gh workflow run ci.yml",
      ] {
        for line in [format!("{command} && {act}"), format!("{act}; {command}")] {
          assert!(tool_use(SHELL_TOOL, &line, None).action.is_outward(true), "{line}");
        }
      }
    }
  }

  #[test]
  fn a_memo_edit_is_not_an_outward_action() {
    assert_eq!(tool_use(EDIT_TOOL, "/sessions/s/memo.md", None).action, Action::None);
    assert_eq!(tool_use(EDIT_TOOL, "/repo/src/main.rs", None).action, Action::Outward);
  }

  #[test]
  fn codex_items_record_tools_actions_and_output_sizes() {
    let command = |line: &str| {
      let logged = format!("/bin/bash -lc '{}'", call_command(line));
      serde_json::json!({"type": "item.completed", "item": {
        "type": "command_execution", "command": logged, "aggregated_output": "abcd", "exit_code": 1}})
    };
    let dir = tempfile::tempdir().expect("temporary directory created");
    // The literal line keeps `type` first, as codex writes it; the line filter reads that prefix.
    let log = format!(
      "{{\"type\":\"item.completed\",\"item\":{}}}\n{{\"type\":\"item.completed\",\"item\":{}}}\n",
      command("git push origin HEAD")["item"],
      command("sleep 60")["item"]
    );
    fs::write(dir.path().join(RAW_LOG_NAME), log).expect("log written");
    let calls = scan_run(&run_in(dir.path())).expect("the run is scanned").calls;
    assert_eq!(calls[0].tools[0].action, Action::Outward);
    assert_eq!(calls[1].tools[0].classes, [ToolClass::Sleep]);
    let result = calls[0].tools[0].result.as_ref().expect("the command has a result");
    assert_eq!((result.chars, result.is_error), (4, true));
  }

  #[test]
  fn held_and_completed_tool_result_patterns_are_distinguished() {
    assert!(held_regex().is_match("Nothing was posted"));
    assert!(held_regex().is_match("exit=3"));
    assert!(done_regex().is_match("{\"posted\": true}"));
    assert!(!held_regex().is_match("posted successfully"));
  }
}

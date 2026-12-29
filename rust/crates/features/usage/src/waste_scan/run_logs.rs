use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::hash::{DefaultHasher, Hasher};
use std::io::{BufRead, BufReader, ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, anyhow};
use charliebot_agents::foreground::{call_line_hex, decode_hex};
use charliebot_core::event_types::{
  CODEX_AGGREGATED_OUTPUT, CODEX_COMMAND_EXECUTION, CODEX_FILE_CHANGE, CODEX_ITEM_COMPLETED,
  CODEX_MCP_TOOL_CALL, EDIT_TOOL, IS_ERROR, NOTEBOOK_EDIT_TOOL, PARENT_TOOL_USE_ID, READ_TOOL,
  SHELL_TOOL, TOOL_INPUT_FILE_PATH, TOOL_USE_ID, USAGE_CACHE_CREATION,
  USAGE_CACHE_CREATION_INPUT_TOKENS, USAGE_CACHE_READ_INPUT_TOKENS,
  USAGE_EPHEMERAL_1H_INPUT_TOKENS, USAGE_INPUT_TOKENS, USAGE_OUTPUT_TOKENS, WRITE_TOOL,
};
use charliebot_core::list_price::TokenCounts;
use charliebot_core::model_id::SYNTHETIC_MODEL;
use charliebot_core::turn_labels;
use charliebot_core::web_search;
use charliebot_store::run_logs::{self, COMPRESSED_SUFFIX, RAW_LOG_NAME};
use charliebot_store::run_records::{CHAR_COUNT_FIELD, LAUNCH_TEXT_FILENAME, SNAPSHOT_FILENAME};
use jiff::Timestamp;
use regex::Regex;
use serde_json::Value;
use zstd::stream::read::Decoder;

use super::scheduled::Kind;
use super::shell_code::executed_code;
use super::types::RunMeta;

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

pub(crate) struct ToolResult {
  pub chars: usize,
  pub hash: u64,
  pub is_error: bool,
  /// Whether the text says that a status or reply submission was refused.
  pub held: bool,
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

pub(crate) struct ToolUse {
  pub classes: Vec<ToolClass>,
  pub action: Action,
  pub result: Option<ToolResult>,
}

pub(crate) struct LoggedCall {
  pub id: String,
  pub model: String,
  pub timestamp: Option<Timestamp>,
  pub counts: TokenCounts,
  pub subagent: bool,
  pub tools: Vec<ToolUse>,
}

pub(crate) struct RunLogSummary<'a> {
  pub run: &'a RunMeta,
  pub calls: Vec<LoggedCall>,
  pub compactions: Vec<Timestamp>,
  pub result_error: bool,
  pub launch_prompt_chars: Option<usize>,
  pub prompt_snapshot_chars: Option<f64>,
  pub user_wake: bool,
  pub schedule: Option<Kind>,
}

/// The place of a tool use: its call's index and its own index in that call.
type ToolIndices = HashMap<String, (usize, usize)>;

pub(crate) fn scan_runs<'a>(runs: &[&'a RunMeta]) -> anyhow::Result<Vec<RunLogSummary<'a>>> {
  let parallelism =
    std::thread::available_parallelism().context("reading available CPU parallelism")?.get();
  let next_job = AtomicUsize::new(0);
  let scan_share = || {
    std::iter::from_fn(|| runs.get(next_job.fetch_add(1, Ordering::Relaxed)))
      .map(|run| scan_run(run))
      .collect::<anyhow::Result<Vec<_>>>()
  };
  let shares = std::thread::scope(|scope| {
    let workers = (0..parallelism.min(4)).map(|_| scope.spawn(scan_share)).collect::<Vec<_>>();
    workers
      .into_iter()
      .map(|worker| worker.join().map_err(|_| anyhow!("a run-log scanner thread panicked"))?)
      .collect::<anyhow::Result<Vec<_>>>()
  })?;
  let mut summaries = shares.into_iter().flatten().collect::<Vec<_>>();
  summaries.sort_by(|left, right| left.run.id.cmp(&right.run.id));
  Ok(summaries)
}

fn scan_run(run: &RunMeta) -> anyhow::Result<RunLogSummary<'_>> {
  let mut calls = Vec::<LoggedCall>::new();
  let mut call_indices = HashMap::<String, usize>::new();
  let mut tool_indices = ToolIndices::new();
  let mut compactions = Vec::new();
  let mut result_error = false;
  for path in raw_parts(&run.directory)? {
    let bytes = open_log(&path)?;
    let mut reader = BufReader::with_capacity(64 * 1024, bytes);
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
      match event["type"].as_str() {
        Some("assistant") => {
          assistant_event(&event, &mut calls, &mut call_indices, &mut tool_indices)?
        }
        Some("user") => user_event(&event, &mut calls, &tool_indices),
        Some("system") if event["subtype"] == "compact_boundary" => {
          compactions.extend(event_timestamp(&event)?.or(run.started_at).or(run.ended_at));
        }
        Some("result") => result_error |= event[IS_ERROR] == true,
        Some(CODEX_ITEM_COMPLETED) => codex_item_event(&event, &run.id, &mut calls),
        _ => {}
      }
    }
  }
  let launch_prompt = optional_read(&run.directory.join(LAUNCH_TEXT_FILENAME))?;
  let launch = launch_prompt.as_deref().map(String::from_utf8_lossy);
  let text = launch.as_deref().unwrap_or_default();
  let snapshot = optional_read(&run.directory.join(SNAPSHOT_FILENAME))?
    .map(|bytes| serde_json::from_slice::<Value>(&bytes).context("parsing prompt_snapshot.json"))
    .transpose()?;
  Ok(RunLogSummary {
    run,
    calls,
    compactions,
    result_error,
    launch_prompt_chars: launch.as_ref().map(|text| text.chars().count()),
    prompt_snapshot_chars: snapshot.and_then(|value| value[CHAR_COUNT_FIELD].as_f64()),
    user_wake: text.lines().any(|line| line.starts_with(turn_labels::USER_MESSAGE)),
    schedule: only_triggers(text, run.input_count).then(|| Kind::from_launch(text)),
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
  tool_indices: &mut ToolIndices,
) -> anyhow::Result<()> {
  let message = &event["message"];
  let Some(id) = message["id"].as_str() else { return Ok(()) };
  let model = message["model"].as_str().unwrap_or("");
  if model == SYNTHETIC_MODEL {
    return Ok(());
  }
  let usage = &message["usage"];
  let count = |tokens: &Value| tokens.as_f64().unwrap_or(0.0);
  let call = LoggedCall {
    id: id.to_string(),
    model: model.to_string(),
    timestamp: event_timestamp(event)?,
    counts: TokenCounts {
      input: count(&usage[USAGE_INPUT_TOKENS]),
      cache_read: count(&usage[USAGE_CACHE_READ_INPUT_TOKENS]),
      cache_write: count(&usage[USAGE_CACHE_CREATION_INPUT_TOKENS]),
      cache_write_1h: count(&usage[USAGE_CACHE_CREATION][USAGE_EPHEMERAL_1H_INPUT_TOKENS]),
      output: count(&usage[USAGE_OUTPUT_TOKENS]),
    },
    subagent: event[PARENT_TOOL_USE_ID].is_string(),
    tools: Vec::new(),
  };
  // A message is logged once for each content block, and its last line's usage stands.
  let index = *call_indices.entry(id.to_string()).or_insert(calls.len());
  if let Some(logged) = calls.get_mut(index) {
    let tools = std::mem::take(&mut logged.tools);
    *logged = LoggedCall { subagent: logged.subagent, tools, ..call };
  } else {
    calls.push(call);
  }
  let tools = &mut calls[index].tools;
  for block in blocks(message, "tool_use") {
    let Some(tool_id) = block["id"].as_str() else { continue };
    if !tool_indices.contains_key(tool_id) {
      tool_indices.insert(tool_id.to_string(), (index, tools.len()));
      let name = block["name"].as_str().unwrap_or("");
      tools.push(tool_use(name, selected_input(&block["input"]), None));
    }
  }
  Ok(())
}

fn user_event(event: &Value, calls: &mut [LoggedCall], tool_indices: &ToolIndices) {
  for block in blocks(&event["message"], "tool_result") {
    if let Some(&(call, tool)) = block[TOOL_USE_ID].as_str().and_then(|id| tool_indices.get(id)) {
      let result = result_summary(&block["content"], block[IS_ERROR] == true);
      calls[call].tools[tool].result = Some(result);
    }
  }
}

/// The content blocks of `message` whose type is `kind`.
fn blocks<'a>(message: &'a Value, kind: &'static str) -> impl Iterator<Item = &'a Value> {
  message["content"].as_array().into_iter().flatten().filter(move |block| block["type"] == kind)
}

/// Records each tool item of a `codex exec --json` log as one call. The log carries no model-call boundary, message
/// id, timestamp or per-call usage, so the call has zero tokens and takes its run's start time.
fn codex_item_event(event: &Value, run_id: &str, calls: &mut Vec<LoggedCall>) {
  let item = &event["item"];
  let text = |key: &str| item[key].as_str().unwrap_or("");
  let tools = match text("type") {
    CODEX_COMMAND_EXECUTION => {
      let failed = item["exit_code"].as_i64().is_some_and(|code| code != 0);
      let result =
        result_summary(&item[CODEX_AGGREGATED_OUTPUT], failed || text("status") == "failed");
      vec![tool_use(SHELL_TOOL, &codex_command(text("command")), Some(result))]
    }
    CODEX_FILE_CHANGE => item["changes"]
      .as_array()
      .into_iter()
      .flatten()
      .filter_map(|change| change["path"].as_str())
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
  let action = match name {
    SHELL_TOOL => shell_action(input, &classes),
    READ_TOOL => Action::None,
    EDIT_TOOL | WRITE_TOOL | NOTEBOOK_EDIT_TOOL
      if ["/tmp/", "/sessions/", "memo"].iter().any(|part| input.contains(part)) =>
    {
      Action::None
    }
    _ => Action::Outward,
  };
  ToolUse { classes, action, result }
}

fn result_summary(content: &Value, is_error: bool) -> ToolResult {
  let text = result_text(content);
  let mut hasher = DefaultHasher::new();
  hasher.write(text.as_bytes());
  let sample_end = text.char_indices().nth(20_000).map_or(text.len(), |(end, _)| end);
  ToolResult {
    chars: text.chars().count(),
    hash: hasher.finish(),
    is_error,
    held: HELD.is_match(&text[..sample_end]),
  }
}

fn result_text(content: &Value) -> String {
  match content {
    Value::String(text) => text.clone(),
    Value::Array(blocks) => blocks
      .iter()
      .filter(|block| block["type"] == "text")
      .map(|block| result_text(&block["text"]))
      .collect(),
    _ => String::new(),
  }
}

fn classify_tool(name: &str, input: &str) -> Vec<ToolClass> {
  let mut classes = Vec::new();
  if name == READ_TOOL {
    classes.push(ToolClass::Read);
  }
  if (name == READ_TOOL || name == SHELL_TOOL) && MEMO.is_match(input) {
    classes.push(ToolClass::MemoRead);
  }
  if name == SHELL_TOOL {
    let shell = SHELL_CLASSES.iter().filter(|(_, pattern)| pattern.is_match(input));
    classes.extend(shell.map(|(class, _)| *class));
  }
  classes
}

/// A shell line is an outward action when any of its segments acts: an acting command counts
/// whatever read commands surround it. A line made only of help invocations did nothing.
fn shell_action(input: &str, classes: &[ToolClass]) -> Action {
  let code = executed_code(input);
  let (help, commands): (Vec<_>, Vec<_>) = code
    .split(['|', '&', ';', '\n'])
    .map(str::trim)
    .filter(|segment| !segment.is_empty())
    .partition(|segment| HELP.is_match(segment));
  if commands.is_empty() && !help.is_empty() {
    Action::None
  } else if commands.iter().any(|command| ACTING_COMMAND.is_match(command)) {
    Action::Outward
  } else if commands
    .iter()
    .any(|command| SESSION_TRIGGER.is_match(command) && TRIGGER_WRITE.is_match(command))
  {
    Action::Trigger
  } else if READ_COMMAND.is_match(input)
    || classes.iter().any(|class| *class != ToolClass::ReplySet)
  {
    Action::None
  } else {
    Action::Outward
  }
}

fn selected_input(value: &Value) -> &str {
  ["command", TOOL_INPUT_FILE_PATH, "skill", "query", "url"]
    .iter()
    .find_map(|key| value[*key].as_str())
    .unwrap_or_default()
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
    && launch.lines().filter(|line| line.starts_with(turn_labels::SCHEDULED_TRIGGER)).count()
      == input_count
}

fn pattern(expression: &str) -> Regex {
  Regex::new(expression).expect("the expression is valid")
}

static MEMO: LazyLock<Regex> = LazyLock::new(|| pattern(r"memo[\w.-]*\.md"));

static SHELL_CLASSES: LazyLock<[(ToolClass, Regex); 5]> = LazyLock::new(|| {
  [
    (ToolClass::Sleep, pattern(r"\bsleep\s+\d")),
    (
      ToolClass::CiPolling,
      pattern(r"gh (?:pr checks|run (?:watch|view|list))|gh api [^|]*(?:runs|check)"),
    ),
    (ToolClass::QueuePolling, pattern(r"\b(?:squeue|sacct)\b")),
    (ToolClass::StatusSet, pattern(r"charliebot web status set\b")),
    (ToolClass::ReplySet, pattern(r"charliebot web reply\b")),
  ]
});

static HELP: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?:^|\s)(?:--help|-h)\b"));

/// The commands whose run acts outside the session: charliebot writes, Git commits and pushes, `gh` and
/// `kubectl` writes, and job submission or cancellation. Reads of the same tools stay out.
static ACTING_COMMAND: LazyLock<Regex> = LazyLock::new(|| {
  pattern(concat!(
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
    r"|charliebot web reply\b",
  ))
});

static SESSION_TRIGGER: LazyLock<Regex> =
  LazyLock::new(|| pattern(r"\bcharliebot\s+session\s+trigger\b"));

/// The `session trigger` flags and subcommand that register or cancel a trigger; a bare
/// `session trigger` only prints its usage.
static TRIGGER_WRITE: LazyLock<Regex> =
  LazyLock::new(|| pattern(r"\bcancel\b|--max-wait\b|--message\b|--watch\b|--cmd\b"));

static READ_COMMAND: LazyLock<Regex> = LazyLock::new(|| {
  pattern(concat!(
    r"charliebot (?:memory query|taste query|session (?:show|tree|conclusion|dialog|pending-triggers|trigger)|web status|config get|plan list|backend check)\b",
    r"|\b(?:cat|sed -n|head|tail|grep|rg|ls|jq|find|awk|wc|git status|git diff|git log|gh pr view|scontrol show)\b",
  ))
});

static HELD: LazyLock<Regex> =
  LazyLock::new(|| pattern(r"Nothing was (?:stored|posted)|(?:exit|rc|EXIT|RC)[ =:]*[34]\b"));

#[cfg(test)]
mod tests {
  use charliebot_agents::foreground::call_command;

  use super::*;

  /// The calls of a run whose live log is `log`, and whether a result line reports an error.
  fn scan_log(log: &str) -> (Vec<LoggedCall>, bool) {
    let directory = tempfile::tempdir().expect("temporary directory created");
    fs::write(directory.path().join(RAW_LOG_NAME), log).expect("log written");
    let run = RunMeta::for_test(directory.path());
    let summary = scan_run(&run).expect("the run is scanned");
    (summary.calls, summary.result_error)
  }

  #[test]
  fn a_malformed_line_is_skipped_and_the_lines_around_it_are_read() {
    let (calls, result_error) = scan_log(concat!(
      r#"{"type":"assistant","message":{"id":"before","model":"claude-sonnet-4-5"}}"#,
      "\n",
      r#"{"type":"assistant","message":{"id":"torn"{"type":"user"}"#,
      "\n",
      r#"{"type":"assistant","message":{"id":"after","model":"claude-sonnet-4-5"}}"#,
      "\n",
      r#"{"type":"result","is_error":true}"#,
      "\n",
      // The writer has not finished this line.
      r#"{"type":"assistant","message":{"id":"unfinished"}}"#,
    ));
    assert_eq!(calls.iter().map(|call| &call.id[..]).collect::<Vec<_>>(), ["before", "after"]);
    assert!(result_error);
  }

  #[test]
  fn a_tool_use_has_its_classes_and_its_action() {
    use Action::{None as Quiet, Outward, Trigger};
    use ToolClass::{CiPolling, MemoRead, QueuePolling, Read, ReplySet, Sleep, StatusSet};
    let sh = SHELL_TOOL;
    let rows: &[(&str, &str, &[ToolClass], Action)] = &[
      (READ_TOOL, "/repo/src/main.rs", &[Read], Quiet),
      (READ_TOOL, "/sessions/example/memo.md", &[Read, MemoRead], Quiet),
      (EDIT_TOOL, "/sessions/s/memo.md", &[], Quiet),
      (EDIT_TOOL, "/repo/src/main.rs", &[], Outward),
      (sh, "sleep 30", &[Sleep], Quiet),
      (sh, "while squeue -j 42 | grep -q R; do sleep 60; done", &[Sleep, QueuePolling], Quiet),
      (sh, "gh pr checks 42 --watch", &[CiPolling], Quiet),
      (sh, "gh run watch 7", &[CiPolling], Quiet),
      (sh, "charliebot web status set --text waiting && git status", &[StatusSet], Quiet),
      (sh, "charliebot web reply --file reply.md 2>&1 | tail -5", &[ReplySet], Outward),
      (sh, "sbatch job.sh && squeue --me", &[QueuePolling], Outward),
      (sh, "scontrol show job 42", &[], Quiet),
      (sh, "gh pr view 42", &[], Quiet),
      (sh, "charliebot session trigger --max-wait 60 --message wake | tail -5", &[], Trigger),
      (sh, "charliebot session trigger cancel trig-1", &[], Trigger),
      (sh, "charliebot session trigger", &[], Quiet),
    ];
    for (name, input, classes, action) in rows {
      let found = tool_use(name, input, None);
      assert_eq!((&found.classes[..], found.action), (*classes, *action), "{input}");
    }
  }

  #[test]
  fn an_acting_command_counts_despite_the_reads_around_it() {
    let action = |input: &str| tool_use(SHELL_TOOL, input, None).action;
    for input in [
      "charliebot delegate --task-spec-file x.md 2>&1 | tail -c 300",
      "git push origin b && git log -1",
      "git push origin HEAD\nmake test",
      "charliebot session send target --file msg.txt | tail -5",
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
      "gh run rerun --job 1",
      "gh workflow run ci.yml",
      "scancel 42",
    ] {
      assert_eq!(action(input), Action::Outward, "{input}");
      let after_trigger = format!("charliebot session trigger --max-wait 60 && {input}");
      assert_eq!(action(&after_trigger), Action::Outward, "{after_trigger}");
    }
    for input in [
      "grep -rn pattern src/ | head -20",
      "cat memo.md && sed -n '1,40p' memo.md",
      "printf '%s\\n' note >> memo.md",
      "git status && git diff | head",
      "kubectl -n ns get pods | grep run",
      "charliebot delegate --help",
      "charliebot delegate --help | tail -5",
      "charliebot session pending-triggers | jq .",
      "charliebot plan list | grep plan",
      "charliebot delegate --help 2>&1",
      "cat >> memo.md <<'EOF'\n- then `charliebot delegate` and git push\nEOF",
      "python3 - <<'E'\nopen('memo.md','a').write('charliebot session send')\nE",
      "grep -E 'charliebot land|git push' notes.txt",
      "cat train.sbatch  # git push later",
    ] {
      assert_eq!(action(input), Action::None, "{input}");
    }
  }

  #[test]
  fn a_trigger_write_is_quiet_only_when_scheduled_triggers_alone_started_the_turn() {
    let alarm = "[Scheduled trigger] fired";
    assert!(only_triggers(alarm, 1));
    assert!(only_triggers(&format!("[Context reset]\n\n{alarm}\n\n{alarm}"), 2));
    for (launch, inputs) in [
      (String::new(), 0),
      ("user text".to_string(), 1),
      (format!("{alarm}\n\n[Report from task b] done"), 2),
      (format!("user text\n\n{alarm}"), 2),
    ] {
      assert!(!only_triggers(&launch, inputs), "{launch}");
    }
    assert!(!Action::Trigger.is_outward(true) && Action::Trigger.is_outward(false));
    assert!(Action::Outward.is_outward(true) && !Action::None.is_outward(false));
  }

  #[test]
  fn codex_items_record_tools_actions_and_output_sizes() {
    let item = |command: &str| {
      let logged = format!("/bin/bash -lc '{}'", call_command(command));
      let item = serde_json::json!({"type": "command_execution", "command": logged,
        "aggregated_output": "abcd", "exit_code": 1});
      // The literal line keeps `type` first, as codex writes it; the line filter reads that prefix.
      format!("{{\"type\":\"item.completed\",\"item\":{item}}}\n")
    };
    let (calls, _) = scan_log(&(item("git push origin HEAD") + &item("sleep 60")));
    assert_eq!(calls[0].tools[0].action, Action::Outward);
    assert_eq!(calls[1].tools[0].classes, [ToolClass::Sleep]);
    let result = calls[0].tools[0].result.as_ref().expect("the command has a result");
    assert_eq!((result.chars, result.is_error), (4, true));
  }

  #[test]
  fn a_refused_submission_is_held() {
    for (text, held) in [
      ("Nothing was posted", true),
      ("exit=3", true),
      ("{\"posted\": true} exit=0", false),
      (&format!("{}exit=3", "x".repeat(20_000)), false),
    ] {
      assert_eq!(result_summary(&Value::from(text), false).held, held);
    }
  }
}

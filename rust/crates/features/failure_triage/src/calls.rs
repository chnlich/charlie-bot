//! The refused and failed tool calls of runs that ended well. Such a run hides them, so every later run meets the same
//! obstacle. The calls group by their normalized message, and a group becomes a row when it occurs in
//! [`CALL_RUNS_PER_DAY`] or more runs per 24 hours of window.
//!
//! A call is a tool result its log marks as an error. Each log is streamed line by line.
//!
//! A refusal is a result that a backend wraps as one. Command output is a result that opens with an exit line, or any
//! other unwrapped result of a call whose input holds a command.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use anyhow::{Context, Result};
use charliebot_core::event_types;
use charliebot_store::run_logs;
use jiff::Timestamp;
use regex::{Captures, Regex};
use serde_json::Value;

use crate::example::anchor;
use crate::row::{CollectedSignature, EXAMPLE_LIMIT, Source};
use crate::signature::{MAX_CAUSE_CHARS, normalize};

/// The runs per 24 hours of window that make a repeated call a row. A shorter window counts as 24 hours, so a row
/// never stands on fewer runs than this.
pub(crate) const CALL_RUNS_PER_DAY: i64 = 10;
const DAY_SECONDS: i64 = 24 * 60 * 60;
/// The signature of the good runs whose named event log is missing, so their calls are not counted.
const MISSING_LOG_SIGNATURE: &str = "call:missing-run-log";

/// The wrapper that a backend puts before a hook's refusal.
static REFUSAL_WRAPPER: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"^(?:<tool_use_error>|PreToolUse:\S+ hook error: |Tool rejected: )+")
    .expect("the refusal-wrapper expression is valid")
});
/// The line that holds a command's exit status, as Claude's and Devin's runs write it.
static EXIT_LINE: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"^(?:Exit code|Exited with code) (\d+)$").expect("the exit-line expression is valid")
});
/// A line that opens as a failure report whatever words follow.
static REPORT_OPENING: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"^(?:(?i:error|fatal)(?:\[\w+\])?:|FAIL(?:ED)?\b)")
    .expect("the report-opening expression is valid")
});
/// A `<program>: ...` line, which is a failure report when it also names a failure.
static PROGRAM_LINE: LazyLock<Regex> =
  LazyLock::new(|| Regex::new(r"^[\w./+-]+: ").expect("the program-line expression is valid"));
/// A request answered with a 4xx or 5xx status.
static FAILED_ANSWER: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"\b(?:answered|HTTP(?:/[\d.]+)?|status(?: code)?:?) [45]\d\d\b")
    .expect("the failed-answer expression is valid")
});
/// A line of command output that names a failure.
static FAILURE_LINE: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"(?i)(error|exception|fatal)\b|\b(refused|denied|failed|not found|no such|cannot|unknown|invalid|timed out)\b")
    .expect("the failure-line expression is valid")
});
/// A last line that states a failure in none of [`FAILURE_LINE`]'s words: the closing notice of a killed command (the
/// foreground deadline's, or the backend's own at its shutdown), a git conflict, a failing command, a refused `gh`
/// request, or a `<program>: ...` complaint. It counts only as the last line: the same words earlier in an output are
/// too often quoted text.
static CLOSING_FAILURE: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(concat!(
    r"^(?:charliebot foreground deadline|This command was cut off|Failing command|usage): ",
    r"|^CONFLICT \(|\bgh: .*\(HTTP [45]\d\d\)",
    r"|^[\w./+-]+: .*(?i:can't\b|\bmust\b|\b(?:not a|is a) directory\b|\bis not\b|\bdoes not\b",
    r"|\bno executable\b|\bat most\b|\bneeds\b)",
  ))
  .expect("the closing-failure expression is valid")
});
/// The closing line of a Python traceback.
static RAISED: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"^[\w.]*(Error|Exception|Exit|Interrupt)\b")
    .expect("the raised-line expression is valid")
});
/// A path of a listing's output: `/`-joined segments of path characters with an optional leading `/`, a bare
/// file name, `.` or `..`.
static LISTING_PATH: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"^/?[A-Za-z0-9._~+@%-]+(?:/[A-Za-z0-9._~+@%-]+)*/?$")
    .expect("the listing-path expression is valid")
});
static BACKTICKED: LazyLock<Regex> =
  LazyLock::new(|| Regex::new(r"`[^`]*`").expect("the backtick expression is valid"));
static BLOCKED_TARGET: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"blocked target: (.*)$").expect("the blocked-target expression is valid")
});

#[derive(Debug, Default)]
struct CallGroup {
  runs: BTreeSet<String>,
  calls: usize,
  /// The newest run of the group: its end, its event log and the id of its first such call.
  newest: Option<(Timestamp, PathBuf, String)>,
  examples: Vec<(Timestamp, String)>,
}

/// The calls of the good runs seen so far.
#[derive(Debug, Default)]
pub(crate) struct CallTally {
  groups: BTreeMap<String, CallGroup>,
  missing: Vec<(Timestamp, String)>,
}

impl CallTally {
  /// Count the failed calls of one run that ended well. `log` is the event log its record names.
  pub(crate) fn add_run(&mut self, run_id: &str, ended_at: Timestamp, log: &Path) -> Result<()> {
    let Some(reader) = run_logs::open(log).with_context(|| format!("opening {}", log.display()))?
    else {
      self.missing.push((ended_at, run_id.to_string()));
      return Ok(());
    };
    let mut shell_calls = BTreeSet::new();
    visit_lines(BufReader::new(reader), log, |line| {
      let failed = line.contains("\"is_error\":true") || line.contains("\"is_error\": true");
      if !failed && !line.contains("\"command\"") {
        return;
      }
      let Ok(event) = serde_json::from_str::<Value>(line) else { return };
      shell_calls.extend(commands(&event).map(|(tool_use_id, _)| tool_use_id.to_string()));
      for (tool_use_id, text) in failed_results(&event) {
        let Some(key) = message_key(&text, shell_calls.contains(&tool_use_id)) else { continue };
        let group = self.groups.entry(key).or_default();
        group.calls += 1;
        if group.runs.insert(run_id.to_string()) {
          group.examples.push((ended_at, run_id.to_string()));
          if group.newest.as_ref().is_none_or(|newest| newest.0 < ended_at) {
            group.newest = Some((ended_at, log.to_path_buf(), tool_use_id));
          }
        }
      }
    })
  }

  /// The rows of the window `since..until`.
  pub(crate) fn into_signatures(
    self,
    since: Timestamp,
    until: Timestamp,
  ) -> Result<Vec<CollectedSignature>> {
    let seconds = (until.as_second() - since.as_second()).max(DAY_SECONDS);
    let mut rows = Vec::new();
    for (key, group) in self.groups {
      let runs = group.runs.len();
      if (runs as i64) * DAY_SECONDS < CALL_RUNS_PER_DAY * seconds {
        continue;
      }
      let call = match &group.newest {
        Some((_, log, tool_use_id)) => command_context(log, tool_use_id)?,
        None => None,
      };
      let mut row = CollectedSignature::new(format!("call:{key}"), Source::Call, "tool call");
      row.count = runs;
      row.example_error = anchor(&format!("{} calls in {runs} runs: {key}", group.calls));
      row.context = call.unwrap_or_default();
      row.cause_line = key;
      row.examples = newest_first(group.examples);
      rows.push(row);
    }
    if !self.missing.is_empty() {
      let mut row =
        CollectedSignature::new(MISSING_LOG_SIGNATURE.to_string(), Source::Call, "tool call");
      row.count = self.missing.len();
      row.cause_line = "a run record names an event log that is missing".to_string();
      row.example_error = format!(
        "{} runs that ended well name an event log that is missing; their failed calls are not counted",
        row.count
      );
      row.examples = newest_first(self.missing);
      rows.push(row);
    }
    Ok(rows)
  }
}

fn newest_first(mut examples: Vec<(Timestamp, String)>) -> Vec<String> {
  examples.sort_by(|left, right| right.cmp(left));
  examples.into_iter().take(EXAMPLE_LIMIT).map(|(_, run)| run).collect()
}

/// Call `visit` with each line of a log, one line in memory at a time.
fn visit_lines(mut reader: impl BufRead, path: &Path, mut visit: impl FnMut(&str)) -> Result<()> {
  let mut bytes = Vec::new();
  loop {
    bytes.clear();
    let read = reader
      .read_until(b'\n', &mut bytes)
      .with_context(|| format!("reading {}", path.display()))?;
    if read == 0 {
      return Ok(());
    }
    visit(&String::from_utf8_lossy(&bytes));
  }
}

/// The blocks of one event: a top-level `tool_use` or `tool_result` event, or the blocks of a message.
fn blocks(event: &Value) -> Vec<&Value> {
  match event.pointer(event_types::MESSAGE_CONTENT_POINTER).and_then(Value::as_array) {
    Some(blocks) => blocks.iter().collect(),
    None => vec![event],
  }
}

/// The id and command of each tool call of `event` whose input holds a command.
fn commands(event: &Value) -> impl Iterator<Item = (&str, &str)> {
  blocks(event)
    .into_iter()
    .filter(|block| block.get("type").and_then(Value::as_str) == Some(event_types::TOOL_USE))
    .filter_map(|block| {
      let id = ["id", event_types::TOOL_USE_ID]
        .iter()
        .find_map(|key| block.get(*key).and_then(Value::as_str))?;
      let command = block.get("input")?.get(event_types::COMMAND)?.as_str()?;
      Some((id, command))
    })
}

/// The id and text of each tool result of `event` that is marked as an error.
fn failed_results(event: &Value) -> Vec<(String, String)> {
  blocks(event)
    .into_iter()
    .filter(|block| {
      block.get("type").and_then(Value::as_str) == Some(event_types::TOOL_RESULT)
        && block.get(event_types::IS_ERROR).and_then(Value::as_bool) == Some(true)
    })
    .map(|block| {
      let id = block.get(event_types::TOOL_USE_ID).and_then(Value::as_str).unwrap_or_default();
      let text = match block.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
          .iter()
          .filter_map(|part| part.get("text").and_then(Value::as_str))
          .collect::<Vec<_>>()
          .join("\n"),
        _ => String::new(),
      };
      (id.to_string(), text)
    })
    .collect()
}

/// Describe command features without sending arguments or message bodies to the judge.
fn command_context(log: &Path, tool_use_id: &str) -> Result<Option<String>> {
  if tool_use_id.is_empty() {
    return Ok(None);
  }
  let Some(reader) = run_logs::open(log).with_context(|| format!("opening {}", log.display()))?
  else {
    return Ok(None);
  };
  let mut input = None;
  visit_lines(BufReader::new(reader), log, |line| {
    if input.is_some() || !line.contains(tool_use_id) {
      return;
    }
    let Ok(event) = serde_json::from_str::<Value>(line) else { return };
    input = commands(&event).find(|(id, _)| *id == tool_use_id).and_then(|(_, command)| {
      if command.contains(".replace(") {
        Some("The command calls .replace(), which can be a string operation.".to_string())
      } else if command.contains("/tmp/") || command.contains("mktemp") {
        Some("The command mentions a temporary path or mktemp.".to_string())
      } else {
        None
      }
    });
  })?;
  Ok(input)
}

/// The shape of a write guard's blocked target. A path built from a variable, a plain `/tmp` path and any other path
/// are different faults, so each keeps its own group.
fn target_shape(target: &str) -> &'static str {
  if target.contains('$') || target.chars().any(char::is_control) {
    "<variable path>"
  } else if target.starts_with("/tmp/") {
    "<tmp path>"
  } else {
    "<path>"
  }
}

/// Whether a line of command output begins as a failure report. A warning is none: the failure follows it.
fn is_report(line: &str) -> bool {
  REPORT_OPENING.is_match(line)
    || (PROGRAM_LINE.is_match(line)
      && !line.starts_with("warning:")
      && (FAILURE_LINE.is_match(line) || FAILED_ANSWER.is_match(line)))
}

/// The state of one `gh pr checks` row: its name, state, elapsed time and link are tab-separated fields. `gh` exits 8
/// while checks are pending and 1 when one failed, and prints `fail` for a cancelled check too.
fn check_state(line: &str) -> Option<&str> {
  let mut fields = line.split('\t');
  let name = fields.next()?;
  let state = fields.next()?;
  let elapsed = fields.next()?;
  if name.is_empty()
    || !matches!(state, "pass" | "fail" | "pending" | "skipping" | "cancel")
    || !elapsed.starts_with(|c: char| c.is_ascii_digit())
  {
    return None;
  }
  fields.next().is_none_or(|link| link.is_empty() || link.starts_with("http")).then_some(state)
}

/// Whether `token` is one entry of a listing: a [`LISTING_PATH`] path with the `:<count>` that `grep -c` prints.
/// The path part holds a `/` or a `.`, so a bare word is no path.
fn listing_path(token: &str) -> bool {
  let path = match token.rsplit_once(':') {
    Some((head, count)) if !count.is_empty() && count.bytes().all(|byte| byte.is_ascii_digit()) => {
      head
    }
    _ => token,
  };
  (path.contains('/') || path.contains('.')) && LISTING_PATH.is_match(path)
}

/// Whether `line` is nothing but listing entries.
fn listing_line(line: &str) -> bool {
  line.split_whitespace().all(listing_path)
}

/// The line of a failed command's output that says why: a traceback's closing line, else the first failure report, else
/// the first line that names a failure. An exit 8 whose output holds a pending `gh pr checks` row is checks still
/// running, whatever else the call printed; a `fail` row that no failure line outranks names a failed check; and an
/// output that names no failure groups by its exit code under the fixed words. A last line that [`CLOSING_FAILURE`] matches says why itself. A
/// result without an exit line that names no failure has no code to group by, so its last line that holds a word says
/// why, unless that line is only a listing's entries, which name no failure.
fn command_cause<'a>(status: Option<&str>, lines: &[&'a str]) -> Option<&'a str> {
  if status == Some("8") && lines.iter().any(|line| check_state(line) == Some("pending")) {
    return Some("gh pr checks: checks are pending");
  }
  let traceback = lines.iter().any(|line| line.starts_with("Traceback (most recent call last)"));
  let raised = traceback.then(|| lines.iter().rev().find(|line| RAISED.is_match(line))).flatten();
  if let Some(line) = raised
    .or_else(|| lines.iter().find(|line| is_report(line)))
    .or_else(|| lines.iter().find(|line| FAILURE_LINE.is_match(line)))
    .copied()
  {
    return Some(line);
  }
  let worded = |line: &&&str| line.chars().any(char::is_alphabetic);
  let last = lines.iter().rev().find(worded).copied();
  if status.is_none() {
    return last.map(|line| if listing_line(line) { "the output names no failure" } else { line });
  }
  if last.is_some_and(|line| CLOSING_FAILURE.is_match(line)) {
    return last;
  }
  if lines.iter().any(|line| check_state(line) == Some("fail")) {
    return Some("gh pr checks: a check failed");
  }
  last.map(|_| "the output names no failure")
}

/// The normalized message that calls group by: the line that says why, after the backend's wrapper and the exit line,
/// with quoted commands, paths, ids and numbers removed. `shell` says that the call's input holds a command. `None` for
/// a result that holds no message, such as a search that found nothing or a count of zero.
pub(crate) fn message_key(text: &str, shell: bool) -> Option<String> {
  let mut lines: Vec<&str> = text.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
  let status =
    lines.first().and_then(|line| EXIT_LINE.captures(line)).map(|found| found[1].to_string());
  if status.is_some() {
    lines.remove(0);
  }
  // A refusal or a tool's own error says why on its first line. A command's output can say it anywhere.
  let output = status.is_some()
    || (shell && lines.first().is_some_and(|line| !REFUSAL_WRAPPER.is_match(line)));
  let line =
    if output { command_cause(status.as_deref(), &lines) } else { lines.first().copied() }?;
  if !line.chars().any(char::is_alphabetic) {
    return None;
  }
  let line = REFUSAL_WRAPPER.replace(line, "");
  let line = BLOCKED_TARGET
    .replace(&line, |found: &Captures<'_>| format!("blocked target: {}", target_shape(&found[1])));
  let line = BACKTICKED.replace_all(&line, "<cmd>");
  // `normalize` folds numbers, and the exit code names the failure, so the code is put back in front of it.
  let head = status.map_or_else(String::new, |status| format!("Exit code {status}: "));
  Some(format!("{head}{}", normalize(&line)).chars().take(MAX_CAUSE_CHARS).collect())
}

#[cfg(test)]
#[path = "calls_tests.rs"]
mod tests;

//! The mechanical judgments over an iteration: report validity, the summary text, and the quota blocker.

use std::path::Path;

use anyhow::Context;
use charliebot_agents::backend_pool::QUOTA_ERROR_PATTERNS;
use charliebot_core::continued_text::{NewestText, continues_text};
use charliebot_core::event_types::{
  API_ERROR_STATUS, ASSISTANT, ASSISTANT_ERROR, ERROR, IS_ERROR, RATE_LIMIT_EVENT, RATE_LIMIT_INFO,
  RATE_LIMIT_IS_USING_OVERAGE, RATE_LIMIT_STATUS, RATE_LIMIT_STATUS_REJECTED, RATE_LIMIT_TYPE,
  RESULT,
};
use charliebot_core::str_methods;
use charliebot_core::text_repr::{DEFAULT_JSON, value_str};
use charliebot_services::sequence::SequenceTree;
use charliebot_store::run_event_scan::NewestFirstEvents;
use charliebot_store::run_logs;
use charliebot_store::run_records::RUN_EVENTS_NAME;
use regex::Regex;
use serde_json::Value;

/// The heading that starts the previous-summaries section of an iteration description.
pub const ITERATION_SUMMARIES_HEADING: &str = "Previous iteration summaries:\n";
/// The first line of the placeholder report the controller writes when the worker wrote none.
pub const RUNNER_FALLBACK_REPORT_MARKER: &str =
  "<!-- runner fallback: worker wrote no report -->\n";
/// The error prefix of a loop whose worktree could not be created.
pub const WORKTREE_CREATE_ERROR_PREFIX: &str = "Failed to create worktree: ";
/// The error prefix of a loop whose controller raised.
pub const LOOP_FAILURE_ERROR_PREFIX: &str = "Improve loop failed: ";

/// The event types the newest-first judgments read: every other type is skipped unparsed.
const CANDIDATE_TYPES: [&str; 5] = [RESULT, ASSISTANT, ASSISTANT_ERROR, ERROR, RATE_LIMIT_EVENT];

/// The first non-empty line of the report section whose heading `is_heading` accepts: its line number, and its text.
pub(crate) fn first_line(text: &str, is_heading: fn(&str) -> bool) -> Option<(usize, &str)> {
  let mut lines = text.lines().map(str::trim).enumerate();
  lines.find(|(_, line)| is_heading(line))?;
  lines.find(|(_, line)| !line.is_empty())
}

/// The first entry of the report section whose heading `is_heading` accepts: its line number, and its text after `- `.
pub(crate) fn first_entry(text: &str, is_heading: fn(&str) -> bool) -> Option<(usize, &str)> {
  let (index, line) = first_line(text, is_heading)?;
  Some((index, line.strip_prefix("- ")?.trim()))
}

/// Whether `text` starts with `word`, followed by a non-word character or the end.
pub(crate) fn starts_with_word(text: &str, word: &str) -> bool {
  text
    .strip_prefix(word)
    .is_some_and(|rest| rest.chars().next().is_none_or(|next| !str_methods::is_word_char(next)))
}

/// Whether the report's `### Commits` section lists `none` as its first entry.
pub fn commits_section_first_none(text: &str) -> bool {
  first_entry(text, |heading| heading.starts_with("### Commits"))
    .is_some_and(|(_, entry)| starts_with_word(entry, "none"))
}

/// The outcome of one iteration report check. An `Invalid` report carries the fixed reason code its summary and log
/// line show.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReportValidity {
  Valid,
  Invalid(&'static str),
}

impl ReportValidity {
  /// Whether the report passed every check.
  pub fn is_valid(self) -> bool {
    self == Self::Valid
  }

  /// The reason code of an invalid report, or `None` when the report is valid.
  pub fn reason(self) -> Option<&'static str> {
    match self {
      Self::Valid => None,
      Self::Invalid(reason) => Some(reason),
    }
  }
}

/// The validity of an iteration's report: valid when it exists, carries its `## Iter <n>` heading, and either added
/// commits or states an explicit zero-progress verdict.
pub fn iter_report_validity(
  report_path: &Path,
  iteration: i64,
  commits_added: i64,
) -> anyhow::Result<ReportValidity> {
  if !report_path.exists() {
    return Ok(ReportValidity::Invalid("missing_report"));
  }
  let text = std::fs::read_to_string(report_path)
    .with_context(|| format!("read {}", report_path.display()))?;
  let heading = Regex::new(&format!(r"(?m)^## Iter {iteration}\b"))
    .expect("iteration heading expression is valid");
  if !heading.is_match(&text) {
    return Ok(ReportValidity::Invalid("malformed_report"));
  }
  if commits_added > 0 || commits_section_first_none(&text) {
    return Ok(ReportValidity::Valid);
  }
  Ok(ReportValidity::Invalid("no_commit_no_verdict"))
}

/// The fixed one-line placeholder that stands in for an invalid iteration's summary.
pub fn invalid_iteration_summary(
  iteration: i64,
  reason: &str,
  commits_added: i64,
  tip_before: &str,
  tip_after: &str,
  report_path: &Path,
) -> String {
  format!(
    "Iteration {iteration} INVALID ({reason}); commits_added={commits_added}; tip {tip_before}..{tip_after}; report: {}",
    report_path.display()
  )
}

/// The summary of one newest-first walk, at most 500 characters. An answer stored as several rows is one summary.
#[derive(Default)]
struct SummaryWalk {
  answer: NewestText<()>,
}

impl SummaryWalk {
  /// The summary this event completes, or `None` when it completes none.
  fn visit(&mut self, event: &Value) -> Option<String> {
    match event.get("type").and_then(Value::as_str) {
      Some(RESULT) => {
        event.get("result").and_then(Value::as_str).filter(|text| !text.is_empty()).map(take_500)
      }
      Some(ASSISTANT) => {
        let text = message_text(event.get("message"));
        if text.is_empty() {
          return None;
        }
        let (whole, ()) = self.answer.push_older(&text, continues_text(event), ())?;
        Some(take_500(&whole))
      }
      _ => None,
    }
  }

  fn finish(self) -> Option<String> {
    self.answer.into_partial().map(|(text, ())| take_500(&text))
  }
}

fn take_500(text: &str) -> String {
  text.chars().take(500).collect()
}

/// The text blocks of an assistant message, joined in order.
fn message_text(message: Option<&Value>) -> String {
  let Some(blocks) = message.and_then(|message| message.get("content")).and_then(Value::as_array)
  else {
    return String::new();
  };
  blocks
    .iter()
    .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
    .filter_map(|block| block.get("text").and_then(Value::as_str))
    .collect()
}

/// The newest summary in a reverse event walk, or a fixed sentence that names the iteration and status when the walk
/// holds none.
pub fn extract_iteration_summary_from_events(
  events_newest_first: impl IntoIterator<Item = Value>,
  iteration: i64,
  status: &str,
) -> anyhow::Result<String> {
  let mut walk = SummaryWalk::default();
  let found = events_newest_first.into_iter().find_map(|event| walk.visit(&event));
  Ok(
    found
      .or_else(|| walk.finish())
      .unwrap_or_else(|| format!("Iteration {iteration} {status} (no summary available).")),
  )
}

/// The failed iteration's quota blocker and summary, from its own events log.
pub(crate) fn iteration_blocker(
  tree: &dyn SequenceTree,
  child_id: &str,
  run_id: &str,
  iteration: i64,
  outcome: &str,
) -> anyhow::Result<(Option<String>, String)> {
  let events_path = tree.run_dir(child_id, run_id).join(RUN_EVENTS_NAME);
  if run_logs::existing_path(&events_path).is_none() {
    return Ok((None, format!("Iteration {iteration} {outcome} (no events log).")));
  }
  failed_iteration_judgments_from_events(newest_first_event_iter(&events_path)?, iteration, outcome)
}

/// The one pass over a streamed newest-first event walk that settles both the quota blocker and the summary.
pub fn failed_iteration_judgments_from_events(
  events_newest_first: impl IntoIterator<Item = Value>,
  iteration: i64,
  status: &str,
) -> anyhow::Result<(Option<String>, String)> {
  let mut blocker_reason = None;
  let mut summary = None;
  let mut walk = SummaryWalk::default();
  for event in events_newest_first {
    if blocker_reason.is_none() {
      blocker_reason = quota_blocker_match(&event)?;
    }
    if summary.is_none() {
      summary = walk.visit(&event);
    }
    if blocker_reason.is_some() && summary.is_some() {
      break;
    }
  }
  Ok((
    blocker_reason,
    summary
      .or_else(|| walk.finish())
      .unwrap_or_else(|| format!("Iteration {iteration} {status} (no summary available).")),
  ))
}

/// The quota blocker an event names, or `None`: a rate-limit rejection without paid extra use, a refused launch flagged as quota exhausted,
/// or an error whose text holds a quota pattern.
pub fn quota_blocker_match(event: &Value) -> anyhow::Result<Option<String>> {
  let event_type = event.get("type").and_then(Value::as_str);
  if event_type == Some(RATE_LIMIT_EVENT) {
    let info = event.get(RATE_LIMIT_INFO);
    let status = lowered_str(info.and_then(|info| info.get(RATE_LIMIT_STATUS)));
    // A rejected window with paid extra use running is no blocker: the run goes on.
    let overage = info.and_then(|info| info.get(RATE_LIMIT_IS_USING_OVERAGE));
    if status == RATE_LIMIT_STATUS_REJECTED && overage != Some(&Value::Bool(true)) {
      let rate_type = info
        .and_then(|info| info.get(RATE_LIMIT_TYPE))
        .filter(|value| !is_falsy(value))
        .map_or_else(|| "rate limit".to_string(), value_str);
      return Ok(Some(format!("rate-limit rejection ({rate_type})")));
    }
  }

  // A refused launch states its cause on the run's error event. A False flag leaves the text patterns to judge.
  if event_type == Some(ERROR)
    && event.get(charliebot_core::event_types::QUOTA_EXHAUSTED) == Some(&Value::Bool(true))
  {
    let message = event.get("message").context("the quota-exhausted error event has no message")?;
    return Ok(Some(format!("launch refused with quota exhausted: {}", value_str(message))));
  }

  if !matches!(event_type, Some(ERROR | ASSISTANT_ERROR | RESULT)) {
    return Ok(None);
  }
  let is_plain_result = event_type == Some(RESULT)
    && event.get(IS_ERROR) != Some(&Value::Bool(true))
    && event.get(API_ERROR_STATUS).is_none_or(Value::is_null)
    && !value_str(event.get("subtype").unwrap_or(&Value::String(String::new())))
      .to_lowercase()
      .contains("error");
  if is_plain_result {
    return Ok(None);
  }

  let text = event_text(event).to_lowercase();
  Ok(
    QUOTA_ERROR_PATTERNS
      .iter()
      .find(|pattern| text.contains(*pattern))
      .map(|pattern| format!("provider quota/token/rate-limit rejection ({pattern})")),
  )
}

/// The lowercased text of an optional field. An absent field reads as `None`.
fn lowered_str(value: Option<&Value>) -> String {
  value_str(value.unwrap_or(&Value::Null)).to_lowercase()
}

/// The falsiness of the JSON values the rate-limit info carries.
fn is_falsy(value: &Value) -> bool {
  match value {
    Value::Null => true,
    Value::Bool(flag) => !flag,
    Value::Number(number) => number.as_f64() == Some(0.0),
    Value::String(text) => text.is_empty(),
    Value::Array(items) => items.is_empty(),
    Value::Object(members) => members.is_empty(),
  }
}

/// The text an event's fields carry, joined by newlines: the message's text blocks, and the other fields as text.
fn event_text(event: &Value) -> String {
  let mut parts = Vec::new();
  for key in ["message", "content", "result", "error", API_ERROR_STATUS] {
    let Some(value) = event.get(key).filter(|value| !value.is_null()) else { continue };
    if key == "message" && value.is_object() {
      let text = message_text(Some(value));
      if !text.is_empty() {
        parts.push(text);
      }
      continue;
    }
    match value {
      Value::Object(_) | Value::Array(_) => {
        parts.push(charliebot_core::text_repr::json_dumps(value, &DEFAULT_JSON))
      }
      other => parts.push(value_str(other)),
    }
  }
  parts.join("\n")
}

/// The iteration log's candidate events, newest first. The walk is
/// `charliebot_store::run_event_scan::NewestFirstEvents`, which skips a line unparsed when its first bytes prove a type
/// these judgments do not read.
pub fn newest_first_event_iter(events_path: &Path) -> anyhow::Result<impl Iterator<Item = Value>> {
  newest_first_judgment_inputs(events_path, &CANDIDATE_TYPES)
}

/// The newest-first events of one walk that the judgments read: the candidate types, and events whose `type` is
/// missing or null.
fn newest_first_judgment_inputs(
  events_path: &Path,
  keep_types: &'static [&'static str],
) -> anyhow::Result<impl Iterator<Item = Value>> {
  Ok(
    NewestFirstEvents::open(events_path, keep_types)?
      .filter(move |event| is_judgment_input(event, keep_types)),
  )
}

fn is_judgment_input(event: &Value, keep_types: &[&str]) -> bool {
  let Some(object) = event.as_object() else { return false };
  match object.get("type") {
    None | Some(Value::Null) => true,
    Some(Value::String(kind)) => keep_types.contains(&kind.as_str()),
    Some(_) => false,
  }
}

#[cfg(test)]
mod tests {
  use super::newest_first_event_iter;

  #[test]
  fn reverse_judgment_walk_yields_the_candidate_event_and_not_the_irrelevant_line() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("events.jsonl");
    let summary =
      r#"{"type":"assistant","message":{"content":[{"type":"text","text":"summary"}]}}"#;
    let irrelevant = format!(r#"{{"type":"tool_result","content":"{}"}}"#, "x".repeat(64 * 1024));
    std::fs::write(&path, format!("{summary}\n{irrelevant}\n")).unwrap();

    let mut events = newest_first_event_iter(&path).unwrap();
    let event = events.next().unwrap();
    assert_eq!(event["type"], "assistant");
    assert!(events.next().is_none());
  }
}

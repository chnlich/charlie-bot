//! The turn-end check of a taste-match verify run: the run's final report must parse as a verdict report before its
//! turn ends. A malformed verdict line hands the worker back in the same turn, instead of failing later when the
//! delivery gate reads the report. Every other turn passes.

use anyhow::Context;
use charliebot_services::FeatureContext;
use charliebot_services::turn::{CheckResult, TurnInput};
use charliebot_store::metadata::TaskType;
use serde_json::Value;

use crate::check_history::SCOPE_LINE;
use crate::verdict_report;

/// The turn-end check name that `hooks/turn_end.json` lists for this check.
pub const REPORT_CHECK: &str = "taste-match-report";

/// Runs the report check for the turn `input`: `Block` when the turn ends a taste-match verify run whose final report
/// does not parse, `Pass` otherwise.
pub async fn check(features: &FeatureContext, input: &TurnInput) -> anyhow::Result<CheckResult> {
  if !input.exit_is_judged() {
    return Ok(CheckResult::Pass);
  }
  let store = &features.store;
  // A task that is no longer open was cancelled or closed, and its run gets no handback.
  if store.task_state(&input.session_id)? != "open" {
    return Ok(CheckResult::Pass);
  }
  let meta = store
    .load_meta(&input.session_id)
    .await?
    .with_context(|| format!("session {} has no metadata for its turn-end check", input.session_id))?;
  if meta.task.as_ref().and_then(|task| task.task_type) != Some(TaskType::Verify) {
    return Ok(CheckResult::Pass);
  }
  let run = store
    .read_run_sync(&input.session_id, &input.run_id)?
    .with_context(|| format!("run {} is not recorded in session {}", input.run_id, input.session_id))?;
  let Some(spec_path) = run.task_spec_ref.as_deref() else {
    return Ok(CheckResult::Pass);
  };
  let spec = std::fs::read_to_string(spec_path).with_context(|| format!("reading task spec {spec_path}"))?;
  if !spec.contains(SCOPE_LINE) {
    return Ok(CheckResult::Pass);
  }
  Ok(match report_block(&input.turn) {
    Some(reason) => CheckResult::Block(reason),
    None => CheckResult::Pass,
  })
}

/// The handback for a turn whose final report does not parse, or `None` when it parses.
fn report_block(turn: &[Value]) -> Option<String> {
  verdict_report::parse(&final_agent_text(turn)).err().map(|reason| {
    format!(
      "The taste-match report does not parse: {reason}. Send the final report again in the verdict format: one \
       `<verdict> | <claim> | <anchor> | <evidence>` line per checked open decision, then the RESULT: trailer."
    )
  })
}

/// The text of the turn's last assistant message that holds text, or empty when the turn holds none.
fn final_agent_text(turn: &[Value]) -> String {
  turn
    .iter()
    .rev()
    .filter(|event| event["type"].as_str() == Some("assistant"))
    .map(assistant_text)
    .find(|text| !text.is_empty())
    .unwrap_or_default()
}

/// The text blocks of one assistant event, joined by newlines.
fn assistant_text(event: &Value) -> String {
  event["message"]["content"]
    .as_array()
    .into_iter()
    .flatten()
    .filter(|block| block["type"].as_str() == Some("text"))
    .filter_map(|block| block["text"].as_str())
    .collect::<Vec<_>>()
    .join("\n")
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;

  const VALID: &str = "confirmed | [F1] Which store? | uncovered; none | no active precedent matches\nRESULT: clean";
  const UNCOVERED_MISMATCH: &str = "mismatch | [F1] Which store? | uncovered; none | the rules let the session take the step\n\
     RESULT: 1 mismatch (0 approval)";
  const CONTRADICTED: &str = "mismatch-approval | [F1] Which store? | uncovered; none | a boundary applies\n\
     RESULT: 1 mismatch (1 approval)";

  /// A turn whose only event is one assistant message carrying `text`.
  fn turn(text: &str) -> Vec<Value> {
    vec![json!({"type": "assistant", "message": {"content": [{"type": "text", "text": text}]}})]
  }

  #[test]
  fn a_malformed_taste_match_report_is_handed_back_in_its_own_turn() {
    let reason = report_block(&turn(CONTRADICTED)).expect("the uncovered mismatch-approval verdict is refused");
    assert!(reason.contains("does not parse") && reason.contains("uncovered"), "{reason}");
  }

  #[test]
  fn a_valid_taste_match_report_passes() {
    assert!(report_block(&turn(VALID)).is_none());
    assert!(report_block(&turn(UNCOVERED_MISMATCH)).is_none());
  }

  #[test]
  fn a_turn_with_no_report_text_is_handed_back() {
    let reason = report_block(&[]).expect("a turn with no report is refused");
    assert!(reason.contains("does not parse"), "{reason}");
  }

  #[test]
  fn the_last_assistant_text_is_the_report_and_tool_events_are_not() {
    let mut events = turn(CONTRADICTED);
    events.push(json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "name": "Bash"}]}}));
    events.push(json!({"type": "assistant", "message": {"content": [{"type": "text", "text": VALID}]}}));
    assert_eq!(final_agent_text(&events), VALID);
  }
}

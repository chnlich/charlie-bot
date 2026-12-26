//! The probe inputs of the cold reads: the draft input, and the settle and Remaining inputs. `cold_read` re-exports them, so callers keep the `cold_read::` paths.

use charliebot_core::text_repr;
use serde_json::Value;

use crate::cold_read_format::ITEM_JSON;
use crate::waiting_block;

/// The header of the SESSION GOAL block: the session's own Goal.
pub const SESSION_GOAL_HEADER: &str = "SESSION GOAL";
/// The whole input for a cold read of a draft card: the draft text, the READER VOCABULARY block, the SHORTHAND RULE
/// block, then the questions.
pub fn draft_probe_input(
  text: &str,
  vocabulary_block: &str,
  rule: &str,
  questions: &str,
) -> String {
  format!("{text}\n\n{vocabulary_block}\n\n{rule}\n\n{questions}")
}

/// The settle probe's whole input: the kept items as JSON, then the turn's record, then the questions
/// (`settle_probe_input`), joined by blank lines.
pub fn settle_probe_input(items: &Value, turn_text: &str, questions: &str) -> String {
  format!("{}\n\n{turn_text}\n\n{questions}", text_repr::json_dumps(items, &ITEM_JSON))
}

/// The Remaining probe's whole input: the prospective list as JSON, the previous list when this set replaced it, the
/// Waiting on you items and the SESSION GOAL when the session has one, then the turn's record, then the questions,
/// joined by blank lines.
pub fn remaining_probe_input(
  remaining: &Value,
  previous: Option<&Value>,
  waiting: &Value,
  turn_text: &str,
  questions: &str,
  goal: Option<&str>,
) -> String {
  format!("{}\n\n{turn_text}\n\n{questions}", remaining_lists(remaining, previous, waiting, goal))
}

/// The Remaining lists one probe input reads: the prospective list as JSON, the last item's line (`none` for an empty
/// list), the previous list when this set replaced it, then the Waiting on you block (`waiting_block::render`) and the
/// SESSION GOAL block when the session has a Goal.
fn remaining_lists(
  remaining: &Value,
  previous: Option<&Value>,
  waiting: &Value,
  goal: Option<&str>,
) -> String {
  let last = match remaining.as_array().and_then(|items| items.last()) {
    Some(item) => text_repr::json_dumps(item, &ITEM_JSON),
    None => "none".to_string(),
  };
  let previous = match previous {
    Some(previous) => {
      format!("\nPrevious remaining: {}", text_repr::json_dumps(previous, &ITEM_JSON))
    }
    None => String::new(),
  };
  let list = text_repr::json_dumps(remaining, &ITEM_JSON);
  let goal = goal.map(|goal| format!("\n\n{SESSION_GOAL_HEADER}\n{goal}")).unwrap_or_default();
  format!("{list}\nLast remaining item: {last}{previous}\n{}{goal}", waiting_block::render(waiting))
}

/// The settle probe's whole input with the Remaining cold read appended, so the turn's one settle probe also asks
/// the Remaining question. `settle_probe_input` alone stays the input while `remaining` needs no read.
#[allow(clippy::too_many_arguments)]
pub fn settle_probe_input_with_remaining(
  items: &Value,
  turn_text: &str,
  remaining: &Value,
  previous: Option<&Value>,
  waiting: &Value,
  questions: &str,
  remaining_questions: &str,
  goal: Option<&str>,
) -> String {
  format!(
    "{}\n\n{}\n\n{remaining_questions}",
    settle_probe_input(items, turn_text, questions),
    remaining_lists(remaining, previous, waiting, goal)
  )
}

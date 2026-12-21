//! The opening sentence of a Devin manager turn. Before its first tool call the model writes one short sentence to
//! the user, so the turn's first text streams while its tools run. The rule rides the turn's system instructions.
//! It applies only to manager turns, because a worker run's output goes to its manager and not to the user.

/// The rule a Devin manager turn's system instructions carry, for each user message the turn receives.
pub const PREAMBLE_RULE: &str = concat!(
  "Before your first tool call for each user message, write one short sentence to the user that says what you will ",
  "check or do. That sentence does not replace your final answer.",
);

/// The system instructions of one Devin launch: the launch's own instructions, with the preamble rule after them on a
/// manager turn. A manager turn without instructions carries the rule alone.
pub fn system_instructions(instructions: Option<String>, manager_turn: bool) -> Option<String> {
  let instructions = instructions.filter(|content| !content.is_empty());
  match (instructions, manager_turn) {
    (Some(content), true) => Some(format!("{content}\n\n{PREAMBLE_RULE}")),
    (None, true) => Some(PREAMBLE_RULE.to_string()),
    (instructions, false) => instructions,
  }
}

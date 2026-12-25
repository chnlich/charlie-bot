//! The Goal text a session's task spec carries: the `## Goal` section of the task text, or the whole text, and the
//! one form every Goal takes.

use crate::metadata::TaskSpec;

/// The heading that opens the Goal section of a task text.
const GOAL_HEADING: &str = "Goal";

/// The most characters a Goal holds.
pub const GOAL_MAX_CHARS: usize = 200;

/// The Goal-form conditions `text` breaks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GoalFormBreaks {
  /// The text contains no non-whitespace characters.
  pub empty: bool,
  /// The text spans several lines.
  pub lines: bool,
  /// The text opens with a Markdown heading.
  pub heading: bool,
  /// The text holds more than [`GOAL_MAX_CHARS`] characters.
  pub length: bool,
}

impl GoalFormBreaks {
  /// Whether the text passes the Goal form.
  pub fn is_empty(&self) -> bool {
    !self.empty && !self.lines && !self.heading && !self.length
  }

  /// Whether the text fails the form for its shape — several lines or a Markdown heading — rather than only its
  /// length.
  pub fn fails_for_shape(&self) -> bool {
    self.lines || self.heading
  }
}

/// Which Goal-form conditions `text` breaks: one line of at most [`GOAL_MAX_CHARS`] characters with no Markdown
/// heading.
pub fn goal_form_breaks(text: &str) -> GoalFormBreaks {
  GoalFormBreaks {
    empty: text.trim().is_empty(),
    lines: text.chars().any(|character| {
      matches!(
        character,
        '\n' | '\r' | '\u{000B}' | '\u{000C}' | '\u{0085}' | '\u{2028}' | '\u{2029}'
      )
    }),
    heading: opens_with_markdown_heading(text),
    length: text.chars().count() > GOAL_MAX_CHARS,
  }
}

/// Why `text` fails the Goal form, naming each failed condition and what to give instead, or `None` when it passes.
pub fn goal_form_error(text: &str) -> Option<String> {
  let breaks = goal_form_breaks(text);
  if breaks.is_empty() {
    return None;
  }
  let mut problems = Vec::new();
  if breaks.empty {
    problems.push("no text".to_string());
  }
  if breaks.lines {
    problems.push("a line break".to_string());
  }
  if breaks.heading {
    problems.push("a Markdown heading".to_string());
  }
  if breaks.length {
    problems.push(format!("{} characters", text.chars().count()));
  }
  Some(format!(
    "the Goal must be one line of at most {GOAL_MAX_CHARS} characters with no Markdown heading; it has {}; \
     give the Goal as one line of at most {GOAL_MAX_CHARS} characters with no Markdown heading",
    problems.join(", ")
  ))
}

/// Whether `text` opens with a Markdown ATX heading: at most three leading spaces, one to six `#`, then a space, a
/// tab or the end of the line. A deeper indent or a leading tab opens a code block instead.
pub fn opens_with_markdown_heading(text: &str) -> bool {
  let mut rest = text;
  for _ in 0..3 {
    let Some(stripped) = rest.strip_prefix(' ') else { break };
    rest = stripped;
  }
  if rest.starts_with(' ') || rest.starts_with('\t') {
    return false;
  }
  let hashes = rest.chars().take_while(|c| *c == '#').count();
  (1..=6).contains(&hashes) && rest[hashes..].chars().next().is_none_or(|c| c == ' ' || c == '\t')
}

/// Whether the spec carries task text: its `goal` field holds the whole task text, and a blank one is no text.
pub fn has_task_text(task: Option<&TaskSpec>) -> bool {
  task.is_some_and(|task| !task.goal.trim().is_empty())
}

/// The Goal of a task spec: the body of its `## Goal` section up to the next `## ` heading, or the whole text when the
/// spec carries no such section. `None` for blank text or an empty section.
pub fn goal_of_task(task: Option<&TaskSpec>) -> Option<String> {
  task.and_then(|task| goal_text(&task.goal))
}

/// Why an agent's manager create fails the Goal contract, or `None` when the task text gives a Goal that passes the
/// Goal form.
pub fn agent_manager_goal_error(task: Option<&TaskSpec>) -> Option<String> {
  const HOW: &str = "give the task text a `## Goal` section whose body is one line of at most 200 characters with no Markdown heading";
  match goal_of_task(task) {
    None => Some(format!("a manager session created by an agent needs a Goal; {HOW}")),
    Some(goal) => goal_form_error(&goal).map(|error| {
      format!("a manager session created by an agent needs a Goal in its task text that passes the Goal form: {error}")
    }),
  }
}

/// The Goal text of a task text: the `## Goal` section's body, or the whole trimmed text when no such heading opens
/// one. `None` for blank text, and for a `## Goal` section with an empty body.
pub fn goal_text(task_text: &str) -> Option<String> {
  let text = task_text.trim();
  if text.is_empty() {
    return None;
  }
  match goal_section(text) {
    Some(section) => {
      let section = section.trim();
      (!section.is_empty()).then(|| section.to_string())
    }
    None => Some(text.to_string()),
  }
}

/// The body of the `## Goal` section: the lines after its heading up to the next `## ` heading.
fn goal_section(text: &str) -> Option<String> {
  let lines: Vec<&str> = text.lines().collect();
  let start = lines.iter().position(|line| {
    line.strip_prefix("## ").is_some_and(|name| name.trim_end() == GOAL_HEADING)
  })?
    + 1;
  let end = lines[start..]
    .iter()
    .position(|line| line.starts_with("## "))
    .map_or(lines.len(), |offset| start + offset);
  Some(lines[start..end].join("\n"))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_goal_section_is_the_text_up_to_the_next_heading() {
    let text = "## Goal\n\nShip the release.\nKeep the API.\n\n## Requester Words\n\n- 「ship it」 (session s, user)\n";
    assert_eq!(goal_text(text).as_deref(), Some("Ship the release.\nKeep the API."));
  }

  #[test]
  fn the_whole_text_is_the_goal_without_a_goal_section() {
    assert_eq!(goal_text("Ship the release.").as_deref(), Some("Ship the release."));
    assert_eq!(
      goal_text("## Requester Words\n\n- 「ship it」 (session s, user)\n").as_deref(),
      Some("## Requester Words\n\n- 「ship it」 (session s, user)")
    );
  }

  #[test]
  fn empty_text_and_an_empty_section_have_no_goal() {
    assert_eq!(goal_text(""), None);
    assert_eq!(goal_text("  \n\t "), None);
    assert_eq!(goal_text("## Goal\n\n## Rest\n\nbody\n"), None);
    assert_eq!(goal_text("## Goal"), None);
  }

  #[test]
  fn a_trailing_space_on_the_heading_still_opens_the_section() {
    assert_eq!(goal_text("## Goal \nship\n").as_deref(), Some("ship"));
  }

  #[test]
  fn has_task_text_reads_the_goal_field() {
    let spec = |goal: &str| TaskSpec { goal: goal.to_string(), ..TaskSpec::default() };
    assert!(has_task_text(Some(&spec("work"))));
    assert!(!has_task_text(Some(&spec("  "))));
    assert!(!has_task_text(None));
  }

  #[test]
  fn the_goal_form_passes_one_line_of_at_most_200_characters() {
    assert_eq!(goal_form_error("Ship the release."), None);
    assert_eq!(goal_form_error(&"界".repeat(GOAL_MAX_CHARS)), None, "the bound counts characters");
    assert!(goal_form_breaks("#tag fixes pass").is_empty(), "a hash inside the line is no heading");
  }

  #[test]
  fn the_goal_form_rejects_empty_text_and_line_breaks() {
    for empty in ["", "   ", "\n"] {
      assert!(goal_form_error(empty).is_some_and(|error| error.contains("no text")), "{empty:?}");
    }
    for multiline in ["one\ntwo", "one\rtwo", "one\u{2028}two"] {
      assert!(
        goal_form_error(multiline).is_some_and(|error| error.contains("line break")),
        "{multiline:?}"
      );
    }
  }

  #[test]
  fn the_goal_form_names_each_failed_condition() {
    let error =
      goal_form_error("## Goal\nShip it.\nKeep it.").expect("a heading and several lines fail");
    assert!(error.contains("line break"), "{error}");
    assert!(error.contains("a Markdown heading"), "{error}");
    assert!(
      goal_form_error(&"x".repeat(GOAL_MAX_CHARS + 1))
        .is_some_and(|e| e.contains("201 characters")),
    );
    let all = goal_form_error(&format!("## Head\n{}", "x".repeat(GOAL_MAX_CHARS + 1)))
      .expect("every condition fails");
    assert!(
      all.contains("line break")
        && all.contains("a Markdown heading")
        && all.contains("209 characters"),
      "{all}"
    );
  }

  #[test]
  fn the_shape_failure_ignores_the_length_condition() {
    let long_line = "x".repeat(GOAL_MAX_CHARS + 1);
    assert!(
      !goal_form_breaks(&long_line).fails_for_shape(),
      "a long one-line goal fails only on length"
    );
    assert!(goal_form_breaks("one\ntwo").fails_for_shape());
    assert!(goal_form_breaks("## Head").fails_for_shape());
    assert!(!goal_form_breaks("    # indented code").heading, "four spaces open a code block");
    assert!(!goal_form_breaks("####### not a heading").heading, "seven hashes are no ATX heading");
  }
}

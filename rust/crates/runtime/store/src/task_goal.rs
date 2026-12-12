//! The Goal text a session's task spec carries: the `## Goal` section of the task text, or the whole text.

use crate::metadata::TaskSpec;

/// The heading that opens the Goal section of a task text.
const GOAL_HEADING: &str = "Goal";

/// Whether the spec carries task text: its `goal` field holds the whole task text, and a blank one is no text.
pub fn has_task_text(task: Option<&TaskSpec>) -> bool {
  task.is_some_and(|task| !task.goal.trim().is_empty())
}

/// The Goal of a task spec: the body of its `## Goal` section up to the next `## ` heading, or the whole text when the
/// spec carries no such section. `None` for blank text or an empty section.
pub fn goal_of_task(task: Option<&TaskSpec>) -> Option<String> {
  task.and_then(|task| goal_text(&task.goal))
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
  let start =
    lines.iter().position(|line| line.strip_prefix("## ").is_some_and(|name| name.trim_end() == GOAL_HEADING))? + 1;
  let end = lines[start..].iter().position(|line| line.starts_with("## ")).map_or(lines.len(), |offset| start + offset);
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
}

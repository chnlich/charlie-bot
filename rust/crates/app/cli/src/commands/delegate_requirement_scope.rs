//! The requirement-scope line of an implement spec that quotes the user for a repository.
//!
//! A repository change that carries a user's requirement writes it into text that every CharlieBot reads. The spec
//! therefore declares the requirement's scope on one line: `instance` when the requirement concerns this CharlieBot,
//! `product` when it concerns how CharlieBot behaves for any user.

use charliebot_cli_common::exit::CliExit;
use charliebot_store::metadata::{TaskType as StoreTaskType, requester_words_heading_line};

use super::delegate_requester_quotes::{RequesterKind, parse_requester_line};
use super::is_next_heading;

/// The prefix of the scope line. Its value is one of `SCOPE_VALUES`.
pub const SCOPE_PREFIX: &str = "Requirement-Scope:";
/// The scope values: `instance` for this CharlieBot, `product` for every CharlieBot.
pub const SCOPE_VALUES: [&str; 2] = ["instance", "product"];

/// Refuse an implement task with a repo whose `## Requester Words` quotes the user, unless the spec carries exactly
/// one scope line with a value from `SCOPE_VALUES`. Other task types, repo-less tasks and specs that quote no user
/// pass.
pub fn validate(task_spec: &str, task_type: &str, repo: Option<&str>) -> Result<(), CliExit> {
  if task_type != StoreTaskType::Implement.as_str() || repo.is_none() || !quotes_user(task_spec) {
    return Ok(());
  }
  let values: Vec<&str> =
    task_spec.lines().filter_map(|line| line.trim().strip_prefix(SCOPE_PREFIX)).map(str::trim).collect();
  match values.as_slice() {
    [value] if SCOPE_VALUES.contains(value) => Ok(()),
    _ => Err(CliExit::usage(format!(
      "task spec quotes the user in ## Requester Words, so an implement task with --repo must carry exactly one \
       line `{SCOPE_PREFIX} instance` or `{SCOPE_PREFIX} product`"
    ))),
  }
}

/// Whether the spec's `## Requester Words` section quotes a user event.
fn quotes_user(task_spec: &str) -> bool {
  let Some(start) = requester_words_heading_line(task_spec) else {
    return false;
  };
  task_spec
    .lines()
    .skip(start + 1)
    .take_while(|line| !is_next_heading(line))
    .filter_map(|line| parse_requester_line(line.trim()))
    .any(|(_, _, kind)| RequesterKind::parse(kind) == Some(RequesterKind::User))
}

#[cfg(test)]
mod tests {
  use super::*;

  const SESSION: &str = "11111111-2222-4333-8444-555555555555";

  /// A repo implement spec whose Requester Words quote one event of `kind`, with `scope_lines` in its Goal.
  fn spec(kind: &str, scope_lines: &str) -> String {
    let requester = format!("- 「keep it short」 (session {SESSION}, {kind})");
    format!("## Goal\n\nRead the rule.\n{scope_lines}\n## Requester Words\n\n{requester}\n\n## Next\n")
  }

  #[test]
  fn a_user_quote_on_a_repo_implement_task_needs_exactly_one_valid_scope_line() {
    let implement = StoreTaskType::Implement.as_str();
    assert!(validate(&spec("user", ""), implement, Some("/repo")).is_err(), "no scope line is refused");
    let unknown = spec("user", "Requirement-Scope: everyone\n");
    assert!(validate(&unknown, implement, Some("/repo")).is_err(), "an unknown scope is refused");
    let two = spec("user", "Requirement-Scope: instance\nRequirement-Scope: product\n");
    assert!(validate(&two, implement, Some("/repo")).is_err(), "two scope lines are refused");
    let instance = spec("user", "Requirement-Scope: instance\n");
    validate(&instance, implement, Some("/repo")).expect("the instance scope is accepted");
    let product = spec("user", "Requirement-Scope: product\n");
    validate(&product, implement, Some("/repo")).expect("the product scope is accepted");
  }

  #[test]
  fn specs_outside_the_covered_case_pass_without_a_scope_line() {
    let implement = StoreTaskType::Implement.as_str();
    validate(&spec("agent", ""), implement, Some("/repo")).expect("an agent quote is not a user requirement");
    validate(&spec("user", ""), StoreTaskType::QuickEdit.as_str(), Some("/repo"))
      .expect("a quick-edit task is outside the check");
    validate(&spec("user", ""), implement, None).expect("a repo-less implement task is outside the check");
    validate("## Goal\n\nRun the job.\n", implement, Some("/repo"))
      .expect("a spec without Requester Words is unaffected");
  }
}

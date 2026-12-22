//! The dispatch refusal of an implement spec whose landing target is an existing pull request.
//!
//! A work run never lands: `charliebot land` refuses the work run of an implement task (`landing_caller`), and the
//! review run lands that task after its clean verdict. An existing pull request has no such review run. Its merge is
//! the merge gate `charliebot land queue pr-merge`, which a quick-edit task's run may call, since `landing_caller`
//! refuses a work run only when its task is an implement task. Dispatch refuses a line whose landing verb directly
//! targets a numbered pull request (`PR #N`, `pull request #N` or `/pull/N`).

use charliebot_store::metadata::TaskType;

/// The route that merges an existing pull request. The refusal names it, and the delegation rules state it.
pub const EXISTING_PR_ROUTE: &str = "charliebot land queue pr-merge";

/// Refuse an implement spec that directly targets a numbered pull request. Every other task type passes: a quick-edit
/// task's run is the route that merges the pull request.
pub fn refuse_existing_pr_landing(spec: &str, task_type: Option<TaskType>) -> Result<(), String> {
  if task_type != Some(TaskType::Implement) {
    return Ok(());
  }
  match spec.lines().find(|line| names_existing_pull_request_target(line)) {
    None => Ok(()),
    Some(line) => Err(format!(
      "task spec line '{}' asks the work run of an implement task to land or merge an existing pull request. Only the \
       review run of an implement task lands; merge the pull request with a quick-edit task whose run calls \
       {EXISTING_PR_ROUTE}",
      line.trim()
    )),
  }
}

/// Whether a line's landing verb directly targets an existing numbered pull request.
fn names_existing_pull_request_target(line: &str) -> bool {
  let text = line.trim_start_matches(|character: char| !character.is_ascii_alphabetic());
  let mut parts = text.splitn(2, char::is_whitespace);
  let verb = parts.next().unwrap_or_default().to_ascii_lowercase();
  if !matches!(verb.as_str(), "land" | "lands" | "merge" | "merges") {
    return false;
  }
  let Some(target) = parts.next() else { return false };
  let target = target
    .trim_start_matches(|character: char| !character.is_ascii_alphanumeric() && character != '/')
    .to_ascii_lowercase();
  if let Some(path) = target
    .split_whitespace()
    .next()
    .map(clean_target_word)
    .and_then(|word| word.rsplit_once("/pull/").map(|(_, number)| number))
  {
    return is_pull_request_path(path);
  }

  let words = target.split_whitespace().map(clean_target_word).collect::<Vec<_>>();
  let mut index = 0;
  while matches!(
    words.get(index).copied(),
    Some("the" | "a" | "an" | "existing" | "own" | "our" | "my" | "its" | "their")
  ) {
    index += 1;
  }
  if matches!(words.get(index).copied(), Some("new" | "newly")) {
    return false;
  }
  match words.get(index).copied() {
    Some("pr") => words.get(index + 1).is_some_and(|number| is_pr_number(number)),
    Some("pull") if words.get(index + 1) == Some(&"request") => {
      words.get(index + 2).is_some_and(|number| is_pr_number(number))
    }
    _ => false,
  }
}

/// Strip punctuation around one word of a landing target.
fn clean_target_word(word: &str) -> &str {
  word.trim_matches(|character: char| {
    matches!(
      character,
      '`' | '"' | '\'' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | '.' | ':' | ';'
    )
  })
}

/// Whether `word` is a pull request number such as `#6338`.
fn is_pr_number(word: &str) -> bool {
  word.strip_prefix('#').is_some_and(|number| {
    !number.is_empty() && number.chars().all(|character| character.is_ascii_digit())
  })
}

/// Whether a pull request path begins with a number and ends at a URL boundary.
fn is_pull_request_path(path: &str) -> bool {
  let number_end = path.find(|character: char| !character.is_ascii_digit()).unwrap_or(path.len());
  if number_end == 0 {
    return false;
  }
  path.get(number_end..).is_none_or(|suffix| {
    suffix.is_empty()
      || suffix
        .chars()
        .next()
        .is_some_and(|character| matches!(character, '/' | '?' | '#' | ')' | '.' | ',' | ';' | ':'))
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  /// The title of a work run that the manager dispatched to land PR #6338 (a real spec, INC-301).
  const LAND_TITLE: &str = "# Land PR #6338 (perf.md: Service Worker / Cache Storage counted-request path)\n\n## Goal\n\
    PR #6338 changes only `dev/improve/perf.md`.\n\n## Required Behavior\n- Land through `charliebot land`.\n";
  /// A goal that opens with a merge of PR #6265 (a real spec, INC-219).
  const MERGE_GOAL: &str =
    "## Goal\nMerge PR #6265 (the status-read history-append fix) into main.\n";
  /// A numbered step that lands a pull request.
  const NUMBERED_STEP: &str = "## Required Behavior\n1. Land PR #6338 through `charliebot land`.\n";
  /// A numbered pull-request URL is the landing target.
  const URL_TARGET: &str = "## Required Behavior\n- Land https://example.test/pull/6338.\n";
  /// A new pull request is the target, while the source pull request is only context.
  const FIX_AND_LAND_NEW_PR: &str =
    "## Required Behavior\n- Land its own new PR after fixing source PR #6338.\n";

  #[test]
  fn an_implement_spec_that_lands_or_merges_a_pull_request_is_refused_with_the_route() {
    for spec in [LAND_TITLE, MERGE_GOAL, NUMBERED_STEP, URL_TARGET] {
      let refusal = refuse_existing_pr_landing(spec, Some(TaskType::Implement))
        .expect_err("a PR landing is refused");
      assert!(refusal.contains(EXISTING_PR_ROUTE), "{refusal}");
    }
  }

  #[test]
  fn the_route_task_types_and_other_lines_pass() {
    assert_eq!(refuse_existing_pr_landing(MERGE_GOAL, Some(TaskType::QuickEdit)), Ok(()));
    assert_eq!(refuse_existing_pr_landing(MERGE_GOAL, None), Ok(()));
    assert_eq!(refuse_existing_pr_landing(FIX_AND_LAND_NEW_PR, Some(TaskType::Implement)), Ok(()));
    let mentions = "## Goal\nMake the land queue refuse draft PRs before merge (PR #6290).\n\
      Follow-up to PR #6303; land the branch on main through charliebot land.\n";
    assert_eq!(refuse_existing_pr_landing(mentions, Some(TaskType::Implement)), Ok(()));
  }
}

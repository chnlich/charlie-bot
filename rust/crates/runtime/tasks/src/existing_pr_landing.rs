//! The dispatch refusal of an implement spec that asks its work run to land an existing pull request.
//!
//! A work run never lands: `charliebot land` refuses the work run of an implement task (`landing_caller`), and the
//! review run lands that task after its clean verdict. An existing pull request has no such review run. Its merge is
//! the merge gate `charliebot land queue pr-merge`, which a quick-edit task's run may call, since `landing_caller`
//! refuses a work run only when its task is an implement task. A spec whose line opens with `land` or `merge` and
//! names a pull request (`PR #N`, `pull request #N` or `/pull/N`) asks the work run to do that merge, so dispatch
//! refuses it and names the route.

use charliebot_store::metadata::TaskType;

/// The route that merges an existing pull request. The refusal names it, and the delegation rules state it.
pub const EXISTING_PR_ROUTE: &str = "charliebot land queue pr-merge";

/// Refuse an implement spec that has a line opening with `land` or `merge` and naming a pull request. Every other task
/// type passes: a quick-edit task's run is the route that merges the pull request.
pub fn refuse_existing_pr_landing(spec: &str, task_type: Option<TaskType>) -> Result<(), String> {
  if task_type != Some(TaskType::Implement) {
    return Ok(());
  }
  match spec.lines().find(|line| opens_with_landing_verb(line) && names_pull_request(line)) {
    None => Ok(()),
    Some(line) => Err(format!(
      "task spec line '{}' asks the work run of an implement task to land or merge an existing pull request. Only the \
       review run of an implement task lands; merge the pull request with a quick-edit task whose run calls \
       {EXISTING_PR_ROUTE}",
      line.trim()
    )),
  }
}

/// Whether a line's first word is an imperative landing verb, after its heading, bullet or list-number marker.
fn opens_with_landing_verb(line: &str) -> bool {
  let text = line.trim_start_matches(|character: char| !character.is_ascii_alphabetic());
  let word = text.split(|character: char| !character.is_ascii_alphabetic()).next().unwrap_or_default();
  matches!(word.to_ascii_lowercase().as_str(), "land" | "lands" | "merge" | "merges")
}

/// Whether a line names a pull request by number: `PR #N`, `pull request #N` or a `/pull/N` URL path.
fn names_pull_request(line: &str) -> bool {
  let lower = line.to_ascii_lowercase();
  ["pr #", "pull request #", "/pull/"].iter().any(|marker| {
    lower
      .match_indices(marker)
      .any(|(at, _)| lower[at + marker.len()..].starts_with(|character: char| character.is_ascii_digit()))
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  /// The title of a work run that the manager dispatched to land PR #6338 (a real spec, INC-301).
  const LAND_TITLE: &str = "# Land PR #6338 (perf.md: Service Worker / Cache Storage counted-request path)\n\n## Goal\n\
    PR #6338 changes only `dev/improve/perf.md`.\n\n## Required Behavior\n- Land through `charliebot land`.\n";
  /// A goal that opens with a merge of PR #6265 (a real spec, INC-219).
  const MERGE_GOAL: &str = "## Goal\nMerge PR #6265 (the status-read history-append fix) into main.\n";
  /// A numbered step that lands a pull request.
  const NUMBERED_STEP: &str = "## Required Behavior\n1. Land PR #6338 through `charliebot land`.\n";

  #[test]
  fn an_implement_spec_that_lands_or_merges_a_pull_request_is_refused_with_the_route() {
    for spec in [LAND_TITLE, MERGE_GOAL, NUMBERED_STEP] {
      let refusal = refuse_existing_pr_landing(spec, Some(TaskType::Implement)).expect_err("a PR landing is refused");
      assert!(refusal.contains(EXISTING_PR_ROUTE), "{refusal}");
    }
  }

  #[test]
  fn the_route_task_types_and_other_lines_pass() {
    assert_eq!(refuse_existing_pr_landing(MERGE_GOAL, Some(TaskType::QuickEdit)), Ok(()));
    assert_eq!(refuse_existing_pr_landing(MERGE_GOAL, None), Ok(()));
    let mentions = "## Goal\nMake the land queue refuse draft PRs before merge (PR #6290).\n\
      Follow-up to PR #6303; land the branch on main through charliebot land.\n";
    assert_eq!(refuse_existing_pr_landing(mentions, Some(TaskType::Implement)), Ok(()));
  }
}

//! Review prompt text: the reviewer's managed rules, the numbered git steps, and the context lines.
//! The event-log reads and reviewer selection stay with the review chain.
//!
//! The stable judgment rules are one constant each, so the managed rules and the numbered steps quote the same text.
//! The volatile steps (the worktree, the branch and the base) render per run, and the launch path keeps them out of
//! the instruction hash.

use std::path::Path;

use anyhow::bail;
use charliebot_core::git::{remote_ref, strip_remote_ref};
use charliebot_store::metadata::TaskSpec;

use crate::delivery_mode::Delivery;

const ROLE_TEXT: &str = "## Code Review\n\
You are reviewing another worker's code changes.\n\
- The repository guide is the repository's `CLAUDE.md` or `AGENTS.md` file and its `.claude/rules/` files.\n\
- The repository guide sets the rules for the repository's code, environment and tests.\n\
- These instructions set the rules for the task lifecycle, git operations and delegation.\n\
- Follow `~/.claude/skills/writing-style/genres/commits-and-prs.md` for commit messages and gated PR title/body.\n\
- When the repository guide conflicts with these instructions, follow these instructions.";

const CHECKLIST_INTRO: &str = "IMPORTANT: Make minimal changes. Approve the worker's diff when it satisfies `## Goal` and \
required behavior; passing checks alone do not make it clean while `## Goal` remains unmet. \
Only fix clear bugs, correctness issues, or scope violations. \
Do not refactor, restyle, or improve code that is functionally correct.\n\n\
The Context section carries the task spec. When the spec has a `## Source Files` section, read every path \
it lists before judging the diff. Apply the spec's `## Reviewer Checklist`. For control-flow or \
state-machine tasks, verify the implementation against `## Required Behavior`; do not rely only \
on tests.\n\n\
The Later Messages section holds each message that the worker received\n\
after the task spec, in claim order.\n\
When a later message changes the task spec, judge the work against the later\n\
message.\n\
When the task spec and a skill disagree, follow the task spec. \
When a spec item contradicts a Coding Principle in these instructions, report the conflict with the item and the \
principle named, and leave the branch unlanded.";

const SCOPE_CHECK: &str = "**Scope check**: Flag any changes NOT serving the task spec's `## Goal` or requested behavior — extra flags, altered defaults,\n   \
new parameters, behavioral changes. Workers must only do what was asked. For charlie-bot changes, reject any diff that \
hardcodes as default behavior for every CharlieBot a natural-language restriction or preference on user replies, \
reports, or external tools (the repo's own English code and docs excepted), or a personal name, account, company \
workflow, timezone, host, or cluster, instead of a neutral-default opt-in setting. \
When a diff adds or uses a setting, a credential or one instance's choice, state what a CharlieBot that has not \
configured it sees, and reject the diff if that CharlieBot gets a row, message, task or rule about it. A generic \
feature that works without configuration passes.";

const DIVERGENT_CHECK: &str = "**Think divergently**: Beyond the diff, consider what could go wrong.\n   \
- Do changed values make sense? Cross-check against existing defaults and conventions.\n   \
- Are there edge cases, regressions, or interactions with other code the worker missed?\n   \
- Would this change surprise someone reading the code for the first time?";

const CORRECTNESS_CHECK: &str = "Check for: correctness, bugs, unintended side effects, missing edge cases.";

const STYLE_CHECK: &str = "Style: Google Style, 2-space indent, 100-col for Rust, 120-col for other code \
  (only flag if egregious — YAPF handles most).";

const FIX_STEP: &str =
  "9. If you find issues, fix them and commit each kept change with a message that follows the commits-and-PRs genre.";

const VERIFY_ONLY_STEP: &str = "9. The work run delivered no commit, so this run only verifies. Check the work run's \
stated blocker or no-change-needed claim against the task spec and the worktree, and report the finding in your \
closing words. Do not write the missing change; make no commit, no push and no landing.";

const COMMIT_STEP: &str = "10. Confirm every change you keep is committed and restore tool-generated files with `git restore <path>`; untracked files stay in place. Leave the task branch where it is: `charliebot land` rebases it onto the base branch by itself.";

const LAND_STEP: &str = "11. This step is the review's delivery, not a skill. On a base other than the repository's default \
branch, `charliebot land` opens no PR and moves only that base. So a spec line that rules out opening or merging a PR \
does not stop this step. When a spec item forbids the landing itself, end the run blocked and name that item. Never \
push the base branch with `git` by hand. `charliebot land` takes a gated PR's title and body from the branch's single \
commit. A branch of several commits lands with an explicit `--title` and `--body` or `--body-file`, both written by \
`~/.claude/skills/writing-style/genres/commits-and-prs.md`. Act on its JSON state: `landed` and `landed-no-ci` complete \
the delivery; `waiting` ends the run, and the wake the command registered carries the landing result. On `ci-failed`, \
each failure in `new_failures` names its check and run link: fix only failures that are the diff's, or rerun the failed \
job when it looks unrelated, then land again. On `ci-not-started` or `ci-timeout`, a check did not start, did not \
finish, or ended with no verdict (skipped, or cancelled again after the landing's own rerun): end the run blocked \
and name the state and check in `error`. \
When `error` says that main's runs have not finished, end the run blocked with that `error`: the owner lands again once \
  they finish. On `rebase-conflict`, the base branch changed a path this branch also changed, and the landing wrote \
  nothing; `error` names the conflicting paths and base commit. That is a fix round of this task: fetch, rebase the task \
  branch onto the base branch's `origin` ref, resolve each named path, check the resolved change against the review \
  checklist, commit, and land again. On `landing-error` whose `error` names a GitHub \
server failure (a 5xx answer, GraphQL's `Something went wrong while executing your query`, a dropped connection, or a \
timeout), the queued command already tried that call again for about ten minutes. The approved head holds no change \
this review must make, so run `charliebot land` again and act on its state; a call that finds the commit on main \
reports `landed`. Any other `landing-error` names its paths in `error`: end the run blocked and name them. On `review-needed` from this run's own `charliebot land`, the head holds a change that this review did not read, such as a fix this run committed or a resolved conflict: end the run and name the state, since the server queues a new independent review of that head. For every other state, end the run blocked and name the \
state.";

const BRANCH_STEP: &str = "11. This step is the review's delivery, not a skill. The task spec's `## Delivery` section \
declares `branch`: `charliebot land` publishes the reviewed task branch, records `approved-not-landed`, and writes \
nothing to the base branch. After a clean verdict, first run each repository landing step that the spec names for \
this review, such as a repository-owned merge script, and then run `charliebot land`. When the spec names no such \
step, leave the base branch untouched and never merge into it. Never push the base branch with `git` by hand. When a \
named landing step fails, or your verdict is not clean and you cannot fix the defect, do not run `charliebot land`; \
end the run blocked and name the failure or defect.";

/// The rule that the overlap block states after its list of open pull requests and base commits (`overlap_context`).
pub const REVIEW_OVERLAP_RULE: &str =
  "When one of them already makes the same fix, report the task as superseded and do not land it.";

/// The reviewer contract's stable rules: the managed instruction block of a review Run (`review_rules_text`).
pub fn review_rules_text() -> String {
  let checklist = format!("## Review Checklist\n{CHECKLIST_INTRO}\n\n");
  let stable_rules = [SCOPE_CHECK, DIVERGENT_CHECK, CORRECTNESS_CHECK, STYLE_CHECK]
    .iter()
    .map(|body| format!("- {body}"))
    .collect::<Vec<_>>()
    .join("\n");
  format!("{ROLE_TEXT}\n\n{checklist}{stable_rules}")
}

/// The review prompt's numbered git steps for one run's branch, worktree and base (`review_numbered_steps`). Steps 9 to
/// 11 depend on `work_commits`, the commit count the review run records: a review of a work run that delivered no
/// commit only verifies, and a review of one that delivered commits fixes, commits and delivers. The delivery step
/// lands on the base, or for a task whose spec declares `branch` runs the repository landing steps the spec names and
/// publishes the task branch (`delivery_mode`).
pub fn review_numbered_steps(
  branch_name: &str,
  wt_path: &str,
  base_branch: &str,
  work_commits: u64,
  delivery: Delivery,
) -> String {
  let published = review_published_branch(base_branch);
  let landing = review_landing_target(base_branch);
  let last_step = if delivery == Delivery::Branch { BRANCH_STEP } else { LAND_STEP };
  let delivery = if work_commits == 0 {
    vec![VERIFY_ONLY_STEP.to_string()]
  } else {
    vec![FIX_STEP.to_string(), COMMIT_STEP.to_string(), last_step.to_string()]
  };
  [
    format!("1. `cd {wt_path}`"),
    format!("2. Fetch the latest base branch: `git fetch origin {published}`"),
    format!("3. Review the changes: `git diff {landing}...{branch_name}`"),
    "4. Verify the changes achieve the task spec's `## Goal` (consulting any optional understanding-page reference only when unclear).".to_string(),
    format!("5. {SCOPE_CHECK}"),
    format!("6. {DIVERGENT_CHECK}"),
    format!("7. {CORRECTNESS_CHECK}"),
    format!("8. {STYLE_CHECK}"),
  ]
  .into_iter()
  .chain(delivery)
  .collect::<Vec<String>>()
  .join("\n")
}

/// The branch name on origin that a run's recorded base names: `origin/<b>` names `<b>` (`review_published_branch`).
pub fn review_published_branch(base_branch: &str) -> &str {
  strip_remote_ref(base_branch).unwrap_or(base_branch)
}

/// The origin ref that step 13's push lands on, which the landing check fetches before judging (`review_landing_target`).
pub fn review_landing_target(base_branch: &str) -> String {
  remote_ref(review_published_branch(base_branch))
}

/// The spec a review judges the work against: the task record's goal. A task with an empty goal has nothing to judge
/// against, so it fails.
pub fn review_spec_text(task: &TaskSpec) -> anyhow::Result<String> {
  if task.goal.trim().is_empty() {
    bail!("review has no task spec: the task record's goal is empty");
  }
  Ok(task.goal.clone())
}

/// The review prompt's context lines: the spec, the later messages when the worker got any, the worker summary when
/// one was extracted, the overlap block when the read found an overlap or failed, and the delegator's hint
/// (`review_context_lines`).
pub fn review_context_lines(
  spec_text: &str,
  later_messages: &str,
  worker_summary: Option<&str>,
  overlap: Option<&str>,
  delegator_hint: &str,
) -> Vec<String> {
  let mut lines = vec![format!("**Task spec:**\n{spec_text}")];
  if !later_messages.is_empty() {
    lines.push(later_messages.to_string());
  }
  if let Some(summary) = worker_summary.filter(|summary| !summary.is_empty()) {
    lines.push(format!("**Worker summary:** {summary}"));
  }
  lines.extend(overlap.map(str::to_string));
  lines.push(format!("**Delegator hint:** {delegator_hint}"));
  lines
}

/// The context line of a review that the server queued for a moved head (`build_review_context`). It names the head this
/// review reads, and says that the `review-needed` record it may find belongs to the earlier review, not to this run.
pub fn queued_moved_head_line(head: &str) -> String {
  format!(
    "**Queued review:** the server queued this review of head `{head}`, because an earlier review's `charliebot land` \
recorded that head as `review-needed`. That record belongs to the earlier review. This run has not landed yet: judge \
the head against the task spec, and after a clean verdict run the delivery step. End the run on `review-needed` only \
when this run's own `charliebot land` returns that state."
  )
}

/// The context footer that sends the reviewer to the run's worker log (`review_log_pointer`).
pub fn review_log_pointer(worker_log_path: &Path) -> String {
  format!(
    "If the summary above is insufficient, read the worker log at `{}`. \
Flag any uncertainty that remains about intent or scope in your verdict instead of reading raw session chat logs.",
    worker_log_path.display()
  )
}

/// The sentence that pins the numbered git steps to this run's worktree (`review_git_venue`).
pub fn review_git_venue(branch_name: &str, wt_path: &str) -> String {
  format!(
    "The work is on branch `{branch_name}` in worktree `{wt_path}`. \
All git operations below run from the worktree."
  )
}

#[cfg(test)]
mod tests {
  use super::*;

  fn numbered_steps(rendered: &str) -> Vec<&str> {
    rendered
      .lines()
      .filter(|line| line.split_once(". ").is_some_and(|(number, _)| number.parse::<usize>().is_ok()))
      .collect()
  }

  #[test]
  fn numbered_steps_end_with_the_fix_commit_and_landing_steps_when_the_work_committed() {
    let rendered = review_numbered_steps("task-1", "/wt", "origin/main", 2, Delivery::Land);
    let steps = numbered_steps(&rendered);
    assert_eq!(steps.len(), 11);
    assert!(steps.iter().enumerate().all(|(index, step)| step.starts_with(&format!("{}.", index + 1))));
    assert_eq!(steps[8], FIX_STEP);
    assert_eq!(steps[9], COMMIT_STEP);
    assert_eq!(steps[10], LAND_STEP);
  }

  #[test]
  fn numbered_steps_end_at_the_verify_step_when_the_work_delivered_no_commit() {
    let rendered = review_numbered_steps("task-1", "/wt", "origin/main", 0, Delivery::Land);
    let steps = numbered_steps(&rendered);
    assert_eq!(steps.len(), 9);
    assert_eq!(steps[8], VERIFY_ONLY_STEP);
    assert!(!steps.contains(&COMMIT_STEP));
    assert!(!steps.contains(&LAND_STEP));
  }

  #[test]
  fn a_branch_delivery_ends_with_the_branch_step_that_runs_the_specs_landing_steps() {
    let rendered = review_numbered_steps("task-1", "/wt", "origin/improve/x", 2, Delivery::Branch);
    let steps = numbered_steps(&rendered);
    assert_eq!(steps.len(), 11);
    assert_eq!(steps[8], FIX_STEP);
    assert_eq!(steps[9], COMMIT_STEP);
    assert_eq!(steps[10], BRANCH_STEP);
    assert!(BRANCH_STEP.contains("approved-not-landed"), "the step names the state that completes the delivery");
    assert!(BRANCH_STEP.contains("writes nothing to the base branch"), "the step says the base does not move");
    assert!(
      BRANCH_STEP.contains(
        "first run each repository landing step that the spec names for this review, such as a repository-owned merge script, and then run `charliebot land`"
      ),
      "the step runs each named landing step before `charliebot land`: {BRANCH_STEP}"
    );
    assert!(
      BRANCH_STEP
        .contains("When the spec names no such step, leave the base branch untouched and never merge into it."),
      "without a named step the base stays untouched and is not merged: {BRANCH_STEP}"
    );
    assert!(
      BRANCH_STEP.contains("Never push the base branch with `git` by hand."),
      "a hand push of the base stays forbidden: {BRANCH_STEP}"
    );
    assert!(
      BRANCH_STEP.contains(
        "When a named landing step fails, or your verdict is not clean and you cannot fix the defect, do not run `charliebot land`; end the run blocked and name the failure or defect."
      ),
      "a failed landing step ends the run blocked without the command: {BRANCH_STEP}"
    );
    assert!(!rendered.contains("landed-no-ci"), "no landing state of a base push is offered: {rendered}");
    let verify = review_numbered_steps("task-1", "/wt", "origin/improve/x", 0, Delivery::Branch);
    assert_eq!(numbered_steps(&verify).last(), Some(&VERIFY_ONLY_STEP));
  }

  #[test]
  fn rendered_review_prompt_never_stashes() {
    let rendered = review_numbered_steps("task-1", "/wt", "origin/main", 1, Delivery::Land) + &review_rules_text();
    assert!(!rendered.to_lowercase().contains("stash"));
  }

  #[test]
  fn landing_step_covers_a_non_default_base_and_a_forbidden_landing() {
    let rendered = review_numbered_steps("task-1", "/wt", "origin/main", 1, Delivery::Land);
    let step = rendered.lines().find(|line| line.starts_with("11. ")).expect("step 11 renders");
    assert!(step.contains("default branch"), "the step names the default branch: {step}");
    assert!(step.contains("opens no PR"), "the step says a non-default base opens no PR: {step}");
    assert!(step.contains("blocked"), "the step sends a forbidden landing to a blocked report: {step}");
    assert!(step.contains("by hand"), "the step forbids a hand push of the base: {step}");
  }
}

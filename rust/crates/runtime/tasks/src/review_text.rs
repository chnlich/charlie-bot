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
use crate::land::MAX_FIX_ROUNDS;

/// The commits-and-PRs genre file in the served tree. A review run has no Skill tool, so its instructions carry this
/// file's text.
pub const COMMITS_GENRE_FILE: &str = "skills/writing-style/genres/commits-and-prs.md";

const ROLE_TEXT: &str = "## Code Review\n\
You are reviewing another worker's code changes.\n\
- The repository guide is the repository's `CLAUDE.md` or `AGENTS.md` file and its `.claude/rules/` files.\n\
- The repository guide sets the rules for the repository's code, environment and tests.\n\
- These instructions set the rules for the task lifecycle, git operations and delegation.\n\
- Follow the commits-and-PRs genre at the end of these instructions for commit messages and gated PR title/body.\n\
- A difference between them follows the guide on the repository's code, environment and tests, and these \
instructions on the task lifecycle, git operations and delegation.";

const CHECKLIST_INTRO: &str = "IMPORTANT: Approve the worker's diff when it satisfies `## Goal` and \
required behavior; passing checks alone do not make it clean while `## Goal` remains unmet. \
Repair only a blocking defect, and report every other finding as the Commit rule below says; a verdict is clean when \
it finds no blocking defect. \
Do not refactor, restyle, or improve code that is functionally correct.\n\n\
The Context section carries the task spec. When the spec has a `## Source Files` section, read every path \
it lists before judging the diff. Apply the spec's `## Reviewer Checklist`. For control-flow or \
state-machine tasks, verify the implementation against `## Required Behavior`; do not rely only \
on tests.\n\n\
When the task repairs something that went wrong, take the recorded cases that `## Acceptance Tests` names, or without \
such a list up to three that the spec's other sections point to. If the spec points to no record, say so in one line and \
go on; do not search the store for one. Open each record and take the change through it step by step, from the \
case's input to what the person sees, counting what each actor on the way must know to act. Write for each case one of: \
gone, still there (name the step that lets it through), cannot be told. A case still there is a blocking defect when \
the spec says the change removes it.\n\n\
The Later Messages section holds each message that the worker received\n\
after the task spec, in claim order.\n\
When a later message changes the task spec, judge the work against the later\n\
message.\n";

const SPEC_PRIORITY: &str = "When the task spec and a skill disagree, follow the task spec. ";

const PRINCIPLE_PRIORITY: &str = "When a spec item contradicts a Coding Principle in these \
instructions, report the conflict with the item and the principle named, and leave the \
branch unlanded.";

/// The one rule on what a repo review run changes. The managed rules and the numbered step 9 quote it, so both give the
/// same rule.
const COMMIT_RULE: &str = "A repo review run commits only to repair a blocking defect, or to resolve a rebase conflict that \
its landing names. \
A blocking defect fails the task's `## Goal` or an acceptance test, or makes behavior worse than the base. \
Every other finding goes into your report and the pull request body, and the reviewed head lands as it is. \
Each commit moves the head, and each moved head costs another independent review.";

/// Where a review run may write and in which form, as the scan guard holds it (`scan_guard/review_write.rs`).
pub const REVIEW_WRITE_RULE: &str = "A review run with an assigned worktree may write only inside that worktree, its \
own run directory, `/tmp`, `/dev/null` and the paths the task spec declares in `## Expected Outputs`. Each write names \
its path literally, with no variable or `$(...)` in it. The variable of a `for` loop over literal words may appear in \
the path: the guard judges the path of each word.";

const SCOPE_CHECK: &str = "**Scope check**: Flag any changes NOT serving the task spec's `## Goal` or requested behavior — extra flags, altered defaults,\n   \
new parameters, behavioral changes. Workers must only do what was asked. For charlie-bot changes, a diff that hardcodes \
as default behavior for every CharlieBot a natural-language restriction or preference on user replies, reports, or \
external tools (the repo's own English code and docs excepted), or a personal name, account, company workflow, \
timezone, host, or cluster, instead of a neutral-default opt-in setting, makes behavior worse than the base. \
When a diff adds or uses a setting, a credential or one instance's choice, state what a CharlieBot that has not \
configured it sees; a diff that gives such a CharlieBot a row, message, task or rule about it makes behavior worse \
than the base. A generic feature that works without configuration passes.";

const DIVERGENT_CHECK: &str = "**Think divergently**: Beyond the diff, consider what could go wrong.\n   \
- Do changed values make sense? Cross-check against existing defaults and conventions.\n   \
- Are there edge cases, regressions, or interactions with other code the worker missed?\n   \
- Would this change surprise someone reading the code for the first time?";

const CORRECTNESS_CHECK: &str =
  "Check for: correctness, bugs, unintended side effects, missing edge cases.";

const STYLE_CHECK: &str = "Style: Google Style, 2-space indent, 100-col for Rust, 120-col for other code \
  (only flag if egregious — YAPF handles most).";

/// The sentence that states the fix rounds a repo review run's chain has left (`fix_rounds_sentence`).
fn fix_rounds_sentence(fix_rounds_left: i64) -> String {
  format!("This chain has {fix_rounds_left} of {MAX_FIX_ROUNDS} fix rounds left")
}

/// Step 9 of a repo review of a work run that delivered commits. The run quotes the commit rule and states the count.
/// With no fix round left, its repair of a blocking defect is the chain's last commit, and that head lands as usual,
/// with no further review.
fn fix_step(commits: ReviewCommits) -> String {
  let count = fix_rounds_sentence(commits.fix_rounds_left);
  let rounds = if commits.fix_rounds_left > 0 {
    "the commits that one run adds to the head use one round together"
  } else {
    "a repair that this run commits is the chain's last, and it lands as usual, with no further review"
  };
  format!(
    "9. {COMMIT_RULE} {count}; {rounds}. Commit each kept repair with a message that follows the commits-and-PRs genre."
  )
}

/// Step 9 of a repo review of a work run that delivered no commit: the run only verifies, and it states the count.
fn verify_only_step(fix_rounds_left: i64) -> String {
  format!(
    "9. The work run delivered no commit, so this run only verifies. Check the work run's stated blocker or \
no-change-needed claim against the task spec and the worktree, and report the finding in your closing words. Do not \
write the missing change; make no commit, no push and no landing. {}.",
    fix_rounds_sentence(fix_rounds_left)
  )
}

const COMMIT_STEP: &str = "10. Confirm every change you keep is committed and restore tool-generated files with `git restore <path>`; untracked files stay in place. Leave the task branch where it is: `charliebot land` rebases it onto the base branch by itself.";

const LAND_STEP: &str = "11. This step is the review's delivery, not a skill. After a clean verdict, call `charliebot land` at once: \
the call waits for and judges main's runs itself. On a base other than the repository's default \
branch, `charliebot land` opens no PR and moves only that base. So a spec line that rules out opening or merging a PR \
does not stop this step. When a spec item forbids the landing itself, end the run blocked and name that item. Never \
push the base branch with `git` by hand. `charliebot land` takes a gated PR's title and body from the branch's single \
commit. A branch of several commits lands with an explicit `--title` and `--body` or `--body-file`, both written by \
the commits-and-PRs genre in your instructions. Act on its JSON state: `landed` and `landed-no-ci` complete \
the delivery; `waiting` ends the run, and the wake the command registered carries the landing result. On `ci-failed`, \
each failure in `new_failures` names its check and run link. A failure that the diff causes is a blocking defect: repair it \
as step 9 allows, then land again; with no fix round left, end the run blocked and name that failure. A failure that \
looks unrelated to the diff: rerun the failed job, then land again. A `pre-land check failed` failure has no run \
link; `error` quotes its output. On `ci-not-started` or `ci-timeout`, a check did not start, did not \
finish, or ended with no verdict (skipped, or cancelled again after the landing's own rerun): end the run blocked \
and name the state and check in `error`. \
When `error` says that main's runs have not finished, end the run blocked with that `error`: the owner lands again once \
  they finish. On `rebase-conflict`, the base branch changed a path this branch also changed, and the landing wrote \
  nothing; `error` names the conflicting paths and base commit. Step 9 allows resolving it as a conflict round \
  of this task, which uses no fix round and gets its own review: fetch, make the resolution, check the \
  resolved change against the review checklist, and land again. The resolution is the task branch \
  rebased onto the base branch's `origin` ref with each named path resolved, or one commit on that \
  rebased branch that changes only the named paths; no other path changes. \
  On `landing-error` whose `error` names a GitHub server failure (a 5xx answer, GraphQL's \
`Something went wrong while executing your query`, a dropped connection, or a timeout), the approved head holds no change \
this review must make: run `charliebot land` again and act on its state; a call that finds the commit on main \
reports `landed`. \
When `error` refuses only the title, the body or a flag of this call, and true text made from files that already exist \
meets the rule, correct it and call `charliebot land` again. When the rule needs a new screenshot, a new demo or a \
changed commit, end the run blocked and name it. \
Any other `landing-error` names its cause in `error`: end the run blocked and name it. On `review-needed` \
from this run's own `charliebot land`, the head holds a change that this review did not read, \
such as a repair this run committed or a resolved conflict: end the run and name the state, since the server queues a \
new review of that head. When `charliebot land` prints a line that starts `landed without a review:`, repeat that \
line in your closing report. For every other state, end the run blocked and name the \
state.";

const BRANCH_STEP: &str = "11. This step is the review's delivery, not a skill. The task spec's `## Delivery` section \
declares `branch`: `charliebot land` publishes the reviewed task branch, records `approved-not-landed`, and writes \
nothing to the base branch. After a clean verdict, first run each repository landing step that the spec names for \
this review, such as a repository-owned merge script, and then run `charliebot land`. When the spec names no such \
step, leave the base branch untouched and never merge into it. Never push the base branch with `git` by hand. When a \
named landing step fails, or your verdict is not clean and you cannot repair the defect, do not run `charliebot land`; \
end the run blocked and name the failure or defect. When `charliebot land` returns `review-needed`, as it can after \
you repaired a defect, end the run and name that state: the server queues a new independent review of the moved head.";

/// The rule that the overlap block states after its list of open pull requests and base commits (`overlap_context`).
pub const REVIEW_OVERLAP_RULE: &str =
  "When one of them already makes the same fix, report the task as superseded and do not land it.";

/// The commit facts that pick a repo review run's steps: the commits its work run delivered, and the fix rounds its
/// chain has left (`land::fix_rounds_left`), which the commit rule's count states.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReviewCommits {
  pub work_commits: u64,
  pub fix_rounds_left: i64,
}

/// The reviewer contract's stable rules: the managed instruction block of a review Run (`review_rules_text`).
/// `commits_genre` is the text of `COMMITS_GENRE_FILE`.
pub fn review_rules_text(commits_genre: &str, model_text: bool) -> String {
  let priority = if model_text {
    format!(
      "For prompt, skill and memory files, {} governs wording and overrides verbatim drafts \
       from the task spec. Check every added or revised rule against its admission and writing \
       criteria, including whether removing the new lines would cause a capable model to miss \
       the requirement. For other skill conflicts, follow the task spec. ",
      crate::model_text::FILE
    )
  } else {
    SPEC_PRIORITY.to_string()
  };
  let checklist =
    format!("## Review Checklist\n{CHECKLIST_INTRO}{priority}{PRINCIPLE_PRIORITY}\n\n");
  let commit_rule = format!("**Commit rule**: {COMMIT_RULE}");
  let write_rule = format!("**Write rule**: {REVIEW_WRITE_RULE}");
  let stable_rules = [
    commit_rule.as_str(),
    write_rule.as_str(),
    SCOPE_CHECK,
    DIVERGENT_CHECK,
    CORRECTNESS_CHECK,
    STYLE_CHECK,
  ]
  .iter()
  .map(|body| format!("- {body}"))
  .collect::<Vec<_>>()
  .join("\n");
  format!("{ROLE_TEXT}\n\n{checklist}{stable_rules}\n\n{}", commits_genre.trim_end())
}

/// The conditions check's contract: the comparison of a finished script-run task's listed test conditions with its
/// scripts, and the first line of its conclusion (`conditions_check_rules_text`). The check has no git step.
pub fn conditions_check_rules_text() -> String {
  "You check a finished script-run task against its spec. Read the spec, the work run's report, and each script \
the report names. Your conclusion begins with one line that is exactly one of `CONDITIONS: all match`, \
`CONDITIONS: mismatch` or `CONDITIONS: unlisted only`. Then write one table row for each line of the spec's \
`## Test Conditions` section, stating what the script does, with its file and line, and whether it matches the \
condition, or `not run` when that step has not run. Use `mismatch` only when a script did something other than what \
a listed condition says, and name each such row under the first line. Use `unlisted only` when no script differs from \
a listed condition and the scripts fix or vary a condition that the section does not list; then list each such \
condition after the table. Use `all match` in every other case. Change no file, commit nothing, rerun no script and \
start no other run."
    .to_string()
}

/// The review prompt's numbered git steps for one run's branch, worktree and base (`review_numbered_steps`). Steps 9 to
/// 11 depend on `commits`: a review of a work run that delivered no commit only verifies, and a review of one that
/// delivered commits fixes, commits and delivers. Step 9 states the fix rounds left in both. The delivery step lands on
/// the base, or for a task whose spec declares `branch` runs the repository landing steps the spec names and publishes
/// the task branch (`delivery_mode`).
pub fn review_numbered_steps(
  branch_name: &str,
  wt_path: &str,
  base_branch: &str,
  commits: ReviewCommits,
  delivery: Delivery,
) -> String {
  let published = review_published_branch(base_branch);
  let landing = review_landing_target(base_branch);
  let last_step = if delivery == Delivery::Branch { BRANCH_STEP } else { LAND_STEP };
  let delivery = if commits.work_commits == 0 {
    vec![verify_only_step(commits.fix_rounds_left)]
  } else {
    vec![fix_step(commits), COMMIT_STEP.to_string(), last_step.to_string()]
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
recorded that head as `review-needed`. That record belongs to the earlier review. This run has \
not landed yet: judge the head against the task spec, and after a clean verdict run the delivery step. End the run on \
`review-needed` only when this run's own `charliebot land` returns that state."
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
      .filter(|line| {
        line.split_once(". ").is_some_and(|(number, _)| number.parse::<usize>().is_ok())
      })
      .collect()
  }

  fn commits(work_commits: u64, fix_rounds_left: i64) -> ReviewCommits {
    ReviewCommits { work_commits, fix_rounds_left }
  }

  #[test]
  fn the_launch_states_the_fix_rounds_left_and_a_last_repair_lands_as_usual() {
    for (left, sentence) in [
      (2, "This chain has 2 of 2 fix rounds left"),
      (1, "This chain has 1 of 2 fix rounds left"),
      (0, "This chain has 0 of 2 fix rounds left"),
    ] {
      let rendered =
        review_numbered_steps("task-1", "/wt", "origin/main", commits(1, left), Delivery::Land);
      assert!(rendered.contains(sentence), "{left} rounds left: {rendered}");
      assert_eq!(
        rendered.matches("fix rounds left").count(),
        1,
        "one count per launch: {rendered}"
      );
    }
    assert!(
      fix_step(commits(1, 0)).contains("lands as usual"),
      "a repair with no round left lands as usual"
    );
    assert!(
      !fix_step(commits(1, 1)).contains("lands as usual"),
      "a review with a round left gets another review"
    );
  }

  #[test]
  fn the_commit_rule_is_quoted_for_every_review() {
    assert!(fix_step(commits(1, 1)).contains(COMMIT_RULE), "a round left quotes the commit rule");
    assert!(
      fix_step(commits(1, 0)).contains(COMMIT_RULE),
      "a repair with no round left is still a repair"
    );
  }

  #[test]
  fn numbered_steps_end_with_the_fix_commit_and_landing_steps_when_the_work_committed() {
    let rendered =
      review_numbered_steps("task-1", "/wt", "origin/main", commits(2, 2), Delivery::Land);
    let steps = numbered_steps(&rendered);
    assert_eq!(steps.len(), 11);
    assert!(
      steps.iter().enumerate().all(|(index, step)| step.starts_with(&format!("{}.", index + 1)))
    );
    assert_eq!(steps[8], fix_step(commits(2, 2)));
    assert_eq!(steps[9], COMMIT_STEP);
    assert_eq!(steps[10], LAND_STEP);
  }

  #[test]
  fn numbered_steps_end_at_the_verify_step_when_the_work_delivered_no_commit() {
    let rendered =
      review_numbered_steps("task-1", "/wt", "origin/main", commits(0, 2), Delivery::Land);
    let steps = numbered_steps(&rendered);
    assert_eq!(steps.len(), 9);
    assert_eq!(steps[8], verify_only_step(2));
    assert!(steps[8].contains("This chain has 2 of 2 fix rounds left"), "{}", steps[8]);
    assert!(!steps.contains(&COMMIT_STEP));
    assert!(!steps.contains(&LAND_STEP));
  }

  #[test]
  fn a_branch_delivery_ends_with_the_branch_step_that_runs_the_specs_landing_steps() {
    let rendered =
      review_numbered_steps("task-1", "/wt", "origin/improve/x", commits(2, 2), Delivery::Branch);
    let steps = numbered_steps(&rendered);
    assert_eq!(steps.len(), 11);
    assert_eq!(steps[8], fix_step(commits(2, 2)));
    assert_eq!(steps[9], COMMIT_STEP);
    assert_eq!(steps[10], BRANCH_STEP);
    assert!(
      BRANCH_STEP.contains("approved-not-landed"),
      "the step names the state that completes the delivery"
    );
    assert!(
      BRANCH_STEP.contains("writes nothing to the base branch"),
      "the step says the base does not move"
    );
    assert!(
      BRANCH_STEP.contains(
        "first run each repository landing step that the spec names for this review, such as a repository-owned merge script, and then run `charliebot land`"
      ),
      "the step runs each named landing step before `charliebot land`: {BRANCH_STEP}"
    );
    assert!(
      BRANCH_STEP.contains(
        "When the spec names no such step, leave the base branch untouched and never merge into it."
      ),
      "without a named step the base stays untouched and is not merged: {BRANCH_STEP}"
    );
    assert!(
      BRANCH_STEP.contains("Never push the base branch with `git` by hand."),
      "a hand push of the base stays forbidden: {BRANCH_STEP}"
    );
    assert!(
      BRANCH_STEP.contains(
        "When a named landing step fails, or your verdict is not clean and you cannot repair the defect, do not run `charliebot land`; end the run blocked and name the failure or defect."
      ),
      "a failed landing step ends the run blocked without the command: {BRANCH_STEP}"
    );
    assert!(
      !rendered.contains("landed-no-ci"),
      "no landing state of a base push is offered: {rendered}"
    );
    let verify =
      review_numbered_steps("task-1", "/wt", "origin/improve/x", commits(0, 2), Delivery::Branch);
    assert_eq!(numbered_steps(&verify).last(), Some(&verify_only_step(2).as_str()));
  }

  #[test]
  fn rendered_review_prompt_never_stashes() {
    let rendered =
      review_numbered_steps("task-1", "/wt", "origin/main", commits(1, 2), Delivery::Land)
        + &review_rules_text("genre", false);
    assert!(!rendered.to_lowercase().contains("stash"));
  }

  #[test]
  fn landing_step_covers_a_non_default_base_and_a_forbidden_landing() {
    let rendered =
      review_numbered_steps("task-1", "/wt", "origin/main", commits(1, 2), Delivery::Land);
    let step = rendered.lines().find(|line| line.starts_with("11. ")).expect("step 11 renders");
    assert!(step.contains("default branch"), "the step names the default branch: {step}");
    assert!(step.contains("opens no PR"), "the step says a non-default base opens no PR: {step}");
    assert!(
      step.contains("blocked"),
      "the step sends a forbidden landing to a blocked report: {step}"
    );
    assert!(step.contains("by hand"), "the step forbids a hand push of the base: {step}");
  }

  #[test]
  fn landing_step_calls_land_at_once_after_a_clean_verdict() {
    let rendered =
      review_numbered_steps("task-1", "/wt", "origin/main", commits(1, 2), Delivery::Land);
    let step = rendered.lines().find(|line| line.starts_with("11. ")).expect("step 11 renders");
    assert!(
      step.contains(
        "After a clean verdict, call `charliebot land` at once: the call waits for and judges main's runs itself."
      ),
      "the delivery step lands at once and leaves the wait on main's runs to the call: {step}"
    );
  }
}

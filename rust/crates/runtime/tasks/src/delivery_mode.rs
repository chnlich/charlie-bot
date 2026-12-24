//! The delivery a task spec declares: whether the review run moves the base branch or publishes the task branch.
//!
//! A repo implement task whose spec declares no delivery lands: the review run's `charliebot land` puts the reviewed
//! work on the base branch, and the task completes only with that landing verified. Where the config sets
//! `github.direct_land_repos` and the repository is not listed, dispatch writes `## Delivery` `- branch` into the spec
//! and refuses `- land` (`direct_landing`). A delegator whose task must leave the base where it
//! is (a candidate on an experiment branch, a merge another step lands, a change that waits for another change)
//! declares it in the spec:
//!
//! ```text
//! ## Delivery
//! - branch
//! ```
//!
//! With `branch`, `charliebot land` pushes the reviewed task branch to origin, records `approved-not-landed` with the
//! commit, and writes nothing to the base. The task then completes with that commit verified on the published task
//! branch, or on the base once a pull request merged it and deleted the branch. The section is part of the spec,
//! so the worker, the reviewer and the server read one statement, and a later message cannot change it.
//! `charliebot delegate` checks the section at dispatch (`validate`); the server reads it through `of_task`, which
//! treats every spec that does not declare `branch` on a repo implement task as a landing.
//!
//! `lands` is the one rule of which task types land. The work run's start resolves the landing base of a landing task
//! (`work_branch::landing_base`) and checks that origin holds it (`require_published_base`), because every landing
//! fetches `origin/<landing base>` before it can publish or land anything. A task branch start is a start point only:
//! its work lands on its owner's base, which the owner's own start judged, so only another base is judged. A task that
//! never lands starts from the requested base and resolves no owner.

use charliebot_core::git::strip_remote_ref;
use charliebot_store::metadata::{TaskSpec, TaskType};

use crate::delivery_mode_merge;

/// The spec heading that declares the delivery.
pub const DELIVERY_HEADING: &str = "Delivery";
/// The declared value of a task whose review run lands on the base branch. A spec without the section means this.
pub const LAND: &str = "land";
/// The declared value of a task whose review run publishes the task branch and leaves the base branch where it is.
pub const BRANCH: &str = "branch";
/// The command a `branch` delivery runs to publish the reviewed branch.
const LAND_COMMAND: &str = "charliebot land";
/// The words that forbid the action named in the sentence they open.
const FORBIDDING_WORDS: [&str; 7] =
  ["do not", "does not", "don't", "doesn't", "never", "must not", "should not"];

/// How an approved repo implement task is delivered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delivery {
  /// The review run lands the work on the base branch.
  Land,
  /// The review run publishes the task branch; the base branch does not move.
  Branch,
}

fn section_format() -> String {
  format!("## {DELIVERY_HEADING} takes one line, `- {LAND}` or `- {BRANCH}`")
}

/// The delivery the spec's `## Delivery` section declares, `None` without the section. A section that appears twice,
/// holds no value, holds several, or holds an unknown one is refused.
pub fn declared(spec: &str) -> Result<Option<Delivery>, String> {
  let heading = format!("## {DELIVERY_HEADING}");
  if spec.lines().filter(|line| line.trim_end() == heading).count() > 1 {
    return Err(section_format());
  }
  let mut lines = spec.lines();
  if !lines.any(|line| line.trim_end() == heading) {
    return Ok(None);
  }
  let values: Vec<&str> = lines
    .take_while(|line| !line.starts_with("## "))
    .map(str::trim)
    .filter(|line| !line.is_empty())
    .collect();
  match values.as_slice() {
    [value] => match value.strip_prefix("- ").map(str::trim) {
      Some(LAND) => Ok(Some(Delivery::Land)),
      Some(BRANCH) => Ok(Some(Delivery::Branch)),
      _ => Err(format!("{}; got '{value}'", section_format())),
    },
    _ => Err(section_format()),
  }
}

/// The dispatch check of a delivery: the section's form, that `branch` sits only on an implement task with a
/// repository, that an implement task's base names a branch, and that a `branch` spec does not forbid the
/// `charliebot land` its review runs. Every other task type has no review run that lands, so `branch` there would
/// promise a delivery that never runs. The review run diffs against and lands on `origin/<base>`, which a commit id
/// never names: a task whose base is a commit id cannot land.
pub fn validate(
  spec: &str,
  task_type: TaskType,
  repo: Option<&str>,
  base_branch: Option<&str>,
) -> Result<(), String> {
  if task_type == TaskType::Implement
    && let Some(base) = base_branch
    && is_commit_id(strip_remote_ref(base).unwrap_or(base))
  {
    return Err(format!(
      "--base-branch {base} names a commit id; an implement task's review run lands on a branch of origin, so name \
       the branch that holds the commit"
    ));
  }
  if declared(spec)? == Some(Delivery::Branch)
    && (task_type != TaskType::Implement || repo.is_none())
  {
    return Err(format!(
      "## {DELIVERY_HEADING} `- {BRANCH}` applies to an implement task with --repo: its review run publishes the task \
       branch; this {} task{} has no review run that delivers a branch",
      task_type.as_str(),
      if repo.is_none() { " without --repo" } else { "" }
    ));
  }
  if declared(spec)? == Some(Delivery::Branch)
    && let Some(line) = forbidding_land_line(spec)
  {
    return Err(format!(
      "## {DELIVERY_HEADING} declares `- {BRANCH}`, which publishes the reviewed branch through `{LAND_COMMAND}`, and \
       this line forbids `{LAND_COMMAND}`: `{line}`. Remove that line; the section stays"
    ));
  }
  if task_type == TaskType::Implement
    && declared(spec)? != Some(Delivery::Branch)
    && let Some(line) = delivery_mode_merge::script_landing_line(spec)
  {
    return Err(format!(
      "the task spec routes landing or merging through a repository merge script, `{line}`, but ## {DELIVERY_HEADING} \
       does not declare `- {BRANCH}`. Add `## {DELIVERY_HEADING}` with `- {BRANCH}` so `charliebot` routes the review \
       run through the repository's own landing script"
    ));
  }
  Ok(())
}

/// The first line of the spec that forbids `charliebot land`: a bullet of `## Out of Scope` that names it, or a
/// sentence that names it after one of `FORBIDDING_WORDS`. A sentence that says it `replaces` an earlier sentence
/// quotes that sentence's rule rather than giving one, so it does not forbid the command.
fn forbidding_land_line(spec: &str) -> Option<&str> {
  let mut in_out_of_scope = false;
  for line in spec.lines() {
    if line.starts_with("## ") {
      in_out_of_scope = line.trim_end() == "## Out of Scope";
      continue;
    }
    if !names_land_command(line) {
      continue;
    }
    let forbidden = in_out_of_scope
      || line.split(". ").any(|sentence| {
        let lowered = sentence.to_lowercase();
        names_land_command(sentence)
          && !lowered.contains("replaces")
          && FORBIDDING_WORDS.iter().any(|word| lowered.contains(word))
      });
    if forbidden {
      return Some(line.trim());
    }
  }
  None
}

/// Whether `text` names the `charliebot land` command: not `charliebot landing`, and not its `--help` usage.
fn names_land_command(text: &str) -> bool {
  text.match_indices(LAND_COMMAND).any(|(at, _)| {
    let rest = &text[at + LAND_COMMAND.len()..];
    !rest.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
      && !rest.starts_with(" --help")
  })
}

/// Whether a task of `task_type` lands its work on a base branch. Only an implement task does: its review run lands
/// the reviewed work with `charliebot land`, or publishes its branch under `- branch`. A quick-edit task keeps its
/// commit on its task branch with no review run, and a script-run, verify or cold-read task makes no landing. A task
/// with no recorded type does not land either.
pub fn lands(task_type: Option<TaskType>) -> bool {
  task_type == Some(TaskType::Implement)
}

/// The start check of a work run: a landing task's landing base must be a branch that origin holds. Its review run's
/// `charliebot land` fetches `origin/<base>` before it publishes or lands anything, so a base that only the local
/// repository holds cannot be delivered, whatever the work does. A task that never lands has no fetch to fail.
pub fn require_published_base(
  task_type: Option<TaskType>,
  base: &str,
  published: bool,
) -> Result<(), String> {
  if lands(task_type) && !published {
    return Err(format!(
      "base branch {base} is not a branch of origin: an implement task's review run lands on origin/{base}, and origin \
       has no such branch to fetch. Publish {base} to origin, or start the task from a branch origin holds"
    ));
  }
  Ok(())
}

/// Whether `name` reads as a commit id: 7 to 64 hex digits, the lengths git prints and accepts.
fn is_commit_id(name: &str) -> bool {
  (7..=64).contains(&name.len()) && name.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The delivery of a stored task. Only a repo implement task whose spec declares `branch` delivers its branch; a spec
/// with a malformed section, which dispatch refuses, lands like a spec without one.
pub fn of_task(task: Option<&TaskSpec>) -> Delivery {
  let Some(task) = task else {
    return Delivery::Land;
  };
  let repo_implement = task.task_type == Some(TaskType::Implement)
    && task.repo_path.as_deref().is_some_and(|repo| !repo.is_empty());
  match declared(&task.goal) {
    Ok(Some(Delivery::Branch)) if repo_implement => Delivery::Branch,
    _ => Delivery::Land,
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn spec(section: &str) -> String {
    format!("## Goal\nShip.\n\n{section}\n## Out of Scope\n- (none)\n")
  }

  fn task(goal: &str, task_type: TaskType, repo: Option<&str>) -> TaskSpec {
    TaskSpec {
      goal: goal.to_string(),
      repo_path: repo.map(str::to_string),
      base_branch: repo.map(|_| "main".to_string()),
      task_type: Some(task_type),
      ..TaskSpec::default()
    }
  }

  #[test]
  fn a_spec_without_the_section_declares_nothing_and_lands() {
    assert_eq!(declared(&spec("")), Ok(None));
    assert_eq!(of_task(Some(&task(&spec(""), TaskType::Implement, Some("/repo")))), Delivery::Land);
    assert_eq!(of_task(None), Delivery::Land);
  }

  #[test]
  fn the_section_declares_land_or_branch() {
    assert_eq!(declared(&spec("## Delivery\n- land\n")), Ok(Some(Delivery::Land)));
    assert_eq!(declared(&spec("## Delivery  \n\n-  branch  \n\n")), Ok(Some(Delivery::Branch)));
  }

  #[test]
  fn a_malformed_section_is_refused_with_the_accepted_form() {
    for section in [
      "## Delivery\n",
      "## Delivery\nbranch\n",
      "## Delivery\n- push\n",
      "## Delivery\n- branch\n- land\n",
      "## Delivery\n- branch\n\n## Delivery\n- branch\n",
    ] {
      let refusal = declared(&spec(section)).expect_err(section);
      assert!(
        refusal.contains("`- land` or `- branch`"),
        "{section:?} names the accepted form: {refusal}"
      );
    }
  }

  #[test]
  fn branch_delivery_is_refused_at_dispatch_outside_a_repo_implement_task() {
    let branch = spec("## Delivery\n- branch\n");
    assert_eq!(validate(&branch, TaskType::Implement, Some("/repo"), Some("improve/x")), Ok(()));
    assert_eq!(validate(&spec("## Delivery\n- land\n"), TaskType::QuickEdit, None, None), Ok(()));
    let quick = validate(&branch, TaskType::QuickEdit, Some("/repo"), Some("main"))
      .expect_err("quick-edit has no review run");
    assert!(quick.contains("this quick-edit task has no review run"), "{quick}");
    let repo_less = validate(&branch, TaskType::Implement, None, None)
      .expect_err("a repo-less task has no branch");
    assert!(repo_less.contains("this implement task without --repo"), "{repo_less}");
    assert!(
      validate(&spec("## Delivery\n- push\n"), TaskType::Implement, Some("/repo"), Some("main"))
        .is_err()
    );
  }

  #[test]
  fn an_implement_base_that_is_a_commit_id_is_refused_at_dispatch() {
    let plain = spec("");
    for base in ["e9ea8e439cd0d504cc5326ed51e32da954965709", "origin/e9ea8e4", "ABCDEF0123"] {
      let refusal =
        validate(&plain, TaskType::Implement, Some("/repo"), Some(base)).expect_err(base);
      assert!(refusal.contains("names a commit id") && refusal.contains(base), "{refusal}");
    }
    for base in [
      "main",
      "origin/dev",
      "improve/CHN-860",
      "charliebot/task-1796349357-57b107d5",
      "cafe",
      "feed-12",
    ] {
      assert_eq!(
        validate(&plain, TaskType::Implement, Some("/repo"), Some(base)),
        Ok(()),
        "{base}"
      );
    }
    // A task that never lands keeps any base it can check out.
    assert_eq!(validate(&plain, TaskType::ScriptRun, Some("/repo"), Some("e9ea8e439cd0")), Ok(()));
  }

  #[test]
  fn only_a_repo_implement_task_that_declares_branch_delivers_its_branch() {
    let branch = spec("## Delivery\n- branch\n");
    assert_eq!(of_task(Some(&task(&branch, TaskType::Implement, Some("/repo")))), Delivery::Branch);
    assert_eq!(of_task(Some(&task(&branch, TaskType::QuickEdit, Some("/repo")))), Delivery::Land);
    assert_eq!(of_task(Some(&task(&branch, TaskType::Implement, None))), Delivery::Land);
    assert_eq!(
      of_task(Some(&task(&spec("## Delivery\n- push\n"), TaskType::Implement, Some("/repo")))),
      Delivery::Land
    );
  }

  #[test]
  fn an_implement_task_on_a_base_origin_lacks_is_refused_before_its_work_starts() {
    // INC-351, INC-464, INC-478: the base was a task branch that only the local repository held, so every review's
    // `charliebot land` failed on its first fetch of `origin/<base>`.
    let base = "charliebot/task-1796754400-b35386f7";
    let refusal = require_published_base(Some(TaskType::Implement), base, false)
      .expect_err("origin lacks the base");
    assert!(refusal.contains(base) && refusal.contains("origin"), "{refusal}");
    assert_eq!(require_published_base(Some(TaskType::Implement), base, true), Ok(()));
    // A task that never lands starts on any base it can check out.
    assert_eq!(require_published_base(Some(TaskType::QuickEdit), base, false), Ok(()));
    assert_eq!(require_published_base(None, base, false), Ok(()));
    // The same rule decides which tasks resolve a landing base at the start.
    assert!(lands(Some(TaskType::Implement)));
    for task_type in [None, Some(TaskType::QuickEdit), Some(TaskType::ScriptRun)] {
      assert!(!lands(task_type), "{task_type:?} never lands");
    }
    assert!(!lands(Some(TaskType::Verify)) && !lands(Some(TaskType::ColdRead)));
  }

  #[test]
  fn a_branch_spec_that_forbids_charliebot_land_is_refused_at_dispatch() {
    // INC-379: a required step forbids the command that publishes the branch.
    let required = spec(
      "## Delivery\n- branch\n\n## Required Behavior\n7. Commit the fix on a task branch. Do not push to \
                         `main`. Do not open a PR. Do not run `charliebot land`.\n",
    );
    // INC-380: an out-of-scope bullet names the command.
    let out_of_scope = "## Goal\nShip.\n\n## Delivery\n- branch\n\n## Out of Scope\n- Pushing to `main`, opening or merging \
                        a PR, and `charliebot land`.\n";
    // A checklist that says the review does not run the command is the same conflict. A line that replaces a quoted
    // sentence of the spec is not a rule and stays accepted (the replay's b952fb59).
    let replaced = spec(
      "## Delivery\n- branch\n\n## Reviewer Checklist\n- This line replaces the first spec's sentence that the review \
       does not run `charliebot land`.\n",
    );
    assert_eq!(validate(&replaced, TaskType::Implement, Some("/repo"), Some("main")), Ok(()));
    let checklist = "## Delivery\n- branch\n\n## Reviewer Checklist\n- The review does not run `charliebot land`.\n";
    let named = [
      (
        required.as_str(),
        "7. Commit the fix on a task branch. Do not push to `main`. Do not open a PR. Do not run `charliebot land`.",
      ),
      (out_of_scope, "- Pushing to `main`, opening or merging a PR, and `charliebot land`."),
      (checklist, "- The review does not run `charliebot land`."),
    ];
    for (text, line) in named {
      let refusal =
        validate(text, TaskType::Implement, Some("/repo"), Some("main")).expect_err(text);
      assert!(refusal.contains("## Delivery declares `- branch`"), "{refusal}");
      assert!(
        refusal.contains(&format!("`{line}`")),
        "the refusal names the forbidding line: {refusal}"
      );
      assert!(refusal.contains("Remove that line"), "{refusal}");
    }
  }

  #[test]
  fn a_branch_spec_that_names_charliebot_land_as_its_route_is_accepted() {
    // INC-352: the spec has the review run publish the branch with `charliebot land`, then merge it. The usage and a
    // `charliebot landing` name are not the command.
    for line in [
      "Verify `charliebot land` publishes the reviewed task branch without writing to `blueberry/main`.",
      "Run `charliebot land` to publish the reviewed branch, then merge with gh.",
      "Do not change the output of `charliebot land --help`, and do not edit `charliebot landing_body.md`.",
    ] {
      let text = spec(&format!("## Delivery\n- branch\n\n## Required Behavior\n1. {line}\n"));
      assert_eq!(
        validate(&text, TaskType::Implement, Some("/repo"), Some("main")),
        Ok(()),
        "{line}"
      );
    }
  }
}

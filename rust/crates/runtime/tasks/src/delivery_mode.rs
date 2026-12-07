//! The delivery a task spec declares: whether the review run moves the base branch or publishes the task branch.
//!
//! A repo implement task lands by default: the review run's `charliebot land` puts the reviewed work on the base
//! branch, and the task completes only with that landing verified. A delegator whose task must leave the base where it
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
//! branch. The section is part of the spec, so the worker, the reviewer and the server read one statement, and a later
//! message cannot change it. `charliebot delegate` checks the section at dispatch (`validate`); the server reads it
//! through `of_task`, which treats every spec that does not declare `branch` on a repo implement task as a landing.

use charliebot_store::metadata::{TaskSpec, TaskType};

/// The spec heading that declares the delivery.
pub const DELIVERY_HEADING: &str = "Delivery";
/// The declared value of a task whose review run lands on the base branch. A spec without the section means this.
pub const LAND: &str = "land";
/// The declared value of a task whose review run publishes the task branch and leaves the base branch where it is.
pub const BRANCH: &str = "branch";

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
  let values: Vec<&str> =
    lines.take_while(|line| !line.starts_with("## ")).map(str::trim).filter(|line| !line.is_empty()).collect();
  match values.as_slice() {
    [value] => match value.strip_prefix("- ").map(str::trim) {
      Some(LAND) => Ok(Some(Delivery::Land)),
      Some(BRANCH) => Ok(Some(Delivery::Branch)),
      _ => Err(format!("{}; got '{value}'", section_format())),
    },
    _ => Err(section_format()),
  }
}

/// The dispatch check of the section: its form, and that `branch` sits only on an implement task with a repository.
/// Every other task type has no review run that lands, so the value would promise a delivery that never runs.
pub fn validate(spec: &str, task_type: TaskType, repo: Option<&str>) -> Result<(), String> {
  if declared(spec)? == Some(Delivery::Branch) && (task_type != TaskType::Implement || repo.is_none()) {
    return Err(format!(
      "## {DELIVERY_HEADING} `- {BRANCH}` applies to an implement task with --repo: its review run publishes the task \
       branch; this {} task{} has no review run that delivers a branch",
      task_type.as_str(),
      if repo.is_none() { " without --repo" } else { "" }
    ));
  }
  Ok(())
}

/// The delivery of a stored task. Only a repo implement task whose spec declares `branch` delivers its branch; a spec
/// with a malformed section, which dispatch refuses, lands like a spec without one.
pub fn of_task(task: Option<&TaskSpec>) -> Delivery {
  let Some(task) = task else {
    return Delivery::Land;
  };
  let repo_implement =
    task.task_type == Some(TaskType::Implement) && task.repo_path.as_deref().is_some_and(|repo| !repo.is_empty());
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
      assert!(refusal.contains("`- land` or `- branch`"), "{section:?} names the accepted form: {refusal}");
    }
  }

  #[test]
  fn branch_delivery_is_refused_at_dispatch_outside_a_repo_implement_task() {
    let branch = spec("## Delivery\n- branch\n");
    assert_eq!(validate(&branch, TaskType::Implement, Some("/repo")), Ok(()));
    assert_eq!(validate(&spec("## Delivery\n- land\n"), TaskType::QuickEdit, None), Ok(()));
    let quick = validate(&branch, TaskType::QuickEdit, Some("/repo")).expect_err("quick-edit has no review run");
    assert!(quick.contains("this quick-edit task has no review run"), "{quick}");
    let repo_less = validate(&branch, TaskType::Implement, None).expect_err("a repo-less task has no branch");
    assert!(repo_less.contains("this implement task without --repo"), "{repo_less}");
    assert!(validate(&spec("## Delivery\n- push\n"), TaskType::Implement, Some("/repo")).is_err());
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
}

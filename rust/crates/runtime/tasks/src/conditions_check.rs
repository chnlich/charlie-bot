//! The conditions check of a finished script-run task: the tasks it applies to, the first lines its conclusion may begin
//! with, and the summary each conclusion gives the work run's completion.
//!
//! The check run's rules say that it changes no file, commits nothing, reruns no script and starts no other run
//! (`RunKind::ConditionsCheck`). In code it has no landing path and no fix round: its end is judged here, never by the
//! review chain.

use charliebot_store::metadata::{TaskSpec, TaskType};
use charliebot_store::run_records::RunRecord;
use charliebot_store::test_conditions;

/// The first lines a conclusion may begin with: the scripts match every listed condition, differ from a listed one, or
/// differ from none and hold an unlisted one.
const VERDICT_LINES: [&str; 3] =
  ["CONDITIONS: all match", "CONDITIONS: mismatch", "CONDITIONS: unlisted only"];
/// The first line of a summary whose check gave no verdict.
pub const NOT_CHECKED: &str = "CONDITIONS: not checked";

/// Whether a task's work run gets a conditions check: a script-run task whose spec lists at least one test condition.
pub fn requires_check(task: Option<&TaskSpec>) -> Result<bool, String> {
  let Some(task) = task.filter(|task| task.task_type == Some(TaskType::ScriptRun)) else {
    return Ok(false);
  };
  Ok(test_conditions::parse(&task.goal)?.is_some_and(|conditions| !conditions.is_empty()))
}

/// Whether a conclusion's first line states one of the three verdicts.
pub fn states_verdict(conclusion: &str) -> bool {
  conclusion.lines().next().is_some_and(|line| VERDICT_LINES.contains(&line.trim()))
}

/// The summary the work run completes with, given its check: every verdict completes the run, and the summary is
/// the check's conclusion — a mismatch's table names the rows that differ. `conclusion` is the conclusion that states a
/// verdict, or the reason the check gave none. The summary says so when `check` ran on the work run's own backend. The
/// completion's own gates still apply: a missing expected output reports the task blocked.
pub fn delivery(
  conclusion: Result<String, String>,
  check: Option<&RunRecord>,
  work_run: &RunRecord,
) -> String {
  let summary = conclusion.unwrap_or_else(|reason| format!("{NOT_CHECKED}\n{reason}"));
  match check.filter(|check| check.backend == work_run.backend) {
    None => summary,
    Some(check) => format!(
      "{summary}\n\nThe check ran on the work run's backend {}: no other backend was selectable.",
      check.backend.as_deref().unwrap_or_default()
    ),
  }
}

#[cfg(test)]
mod tests {
  use charliebot_store::run_records::RunKind;

  use super::*;
  use crate::test_fixtures::run_record;

  #[test]
  fn only_a_script_run_that_lists_a_condition_gets_a_check() {
    const LISTED: &str = "## Test Conditions\n\n- timeout of 30 seconds | own\n";
    for (task_type, goal, expected) in [
      (TaskType::ScriptRun, LISTED, true),
      (TaskType::ScriptRun, "## Test Conditions\n\n- (none)\n", false),
      (TaskType::ScriptRun, "## Goal\n\nRun.\n", false),
      (TaskType::Implement, LISTED, false),
    ] {
      let task =
        TaskSpec { task_type: Some(task_type), goal: goal.to_string(), ..TaskSpec::default() };
      assert_eq!(requires_check(Some(&task)), Ok(expected), "{goal}");
    }
    assert_eq!(requires_check(None), Ok(false));
  }

  #[test]
  fn only_the_first_line_states_a_verdict() {
    for (conclusion, expected) in [
      ("CONDITIONS: all match\n| row |", true),
      ("  CONDITIONS: mismatch  \nrest", true),
      ("CONDITIONS: unlisted only", true),
      ("The scripts look right.\nCONDITIONS: all match", false),
      ("", false),
    ] {
      assert_eq!(states_verdict(conclusion), expected, "{conclusion}");
    }
  }

  #[test]
  fn the_summary_is_the_conclusion_or_the_reason_and_names_a_check_on_the_work_backend() {
    let run = |backend: &str| RunRecord {
      backend: Some(backend.into()),
      ..run_record("task", "run", RunKind::Work)
    };
    let verdict = "CONDITIONS: mismatch\nrow".to_string();
    assert_eq!(delivery(Ok(verdict.clone()), Some(&run("other")), &run("work")), verdict);
    assert_eq!(
      delivery(Err("the check run ended failed".to_string()), None, &run("work")),
      "CONDITIONS: not checked\nthe check run ended failed"
    );
    assert_eq!(
      delivery(Ok(verdict), Some(&run("work")), &run("work")),
      "CONDITIONS: mismatch\nrow\n\nThe check ran on the work run's backend work: no other backend was selectable."
    );
  }
}

//! The conditions check of a finished script-run task: the tasks it applies to, the first lines its conclusion may begin
//! with, and the delivery that each conclusion gives the work run.
//!
//! The check run's rules say that it changes no file, commits nothing, reruns no script and starts no other run
//! (`RunKind::ConditionsCheck`). In code it has no landing path and no fix round: its end is judged here, never by the
//! review chain.

use charliebot_store::metadata::{TaskSpec, TaskType};
use charliebot_store::test_conditions;

/// The first line of a conclusion that every listed condition matches.
pub const ALL_MATCH: &str = "CONDITIONS: all match";
/// The first line of a conclusion whose scripts differ from a listed condition, or whose source does not support one.
pub const MISMATCH: &str = "CONDITIONS: mismatch";
/// The first line of a conclusion whose listed conditions all match and whose scripts hold an unlisted condition.
pub const UNLISTED_ONLY: &str = "CONDITIONS: unlisted only";
/// The first line of a summary whose check gave no verdict.
pub const NOT_CHECKED: &str = "CONDITIONS: not checked";

/// The verdict a conclusion's first line states.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
  AllMatch,
  Mismatch,
  UnlistedOnly,
}

/// What the work run reports once its check has ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Delivery {
  /// The work run completes, with this summary.
  Complete(String),
  /// The work run is blocked, with this summary.
  Blocked(String),
}

/// Whether a task's work run gets a conditions check: a script-run task whose spec lists at least one test condition.
pub fn requires_check(task: Option<&TaskSpec>) -> Result<bool, String> {
  let Some(task) = task else {
    return Ok(false);
  };
  Ok(task.task_type == Some(TaskType::ScriptRun) && test_conditions::lists_conditions(&task.goal)?)
}

/// The verdict that a conclusion's first line states, or `None` when that line states none of the three.
pub fn verdict_of(conclusion: &str) -> Option<Verdict> {
  match conclusion.lines().next()?.trim() {
    ALL_MATCH => Some(Verdict::AllMatch),
    MISMATCH => Some(Verdict::Mismatch),
    UNLISTED_ONLY => Some(Verdict::UnlistedOnly),
    _ => None,
  }
}

/// The work run's delivery given its check. `judgment` is the verdict with the conclusion it came from, or the reason
/// the check gave none. `fallback_note` says the check ran on the work run's backend, when it did.
pub fn delivery(
  judgment: Result<(Verdict, &str), String>,
  fallback_note: Option<&str>,
) -> Delivery {
  let note = fallback_note.map(|note| format!("\n\n{note}")).unwrap_or_default();
  match judgment {
    Ok((Verdict::Mismatch, conclusion)) => Delivery::Blocked(format!("{conclusion}{note}")),
    Ok((_, conclusion)) => Delivery::Complete(format!("{conclusion}{note}")),
    Err(reason) => Delivery::Complete(format!("{NOT_CHECKED}\n{reason}{note}")),
  }
}

#[cfg(test)]
mod tests {
  use charliebot_store::metadata::{TaskSpec, TaskType};

  use super::*;

  fn spec(task_type: TaskType, body: &str) -> TaskSpec {
    TaskSpec { task_type: Some(task_type), goal: body.to_string(), ..TaskSpec::default() }
  }

  const LISTED: &str = "## Test Conditions\n\n- timeout of 30 seconds | own\n";

  #[test]
  fn a_script_run_that_lists_a_condition_gets_a_check() {
    assert_eq!(requires_check(Some(&spec(TaskType::ScriptRun, LISTED))), Ok(true));
  }

  #[test]
  fn none_or_no_section_or_another_task_type_gets_no_check() {
    assert_eq!(
      requires_check(Some(&spec(TaskType::ScriptRun, "## Test Conditions\n\n- (none)\n"))),
      Ok(false)
    );
    assert_eq!(requires_check(Some(&spec(TaskType::ScriptRun, "## Goal\n\nRun.\n"))), Ok(false));
    assert_eq!(requires_check(Some(&spec(TaskType::Implement, LISTED))), Ok(false));
    assert_eq!(requires_check(None), Ok(false));
  }

  #[test]
  fn each_first_line_states_its_verdict() {
    assert_eq!(verdict_of("CONDITIONS: all match\n| row |"), Some(Verdict::AllMatch));
    assert_eq!(verdict_of("  CONDITIONS: mismatch  \nrest"), Some(Verdict::Mismatch));
    assert_eq!(verdict_of("CONDITIONS: unlisted only"), Some(Verdict::UnlistedOnly));
  }

  #[test]
  fn a_first_line_that_names_no_verdict_gives_none() {
    assert_eq!(verdict_of("The scripts look right.\nCONDITIONS: all match"), None);
    assert_eq!(verdict_of(""), None);
  }

  #[test]
  fn a_match_completes_and_a_mismatch_blocks_with_the_conclusion() {
    assert_eq!(
      delivery(Ok((Verdict::AllMatch, "CONDITIONS: all match\nrows")), None),
      Delivery::Complete("CONDITIONS: all match\nrows".to_string())
    );
    assert_eq!(
      delivery(Ok((Verdict::UnlistedOnly, "CONDITIONS: unlisted only\nlist")), None),
      Delivery::Complete("CONDITIONS: unlisted only\nlist".to_string())
    );
    assert_eq!(
      delivery(Ok((Verdict::Mismatch, "CONDITIONS: mismatch\nrow")), None),
      Delivery::Blocked("CONDITIONS: mismatch\nrow".to_string())
    );
  }

  #[test]
  fn a_check_without_a_verdict_completes_the_work_as_not_checked() {
    assert_eq!(
      delivery(Err("the check run ended failed".to_string()), None),
      Delivery::Complete("CONDITIONS: not checked\nthe check run ended failed".to_string())
    );
  }

  #[test]
  fn a_fallback_to_the_work_backend_is_said_in_the_summary() {
    let note = "The check ran on the work run's backend: no other backend was selectable.";
    assert_eq!(
      delivery(Ok((Verdict::AllMatch, "CONDITIONS: all match")), Some(note)),
      Delivery::Complete(format!("CONDITIONS: all match\n\n{note}"))
    );
  }
}

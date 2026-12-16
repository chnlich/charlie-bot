//! The turn-end check of a taste-match verify run: the run's final report must parse as a verdict report before its
//! turn ends. The first malformed report hands the same run back with the parse error, so the run rewrites the report.
//! A report that still does not parse after that rewrite fails the run with the parse error. Every other turn passes.

use anyhow::Context;
use charliebot_services::FeatureContext;
use charliebot_services::turn::{CheckResult, TurnInput};
use charliebot_store::metadata::{SessionMetadata, TaskType};
use charliebot_store::run_records::RUN_EVENTS_NAME;
use charliebot_tasks::review::read_worker_summary_file;
use charliebot_tasks::turn_handbacks;

use crate::check_history::SCOPE_LINE;
use crate::verdict_report;

/// The turn-end check name that `hooks/turn_end.json` lists for this check.
pub const REPORT_CHECK: &str = "taste-match-report";

/// Whether a turn of a session with `meta` gets the report check: the session is a verify task. The registry asks this
/// through `TasteTurn::applies_to_turn`, so the check runs on a verify task's turns only.
pub fn judges(meta: &SessionMetadata) -> bool {
  meta.task.as_ref().and_then(|task| task.task_type) == Some(TaskType::Verify)
}

/// Runs the report check for the turn `input`. It passes every turn except one that ends a taste-match verify run whose
/// final report does not parse; for that turn, `answer` decides between a handback and a failure of the run.
pub async fn check(features: &FeatureContext, input: &TurnInput) -> anyhow::Result<CheckResult> {
  if !input.exit_is_judged() {
    return Ok(CheckResult::Pass);
  }
  let store = &features.store;
  // A task that is no longer open was cancelled or closed, and its run gets no handback.
  if store.task_state(&input.session_id)? != "open" {
    return Ok(CheckResult::Pass);
  }
  let run = store.read_run_sync(&input.session_id, &input.run_id)?.with_context(|| {
    format!("run {} is not recorded in session {}", input.run_id, input.session_id)
  })?;
  let Some(spec_path) = run.task_spec_ref.as_deref() else {
    return Ok(CheckResult::Pass);
  };
  let spec =
    std::fs::read_to_string(spec_path).with_context(|| format!("reading task spec {spec_path}"))?;
  if !spec.contains(SCOPE_LINE) {
    return Ok(CheckResult::Pass);
  }
  // The worker's output is in the run's own events log. The session's log holds the chat turn, not the worker's text.
  let events = store.run_dir(&input.session_id, &input.run_id).join(RUN_EVENTS_NAME);
  let report = if events.is_file() {
    read_worker_summary_file(&events)?.unwrap_or_default()
  } else {
    String::new()
  };
  let handbacks = turn_handbacks::handbacks(store, &input.session_id, &input.run_id, REPORT_CHECK)?;
  Ok(answer(&report, handbacks))
}

/// The check's answer for a run's final `report` when this check has handed the run back `handbacks` times: `Pass` when
/// the report parses, a handback with the parse error the first time, and a failure of the run after that.
fn answer(report: &str, handbacks: usize) -> CheckResult {
  let Err(error) = verdict_report::parse(report) else {
    return CheckResult::Pass;
  };
  if handbacks == 0 {
    CheckResult::Block(format!(
      "The taste-match report does not parse: {error}. Send the final report again. Each checked open decision and \
       each settled line has one verdict line of four `|`-separated fields, in this order: the verdict word alone \
       (`confirmed`, `mismatch`, `mismatch-approval` or `unverifiable`), the claim (which begins with the item's tag), \
       the anchor, and the evidence. Then the RESULT: trailer."
    ))
  } else {
    CheckResult::Fail(format!(
      "The taste-match report still does not parse after its rewrite: {error}."
    ))
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  /// The report of taste check `5eb4f4d1`: its verdict lines are sound, but its verdict words are backticked and its
  /// trailer is a backticked `RESULT` with a full-width colon, so it has no `RESULT:` trailer line.
  const SAMPLE: &str = include_str!("../tests/fixtures/taste_report_5eb4f4d1.md");
  const VALID: &str =
    "confirmed | [F1] Which store? | uncovered; none | no active precedent matches\nRESULT: clean";
  const CONTRADICTED: &str = "mismatch-approval | [F1] Which store? | uncovered; none | a boundary applies\n\
     RESULT: 1 mismatch (1 approval)";
  const UNCOVERED_MISMATCH: &str = "mismatch | [F1] Which store? | uncovered; none | the rules let the session take the step\n\
     RESULT: 1 mismatch (0 approval)";

  #[test]
  fn the_sample_report_is_refused_on_its_first_turn_for_the_missing_trailer() {
    let CheckResult::Block(reason) = answer(SAMPLE, 0) else {
      panic!("the sample report is handed back");
    };
    assert!(reason.contains("no RESULT: trailer line"), "{reason}");
  }

  #[test]
  fn a_report_that_still_fails_after_its_rewrite_fails_the_run_with_the_parse_error() {
    let CheckResult::Fail(reason) = answer(SAMPLE, 1) else {
      panic!("a refusal after a handback fails the run");
    };
    assert!(reason.contains("no RESULT: trailer line"), "{reason}");
  }

  #[test]
  fn a_well_formed_report_passes_on_its_first_turn_and_after_a_handback() {
    assert_eq!(answer(VALID, 0), CheckResult::Pass);
    assert_eq!(answer(VALID, 1), CheckResult::Pass);
    assert_eq!(answer(UNCOVERED_MISMATCH, 0), CheckResult::Pass);
  }

  #[test]
  fn a_contradicted_report_is_handed_back_with_its_reason() {
    let CheckResult::Block(reason) = answer(CONTRADICTED, 0) else {
      panic!("the uncovered mismatch-approval verdict is refused");
    };
    assert!(reason.contains("does not parse") && reason.contains("uncovered"), "{reason}");
  }

  #[test]
  fn a_run_with_no_report_is_handed_back() {
    let CheckResult::Block(reason) = answer("", 0) else {
      panic!("a run with no report is refused");
    };
    assert!(reason.contains("does not parse"), "{reason}");
  }

  /// The saved reports of taste checks 860fae1a, 160e1de6 and 5e075e35, whose first verdict lines are off-form (see
  /// `verdict_report`'s tests). Each parses on its first turn, so the check passes it.
  const SAVED_860FAE1A: &str = include_str!("../tests/fixtures/taste_report_860fae1a.md");
  const SAVED_160E1DE6: &str = include_str!("../tests/fixtures/taste_report_160e1de6.md");
  const SAVED_5E075E35: &str = include_str!("../tests/fixtures/taste_report_5e075e35.md");

  #[test]
  fn the_saved_off_form_reports_pass_on_their_first_turn() {
    for report in [SAVED_860FAE1A, SAVED_160E1DE6, SAVED_5E075E35] {
      assert_eq!(answer(report, 0), CheckResult::Pass);
    }
  }

  #[test]
  fn an_unreadable_first_line_is_handed_back_once_then_fails_the_run() {
    let unreadable = SAVED_160E1DE6.replacen("[F1] confirmed | ", "confirm | ", 1);
    let CheckResult::Block(reason) = answer(&unreadable, 0) else {
      panic!("a first line with a misspelled verdict word is handed back");
    };
    assert!(reason.contains("a non-verdict line appears before the RESULT: trailer"), "{reason}");
    assert!(matches!(answer(&unreadable, 1), CheckResult::Fail(_)));
  }

  #[test]
  fn a_rewrite_with_the_canonical_first_line_passes() {
    let rewritten = SAVED_160E1DE6.replacen("[F1] confirmed | ", "confirmed | ", 1);
    assert_eq!(answer(&rewritten, 1), CheckResult::Pass);
  }
}

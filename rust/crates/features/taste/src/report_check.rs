//! The turn-end check of a taste-match verify run: the run's final report must parse as a verdict report before its
//! turn ends. The first refused report hands the same run back with every fault it holds, each with the rule it breaks,
//! and with the form and allowed verdicts that the parser enforces, so one rewrite can settle them all. A report that
//! still does not parse after that rewrite fails the run with its faults. Every other turn passes. The check judges only
//! a turn that exited 0, a rewrite turn included: a turn with any other exit wrote no new report, so the run ends failed
//! with its own exit code and error.

use anyhow::Context;
use charliebot_services::FeatureContext;
use charliebot_services::turn::{CheckResult, TurnInput};
use charliebot_store::metadata::{SessionMetadata, TaskType};
use charliebot_store::run_conclusion::read_worker_summary_file;
use charliebot_store::run_records::RUN_EVENTS_NAME;
use charliebot_tasks::turn_handbacks;

use crate::check_history::SCOPE_LINE;
use crate::verdict_line;
use crate::verdict_report::{self, Fault};

/// The turn-end check name that `hooks/turn_end.json` lists for this check.
pub const REPORT_CHECK: &str = "taste-match-report";

/// Whether a turn of a session with `meta` gets the report check: the session is a verify task. The registry asks this
/// through `TasteTurn::applies_to_turn`, so the check runs on a verify task's turns only.
pub fn judges(meta: &SessionMetadata) -> bool {
  meta.task.as_ref().and_then(|task| task.task_type) == Some(TaskType::Verify)
}

/// Runs the report check for the turn `input`. It passes every turn except one that exited 0 and ends a taste-match
/// verify run whose final report does not parse; for that turn, `answer` decides between a handback and a failure of the run.
pub async fn check(features: &FeatureContext, input: &TurnInput) -> anyhow::Result<CheckResult> {
  if input.exit_code != 0 {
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
  // The worker's output is in the run's own events log, or in the conclusion kept beside it once that log is gone. The
  // session's log holds the chat turn, not the worker's text.
  let events = store.run_dir(&input.session_id, &input.run_id).join(RUN_EVENTS_NAME);
  let report = read_worker_summary_file(&events)?.unwrap_or_default();
  let handbacks = turn_handbacks::handbacks(store, &input.session_id, &input.run_id, REPORT_CHECK)?;
  Ok(answer(&report, handbacks))
}

/// The check's answer for a run's final `report` when this check has handed the run back `handbacks` times: `Pass` when
/// the report parses, a handback that names every fault the first time, and a failure of the run after that.
fn answer(report: &str, handbacks: usize) -> CheckResult {
  let faults = verdict_report::faults(report);
  if faults.is_empty() {
    return CheckResult::Pass;
  }
  if handbacks == 0 {
    CheckResult::Block(rewrite_request(&faults))
  } else {
    CheckResult::Fail(format!(
      "The taste-match report still does not parse after its rewrite:\n{}",
      fault_list(&faults)
    ))
  }
}

/// The request that hands a refused report back: each fault it holds with the rule that fault breaks, the form that each
/// verdict line and the trailer take, and the table of allowed verdicts.
fn rewrite_request(faults: &[Fault]) -> String {
  format!(
    "The taste-match report does not parse. Fix every fault below in this rewrite, then send the final report again.\n\
     {}\n\
     Each checked open decision and each settled line has one verdict line of four `|`-separated fields, in this order: \
     the verdict word alone, the claim (which begins with the item's tag), the anchor, and the evidence. The anchor holds \
     the item's one decision category, then the matching active `T<id>`s, the bearing active `T<id>`s that the recommended \
     or settled option departs from, and the earlier-answer tags (`A1`), or `none` after the category, as in \
     `uncovered; none`.\n\
     The verdict word is one of the words that this table allows for the item's kind and category:\n\n\
     {}\n\
     The `RESULT:` trailer comes last and counts the verdict lines as written. A line that reads `mismatch` or \
     `mismatch-approval` is a mismatch, and a line that reads `mismatch-approval` is also an approval. The trailer reads \
     `RESULT: clean` only when no line is a mismatch; otherwise it reads `RESULT: N mismatch(es) (K approval)`, with N the \
     mismatch lines and K the approval lines.",
    fault_list(faults),
    allowed_table()
  )
}

/// Each fault as a list item: its message, then the rule it breaks.
fn fault_list(faults: &[Fault]) -> String {
  faults
    .iter()
    .map(|fault| format!("- {}\n  Rule: {}", fault.message, fault.rule))
    .collect::<Vec<String>>()
    .join("\n")
}

/// The table of allowed verdicts, one row for each item kind and category, with the words the parser accepts there.
fn allowed_table() -> String {
  let rows =
    [(false, "open decision"), (true, "settled line")].into_iter().flat_map(|(settled, item)| {
      verdict_report::CATEGORIES.into_iter().map(move |category| {
        let words: Vec<String> = verdict_report::allowed_verdicts(settled, category)
          .iter()
          .map(|verdict| format!("`{}`", verdict_line::word(*verdict)))
          .collect();
        format!("| {item} | {} | {} |", verdict_report::category_name(category), words.join(", "))
      })
    });
  ["| Item | Category | Verdict words |", "| --- | --- | --- |"]
    .into_iter()
    .map(str::to_owned)
    .chain(rows)
    .map(|row| row + "\n")
    .collect()
}

#[cfg(test)]
mod tests {
  use std::collections::{BTreeMap, BTreeSet};
  use std::sync::Arc;

  use charliebot_core::event_types;
  use charliebot_services::{HookError, RuntimeHooks};
  use charliebot_store::metadata::{TaskProfile, TaskSpec};
  use charliebot_store::run_records::{RunKind, RunOutcomeKind};
  use charliebot_tasks::test_support::recovery_support::{
    BACKEND_ID, BACKEND_TYPE, Scripts, Stack, result_script, settle_until, synthetic_run,
    task_spec_markdown,
  };
  use serde_json::{Value, json};

  use super::*;
  use crate::turn_contribution::TasteTurn;
  use crate::verdict_report::Category;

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
    assert!(
      reason.contains("a broken verdict line appears before the RESULT: trailer"),
      "{reason}"
    );
    assert!(matches!(answer(&unreadable, 1), CheckResult::Fail(_)));
  }

  #[test]
  fn a_rewrite_with_the_canonical_first_line_passes() {
    let rewritten = SAVED_160E1DE6.replacen("[F1] confirmed | ", "confirmed | ", 1);
    assert_eq!(answer(&rewritten, 1), CheckResult::Pass);
  }

  /// A report with both faults of the 2026-12-17 refusals: line 1's anchor names no category, and line 2 gives a
  /// settled line the `mismatch-approval` verdict. Its trailer counts the lines as written.
  const TWO_FAULTS: &str = "confirmed | [F1] Which store? stays-with-user | plan_sac-fix-landing_v18.html:212 | a boundary applies\n\
     mismatch-approval | [S4] Which label? | settled-by-taste; T507 | one row matches\n\
     RESULT: 1 mismatch (1 approval)";

  #[test]
  fn a_report_with_two_faults_gets_one_request_that_names_both_lines_and_their_rules() {
    let faults = verdict_report::faults(TWO_FAULTS);
    assert_eq!(faults.len(), 2, "{faults:?}");
    let CheckResult::Block(request) = answer(TWO_FAULTS, 0) else {
      panic!("a refused report is handed back");
    };
    for fault in &faults {
      assert!(request.contains(&fault.message), "{request}");
      assert!(request.contains(&fault.rule), "{request}");
    }
    assert!(request.contains("plan_sac-fix-landing_v18.html:212"), "{request}");
    assert!(request.contains("mismatch-approval | [S4] Which label?"), "{request}");
  }

  #[test]
  fn a_rewrite_that_keeps_a_fault_fails_the_run_with_every_fault() {
    let CheckResult::Fail(reason) = answer(TWO_FAULTS, 1) else {
      panic!("a refusal after a handback fails the run");
    };
    for fault in verdict_report::faults(TWO_FAULTS) {
      assert!(reason.contains(&fault.message), "{reason}");
    }
  }

  #[test]
  fn the_rewrite_request_states_each_category_and_the_verdicts_each_item_allows() {
    let CheckResult::Block(request) = answer(TWO_FAULTS, 0) else {
      panic!("a refused report is handed back");
    };
    assert!(request.contains("The anchor holds the item's one decision category"), "{request}");
    assert!(request.contains("or `none` after the category"), "{request}");
    for category in verdict_report::CATEGORIES {
      assert!(request.contains(verdict_report::category_name(category)), "{request}");
    }
    assert_eq!(table_rows(&request), parser_accepts(), "{request}");
  }

  const TEMPLATE: &str = include_str!("../../../../../skills/file-server/taste_check_spec.md");

  #[test]
  fn the_template_and_the_request_allow_the_verdicts_the_parser_accepts() {
    let accepted = parser_accepts();
    assert_eq!(table_rows(TEMPLATE), accepted, "the template's allowed verdicts");
    assert_eq!(table_rows(&allowed_table()), accepted, "the request's allowed verdicts");
  }

  const VERDICT_WORDS: [&str; 4] = ["confirmed", "mismatch", "mismatch-approval", "unverifiable"];

  /// The verdict words the parser accepts for each item kind and category. Each is read by parsing a one-line report
  /// that holds the word, under the item's kind and category, with the trailer its count needs.
  fn parser_accepts() -> BTreeMap<(String, String), BTreeSet<String>> {
    let mut accepted = BTreeMap::new();
    for (settled, item) in [(false, "open decision"), (true, "settled line")] {
      for category in verdict_report::CATEGORIES {
        let words: BTreeSet<String> = VERDICT_WORDS
          .into_iter()
          .filter(|word| accepted_by_parser(settled, category, word))
          .map(str::to_owned)
          .collect();
        accepted
          .insert((item.to_owned(), verdict_report::category_name(category).to_owned()), words);
      }
    }
    accepted
  }

  fn accepted_by_parser(settled: bool, category: Category, word: &str) -> bool {
    let claim = if settled { "[S1] Which store?" } else { "[F1] Which store?" };
    let trailer = match word {
      "confirmed" => "RESULT: clean",
      "mismatch-approval" => "RESULT: 1 mismatch (1 approval)",
      _ => "RESULT: 1 mismatch (0 approval)",
    };
    let line =
      format!("{word} | {claim} | {}; T1 | a reason", verdict_report::category_name(category));
    verdict_report::parse(&format!("{line}\n{trailer}")).is_ok()
  }

  /// The verdict words of each row of the allowed-verdicts table in `text`, keyed by item kind and category name.
  fn table_rows(text: &str) -> BTreeMap<(String, String), BTreeSet<String>> {
    let mut rows = BTreeMap::new();
    for line in text.lines() {
      let cells: Vec<&str> = line.trim().trim_matches('|').split('|').map(str::trim).collect();
      let [item, category, words] = cells.as_slice() else {
        continue;
      };
      let known_category = verdict_report::CATEGORIES
        .iter()
        .any(|known| verdict_report::category_name(*known) == *category);
      if matches!(*item, "open decision" | "settled line") && known_category {
        let words: BTreeSet<String> =
          words.split(',').map(|word| word.trim().trim_matches('`').to_owned()).collect();
        rows.insert((item.to_string(), category.to_string()), words);
      }
    }
    rows
  }

  /// A report with no `RESULT:` trailer, which the parser refuses.
  const REFUSED: &str =
    "confirmed | [F1] Which store? | uncovered; none | no active precedent matches";

  fn register_report_check(registry: &mut RuntimeHooks) -> Result<(), HookError> {
    registry.turn_contribution("taste", Arc::new(TasteTurn))
  }

  /// A stack whose served hook list names this check, and whose backend runs `scripts` in order.
  async fn checked_stack(scripts: &Scripts) -> anyhow::Result<Stack> {
    let stack = Stack::start_with_package(
      vec![scripts.option(BACKEND_ID, BACKEND_TYPE)],
      vec![BACKEND_ID.to_string()],
      ("tests.report_check", register_report_check),
    )
    .await?;
    stack.write_access_key()?;
    let list = stack.features.services.repo_root.path().join("hooks/turn_end.json");
    std::fs::write(list, json!([REPORT_CHECK]).to_string())?;
    Ok(stack)
  }

  /// The task spec of a taste-match verify run.
  fn taste_spec() -> TaskSpec {
    TaskSpec {
      goal: task_spec_markdown(&format!("Judge the open decisions. {SCOPE_LINE}")),
      task_type: Some(TaskType::Verify),
      ..TaskSpec::default()
    }
  }

  #[tokio::test]
  async fn a_failed_rewrite_turn_passes_the_check_and_a_clean_one_fails_it() -> anyhow::Result<()> {
    let stack = checked_stack(&Scripts::new(Vec::new())).await?;
    let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
    let worker =
      stack.node("w", Some(&manager.id), TaskProfile::Worker, Some(taste_spec())).await?;
    let store = &stack.features.store;
    let mut record = synthetic_run(&worker.id, "run-taste", RunKind::Work);
    record.backend = Some(BACKEND_ID.to_string());
    {
      let guard = store.control_lock().await;
      store.register_run_locked(&guard, &worker.id, record, Some(&taste_spec().goal)).await?;
    }
    let run_dir = store.run_dir(&worker.id, "run-taste");
    std::fs::create_dir_all(&run_dir)?;
    let report = json!({"type": "result", "subtype": "success", "result": REFUSED});
    std::fs::write(run_dir.join(RUN_EVENTS_NAME), format!("{report}\n"))?;
    let handback = json!({
      "type": event_types::TURN_HOOKS,
      "results": [{"name": REPORT_CHECK, "result": "block"}],
      (turn_handbacks::HANDED_BACK_TO): "run-taste",
    });
    store.persist_and_broadcast(&worker.id, handback).await?;
    let mut input = TurnInput {
      session_id: worker.id.clone(),
      run_id: "run-taste".to_string(),
      colleague_read_only: false,
      parent_approved: false,
      exit_code: 1,
      continuation_failed: true,
      status: Value::Null,
      status_checked_at: None,
      status_checks: true,
      last_input_provenance: None,
      turn: Vec::new(),
    };

    assert_eq!(check(&stack.features, &input).await?, CheckResult::Pass);
    input.exit_code = 0;
    input.continuation_failed = false;
    let CheckResult::Fail(reason) = check(&stack.features, &input).await? else {
      panic!("a clean rewrite turn with a refused report fails the run");
    };
    assert!(reason.contains("no RESULT: trailer line"), "{reason}");
    Ok(())
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_rewrite_turn_that_fails_ends_the_run_with_its_own_exit_code_and_error()
  -> anyhow::Result<()> {
    let init = json!({"type": "system", "subtype": "init", "session_id": "native-1"});
    let first = format!("printf '%s\\n' '{init}'; {}", result_script(REFUSED));
    let error = "Agent error: the model ended its turn without a response";
    let failure =
      json!({"type": "result", "subtype": "success", "is_error": true, "result": error});
    let second = format!("printf '%s\\n' '{init}'; printf '%s\\n' '{failure}'; exit 1");
    let scripts = Scripts::new(vec![first, second]);
    let stack = checked_stack(&scripts).await?;
    let manager = stack.node("root", None, TaskProfile::Manager, None).await?;
    let worker =
      stack.node("w", Some(&manager.id), TaskProfile::Worker, Some(taste_spec())).await?;
    stack
      .dispatch
      .admit_input(&worker.id, event_types::USER, "Judge the page.", "user", json!({}))
      .await?;
    let decision = stack.dispatch.dispatch_pending(&worker.id).await?;
    let run_id = decision["run_id"].as_str().context("the dispatch launched a run")?;

    assert_eq!(stack.wait_terminal(&worker.id, run_id).await?, RunOutcomeKind::Failed);
    assert_eq!(scripts.builds().len(), 2, "the refused report is handed back once");
    let run =
      stack.store().read_run_sync(&worker.id, run_id)?.context("the failed run is recorded")?;
    assert_eq!(run.exit_code, Some(1), "{run:?}");
    assert_eq!(run.error.as_deref(), Some(error), "{run:?}");
    settle_until(|| Ok(!stack.child_reports(&manager.id)?.is_empty())).await?;
    let reports = stack.child_reports(&manager.id)?;
    assert_eq!(reports[0]["outcome"], "failed", "{reports:?}");
    Ok(())
  }
}

//! The verdict of a review of a task without a repository. Such a review has no landing to decide with, so its words
//! decide: a `BLOCKED:` first line refuses the work, and a [`CLEAN_LINE`] approves it. This module owns the two forms,
//! the turn-end check that asks a review for a missing one, and the line a close adds when the review never stated one.

use std::path::Path;
use std::sync::Arc;

use anyhow::Context;
use charliebot_services::turn::{CheckResult, TurnContribution, TurnInput};
use charliebot_services::{FeatureContext, HookError, RuntimeHooks};
use charliebot_store::Store;
use charliebot_store::metadata::{SessionMetadata, TaskProfile};
use charliebot_store::run_conclusion::{self, FINDINGS_FILE_NAME, REPORT_FILE_NAME};
use charliebot_store::run_records::{RunKind, RunRecord};
use futures_util::future::BoxFuture;

use crate::worker_blocker;

/// The turn-end check name that `hooks/turn_end.json` lists for this check.
pub const TURN_END_CHECK: &str = "review-verdict";
/// The line that approves the work.
pub const CLEAN_LINE: &str = "VERDICT: clean";
/// The line that a close adds to its report when the review stated no verdict.
pub const MISSING_NOTE: &str =
  "The review stated no verdict: read its conclusion before you treat the work as approved.";

/// The first line that refuses the work, as the review is asked to write it.
pub fn blocked_form() -> String {
  format!("{}: <defect>", worker_blocker::WORD)
}

/// Whether the reviewed work run `work_run` changed host paths directly, so its review decides by its words.
pub fn has_no_repository(work_run: &RunRecord) -> bool {
  work_run.repo_path.as_deref().is_none_or(str::is_empty)
}

/// Whether `run` is a review of a work run without a repository that states no verdict.
pub fn is_missing(store: &Store, session_id: &str, run: &RunRecord) -> anyhow::Result<bool> {
  if run.kind != RunKind::Review {
    return Ok(false);
  }
  let work_run_id = run
    .review_of_run_id
    .as_deref()
    .with_context(|| format!("review run {} names no work run", run.id))?;
  let work_run = store.read_run_sync(session_id, work_run_id)?.with_context(|| {
    format!("review run {} reviews run {work_run_id}, which is not a run of this task", run.id)
  })?;
  Ok(has_no_repository(&work_run) && !is_stated(&store.run_dir(session_id, &run.id))?)
}

/// Whether the conclusion of the run in `run_dir` states a verdict.
fn is_stated(run_dir: &Path) -> anyhow::Result<bool> {
  if worker_blocker::read_report(run_dir)?.is_some() {
    return Ok(true);
  }
  let conclusion = run_conclusion::read_run_conclusion(run_dir)?;
  Ok(conclusion.is_some_and(|text| text.lines().any(is_clean_line)))
}

/// Whether `line` is [`CLEAN_LINE`], under bold, code, heading or quote marks and with or without a full stop.
fn is_clean_line(line: &str) -> bool {
  let bare = line.replace(['*', '`', '_'], "");
  bare.trim_matches(|c: char| c.is_whitespace() || matches!(c, '#' | '>' | '.')) == CLEAN_LINE
}

/// The turn-end block that asks the review in `run_dir` for its verdict.
fn handback_reason(run_dir: &Path) -> String {
  let mut reason = format!(
    "Your final report states no verdict. Write the whole final report again with exactly one verdict, because your \
     last message becomes the conclusion that the manager reads. When a blocking defect stays after your repairs, \
     begin the report with `{}`. Otherwise put the line `{CLEAN_LINE}` in it.",
    blocked_form()
  );
  // A report file in the run directory is read before the last message.
  for name in [REPORT_FILE_NAME, FINDINGS_FILE_NAME] {
    let path = run_dir.join(name);
    if path.is_file() {
      reason.push_str(&format!(" Put the same report in {} too.", path.display()));
    }
  }
  reason
}

/// Registers the verdict check as a turn contribution. The tasks package and the recovery test stack register it here.
pub fn register(hooks: &mut RuntimeHooks) -> Result<(), HookError> {
  hooks.turn_contribution("review_verdict", Arc::new(ReviewVerdictTurn))
}

/// The contribution that answers `review-verdict` for worker sessions, whose runs include their reviews.
pub struct ReviewVerdictTurn;

impl TurnContribution for ReviewVerdictTurn {
  fn applies_to_turn(
    &self,
    _features: &FeatureContext,
    meta: &SessionMetadata,
  ) -> anyhow::Result<bool> {
    Ok(meta.profile == TaskProfile::Worker)
  }

  fn turn_end_check_names(&self) -> &'static [&'static str] {
    &[TURN_END_CHECK]
  }

  fn run_turn_end_check<'a>(
    &'a self,
    name: &'a str,
    features: &'a Arc<FeatureContext>,
    input: &'a TurnInput,
  ) -> BoxFuture<'a, anyhow::Result<CheckResult>> {
    Box::pin(async move {
      match name {
        TURN_END_CHECK => check_verdict(features, input),
        other => {
          anyhow::bail!("the review-verdict contribution answers no turn-end check named {other}")
        }
      }
    })
  }
}

/// Blocks the turn once per run while a review of a task without a repository states no verdict.
fn check_verdict(features: &FeatureContext, input: &TurnInput) -> anyhow::Result<CheckResult> {
  let store = &features.store;
  if !crate::turn_handbacks::may_hand_back(features, input)?
    || crate::turn_handbacks::handbacks(store, &input.session_id, &input.run_id, TURN_END_CHECK)?
      > 0
  {
    return Ok(CheckResult::Pass);
  }
  let run = store.read_run_sync(&input.session_id, &input.run_id)?.with_context(|| {
    format!("run {} is not recorded in session {}", input.run_id, input.session_id)
  })?;
  if is_missing(store, &input.session_id, &run)? {
    Ok(CheckResult::Block(handback_reason(&store.run_dir(&input.session_id, &run.id))))
  } else {
    Ok(CheckResult::Pass)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_clean_verdict_is_read_under_marks_and_not_inside_a_sentence() {
    for line in [CLEAN_LINE, "**VERDICT: clean**", "`VERDICT: clean`", "**VERDICT:** clean."] {
      assert!(is_clean_line(line), "{line}");
    }
    for line in ["Verdict: BLOCKED.", "I cannot give VERDICT: clean", "VERDICT: clean after a fix"]
    {
      assert!(!is_clean_line(line), "{line}");
    }
  }
}

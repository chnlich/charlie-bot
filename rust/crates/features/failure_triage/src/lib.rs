//! `features.failure_triage`: the stateless half of CharlieBot failure triage.
//!
//! A scan reads a time window of failed runs and error-level server log lines, then groups them by signature. It
//! decides no-cause records and archived signatures in code, retrieves candidate LESSONS entries, and judges each
//! remaining signature with one small model one-shot. `charliebot triage scan` prints the window and one verdict per
//! signature, and writes nothing. A `--cron` scan derives its window from the bound session's fires.
//!
//! This half registers no route and no service.

mod collect;
mod entry;
mod example;
mod judge;
mod lessons;
mod missing_log;
mod progress;
mod record_cause;
mod redact;
mod ripgrep;
mod scan;
mod signature;
mod window;

#[cfg(test)]
mod collect_tests;

pub use collect::{CollectedSignature, ScanOptions, Source, collect};
pub use entry::register;
pub use judge::{
  BackendJudge, JUDGE_TIMEOUT, JudgeBackends, JudgeError, JudgeInput, JudgeRunner, Judgement,
  Verdict, evaluate_response, judge_signature, user_prompt,
};
pub use lessons::{CANDIDATE_LIMIT, LESSONS_FILE_NAME, LessonCandidate, LessonIndex};
pub use scan::{JUDGE_CONCURRENCY, NO_CAUSE_FIX_SCOPE, RowVerdict, ScanRow, preflight, scan};
pub use signature::{
  ExtractedCause, NoCauseShape, extract_run_cause, log_signature, normalize, run_signature,
};
pub use window::{Window, cron_window};

#[cfg(test)]
mod tests {
  use charliebot_services::RuntimeHooks;
  use charliebot_services::hooks::Phase;

  use super::*;

  #[test]
  fn register_adds_no_router_and_no_service() {
    let mut registry = RuntimeHooks::new();
    registry.install_package("features.failure_triage", register).expect("the package registers");
    assert!(registry.routers().is_empty());
    assert!(registry.services_in(Phase::Early).is_empty());
    assert!(registry.services_in(Phase::Ready).is_empty());
  }
}

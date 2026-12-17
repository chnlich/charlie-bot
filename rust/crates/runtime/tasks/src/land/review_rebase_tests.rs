//! The fix-round count of a moved head (`review_rebase::move_rounds`). The count caps the reviews of a chain, so a head
//! that keeps moving ends blocked instead of queuing reviews without end.

use super::record::{LandingRecord, MAX_FIX_ROUNDS, STATE_REBASE_CONFLICT, STATE_REVIEW_NEEDED};
use super::review_rebase::move_rounds;

/// A record in `state` that carries `fix_rounds`, and that wrote main when `wrote` is set.
fn record(state: &str, fix_rounds: i64, wrote: bool) -> LandingRecord {
  LandingRecord {
    state: state.to_string(),
    repo: "repo".to_string(),
    base: "origin".to_string(),
    sha: "a".repeat(40),
    pr_url: None,
    checks: Vec::new(),
    head_pushed_at: None,
    ci_passed_at: None,
    pushed_at: wrote.then(|| "2026-12-17T00:00:00Z".to_string()),
    rebase_retries: 0,
    queue_ref: None,
    base_before: None,
    fix_rounds,
    prior_write: None,
    new_failures: None,
    screenshot_check: None,
    error: None,
  }
}

#[test]
fn a_first_moved_head_opens_round_one() {
  assert_eq!(move_rounds(None).expect("the first round is allowed"), (1, None));
}

#[test]
fn a_moved_head_after_a_review_needed_record_opens_the_next_round() {
  let prev = record(STATE_REVIEW_NEEDED, 1, false);
  assert_eq!(move_rounds(Some(&prev)).expect("the second round is allowed"), (2, None));
}

#[test]
fn a_moved_head_past_the_fix_round_limit_is_refused() {
  let prev = record(STATE_REVIEW_NEEDED, MAX_FIX_ROUNDS, false);
  assert!(move_rounds(Some(&prev)).is_err(), "a round past MAX_FIX_ROUNDS is refused");
}

#[test]
fn a_moved_head_that_answers_a_rebase_conflict_opens_no_round_of_its_own() {
  let prev = record(STATE_REBASE_CONFLICT, 1, false);
  assert_eq!(move_rounds(Some(&prev)).expect("the conflict's round is the one counted"), (2, None));
}

#[test]
fn a_moved_head_after_a_write_answers_the_writes_round() {
  let prev = record(STATE_REVIEW_NEEDED, 0, true);
  assert_eq!(move_rounds(Some(&prev)).expect("the write's round is counted once"), (1, Some("a".repeat(40))));
}

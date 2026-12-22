//! The record of a moved head (`review_rebase::moved_head`). The fix-round count caps the reviews of a chain, so a head
//! that keeps moving ends blocked instead of queuing reviews without end; a moved head past that count lands as usual.

use super::record::{
  LandingRecord, MAX_FIX_ROUNDS, STATE_CI_FAILED, STATE_REBASE_CONFLICT, STATE_REVIEW_NEEDED,
  fix_rounds_left,
};
use super::review_rebase::moved_head;

/// A record in `state` that carries `fix_rounds`, and that wrote main when `wrote` is set.
fn record(state: &str, fix_rounds: i64, wrote: bool) -> LandingRecord {
  LandingRecord {
    approved_sha: None,
    state: state.to_string(),
    repo: "repo".to_string(),
    base: "origin".to_string(),
    sha: "a".repeat(40),
    pr_url: None,
    checks: Vec::new(),
    head_pushed_at: None,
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

/// The fix rounds and prior write that a moved head's record carries, or `None` when the head lands as usual past the
/// chain's fix rounds.
fn round(prev: Option<&LandingRecord>, head: &str) -> Option<(i64, Option<String>)> {
  moved_head(prev, head)
    .expect("the chain count reads")
    .map(|moved| (moved.fix_rounds, moved.prior_write))
}

/// A moved head that the review-needed record of a call names.
const MOVED: &str = "d0d0d0";
/// A second moved head, which a change after `MOVED` gives.
const NEWER: &str = "e1e1e1";

/// The `review-needed` record that the first call for the moved head `head` writes: the rounds and prior write that
/// `round` gives that call.
fn recorded_moved_head(head: &str) -> LandingRecord {
  let (fix_rounds, prior_write) = round(None, head).expect("the first call opens a round");
  LandingRecord {
    sha: head.to_string(),
    fix_rounds,
    prior_write,
    ..record(STATE_REVIEW_NEEDED, 0, false)
  }
}

#[test]
fn a_first_moved_head_opens_round_one() {
  assert_eq!(round(None, MOVED), Some((1, None)));
}

#[test]
fn a_repeat_call_on_the_same_moved_head_keeps_the_round_it_opened() {
  let recorded = recorded_moved_head(MOVED);
  assert_eq!(round(Some(&recorded), MOVED), Some((1, None)));
  assert_eq!(round(Some(&recorded), NEWER), Some((2, None)));
}

#[test]
fn a_repeat_call_on_the_head_of_a_failed_check_keeps_the_round_it_opened() {
  let prev = LandingRecord { sha: MOVED.to_string(), ..record(STATE_CI_FAILED, 1, false) };
  assert_eq!(round(Some(&prev), MOVED), Some((1, None)));
  assert_eq!(round(Some(&prev), NEWER), Some((2, None)));
}

#[test]
fn a_moved_head_after_a_review_needed_record_opens_the_next_round() {
  let prev = record(STATE_REVIEW_NEEDED, 1, false);
  assert_eq!(round(Some(&prev), MOVED), Some((2, None)));
}

#[test]
fn a_moved_head_past_the_fix_round_limit_lands_as_usual() {
  let prev = record(STATE_REVIEW_NEEDED, MAX_FIX_ROUNDS, false);
  assert_eq!(round(Some(&prev), MOVED), None, "a repair past the last round needs no review");
}

#[test]
fn a_moved_head_that_answers_a_rebase_conflict_opens_no_round_of_its_own() {
  let prev = record(STATE_REBASE_CONFLICT, 1, false);
  assert_eq!(round(Some(&prev), MOVED), Some((2, None)));
}

#[test]
fn a_moved_head_opens_a_review_exactly_while_the_launch_states_a_fix_round_left() {
  assert_eq!(fix_rounds_left(None), MAX_FIX_ROUNDS);
  for fix_rounds in 0..=MAX_FIX_ROUNDS {
    let prev = record(STATE_REVIEW_NEEDED, fix_rounds, false);
    let left = fix_rounds_left(Some(&prev));
    assert_eq!(left, MAX_FIX_ROUNDS - fix_rounds, "a record at {fix_rounds} rounds leaves {left}");
    assert_eq!(
      round(Some(&prev), MOVED).is_some(),
      left >= 1,
      "the refusal follows the rounds left: {left}"
    );
  }
}

#[test]
fn a_moved_head_after_a_write_answers_the_writes_round() {
  let prev = record(STATE_REVIEW_NEEDED, 0, true);
  assert_eq!(round(Some(&prev), MOVED), Some((1, Some("a".repeat(40)))));
}

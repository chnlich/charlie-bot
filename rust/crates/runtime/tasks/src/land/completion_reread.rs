//! The one-shot re-read of a landing's CI on a commit that main holds: the completion of a review run
//! (`settle_completed`), a repeated `land` call (`read_back`), and each wake that a re-read armed (`wake_reread`).
//!
//! The re-read reads the commit's checks again, by the landing's own rule (`post_merge::read_verdict`). Checks that now
//! concluded green land the record; a new failure makes it `ci-failed`. A check that still runs, or has no run yet,
//! keeps the record `waiting`, with one wake that reads the commit again (`rate_reread::arm_reread`), so the completion
//! sends no "not delivered" report while CI runs. The bounds count wall time from the push, not the counted seconds of
//! the watch. A required check with no run past the not-started bound (`ci_gate::NOT_STARTED_SECS`) ends the record
//! `ci-not-started`, with no wake. The wait ends at the landing's wake bound (`LANDING_WAKE_MAX_WAIT_SECS`). Past it
//! the record is `ci-timeout`, with no wake. A wake holds no process: each read ends in its record, so the `timeout`
//! that bounds a queued command never cuts a wait short.

use anyhow::Context;
use time::OffsetDateTime;

use super::ci_gate::{self, ObservedRun};
use super::expectation::expectation_at;
use super::post_merge::{self, Read};
use super::rate_reread;
use super::record::{LandingRecord, STATE_CI_NOT_STARTED, STATE_CI_TIMEOUT, STATE_WAITING};
use super::shared::{LandRemote, TaskLanding};
use super::watch_clock::{self, RateLimited};
use crate::land_queue::LANDING_WAKE_MAX_WAIT_SECS;
use crate::review_text;

/// The wait, in seconds, before a check that still runs is read again at completion.
pub(crate) const PENDING_REREAD_SECS: i64 = 300;

/// Whether the completion re-reads `record`: a CI state that its watch ended, on a commit that main holds.
pub(crate) fn applies(record: &LandingRecord) -> bool {
  matches!(record.state.as_str(), STATE_CI_NOT_STARTED | STATE_CI_TIMEOUT) && record.pushed_at.is_some()
}

/// The record that the completion's read of `record` leaves, for a commit that main holds. `from_wake` names the caller
/// that runs inside the record's queued command (`standing::wake_reread`), which registers the next re-read itself.
pub(crate) async fn read<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  record: LandingRecord,
  from_wake: bool,
) -> anyhow::Result<LandingRecord> {
  match post_merge::read_verdict(remote, ctx, &record).await {
    Ok(Read::Judged { verdict, head, testers }) => Ok(post_merge::judged_record(record, &head, &testers, &verdict)),
    Ok(Read::Pending { detail, head }) => hold_pending(ctx, record, &detail, &head, from_wake).await,
    Err(error) => match error.downcast_ref::<RateLimited>() {
      Some(limited) => Ok(rate_reread::hold(ctx, record, limited, from_wake).await?.record),
      None => Ok(post_merge::errored(record, &error)),
    },
  }
}

/// Keeps `record` waiting for the checks that still run or have no run yet, with one wake. A required check with no run
/// past the not-started bound ends the record `ci-not-started`, and a check still running past the wake bound ends it
/// `ci-timeout`; neither gets a wake.
async fn hold_pending(
  ctx: &TaskLanding,
  record: LandingRecord,
  detail: &str,
  head: &[ObservedRun],
  from_wake: bool,
) -> anyhow::Result<LandingRecord> {
  let expectation = expectation_at(ctx, &record.sha).await?;
  let pushed_at = record.pushed_at.as_deref().context("the record names no push time")?;
  let elapsed = (OffsetDateTime::now_utc() - watch_clock::parse_time(pushed_at)?).whole_seconds();
  if !expectation.missing(head).is_empty() && elapsed > ci_gate::NOT_STARTED_SECS {
    return Ok(post_merge::with_checks(record, STATE_CI_NOT_STARTED, head));
  }
  if elapsed > LANDING_WAKE_MAX_WAIT_SECS {
    return Ok(LandingRecord {
      error: Some(detail.to_string()),
      ..post_merge::with_checks(record, STATE_CI_TIMEOUT, head)
    });
  }
  let mut wait = PENDING_REREAD_SECS;
  if !expectation.missing(head).is_empty() {
    // A missing check ends the record at the not-started bound, so the wake reads it at that bound.
    wait = wait.min(ci_gate::NOT_STARTED_SECS - elapsed + 1);
  }
  rate_reread::arm_reread(&ctx.queue_owner(), &record.sha, wait, from_wake).await?;
  let target = review_text::review_landing_target(&ctx.base_branch);
  let note =
    format!("{} is on {target}, and its CI is still running ({detail}); the landing reads it again then", record.sha);
  Ok(LandingRecord { state: STATE_WAITING.to_string(), error: Some(note), queue_ref: None, ..record })
}

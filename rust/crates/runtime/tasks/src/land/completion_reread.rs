//! The one-shot re-read of a landing's CI on a commit that main holds: the completion of a review run
//! (`settle_completed`), a repeated `land` call (`read_back`), and each wake that a re-read armed (`wake_reread`).
//!
//! The re-read reads the commit's checks again, by the landing's own rule (`post_merge::read_verdict`). Checks that now
//! concluded green land the record; a new failure makes it `ci-failed`. A check that still runs, or has no run yet,
//! keeps the record `waiting`, with one wake that reads the commit again (`rate_reread::arm_reread`), so the completion
//! sends no "not delivered" report while CI runs. The bounds are the watch's, on the same counted seconds
//! (`watch_clock`): a required check with no run past `NOT_STARTED_SECS` ends the record `ci-not-started`, with no
//! wake, and a check still unconcluded past `TIMEOUT_SECS` ends it `ci-timeout`, with no wake. A check that waits for
//! a runner leaves its queue time out, as the watch does, and a check queued past `QUEUE_WAIT` ends the record
//! `ci-timeout`. The re-read's clock starts with no rate-limit waits, as a restarted watch's does. A wake holds no
//! process: each read ends in its record, so the `timeout` that bounds a queued command never cuts a wait short.

use anyhow::Context;

use super::ci_gate::{Expectation, NOT_STARTED_SECS, ObservedRun, TIMEOUT_SECS};
use super::expectation::{expectation_at, has_required_checks};
use super::post_merge::{self, Read};
use super::rate_reread;
use super::record::{LandingRecord, STATE_CI_NOT_STARTED, STATE_CI_TIMEOUT, STATE_WAITING};
use super::shared::{LandRemote, TaskLanding};
use super::watch_clock::{QueueExpired, RateLimited, WatchClock};
use crate::land_queue::Cadence;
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
  match read_once(remote, ctx, &record, from_wake).await {
    Ok(settled) => Ok(settled),
    Err(error) => match error.downcast_ref::<RateLimited>() {
      Some(limited) => Ok(rate_reread::hold(ctx, record, limited, from_wake).await?.record),
      None => Ok(post_merge::errored(record, &error)),
    },
  }
}

/// The record that one read of `record` leaves: judged, or held while a check still waits.
async fn read_once<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  record: &LandingRecord,
  from_wake: bool,
) -> anyhow::Result<LandingRecord> {
  match post_merge::read_verdict(remote, ctx, record).await? {
    Read::Judged { verdict, head, testers } => Ok(post_merge::judged_record(record.clone(), &head, &testers, &verdict)),
    Read::Pending { detail, head, waiting } => {
      hold_pending(remote, ctx, record.clone(), &detail, &head, waiting, from_wake).await
    }
  }
}

/// Keeps `record` waiting for the checks that still run or have no run yet, with one wake, on the counted seconds of
/// the watch's clock. `waiting` is the commit that the read stopped at, with its runs, when that is not the head.
async fn hold_pending<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  record: LandingRecord,
  detail: &str,
  head: &[ObservedRun],
  waiting: Option<(String, Vec<ObservedRun>)>,
  from_wake: bool,
) -> anyhow::Result<LandingRecord> {
  // A repository without the list has no expectation to note: its pending checks are the reported runs, which a
  // missing run leaves empty, as the queue's reported gate reads them.
  let listed = if has_required_checks(&ctx.worktree, &record.sha).await? {
    Some(expectation_at(ctx, &record.sha).await?)
  } else {
    None
  };
  let pushed_at = record.pushed_at.as_deref().context("the record names no push time")?;
  // The re-read never waits out a rate limit, so its clock plans no wait: the production poll is the one a watch uses.
  let mut clock = WatchClock::start(pushed_at, Cadence::PRODUCTION.poll)?;
  let sha = record.sha.clone();
  let noted = match &listed {
    Some(expectation) => note_pending(remote, ctx, &mut clock, expectation, &sha, head, waiting.as_ref()).await,
    None => Ok(()),
  };
  if let Err(error) = noted {
    let expired = error.downcast::<QueueExpired>()?;
    return Ok(post_merge::ci_timeout_end(record, &sha, &expired.to_string(), head));
  }
  let missing = match &listed {
    Some(expectation) => !expectation.missing(head).is_empty(),
    None => head.is_empty(),
  };
  match pending_step(clock.ci_elapsed(), missing) {
    Pending::NotStarted => Ok(post_merge::with_checks(record, STATE_CI_NOT_STARTED, head)),
    Pending::TimedOut => {
      let timed_out = post_merge::with_checks(record, STATE_CI_TIMEOUT, head);
      Ok(LandingRecord { error: Some(detail.to_string()), ..timed_out })
    }
    Pending::Wait { secs } => {
      rate_reread::arm_reread(&ctx.queue_owner(), &sha, secs, from_wake).await?;
      let target = review_text::review_landing_target(&ctx.base_branch);
      let note =
        format!("{sha} is on {target}, and its CI is still running ({detail}); the landing reads it again then");
      Ok(LandingRecord { state: STATE_WAITING.to_string(), error: Some(note), queue_ref: None, ..record })
    }
  }
}

/// Notes the runs of the head and of the commit that the read stopped at, as the watch notes them, so the clock leaves
/// out the queue spans of both.
async fn note_pending<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  clock: &mut WatchClock,
  expectation: &Expectation,
  sha: &str,
  head: &[ObservedRun],
  waiting: Option<&(String, Vec<ObservedRun>)>,
) -> anyhow::Result<()> {
  clock.note(|url| async move { remote.run_jobs(ctx, &url).await }, expectation, sha, head).await?;
  if let Some((commit, runs)) = waiting {
    clock.note(|url| async move { remote.run_jobs(ctx, &url).await }, expectation, commit, runs).await?;
  }
  Ok(())
}

/// What a re-read that still waits does, given the counted seconds of its CI and whether a required check has no run.
#[derive(Debug, PartialEq, Eq)]
enum Pending {
  /// A required check has no run past the not-started bound.
  NotStarted,
  /// A check is still unconcluded past the timeout bound.
  TimedOut,
  /// The next read comes after `secs` seconds.
  Wait { secs: i64 },
}

fn pending_step(counted: i64, missing: bool) -> Pending {
  if missing && counted > NOT_STARTED_SECS {
    Pending::NotStarted
  } else if counted > TIMEOUT_SECS {
    Pending::TimedOut
  } else if missing {
    // The wake reads the commit again at the not-started bound, so a check that is still missing ends the record there.
    Pending::Wait { secs: PENDING_REREAD_SECS.min(NOT_STARTED_SECS - counted + 1) }
  } else {
    Pending::Wait { secs: PENDING_REREAD_SECS }
  }
}

#[cfg(test)]
mod tests {
  use std::time::Duration;

  use time::OffsetDateTime;
  use time::format_description::well_known::Rfc3339;

  use super::*;
  use crate::land::ci_gate::{PagedRead, WorkflowJobs};

  /// The jobs of a run, which a queued check never reads.
  async fn no_jobs(_url: String) -> anyhow::Result<PagedRead> {
    unreachable!("a queued check reads no jobs")
  }

  #[test]
  fn a_missing_check_waits_no_longer_than_the_not_started_bound_allows() {
    assert_eq!(pending_step(NOT_STARTED_SECS - 9, true), Pending::Wait { secs: 10 });
    assert_eq!(pending_step(NOT_STARTED_SECS + 1, true), Pending::NotStarted);
  }

  #[test]
  fn an_unconcluded_check_ends_at_the_counted_timeout() {
    assert_eq!(pending_step(TIMEOUT_SECS, false), Pending::Wait { secs: PENDING_REREAD_SECS });
    assert_eq!(pending_step(TIMEOUT_SECS + 1, false), Pending::TimedOut);
  }

  #[tokio::test]
  async fn a_check_queued_since_the_push_leaves_its_queue_time_out_of_the_bound() {
    // The push was 6000 s ago, past the timeout in wall time. The check has waited for a runner since the push, so the
    // counted time is still near zero and the re-read waits.
    let pushed_at = (OffsetDateTime::now_utc() - time::Duration::seconds(6000)).format(&Rfc3339).expect("formats");
    let mut clock = WatchClock::start(&pushed_at, Duration::from_millis(5)).expect("the push time parses");
    let workflow = WorkflowJobs {
      path: ".github/workflows/ci.yml".to_string(),
      events: vec!["push".to_string()],
      jobs: vec!["rust-test".to_string()],
    };
    let expectation = Expectation::of(&["rust-test".to_string()], &[workflow]).expect("the expectation builds");
    let queued = ObservedRun {
      name: "rust-test".to_string(),
      conclusion: None,
      url: None,
      completed_at: None,
      event: Some("push".to_string()),
      run_conclusion: None,
      run_id: Some(1),
      jobs_url: Some("https://api.github.com/repos/o/r/actions/runs/1/jobs".to_string()),
      queued: true,
      started_at: Some(pushed_at),
      id: 1,
      rerun: false,
    };
    clock.note(no_jobs, &expectation, "sha", &[queued]).await.expect("a queued check reads no jobs");
    assert_eq!(pending_step(clock.ci_elapsed(), false), Pending::Wait { secs: PENDING_REREAD_SECS });
  }
}

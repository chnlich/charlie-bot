//! The landing's retry of a call that failed on a server-side error: a 5xx answer, GraphQL's "Something went wrong while
//! executing your query", a dropped connection, or a timeout. A refusal (401, 404, 422, a merge conflict, every
//! `http 403`, every rate-limit answer) ends the call at once. A write is tried again only after its
//! attempt reads whether the failed try took effect: the attempt is written so that it reads first and writes only what
//! is still missing. The commit status is the one write without a read-back (see `commit_status`).

use std::convert::Infallible;
use std::future::Future;
use std::path::Path;
use std::time::Duration;

use super::ci_gate;
use super::junit::JobFailures;
use super::post_merge;
use super::queue_round::{Lane, Round, keep_turn_alive};
use super::record::{LANDING_FILE_NAME, QueueEnd};
use super::review_gate;
use super::shared::{LandRemote, remote_main_tip};
use super::status_post;
use super::write_credential::TokenCommands;
use crate::github_api::EtagCache;
use crate::land_push::{PushRejection, push_rejection_kind};
use crate::land_queue::{self, Pushed};
use crate::review_text;

/// The longest total of pauses that one call waits out before its error is final.
pub(super) const RETRY_BOUND: Duration = Duration::from_secs(600);
/// The pause before the second try. Each later pause doubles, up to `LONGEST_PAUSE`.
const FIRST_PAUSE: Duration = Duration::from_secs(2);
const LONGEST_PAUSE: Duration = Duration::from_secs(60);

/// Error text of a refusal. A refusal is final even when its text also names a server error.
const REFUSAL_MARKERS: [&str; 8] =
  ["http 401", "http 403", "http 404", "http 422", "bad credentials", "unprocessable", "merge conflict", "rate limit"];

/// Error text of a server-side failure that a later try may clear.
const TRANSIENT_MARKERS: [&str; 10] = [
  "http 5",
  "something went wrong while executing your query",
  "bad gateway",
  "service unavailable",
  "connection reset",
  "connection refused",
  "i/o timeout",
  "tls handshake timeout",
  "timed out",
  "unexpected eof",
];

/// Whether `error` names a server-side failure: one of `TRANSIENT_MARKERS`, or a dropped connection or a timeout that a
/// push reports (the transport and timeout classes of `land_push`). A refusal is never transient, even when it also names
/// one of these.
pub(super) fn is_transient(error: &str) -> bool {
  let lowered = error.to_lowercase();
  if REFUSAL_MARKERS.iter().any(|marker| lowered.contains(marker)) {
    return false;
  }
  TRANSIENT_MARKERS.iter().any(|marker| lowered.contains(marker))
    || matches!(push_rejection_kind(error), PushRejection::Transport | PushRejection::Timeout)
}

/// Runs `call` until it succeeds, until it fails with an error that is not transient, or until `RETRY_BOUND` of pauses is
/// used up. Before each pause `renew` runs, so a caller that holds the landing turn keeps its claim alive while it waits;
/// `renew` returns the end of the landing when the turn was lost, and the retry ends with that end.
async fn retry_loop<T, E, Call, Fut, Renew>(
  what: &str,
  mut call: Call,
  mut renew: Renew,
) -> anyhow::Result<Result<T, E>>
where
  Call: FnMut() -> Fut,
  Fut: Future<Output = anyhow::Result<T>>,
  Renew: AsyncFnMut() -> anyhow::Result<Option<E>>,
{
  let mut waited = Duration::ZERO;
  let mut pause = FIRST_PAUSE;
  loop {
    let error = match call().await {
      Ok(value) => return Ok(Ok(value)),
      Err(error) => error,
    };
    if waited >= RETRY_BOUND || !is_transient(&format!("{error:#}")) {
      return Err(error);
    }
    let step = pause.min(RETRY_BOUND - waited);
    eprintln!("{what} hit a server error; trying again in {}s: {error:#}", step.as_secs());
    if let Some(end) = renew().await? {
      return Ok(Err(end));
    }
    tokio::time::sleep(step).await;
    waited += step;
    pause = (pause * 2).min(LONGEST_PAUSE);
  }
}

/// `retry_loop` for a call made while the landing turn is held. A pause renews the claim first, and a lost turn ends the
/// landing with its end.
pub(super) async fn retry_in_turn<T, Call, Fut, Renew>(
  what: &str,
  call: Call,
  renew: Renew,
) -> anyhow::Result<Result<T, QueueEnd>>
where
  Call: FnMut() -> Fut,
  Fut: Future<Output = anyhow::Result<T>>,
  Renew: AsyncFnMut() -> anyhow::Result<Option<QueueEnd>>,
{
  retry_loop(what, call, renew).await
}

/// `retry_loop` for a call made without the landing turn, such as a read after the turn was released.
pub(super) async fn retry_transient<T, Call, Fut>(what: &str, call: Call) -> anyhow::Result<T>
where
  Call: FnMut() -> Fut,
  Fut: Future<Output = anyhow::Result<T>>,
{
  match retry_loop::<T, Infallible, _, _, _>(what, call, async || Ok(None)).await? {
    Ok(value) => Ok(value),
    Err(never) => match never {},
  }
}

/// One try of the write to main, for `retry_in_turn`. A push that ends on a dropped connection or a timeout is an error to
/// try again only while main still holds `tested_base`: a push that took effect and lost its answer moved main, so the
/// round reads that move and does not write again. Any other refusal is returned as it is.
pub(super) async fn try_main_push<Push, PushFut, Tip, TipFut>(
  push: Push,
  tip: Tip,
  tested_base: &str,
) -> anyhow::Result<Pushed>
where
  Push: FnOnce() -> PushFut,
  PushFut: Future<Output = anyhow::Result<Pushed>>,
  Tip: FnOnce() -> TipFut,
  TipFut: Future<Output = anyhow::Result<String>>,
{
  match push().await? {
    Pushed::Done => Ok(Pushed::Done),
    Pushed::Refused(err)
      if matches!(push_rejection_kind(&err), PushRejection::Transport | PushRejection::Timeout)
        && tip().await? == tested_base =>
    {
      anyhow::bail!("the push to main met a server error and main still holds {tested_base}: {err}")
    }
    refused @ Pushed::Refused(_) => Ok(refused),
  }
}

/// One write made while the landing turn is held. `what` is tried again through a server error, and the turn is kept
/// alive during each pause. Returns the end of the landing when the turn was lost.
async fn write_in_turn<Call, Fut>(
  what: &str,
  lane: &Lane<'_>,
  claim: &mut land_queue::Claim,
  sha: &str,
  call: Call,
) -> anyhow::Result<Option<QueueEnd>>
where
  Call: FnMut() -> Fut,
  Fut: Future<Output = anyhow::Result<()>>,
{
  Ok(retry_in_turn(what, call, async || keep_turn_alive(lane, claim, sha).await).await?.err())
}

/// `ci_gate::observed_runs`, tried again through a server error.
pub(super) async fn observed_runs(
  workdir: &Path,
  cache: &EtagCache,
  repo: &str,
  sha: &str,
  workflows: &[(String, String)],
) -> anyhow::Result<ci_gate::RunsRead> {
  retry_transient("the check runs", async || ci_gate::observed_runs(workdir, cache, repo, sha, workflows).await).await
}

/// `ci_gate::run_jobs`, tried again through a server error.
pub(super) async fn run_jobs(workdir: &Path, cache: &EtagCache, jobs_url: &str) -> anyhow::Result<ci_gate::PagedRead> {
  retry_transient("the check run jobs", async || ci_gate::run_jobs(workdir, cache, jobs_url).await).await
}

/// `post_merge::github_failing_tests`, tried again through a server error.
pub(super) async fn failing_tests(
  workdir: &Path,
  repo: &str,
  run: &ci_gate::ObservedRun,
) -> anyhow::Result<Option<JobFailures>> {
  retry_transient("the failing tests", async || post_merge::github_failing_tests(workdir, repo, run).await).await
}

/// `post_merge::github_failed_steps`, tried again through a server error.
pub(super) async fn failed_steps(
  workdir: &Path,
  repo: &str,
  run: &ci_gate::ObservedRun,
) -> anyhow::Result<Vec<String>> {
  retry_transient("the failed steps", async || post_merge::github_failed_steps(workdir, repo, run).await).await
}

/// The commit status of the landing's head, tried again through a server error while the turn is held. The write has no
/// read-back: each try posts the same success status for the same context, and a repeat of a status with the same state
/// changes nothing, since GitHub reports the newest status per context and that stays `success`.
pub(super) async fn commit_status(
  lane: &Lane<'_>,
  claim: &mut land_queue::Claim,
  commands: &TokenCommands,
  round: &Round,
) -> anyhow::Result<Option<QueueEnd>> {
  write_in_turn("the commit status", lane, claim, &round.sha, async || {
    status_post::write_success(&lane.ctx.status_api, commands, &lane.ctx.repo, &round.sha).await
  })
  .await
}

/// Marks the gated pull request ready, tried again through a server error while the turn is held. The write reads the
/// draft state before it marks anything, so a try after a lost answer marks nothing twice.
pub(super) async fn ready_pr<R: LandRemote>(
  lane: &Lane<'_>,
  claim: &mut land_queue::Claim,
  remote: &R,
  round: &Round,
  pr_url: &str,
) -> anyhow::Result<Option<QueueEnd>> {
  write_in_turn("marking the pull request ready", lane, claim, &round.sha, async || {
    remote.ready_pr(lane.ctx, pr_url).await
  })
  .await
}

/// The write to main, tried again through a server error while the turn is held. `try_main_push` ends a try that moved
/// main, and the round reads that move, so the push is never sent twice.
pub(super) async fn push_to_main(
  lane: &Lane<'_>,
  claim: &mut land_queue::Claim,
  round: &Round,
  tested_base: &str,
) -> anyhow::Result<Result<Pushed, QueueEnd>> {
  let published = review_text::review_published_branch(&lane.ctx.base_branch).to_string();
  let site = lane.ctx.queue_site();
  let landing_env = lane.ctx.session_dir.join(LANDING_FILE_NAME).display().to_string();
  let publish = claim.publish_changes(&format!("refs/heads/{published}"), tested_base, &round.sha);
  retry_in_turn(
    "the push to main",
    async || {
      try_main_push(
        async || site.push(&publish, &[(review_gate::SCREENSHOTS_LANDING_ENV, landing_env.as_str())]).await,
        async || remote_main_tip(&lane.ctx.worktree, &published).await,
        tested_base,
      )
      .await
    },
    async || keep_turn_alive(lane, claim, &round.sha).await,
  )
  .await
}

#[cfg(test)]
mod tests {
  use std::cell::Cell;

  use tokio::time::Instant;

  use super::*;

  const GRAPHQL: &str =
    "API call failed: GraphQL: Something went wrong while executing your query on 2026-12-17T16:00:36Z";

  #[test]
  fn refusals_are_never_transient() {
    assert!(is_transient("gh pr ready 7 failed: HTTP 503: Service Unavailable"));
    assert!(is_transient(GRAPHQL));
    assert!(is_transient("error: RPC failed; the remote end hung up unexpectedly"));
    assert!(!is_transient("! [rejected] main -> main (non-fast-forward)"));
    assert!(!is_transient("gh api repos/x/pulls/7 -X PATCH answered HTTP 422: Unprocessable Entity"));
    assert!(!is_transient("HTTP 403: rate limit exceeded; HTTP 503 also named"));
    assert!(!is_transient("the rebase onto main conflicts on src/lib.rs"));
  }

  #[tokio::test(start_paused = true)]
  async fn a_server_error_is_tried_again_until_the_call_succeeds() {
    let tries = Cell::new(0);
    let started = Instant::now();
    let value = retry_transient("gh pr ready", async || {
      tries.set(tries.get() + 1);
      if tries.get() < 3 {
        anyhow::bail!("{GRAPHQL}");
      }
      Ok(tries.get())
    })
    .await
    .unwrap();
    assert_eq!(value, 3);
    assert_eq!(started.elapsed(), Duration::from_secs(6), "the pauses are 2s and then 4s");
  }

  #[tokio::test(start_paused = true)]
  async fn a_server_error_past_the_bound_is_final() {
    let tries = Cell::new(0);
    let started = Instant::now();
    let error: anyhow::Error = retry_transient::<(), _, _>("gh pr ready", async || {
      tries.set(tries.get() + 1);
      anyhow::bail!("HTTP 503: Service Unavailable")
    })
    .await
    .unwrap_err();
    assert!(format!("{error:#}").contains("HTTP 503"));
    assert_eq!(started.elapsed(), RETRY_BOUND);
    assert_eq!(tries.get(), 15, "five doubling pauses, eight of 60s, and one of 58s make the bound");
  }

  #[tokio::test(start_paused = true)]
  async fn a_refusal_ends_the_call_at_once() {
    let tries = Cell::new(0);
    let started = Instant::now();
    let error: anyhow::Error = retry_transient::<(), _, _>("gh api PATCH", async || {
      tries.set(tries.get() + 1);
      anyhow::bail!("gh api repos/x/pulls/7 -X PATCH answered HTTP 422: Unprocessable Entity")
    })
    .await
    .unwrap_err();
    assert!(format!("{error:#}").contains("422"));
    assert_eq!(tries.get(), 1);
    assert_eq!(started.elapsed(), Duration::ZERO);
  }

  #[tokio::test(start_paused = true)]
  async fn a_lost_turn_ends_the_retry_with_its_end() {
    let tries = Cell::new(0);
    let renewals = Cell::new(0);
    let outcome: Result<(), QueueEnd> = retry_in_turn(
      "the push to main",
      async || {
        tries.set(tries.get() + 1);
        anyhow::bail!("{GRAPHQL}")
      },
      async || {
        renewals.set(renewals.get() + 1);
        Ok(Some(QueueEnd::Superseded))
      },
    )
    .await
    .unwrap();
    assert!(matches!(outcome, Err(QueueEnd::Superseded)));
    assert_eq!((tries.get(), renewals.get()), (1, 1));
  }

  #[tokio::test(start_paused = true)]
  async fn a_push_that_took_effect_and_lost_its_answer_is_not_written_again() {
    let pushes = Cell::new(0);
    let outcome = try_main_push(
      async || {
        pushes.set(pushes.get() + 1);
        Ok(Pushed::Refused("error: RPC failed; the remote end hung up unexpectedly".to_string()))
      },
      async || Ok("the-landed-sha".to_string()),
      "the-base-before",
    )
    .await
    .unwrap();
    assert!(matches!(outcome, Pushed::Refused(_)));
    assert_eq!(pushes.get(), 1, "main moved, so the round reads it and nothing is pushed again");
  }

  #[tokio::test(start_paused = true)]
  async fn a_push_that_never_reached_main_is_tried_again() {
    let pushes = Cell::new(0);
    let outcome = retry_in_turn(
      "the push to main",
      async || {
        try_main_push(
          async || {
            pushes.set(pushes.get() + 1);
            if pushes.get() == 1 {
              Ok(Pushed::Refused("error: RPC failed; the remote end hung up unexpectedly".to_string()))
            } else {
              Ok(Pushed::Done)
            }
          },
          async || Ok("the-base-before".to_string()),
          "the-base-before",
        )
        .await
      },
      async || Ok(None),
    )
    .await
    .unwrap();
    let Ok(pushed) = outcome else { panic!("the retry ended the landing") };
    assert_eq!(pushed, Pushed::Done);
    assert_eq!(pushes.get(), 2);
  }
}

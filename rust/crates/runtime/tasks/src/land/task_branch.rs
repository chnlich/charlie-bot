//! The landing's push of its head to the task branch on origin. A try reads origin's tip, fetches the branch when
//! origin has it so the push leases against that tip, then pushes the head. A try that follows a failed one reads
//! origin first: a branch that already holds the head means an earlier push took effect, so the landing goes on
//! without pushing again. A try repeats through a timeout or a dropped connection, within the bound of
//! `github_retry`; a refusal ends the push at once.

use std::cell::Cell;
use std::future::Future;

use charliebot_core::git::REMOTE_NAME;

use super::github_retry;
use super::queue_round::{Lane, keep_turn_alive};
use super::record::QueueEnd;
use super::shared::{GIT_PUSH_TIMEOUT, GIT_READ_TIMEOUT, GIT_WRITE_TIMEOUT, TaskLanding, head_sha};
use crate::{git, land_push, land_queue};

/// The work a try repeats, as the retry names it in its messages.
const WHAT: &str = "the task branch push";

/// Pushes the head to `branch` on origin, tried again through a timeout or a dropped connection.
pub(crate) async fn push_task_branch(ctx: &TaskLanding, branch: &str) -> anyhow::Result<()> {
  retry_attempts(|retried| push_once(ctx, branch, retried)).await
}

/// `push_task_branch` made while the landing holds the turn. The turn is kept alive during each pause. A turn that is
/// lost ends the landing with its end, which the caller returns.
pub(super) async fn push_task_branch_in_turn(
  lane: &Lane<'_>,
  claim: &mut land_queue::Claim,
  sha: &str,
  branch: &str,
) -> anyhow::Result<Option<QueueEnd>> {
  let ctx = lane.ctx;
  let tries = Cell::new(0);
  let outcome = github_retry::retry_in_turn(
    WHAT,
    || push_once(ctx, branch, next_try(&tries)),
    async || keep_turn_alive(lane, claim, sha).await,
  )
  .await;
  Ok(named_tries(outcome, tries.get())?.err())
}

/// The sha origin's `branch` holds, or None when origin has no such branch.
pub(super) async fn origin_tip(ctx: &TaskLanding, branch: &str) -> anyhow::Result<Option<String>> {
  let (ok, out, err) = git::git_stdout(
    &ctx.worktree,
    &["ls-remote", REMOTE_NAME, &format!("refs/heads/{branch}")],
    GIT_READ_TIMEOUT,
    "git ls-remote",
  )
  .await;
  if !ok {
    anyhow::bail!("git ls-remote origin {branch} failed: {err}");
  }
  let refname = format!("refs/heads/{branch}");
  Ok(out.lines().find_map(|line| {
    let (sha, name) = line.split_once('\t')?;
    (name == refname).then(|| sha.to_string())
  }))
}

/// One try of the push. `retried` is true after a failed try: then origin is read before anything is sent, and a branch
/// that already holds the head ends the try with no push.
async fn push_once(ctx: &TaskLanding, branch: &str, retried: bool) -> anyhow::Result<()> {
  let tip = origin_tip(ctx, branch).await?;
  if retried {
    let head = head_sha(&ctx.worktree).await?;
    if tip.as_deref() == Some(head.as_str()) {
      eprintln!("origin already holds {head} on {branch}: an earlier push of it went through");
      return Ok(());
    }
  }
  // With the branch on origin, the push fetches it first and leases against the fetched tip. Without it, the lease
  // names an explicitly absent ref, `--force-with-lease=refs/heads/<branch>:`: the empty expected value means the ref
  // must not exist on origin. Without that, git falls back to the local `refs/remotes/origin/<branch>`, which still
  // holds a merged tip and makes the push fail as `stale info`.
  let lease = if tip.is_some() {
    let (fetched, _, fetch_err) =
      git::git_stdout(&ctx.worktree, &["fetch", REMOTE_NAME, branch], GIT_WRITE_TIMEOUT, "git fetch task branch").await;
    if !fetched {
      anyhow::bail!("git fetch origin {branch} failed: {fetch_err}");
    }
    "--force-with-lease".to_string()
  } else {
    format!("--force-with-lease=refs/heads/{branch}:")
  };
  let refspec = format!("HEAD:refs/heads/{branch}");
  land_push::push_task_branch(&ctx.worktree, REMOTE_NAME, branch, &refspec, &lease, GIT_PUSH_TIMEOUT).await
}

/// Runs `attempt` through the retry of `github_retry`, then names the tries in a final error. `attempt` gets `true` on
/// each try after the first.
async fn retry_attempts<Attempt, Fut>(mut attempt: Attempt) -> anyhow::Result<()>
where
  Attempt: FnMut(bool) -> Fut,
  Fut: Future<Output = anyhow::Result<()>>,
{
  let tries = Cell::new(0);
  let outcome = github_retry::retry_transient(WHAT, || attempt(next_try(&tries))).await;
  named_tries(outcome, tries.get())
}

/// Counts the try that is starting, and returns whether it is a later try.
fn next_try(tries: &Cell<usize>) -> bool {
  let retried = tries.get() > 0;
  tries.set(tries.get() + 1);
  retried
}

/// A final error names how many tries the push took. A push that ran once keeps its own message.
fn named_tries<T>(outcome: anyhow::Result<T>, tries: usize) -> anyhow::Result<T> {
  outcome.map_err(|error| if tries > 1 { anyhow::anyhow!("{error:#} (after {tries} tries)") } else { error })
}

#[cfg(test)]
mod tests {
  use std::cell::Cell;
  use std::time::Duration;

  use tokio::time::Instant;

  use super::super::github_retry::RETRY_BOUND;
  use super::*;

  const TIMED_OUT: &str = "git fetch task branch timed out after 120.0s";

  #[tokio::test(start_paused = true)]
  async fn a_timeout_on_one_try_is_tried_again_and_the_push_goes_on() {
    let calls = Cell::new(0);
    let started = Instant::now();
    retry_attempts(async |_retried: bool| {
      calls.set(calls.get() + 1);
      if calls.get() == 1 {
        anyhow::bail!("git fetch origin task failed: {TIMED_OUT}");
      }
      Ok(())
    })
    .await
    .expect("the second try goes on");
    assert_eq!(calls.get(), 2);
    assert_eq!(started.elapsed(), Duration::from_secs(2), "the first pause is 2s");
  }

  #[tokio::test(start_paused = true)]
  async fn a_timeout_on_every_try_ends_at_the_bound_naming_the_tries() {
    let calls = Cell::new(0);
    let started = Instant::now();
    let error = retry_attempts(async |_retried: bool| {
      calls.set(calls.get() + 1);
      anyhow::bail!("git fetch origin task failed: {TIMED_OUT}")
    })
    .await
    .expect_err("every try timed out");
    let text = format!("{error:#}");
    assert!(text.contains(TIMED_OUT), "{text}");
    assert!(text.ends_with("(after 15 tries)"), "{text}");
    assert_eq!(calls.get(), 15, "five doubling pauses, eight of 60s, and one of 58s make the bound");
    assert_eq!(started.elapsed(), RETRY_BOUND);
  }

  #[tokio::test(start_paused = true)]
  async fn a_refusal_ends_the_push_at_once_with_its_own_message() {
    let calls = Cell::new(0);
    let error = retry_attempts(async |_retried: bool| {
      calls.set(calls.get() + 1);
      anyhow::bail!("pushing task branch task failed (NonFastForward): push stderr:\n! [rejected] (non-fast-forward)")
    })
    .await
    .expect_err("the refusal stands");
    assert_eq!(calls.get(), 1);
    assert_eq!(
      error.to_string(),
      "pushing task branch task failed (NonFastForward): push stderr:\n! [rejected] (non-fast-forward)"
    );
  }
}

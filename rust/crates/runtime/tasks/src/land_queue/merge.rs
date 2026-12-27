//! The pull request merge side of a claim: the merge gate, the queued command and the foreground wait that each run a
//! merge under the turn, and the release of the refs a merge holds when its command ends. Each of these can end in an
//! error after its claim is in place, so the caller releases the claim on that end (`Claim::release_on_end`).
//!
//! The parent module (`land_queue`) names nothing in this module. Its callers reach these items as
//! `land_queue::merge::...`, so the module graph has no cycle.

use std::future::Future;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use tokio::process::Command;

use super::read::TransientRead;
use super::reexec::ReleaseReplaced;
use super::{
  Cadence, Change, Claim, DEAD_AFTER_SECS, EntryName, GIT_TIMEOUT, Owner, Pushed, QueueOrder,
  Renewal, Site, Step, TURN_ENV, Take, WAKE_MAX_WAIT_SECS, keeps_owner, may_take, pr_merge_wake,
  pr_merge_wake_cmd, reexec, turn_belongs_to, turn_step,
};
use crate::github_api::run_gh;
use crate::land::watch_clock::{RateLimited, time_to, until, wait_notice};

/// The bounds of a queued landing's wait for the turn: the wait's total time, and the limit of each read of the queue
/// remote. A wake runs its wait at `WAKE`, whose total time is `WAKE_MAX_WAIT_SECS`, the turn's bound. A landing wake's
/// `timeout` wrapper is longer, since it also covers the watch that follows the write (`LANDING_WAKE_MAX_WAIT_SECS`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueueWait {
  pub bound: Duration,
  pub read_limit: Duration,
}

impl QueueWait {
  pub const WAKE: QueueWait = QueueWait {
    bound: Duration::from_secs(WAKE_MAX_WAIT_SECS.unsigned_abs()),
    read_limit: GIT_TIMEOUT,
  };
}

/// The result of the pull request merge gate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MergeGate {
  /// The caller already holds the turn (`TURN_ENV` names it and the queue agrees): it merges now.
  Held,
  /// The merge ran under a turn this call took, and its command exited with this status.
  Ran(i32),
  /// The merge waits in the queue behind the named entry; a wake runs it.
  Queued,
}

/// The longest rate-limit wait that a queued merge makes while it holds the turn: a third of `DEAD_AFTER_SECS`. A
/// longer wait gives up the turn and the entry, so the landings behind it go on.
const MAX_HELD_WAIT: Duration = Duration::from_secs(DEAD_AFTER_SECS.unsigned_abs() / 3);

/// Reads the PR state that the queued wake must verify after it takes the turn. A read that GitHub's rate limit refuses
/// returns the `RateLimited` error without waiting.
pub trait DraftState {
  fn is_draft(
    &self,
    worktree: &Path,
    repo: &str,
    pr: u64,
  ) -> impl Future<Output = anyhow::Result<bool>>;
}

/// GitHub's draft state reader for a queued PR merge.
pub struct GitHubDraftState;

impl DraftState for GitHubDraftState {
  async fn is_draft(&self, worktree: &Path, repo: &str, pr: u64) -> anyhow::Result<bool> {
    let run = |args: Vec<String>| async move { run_gh(worktree, &args).await };
    super::pr_is_draft_once(&run, repo, pr).await
  }
}

/// Runs `merge_cmd` under the turn and releases the turn when the run ends: after the merge exits, and on each error
/// that ends the run first, such as a merge that cannot start or a heartbeat that fails.
async fn run_under_turn(
  claim: &mut Claim,
  merge_cmd: &str,
  cadence: Cadence,
) -> anyhow::Result<i32> {
  let end = merge_while_held(claim, merge_cmd, cadence).await;
  claim.release_on_end(end).await
}

/// The pull request merge gate that `charliebot land queue pr-merge` calls. A draft PR is refused before it queues or
/// merges; a queued wake checks the draft state again after it takes the turn. Under `TURN_ENV`, it verifies the turn
/// the caller runs under. Otherwise it takes the turn when no holder and no waiting entry exists and runs `merge_cmd`
/// under it; when the queue is busy it waits behind the entries, registering the queued command.
#[allow(clippy::too_many_arguments, reason = "each argument is one fact of the merge gate's call")]
pub async fn pr_merge_gate(
  site: &Site,
  owner: Option<&Owner>,
  pr: u64,
  repo: &str,
  is_draft: bool,
  head: &str,
  merge_cmd: Option<&str>,
  turn_env: Option<&str>,
  cadence: Cadence,
  order: QueueOrder,
) -> anyhow::Result<MergeGate> {
  refuse_draft(pr, is_draft)?;
  if let Some(holder) = turn_env {
    let view = site.read().await?;
    return match &view.turn {
      Some(turn) if turn.holder == holder => Ok(MergeGate::Held),
      Some(turn) => {
        anyhow::bail!(
          "{TURN_ENV} names {holder}, but the turn is held by {}; nothing was merged",
          turn.holder
        )
      }
      None => anyhow::bail!("{TURN_ENV} names {holder}, but no turn is held; nothing was merged"),
    };
  }
  let merge_cmd = merge_cmd
    .ok_or_else(|| anyhow::anyhow!("pr-merge needs its merge command to queue or run it"))?;
  let mut view = site.read().await?;
  if may_take(&view, None) {
    let mut claim = Claim::direct(site, pr, head);
    if claim.take_turn().await? == Take::Taken {
      let status = run_under_turn(&mut claim, merge_cmd, cadence).await?;
      return Ok(MergeGate::Ran(status));
    }
    view = site.read().await?;
  }
  let owner = owner.ok_or_else(|| {
    anyhow::anyhow!("pr-merge refuses to enqueue without CHARLIEBOT_SESSION_ID; nothing was merged")
  })?;
  let key = owner.token()?;
  let mut replaced = false;
  if let Some((name, beat)) = view.entry_of(pr, &key)
    && beat.parent != head
  {
    let change = Change::Delete { refname: name.refname(), from: beat.sha.clone() };
    if let Pushed::Refused(err) = site.push(&[change], &[]).await? {
      anyhow::bail!(
        "could not replace the entry of the older head of PR {pr}: {}: {err}",
        name.refname()
      );
    }
    let pending_wakes = owner.pending().await?;
    let pr_merge_wakes = pending_wakes.iter().filter(|wake| wake.message == pr_merge_wake(pr));
    for wake in pr_merge_wakes {
      owner.cancel(&wake.id).await?;
    }
    replaced = true;
  }
  let mut claim = match view.entry_of(pr, &key) {
    Some((name, beat)) if !replaced => Claim::from_beat(site, &view, &name.refname(), beat),
    _ => Claim::enter(site, &EntryName::from_order(order, pr, &key), head).await?,
  };
  if let Err(error) = register_pr_merge_wake(owner, pr, repo, merge_cmd).await {
    return claim.release_on_end(Err(error)).await;
  }
  Ok(MergeGate::Queued)
}

/// The queued command of a pull request merge: waits within `bound` for its entry's turn, runs the merge command under
/// it, releases. A failed queue read the wait can retry keeps the entry, as in `acquire`.
#[allow(clippy::too_many_arguments)]
pub async fn run_pr_merge_queued<R: DraftState>(
  site: &Site,
  owner: &Owner,
  repo: &str,
  pr: u64,
  merge_cmd: &str,
  draft_state: R,
  cadence: Cadence,
  bound: Duration,
) -> anyhow::Result<i32> {
  let started = Instant::now();
  let token = owner.token()?;
  let mut claim = poll_within(started, bound, cadence, async || {
    reexec::checkpoint()?;
    claim_of_entry(site, &token, pr).await.map(Some)
  })
  .await?;
  let end = async {
    wait_for_turn(&mut claim, cadence, started, bound).await?;
    loop {
      let limited = match draft_state.is_draft(&site.worktree, repo, pr).await {
        Ok(is_draft) => {
          refuse_draft(pr, is_draft)?;
          return merge_while_held(&mut claim, merge_cmd, cadence).await;
        }
        Err(error) => error.downcast::<RateLimited>()?,
      };
      let wait = time_to(limited.reset);
      if wait > bound.saturating_sub(started.elapsed()) {
        anyhow::bail!("{limited}, past the {bound:?} bound of the wait; nothing was merged");
      }
      eprintln!("{}", wait_notice(&format!("PR {pr}'s draft state"), wait, &until(limited.reset)?));
      if wait <= MAX_HELD_WAIT {
        hold_turn_for(&mut claim, wait, cadence).await?;
        continue;
      }
      eprintln!(
        "{} leaves the queue for this wait and re-enters at its original key",
        claim.holder
      );
      claim.release().await?;
      tokio::time::sleep(wait).await;
      claim = poll_within(started, bound, cadence, async || {
        reenter(site, &token, pr, &claim).await.map(Some)
      })
      .await?;
      wait_for_turn(&mut claim, cadence, started, bound).await?;
    }
  }
  .await;
  match end {
    // The entry keeps its place for the command that re-executes on the release that `current` names.
    Err(error) if error.is::<ReleaseReplaced>() => Err(error),
    end => claim.release_on_end(end).await,
  }
}

/// Waits `wait` under the turn, keeping its heartbeat.
async fn hold_turn_for(claim: &mut Claim, wait: Duration, cadence: Cadence) -> anyhow::Result<()> {
  let started = tokio::time::Instant::now();
  loop {
    if let Renewal::Removed(err) = claim.renew_if_due(cadence).await? {
      anyhow::bail!("the turn of {} was lost in a rate-limit wait: {err}", claim.holder);
    }
    let remaining = wait.saturating_sub(started.elapsed());
    if remaining.is_zero() {
      return Ok(());
    }
    tokio::time::sleep(remaining.min(cadence.poll)).await;
  }
}

/// Enters the queue again after `released` gave up its refs for a long wait: at its original key, or at the entry that
/// another call for the same head made meanwhile. An entry at another head supersedes this merge.
async fn reenter(site: &Site, owner: &str, pr: u64, released: &Claim) -> anyhow::Result<Claim> {
  let view = site.read_keeping(keeps_owner(owner)).await?;
  let name = match view.entry_of(pr, owner) {
    Some((name, beat)) if beat.parent == released.parent => name.clone(),
    Some(_) => anyhow::bail!("a newer head of PR {pr} entered the queue; nothing was merged"),
    None => EntryName::parse(&released.holder)?,
  };
  Claim::enter_or_resume(site, &name, &released.parent).await
}

/// Polls `step` until it yields a value, within `bound` of `started`. `step` returns `None` to be polled again. A failed
/// read the wait can retry (`TransientRead`) is polled again at the next poll; at the bound, that read is named in the
/// error. Any other error ends the wait at once.
pub async fn poll_within<T>(
  started: Instant,
  bound: Duration,
  cadence: Cadence,
  mut step: impl AsyncFnMut() -> anyhow::Result<Option<T>>,
) -> anyhow::Result<T> {
  loop {
    let last_read_error = match step().await {
      Ok(Some(value)) => return Ok(value),
      Ok(None) => None,
      Err(err) if err.is::<TransientRead>() => Some(format!("{err:#}")),
      Err(err) => return Err(err),
    };
    if !sleep_within(started, bound, cadence).await {
      return Err(bound_error(bound, last_read_error));
    }
  }
}

/// Polls the claim until it holds the turn, within `bound` of `started`, with the failed-read rules of `poll_within`.
async fn wait_for_turn(
  claim: &mut Claim,
  cadence: Cadence,
  started: Instant,
  bound: Duration,
) -> anyhow::Result<()> {
  poll_within(started, bound, cadence, async || {
    reexec::checkpoint()?;
    let step = turn_step(claim, cadence).await?;
    Ok((step == Step::Held).then_some(()))
  })
  .await
}

/// Sleeps until the next poll of a wait that started at `started` and may run for `bound`. Returns false, without
/// sleeping, once the bound has run out.
async fn sleep_within(started: Instant, bound: Duration, cadence: Cadence) -> bool {
  let remaining = bound.saturating_sub(started.elapsed());
  if remaining.is_zero() {
    return false;
  }
  tokio::time::sleep(remaining.min(cadence.poll)).await;
  true
}

/// The error of a queued wait that reached its bound without the turn. A read that failed at the bound is named.
fn bound_error(bound: Duration, last_read_error: Option<String>) -> anyhow::Error {
  let turn = format!("the wait for the turn ended at its {bound:?} bound; nothing was merged");
  match last_read_error {
    Some(err) => anyhow::anyhow!("{turn}; the last landing-queue read failed: {err}"),
    None => anyhow::anyhow!(turn),
  }
}

/// Refuse one draft state for both the queue-entry call and its queued wake.
fn refuse_draft(pr: u64, is_draft: bool) -> anyhow::Result<()> {
  if is_draft {
    anyhow::bail!(
      "PR {pr} is a draft: mark it ready for review before it merges; nothing was merged"
    );
  }
  Ok(())
}

/// The claim of the live waiting entry that the owner key `owner` holds for `pr`, which a queued command resumes.
pub async fn claim_of_entry(site: &Site, owner: &str, pr: u64) -> anyhow::Result<Claim> {
  let view = site.read().await?;
  let (name, beat) = view.entry_of(pr, owner).ok_or_else(|| {
    anyhow::anyhow!("PR {pr} has no waiting entry for {owner}; nothing was merged")
  })?;
  Ok(Claim::from_beat(site, &view, &name.refname(), beat))
}

/// What a foreground wait for the turn found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Acquired {
  /// The claim holds the turn.
  Held,
  /// The wait reached its bound with the entry queued, and the entry was removed. `last_read_error` is the failed read
  /// of the final poll, when that poll failed.
  BoundReached { last_read_error: Option<String> },
  /// The wait reached its bound before a poll queued the entry, so it queued and removed none. `last_read_error` is
  /// the failed read of the final poll, when that poll failed. An entry of this owner from an earlier call expires
  /// once its heartbeat stops.
  BoundUnread { last_read_error: Option<String> },
}

/// The foreground wait of a pull request merge, inside a round or outside one: enters or resumes the entry of `owner`
/// for `pr` at the order its caller gives (the head's CI pass time, or the front of the queue for a repair), keeps its
/// heartbeat, and returns `Held` once it holds the turn, or the bound's end when `bound` runs out. A failed read the
/// wait can retry (`TransientRead`) keeps the entry and is polled again; any other error ends the wait, and a claim that
/// exists releases its refs first. `owner` is the merge's owner id (a round's launch id, or an outside-round call's own
/// id), which the entry carries as it is. No server is involved, so this runs on a host without one.
pub async fn acquire(
  site: &Site,
  owner: &str,
  pr: u64,
  head: &str,
  order: QueueOrder,
  bound: Duration,
  cadence: Cadence,
) -> anyhow::Result<Acquired> {
  let started = Instant::now();
  let mut claim = None;
  loop {
    let last_read_error = match poll_entry(site, owner, pr, head, order, cadence, &mut claim).await
    {
      Ok(true) => return Ok(Acquired::Held),
      Ok(false) => None,
      Err(err) if err.is::<TransientRead>() => Some(format!("{err:#}")),
      Err(err) => return end_claim(claim.as_mut(), Err(err)).await,
    };
    if !sleep_within(started, bound, cadence).await {
      let end = if claim.is_some() {
        Acquired::BoundReached { last_read_error }
      } else {
        Acquired::BoundUnread { last_read_error }
      };
      return end_claim(claim.as_mut(), Ok(end)).await;
    }
  }
}

/// Removes the queue refs of the owner key `owner` for `pr`: its waiting entry and, when the turn belongs to it, the
/// turn. A ref another client moved is left in place; a refusal with this owner's refs still in place is an error.
pub async fn release(site: &Site, owner: &str, pr: u64) -> anyhow::Result<()> {
  let view = site.read().await?;
  let mut claim = match view.entry_of(pr, owner) {
    Some((name, beat)) => Claim::from_beat(site, &view, &name.refname(), beat),
    None => Claim {
      site: site.clone(),
      holder: String::new(),
      parent: String::new(),
      entry: None,
      turn: None,
      unconfirmed: Vec::new(),
      beat_at: Instant::now(),
      refused: Vec::new(),
    },
  };
  if claim.turn.is_none()
    && let Some(turn) = &view.turn
    && turn_belongs_to(&turn.holder, pr, owner)
  {
    claim.holder = turn.holder.clone();
    claim.parent = turn.parent.clone();
    claim.turn = Some(turn.sha.clone());
  }
  if claim.entry.is_none() && claim.turn.is_none() {
    eprintln!("nothing to release: PR {pr} holds no queue ref for {owner}");
    return Ok(());
  }
  claim.release().await
}

/// Removes the waiting entry that `owner` holds for `pr` at `parent`, the commit that a command entered with, and keeps
/// `end` as its outcome. A stop can end an enter after its push reached origin and before the claim comes back, so the
/// end of such a command removes the entry this way. An entry at another commit belongs to another command and stays.
pub async fn release_entered<T>(
  site: &Site,
  owner: &str,
  pr: u64,
  parent: &str,
  end: anyhow::Result<T>,
) -> anyhow::Result<T> {
  site.pushes_ended().await;
  let released = match site.read().await {
    Ok(view) => match view.entry_of(pr, owner).filter(|(_, beat)| beat.parent == parent) {
      Some((name, beat)) => Claim::from_beat(site, &view, &name.refname(), beat).release().await,
      None => Ok(()),
    },
    Err(error) => Err(error),
  };
  super::keep_end(released, end)
}

/// Runs `merge_cmd` under the turn, keeping the heartbeat while it runs, and returns its exit status.
async fn merge_while_held(
  claim: &mut Claim,
  merge_cmd: &str,
  cadence: Cadence,
) -> anyhow::Result<i32> {
  let mut command = Command::new("sh");
  command.arg("-c").arg(merge_cmd).env(TURN_ENV, &claim.holder).kill_on_drop(true);
  let mut child =
    command.spawn().with_context(|| format!("could not start the merge command: {merge_cmd}"))?;
  let status = loop {
    tokio::select! {
      status = child.wait() => break status.context("the merge command failed to report its status")?,
      _ = tokio::time::sleep(cadence.poll) => {
        if let Renewal::Removed(err) = claim.renew_if_due(cadence).await? {
          child.kill().await.context("could not stop the merge command after its turn was lost")?;
          anyhow::bail!("the turn of {} was lost while its merge ran: {err}", claim.holder);
        }
      }
    }
  };
  Ok(status.code().unwrap_or(-1))
}

/// Registers the queued command of PR `pr` unless a wake for it is pending. The wake runs `merge_cmd` at the turn.
async fn register_pr_merge_wake(
  owner: &Owner,
  pr: u64,
  repo: &str,
  merge_cmd: &str,
) -> anyhow::Result<()> {
  let message = pr_merge_wake(pr);
  if !owner.pending().await?.iter().any(|wake| wake.message == message) {
    owner.register(&message, &pr_merge_wake_cmd(pr, repo, merge_cmd), WAKE_MAX_WAIT_SECS).await?;
  }
  Ok(())
}

/// One poll of a foreground wait, which returns whether the claim holds the turn. A poll before the entry is queued
/// enters it, or resumes the owner's entry for `pr`; each later poll steps the claim toward the turn. A failed read
/// leaves `claim` as it was, so the next poll repeats the step.
async fn poll_entry(
  site: &Site,
  owner: &str,
  pr: u64,
  head: &str,
  order: QueueOrder,
  cadence: Cadence,
  claim: &mut Option<Claim>,
) -> anyhow::Result<bool> {
  if let Some(claim) = claim.as_mut() {
    return Ok(turn_step(claim, cadence).await? == Step::Held);
  }
  let view = site.read_keeping(keeps_owner(owner)).await?;
  let name = match view.entry_of(pr, owner) {
    Some((existing, _)) => existing.clone(),
    None => EntryName::from_order(order, pr, owner),
  };
  let entered = Claim::enter_or_resume(site, &name, head).await?;
  let held = entered.holds_turn();
  *claim = Some(entered);
  Ok(held)
}

/// Ends a foreground wait with `end`. A claim that exists releases its refs first, and a release that fails is named
/// with the end's error.
async fn end_claim(
  claim: Option<&mut Claim>,
  end: anyhow::Result<Acquired>,
) -> anyhow::Result<Acquired> {
  match claim {
    Some(claim) => claim.release_on_end(end).await,
    None => end,
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  /// A draft PR is refused before the gate reads the queue. The worktree is not a repository, so a read that ran first
  /// would fail with a git error rather than the draft refusal.
  #[tokio::test]
  async fn a_draft_pr_is_refused_before_the_gate_reads_or_queues() {
    let site = Site::new(std::env::temp_dir().join("charliebot-no-queue-worktree-for-draft-test"));
    let error = pr_merge_gate(
      &site,
      None,
      7,
      "owner/repo",
      true,
      "0123456789",
      Some("true"),
      None,
      Cadence::PRODUCTION,
      QueueOrder::Timed(1),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(error.contains("PR 7 is a draft"), "{error}");
    assert!(error.contains("nothing was merged"), "{error}");
  }

  fn fast_cadence() -> Cadence {
    Cadence {
      poll: Duration::from_millis(1),
      check_poll: Duration::from_millis(1),
      beat: Duration::from_millis(1),
    }
  }

  /// A queued wait steps every `poll` (30 s in production) on the tokio clock, whatever the check interval is.
  #[tokio::test(start_paused = true)]
  async fn a_turn_wait_steps_every_poll_interval() {
    let cadence = Cadence {
      poll: Duration::from_secs(30),
      check_poll: Duration::from_secs(120),
      beat: Duration::from_secs(60),
    };
    let mut steps = Vec::new();
    poll_within(Instant::now(), Duration::from_secs(60 * 60), cadence, async || {
      steps.push(tokio::time::Instant::now());
      Ok((steps.len() == 5).then_some(()))
    })
    .await
    .unwrap();
    let gaps: Vec<Duration> = steps.windows(2).map(|pair| pair[1] - pair[0]).collect();
    assert_eq!(gaps, vec![Duration::from_secs(30); 4]);
  }

  /// A transient read failure is polled again, and the next value ends the wait.
  #[tokio::test]
  async fn a_poll_retries_a_transient_read_and_returns_the_next_value() {
    let mut calls = 0;
    let value = poll_within(Instant::now(), Duration::from_secs(5), fast_cadence(), async || {
      calls += 1;
      if calls == 1 {
        return Err(crate::land_queue::read::transient("git fetch queue timed out".to_string()));
      }
      Ok(Some(7))
    })
    .await
    .unwrap();
    assert_eq!((value, calls), (7, 2));
  }

  /// An error that is not a transient read ends the wait at its first poll.
  #[tokio::test]
  async fn a_poll_ends_at_once_on_an_error_that_is_not_a_transient_read() {
    let mut calls = 0;
    let started = Instant::now();
    let error = poll_within::<()>(started, Duration::from_secs(5), fast_cadence(), async || {
      calls += 1;
      anyhow::bail!("the queue refused the entry")
    })
    .await
    .unwrap_err();
    assert_eq!(calls, 1);
    assert!(started.elapsed() < Duration::from_secs(1), "{:?}", started.elapsed());
    assert!(error.to_string().contains("the queue refused the entry"), "{error}");
  }

  /// A wait that reaches its bound while reads keep failing names the last failed read.
  #[tokio::test]
  async fn a_poll_at_its_bound_names_the_last_transient_read() {
    let started = Instant::now();
    let error = poll_within::<()>(started, Duration::from_millis(20), fast_cadence(), async || {
      Err(crate::land_queue::read::transient(
        "git ls-remote failed in /w: fatal: hung up".to_string(),
      ))
    })
    .await
    .unwrap_err()
    .to_string();
    assert!(error.contains("nothing was merged"), "{error}");
    assert!(error.contains("git ls-remote failed in /w: fatal: hung up"), "{error}");
    assert!(started.elapsed() < Duration::from_secs(1), "{:?}", started.elapsed());
  }
}

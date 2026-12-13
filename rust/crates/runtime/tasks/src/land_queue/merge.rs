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

use super::{
  Cadence, Change, Claim, EntryName, Owner, Pushed, Renewal, Site, TURN_ENV, Take, keeps_owner, may_take,
  pr_merge_wake, pr_merge_wake_cmd, turn_belongs_to, wait_for_turn,
};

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

/// Reads the PR state that the queued wake must verify after it takes the turn.
pub trait DraftState {
  fn is_draft(&self, worktree: &Path, repo: &str, pr: u64) -> impl Future<Output = anyhow::Result<bool>>;
}

/// GitHub's draft state reader for a queued PR merge.
pub struct GitHubDraftState;

impl DraftState for GitHubDraftState {
  async fn is_draft(&self, worktree: &Path, repo: &str, pr: u64) -> anyhow::Result<bool> {
    super::pr_is_draft(worktree, repo, pr).await
  }
}

/// Runs `merge_cmd` under the turn and releases the turn when the run ends: after the merge exits, and on each error
/// that ends the run first, such as a merge that cannot start or a heartbeat that fails.
async fn run_under_turn(claim: &mut Claim, merge_cmd: &str, cadence: Cadence) -> anyhow::Result<i32> {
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
  order_ms: u64,
) -> anyhow::Result<MergeGate> {
  refuse_draft(pr, is_draft)?;
  if let Some(holder) = turn_env {
    let view = site.read().await?;
    return match &view.turn {
      Some(turn) if turn.holder == holder => Ok(MergeGate::Held),
      Some(turn) => {
        anyhow::bail!("{TURN_ENV} names {holder}, but the turn is held by {}; nothing was merged", turn.holder)
      }
      None => anyhow::bail!("{TURN_ENV} names {holder}, but no turn is held; nothing was merged"),
    };
  }
  let merge_cmd = merge_cmd.ok_or_else(|| anyhow::anyhow!("pr-merge needs its merge command to queue or run it"))?;
  let mut view = site.read().await?;
  if may_take(&view, None) {
    let mut claim = Claim::direct(site, pr, head);
    if claim.take_turn().await? == Take::Taken {
      let status = run_under_turn(&mut claim, merge_cmd, cadence).await?;
      return Ok(MergeGate::Ran(status));
    }
    view = site.read().await?;
  }
  let owner = owner
    .ok_or_else(|| anyhow::anyhow!("pr-merge refuses to enqueue without CHARLIEBOT_SESSION_ID; nothing was merged"))?;
  let key = owner.token()?;
  let mut replaced = false;
  if let Some((name, beat)) = view.entry_of(pr, &key)
    && beat.parent != head
  {
    let change = Change::Delete { refname: name.refname(), from: beat.sha.clone() };
    if let Pushed::Refused(err) = site.push(&[change], &[]).await? {
      anyhow::bail!("could not replace the entry of the older head of PR {pr}: {}: {err}", name.refname());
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
    _ => Claim::enter(site, &EntryName::new(order_ms, pr, &key), head).await?,
  };
  if let Err(error) = register_pr_merge_wake(owner, pr, repo, merge_cmd).await {
    return claim.release_on_end(Err(error)).await;
  }
  Ok(MergeGate::Queued)
}

/// The queued command of a pull request merge: waits for its entry's turn, runs the merge command under it, releases.
pub async fn run_pr_merge_queued<R: DraftState>(
  site: &Site,
  owner: &Owner,
  repo: &str,
  pr: u64,
  merge_cmd: &str,
  draft_state: R,
  cadence: Cadence,
) -> anyhow::Result<i32> {
  let mut claim = claim_of_entry(site, &owner.token()?, pr).await?;
  match wait_for_turn(&mut claim, cadence).await {
    Ok(()) => {
      let result = async {
        let is_draft = draft_state.is_draft(&site.worktree, repo, pr).await?;
        refuse_draft(pr, is_draft)?;
        merge_while_held(&mut claim, merge_cmd, cadence).await
      }
      .await;
      claim.release_on_end(result).await
    }
    Err(error) => claim.release_on_end(Err(error)).await,
  }
}

/// Refuse one draft state for both the queue-entry call and its queued wake.
fn refuse_draft(pr: u64, is_draft: bool) -> anyhow::Result<()> {
  if is_draft {
    anyhow::bail!("PR {pr} is a draft: mark it ready for review before it merges; nothing was merged");
  }
  Ok(())
}

/// The claim of the live waiting entry that the owner key `owner` holds for `pr`, which a queued command resumes.
pub async fn claim_of_entry(site: &Site, owner: &str, pr: u64) -> anyhow::Result<Claim> {
  let view = site.read().await?;
  let (name, beat) = view
    .entry_of(pr, owner)
    .ok_or_else(|| anyhow::anyhow!("PR {pr} has no waiting entry for {owner}; nothing was merged"))?;
  Ok(Claim::from_beat(site, &view, &name.refname(), beat))
}

/// What a foreground wait for the turn found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Acquired {
  /// The claim holds the turn.
  Held,
  /// The wait reached its bound; the entry was removed.
  BoundReached,
}

/// The foreground wait of a pull request merge, inside a round or outside one: enters or resumes the entry of `owner`
/// for `pr` at the head's CI pass time, keeps its heartbeat, and returns `Held` once it holds the turn or
/// `BoundReached` when `bound` runs out and it has removed the entry. `owner` is the merge's owner id (a round's launch
/// id, or an outside-round call's own id), which the entry carries as it is. No server is involved, so this runs on a
/// host without one.
pub async fn acquire(
  site: &Site,
  owner: &str,
  pr: u64,
  head: &str,
  order_ms: u64,
  bound: Duration,
  cadence: Cadence,
) -> anyhow::Result<Acquired> {
  let view = site.read_keeping(keeps_owner(owner)).await?;
  let name = match view.entry_of(pr, owner) {
    Some((existing, _)) => existing.clone(),
    None => EntryName::new(order_ms, pr, owner),
  };
  let mut claim = Claim::enter_or_resume(site, &name, head).await?;
  if claim.holds_turn() {
    return Ok(Acquired::Held);
  }
  match wait_within(&mut claim, bound, cadence).await {
    Ok(Acquired::Held) => Ok(Acquired::Held),
    end => claim.release_on_end(end).await,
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

/// Runs `merge_cmd` under the turn, keeping the heartbeat while it runs, and returns its exit status.
async fn merge_while_held(claim: &mut Claim, merge_cmd: &str, cadence: Cadence) -> anyhow::Result<i32> {
  let mut command = Command::new("sh");
  command.arg("-c").arg(merge_cmd).env(TURN_ENV, &claim.holder).kill_on_drop(true);
  let mut child = command.spawn().with_context(|| format!("could not start the merge command: {merge_cmd}"))?;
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
async fn register_pr_merge_wake(owner: &Owner, pr: u64, repo: &str, merge_cmd: &str) -> anyhow::Result<()> {
  let message = pr_merge_wake(pr);
  if !owner.pending().await?.iter().any(|wake| wake.message == message) {
    owner.register(&message, &pr_merge_wake_cmd(pr, repo, merge_cmd)).await?;
  }
  Ok(())
}

/// The wait of `acquire` once its entry is in place: `Held` when the claim takes the turn, or `BoundReached` at the
/// bound. Any other end is an error for the caller to release the claim on.
async fn wait_within(claim: &mut Claim, bound: Duration, cadence: Cadence) -> anyhow::Result<Acquired> {
  let started = Instant::now();
  loop {
    if let Renewal::Removed(err) = claim.renew_if_due(cadence).await? {
      claim.reenter_at_key(&err).await?;
      continue;
    }
    let view = claim.read_own().await?;
    if may_take(&view, claim.entry_refname()) && claim.take_turn().await? == Take::Taken {
      return Ok(Acquired::Held);
    }
    let remaining = bound.saturating_sub(started.elapsed());
    if remaining.is_zero() {
      return Ok(Acquired::BoundReached);
    }
    tokio::time::sleep(remaining.min(cadence.poll)).await;
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  /// A draft PR is refused before the gate reads the queue. The worktree is not a repository, so a read that ran first
  /// would fail with a git error rather than the draft refusal.
  #[tokio::test]
  async fn a_draft_pr_is_refused_before_the_gate_reads_or_queues() {
    let site = Site { worktree: std::env::temp_dir().join("charliebot-no-queue-worktree-for-draft-test") };
    let error =
      pr_merge_gate(&site, None, 7, "owner/repo", true, "0123456789", Some("true"), None, Cadence::PRODUCTION, 1)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("PR 7 is a draft"), "{error}");
    assert!(error.contains("nothing was merged"), "{error}");
  }
}

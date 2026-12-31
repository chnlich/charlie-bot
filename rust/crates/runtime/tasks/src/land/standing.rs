//! The one owner of a landing's standing: whether main holds the commit that a landing record names, and the
//! record that every report and the delivery gate read for it.
//!
//! A state name never decides standing alone. Once a write has put the commit on main, the record names that commit,
//! and its state names the outcome: `landed` or `landed-no-ci` for a write that completed, `landing-error` for a
//! command that ended in error after its write. A `waiting` record whose commit main holds and that no queued command
//! observes is the crash between the write and the record of it: it settles here as `landed` or `landed-no-ci`, with no
//! CI read, since `scripts/release.sh` gates main's CI before any release. A record that names a landing on main, in a
//! landed state or as an unobserved write, and that main does not hold is written as a `landing-error` that says so,
//! so no reader reports it as landed. A probe git cannot answer is an error, never a verdict that main lacks the
//! commit.

use std::path::Path;
use std::time::Duration;

use charliebot_core::git::{ancestry_args, object_exists_args};

use super::applicability::{GateApplicability, gate_applicability};
use super::pre_land;
use super::record::{
  LandingRecord, STATE_CI_FAILED, STATE_CI_NOT_STARTED, STATE_CI_TIMEOUT, STATE_LANDED,
  STATE_LANDED_NO_CI, STATE_LANDING_ERROR, STATE_WAITING, write_queued_record,
};
use super::shared::{TaskLanding, fetch_base};
use crate::git::{self, GitProcError};
use crate::land_queue;
use crate::review_text;

/// The standing of a landing record in its repository.
pub(crate) struct Standing {
  /// The record as the owner settles it. Its state names what main holds.
  pub(crate) record: LandingRecord,
  /// Whether the repository's base holds `record.sha`.
  pub(crate) on_main: bool,
}

/// Settles `record` against main after a fetch of the base, and writes the record that main's state requires.
/// `armed` is the local head of the task's current `land` call: a queued command that was armed under that sha
/// observes the record too, since its record may name a commit that a squash or rebase gave the head.
pub(crate) async fn settle(
  ctx: &TaskLanding,
  record: LandingRecord,
  armed: Option<&str>,
) -> anyhow::Result<Standing> {
  let published = review_text::review_published_branch(&ctx.base_branch).to_string();
  let target = review_text::review_landing_target(&ctx.base_branch);
  fetch_base(&ctx.repo_path, &published).await?;
  let unobserved_wait = record.state == STATE_WAITING && !observed(ctx, &record.sha, armed).await?;
  if let Some(reason) = missing_from_main(&ctx.repo_path, &target, &record.sha).await? {
    if names_main_landing(&record, unobserved_wait) {
      let error = format!(
        "the record names {} as {}, but {target} does not hold it: {reason}",
        record.sha, record.state
      );
      let settled = LandingRecord {
        state: STATE_LANDING_ERROR.to_string(),
        error: Some(error),
        queue_ref: None,
        ..record
      };
      store(ctx, &settled)?;
      return Ok(Standing { record: settled, on_main: false });
    }
    return Ok(Standing { record, on_main: false });
  }
  // A `waiting` record that main holds is the crash between the write and the record of it: `pushed_at` marks a
  // record an older landing wrote between its push and its record write, and an unobserved wait marks one whose
  // command is gone. Either way the commit is on main, so the record settles as the landing it is, with no CI read.
  if record.state == STATE_WAITING && (record.pushed_at.is_some() || unobserved_wait) {
    let gated = matches!(
      gate_applicability(&ctx.repo_path, &ctx.worktree, &published, &record.sha).await?,
      GateApplicability::Applies
    );
    let state = if gated { STATE_LANDED } else { STATE_LANDED_NO_CI };
    let settled = LandingRecord { state: state.to_string(), ..record };
    store(ctx, &settled)?;
    // No command observes this landing, so no run of its holds the checkout; a `land` call waits for none.
    pre_land::remove_checkout(ctx, Duration::ZERO).await;
    tracing::info!(target: "charliebot_tasks", sha = %settled.sha, state = %settled.state, "land_standing_settled");
    return Ok(Standing { record: settled, on_main: true });
  }
  Ok(Standing { record, on_main: true })
}

/// The record a repeat `land` call returns and stores: `settle` against main, with any correction it writes.
pub(crate) async fn read_back(
  ctx: &TaskLanding,
  record: LandingRecord,
  armed: Option<&str>,
) -> anyhow::Result<LandingRecord> {
  let standing = settle(ctx, record, armed).await?;
  Ok(standing.record)
}

/// Whether a queued command observes the landing that `sha` names: its wake is registered under `sha` or under `armed`.
async fn observed(ctx: &TaskLanding, sha: &str, armed: Option<&str>) -> anyhow::Result<bool> {
  let wakes = ctx.queue_owner().pending().await?;
  Ok(
    land_queue::queued_command_pending(&wakes, sha)
      || armed.is_some_and(|armed| land_queue::queued_command_pending(&wakes, armed)),
  )
}

/// Whether a record names a landing on main: a landed state, a CI state of a write that reached main, or a write that
/// reached main and that no command observes. A head that the gate refused before its write has a CI state and no
/// write, so it names none; so does a `waiting` record before its write or a `landing-error` with no `pushed_at`.
fn names_main_landing(record: &LandingRecord, unobserved_wait: bool) -> bool {
  match record.state.as_str() {
    STATE_LANDED | STATE_LANDED_NO_CI => true,
    STATE_CI_FAILED | STATE_CI_TIMEOUT | STATE_CI_NOT_STARTED | STATE_LANDING_ERROR
    | STATE_WAITING => {
      record.pushed_at.is_some() && (record.state != STATE_WAITING || unobserved_wait)
    }
    _ => false,
  }
}

/// The reason `target` lacks `sha`, or `None` when it holds it. The probes read the repository's objects and do not
/// fetch: `fetch_base` has just fetched the base. A probe that cannot answer is an error, never a reason.
async fn missing_from_main(repo: &Path, target: &str, sha: &str) -> anyhow::Result<Option<String>> {
  if !git::is_commit_rev(sha) {
    return Ok(Some(format!("{sha} is not a git commit hash")));
  }
  if !probe(repo, &object_exists_args(sha)).await? {
    return Ok(Some(format!("the repository holds no object {sha}")));
  }
  if !probe(repo, &ancestry_args(sha, target)).await? {
    return Ok(Some(format!("{sha} is not an ancestor of {target}")));
  }
  Ok(None)
}

/// Runs git `args` in `repo`: `true` for exit 0, `false` for exit 1, which git uses for an absent object and for a
/// commit that is not an ancestor. Any other status, and a run that cannot start or times out, is an error.
async fn probe(repo: &Path, args: &[&str]) -> anyhow::Result<bool> {
  let proc = git::git_proc_bytes(repo, args, git::SUBPROCESS_GIT_READ_TIMEOUT_ASYNC)
    .await
    .map_err(|error| match error {
      GitProcError::TimedOut => anyhow::anyhow!("git {} timed out in {}", args[0], repo.display()),
      GitProcError::Spawn(error) => {
        anyhow::anyhow!("git {} did not start in {}: {error}", args[0], repo.display())
      }
    })?;
  match proc.returncode {
    0 => Ok(true),
    1 => Ok(false),
    code => anyhow::bail!(
      "git {} exited {code} in {}: {}",
      args[0],
      repo.display(),
      git::trimmed(&proc.stderr)
    ),
  }
}

/// Writes `settled` over the session's record while that record still names its sha. A newer `land` call that replaced
/// the record makes the write refused, and the caller fails, since the record it read is no longer the session's.
pub(super) fn store(ctx: &TaskLanding, settled: &LandingRecord) -> anyhow::Result<()> {
  if !write_queued_record(&ctx.session_dir, &settled.sha, settled)? {
    anyhow::bail!(
      "the landing record of {} in {} was replaced while it was settled; read it again",
      settled.sha,
      ctx.session_dir.display()
    );
  }
  Ok(())
}

#[cfg(test)]
mod tests;

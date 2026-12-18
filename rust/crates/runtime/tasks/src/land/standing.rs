//! The one owner of a landing's standing: whether main holds the commit that a landing record names, and the
//! record that every report and the delivery gate read for it.
//!
//! A state name never decides standing alone. Once a write has put the commit on main (`pushed_at` is set), the record
//! names that commit, and its state names the CI outcome, so `ci-failed`, `ci-timeout`, `ci-not-started` and
//! `landing-error` are landings on main with a terminal CI state. Records are re-read against main here: a `waiting`
//! record that no queued command observes, and a `landing-error` after its write, because the command that wrote it
//! ended and nothing else will judge its CI. A `ci-timeout` or `ci-not-started` record is read again by a review run's
//! completion (`settle_completed`) and by a repeated `land` call (`read_back`). A record that names a landing on main,
//! in a landed or CI state or as an unobserved write, and that main does not hold is written as a `landing-error` that
//! says so, so no reader reports it as landed. A probe git cannot answer is an error, never a verdict that main lacks
//! the commit.

use std::path::Path;

use charliebot_core::git::{ancestry_args, object_exists_args};

use super::completion_reread;
use super::main_verdict;
use super::post_merge::{self, Read};
use super::rate_reread;
use super::record::{
  LandingRecord, STATE_CI_FAILED, STATE_CI_NOT_STARTED, STATE_CI_TIMEOUT, STATE_LANDED, STATE_LANDED_NO_CI,
  STATE_LANDING_ERROR, STATE_WAITING, write_queued_record,
};
use super::shared::{LandRemote, TaskLanding, fetch_base};
use super::watch_clock::RateLimited;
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

/// Require that the published base still contains a commit an earlier landing verified there.
pub(crate) async fn require_main_commit(ctx: &TaskLanding, sha: &str) -> anyhow::Result<()> {
  let published = review_text::review_published_branch(&ctx.base_branch).to_string();
  let target = review_text::review_landing_target(&ctx.base_branch);
  fetch_base(&ctx.repo_path, &published).await?;
  if let Some(reason) = missing_from_main(&ctx.repo_path, &target, sha).await? {
    anyhow::bail!("main does not hold the recorded commit {sha}: {reason}");
  }
  Ok(())
}

/// Settles `record` against main after a fetch of the base, and writes the record that main's state requires.
/// `armed` is the local head of the task's current `land` call: a queued command that was armed under that sha
/// observes the record too, since its record may name a commit that a squash or rebase gave the head.
pub(crate) async fn settle<R: LandRemote>(
  remote: &R,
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
      let error =
        format!("the record names {} as {}, but {target} does not hold it: {reason}", record.sha, record.state);
      let settled =
        LandingRecord { state: STATE_LANDING_ERROR.to_string(), error: Some(error), queue_ref: None, ..record };
      store(ctx, &settled)?;
      return Ok(Standing { record: settled, on_main: false });
    }
    return Ok(Standing { record, on_main: false });
  }
  let failed_write = record.state == STATE_LANDING_ERROR && record.pushed_at.is_some();
  if unobserved_wait || failed_write {
    return judge(remote, ctx, record).await;
  }
  Ok(Standing { record, on_main: true })
}

/// `settle` for the completion of a review run. A record whose CI watch ended before the CI settled, on a commit that
/// main holds, is read again by the landing's rule (`completion_reread`), and the record that the read leaves is
/// stored.
pub(crate) async fn settle_completed<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  record: LandingRecord,
  armed: Option<&str>,
) -> anyhow::Result<Standing> {
  let standing = settle(remote, ctx, record, armed).await?;
  if !standing.on_main || !completion_reread::applies(&standing.record) {
    return Ok(standing);
  }
  let record = completion_reread::read(remote, ctx, standing.record, false).await?;
  store(ctx, &record)?;
  Ok(Standing { record, on_main: true })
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
    STATE_CI_FAILED | STATE_CI_TIMEOUT | STATE_CI_NOT_STARTED | STATE_LANDING_ERROR | STATE_WAITING => {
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
  let proc =
    git::git_proc_bytes(repo, args, git::SUBPROCESS_GIT_READ_TIMEOUT_ASYNC).await.map_err(|error| match error {
      GitProcError::TimedOut => anyhow::anyhow!("git {} timed out in {}", args[0], repo.display()),
      GitProcError::Spawn(error) => {
        anyhow::anyhow!("git {} did not start in {}: {error}", args[0], repo.display())
      }
    })?;
  match proc.returncode {
    0 => Ok(true),
    1 => Ok(false),
    code => anyhow::bail!("git {} exited {code} in {}: {}", args[0], repo.display(), git::trimmed(&proc.stderr)),
  }
}

/// Judges the CI of a record whose commit main holds and no command observes, and writes the state that the
/// judgment gives: `landed`, or `ci-failed` with its failures; `ci-timeout` naming the runs still pending;
/// `landing-error` naming the cause when the judgment cannot be read. A rate limit on the read holds the record for a
/// re-read at the reset instead (`rate_reread::hold`).
async fn judge<R: LandRemote>(remote: &R, ctx: &TaskLanding, record: LandingRecord) -> anyhow::Result<Standing> {
  let settled = match post_merge::read_verdict(remote, ctx, &record).await {
    Ok(Read::Judged { verdict, head, testers }) => post_merge::judged_record(record, &head, &testers, &verdict),
    Ok(Read::Pending { detail, head, .. }) => {
      LandingRecord { error: Some(detail), ..post_merge::with_checks(record, STATE_CI_TIMEOUT, &head) }
    }
    Err(error) => match error.downcast_ref::<RateLimited>() {
      Some(limited) => rate_reread::hold(ctx, record, limited, false).await?.record,
      None => post_merge::errored(record, &error),
    },
  };
  store(ctx, &settled)?;
  tracing::info!(target: "charliebot_tasks", sha = %settled.sha, state = %settled.state, "land_standing_judged");
  Ok(Standing { record: settled, on_main: true })
}

/// The wake of a landing whose write reached main: reads its CI once by the landing's rule (`completion_reread::read`),
/// and stores the record that the read leaves. A read that still runs arms the next wake itself, so a wake holds no
/// process. A main that does not hold the commit is an error, which the queued command ends as `landing-error`.
pub(crate) async fn wake_reread<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  record: LandingRecord,
) -> anyhow::Result<LandingRecord> {
  let published = review_text::review_published_branch(&ctx.base_branch).to_string();
  let target = review_text::review_landing_target(&ctx.base_branch);
  fetch_base(&ctx.repo_path, &published).await?;
  if let Some(reason) = missing_from_main(&ctx.repo_path, &target, &record.sha).await? {
    anyhow::bail!("main does not hold the recorded commit {}: {reason}", record.sha);
  }
  let record = completion_reread::read(remote, ctx, record, true).await?;
  store(ctx, &record)?;
  Ok(record)
}

/// The record a repeat `land` call returns and stores. A `ci-timeout` or `ci-not-started` record on main is judged by
/// the completion's rule (`completion_reread::read`). Any other record that needs a judgment
/// (`main_verdict::needs_reread`) is judged once by the same main verdict and replaced-run notes
/// (`post_merge::judged_record`), so its new failures are the ones the fix round must answer. Either way the CI is
/// read once, and the record keeps the notes of its verdict runs.
pub(crate) async fn read_back<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  record: LandingRecord,
  armed: Option<&str>,
) -> anyhow::Result<LandingRecord> {
  let standing = settle(remote, ctx, record, armed).await?;
  if !standing.on_main {
    return Ok(standing.record);
  }
  let judged = if completion_reread::applies(&standing.record) {
    completion_reread::read(remote, ctx, standing.record, false).await?
  } else if main_verdict::needs_reread(&standing.record) {
    match post_merge::read_verdict(remote, ctx, &standing.record).await? {
      Read::Judged { verdict, head, testers } => post_merge::judged_record(standing.record, &head, &testers, &verdict),
      Read::Pending { detail, .. } => anyhow::bail!("{detail}; read the record again when it settles"),
    }
  } else {
    return Ok(standing.record);
  };
  store(ctx, &judged)?;
  Ok(judged)
}

/// Writes `settled` over the session's record while that record still names its sha. A newer `land` call that replaced
/// the record makes the write refused, and the caller fails, since the record it read is no longer the session's.
pub(super) fn store(ctx: &TaskLanding, settled: &LandingRecord) -> anyhow::Result<()> {
  // The new failures of a record are read back from GitHub, never stored (`LandingRecord::new_failures`).
  let stored = LandingRecord { new_failures: None, ..settled.clone() };
  if !write_queued_record(&ctx.session_dir, &stored.sha, &stored)? {
    anyhow::bail!(
      "the landing record of {} in {} was replaced while it was settled; read it again",
      stored.sha,
      ctx.session_dir.display()
    );
  }
  Ok(())
}

#[cfg(test)]
mod tests;

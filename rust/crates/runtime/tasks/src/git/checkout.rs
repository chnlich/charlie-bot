//! The second half of a worktree add, and the removal of a worktree that did not get through it. `git worktree add
//! --no-checkout` makes the record and the branch under the repository's worktree lock. The files and the
//! `post-checkout` hook follow here, after its release.
//!
//! Until they end, a marker file in the worktree's git directory says that the worktree is unfinished, and the adder
//! holds the worktree's own directory lock. A marked worktree whose lock is free was left by a stopped adder.
//! Lock order: the directory lock, then the repository's. An adder takes the directory lock while it still holds the
//! repository's, and only without waiting.

use std::fs::{self, File};
use std::path::Path;
use std::time::Duration;

use anyhow::anyhow;
use charliebot_core::git::{heads_ref, program_command_in};
use charliebot_core::git_dirs::linked_git_dir;
use nix::fcntl::{Flock, FlockArg};

use super::*;

/// The marker file in the git directory of a worktree whose checkout has not ended.
const PENDING_MARKER_NAME: &str = "charliebot-checkout-pending";

/// The `post-checkout` hook as a plain `git worktree add` runs it: at the worktree's root with no `GIT_DIR`, which `git
/// hook run` would set. Git appends the alias's arguments to the last word.
const HOOK_ALIAS: &str = "alias.charliebot-post-checkout=!unset GIT_DIR GIT_WORK_TREE; \
hook=$(git rev-parse --git-path hooks/post-checkout) || exit 1; test -x \"$hook\" || exit 0; exec \"$hook\"";

/// Whether the worktree at `wt_path` is one whose checkout never ended, or has not ended yet. A caller that would use
/// an existing directory asks first.
pub fn checkout_is_unfinished(wt_path: &Path) -> bool {
  checkout_pending(wt_path)
}

pub(super) fn checkout_pending(wt_path: &Path) -> bool {
  linked_git_dir(&wt_path.join(GIT_DIR_NAME)).is_ok_and(|git_dir| {
    // A stop after --no-checkout can precede mark_pending. Recover that empty directory
    // only when Git has no index and there are no user files to discard.
    git_dir.join(PENDING_MARKER_NAME).exists()
      || (matches!(git_dir.join("index").try_exists(), Ok(false))
        && fs::read_dir(wt_path).is_ok_and(|mut entries| {
          entries.all(|entry| entry.is_ok_and(|file| file.file_name() == GIT_DIR_NAME))
        }))
  })
}

/// Add a detached worktree of `repo_path` at `wt_path` on `rev`. The caller's `lock` covers the record alone.
pub(crate) async fn git_add_detached_releasing(
  lock: RepoWorktreeLock,
  repo_path: &Path,
  wt_path: &Path,
  rev: &str,
) -> anyhow::Result<()> {
  let wt_text = wt_path.display().to_string();
  let mut args = worktree_add_detached_args(&wt_text, rev).to_vec();
  args.insert(2, "--no-checkout");
  let proc =
    git_proc_bytes(repo_path, &args, subprocess_git_write_timeout()).await.map_err(|error| {
      match error {
        GitProcError::TimedOut => anyhow!(
          "git worktree add timed out after {}s for {wt_text}",
          secs_text(subprocess_git_write_timeout())
        ),
        GitProcError::Spawn(error) => anyhow!("git worktree add failed to spawn: {error}"),
      }
    })?;
  anyhow::ensure!(
    proc.returncode == 0,
    "git worktree add --detach {wt_text} {rev} failed in {}: {}",
    repo_path.display(),
    trimmed(&proc.stderr)
  );
  finish_checkout(repo_path, lock, wt_path, None).await
}

/// Write the files of the worktree that `git worktree add --no-checkout` just made at `wt_path`, and run its hook,
/// with `lock` released. A failure removes the worktree and `new_branch`, the branch this add created and the commit it
/// started at, then returns git's error.
pub(super) async fn finish_checkout(
  repo_path: &Path,
  lock: RepoWorktreeLock,
  wt_path: &Path,
  new_branch: Option<(&str, &str)>,
) -> anyhow::Result<()> {
  let held = mark_pending(wt_path);
  drop(lock);
  let outcome = match &held {
    Ok(_) => write_files(wt_path).await,
    Err(error) => Err(anyhow!("{error:#}")),
  };
  match outcome {
    Ok(()) => Ok(()),
    Err(error) => {
      if let Err(cleanup) = discard_worktree(repo_path, wt_path, new_branch).await {
        return Err(
          error.context(format!("the cleanup of {} failed: {cleanup:#}", wt_path.display())),
        );
      }
      Err(error)
    }
  }
}

/// The lock of an open worktree directory (see `worktree_lock`), or an error when another holder has it.
fn try_lock_directory(directory: File) -> nix::Result<Flock<File>> {
  Flock::lock(directory, FlockArg::LockExclusiveNonblock).map_err(|(_, errno)| errno)
}

/// Mark the worktree unfinished and take its directory lock.
fn mark_pending(wt_path: &Path) -> anyhow::Result<Flock<File>> {
  let text = wt_path.display();
  let directory = File::open(wt_path).with_context(|| format!("cannot open {text}"))?;
  let directory = try_lock_directory(directory).with_context(|| format!("cannot lock {text}"))?;
  let git_dir = linked_git_dir(&wt_path.join(GIT_DIR_NAME))
    .with_context(|| format!("cannot find the git directory of {text}"))?;
  fs::write(git_dir.join(PENDING_MARKER_NAME), "")
    .with_context(|| format!("cannot mark {text} unfinished"))?;
  Ok(directory)
}

/// The two steps of `git worktree add` after the record, then the end of the mark.
async fn write_files(wt_path: &Path) -> anyhow::Result<()> {
  let limit = subprocess_git_checkout_timeout();
  run_in(wt_path, &["reset", "--hard", "--no-recurse-submodules", "--quiet"], limit, "checkout")
    .await?;
  let head = git_rev_parse(wt_path, "HEAD").await.context("the new worktree has no HEAD")?;
  let none = "0".repeat(head.len());
  let hook = ["-c", HOOK_ALIAS, "charliebot-post-checkout", &none, &head, "1"];
  run_in(wt_path, &hook, limit, "post-checkout hook").await?;
  let git_dir = linked_git_dir(&wt_path.join(GIT_DIR_NAME))?;
  fs::remove_file(git_dir.join(PENDING_MARKER_NAME))
    .with_context(|| format!("cannot mark {} finished", wt_path.display()))?;
  Ok(())
}

/// Run git in the new worktree, in a process group of its own so the limit ends its filters and hooks too. It drops
/// an inherited `GIT_DIR`, which would turn the reset on another checkout.
async fn run_in(wt_path: &Path, args: &[&str], limit: Duration, what: &str) -> anyhow::Result<()> {
  let mut command = program_command_in(wt_path);
  command.args(args);
  let output = charliebot_core::git::command_output_in_own_group_within(command, limit)
    .await
    .with_context(|| format!("git {what} failed to spawn in {}", wt_path.display()))?
    .ok_or_else(|| {
      anyhow!("git {what} timed out after {}s in {}", secs_text(limit), wt_path.display())
    })?;
  anyhow::ensure!(
    output.status.success(),
    "git {what} failed in {}: {}",
    wt_path.display(),
    trimmed(&output.stderr)
  );
  Ok(())
}

/// Run one git command of a worktree operation, failing with `what` in the error when git refuses it.
pub(super) async fn run_worktree_git(
  repo_path: &Path,
  args: &[&str],
  what: &str,
) -> anyhow::Result<()> {
  let proc = match git_proc_bytes(repo_path, args, subprocess_git_write_timeout()).await {
    Ok(proc) => proc,
    Err(GitProcError::TimedOut) => {
      anyhow::bail!(
        "git worktree command timed out after {}s while {what}",
        secs_text(subprocess_git_write_timeout())
      )
    }
    Err(GitProcError::Spawn(error)) => {
      anyhow::bail!("git worktree command failed to spawn while {what}: {error}")
    }
  };
  if proc.returncode != 0 {
    anyhow::bail!("git worktree command failed while {what}: {}", trimmed(&proc.stderr));
  }
  Ok(())
}

/// The files of a worktree whose record is gone.
pub(super) struct CheckoutRemoval(SetAside);

impl CheckoutRemoval {
  /// Drop the record of the unfinished worktree at `wt_path` that no adder works on. The caller holds the
  /// repository's lock and deletes the files after its release.
  pub(super) async fn take_abandoned(repo_path: &Path, wt_path: &Path) -> anyhow::Result<Self> {
    let text = wt_path.display();
    let directory = File::open(wt_path).with_context(|| format!("cannot open {text}"))?;
    drop(
      try_lock_directory(directory)
        .with_context(|| format!("another process is still checking out {text}"))?,
    );
    Self::take(repo_path, wt_path).await
  }

  async fn take(repo_path: &Path, wt_path: &Path) -> anyhow::Result<Self> {
    let text = wt_path.display().to_string();
    let aside = SetAside::take(wt_path)?.with_context(|| format!("{text} is gone"))?;
    if let Err(error) =
      run_worktree_git(repo_path, &worktree_remove_forced_args(&text), &format!("removing {text}"))
        .await
    {
      aside.restore().with_context(|| format!("cannot put {text} back"))?;
      return Err(error);
    }
    Ok(Self(aside))
  }

  pub(super) async fn delete(self) -> anyhow::Result<()> {
    delete_set_aside(self.0).await
  }
}

/// Remove a worktree that this process could not finish, with the branch its add created.
async fn discard_worktree(
  repo_path: &Path,
  wt_path: &Path,
  new_branch: Option<(&str, &str)>,
) -> anyhow::Result<()> {
  let lock = repo_worktree_lock::lock(repo_path).await?;
  let removal = CheckoutRemoval::take(repo_path, wt_path).await?;
  if let Some((branch, tip)) = new_branch {
    // `update-ref` deletes only a branch that still reads `tip`.
    let reference = heads_ref(branch);
    run_worktree_git(
      repo_path,
      &["update-ref", "-d", &reference, tip],
      &format!("deleting {branch}"),
    )
    .await?;
  }
  drop(lock);
  removal.delete().await
}

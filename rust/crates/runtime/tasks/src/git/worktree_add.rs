//! Adding a worktree at a resolved start point. Both entry points live here, so `git.rs` only re-exports them: it
//! never calls either by name, and the module-cycle rule holds. `git_create_worktree` resolves and adds in one call; a
//! caller that must judge the resolution before the worktree exists resolves it with `resolve_base_branch`, then calls
//! `git_add_worktree`. The retry helpers stay in `git.rs`.

use std::path::Path;

use super::checkout::{CheckoutRemoval, checkout_pending, finish_checkout, run_worktree_git};
use super::*;

/// Create a git worktree and fail loudly if git reports an error.
///
/// Resolves the start-point via [`resolve_base_branch`] so that a stale local copy of
/// `<base_branch>` can never silently become a worker's base; ambiguous input raises
/// [`BaseBranchResolutionError`] before any worktree is created. *remote_tip* forwards there.
pub async fn git_create_worktree(
  repo_path: &Path,
  base_branch: &str,
  branch_name: &str,
  wt_path: &Path,
  remote_tip: Option<&str>,
) -> anyhow::Result<BaseResolution> {
  let resolution = resolve_base_branch(repo_path, base_branch, remote_tip).await?;
  git_add_worktree(repo_path, &resolution, branch_name, wt_path).await?;
  Ok(resolution)
}

/// Attach a worktree at `wt_path` to the existing local branch `branch_name`. Git prunes first: the registration of a
/// worktree whose directory is gone would make git refuse the branch as checked out elsewhere. The branch keeps its
/// commits; nothing is reset. A worktree that a stopped attempt left unfinished at the path is replaced.
pub async fn git_attach_worktree(
  repo_path: &Path,
  branch_name: &str,
  wt_path: &Path,
) -> anyhow::Result<()> {
  let lock = repo_worktree_lock::lock(repo_path).await?;
  let abandoned = if checkout_pending(wt_path) {
    Some(CheckoutRemoval::take_abandoned(repo_path, wt_path).await?)
  } else {
    None
  };
  run_worktree_git(
    repo_path,
    &worktree_prune_args(),
    &format!("pruning worktrees before {branch_name}"),
  )
  .await?;
  let wt_text = wt_path.display().to_string();
  let add = no_checkout(&worktree_add_existing_branch_args(&wt_text, branch_name));
  run_worktree_git(repo_path, &add, &format!("attaching {branch_name} at {wt_text}")).await?;
  let finished = finish_checkout(repo_path, lock, wt_path, None).await;
  if let Some(abandoned) = abandoned {
    abandoned.delete().await?;
  }
  finished
}

/// Create a throwaway worktree at `wt_path` with a detached HEAD on `rev`: what is committed there reaches no branch.
/// A worktree that an earlier attempt left at the path is replaced.
pub async fn git_add_detached_worktree(
  repo_path: &Path,
  rev: &str,
  wt_path: &Path,
) -> anyhow::Result<()> {
  let lock = repo_worktree_lock::lock(repo_path).await?;
  let old = remove_detached(repo_path, wt_path).await?;
  let added = git_add_detached_releasing(lock, repo_path, wt_path, rev).await;
  if let Some(old) = old {
    delete_set_aside(old).await?;
  }
  added
}

/// Remove a throwaway worktree with everything in it. An absent one is left as it is.
pub async fn git_remove_detached_worktree(repo_path: &Path, wt_path: &Path) -> anyhow::Result<()> {
  let lock = repo_worktree_lock::lock(repo_path).await?;
  let old = remove_detached(repo_path, wt_path).await?;
  drop(lock);
  if let Some(old) = old {
    delete_set_aside(old).await?;
  }
  Ok(())
}

/// Drop the record of a throwaway worktree, for a caller that holds the repository's worktree lock. It returns the
/// files, for the caller to delete after the release.
async fn remove_detached(repo_path: &Path, wt_path: &Path) -> anyhow::Result<Option<SetAside>> {
  let wt_text = wt_path.display().to_string();
  let aside = SetAside::take(wt_path)?;
  if aside.is_some() {
    let remove = worktree_remove_forced_args(&wt_text);
    if let Err(error) = run_worktree_git(repo_path, &remove, &format!("removing {wt_text}")).await {
      if let Some(aside) = aside {
        aside.restore().with_context(|| format!("cannot put {wt_text} back"))?;
      }
      return Err(error);
    }
  }
  run_worktree_git(repo_path, &worktree_prune_args(), &format!("pruning after {wt_text}")).await?;
  Ok(aside)
}

/// Whether the worktree still reads the tip of `work_branch` with no changed and no untracked file.
pub async fn git_worktree_unchanged(wt_path: &Path, work_branch: &str) -> anyhow::Result<bool> {
  let args = ["status", "--porcelain"];
  let (ok, status, error) =
    git_stdout(wt_path, &args, SUBPROCESS_GIT_READ_TIMEOUT_ASYNC, "git status").await;
  anyhow::ensure!(ok, "git status failed in {}: {error}", wt_path.display());
  let tip = git_rev_parse(wt_path, work_branch).await.context("the work branch has no tip")?;
  Ok(status.is_empty() && git_rev_parse(wt_path, "HEAD").await == Some(tip))
}

/// Whether the local branch exists. Git exits 1 for a missing ref, and any other failure is an
/// error, so a git failure never reads as an absent branch.
pub(crate) async fn local_branch_exists(
  repo_path: &Path,
  branch_name: &str,
) -> anyhow::Result<bool> {
  let reference = heads_ref(branch_name);
  let args = ref_exists_args(&reference);
  let proc =
    git_proc_bytes(repo_path, &args, SUBPROCESS_GIT_READ_TIMEOUT_ASYNC).await.map_err(|error| {
      anyhow::anyhow!(
        "git show-ref {reference} failed in {}: {}",
        repo_path.display(),
        error.text()
      )
    })?;
  match proc.returncode {
    0 => Ok(true),
    1 => Ok(false),
    code => anyhow::bail!(
      "git show-ref {reference} exited {code} in {}: {}",
      repo_path.display(),
      trimmed(&proc.stderr)
    ),
  }
}

/// Create the worktree of `branch_name` at the start point that `resolution` names. A caller that must judge the
/// resolution before the worktree exists resolves the base first, then calls this.
pub async fn git_add_worktree(
  repo_path: &Path,
  resolution: &BaseResolution,
  branch_name: &str,
  wt_path: &Path,
) -> anyhow::Result<()> {
  let base_branch = resolution.canonical.as_str();
  let start_point = resolution.start_point.clone();
  // Held across the retries, so no other add that CharlieBot runs creates the branch between two attempts.
  let lock = repo_worktree_lock::lock(repo_path).await?;
  // The tip of a branch that an attempt of this call creates; `None` when the branch exists already.
  let created_tip = if local_branch_exists(repo_path, branch_name).await? {
    None
  } else {
    git_rev_parse(repo_path, &start_point).await
  };
  let mut attempt = 1;
  loop {
    let outcome = git_proc_bytes(
      repo_path,
      &no_checkout(&worktree_add_new_branch_args(
        branch_name,
        &wt_path.display().to_string(),
        &start_point,
      )),
      subprocess_git_write_timeout(),
    )
    .await;
    let proc = match outcome {
      Ok(proc) => proc,
      Err(GitProcError::TimedOut) => {
        anyhow::bail!(
          "git worktree add timed out after {}s for {branch_name}",
          secs_text(subprocess_git_write_timeout())
        )
      }
      Err(GitProcError::Spawn(error)) => anyhow::bail!("git worktree add failed to spawn: {error}"),
    };
    if proc.returncode == 0 {
      break;
    }
    let out = trimmed(&proc.stdout);
    let err = trimmed(&proc.stderr);
    let transient = WORKTREE_LOCK_RETRY_MARKERS
      .iter()
      .any(|marker| format!("{out}\n{err}").to_lowercase().contains(marker));
    if !transient || attempt == WORKTREE_ADD_ATTEMPTS {
      tracing::error!(
        target: "charliebot_tasks",
        repo = %repo_path.display(),
        branch = branch_name,
        worktree = %wt_path.display(),
        base_branch,
        start_point,
        stdout = %out,
        stderr = %err,
        returncode = proc.returncode,
        "worktree_create_failed"
      );
      anyhow::bail!(
        "git worktree add failed for {branch_name}: {}",
        if !err.is_empty() {
          err
        } else if !out.is_empty() {
          out
        } else {
          "unknown error".to_string()
        }
      );
    }
    let backoff = worktree_retry_backoff(attempt);
    tracing::warn!(
      target: "charliebot_tasks",
      repo = %repo_path.display(),
      branch = branch_name,
      attempt,
      backoff_s = backoff.as_secs_f64(),
      stderr = %if err.is_empty() { out } else { err },
      "worktree_add_retry"
    );
    tokio::time::sleep(backoff).await;
    // Git creates the branch before it sets up the worktree, so a failed attempt can leave it behind.
    if let Some(tip) = &created_tip
      && local_branch_exists(repo_path, branch_name).await?
    {
      // `update-ref` deletes only a branch that still reads `tip`.
      let reference = heads_ref(branch_name);
      run_worktree_git(
        repo_path,
        &["update-ref", "-d", &reference, tip],
        &format!("deleting {branch_name}, left by a failed attempt"),
      )
      .await?;
    }
    attempt += 1;
  }
  let branch = created_tip.as_deref().map(|tip| (branch_name, tip));
  finish_checkout(repo_path, lock, wt_path, branch).await?;
  tracing::info!(
    target: "charliebot_tasks",
    repo = %repo_path.display(),
    base = base_branch,
    canonical = %resolution.canonical,
    start_point = %start_point,
    resolution = %resolution.detail,
    worktree = %wt_path.display(),
    "git_worktree_created"
  );
  Ok(())
}

/// The arguments of a `git worktree add` that writes no file: [`finish_checkout`] writes them.
fn no_checkout<'a>(add: &[&'a str]) -> Vec<&'a str> {
  let mut args = add.to_vec();
  args.insert(2, "--no-checkout");
  args
}

//! Adding a worktree at a resolved start point. Both entry points live here, so `git.rs` only re-exports them: it
//! never calls either by name, and the module-cycle rule holds. `git_create_worktree` resolves and adds in one call; a
//! caller that must judge the resolution before the worktree exists resolves it with `resolve_base_branch`, then calls
//! `git_add_worktree`. The retry helpers stay in `git.rs`.

use std::path::Path;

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
/// commits; nothing is reset.
pub async fn git_attach_worktree(
  repo_path: &Path,
  branch_name: &str,
  wt_path: &Path,
) -> anyhow::Result<()> {
  let _lock = repo_worktree_lock::lock(repo_path).await?;
  run_worktree_git(
    repo_path,
    &worktree_prune_args(),
    &format!("pruning worktrees before {branch_name}"),
  )
  .await?;
  let wt_text = wt_path.display().to_string();
  let add = worktree_add_existing_branch_args(&wt_text, branch_name);
  run_worktree_git(repo_path, &add, &format!("attaching {branch_name} at {wt_text}")).await
}

/// Create a throwaway worktree at `wt_path` with a detached HEAD on `rev`: what is committed there reaches no branch.
/// A worktree that an earlier attempt left at the path is replaced.
pub async fn git_add_detached_worktree(
  repo_path: &Path,
  rev: &str,
  wt_path: &Path,
) -> anyhow::Result<()> {
  let wt_text = wt_path.display().to_string();
  let _lock = repo_worktree_lock::lock(repo_path).await?;
  remove_detached(repo_path, wt_path).await?;
  run_worktree_git(
    repo_path,
    &["worktree", "add", "--detach", &wt_text, rev],
    &format!("adding {wt_text}"),
  )
  .await
}

/// Remove a throwaway worktree with everything in it. An absent one is left as it is.
pub async fn git_remove_detached_worktree(repo_path: &Path, wt_path: &Path) -> anyhow::Result<()> {
  let _lock = repo_worktree_lock::lock(repo_path).await?;
  remove_detached(repo_path, wt_path).await
}

/// [`git_remove_detached_worktree`] for a caller that holds the repository's worktree lock.
async fn remove_detached(repo_path: &Path, wt_path: &Path) -> anyhow::Result<()> {
  let wt_text = wt_path.display().to_string();
  if wt_path.exists() {
    run_worktree_git(
      repo_path,
      &["worktree", "remove", "--force", &wt_text],
      &format!("removing {wt_text}"),
    )
    .await?;
  }
  run_worktree_git(repo_path, &worktree_prune_args(), &format!("pruning after {wt_text}")).await
}

/// Whether the worktree still reads `tip` with no changed and no untracked file.
pub async fn git_worktree_unchanged(wt_path: &Path, tip: &str) -> anyhow::Result<bool> {
  let read = async |args: &[&str]| {
    let (ok, out, error) =
      super::git_stdout(wt_path, args, SUBPROCESS_GIT_READ_TIMEOUT_ASYNC, args[0]).await;
    anyhow::ensure!(ok, "git {} failed in {}: {error}", args[0], wt_path.display());
    Ok::<_, anyhow::Error>(out)
  };
  let head = read(&["rev-parse", "HEAD"]).await?;
  let status = read(&["status", "--porcelain"]).await?;
  Ok(head.trim() == tip && status.trim().is_empty())
}

/// Whether the local branch exists. A git that does not answer is an error, never an absent branch.
async fn local_branch_exists(repo_path: &Path, branch_name: &str) -> anyhow::Result<bool> {
  let reference = heads_ref(branch_name);
  let args = ["show-ref", "--verify", "--quiet", &reference];
  let proc = git_proc_bytes(repo_path, &args, SUBPROCESS_GIT_READ_TIMEOUT_ASYNC)
    .await
    .map_err(|error| anyhow::anyhow!("git show-ref {reference} failed: {}", error.text()))?;
  match proc.returncode {
    0 => Ok(true),
    1 => Ok(false),
    code => anyhow::bail!("git show-ref {reference} exited {code}: {}", trimmed(&proc.stderr)),
  }
}

/// Run one git command of a worktree operation, failing with `what` in the error when git refuses it.
async fn run_worktree_git(repo_path: &Path, args: &[&str], what: &str) -> anyhow::Result<()> {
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
  let _lock = repo_worktree_lock::lock(repo_path).await?;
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
      &worktree_add_new_branch_args(branch_name, &wt_path.display().to_string(), &start_point),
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
    // Git creates the branch before it writes the upstream config, so a failed attempt can leave it behind.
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

//! Adding a worktree at a resolved start point. Both entry points live here, so `git.rs` only re-exports them: it
//! never calls either by name, and the module-cycle rule holds. `git_create_worktree` resolves and adds in one call; a
//! caller that must judge the resolution before the worktree exists resolves it with `resolve_base_branch`, then calls
//! `git_add_worktree`. The retry and lock helpers stay in `git.rs`.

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
  let add_lock = worktree_add_lock(repo_path);
  let mut attempt = 1;
  loop {
    let outcome = {
      let _permit = add_lock.lock().await;
      git_proc_bytes(
        repo_path,
        &worktree_add_new_branch_args(branch_name, &wt_path.display().to_string(), &start_point),
        subprocess_git_write_timeout(),
      )
      .await
    };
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
    let transient =
      WORKTREE_LOCK_RETRY_MARKERS.iter().any(|marker| format!("{out}\n{err}").to_lowercase().contains(marker));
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

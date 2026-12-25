//! The detach step for a kept worktree: once its run ends, its HEAD leaves the task branch, so the branch is free for
//! other checkouts.
//!
//! The commit and the files stay as they are. A worktree the step cannot detach is skipped and logged once with the
//! reason: its directory is gone, its `.git` record is gone (so the detach is already done), or its HEAD names a branch
//! with no commit yet. A detach that fails after another step removed the worktree is the same skip; any other failed
//! detach is logged with git's error. Neither changes a task outcome.

use std::path::Path;

use charliebot_core::git::GIT_DIR_NAME;

use crate::git::{GitProcError, SUBPROCESS_GIT_READ_TIMEOUT_ASYNC, git_proc_bytes, trimmed};

/// Why the worktree is gone for the detach — its directory or its own `.git` record missing — or `None` while both
/// exist. The check before the detach and the check after a failed one share it; the second runs no git command.
fn gone_reason(wt_path: &Path) -> Option<&'static str> {
  if !wt_path.exists() {
    return Some("worktree directory is missing");
  }
  // The worktree's own `.git` record. Without it git would search the parent directories and detach an enclosing
  // repository's HEAD instead; with it gone, this directory has no checkout of its own left to detach.
  if !wt_path.join(GIT_DIR_NAME).exists() {
    return Some("git record is missing, so the detach is already done");
  }
  None
}

/// Why a kept worktree's detach is skipped, or `None` when the detach should run.
async fn skip_reason(wt_path: &Path) -> Option<&'static str> {
  if let Some(reason) = gone_reason(wt_path) {
    return Some(reason);
  }
  match git_proc_bytes(
    wt_path,
    &["rev-parse", "--verify", "-q", "HEAD"],
    SUBPROCESS_GIT_READ_TIMEOUT_ASYNC,
  )
  .await
  {
    Ok(proc) if proc.returncode == 0 => None,
    // Exit 1 with no output: HEAD names a branch that has no commit yet, so there is nothing to detach at.
    Ok(proc) if proc.returncode == 1 => Some("HEAD has no commit yet"),
    // Any other failure runs into the detach below, which logs git's error.
    Ok(_) | Err(_) => None,
  }
}

fn log_skipped(owner_id: &str, wt_path: &Path, reason: &'static str) {
  tracing::warn!(
    target: "charliebot_tasks",
    thread_id = owner_id,
    worktree = %wt_path.display(),
    reason,
    "kept_worktree_detach_skipped"
  );
}

/// Detach a kept worktree's HEAD at the commit it holds, so its branch is free for other checkouts.
pub async fn detach_kept_worktree(wt_path: &Path, owner_id: &str) {
  if let Some(reason) = skip_reason(wt_path).await {
    log_skipped(owner_id, wt_path, reason);
    return;
  }
  // A detached HEAD holds no branch. `checkout --detach` would move nothing and still check every file of the worktree,
  // at each boot's replay of an ended review. `symbolic-ref` reads HEAD alone and exits 1 on a detached one.
  if let Ok(proc) =
    git_proc_bytes(wt_path, &["symbolic-ref", "-q", "HEAD"], SUBPROCESS_GIT_READ_TIMEOUT_ASYNC)
      .await
    && proc.returncode == 1
  {
    return;
  }
  let error =
    match git_proc_bytes(wt_path, &["checkout", "--detach"], SUBPROCESS_GIT_READ_TIMEOUT_ASYNC)
      .await
    {
      Ok(proc) if proc.returncode == 0 => return,
      Ok(proc) => trimmed(&proc.stderr),
      Err(GitProcError::TimedOut) => "git checkout --detach timed out".to_string(),
      Err(GitProcError::Spawn(error)) => error.to_string(),
    };
  // A removal that lands while the checkout runs fails it; the gone worktree is then the skip the check before the
  // detach gives for the same state, not a detach failure.
  if let Some(reason) = gone_reason(wt_path) {
    log_skipped(owner_id, wt_path, reason);
    return;
  }
  tracing::error!(
    target: "charliebot_tasks",
    thread_id = owner_id,
    worktree = %wt_path.display(),
    error = %error,
    "kept_worktree_detach_failed"
  );
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::os::unix::fs::PermissionsExt;
  use std::path::{Path, PathBuf};
  use std::process::Output;

  use charliebot_core::git::GIT_DIR_NAME;
  use charliebot_core::test_support::LogCapture;

  use super::detach_kept_worktree;
  use crate::git::run_git;

  fn git(repo: &Path, args: &[&str]) -> Output {
    run_git(repo, args)
  }

  /// A repository with one commit and the hook *name*, installed through `core.hooksPath` under `hooks`, outside the
  /// repository, which runs the script *hook_body* returns for the repository path. A failing `reference-transaction`
  /// hook fails `git checkout --detach`.
  fn repo_with_hook(root: &Path, name: &str, hook_body: impl FnOnce(&Path) -> String) -> PathBuf {
    let repo = root.join("repo");
    fs::create_dir(&repo).expect("repository directory is created");
    assert!(git(&repo, &["init", "-q", "-b", "task-hooked"]).status.success());
    assert!(git(&repo, &["config", "user.email", "synthetic@example.test"]).status.success());
    assert!(git(&repo, &["config", "user.name", "Synthetic"]).status.success());
    fs::write(repo.join("tracked.txt"), "base\n").expect("synthetic file is written");
    assert!(git(&repo, &["add", "."]).status.success());
    assert!(git(&repo, &["commit", "-q", "-m", "base"]).status.success());
    let hooks = root.join("hooks");
    fs::create_dir(&hooks).expect("hooks directory is created");
    let hook = hooks.join(name);
    fs::write(&hook, format!("#!/bin/sh\n{}\n", hook_body(&repo))).expect("the hook is written");
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).expect("the hook is executable");
    let hooks_path = hooks.display().to_string();
    assert!(git(&repo, &["config", "core.hooksPath", hooks_path.as_str()]).status.success());
    repo
  }

  #[tokio::test]
  async fn detach_of_a_kept_worktree_whose_directory_is_gone_logs_one_line_and_skips_git() {
    let root = tempfile::tempdir().expect("temporary directory is available");
    let gone = root.path().join("worktree-gone");
    let logs = LogCapture::default();
    let _capture = logs.install();

    detach_kept_worktree(&gone, "thread-gone").await;

    let text = logs.text();
    assert_eq!(text.lines().count(), 1, "{text}");
    assert!(text.contains("kept_worktree_detach_skipped"), "{text}");
    assert!(text.contains("worktree directory is missing"), "{text}");
    assert!(!text.contains("kept_worktree_detach_failed"), "{text}");
  }

  #[tokio::test]
  async fn detach_of_a_kept_worktree_on_an_unborn_branch_logs_the_reason_and_skips_the_detach() {
    let root = tempfile::tempdir().expect("temporary directory is available");
    let worktree = root.path().join("unborn");
    fs::create_dir(&worktree).expect("worktree directory is created");
    assert!(git(&worktree, &["init", "-q", "-b", "charliebot/task-unborn"]).status.success());
    let logs = LogCapture::default();
    let _capture = logs.install();

    detach_kept_worktree(&worktree, "thread-unborn").await;

    let text = logs.text();
    assert_eq!(text.lines().count(), 1, "{text}");
    assert!(text.contains("kept_worktree_detach_skipped"), "{text}");
    assert!(text.contains("HEAD has no commit yet"), "{text}");
    assert!(!text.contains("kept_worktree_detach_failed"), "{text}");
  }

  #[tokio::test]
  async fn detach_of_a_kept_worktree_with_a_commit_detaches_its_head_without_a_skip() {
    let root = tempfile::tempdir().expect("temporary directory is available");
    let repo = root.path();
    assert!(git(repo, &["init", "-q", "-b", "task-committed"]).status.success());
    assert!(git(repo, &["config", "user.email", "synthetic@example.test"]).status.success());
    assert!(git(repo, &["config", "user.name", "Synthetic"]).status.success());
    fs::write(repo.join("tracked.txt"), "base\n").expect("synthetic file is written");
    assert!(git(repo, &["add", "."]).status.success());
    assert!(git(repo, &["commit", "-q", "-m", "base"]).status.success());
    let logs = LogCapture::default();
    let _capture = logs.install();

    detach_kept_worktree(repo, "thread-committed").await;

    assert_eq!(logs.text(), "");
    // A detached HEAD makes `symbolic-ref` fail.
    assert!(!git(repo, &["symbolic-ref", "-q", "HEAD"]).status.success());
  }

  #[tokio::test]
  async fn detach_of_an_already_detached_kept_worktree_runs_no_checkout() {
    let root = tempfile::tempdir().expect("temporary directory is available");
    let marker = root.path().join("checkout-ran");
    // The hook runs on every checkout, one that moves nothing included.
    let repo =
      repo_with_hook(root.path(), "post-checkout", |_| format!("touch '{}'", marker.display()));
    assert!(
      git(&repo, &["-c", "core.hooksPath=/dev/null", "checkout", "-q", "--detach"])
        .status
        .success()
    );
    let logs = LogCapture::default();
    let _capture = logs.install();

    detach_kept_worktree(&repo, "thread-detached").await;

    assert!(!marker.exists(), "a checkout ran on a detached HEAD");
    assert_eq!(logs.text(), "");
  }

  #[tokio::test]
  async fn detach_of_a_kept_worktree_whose_git_record_is_gone_logs_the_skip_and_detaches_nothing() {
    let root = tempfile::tempdir().expect("temporary directory is available");
    let worktree = root.path().join("record-gone");
    fs::create_dir(&worktree).expect("worktree directory is created");
    let logs = LogCapture::default();
    let _capture = logs.install();

    detach_kept_worktree(&worktree, "thread-record-gone").await;

    let text = logs.text();
    assert_eq!(text.lines().count(), 1, "{text}");
    assert!(text.contains("kept_worktree_detach_skipped"), "{text}");
    assert!(text.contains("git record is missing"), "{text}");
    assert!(!text.contains("kept_worktree_detach_failed"), "{text}");
  }

  #[tokio::test]
  async fn detach_of_a_kept_worktree_whose_git_record_points_nowhere_still_logs_the_git_error() {
    let root = tempfile::tempdir().expect("temporary directory is available");
    let worktree = root.path().join("dangling");
    fs::create_dir(&worktree).expect("worktree directory is created");
    fs::write(worktree.join(GIT_DIR_NAME), "gitdir: /nonexistent/charliebot-detach-test\n")
      .expect("dangling git record is written");
    let logs = LogCapture::default();
    let _capture = logs.install();

    detach_kept_worktree(&worktree, "thread-dangling").await;

    let text = logs.text();
    assert!(text.contains("kept_worktree_detach_failed"), "{text}");
    assert!(!text.contains("kept_worktree_detach_skipped"), "{text}");
  }

  #[tokio::test]
  async fn detach_of_a_directory_without_its_own_git_record_leaves_the_enclosing_repository_attached()
   {
    let root = tempfile::tempdir().expect("temporary directory is available");
    let repo = root.path();
    assert!(git(repo, &["init", "-q", "-b", "task-enclosing"]).status.success());
    assert!(git(repo, &["config", "user.email", "synthetic@example.test"]).status.success());
    assert!(git(repo, &["config", "user.name", "Synthetic"]).status.success());
    fs::write(repo.join("tracked.txt"), "base\n").expect("synthetic file is written");
    assert!(git(repo, &["add", "."]).status.success());
    assert!(git(repo, &["commit", "-q", "-m", "base"]).status.success());
    let orphan = repo.join("orphan");
    fs::create_dir(&orphan).expect("orphan directory is created");
    let logs = LogCapture::default();
    let _capture = logs.install();

    detach_kept_worktree(&orphan, "thread-orphan").await;

    // git inside `orphan` would find the enclosing repository, so a detach there would detach its HEAD.
    assert!(
      git(repo, &["symbolic-ref", "-q", "HEAD"]).status.success(),
      "the enclosing repository was detached"
    );
    let text = logs.text();
    assert!(text.contains("kept_worktree_detach_skipped"), "{text}");
    assert!(!text.contains("kept_worktree_detach_failed"), "{text}");
  }

  #[tokio::test]
  async fn detach_of_a_kept_worktree_removed_during_the_detach_logs_the_skip() {
    let root = tempfile::tempdir().expect("temporary directory is available");
    // The hook removes the repository while `checkout --detach` runs, the removal another step makes against the
    // server's detach.
    let repo = repo_with_hook(root.path(), "reference-transaction", |repo| {
      format!("rm -rf '{}'\nexit 1", repo.display())
    });
    let logs = LogCapture::default();
    let _capture = logs.install();

    detach_kept_worktree(&repo, "thread-removed").await;

    let text = logs.text();
    assert_eq!(text.lines().count(), 1, "{text}");
    assert!(text.contains("kept_worktree_detach_skipped"), "{text}");
    assert!(text.contains("worktree directory is missing"), "{text}");
    assert!(!text.contains("kept_worktree_detach_failed"), "{text}");
  }

  #[tokio::test]
  async fn detach_of_a_kept_worktree_failing_while_it_stays_logs_the_git_error() {
    let root = tempfile::tempdir().expect("temporary directory is available");
    // The hook's own line reaches git's stderr. git's wording for a refused hook differs between versions.
    let repo = repo_with_hook(root.path(), "reference-transaction", |_| {
      "echo synthetic-hook-refusal >&2\nexit 1".to_string()
    });
    let logs = LogCapture::default();
    let _capture = logs.install();

    detach_kept_worktree(&repo, "thread-failed").await;

    let text = logs.text();
    assert!(text.contains("kept_worktree_detach_failed"), "{text}");
    assert!(text.contains("synthetic-hook-refusal"), "{text}");
    assert!(text.contains("fatal:"), "{text}");
    assert!(!text.contains("kept_worktree_detach_skipped"), "{text}");
  }
}

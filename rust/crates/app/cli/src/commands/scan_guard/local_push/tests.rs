use super::refusal;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

fn git(dir: &Path, args: &[&str]) {
  let output = Command::new("git")
    .arg("-C")
    .arg(dir)
    .args(["-c", "user.name=test", "-c", "user.email=test@example.invalid"])
    .args(args)
    .output()
    .expect("git runs");
  assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
}

/// A repository with `main` checked out in its primary worktree, `feature` checked out in a linked worktree, and
/// `other` checked out nowhere.
fn repository() -> (TempDir, PathBuf, PathBuf) {
  let dir = tempfile::tempdir().expect("a temporary directory");
  let repo = dir.path().join("repo");
  let worktree = dir.path().join("wt");
  std::fs::create_dir(&repo).expect("the repository dir");
  git(&repo, &["init", "-q", "-b", "main"]);
  git(&repo, &["commit", "-q", "--allow-empty", "-m", "root"]);
  git(&repo, &["branch", "feature"]);
  git(&repo, &["branch", "other"]);
  git(&repo, &["worktree", "add", "-q", worktree.to_str().expect("utf-8 path"), "feature"]);
  (dir, repo, worktree)
}

#[test]
#[ignore = "integration"]
fn a_push_into_a_branch_checked_out_in_the_local_repository_is_refused() {
  let (_dir, repo, _worktree) = repository();
  let cwd = repo.to_str().expect("utf-8 path");
  for command in [
    "git push . HEAD:main",
    "git push . HEAD:refs/heads/main",
    "git push . +HEAD:main",
    "git push . :feature",
    "git push . main",
    "git -C . push . HEAD:main",
    "cd . && git push . HEAD:main",
    "git push --repo=. HEAD:feature",
    "git push --force . HEAD:main",
  ] {
    assert!(refusal(command, cwd).is_some(), "{command} is refused");
  }
}

#[test]
fn a_push_into_a_branch_checked_out_in_a_worktree_is_refused_from_another_directory() {
  let (dir, repo, worktree) = repository();
  let elsewhere = dir.path().to_str().expect("utf-8 path");
  let repo_text = repo.to_str().expect("utf-8 path");
  let worktree_text = worktree.to_str().expect("utf-8 path");
  for command in [
    format!("git push {repo_text} HEAD:feature"),
    format!("git push {worktree_text} HEAD:main"),
    format!("git -C {repo_text} push . HEAD:feature"),
  ] {
    assert!(refusal(&command, elsewhere).is_some(), "{command} is refused");
  }
}

#[test]
fn a_push_into_an_unchecked_branch_is_allowed() {
  let (_dir, repo, _worktree) = repository();
  let cwd = repo.to_str().expect("utf-8 path");
  for command in [
    "git push . HEAD:other",
    "git push . HEAD:refs/heads/other",
    "git push . HEAD:refs/tags/v1",
    "git push origin HEAD:main",
    "git push . --dry-run",
    "git status",
  ] {
    assert_eq!(refusal(command, cwd), None, "{command}");
  }
}

#[test]
#[ignore = "integration"]
fn an_all_or_mirror_push_into_a_local_repository_with_a_checkout_is_refused() {
  let (_dir, repo, _worktree) = repository();
  let cwd = repo.to_str().expect("utf-8 path");
  for command in ["git push --all .", "git push --mirror .", "git push --branches . "] {
    assert!(refusal(command, cwd).is_some(), "{command} is refused");
  }
  assert_eq!(refusal("git push --all origin", cwd), None);
}

#[test]
#[ignore = "integration"]
fn a_wildcard_refspec_is_refused_when_it_names_a_checked_out_branch() {
  let (_dir, repo, _worktree) = repository();
  let cwd = repo.to_str().expect("utf-8 path");
  for command in
    ["git push . 'refs/heads/*:refs/heads/*'", "git push . '*:*'", "git push . 'fea*:fea*'"]
  {
    assert!(refusal(command, cwd).is_some(), "{command} is refused");
  }
  assert_eq!(refusal("git push . 'refs/heads/other/*:refs/heads/other/*'", cwd), None);
  // A pattern names the branches with its prefix, so `feature/*` does not name the branch `feature`.
  assert_eq!(refusal("git push . 'feature/*:feature/*'", cwd), None);
  assert_eq!(refusal("git push . 'refs/tags/*:refs/tags/*'", cwd), None);
}

#[test]
fn an_implicit_push_of_the_checked_out_head_branch_is_refused() {
  let (_dir, repo, _worktree) = repository();
  let cwd = repo.to_str().expect("utf-8 path");
  assert!(refusal("git push .", cwd).is_some(), "the implicit push of main is refused");
  assert_eq!(refusal("git push . --dry-run", cwd), None, "a dry run moves no ref");
}

#[test]
fn an_implicit_push_from_a_detached_head_passes() {
  let (_dir, repo, _worktree) = repository();
  git(&repo, &["checkout", "-q", "--detach"]);
  let cwd = repo.to_str().expect("utf-8 path");
  assert_eq!(refusal("git push .", cwd), None);
}

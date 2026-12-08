//! The landing's web page check over the task branch's range. A Rust page source counts when its served code changes
//! between the range's merge base and its head (`rust_pages::alters_served_code`), so a change confined to test code
//! passes. Every other changed path counts by its path (`is_web_page_path`).

use std::path::Path;

use anyhow::Context;
use charliebot_core::git::merge_base_args;

use super::{is_web_page_path, rust_pages};
use crate::git::{self, SUBPROCESS_GIT_READ_TIMEOUT_ASYNC};

/// Whether the task branch's changes alter a CharlieBot web page, so the landing needs screenshots. The branch's range
/// is `base_ref...HEAD`, the three-dot range that a review reads, so each Rust page source is compared at the merge
/// base of `base_ref` and HEAD.
pub async fn range_changes_web_page(worktree: &Path, base_ref: &str) -> anyhow::Result<bool> {
  let changed = git::changed_paths(worktree, &format!("{base_ref}...HEAD")).await?;
  let base = merge_base(worktree, base_ref).await?;
  for path in &changed {
    if rust_pages::is_rust_page_source(path) {
      let before = text_at(worktree, &base, path).await?;
      let after = text_at(worktree, "HEAD", path).await?;
      if rust_pages::alters_served_code(&before, &after) {
        return Ok(true);
      }
    } else if is_web_page_path(path) {
      return Ok(true);
    }
  }
  Ok(false)
}

/// The merge base of `base_ref` and HEAD: the old side of the branch's three-dot range.
async fn merge_base(worktree: &Path, base_ref: &str) -> anyhow::Result<String> {
  let (ok, base, err) =
    git::git_stdout(worktree, &merge_base_args(base_ref, "HEAD"), SUBPROCESS_GIT_READ_TIMEOUT_ASYNC, "git merge-base")
      .await;
  anyhow::ensure!(ok, "git merge-base {base_ref} HEAD failed in {}: {err}", worktree.display());
  Ok(base)
}

/// The text of `path` at `revision`, read untrimmed so that each line keeps its number. A revision that does not hold
/// the file gives an empty text: an added file has none before the change, and a deleted file none after it.
async fn text_at(worktree: &Path, revision: &str, path: &str) -> anyhow::Result<String> {
  let (ok, listed, err) = git::git_stdout(
    worktree,
    &["ls-tree", "--name-only", revision, "--", path],
    SUBPROCESS_GIT_READ_TIMEOUT_ASYNC,
    "git ls-tree",
  )
  .await;
  anyhow::ensure!(ok, "git ls-tree {revision} -- {path} failed in {}: {err}", worktree.display());
  if listed.is_empty() {
    return Ok(String::new());
  }
  let spec = format!("{revision}:{path}");
  let (ok, bytes, err) =
    git::git_bytes(worktree, &["show", &spec], SUBPROCESS_GIT_READ_TIMEOUT_ASYNC, "git show").await;
  anyhow::ensure!(ok, "git show {spec} failed in {}: {err}", worktree.display());
  String::from_utf8(bytes).with_context(|| format!("{spec} is not UTF-8"))
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::process::Command;

  use super::*;

  /// A listed Rust page source: a served function, then a test module that checks it.
  const PAGE: &str = "pub fn served() -> u8 {\n  1\n}\n\n#[cfg(test)]\nmod tests {\n  #[test]\n  fn checks() {\n    \
                      assert_eq!(super::served(), 1);\n  }\n}\n";
  const PAGE_PATH: &str = "rust/crates/app/server/src/routes/pages.rs";

  /// Runs `git` in `repo` under a fixed identity and returns its trimmed output. A failed command fails the test.
  fn git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
      .arg("-C")
      .arg(repo)
      .args(["-c", "user.name=test", "-c", "user.email=test@example.invalid", "-c", "commit.gpgSign=false"])
      .args(args)
      .output()
      .expect("git runs");
    assert!(output.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).expect("git prints UTF-8").trim().to_string()
  }

  fn write(repo: &Path, path: &str, text: &str) {
    let file = repo.join(path);
    fs::create_dir_all(file.parent().expect("a file has a parent")).expect("the directory is created");
    fs::write(file, text).expect("the file is written");
  }

  /// A repository whose base commit holds the page source `PAGE`, and the base commit's id.
  fn repository() -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().expect("temporary directory");
    git(dir.path(), &["init", "-q"]);
    write(dir.path(), PAGE_PATH, PAGE);
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-q", "-m", "base"]);
    let base = git(dir.path(), &["rev-parse", "HEAD"]);
    (dir, base)
  }

  /// Commits an edit of the tracked page source on top of HEAD.
  fn commit_page(repo: &Path, text: &str) {
    write(repo, PAGE_PATH, text);
    git(repo, &["commit", "-q", "-am", "edit"]);
  }

  #[tokio::test]
  async fn a_change_inside_the_test_module_needs_no_page_evidence() {
    let (dir, base) = repository();
    commit_page(dir.path(), &PAGE.replace("assert_eq!(super::served(), 1);", "assert_eq!(super::served(), 2);"));

    assert!(!range_changes_web_page(dir.path(), &base).await.expect("the range reads"));
  }

  #[tokio::test]
  async fn a_change_to_served_code_needs_page_evidence() {
    let (dir, base) = repository();
    commit_page(dir.path(), &PAGE.replace("  1\n}", "  2\n}"));

    assert!(range_changes_web_page(dir.path(), &base).await.expect("the range reads"));
  }
}

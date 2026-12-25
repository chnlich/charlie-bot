//! The web page decision (`charliebot_web_paths`) over this server's git subprocesses, for `charliebot land`,
//! `charliebot screenshots check` and an improve round's merge.

use std::path::Path;

use charliebot_web_paths::{GitRead, WebPagePath};

use crate::git::{self, SUBPROCESS_GIT_READ_TIMEOUT_ASYNC};

/// The decision's git reads in one worktree, each under the read timeout.
struct WorktreeGit<'a>(&'a Path);

impl GitRead for WorktreeGit<'_> {
  async fn read(&self, args: &[&str]) -> Result<Vec<u8>, String> {
    let what = format!("git {}", args.first().copied().unwrap_or_default());
    let (ok, bytes, err) =
      git::git_bytes(self.0, args, SUBPROCESS_GIT_READ_TIMEOUT_ASYNC, &what).await;
    if ok {
      Ok(bytes)
    } else {
      Err(format!("git {} failed in {}: {err}", args.join(" "), self.0.display()))
    }
  }
}

/// The changed paths of `worktree` that count toward a web page change (`charliebot_web_paths::web_page_paths`).
pub async fn web_page_paths(
  worktree: &Path,
  base: Option<&str>,
  head: &str,
  changed: &[String],
) -> Vec<WebPagePath> {
  charliebot_web_paths::web_page_paths(&WorktreeGit(worktree), base, head, changed).await
}

/// The web page paths of the task branch's changes, so the landing knows whether it needs screenshots. The range is
/// `base_ref...HEAD`, the three-dot range that a review reads. A path that counts by fail-safe is logged, because the
/// landing runs in the server, whose log carries the reason.
pub async fn range_web_pages(worktree: &Path, base_ref: &str) -> anyhow::Result<Vec<WebPagePath>> {
  let changed = git::changed_paths(worktree, &format!("{base_ref}...HEAD")).await?;
  let pages = web_page_paths(worktree, Some(base_ref), "HEAD", &changed).await;
  for page in &pages {
    if let Some(reason) = &page.undecided {
      tracing::warn!(path = %page.path, reason = %reason, "a web page path counts without its served code");
    }
  }
  Ok(pages)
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
  /// The usage panel's server code: a listed Rust source whose served function the panel draws.
  const PANEL_PATH: &str = "rust/crates/backends/all/src/drivers/claude_code/usage_quota.rs";
  /// The /token-usage row builder: a listed Rust source whose rows the usage page renders.
  const ROWS_PATH: &str = "rust/crates/features/usage/src/page_rows.rs";
  /// The /token-usage list-price figures: a listed Rust source whose USD amounts the usage page renders.
  const USD_PATH: &str = "rust/crates/features/usage/src/usd.rs";
  /// The /token-usage calendar: a listed Rust source whose instance-zone weeks and stamps the usage page prints.
  const CALENDAR_PATH: &str = "rust/crates/features/usage/src/calendar.rs";

  /// Runs `git` in `repo` under a fixed identity and returns its trimmed output. A failed command fails the test.
  fn git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
      .arg("-C")
      .arg(repo)
      .args([
        "-c",
        "user.name=test",
        "-c",
        "user.email=test@example.invalid",
        "-c",
        "commit.gpgSign=false",
      ])
      .args(args)
      .output()
      .expect("git runs");
    assert!(
      output.status.success(),
      "git {args:?} failed: {}",
      String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("git prints UTF-8").trim().to_string()
  }

  fn write(repo: &Path, path: &str, text: &str) {
    let file = repo.join(path);
    fs::create_dir_all(file.parent().expect("a file has a parent"))
      .expect("the directory is created");
    fs::write(file, text).expect("the file is written");
  }

  /// A repository whose base commit holds the page source `PAGE`, and the base commit's id.
  fn repository() -> (tempfile::TempDir, String) {
    repository_with(PAGE_PATH)
  }

  /// A repository whose base commit holds `PAGE` at `path`, and the base commit's id.
  fn repository_with(path: &str) -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().expect("temporary directory");
    git(dir.path(), &["init", "-q"]);
    write(dir.path(), path, PAGE);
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

  /// Asserts that a change to the served code of the listed Rust page source at `path` needs page evidence. Each path
  /// has its own test, so each test builds one repository and stays under the 0.1 s unit-test limit.
  async fn assert_change_needs_page_evidence(path: &str) {
    let (dir, base) = repository_with(path);
    write(dir.path(), path, &PAGE.replace("  1\n}", "  2\n}"));
    git(dir.path(), &["commit", "-q", "-am", "edit"]);

    assert!(
      !range_web_pages(dir.path(), &base).await.expect("the range reads").is_empty(),
      "{path}"
    );
  }

  #[tokio::test]
  async fn a_change_inside_the_test_module_needs_no_page_evidence() {
    let (dir, base) = repository();
    commit_page(
      dir.path(),
      &PAGE.replace("assert_eq!(super::served(), 1);", "assert_eq!(super::served(), 2);"),
    );

    assert!(range_web_pages(dir.path(), &base).await.expect("the range reads").is_empty());
  }

  #[tokio::test]
  async fn a_change_to_served_code_needs_page_evidence() {
    let (dir, base) = repository();
    commit_page(dir.path(), &PAGE.replace("  1\n}", "  2\n}"));

    assert!(!range_web_pages(dir.path(), &base).await.expect("the range reads").is_empty());
  }

  #[tokio::test]
  async fn a_change_to_the_usage_panel_source_needs_page_evidence() {
    assert_change_needs_page_evidence(PANEL_PATH).await;
  }

  #[tokio::test]
  async fn a_change_to_the_usage_rows_source_needs_page_evidence() {
    assert_change_needs_page_evidence(ROWS_PATH).await;
  }

  #[tokio::test]
  async fn a_change_to_the_usage_prices_source_needs_page_evidence() {
    assert_change_needs_page_evidence(USD_PATH).await;
  }

  #[tokio::test]
  async fn a_change_to_the_usage_calendar_source_needs_page_evidence() {
    assert_change_needs_page_evidence(CALENDAR_PATH).await;
  }

  #[tokio::test]
  async fn a_change_to_an_unlisted_rust_module_needs_no_page_evidence() {
    let (dir, base) = repository();
    write(dir.path(), "rust/crates/runtime/tasks/src/git.rs", &PAGE.replace("  1\n}", "  2\n}"));
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-q", "-m", "helper"]);

    assert!(range_web_pages(dir.path(), &base).await.expect("the range reads").is_empty());
  }

  #[tokio::test]
  async fn a_rust_page_source_without_a_base_counts_with_its_reason() {
    let (dir, _base) = repository();
    let changed = vec![PAGE_PATH.to_string()];

    let pages = web_page_paths(dir.path(), None, "HEAD", &changed).await;

    assert_eq!(pages.len(), 1);
    assert!(
      pages[0].undecided.as_deref().is_some_and(|reason| reason.contains("no base revision")),
      "{pages:?}"
    );
  }

  #[tokio::test]
  async fn a_base_that_git_cannot_read_counts_the_source_with_its_reason() {
    let (dir, _base) = repository();
    let changed = vec![PAGE_PATH.to_string()];

    let pages = web_page_paths(dir.path(), Some("refs/heads/absent"), "HEAD", &changed).await;

    assert_eq!(pages.len(), 1);
    assert!(
      pages[0].undecided.as_deref().is_some_and(|reason| reason.contains("merge-base")),
      "{pages:?}"
    );
  }

  #[tokio::test]
  async fn a_source_that_does_not_parse_counts_with_its_reason() {
    let (dir, base) = repository();
    commit_page(dir.path(), "fn broken( {\n");
    let changed = vec![PAGE_PATH.to_string()];

    let pages = web_page_paths(dir.path(), Some(base.as_str()), "HEAD", &changed).await;

    assert_eq!(pages.len(), 1);
    let reason = pages[0].undecided.as_deref().unwrap_or_default();
    assert!(reason.contains("cannot read the test code"), "{pages:?}");
  }
}

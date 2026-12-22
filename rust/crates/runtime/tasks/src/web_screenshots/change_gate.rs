//! The one web page decision of `charliebot land`, `charliebot screenshots check` and an improve round's merge. A
//! changed path counts when `is_web_page_path` counts it by its path, or when the protected list marks it as a web
//! change (the classifier files, `protected::counts_as_web`). A listed Rust source (`rust_pages::PAGE_SOURCES`, markup
//! or the data a page renders) counts when its served code changes between the merge base of the base revision and the
//! head (`rust_pages::alters_served_code`), so a change confined to its test code needs no screenshots.
//!
//! The decision fails safe. A Rust page source that cannot be compared counts as a web page change, and its
//! `WebPagePath::undecided` names why: no base revision was given, git cannot read a revision or a text, or the source
//! does not parse.

use std::path::Path;

use anyhow::Context;
use charliebot_core::git::merge_base_args;

use super::{is_web_page_path, protected, rust_pages};
use crate::git::{self, SUBPROCESS_GIT_READ_TIMEOUT_ASYNC};

/// A changed path that counts toward a web page change. `undecided` is None when the path counts by its decision, and
/// names why the served code could not be read when the path counts by fail-safe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebPagePath {
  pub path: String,
  pub undecided: Option<String>,
}

/// The changed paths, in the order given, that count toward a web page change. `base` is the revision whose merge base
/// with `head` is the old side of each listed Rust page source's comparison. None names no base, so each listed Rust
/// page source counts as undecided.
pub async fn web_page_paths(
  worktree: &Path,
  base: Option<&str>,
  head: &str,
  changed: &[String],
) -> Vec<WebPagePath> {
  let mut pages = Vec::new();
  for path in changed {
    if rust_pages::is_rust_page_source(path) {
      match served_code_altered(worktree, base, head, path).await {
        Ok(true) => pages.push(WebPagePath { path: path.clone(), undecided: None }),
        Ok(false) => {}
        Err(reason) => pages.push(WebPagePath { path: path.clone(), undecided: Some(reason) }),
      }
    } else if is_web_page_path(path) || protected::counts_as_web(path) {
      pages.push(WebPagePath { path: path.clone(), undecided: None });
    }
  }
  pages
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

/// Whether a listed Rust page source's served code changes between the merge base of `base` and `head`. The error names
/// why the change is undecided.
async fn served_code_altered(
  worktree: &Path,
  base: Option<&str>,
  head: &str,
  path: &str,
) -> Result<bool, String> {
  let Some(base) = base else {
    return Err(format!(
      "no base revision was given, so the served code of {path} cannot be compared"
    ));
  };
  let old_rev = merge_base(worktree, base, head).await.map_err(|error| format!("{error:#}"))?;
  let before = text_at(worktree, &old_rev, path).await.map_err(|error| format!("{error:#}"))?;
  let after = text_at(worktree, head, path).await.map_err(|error| format!("{error:#}"))?;
  rust_pages::alters_served_code(&before, &after)
    .map_err(|error| format!("cannot read the test code of {path}: {error}"))
}

/// The merge base of `base` and `head`: the old side of the three-dot range.
async fn merge_base(worktree: &Path, base: &str, head: &str) -> anyhow::Result<String> {
  let (ok, merged, err) = git::git_stdout(
    worktree,
    &merge_base_args(base, head),
    SUBPROCESS_GIT_READ_TIMEOUT_ASYNC,
    "git merge-base",
  )
  .await;
  anyhow::ensure!(ok, "git merge-base {base} {head} failed in {}: {err}", worktree.display());
  Ok(merged)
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

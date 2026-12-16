//! The required checks and workflow events at a commit.

use std::path::Path;

use super::ci_gate::{self, Expectation};
use super::shared::{GIT_READ_TIMEOUT, TaskLanding, workflow_files_at};
use crate::git;

/// The file at the repository root that names the required checks, one job name per line.
const REQUIRED_CHECKS_FILE: &str = "dev/required-checks.txt";

/// Whether `sha` holds the required-checks list. A commit before the list has no required check to conclude.
pub(crate) async fn has_required_checks(worktree: &Path, sha: &str) -> anyhow::Result<bool> {
  let (ok, out, err) =
    git::git_stdout(worktree, &["ls-tree", sha, "--", REQUIRED_CHECKS_FILE], GIT_READ_TIMEOUT, "git ls-tree").await;
  if !ok {
    anyhow::bail!("git ls-tree {sha} failed in {}: {}", worktree.display(), err.trim());
  }
  Ok(!out.trim().is_empty())
}

/// The required check names at `sha`: the lines of dev/required-checks.txt there, without blanks and `#` comments.
async fn required_checks(worktree: &Path, sha: &str) -> anyhow::Result<Vec<String>> {
  let spec = format!("{sha}:{REQUIRED_CHECKS_FILE}");
  let (ok, text, err) = git::git_stdout(worktree, &["show", &spec], GIT_READ_TIMEOUT, "git show").await;
  if !ok {
    anyhow::bail!("{sha} holds no {REQUIRED_CHECKS_FILE}: {}", err.trim());
  }
  let names = parse_required_checks(&text);
  if names.is_empty() {
    anyhow::bail!("{REQUIRED_CHECKS_FILE} at {sha} names no check");
  }
  Ok(names)
}

/// The check names in the text of dev/required-checks.txt: its lines without blanks and `#` comments.
pub(crate) fn parse_required_checks(text: &str) -> Vec<String> {
  text.lines().map(str::trim).filter(|line| !line.is_empty() && !line.starts_with('#')).map(str::to_string).collect()
}

/// The expectation of the required checks at `sha`, from the workflow files and required list at that commit.
pub(crate) async fn expectation_at(ctx: &TaskLanding, sha: &str) -> anyhow::Result<Expectation> {
  let workflows = workflow_files_at(&ctx.worktree, sha).await?;
  Expectation::of(&required_checks(&ctx.worktree, sha).await?, &ci_gate::workflow_jobs(&workflows)?)
}

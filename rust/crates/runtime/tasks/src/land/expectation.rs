//! The required checks and workflow events at a commit.

use std::path::Path;

use super::ci_gate::{self, Expectation};
use super::shared::{GIT_READ_TIMEOUT, TaskLanding, workflow_files_at};
use crate::git;

/// The file at the repository root that names the required checks, one job name per line. A name followed by
/// `release-only` gates its check at the release only, not at the landing.
const REQUIRED_CHECKS_FILE: &str = "dev/required-checks.txt";

/// The marker field of a required-checks line that gates its check at the release only.
const RELEASE_ONLY: &str = "release-only";

/// Whether `sha` holds the required-checks list. A commit before the list has no required check to conclude.
pub(crate) async fn has_required_checks(worktree: &Path, sha: &str) -> anyhow::Result<bool> {
  let (ok, out, err) = git::git_stdout(
    worktree,
    &["ls-tree", sha, "--", REQUIRED_CHECKS_FILE],
    GIT_READ_TIMEOUT,
    "git ls-tree",
  )
  .await;
  if !ok {
    anyhow::bail!("git ls-tree {sha} failed in {}: {}", worktree.display(), err.trim());
  }
  Ok(!out.trim().is_empty())
}

/// The pre-merge check names at `sha`: the check lines of dev/required-checks.txt there without blanks and `#`
/// comments, less each name marked `release-only`; second, the names so marked.
async fn listed_checks(worktree: &Path, sha: &str) -> anyhow::Result<(Vec<String>, Vec<String>)> {
  let spec = format!("{sha}:{REQUIRED_CHECKS_FILE}");
  let (ok, text, err) =
    git::git_stdout(worktree, &["show", &spec], GIT_READ_TIMEOUT, "git show").await;
  if !ok {
    anyhow::bail!("{sha} holds no {REQUIRED_CHECKS_FILE}: {}", err.trim());
  }
  let names = parse_pre_merge_checks(&text)?;
  if names.is_empty() {
    anyhow::bail!("{REQUIRED_CHECKS_FILE} at {sha} names no check");
  }
  let release_only = parse_check_lines(&text)?
    .into_iter()
    .filter(|&(_, release_only)| release_only)
    .map(|(name, _)| name)
    .collect();
  Ok((names, release_only))
}

/// The check lines of dev/required-checks.txt as (name, release-only) pairs: a line holds a check name, or a check
/// name followed by `release-only`. Blanks and `#` comments are skipped; a line of any other shape is an error.
fn parse_check_lines(text: &str) -> anyhow::Result<Vec<(String, bool)>> {
  text
    .lines()
    .map(str::trim)
    .filter(|line| !line.is_empty() && !line.starts_with('#'))
    .map(|line| {
      let fields: Vec<&str> = line.split_whitespace().collect();
      let (name, release_only) = match fields.as_slice() {
        [name] if *name != RELEASE_ONLY => (*name, false),
        [name, marker] if *marker == RELEASE_ONLY && *name != RELEASE_ONLY => (*name, true),
        _ => anyhow::bail!(
          "{REQUIRED_CHECKS_FILE}: invalid line {line:?}: write a check name, or a check name followed by {RELEASE_ONLY}"
        ),
      };
      Ok((name.to_string(), release_only))
    })
    .collect()
}

/// The check names that the landing waits for: the check lines of dev/required-checks.txt without blanks and `#`
/// comments, less each name marked `release-only`.
pub(crate) fn parse_pre_merge_checks(text: &str) -> anyhow::Result<Vec<String>> {
  Ok(
    parse_check_lines(text)?
      .into_iter()
      .filter(|&(_, release_only)| !release_only)
      .map(|(name, _)| name)
      .collect(),
  )
}

/// Every check name of dev/required-checks.txt, the `release-only` names included. Only tests read the full list:
/// the landing waits for the pre-merge names, and the release gate parses the file itself in bash.
#[cfg(test)]
pub(crate) fn parse_all_checks(text: &str) -> anyhow::Result<Vec<String>> {
  Ok(parse_check_lines(text)?.into_iter().map(|(name, _)| name).collect())
}

/// The expectation of the pre-merge required checks at `sha`, from the workflow files and required list at that
/// commit.
pub(crate) async fn expectation_at(ctx: &TaskLanding, sha: &str) -> anyhow::Result<Expectation> {
  let workflows = workflow_files_at(&ctx.worktree, sha).await?;
  let jobs = ci_gate::workflow_jobs(&workflows)?;
  let (pre_merge, release_only) = listed_checks(&ctx.worktree, sha).await?;
  Ok(Expectation::of(&pre_merge, &jobs)?.with_followers(&release_only, &jobs))
}

/// Checks, before a gated commit is written to main, that its required checks can be read at the commit: the required
/// list names checks, and each one is the job of a push or pull_request workflow. A commit that the gate does not hold
/// has no checks to read.
pub(crate) async fn check_before_write(
  ctx: &TaskLanding,
  sha: &str,
  gated: bool,
) -> anyhow::Result<()> {
  if !gated {
    return Ok(());
  }
  expectation_at(ctx, sha).await.map(|_| ())
}

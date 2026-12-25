//! The dispatch check of `github.retired_branches`: no task starts on a base branch that the config marks as retired.
//!
//! The CLI, the delegate route and a bound round call it before any session or worktree exists. The repository is
//! matched by its `origin` as `direct_landing` matches it; one push destination that the field lists is enough.

use std::path::Path;

use charliebot_core::config::RetiredBranches;
use charliebot_core::git::{HEADS_REF_PREFIX, strip_remote_ref};
use tokio::runtime::Builder;

use crate::direct_landing;
use crate::git::git_remote_default_branch_and_tip;

/// The config field that retires a branch.
pub const CONFIG_FIELD: &str = "github.retired_branches";

/// Refuses a dispatch in `repo` whose base is a retired branch. Without `base_branch` the task starts on origin's
/// default branch, which is then the one judged; it is read only for a repository that the field lists, and a default
/// branch that cannot be read is an error.
pub async fn check(
  retired: &RetiredBranches,
  repo: Option<&str>,
  base_branch: Option<&str>,
) -> Result<(), String> {
  let Some(repo) = repo.filter(|repo| !repo.is_empty()).map(Path::new) else {
    return Ok(());
  };
  if retired.is_empty() {
    return Ok(());
  }
  let origins = direct_landing::origin_names(repo).await?;
  let listed: Vec<_> = retired
    .iter()
    .filter(|(name, _)| origins.iter().flatten().any(|origin| origin.eq_ignore_ascii_case(name)))
    .collect();
  if listed.is_empty() {
    return Ok(());
  }
  let (branch, origin_default) = match base_branch {
    Some(base) => {
      let base = base.trim();
      let branch = base.strip_prefix(HEADS_REF_PREFIX).or_else(|| strip_remote_ref(base));
      (branch.unwrap_or(base).to_string(), "")
    }
    None => {
      let (default, _) = git_remote_default_branch_and_tip(repo).await.map_err(|error| {
        format!("cannot tell whether the task would start on a branch in {CONFIG_FIELD}: {error}")
      })?;
      (default, " (origin's default branch, where a task without a base branch starts)")
    }
  };
  for (name, branches) in listed {
    if let Some(replacement) = branches.get(&branch) {
      return Err(format!(
        "base branch {branch}{origin_default} of {name} is retired: {CONFIG_FIELD} replaces it with {replacement}. \
         Dispatch again on {replacement}. The old content stays readable with `git show origin/{branch}:<path>`"
      ));
    }
  }
  Ok(())
}

/// `check` for a caller outside an async runtime. The outer error is a runtime that cannot start.
pub fn check_blocking(
  retired: &RetiredBranches,
  repo: Option<&str>,
  base_branch: Option<&str>,
) -> std::io::Result<Result<(), String>> {
  let runtime = Builder::new_current_thread().enable_all().build()?;
  Ok(runtime.block_on(check(retired, repo, base_branch)))
}

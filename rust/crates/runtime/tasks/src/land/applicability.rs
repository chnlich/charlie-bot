//! Whether this repository, base and head use the GitHub landing gate.

use std::path::Path;

use charliebot_core::git::remote_ref;

use super::ci_gate;
use super::expectation::has_required_checks;
use super::shared::workflow_files_at;
use crate::git;

/// Whether the landing gate holds a head.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GateApplicability {
  Applies,
  NotApplicable,
}

/// The gate applies when the base is the repository's default branch, the base declares a workflow with a pull-request
/// trigger, and `head` holds dev/required-checks.txt. `repo_path` answers the base reads; `head_tree` is a checkout
/// that holds `head`, and the list is read there. A head without the list is not held by the gate. A probe failure is
/// an error, not a silently skipped gate.
pub(crate) async fn gate_applicability(
  repo_path: &Path,
  head_tree: &Path,
  published_base: &str,
  head: &str,
) -> anyhow::Result<GateApplicability> {
  let (default_branch, _) =
    git::git_remote_default_branch_and_tip(repo_path).await.map_err(|error| {
      anyhow::anyhow!("cannot read the default branch of {}: {error}", repo_path.display())
    })?;
  if default_branch != published_base {
    return Ok(GateApplicability::NotApplicable);
  }
  let workflows = workflow_files_at(repo_path, &remote_ref(published_base)).await?;
  if !ci_gate::declares_pull_request(&workflows)? {
    return Ok(GateApplicability::NotApplicable);
  }
  if !has_required_checks(head_tree, head).await? {
    return Ok(GateApplicability::NotApplicable);
  }
  Ok(GateApplicability::Applies)
}

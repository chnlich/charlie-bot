//! The checkout rules: the scan-guard rules that read the git and virtualenv use of the checkouts under
//! `paths.workspace_dirs`. Each rule is its own module, and this runs them in order. The first refusal is the one
//! returned.

use super::{git_locks, local_push, shared_venv};

/// The refusal of the first checkout rule that refuses the Bash `command` run in `cwd`, or `None` when all pass.
pub(super) fn refusal(command: &str, cwd: &str) -> Option<String> {
  git_locks::refusal(command, cwd)
    .or_else(|| shared_venv::refusal(command, cwd))
    .or_else(|| local_push::refusal(command, cwd))
}

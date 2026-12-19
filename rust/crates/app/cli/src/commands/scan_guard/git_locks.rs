//! The optional-lock rule: refuses a read-only `git` command that runs in a shared checkout under
//! `paths.workspace_dirs` unless the command passes `--no-optional-locks` or sets `GIT_OPTIONAL_LOCKS=0`. Such a
//! command takes the checkout's optional index lock, which a concurrent writer in that checkout then contends for. A
//! checkout in `paths.worktree_dir` is a task worktree, so its commands pass. The repositories a command reads are its
//! working directory, each explicit `--git-dir` or `--work-tree` path, and each `GIT_DIR` or `GIT_WORK_TREE` value that
//! the corresponding option does not replace. Relative paths resolve from the working directory after `cd` and `-C`.
//! A path with an expansion the guard cannot read is not a checkout it knows.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use charliebot_core::git::READ_ONLY_SUBCOMMANDS;

use super::checkouts::{self, Roots, absolute, repository_path};
use super::git_call::{GitCall, git_call};

#[cfg(test)]
mod tests;

/// The environment variable that turns the optional locks off.
const GIT_OPTIONAL_LOCKS_ENV: &str = "GIT_OPTIONAL_LOCKS";
/// Its value that turns them off.
const LOCKS_OFF: &str = "0";

/// The variable that names a repository's git directory, which `--git-dir` replaces.
const GIT_DIR_ENV: &str = "GIT_DIR";
/// The variable that names a repository's work tree, which `--work-tree` replaces.
const GIT_WORK_TREE_ENV: &str = "GIT_WORK_TREE";

/// The `git` ref commands that the rule covers beside the read-only subcommands of `charliebot_core::git`: `branch` and
/// `tag` list refs when run without a write option.
const LISTING_SUBCOMMANDS: &[&str] = &["branch", "tag"];

/// The subcommands that read no repository, so they take no lock on a checkout and are never refused.
const REPOSITORY_INDEPENDENT_SUBCOMMANDS: &[&str] = &["version", "help"];

/// The refusal for a Bash command that runs a read-only git subcommand in a shared checkout without the lock opt-out,
/// or `None` when the command runs.
pub(super) fn refusal(command: &str, cwd: &str) -> Option<String> {
  match check(command, cwd, &checkouts::process_env, checkouts::roots) {
    Ok(reason) => reason,
    Err(error) => Some(format!("git_locks guard could not check this command, so it refuses it: {error}")),
  }
}

/// The verdict for `command` run in `cwd`. `process_env` is the hook's own environment, which a command inherits unless
/// it sets the variable itself. The roots are read only when a command takes an optional lock.
fn check(
  command: &str,
  cwd: &str,
  process_env: &dyn Fn(&str) -> Option<OsString>,
  roots: impl FnOnce() -> Result<Roots, String>,
) -> Result<Option<String>, String> {
  if !command.contains("git") {
    return Ok(None);
  }
  let mut locations: Vec<(PathBuf, String)> = Vec::new();
  for run in checkouts::runs(command, cwd, process_env)? {
    let Some(call) = git_call(&run.argv, &run.dir) else {
      continue;
    };
    let subcommand = call.subcommand.as_str();
    if REPOSITORY_INDEPENDENT_SUBCOMMANDS.contains(&subcommand)
      || !(READ_ONLY_SUBCOMMANDS.contains(&subcommand) || LISTING_SUBCOMMANDS.contains(&subcommand))
      || call.no_optional_locks
      || locks_off(&run.env, process_env)
    {
      continue;
    }
    for location in locations_of(&run.env, &call, process_env) {
      locations.push((location, call.subcommand.clone()));
    }
  }
  if locations.is_empty() {
    return Ok(None);
  }
  let roots = roots()?;
  Ok(
    locations
      .into_iter()
      .find(|(location, _)| roots.is_shared(location))
      .map(|(location, subcommand)| refusal_text(&location, &subcommand)),
  )
}

/// Whether the command turns the optional locks off: its last `GIT_OPTIONAL_LOCKS` assignment, or else the process's.
fn locks_off(env: &[(String, String)], process_env: &dyn Fn(&str) -> Option<OsString>) -> bool {
  let set = env.iter().rev().find(|(name, _)| name == GIT_OPTIONAL_LOCKS_ENV).map(|(_, value)| OsString::from(value));
  set.or_else(|| process_env(GIT_OPTIONAL_LOCKS_ENV)).is_some_and(|value| value == LOCKS_OFF)
}

/// The locations that a git call reads: its working directory, explicit repository paths, and each repository
/// variable that the command or the process sets unless the corresponding option replaces it. Git reads the working
/// directory even when `GIT_DIR` names another repository, so the directory counts in every case.
fn locations_of(
  env: &[(String, String)],
  call: &GitCall,
  process_env: &dyn Fn(&str) -> Option<OsString>,
) -> Vec<PathBuf> {
  let mut found: Vec<PathBuf> = absolute(&call.dir, "/").map(PathBuf::from).into_iter().collect();
  for (name, explicit) in [(GIT_DIR_ENV, &call.git_dir), (GIT_WORK_TREE_ENV, &call.work_tree)] {
    if let Some(value) = explicit {
      if let Some(path) = absolute(value, &call.dir) {
        found.push(PathBuf::from(path));
      }
    } else {
      let set = env.iter().rev().find(|(set, _)| set == name).map(|(_, value)| OsString::from(value));
      if let Some(path) = set.or_else(|| process_env(name)).and_then(|value| repository_path(value, &call.dir)) {
        found.push(path);
      }
    }
  }
  found
}

fn refusal_text(location: &Path, subcommand: &str) -> String {
  format!(
    "This command runs read-only `git {subcommand}` in {}, a checkout under paths.workspace_dirs. Its optional index \
     lock contends with a concurrent writer in that checkout. Pass the option: `git --no-optional-locks {subcommand} \
     ...`, or set GIT_OPTIONAL_LOCKS=0 for the command.",
    location.display()
  )
}

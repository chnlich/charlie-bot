//! The local-push rule: refuses a `git push` whose destination is a branch that a worktree of the local repository it
//! pushes into has checked out. Such a push moves the checkout under its worktree. The local repository is the remote's
//! path when that path is a directory, so `git push . HEAD:main` and `git push <worktree path> HEAD:main` are both
//! read. A push names its destinations by its refspecs, by `--all` or `--mirror` (every branch), or, with no refspec,
//! by the branch that `HEAD` names in the pushing repository. A wildcard refspec such as `refs/heads/*:refs/heads/*`
//! names each checked-out branch that it matches. A dry run moves no ref, so it passes. A named remote such as `origin`
//! names no directory, so its push passes here, and the pre-push hook judges it.

use std::path::Path;

use charliebot_tasks::push_guard_checked_out;

use super::checkouts::{self, absolute};
use super::git_call::git_call;

#[cfg(test)]
mod tests;

/// The refusal for a Bash command that pushes into a branch a local worktree has checked out, or `None` when it runs.
pub(super) fn refusal(command: &str, cwd: &str) -> Option<String> {
  match check(command, cwd) {
    Ok(reason) => reason,
    Err(error) => {
      Some(format!("local_push guard could not check this command, so it refuses it: {error}"))
    }
  }
}

fn check(command: &str, cwd: &str) -> Result<Option<String>, String> {
  if !command.contains("push") {
    return Ok(None);
  }
  for run in checkouts::runs(command, cwd, &checkouts::process_env)? {
    let Some(call) = git_call(&run.argv, &run.dir) else {
      continue;
    };
    if call.subcommand != "push" {
      continue;
    }
    let Some(plan) = push_plan(&call.args) else {
      continue;
    };
    if plan.dry_run {
      continue;
    }
    let Some(repo) = absolute(&plan.remote, &call.dir).filter(|repo| Path::new(repo).is_dir())
    else {
      continue;
    };
    let repo = Path::new(&repo);
    let reason = if plan.every_branch {
      push_guard_checked_out::refusal_all(repo)
    } else {
      let destinations = destinations(&plan, Path::new(&call.dir))?;
      let refs: Vec<&str> = destinations.iter().map(String::as_str).collect();
      push_guard_checked_out::refusal(repo, &refs)
    };
    if let Some(reason) = reason.map_err(|error| format!("{error:#}"))? {
      return Ok(Some(reason));
    }
  }
  Ok(None)
}

/// The destinations of a push that names its branches: the destination of each refspec, or with no refspec the branch
/// that `HEAD` names in the pushing repository at `dir`.
fn destinations(plan: &PushPlan<'_>, dir: &Path) -> Result<Vec<String>, String> {
  if plan.refspecs.is_empty() {
    if !dir.is_absolute() {
      return Err("cannot determine the pushing repository for HEAD".to_string());
    }
    let head = push_guard_checked_out::head_branch(dir).map_err(|error| format!("{error:#}"))?;
    return Ok(head.into_iter().collect());
  }
  Ok(plan.refspecs.iter().filter_map(|refspec| destination(refspec)).map(str::to_string).collect())
}

/// One `git push` read from the words after `push`.
struct PushPlan<'a> {
  /// The remote that the push names, a path or a URL.
  remote: String,
  /// The refspecs that follow the remote.
  refspecs: Vec<&'a str>,
  /// Whether the push names every branch: `--all`, `--branches` or `--mirror`.
  every_branch: bool,
  /// Whether the push is a dry run, which moves no ref: `--dry-run` or `-n`.
  dry_run: bool,
}

/// The `git push` options that take the next word as their value.
const PUSH_VALUE_OPTIONS: &[&str] = &["-o", "--push-option", "--receive-pack", "--exec"];

/// The `git push` options that name every branch.
const EVERY_BRANCH_OPTIONS: &[&str] = &["--all", "--branches", "--mirror"];

/// The `git push` options that move no ref.
const DRY_RUN_OPTIONS: &[&str] = &["--dry-run", "-n"];

/// The plan of one `git push` from the words after `push`. `--repo <remote>` names the remote and leaves every
/// positional word a refspec; otherwise the first positional word is the remote. `None` when no remote is named.
fn push_plan(args: &[String]) -> Option<PushPlan<'_>> {
  let mut repo_option = None;
  let mut positional = Vec::new();
  let mut every_branch = false;
  let mut dry_run = false;
  let mut index = 0;
  while let Some(word) = args.get(index) {
    index += 1;
    if let Some(value) = word.strip_prefix("--repo=") {
      repo_option = Some(value.to_string());
    } else if word == "--repo" {
      repo_option = args.get(index).cloned();
      index += 1;
    } else if PUSH_VALUE_OPTIONS.contains(&word.as_str()) {
      index += 1;
    } else if EVERY_BRANCH_OPTIONS.contains(&word.as_str()) {
      every_branch = true;
    } else if DRY_RUN_OPTIONS.contains(&word.as_str()) {
      dry_run = true;
    } else if !word.starts_with('-') {
      positional.push(word.as_str());
    }
  }
  let (remote, refspecs) = match repo_option {
    Some(remote) => (remote, positional),
    None => {
      let (remote, refspecs) = positional.split_first()?;
      ((*remote).to_string(), refspecs.to_vec())
    }
  };
  Some(PushPlan { remote, refspecs, every_branch, dry_run })
}

/// The destination of a refspec: the text after its `:`, or the whole refspec when it has none, after a leading `+`.
/// `None` when the destination is empty.
fn destination(refspec: &str) -> Option<&str> {
  let refspec = refspec.strip_prefix('+').unwrap_or(refspec);
  let destination = match refspec.split_once(':') {
    Some((_, destination)) => destination,
    None => refspec,
  };
  (!destination.is_empty()).then_some(destination)
}

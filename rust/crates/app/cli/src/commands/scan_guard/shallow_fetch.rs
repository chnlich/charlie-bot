//! The shallow-fetch rule: refuses a `git fetch` or `git pull` that cuts the history of a shared clone, one under
//! `paths.workspace_dirs`, or of a worktree of one. A worktree shares its clone's history, wherever it lies. The
//! options that cut are `--depth`, `--shallow-since`, `--shallow-exclude`, `--update-shallow`, and `--deepen` in a
//! clone that is not shallow yet. The rule reads the repository's files and runs no git. What it cannot decide passes.

use std::fs;
use std::path::{Path, PathBuf};

use charliebot_core::git::{GIT_DIR_ENV, GIT_DIR_NAME, GIT_PROGRAM};
use charliebot_core::home::charliebot_home_dir;
use charliebot_core::paths;

use super::checkouts::{self, Roots};
use super::git_call::{GitCall, git_call};
use super::started::{self, Homes, absolute};

#[cfg(test)]
mod tests;

/// The options that cut a clone's history.
const CUTTING_OPTIONS: &[&str] =
  &["--depth", "--shallow-since", "--shallow-exclude", "--update-shallow"];

/// The option that moves a shallow clone's boundary further back, which makes a complete clone shallow.
const DEEPEN_OPTION: &str = "--deepen";

/// The refusal for a Bash command that cuts a shared clone's history, or `None` when it runs.
pub(super) fn refusal(command: &str, cwd: &str) -> Option<String> {
  if !command.contains(GIT_PROGRAM) || !["fetch", "pull"].iter().any(|word| command.contains(word))
  {
    return None;
  }
  let homes = Homes {
    user: paths::expanduser("~"),
    profile: charliebot_home_dir().ok()?.to_string_lossy().into_owned(),
  };
  refusal_in(command, cwd, &homes, &checkouts::roots)
}

fn refusal_in(
  command: &str,
  cwd: &str,
  homes: &Homes,
  roots: &dyn Fn() -> Result<Roots, String>,
) -> Option<String> {
  started::find_map(command, cwd, homes, |run| {
    let call = git_call(run.argv, run.dir.unwrap_or("?"))?;
    if !matches!(call.subcommand.as_str(), "fetch" | "pull") {
      return None;
    }
    let options: Vec<&str> = call
      .args
      .iter()
      .take_while(|arg| *arg != "--")
      .filter_map(|arg| {
        let name = arg.split_once('=').map_or(arg.as_str(), |(name, _)| name);
        CUTTING_OPTIONS.iter().chain([&DEEPEN_OPTION]).find(|option| **option == name).copied()
      })
      .collect();
    let option = *options.first()?;
    let clone = common_dir(&call, run.env, homes)?;
    if options.iter().all(|option| *option == DEEPEN_OPTION) && clone.join("shallow").exists() {
      return None;
    }
    let roots = roots().ok()?;
    is_shared(&clone, &roots).then(|| refusal_text(&clone, &call.subcommand, option))
  })
}

/// The git directory that holds the history of the repository a call works on: the common directory of a worktree.
fn common_dir(call: &GitCall, env: &[(String, String)], homes: &Homes) -> Option<PathBuf> {
  let dir = absolute(&call.dir, None, &homes.user)?;
  let explicit = call.git_dir.as_deref().or_else(|| {
    env.iter().rev().find(|(name, _)| name == GIT_DIR_ENV).map(|(_, value)| value.as_str())
  });
  let git_dir = match explicit {
    Some(word) => PathBuf::from(absolute(word, Some(&dir), &homes.user)?),
    None => Path::new(&dir).ancestors().find_map(git_dir_at)?,
  };
  let common = match fs::read_to_string(git_dir.join("commondir")) {
    Ok(text) => git_dir.join(text.trim()),
    Err(_) => git_dir,
  };
  fs::canonicalize(common).ok()
}

/// The git directory of the repository whose top is `dir`: its `.git` directory, the directory that its `.git` file
/// names, or `dir` itself when it is a bare repository.
fn git_dir_at(dir: &Path) -> Option<PathBuf> {
  let dot_git = dir.join(GIT_DIR_NAME);
  if dot_git.is_dir() {
    return Some(dot_git);
  }
  if let Ok(text) = fs::read_to_string(&dot_git) {
    return text.strip_prefix("gitdir:").map(|named| dir.join(named.trim()));
  }
  (dir.join("HEAD").is_file() && dir.join("objects").is_dir()).then(|| dir.to_path_buf())
}

/// Whether the clone whose git directory is `common` is shared: it lies under a workspace dir and is not a clone inside
/// the task worktree dir.
fn is_shared(common: &Path, roots: &Roots) -> bool {
  let real = |root: &str| fs::canonicalize(root).unwrap_or_else(|_| PathBuf::from(root));
  !common.starts_with(real(&roots.worktree))
    && roots.workspaces.iter().any(|workspace| {
      common.strip_prefix(real(workspace)).is_ok_and(|rest| rest.components().next().is_some())
    })
}

fn refusal_text(clone: &Path, subcommand: &str, option: &str) -> String {
  let clone = if clone.ends_with(GIT_DIR_NAME) { clone.parent().unwrap_or(clone) } else { clone };
  format!(
    "This command runs `git {subcommand} {option}` on {}, a clone under paths.workspace_dirs. It cuts the history for \
     every session that shares the clone and its worktrees. Fetch without the option, or make your own clone for a \
     short history: `git clone --depth <n> <url> <new directory>`.",
    clone.display()
  )
}

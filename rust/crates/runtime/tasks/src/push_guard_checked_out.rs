//! The checked-out refusal of a push: a push may not move a branch that a worktree of the local repository it lands in
//! has checked out. The worktree's checkout would then point at a commit its index and files do not match. The push's
//! destination is judged against `git worktree list --porcelain`, so the primary checkout and every linked worktree
//! count. A bare repository checks nothing out, so a push into it is never refused here.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, bail};
use charliebot_core::git::{GIT_DIR_ENV, GIT_PROGRAM, GIT_WORK_TREE_ENV, HEADS_REF_PREFIX};

/// The `file://` scheme that a remote URL may carry before a local path.
const FILE_URL_PREFIX: &str = "file://";

/// The local repository that a push to `url` lands in, as a directory of `repo` (the push's own directory) when the URL
/// names one. A remote URL that names no directory, such as a `host:path` remote, is not a local repository.
pub fn local_repo(url: &str, repo: &Path) -> Option<PathBuf> {
  let local = url.strip_prefix(FILE_URL_PREFIX).unwrap_or(url);
  let path = if Path::new(local).is_absolute() { PathBuf::from(local) } else { repo.join(local) };
  path.is_dir().then_some(path)
}

/// The branch names that the worktrees of the repository at `repo` have checked out.
pub fn checked_out_branches(repo: &Path) -> anyhow::Result<Vec<String>> {
  // An inherited GIT_DIR or GIT_WORK_TREE would name the pushing repository, not the remote that `-C` selects.
  let output = Command::new(GIT_PROGRAM)
    .arg("-C")
    .arg(repo)
    .args(["worktree", "list", "--porcelain"])
    .env_remove(GIT_DIR_ENV)
    .env_remove(GIT_WORK_TREE_ENV)
    .output()
    .with_context(|| format!("run git worktree list in {}", repo.display()))?;
  if !output.status.success() {
    bail!(
      "git worktree list in {} failed: {}",
      repo.display(),
      String::from_utf8_lossy(&output.stderr).trim()
    );
  }
  Ok(
    String::from_utf8_lossy(&output.stdout)
      .lines()
      .filter_map(|line| line.strip_prefix("branch "))
      .filter_map(|ref_name| ref_name.strip_prefix(HEADS_REF_PREFIX))
      .map(str::to_string)
      .collect(),
  )
}

/// The refusal of a push into the local repository at `repo` whose destinations include a branch that one of its
/// worktrees has checked out, or `None`. A destination is a branch name, a `refs/heads/` name, or a pattern with one
/// `*` such as `refs/heads/*` or `feature/*`, which matches every checked-out branch it names. A destination in
/// another ref namespace names no branch and passes.
pub fn refusal(repo: &Path, destinations: &[&str]) -> anyhow::Result<Option<String>> {
  let patterns: Vec<String> =
    destinations.iter().map(|destination| full_ref(destination.trim_start_matches('+'))).collect();
  if patterns.is_empty() {
    return Ok(None);
  }
  let checked_out = checked_out_branches(repo)?;
  Ok(
    checked_out
      .iter()
      .find(|branch| {
        let name = format!("{HEADS_REF_PREFIX}{branch}");
        patterns.iter().any(|pattern| glob_matches(pattern, &name))
      })
      .map(|branch| refusal_text(repo, branch)),
  )
}

/// The refusal of a push that names every branch, `--all` or `--mirror`, into the local repository at `repo` when any
/// of its worktrees has a branch checked out. Such a push moves each branch it names, so the match against each
/// pushed branch is not needed. A bare repository checks nothing out, so it passes.
pub fn refusal_all(repo: &Path) -> anyhow::Result<Option<String>> {
  Ok(checked_out_branches(repo)?.first().map(|branch| refusal_text(repo, branch)))
}

/// The branch that `HEAD` names in the repository at `dir`, or `None` when `HEAD` is detached.
pub fn head_branch(dir: &Path) -> anyhow::Result<Option<String>> {
  let output = Command::new(GIT_PROGRAM)
    .arg("-C")
    .arg(dir)
    .args(["symbolic-ref", "--quiet", "--short", "HEAD"])
    .env_remove(GIT_DIR_ENV)
    .env_remove(GIT_WORK_TREE_ENV)
    .output()
    .with_context(|| format!("run git symbolic-ref in {}", dir.display()))?;
  match output.status.code() {
    Some(0) => Ok(Some(String::from_utf8_lossy(&output.stdout).trim().to_string())),
    Some(1) => Ok(None),
    _ => bail!(
      "git symbolic-ref in {} failed: {}",
      dir.display(),
      String::from_utf8_lossy(&output.stderr).trim()
    ),
  }
}

/// The full ref name that a destination names: a `refs/` name as written, and a branch name as a `refs/heads/` name.
fn full_ref(destination: &str) -> String {
  if destination.starts_with("refs/") {
    destination.to_string()
  } else {
    format!("{HEADS_REF_PREFIX}{destination}")
  }
}

/// Whether `pattern` names `name`: the same text, or a pattern with one `*`, which stands for any text.
fn glob_matches(pattern: &str, name: &str) -> bool {
  match pattern.split_once('*') {
    None => pattern == name,
    Some((prefix, suffix)) => {
      name.len() >= prefix.len() + suffix.len()
        && name.starts_with(prefix)
        && name.ends_with(suffix)
    }
  }
}

fn refusal_text(repo: &Path, branch: &str) -> String {
  format!(
    "This push refuses to move branch {branch}: a worktree of {} has it checked out, and a push would move the commit \
     under that checkout. Push another branch, or move {branch} from its own checkout.",
    repo.display()
  )
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::fs;

  fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
      .arg("-C")
      .arg(dir)
      .args(["-c", "user.name=test", "-c", "user.email=test@example.invalid"])
      .args(args)
      .output()
      .expect("git runs");
    assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
  }

  /// A repository with `main` checked out in its primary worktree and `feature` checked out in a linked worktree.
  fn repository() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let repo = dir.path().join("repo");
    fs::create_dir(&repo).expect("the repository dir");
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "root"]);
    git(&repo, &["branch", "feature"]);
    git(&repo, &["branch", "other"]);
    git(
      &repo,
      &["worktree", "add", "-q", dir.path().join("wt").to_str().expect("utf-8 path"), "feature"],
    );
    dir
  }

  #[test]
  #[ignore = "integration"]
  fn a_push_into_a_checked_out_branch_is_refused_and_an_unchecked_one_passes() {
    let dir = repository();
    let repo = dir.path().join("repo");
    for destination in ["main", "refs/heads/main", "+refs/heads/main", "feature"] {
      let reason = refusal(&repo, &[destination]).expect("the check runs");
      assert!(reason.is_some(), "{destination} is checked out and refused");
    }
    assert_eq!(refusal(&repo, &["other"]).expect("the check runs"), None);
    assert_eq!(refusal(&repo, &["refs/tags/v1"]).expect("the check runs"), None);
  }

  /// A bare repository at `dir/origin.git`, made by `git init --bare`.
  fn bare_repository(dir: &Path) -> PathBuf {
    let bare = dir.join("origin.git");
    let output =
      Command::new("git").args(["init", "-q", "--bare"]).arg(&bare).output().expect("git runs");
    assert!(output.status.success());
    bare
  }

  #[test]
  #[ignore = "integration"]
  fn a_wildcard_destination_matches_the_checked_out_branches_it_names() {
    let dir = repository();
    let repo = dir.path().join("repo");
    for destination in ["refs/heads/*", "*", "refs/*", "ma*", "fea*ure"] {
      assert!(
        refusal(&repo, &[destination]).expect("the check runs").is_some(),
        "{destination} is refused"
      );
    }
    for destination in ["refs/heads/other/*", "feature/*", "refs/tags/*", "x*"] {
      assert_eq!(refusal(&repo, &[destination]).expect("the check runs"), None, "{destination}");
    }
  }

  #[test]
  fn an_all_or_mirror_push_is_refused_while_a_branch_is_checked_out() {
    let dir = repository();
    let repo = dir.path().join("repo");
    assert!(refusal_all(&repo).expect("the check runs").is_some());
    let bare = bare_repository(dir.path());
    assert_eq!(refusal_all(&bare).expect("the check runs"), None);
  }

  #[test]
  fn the_head_branch_is_read_and_a_detached_head_names_none() {
    let dir = repository();
    let repo = dir.path().join("repo");
    assert_eq!(head_branch(&repo).expect("the read runs"), Some("main".to_string()));
    git(&repo, &["checkout", "-q", "--detach"]);
    assert_eq!(head_branch(&repo).expect("the read runs"), None);
  }

  #[test]
  fn a_bare_repository_checks_nothing_out() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let bare = bare_repository(dir.path());
    assert_eq!(refusal(&bare, &["main"]).expect("the check runs"), None);
  }

  #[test]
  fn a_url_names_a_local_repository_only_when_it_is_a_directory() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let repo = dir.path();
    assert_eq!(local_repo(".", repo), Some(repo.to_path_buf()));
    assert_eq!(local_repo(repo.to_str().expect("utf-8"), Path::new("/")), Some(repo.to_path_buf()));
    assert_eq!(
      local_repo(&format!("file://{}", repo.display()), Path::new("/")),
      Some(repo.to_path_buf())
    );
    assert_eq!(local_repo("git@example.invalid:team/project.git", repo), None);
    assert_eq!(local_repo("https://example.invalid/project.git", repo), None);
  }
}

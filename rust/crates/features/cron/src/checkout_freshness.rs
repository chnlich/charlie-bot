//! The checkout freshness check of a cron fire: a fire whose `prompt_file` lies in a git checkout runs only when the
//! checkout's HEAD is the tip of a reference that origin holds, `origin/main`, `origin/dev` or the checkout's upstream
//! branch. The check fetches `origin` first, so the references are current. A prompt outside any checkout, or in a
//! checkout with no `origin`, or with none of those references, has nothing to be stale against, and its fire runs.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use charliebot_core::git::{
  GIT_DIR_ENV, GIT_DIR_NAME, GIT_PROGRAM, GIT_WORK_TREE_ENV, REMOTE_NAME,
};
use charliebot_core::repo_root::RepoRoot;

use crate::config::ScheduledTaskConfig;
use crate::loader;

/// The default branches of origin that a checkout's HEAD may match.
const DEFAULT_BRANCHES: [&str; 2] = ["main", "dev"];

/// The reason a fire of `task` is refused because a checkout that holds one of its prompt files is stale, or `None`.
/// A check that cannot run, such as a fetch that fails, refuses the fire too, with its error named, so the fire is
/// recorded once rather than retried on every tick. The check fetches origin, so it runs on the blocking pool.
pub(crate) async fn stale_refusal(
  task: &ScheduledTaskConfig,
  repo: &RepoRoot,
) -> anyhow::Result<Option<String>> {
  let name = task.name.clone();
  let prompts = loader::task_prompt_paths(task, repo)?;
  tokio::task::spawn_blocking(move || {
    for prompt in prompts {
      let reason = match stale_reason(&name, &prompt) {
        Ok(Some(reason)) => reason,
        Ok(None) => continue,
        Err(error) => format!(
          "cron task {name} did not run: the checkout of its prompt_file {} could not be checked: {error}",
          prompt.display()
        ),
      };
      return Ok(Some(reason));
    }
    Ok(None)
  })
  .await?
}

/// The reason the fire of task `name` is refused because the checkout that holds `prompt` is stale, or `None` when the
/// fire may run. The error is a git failure, which the fire reports.
pub(crate) fn stale_reason(name: &str, prompt: &Path) -> Result<Option<String>, String> {
  let Some(root) = checkout_root(prompt) else {
    return Ok(None);
  };
  if !git(&root, &["remote"])?.lines().any(|remote| remote == REMOTE_NAME) {
    return Ok(None);
  }
  git(&root, &["fetch", "--quiet", REMOTE_NAME])
    .map_err(|error| format!("fetch origin of {}: {error}", root.display()))?;
  let head = git(&root, &["rev-parse", "HEAD"])?;
  let mut references = Vec::new();
  for branch in DEFAULT_BRANCHES {
    if let Some(sha) = reference(&root, &format!("refs/remotes/{REMOTE_NAME}/{branch}"))? {
      references.push((format!("{REMOTE_NAME}/{branch}"), sha));
    }
  }
  if let Some(sha) = reference(&root, "@{u}")? {
    references.push(("@{u}".to_string(), sha));
  }
  if references.is_empty() || references.iter().any(|(_, sha)| *sha == head) {
    return Ok(None);
  }
  let tips: Vec<String> = references.iter().map(|(name, sha)| format!("{name} {sha}")).collect();
  Ok(Some(format!(
    "cron task {name} did not run: its prompt_file {} is in the checkout {}, whose HEAD {head} is not the tip of {}. \
     Update the checkout to its origin branch, then fire again.",
    prompt.display(),
    root.display(),
    tips.join(", ")
  )))
}

/// The checkout that holds `prompt`: the nearest ancestor directory with a `.git` entry.
fn checkout_root(prompt: &Path) -> Option<PathBuf> {
  prompt.ancestors().skip(1).find(|dir| dir.join(GIT_DIR_NAME).exists()).map(Path::to_path_buf)
}

/// The commit that the reference `name` names in `root`, or `None` when the reference is absent. `rev-parse --verify
/// --quiet` exits 1 for an absent reference and names no error, so any other failure is an error.
fn reference(root: &Path, name: &str) -> Result<Option<String>, String> {
  let output = git_output(root, &["rev-parse", "--verify", "--quiet", name])?;
  match output.status.code() {
    Some(0) => Ok(Some(String::from_utf8_lossy(&output.stdout).trim().to_string())),
    Some(1) => Ok(None),
    _ => Err(String::from_utf8_lossy(&output.stderr).trim().to_string()),
  }
}

/// The trimmed standard output of a git command run in `root`; its standard error when the command fails. A fetch that
/// needs credentials fails at once rather than waiting for a prompt that no one answers.
fn git(root: &Path, args: &[&str]) -> Result<String, String> {
  let output = git_output(root, args)?;
  if !output.status.success() {
    return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
  }
  Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// The output of a git command run in `root`, whatever its exit status. An error means git did not run.
fn git_output(root: &Path, args: &[&str]) -> Result<Output, String> {
  Command::new(GIT_PROGRAM)
    .arg("-C")
    .arg(root)
    .args(args)
    .env("GIT_TERMINAL_PROMPT", "0")
    .env_remove(GIT_DIR_ENV)
    .env_remove(GIT_WORK_TREE_ENV)
    .output()
    .map_err(|error| format!("run git {} in {}: {error}", args.join(" "), root.display()))
}

#[cfg(test)]
pub(crate) mod tests {
  use super::*;
  use std::fs;
  use tempfile::TempDir;

  /// Runs git in `dir` with the hooks off, so a work run's push guard does not judge the fixture's pushes.
  fn run(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
      .arg("-C")
      .arg(dir)
      .args([
        "-c",
        "user.name=test",
        "-c",
        "user.email=test@example.invalid",
        "-c",
        "core.hooksPath=/dev/null",
      ])
      .args(args)
      .output()
      .expect("git runs");
    assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
  }

  /// A bare origin whose `main` holds one commit, and a checkout of it. Returns the temporary directory, the origin
  /// path, and the checkout path.
  pub(crate) fn origin_and_checkout() -> (TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let origin = dir.path().join("origin.git");
    let seed = dir.path().join("seed");
    let checkout = dir.path().join("checkout");
    Command::new("git")
      .args(["init", "-q", "--bare", "-b", "main"])
      .arg(&origin)
      .output()
      .expect("git runs");
    fs::create_dir(&seed).expect("the seed dir");
    run(&seed, &["init", "-q", "-b", "main"]);
    run(&seed, &["commit", "-q", "--allow-empty", "-m", "first"]);
    run(&seed, &["remote", "add", "origin", origin.to_str().expect("utf-8 path")]);
    run(&seed, &["push", "-q", "origin", "main"]);
    let clone = Command::new("git")
      .args(["clone", "-q"])
      .arg(&origin)
      .arg(&checkout)
      .output()
      .expect("git runs");
    assert!(clone.status.success(), "{}", String::from_utf8_lossy(&clone.stderr));
    (dir, origin, checkout)
  }

  /// The commit that the checkout's HEAD names.
  pub(crate) fn checkout_head(checkout: &Path) -> String {
    git(checkout, &["rev-parse", "HEAD"]).expect("the checkout HEAD")
  }

  /// Advances origin's `main` by one commit from another clone.
  pub(crate) fn advance_origin(dir: &Path, origin: &Path) -> String {
    let other = dir.join("other");
    Command::new("git").args(["clone", "-q"]).arg(origin).arg(&other).output().expect("git runs");
    run(&other, &["commit", "-q", "--allow-empty", "-m", "second"]);
    run(&other, &["push", "-q", "origin", "main"]);
    String::from_utf8_lossy(
      &Command::new("git")
        .arg("-C")
        .arg(&other)
        .args(["rev-parse", "HEAD"])
        .output()
        .expect("git runs")
        .stdout,
    )
    .trim()
    .to_string()
  }

  #[test]
  #[ignore = "integration"]
  fn a_checkout_at_origin_main_passes() {
    let (_dir, _origin, checkout) = origin_and_checkout();
    let prompt = checkout.join("prompts/nightly.md");
    fs::create_dir(checkout.join("prompts")).expect("the prompts dir");
    fs::write(&prompt, "Run the nightly check.\n").expect("the prompt");
    assert_eq!(stale_reason("nightly", &prompt), Ok(None));
  }

  #[test]
  #[ignore = "integration"]
  fn a_checkout_behind_origin_main_is_refused_and_the_refusal_names_both_shas() {
    let (dir, origin, checkout) = origin_and_checkout();
    let head = git(&checkout, &["rev-parse", "HEAD"]).expect("the checkout HEAD");
    let prompt = checkout.join("nightly.md");
    fs::write(&prompt, "Run the nightly check.\n").expect("the prompt");
    let tip = advance_origin(dir.path(), &origin);
    let reason =
      stale_reason("nightly", &prompt).expect("the check runs").expect("the fire is refused");
    assert!(reason.contains(&head) && reason.contains(&tip), "{reason}");
    assert!(reason.contains("origin/main") && reason.contains("cron task nightly"), "{reason}");
  }

  #[test]
  fn a_checkout_whose_origin_cannot_be_fetched_is_an_error_that_names_the_fetch() {
    let (_dir, origin, checkout) = origin_and_checkout();
    fs::remove_dir_all(&origin).expect("remove the origin");
    let prompt = checkout.join("nightly.md");
    fs::write(&prompt, "Run the nightly check.\n").expect("the prompt");
    let error = stale_reason("nightly", &prompt).expect_err("the fetch fails");
    assert!(error.contains("fetch origin"), "{error}");
  }

  #[test]
  fn a_prompt_outside_any_checkout_passes_without_a_fetch() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let prompt = dir.path().join("nightly.md");
    fs::write(&prompt, "Run the nightly check.\n").expect("the prompt");
    assert_eq!(stale_reason("nightly", &prompt), Ok(None));
  }

  #[test]
  fn a_checkout_with_no_origin_passes() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let repo = dir.path().join("repo");
    fs::create_dir(&repo).expect("the repo dir");
    run(&repo, &["init", "-q", "-b", "main"]);
    run(&repo, &["commit", "-q", "--allow-empty", "-m", "first"]);
    let prompt = repo.join("nightly.md");
    fs::write(&prompt, "Run the nightly check.\n").expect("the prompt");
    assert_eq!(stale_reason("nightly", &prompt), Ok(None));
  }
}

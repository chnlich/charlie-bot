//! The diff-selected integration tests of a landing: a base branch that carries `dev/integration-selection/
//! run-pre-land.mjs` has them run on the head. A review starts the run beside itself (`start`), and `charliebot land`
//! reads the result for the head it is about to write (`check`), running the script itself when the head has none.
//!
//! Only `failed_real` refuses a landing: a test that failed twice on the head and passed on the merge base. A run that
//! did not finish (`timed_out`, `error`, no result) lets the landing go on, since main's Integration run still precedes
//! a release. Every `check` of a declaring base appends one line to `selected-integration-history.jsonl` in the session
//! directory.
//!
//! The run works in a detached checkout of the head under the session directory, never in the task's worktree:
//! `dev/remote-run/run.sh` holds one lock per tree, so a run there would refuse the reviewer's own builds. The path is
//! the same for every head of the session, so the build host keeps its build outputs between them, and one file lock
//! lets one run at a time use it.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::Write as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use charliebot_core::git::{
  worktree_add_detached_args, worktree_prune_args, worktree_remove_forced_args,
};
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use serde::{Deserialize, Serialize};
use tokio::process::Command;

use super::shared::{GIT_READ_TIMEOUT, GIT_WRITE_TIMEOUT, now_rfc3339};
use crate::git;

/// The script a base declares the check with, relative to the repository root.
const SCRIPT: &str = "dev/integration-selection/run-pre-land.mjs";
const HISTORY_NAME: &str = "selected-integration-history.jsonl";
const LOCK_NAME: &str = "selected-integration.lock";
const TREE_NAME: &str = "selected-integration-tree";
/// The budget of a run beside a review, which leaves room for the rerun and the base round without delaying anyone.
const REVIEW_BUDGET: Duration = Duration::from_secs(480);
/// The longest a landing waits for the result, its wait for an in-flight run included.
const LAND_BUDGET: Duration = Duration::from_secs(300);
/// How long past its own `--timeout-secs` the script may take to write its result before it is stopped.
const KILL_GRACE: Duration = Duration::from_secs(30);
const LOCK_POLL: Duration = Duration::from_millis(500);

/// One head of one task, as a run of the script needs it.
#[derive(Clone, Debug)]
pub(crate) struct Target {
  pub(crate) session_dir: PathBuf,
  pub(crate) repo: PathBuf,
  pub(crate) base_ref: String,
  pub(crate) sha: String,
}

impl Target {
  fn result_path(&self) -> PathBuf {
    self.session_dir.join(format!("selected-integration-{}.json", self.sha))
  }
}

/// The fields of the script's result file that a landing reads.
#[derive(Debug, Default, Deserialize)]
struct RunResult {
  outcome: String,
  #[serde(default)]
  real_failures: Vec<String>,
  #[serde(default)]
  flaky_failures: Vec<String>,
  #[serde(default)]
  base_red_failures: Vec<String>,
  #[serde(default)]
  duration_ms: u64,
}

#[derive(Serialize)]
struct HistoryLine<'a> {
  timestamp: String,
  head_sha: &'a str,
  outcome: &'a str,
  real_failures: &'a [String],
  flaky_failures: &'a [String],
  base_red_failures: &'a [String],
  duration_ms: u64,
  refused: bool,
}

/// Starts the run for `target` in the background when its base declares the check and the head has no result. Returns
/// at once: the caller's review runs beside it.
pub(crate) fn start(target: Target) {
  tokio::spawn(async move {
    if !declared(&target).await {
      return;
    }
    if let Err(error) = run_once(&target, "node", REVIEW_BUDGET).await {
      tracing::warn!(target: "charliebot_tasks", sha = %target.sha, error = %format!("{error:#}"),
        "selected_integration_start_failed");
    }
  });
}

/// Refuses the landing of `target` when its selected integration tests found a confirmed regression.
pub(crate) async fn check(target: &Target) -> anyhow::Result<()> {
  check_with(target, "node", LAND_BUDGET).await
}

async fn check_with(target: &Target, program: &str, budget: Duration) -> anyhow::Result<()> {
  if !declared(target).await {
    return Ok(());
  }
  let result = match run_once(target, program, budget).await {
    Ok(Some(result)) => result,
    Ok(None) => RunResult { outcome: "timed_out".to_string(), ..RunResult::default() },
    Err(error) => {
      tracing::warn!(target: "charliebot_tasks", sha = %target.sha, error = %format!("{error:#}"),
        "selected_integration_run_failed");
      RunResult { outcome: "error".to_string(), ..RunResult::default() }
    }
  };
  let refused = result.outcome == "failed_real";
  match result.outcome.as_str() {
    "passed" | "empty" | "failed_real" => {}
    "failed_flaky_or_base_red" => {
      tracing::warn!(target: "charliebot_tasks", sha = %target.sha, flaky = ?result.flaky_failures,
        base_red = ?result.base_red_failures, "selected_integration_flaky_or_base_red");
    }
    outcome => {
      tracing::warn!(target: "charliebot_tasks", sha = %target.sha, outcome, "selected_integration_incomplete");
    }
  }
  record(target, &result, refused)?;
  if refused {
    anyhow::bail!(
      "landing refused before the write: these integration tests fail twice on head {} and pass on {}:\n{}",
      target.sha,
      target.base_ref,
      result.real_failures.join("\n")
    );
  }
  Ok(())
}

async fn declared(target: &Target) -> bool {
  let spec = format!("{}:{SCRIPT}", target.base_ref);
  git::git_stdout(&target.repo, &["cat-file", "-e", &spec], GIT_READ_TIMEOUT, "git cat-file")
    .await
    .0
}

fn read_result(path: &Path) -> anyhow::Result<Option<RunResult>> {
  let bytes = match std::fs::read(path) {
    Ok(bytes) => bytes,
    Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
    Err(error) => return Err(error).with_context(|| path.display().to_string()),
  };
  serde_json::from_slice(&bytes).map(Some).with_context(|| path.display().to_string())
}

/// The result of the head, from a run that has ended or from a run made here once no other run of the session is in
/// flight. `None` when `budget` ends first.
async fn run_once(
  target: &Target,
  program: &str,
  budget: Duration,
) -> anyhow::Result<Option<RunResult>> {
  let result_path = target.result_path();
  if let Some(result) = read_result(&result_path)? {
    return Ok(Some(result));
  }
  let deadline = Instant::now() + budget;
  let Some(_lock) = lock(&target.session_dir.join(LOCK_NAME), deadline).await? else {
    return Ok(None);
  };
  // The run that held the lock may have been this head's.
  if let Some(result) = read_result(&result_path)? {
    return Ok(Some(result));
  }
  let remaining = deadline.saturating_duration_since(Instant::now()).as_secs();
  if remaining == 0 {
    return Ok(None);
  }
  let tree = target.session_dir.join(TREE_NAME);
  add_tree(target, &tree).await?;
  let ran = run_script(target, program, &tree, remaining).await;
  remove_tree(target, &tree).await;
  if !ran? {
    return Ok(None);
  }
  read_result(&result_path)?
    .map(Some)
    .with_context(|| format!("{SCRIPT} ended without writing {}", result_path.display()))
}

/// The session's run lock, or `None` when another run still holds it at `deadline`. Dropping the file releases it.
async fn lock(path: &Path, deadline: Instant) -> anyhow::Result<Option<File>> {
  let file = OpenOptions::new()
    .create(true)
    .truncate(false)
    .write(true)
    .open(path)
    .with_context(|| path.display().to_string())?;
  loop {
    match file.try_lock() {
      Ok(()) => return Ok(Some(file)),
      Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
        tokio::time::sleep(LOCK_POLL).await;
      }
      Err(TryLockError::WouldBlock) => return Ok(None),
      Err(TryLockError::Error(error)) => {
        return Err(error).with_context(|| path.display().to_string());
      }
    }
  }
}

async fn add_tree(target: &Target, tree: &Path) -> anyhow::Result<()> {
  // A run that was killed leaves its checkout behind.
  if tree.exists() {
    remove_tree(target, tree).await;
  }
  let path = tree.display().to_string();
  let (ok, _, err) = git::git_stdout(
    &target.repo,
    &worktree_add_detached_args(&path, &target.sha),
    GIT_WRITE_TIMEOUT,
    "git worktree add",
  )
  .await;
  anyhow::ensure!(ok, "git worktree add --detach {path} {} failed: {err}", target.sha);
  Ok(())
}

/// A removal that fails is logged: the next run of the session removes the checkout again before it adds its own.
async fn remove_tree(target: &Target, tree: &Path) {
  let path = tree.display().to_string();
  let (ok, _, err) = git::git_stdout(
    &target.repo,
    &worktree_remove_forced_args(&path),
    GIT_WRITE_TIMEOUT,
    "git worktree remove",
  )
  .await;
  if !ok {
    tracing::warn!(target: "charliebot_tasks", path, error = err, "selected_integration_tree_remove_failed");
    if let Err(error) = std::fs::remove_dir_all(tree) {
      tracing::warn!(target: "charliebot_tasks", path, %error, "selected_integration_tree_remove_failed");
    }
    git::git_stdout(&target.repo, &worktree_prune_args(), GIT_WRITE_TIMEOUT, "git worktree prune")
      .await;
  }
}

/// Runs the script in `tree`. `false` when it outlived its own limit and was stopped, with every process it started.
/// Its exit status is not read: the result file states the outcome.
async fn run_script(
  target: &Target,
  program: &str,
  tree: &Path,
  timeout_secs: u64,
) -> anyhow::Result<bool> {
  let mut command = std::process::Command::new(program);
  command
    .arg(SCRIPT)
    .args(["--base", &target.base_ref, "--head", &target.sha])
    .args(["--timeout-secs", &timeout_secs.to_string(), "--result-file"])
    .arg(target.result_path())
    .current_dir(tree)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .process_group(0);
  let mut child = Command::from(command)
    .kill_on_drop(true)
    .spawn()
    .with_context(|| format!("cannot run {program} {SCRIPT}"))?;
  let group = child.id().and_then(|id| i32::try_from(id).ok()).map(Pid::from_raw);
  match tokio::time::timeout(Duration::from_secs(timeout_secs) + KILL_GRACE, child.wait()).await {
    Ok(status) => {
      status.with_context(|| format!("waiting for {SCRIPT}"))?;
      Ok(true)
    }
    Err(_) => {
      if let Some(group) = group {
        // The group may have ended since the wait gave up.
        let _ = killpg(group, Signal::SIGTERM);
      }
      Ok(false)
    }
  }
}

fn record(target: &Target, result: &RunResult, refused: bool) -> anyhow::Result<()> {
  let path = target.session_dir.join(HISTORY_NAME);
  let mut line = serde_json::to_string(&HistoryLine {
    timestamp: now_rfc3339(),
    head_sha: &target.sha,
    outcome: &result.outcome,
    real_failures: &result.real_failures,
    flaky_failures: &result.flaky_failures,
    base_red_failures: &result.base_red_failures,
    duration_ms: result.duration_ms,
    refused,
  })?;
  line.push('\n');
  OpenOptions::new()
    .create(true)
    .append(true)
    .open(&path)
    .and_then(|mut file| file.write_all(line.as_bytes()))
    .with_context(|| format!("cannot append to {}", path.display()))
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::process::Command as StdCommand;

  use charliebot_shell_harness::write_executable;
  use serde_json::Value;

  use super::*;

  fn git(repo: &Path, args: &[&str]) -> String {
    let output = StdCommand::new("git")
      .arg("-C")
      .arg(repo)
      .args(["-c", "user.name=Synthetic", "-c", "user.email=synthetic@example.test"])
      .args(args)
      .output()
      .expect("git runs");
    assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8_lossy(&output.stdout).trim().to_string()
  }

  /// A one-commit repository on `main`, with the script when `declaring`, and an empty session directory.
  fn target(root: &Path, declaring: bool) -> Target {
    let repo = root.join("repo");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    if declaring {
      let script = repo.join(SCRIPT);
      fs::create_dir_all(script.parent().unwrap()).unwrap();
      fs::write(script, "").unwrap();
    }
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "base"]);
    let session_dir = root.join("session");
    fs::create_dir(&session_dir).unwrap();
    let sha = git(&repo, &["rev-parse", "HEAD"]);
    Target { session_dir, repo, base_ref: "main".to_string(), sha }
  }

  fn result_json(outcome: &str, real: &[&str]) -> String {
    serde_json::json!({ "outcome": outcome, "real_failures": real, "flaky_failures": ["a flaky"],
      "base_red_failures": [], "duration_ms": 7 })
    .to_string()
  }

  fn history(target: &Target) -> Vec<Value> {
    let text = fs::read_to_string(target.session_dir.join(HISTORY_NAME)).unwrap_or_default();
    text.lines().map(|line| serde_json::from_str(line).unwrap()).collect()
  }

  /// A program that cannot start: a check that runs anything shows it as an `error` outcome.
  const NO_PROGRAM: &str = "/nonexistent/node";

  #[tokio::test]
  async fn a_base_without_the_script_is_not_checked() {
    let root = tempfile::tempdir().unwrap();
    let target = target(root.path(), false);
    check_with(&target, NO_PROGRAM, LAND_BUDGET).await.unwrap();
    assert!(history(&target).is_empty());
  }

  #[tokio::test]
  async fn an_existing_result_is_judged_without_a_new_run_and_only_a_real_failure_refuses() {
    let root = tempfile::tempdir().unwrap();
    let target = target(root.path(), true);
    for outcome in ["passed", "empty", "failed_flaky_or_base_red", "timed_out", "error"] {
      fs::write(target.result_path(), result_json(outcome, &[])).unwrap();
      check_with(&target, NO_PROGRAM, LAND_BUDGET).await.unwrap();
      let line = history(&target).pop().unwrap();
      assert_eq!(
        (line["outcome"].as_str(), line["refused"].as_bool()),
        (Some(outcome), Some(false))
      );
    }
    fs::write(target.result_path(), result_json("failed_real", &["crate t::one", "b > two"]))
      .unwrap();
    let text = check_with(&target, NO_PROGRAM, LAND_BUDGET).await.unwrap_err().to_string();
    assert!(text.contains("crate t::one") && text.contains("b > two"), "{text}");
    let line = history(&target).pop().unwrap();
    assert_eq!(line["refused"], true);
    assert_eq!(line["head_sha"], target.sha.as_str());
  }

  #[tokio::test]
  async fn a_head_without_a_result_runs_the_script_in_its_own_checkout() {
    let root = tempfile::tempdir().unwrap();
    let target = target(root.path(), true);
    let program = root.path().join("node");
    // The last argument is the result file; the checkout the script runs in holds the script.
    write_executable(
      &program,
      format!(
        "#!/usr/bin/env bash\ntest -f \"$1\" || exit 2\nprintf '%s' '{}' >\"${{@: -1}}\"\nexit 1\n",
        result_json("failed_real", &["crate t::one"])
      ),
    );
    let program = program.to_str().unwrap();
    let text = check_with(&target, program, LAND_BUDGET).await.unwrap_err().to_string();
    assert!(text.contains("crate t::one"), "{text}");
    assert!(!target.session_dir.join(TREE_NAME).exists());
  }

  #[tokio::test]
  async fn a_run_that_outlives_the_landing_budget_does_not_refuse() {
    let root = tempfile::tempdir().unwrap();
    let target = target(root.path(), true);
    let held = lock(&target.session_dir.join(LOCK_NAME), Instant::now()).await.unwrap();
    assert!(held.is_some());
    check_with(&target, NO_PROGRAM, Duration::ZERO).await.unwrap();
    assert_eq!(history(&target).pop().unwrap()["outcome"], "timed_out");
  }
}

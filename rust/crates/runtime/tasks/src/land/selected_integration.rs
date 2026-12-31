//! The diff-selected integration tests of a landing: a base branch that carries `dev/integration-selection/
//! run-pre-land.mjs` has them run on the head. A review starts the run beside itself (`start`), and the queued command
//! judges the head while it waits for its other checks (`entry_checks`), which never wait for this one.
//!
//! A *verdict* is a result whose outcome is `passed`, `passed_partial` (the run passed but left selected targets out,
//! which `not_run` names), `empty`, `failed_real` or `failed_flaky_or_base_red`. It is kept
//! in the session directory under the change's git patch-id, so a rebased or re-messaged head reuses it. Any other
//! result (`not_ready`, `timed_out`, `error`) is not final: the next asker runs the script again. A script that exits 0
//! and writes no result file ended `not_ready`; with any other exit status, a missing result file is an `error`. Only
//! `failed_real` refuses a landing: a test that failed twice on the head and passed on the merge base. A landing with no
//! verdict goes on, since main's integration jobs still precede a release. Each queued landing of a declaring base
//! appends one line to `selected-integration-history.jsonl` in the session directory.
//!
//! The run works in a detached checkout of the head, never in the task's worktree. The checkouts are *slots* of a pool
//! that the sessions of one repository share, because the build host keeps one remote tree per local path: a slot stays
//! between runs and moves with `git checkout`, so its build outputs stay warm. A slot's file lock gives it to one run at
//! a time. The base round's tree comes from a smaller set of slots; a run that finds none free leaves the script its
//! temporary tree. One more lock in the session directory lets one run of the session go at a time, so a second asker
//! waits for the first one's verdict. The script process inherits these locks, so they last as long as it does, also
//! when the process that started it exits first. Making a slot also takes the repository's worktree lock
//! (`charliebot_core::repo_worktree_lock`), which the script does not inherit.
//!
//! A local run (no `remote_run.hosts`) serializes its compiles through the host's full-compile lock after the session
//! lock and before the slot locks, and waits for 30 GiB of free build space before the script. The shared lock module
//! states the waiting bound. A run that gets no lock or space ends without a verdict, so the landing goes on.

mod compile_coordination;
#[cfg(test)]
mod compile_tests;

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{ErrorKind, Write as _};
use std::os::fd::BorrowedFd;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use charliebot_core::git::{GIT_DIR_NAME, object_exists_args, worktree_prune_args};
use charliebot_core::home::state_dir;
use charliebot_core::repo_worktree_lock;
use nix::fcntl::{FcntlArg, FdFlag, fcntl};
use nix::sys::signal::{Signal, kill, killpg};
use nix::unistd::Pid;
use serde::{Deserialize, Serialize};
use tokio::process::{Child, Command};

pub(crate) use compile_coordination::local_compile_lock;
use compile_coordination::{
  FreeSpaceProbe, InheritedLock, compile_space_ready, production_free_space_probe,
  take_compile_lock,
};

use super::shared::{GIT_READ_TIMEOUT, GIT_WRITE_TIMEOUT, now_rfc3339};
use crate::compile_slots::POOL_DIR_NAME;
use crate::git;

/// The script a base declares the check with, relative to the repository root.
pub const SELECTED_INTEGRATION_SCRIPT: &str = "dev/integration-selection/run-pre-land.mjs";
const HISTORY_NAME: &str = "selected-integration-history.jsonl";
/// The output of the session's latest run of the script, overwritten by the next one.
const LOG_NAME: &str = "selected-integration-last.log";
/// The log of the latest run that ended `error`, or what stopped a run from reporting. Only a later error overwrites it.
const ERROR_LOG_NAME: &str = "selected-integration-last-error.log";
/// How much of the log's end a warning about an `error` result quotes.
const LOG_TAIL_LINES: usize = 12;
const LOCK_NAME: &str = "selected-integration.lock";
/// The directory under the home's state directory that holds every repository's pool.
const HEAD_SLOTS: usize = 4;
const BASE_SLOTS: usize = 2;
/// The budget of one run, which leaves room for a build-slot wait, the rerun and the base round. A queued command
/// stops waiting for it much earlier.
const RUN_BUDGET: Duration = Duration::from_secs(900);
/// How long past its own `--timeout-secs` the script may take to write its result before it is stopped.
const KILL_GRACE: Duration = Duration::from_secs(30);
/// How long a stopped run's processes may take to end on SIGTERM before they are killed. It outlasts the stop of the
/// remote build in `dev/remote-run/run.sh`, which waits up to 15 s over SSH for the remote tree's lock.
const STOP_GRACE: Duration = Duration::from_secs(25);
const STOP_POLL: Duration = Duration::from_millis(50);
const LOCK_POLL: Duration = Duration::from_millis(500);

/// One head of one task, as a run of the script needs it.
#[derive(Clone, Debug)]
pub(crate) struct Target {
  pub(crate) session_dir: PathBuf,
  /// The slots of `repo`, as `pool_dir` names them.
  pub(crate) pool_dir: PathBuf,
  pub(crate) repo: PathBuf,
  pub(crate) base_ref: String,
  pub(crate) sha: String,
  /// The host's full-compile lock when the selected integration compiles locally; `None` on a host with build hosts.
  pub(crate) compile_lock: Option<PathBuf>,
}

/// The pool that the sessions of `repo` share under the profile home `home`.
pub(crate) fn pool_dir(home: &Path, repo: &Path) -> PathBuf {
  let name = repo.display().to_string().replace('/', "-");
  state_dir(home).join(POOL_DIR_NAME).join(name.trim_start_matches('-'))
}

/// The fields of the script's result file that a landing reads.
#[derive(Debug, Default, Deserialize)]
pub(super) struct RunResult {
  pub(super) outcome: String,
  #[serde(default)]
  pub(super) real_failures: Vec<String>,
  #[serde(default)]
  flaky_failures: Vec<String>,
  #[serde(default)]
  base_red_failures: Vec<String>,
  #[serde(default)]
  not_run: Vec<String>,
  #[serde(default)]
  duration_ms: u64,
}

impl RunResult {
  fn without_run(outcome: &str) -> Self {
    Self { outcome: outcome.to_string(), ..Self::default() }
  }

  pub(super) fn not_ready() -> Self {
    Self::without_run("not_ready")
  }

  pub(super) fn is_verdict(&self) -> bool {
    matches!(
      self.outcome.as_str(),
      "passed" | "passed_partial" | "empty" | "failed_real" | "failed_flaky_or_base_red"
    )
  }

  pub(super) fn refuses(&self) -> bool {
    self.outcome == "failed_real"
  }
}

#[derive(Serialize)]
struct HistoryLine<'a> {
  timestamp: String,
  head_sha: &'a str,
  outcome: &'a str,
  real_failures: &'a [String],
  flaky_failures: &'a [String],
  base_red_failures: &'a [String],
  #[serde(skip_serializing_if = "<[String]>::is_empty")]
  not_run: &'a [String],
  duration_ms: u64,
  refused: bool,
}

/// Starts the run for `target` in the background when its base declares the check and the change has no verdict. Returns
/// at once: the caller's review runs beside it.
pub(crate) fn start(target: Target) {
  tokio::spawn(async move {
    if declared(&target).await {
      settle(&target).await;
    }
  });
}

pub(super) async fn declared(target: &Target) -> bool {
  let spec = format!("{}:{SELECTED_INTEGRATION_SCRIPT}", target.base_ref);
  git::git_stdout(&target.repo, &object_exists_args(&spec), GIT_READ_TIMEOUT, "git cat-file")
    .await
    .0
}

/// The verdict that the session already holds for the change, if any.
pub(super) async fn cached_verdict(target: &Target) -> Option<RunResult> {
  stored_verdict(target, &result_path(target).await)
}

/// The result of the change: its verdict, or how a run made here ended without one. A run that fails to start or to
/// report is `error`. Dropping the future stops the run.
pub(super) async fn settle(target: &Target) -> RunResult {
  settle_with(target, "node").await
}

/// `settle`, with `program` running the script.
async fn settle_with(target: &Target, program: &str) -> RunResult {
  settle_within(target, program, RUN_BUDGET).await
}

/// `settle_with` with its budget given, for tests of a wait that loses to the budget.
async fn settle_within(target: &Target, program: &str, budget: Duration) -> RunResult {
  match run_once(target, program, budget).await {
    Ok(Some(result)) => result,
    Ok(None) => RunResult::not_ready(),
    Err(error) => {
      tracing::warn!(target: "charliebot_tasks", sha = %target.sha, error = %format!("{error:#}"),
        "selected_integration_run_failed");
      keep_error(target, format!("sha {}: {error:#}\n", target.sha).as_bytes());
      RunResult::without_run("error")
    }
  }
}

/// Appends the line of one queued landing that ends its entry checks with `result`.
pub(super) fn conclude(target: &Target, result: &RunResult) -> anyhow::Result<()> {
  match result.outcome.as_str() {
    "passed" | "empty" | "not_ready" | "failed_real" => {}
    "passed_partial" => {
      tracing::warn!(target: "charliebot_tasks", sha = %target.sha, not_run = ?result.not_run,
        "selected_integration_passed_partial");
      // Stdout carries the command's JSON answer only.
      eprintln!("selected integration: passed_partial, not run: {}", result.not_run.join(", "));
    }
    "failed_flaky_or_base_red" => {
      tracing::warn!(target: "charliebot_tasks", sha = %target.sha, flaky = ?result.flaky_failures,
        base_red = ?result.base_red_failures, "selected_integration_flaky_or_base_red");
    }
    outcome => {
      tracing::warn!(target: "charliebot_tasks", sha = %target.sha, outcome, "selected_integration_incomplete");
    }
  }
  record(target, result)
}

/// Where the verdict of the change is kept: by patch-id, or by sha when the change has no patch or git cannot say.
async fn result_path(target: &Target) -> PathBuf {
  let id = match git::change_patch_id(&target.repo, &target.base_ref, &target.sha).await {
    Ok(Some(id)) => id,
    Ok(None) => target.sha.clone(),
    Err(error) => {
      tracing::warn!(target: "charliebot_tasks", sha = %target.sha, error, "selected_integration_patch_id_failed");
      target.sha.clone()
    }
  };
  target.session_dir.join(format!("selected-integration-patch-{id}.json"))
}

/// The verdict in `patch_path`, or in the file named for the head that an earlier release wrote.
fn stored_verdict(target: &Target, patch_path: &Path) -> Option<RunResult> {
  let by_sha = target.session_dir.join(format!("selected-integration-{}.json", target.sha));
  [patch_path, &by_sha].into_iter().find_map(|path| match read_result(path) {
    Ok(result) => result.filter(RunResult::is_verdict),
    Err(error) => {
      tracing::warn!(target: "charliebot_tasks", sha = %target.sha, error = %format!("{error:#}"),
        "selected_integration_read_failed");
      None
    }
  })
}

fn read_result(path: &Path) -> anyhow::Result<Option<RunResult>> {
  let bytes = match std::fs::read(path) {
    Ok(bytes) => bytes,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
    Err(error) => return Err(error).with_context(|| path.display().to_string()),
  };
  serde_json::from_slice(&bytes).map(Some).with_context(|| path.display().to_string())
}

/// The change's verdict, from an earlier run or from a run made here once no other run of the session is in flight; a
/// run made here can also end without one. `None` when `budget` ends first or the script leaves the run `not_ready`
/// without a result file.
async fn run_once(
  target: &Target,
  program: &str,
  budget: Duration,
) -> anyhow::Result<Option<RunResult>> {
  run_once_with_free(target, program, budget, production_free_space_probe()).await
}

/// `run_once`, with the free-space reading given.
async fn run_once_with_free(
  target: &Target,
  program: &str,
  budget: Duration,
  free_space: FreeSpaceProbe,
) -> anyhow::Result<Option<RunResult>> {
  let result_path = result_path(target).await;
  if let Some(result) = stored_verdict(target, &result_path) {
    return Ok(Some(result));
  }
  let deadline = Instant::now() + budget;
  std::fs::create_dir_all(&target.session_dir)
    .with_context(|| format!("cannot create {}", target.session_dir.display()))?;
  let Some(session_lock) = lock(&target.session_dir.join(LOCK_NAME), deadline).await? else {
    return Ok(None);
  };
  // The run that held the lock may have been this change's.
  if let Some(result) = stored_verdict(target, &result_path) {
    return Ok(Some(result));
  }
  // The order is a deadlock rule: session lock, compile lock, then the slot locks. A run waiting for a compile holds
  // no slot, so an idle slot cleanup can take every slot lock without waiting for this one.
  let compile = match &target.compile_lock {
    Some(path) => {
      let Some((lock, compile_deadline)) =
        take_compile_lock(path, &target.session_dir, &target.sha, deadline).await?
      else {
        return Ok(None);
      };
      Some((lock, compile_deadline))
    }
    None => None,
  };
  std::fs::create_dir_all(&target.pool_dir)
    .with_context(|| format!("cannot create {}", target.pool_dir.display()))?;
  let Some((tree, head_lock)) =
    take_slot(&target.pool_dir, "head-slot", HEAD_SLOTS, deadline).await?
  else {
    return Ok(None);
  };
  let base_slot = take_slot(&target.pool_dir, "base-slot", BASE_SLOTS, Instant::now()).await?;
  if let Some((_, compile_deadline)) = &compile
    && !compile_space_ready(&target.pool_dir, &tree, *compile_deadline, &free_space).await?
  {
    return Ok(None);
  }
  if !check_out(target, &tree, deadline).await? {
    return Ok(None);
  }
  let remaining = deadline.saturating_duration_since(Instant::now()).as_secs();
  if remaining == 0 {
    return Ok(None);
  }
  // A result without a verdict from an earlier run would read as this run's.
  match std::fs::remove_file(&result_path) {
    Err(error) if error.kind() != ErrorKind::NotFound => {
      return Err(error).with_context(|| result_path.display().to_string());
    }
    _ => {}
  }
  let mut locks = vec![InheritedLock::File(session_lock)];
  if let Some((lock, _)) = compile {
    locks.push(InheritedLock::Compile(lock));
  }
  locks.push(InheritedLock::File(head_lock));
  let base_tree = base_slot.map(|(path, file)| {
    locks.push(InheritedLock::File(file));
    path
  });
  let script = Script { tree: &tree, base_tree: base_tree.as_deref(), result_path: &result_path };
  let Some(status) = run_script(target, program, &script, remaining, locks).await? else {
    return Ok(None);
  };
  let log = target.session_dir.join(LOG_NAME);
  let Some(result) = read_result(&result_path)? else {
    anyhow::ensure!(
      status.success(),
      "{SELECTED_INTEGRATION_SCRIPT} ended without writing {}: {}",
      result_path.display(),
      log_tail(&log)
    );
    return Ok(None);
  };
  if result.outcome == "error" {
    tracing::warn!(target: "charliebot_tasks", sha = %target.sha, log = %log.display(),
      error = %log_tail(&log), "selected_integration_error");
    match std::fs::read(&log) {
      Ok(bytes) => keep_error(target, &bytes),
      Err(error) => {
        keep_error(target, format!("cannot read {}: {error}\n", log.display()).as_bytes())
      }
    }
  }
  Ok(Some(result))
}

/// Writes `text` to the session's error log. A failed write is only logged: the run's `error` result stands.
fn keep_error(target: &Target, text: &[u8]) {
  let path = target.session_dir.join(ERROR_LOG_NAME);
  if let Err(error) = std::fs::write(&path, text) {
    tracing::warn!(target: "charliebot_tasks", path = %path.display(), %error,
      "selected_integration_error_log_failed");
  }
}

/// The last lines of the run's log, or why it cannot be read.
fn log_tail(path: &Path) -> String {
  match std::fs::read(path) {
    Ok(bytes) => {
      let text = String::from_utf8_lossy(&bytes);
      let lines: Vec<&str> = text.lines().collect();
      lines[lines.len().saturating_sub(LOG_TAIL_LINES)..].join("\n")
    }
    Err(error) => format!("cannot read the log: {error}"),
  }
}

/// The lock of `path`, or `None` when another run still holds it at `deadline`. Dropping the file releases it.
pub(super) async fn lock(path: &Path, deadline: Instant) -> anyhow::Result<Option<File>> {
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

/// The first free slot of `count` named `name`, with its lock, or `None` when all are held at `deadline`.
async fn take_slot(
  pool_dir: &Path,
  name: &str,
  count: usize,
  deadline: Instant,
) -> anyhow::Result<Option<(PathBuf, File)>> {
  loop {
    for slot in 0..count {
      let tree = pool_dir.join(format!("{name}-{slot}"));
      if let Some(file) = lock(&tree.with_extension("lock"), Instant::now()).await? {
        return Ok(Some((tree, file)));
      }
    }
    if Instant::now() >= deadline {
      return Ok(None);
    }
    tokio::time::sleep(LOCK_POLL).await;
  }
}

/// Puts the slot at `tree` on the head with no untracked file left, and keeps the ignored ones. `git checkout` rewrites
/// only the files that differ, so the build host rebuilds only those. A slot that cannot be moved is made again. `false`
/// when the repository's worktree lock is still held at `deadline`.
async fn check_out(target: &Target, tree: &Path, deadline: Instant) -> anyhow::Result<bool> {
  let Target { repo, sha, .. } = target;
  if tree.join(GIT_DIR_NAME).exists() {
    let checkout = ["checkout", "-q", "--force", "--detach", sha];
    let (moved, _, err) = git::git_stdout(tree, &checkout, GIT_WRITE_TIMEOUT, "git checkout").await;
    if moved
      && git::git_stdout(tree, &["clean", "-q", "-ffd"], GIT_WRITE_TIMEOUT, "git clean").await.0
    {
      return Ok(true);
    }
    tracing::warn!(target: "charliebot_tasks", tree = %tree.display(), error = %err,
      "selected_integration_tree_remade");
  }
  // The slot's lock guards its files, so removing them needs no worktree lock.
  if tree.exists() {
    std::fs::remove_dir_all(tree).with_context(|| format!("cannot remove {}", tree.display()))?;
  }
  let Some(lock) = repo_worktree_lock::lock_by(repo, deadline).await? else {
    return Ok(false);
  };
  let (ok, _, err) =
    git::git_stdout(repo, &worktree_prune_args(), GIT_WRITE_TIMEOUT, "git worktree prune").await;
  anyhow::ensure!(ok, "git worktree prune failed in {}: {err}", repo.display());
  git::git_add_detached_releasing(lock, repo, tree, sha).await?;
  Ok(true)
}

/// The paths of one run of the script.
struct Script<'a> {
  tree: &'a Path,
  base_tree: Option<&'a Path>,
  result_path: &'a Path,
}

/// The running script, its process group and the locks of what it works in. Dropping it before the script ends stops it
/// (`stop`) and returns at once, because a landing must not wait for it.
struct Running {
  child: Option<Child>,
  locks: Vec<InheritedLock>,
}

impl Drop for Running {
  fn drop(&mut self) {
    if let Some(child) = self.child.take() {
      stop(child, std::mem::take(&mut self.locks), STOP_GRACE);
    }
  }
}

/// Sends SIGTERM to `child` alone, which passes it on: a signal to the whole group would also end the SSH call with
/// which `run.sh` stops its remote build. A thread then holds `locks` until the child's group is gone, and kills the
/// group after `grace`.
fn stop(mut child: Child, locks: Vec<InheritedLock>, grace: Duration) {
  let Some(pid) = child.id().and_then(|id| i32::try_from(id).ok()).map(Pid::from_raw) else {
    return;
  };
  // The child may have ended since its last wait.
  let _ = kill(pid, Signal::SIGTERM);
  std::thread::spawn(move || {
    let deadline = Instant::now() + grace;
    loop {
      // A failed reap leaves the child in the group, which the kill after the grace then covers.
      let _ = child.try_wait();
      if killpg(pid, None).is_err() {
        break;
      }
      if Instant::now() >= deadline {
        let _ = killpg(pid, Signal::SIGKILL);
        break;
      }
      std::thread::sleep(STOP_POLL);
    }
    drop(locks);
  });
}

/// Runs the script in its tree and returns its exit status, or `None` when it outlived its own limit and was stopped,
/// with every process it started.
async fn run_script(
  target: &Target,
  program: &str,
  script: &Script<'_>,
  timeout_secs: u64,
  locks: Vec<InheritedLock>,
) -> anyhow::Result<Option<ExitStatus>> {
  let log_path = target.session_dir.join(LOG_NAME);
  let log = File::create(&log_path).with_context(|| log_path.display().to_string())?;
  let mut command = std::process::Command::new(program);
  command
    .arg(SELECTED_INTEGRATION_SCRIPT)
    .args(["--base", &target.base_ref, "--head", &target.sha])
    .args(["--timeout-secs", &timeout_secs.to_string()]);
  if let Some(base_tree) = script.base_tree {
    command.arg("--base-tree").arg(base_tree);
  }
  command
    .arg("--result-file")
    .arg(script.result_path)
    .current_dir(script.tree)
    .stdin(Stdio::null())
    .stdout(log.try_clone().with_context(|| log_path.display().to_string())?)
    .stderr(log)
    .process_group(0);
  let lock_fds: Vec<_> = locks.iter().map(InheritedLock::fd).collect();
  // SAFETY: the closure only calls fcntl, which is async-signal-safe, on descriptors that `locks` keeps open past the
  // spawn.
  unsafe {
    command.pre_exec(move || {
      for &fd in &lock_fds {
        fcntl(BorrowedFd::borrow_raw(fd), FcntlArg::F_SETFD(FdFlag::empty()))?;
      }
      Ok(())
    });
  }
  let child = Command::from(command)
    .spawn()
    .with_context(|| format!("cannot run {program} {SELECTED_INTEGRATION_SCRIPT}"))?;
  let mut running = Running { child: Some(child), locks };
  let limit = Duration::from_secs(timeout_secs) + KILL_GRACE;
  let Some(child) = running.child.as_mut() else {
    return Ok(None);
  };
  match tokio::time::timeout(limit, child.wait()).await {
    Ok(status) => {
      let status = status.with_context(|| format!("waiting for {SELECTED_INTEGRATION_SCRIPT}"))?;
      running.child = None;
      Ok(Some(status))
    }
    Err(_) => Ok(None),
  }
}

fn record(target: &Target, result: &RunResult) -> anyhow::Result<()> {
  let path = target.session_dir.join(HISTORY_NAME);
  let mut line = serde_json::to_string(&HistoryLine {
    timestamp: now_rfc3339(),
    head_sha: &target.sha,
    outcome: &result.outcome,
    real_failures: &result.real_failures,
    flaky_failures: &result.flaky_failures,
    base_red_failures: &result.base_red_failures,
    not_run: &result.not_run,
    duration_ms: result.duration_ms,
    refused: result.refuses(),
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

  fn commit(repo: &Path, file: &str, text: &str) -> String {
    fs::write(repo.join(file), text).unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "-m", file]);
    git(repo, &["rev-parse", "HEAD"])
  }

  /// A repository whose branch `work` adds one file to `main`, and a session directory and pool under `root`.
  fn target(root: &Path) -> Target {
    let repo = root.join("repo");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    fs::create_dir_all(repo.join(SELECTED_INTEGRATION_SCRIPT).parent().unwrap()).unwrap();
    commit(&repo, SELECTED_INTEGRATION_SCRIPT, "");
    git(&repo, &["switch", "-q", "-c", "work"]);
    let sha = commit(&repo, "change.txt", "change\n");
    Target {
      session_dir: root.join("session"),
      pool_dir: root.join("pool"),
      repo,
      base_ref: "main".to_string(),
      sha,
      compile_lock: None,
    }
  }

  /// A stand-in for `node` that runs `body`, then writes a result of `outcome` to the last argument.
  fn stub(root: &Path, body: &str, outcome: &str) -> String {
    let program = root.join("node");
    let result = serde_json::json!({ "outcome": outcome, "real_failures": ["crate t::one"] });
    write_executable(
      &program,
      format!("#!/usr/bin/env bash\n{body}\nprintf '%s' '{result}' >\"${{@: -1}}\"\n"),
    );
    program.display().to_string()
  }

  fn lines(path: &Path) -> Vec<String> {
    fs::read_to_string(path).unwrap_or_default().lines().map(str::to_string).collect()
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_verdict_follows_the_patch_to_a_rebased_head_and_not_ready_is_run_again() {
    for (outcome, runs_after) in [("passed", 1), ("failed_real", 1), ("not_ready", 2)] {
      let root = tempfile::tempdir().unwrap();
      let mut target = target(root.path());
      let runs = root.path().join("runs");
      let program = stub(root.path(), &format!("echo run >>'{}'", runs.display()), outcome);
      run_once(&target, &program, RUN_BUDGET).await.unwrap().unwrap();

      git(&target.repo, &["switch", "-q", "main"]);
      commit(&target.repo, "other.txt", "other\n");
      git(&target.repo, &["switch", "-q", "work"]);
      git(&target.repo, &["rebase", "-q", "main"]);
      git(&target.repo, &["commit", "-q", "--amend", "-m", "change\n\nView: /x"]);
      let rebased = git(&target.repo, &["rev-parse", "HEAD"]);
      assert_ne!(rebased, target.sha);
      target.sha = rebased;

      let reused = cached_verdict(&target).await.map(|result| result.outcome);
      assert_eq!(reused.as_deref(), (runs_after == 1).then_some(outcome));
      run_once(&target, &program, RUN_BUDGET).await.unwrap().unwrap();
      assert_eq!(lines(&runs).len(), runs_after, "{outcome}");
    }
  }

  #[test]
  fn a_partial_pass_is_a_verdict_that_lands_and_its_history_line_names_what_did_not_run() {
    let root = tempfile::tempdir().unwrap();
    let result: RunResult =
      serde_json::from_str(r#"{"outcome":"passed_partial","not_run":["charliebot-cron"]}"#)
        .unwrap();
    assert!(result.is_verdict() && !result.refuses());
    let target = Target {
      session_dir: root.path().to_path_buf(),
      pool_dir: root.path().join("pool"),
      repo: root.path().to_path_buf(),
      base_ref: "main".to_string(),
      sha: "abc".to_string(),
      compile_lock: None,
    };
    conclude(&target, &result).unwrap();
    let line: serde_json::Value =
      serde_json::from_str(&lines(&root.path().join(HISTORY_NAME))[0]).unwrap();
    assert_eq!(line["not_run"], serde_json::json!(["charliebot-cron"]));
  }

  async fn until(done: impl Fn() -> bool) {
    while !done() {
      tokio::time::sleep(Duration::from_millis(5)).await;
    }
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_dropped_run_signals_the_script_alone_and_keeps_its_locks_until_the_cleanup_ends() {
    let root = tempfile::tempdir().unwrap();
    let target = target(root.path());
    let path = |name: &str| root.path().join(name).display().to_string();
    // The script has a member of its group, as `run.sh` has its SSH call, and cleans up on SIGTERM before it ends it.
    let body = format!(
      "bash -c 'trap \"touch {signalled}\" TERM; touch {member}; while :; do sleep 0.01; done' & member=$!\n\
       trap 'sleep 0.1; touch {cleaned}; kill -KILL $member; wait; exit' TERM\n\
       ls -l /proc/$$/fd >{fds}; until [ -e {member} ]; do sleep 0.01; done; touch {started}\n\
       while :; do sleep 0.01; done",
      signalled = path("signalled"),
      member = path("member"),
      cleaned = path("cleaned"),
      fds = path("fds"),
      started = path("started"),
    );
    let program = stub(root.path(), &body, "passed");
    let mut run = Box::pin(run_once(&target, &program, RUN_BUDGET));
    tokio::select! {
      _ = &mut run => panic!("the script runs until it is stopped"),
      () = until(|| root.path().join("started").exists()) => {}
    }
    drop(run);
    // The script holds the lock itself, so the lock outlasts the process that started it.
    assert!(fs::read_to_string(path("fds")).unwrap().contains("head-slot-0.lock"));
    let slot_lock = target.pool_dir.join("head-slot-0.lock");
    lock(&slot_lock, Instant::now() + Duration::from_secs(5)).await.unwrap().unwrap();
    assert!(root.path().join("cleaned").exists());
    assert!(!root.path().join("signalled").exists());
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_script_that_ignores_sigterm_is_killed_with_its_group_after_the_grace() {
    let root = tempfile::tempdir().unwrap();
    let ready = root.path().join("ready");
    let body = format!("trap '' TERM; touch '{}'; while :; do sleep 0.01; done", ready.display());
    let mut command = Command::new("bash");
    command.args(["-c", &body]).process_group(0);
    let child = command.spawn().unwrap();
    until(|| ready.exists()).await;
    let held = root.path().join("held.lock");
    let file = lock(&held, Instant::now()).await.unwrap().unwrap();
    stop(child, vec![InheritedLock::File(file)], Duration::from_millis(100));
    assert!(lock(&held, Instant::now()).await.unwrap().is_none());
    lock(&held, Instant::now() + Duration::from_secs(5)).await.unwrap().unwrap();
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_later_run_overwrites_the_last_log_and_keeps_the_error_log() {
    let root = tempfile::tempdir().unwrap();
    let target = target(root.path());
    for (said, outcome) in [("tree is locked", "error"), ("slow", "timed_out"), ("fine", "passed")]
    {
      let program = stub(root.path(), &format!("echo '{said}'"), outcome);
      run_once(&target, &program, RUN_BUDGET).await.unwrap().unwrap();
      assert_eq!(lines(&target.session_dir.join(LOG_NAME)), [said]);
      assert_eq!(lines(&target.session_dir.join(ERROR_LOG_NAME)), ["tree is locked"]);
    }
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_missing_result_file_is_not_ready_after_exit_0_and_an_error_otherwise() {
    let root = tempfile::tempdir().unwrap();
    let target = target(root.path());
    let runs = root.path().join("runs");
    let error_log = target.session_dir.join(ERROR_LOG_NAME);
    fs::create_dir_all(&target.session_dir).unwrap();
    fs::write(&error_log, "an earlier error\n").unwrap();
    let body = |status: u8| format!("echo run >>'{}'; exit {status}", runs.display());

    let yields = stub(root.path(), &body(0), "passed");
    for run in 1..=2 {
      assert_eq!(settle_with(&target, &yields).await.outcome, "not_ready");
      assert_eq!(lines(&runs).len(), run);
      assert_eq!(lines(&error_log), ["an earlier error"]);
    }

    let fails = stub(root.path(), &body(2), "passed");
    assert_eq!(settle_with(&target, &fails).await.outcome, "error");
    assert!(fs::read_to_string(&error_log).unwrap().contains("ended without writing"));
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn sessions_reuse_a_slot_in_place_and_concurrent_runs_take_distinct_slots() {
    let root = tempfile::tempdir().unwrap();
    let first = target(root.path());
    let ran_in = root.path().join("ran-in");
    let gate = root.path().join("gate");
    // Each run leaves an ignored file, which a later run of the same slot still finds.
    fs::write(first.repo.join(".git/info/exclude"), "warm\n").unwrap();
    let body = format!(
      "echo \"$PWD $(test -e warm && echo warm || echo cold)\" >>'{}'; touch warm\n\
       until [ -e '{}' ]; do sleep 0.05; done",
      ran_in.display(),
      gate.display()
    );
    let program = stub(root.path(), &body, "not_ready");
    let second = Target { session_dir: root.path().join("session-2"), ..first.clone() };
    let budget = Duration::from_secs(30);
    // The stubs wait for the gate, so a run that ends opens it: the other run's stub then ends too.
    let run = async |target: &Target| {
      let result = run_once(target, &program, budget).await;
      fs::write(&gate, "").unwrap();
      result
    };
    let release = async {
      let started = until(|| lines(&ran_in).len() >= 2 || gate.exists());
      // A timeout opens the gate too, and the assertions below then report what the runs did.
      let _ = tokio::time::timeout(budget, started).await;
      fs::write(&gate, "").unwrap();
    };
    let (one, two, ()) = tokio::join!(run(&first), run(&second), release);
    one.unwrap().unwrap();
    two.unwrap().unwrap();
    let slot = |index: usize| first.pool_dir.join(format!("head-slot-{index}"));
    let mut seen = lines(&ran_in);
    seen.sort();
    assert_eq!(seen, [0, 1].map(|index| format!("{} cold", slot(index).display())));

    let third = Target { session_dir: root.path().join("session-3"), ..first.clone() };
    run_once(&third, &program, budget).await.unwrap().unwrap();
    assert_eq!(lines(&ran_in).pop().unwrap(), format!("{} warm", slot(0).display()));
  }
}

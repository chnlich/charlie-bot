//! The pre-land check: the model-free tests that a base branch declares, run on a head before a landing writes it.
//!
//! The base declares the check by carrying `dev/check-pre-land.sh` at its tip, as it declares the leak scanner. The
//! landing runs the base's copy of the script, read from the base, on the head: a head that edits the script changes no
//! check that runs. A base without the script has no check.
//!
//! The queued command owns the run (`entry_checks`), so no `land` call waits for it: a run waits for build slots and
//! can outlast a foreground command. It tests the committed head in the session's own checkout, `pre-land-tree` under
//! the session directory, never in the task's worktree. The checkout stays between landings until one lands, and moves to
//! each head with `git checkout`, which rewrites only the files that differ: the build host keeps one remote tree per
//! local path, and Cargo there rebuilds what has a new file time. A landing that puts its head on the base removes the
//! checkout and its registration in the repository (`remove_checkout`). The disk sweep's `run_files` class removes the
//! one of a closed or archived session; the registration that leaves is pruned by the `git worktree prune` that
//! `check_out` runs before it makes any checkout of the repository. One file lock lets one run or removal at a time use
//! the checkout. The script's output goes
//! to `pre-land.log` in the session directory. The run has a process group of its own, which ends with the run's future.
//! A run that fails or times out reports its wait for the checkout, its waits for build slots and the rest (the check
//! time) apart; the slot waits come from the lines that `dev/remote-run/remote-exec.pl` prints into the log.
//!
//! The queued write runs no check again: the patch it writes is the one this run checked.

use std::fmt::{self, Display, Formatter};
use std::fs::File;
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use charliebot_core::git::{GIT_DIR_NAME, object_exists_args, worktree_prune_args};
use charliebot_core::repo_worktree_lock;
use charliebot_store::layout;
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use tokio::process::{Child, Command};

use super::selected_integration::lock;
use super::shared::{GIT_READ_TIMEOUT, GIT_WRITE_TIMEOUT, TaskLanding};
use crate::git;

/// The script that a base declares to run its pre-land check, relative to the repository root.
pub(crate) const PRE_LAND_CHECK: &str = "dev/check-pre-land.sh";
/// How long one check may take, its waits for the checkout and for build slots included.
pub(super) const PRE_LAND_TIMEOUT: Duration = Duration::from_secs(60 * 60);
const LOG_NAME: &str = "pre-land.log";
/// The line that the script prints for each failing check, before the check's name.
const FAILED_PREFIX: &str = "pre-land check failed: ";
/// The lines of `remote-exec.pl` around a build slot wait. Only a whole line counts: the output of a test that quotes
/// one is indented or prefixed.
const SLOT_WAITING_LINE: &str = "remote-exec: waiting for a build slot";
const SLOT_ACQUIRED_PREFIX: &str = "remote-exec: build slot acquired after ";
/// The last lines of the check's output that a record quotes.
const TAIL_LINES: usize = 40;
/// How long a stopped check's processes may take to end on SIGTERM before they are killed.
const STOP_GRACE: Duration = Duration::from_secs(10);
const STOP_POLL: Duration = Duration::from_millis(50);

/// How one check ended.
#[derive(Debug)]
pub(super) enum Verdict {
  Passed,
  /// `failed` holds each failing check as the script's line names it. `cause` is the exit status, the run's times and
  /// the last lines of the output.
  Failed {
    failed: Vec<String>,
    cause: String,
  },
  /// The check did not end within its bound; `cause` names the step, the run's times and the last lines of the output.
  TimedOut {
    cause: String,
  },
}

/// The script that `base_ref` declares for the check, or None when it declares none.
pub(super) async fn declared(worktree: &Path, base_ref: &str) -> anyhow::Result<Option<String>> {
  let spec = format!("{base_ref}:{PRE_LAND_CHECK}");
  if !git::git_stdout(worktree, &object_exists_args(&spec), GIT_READ_TIMEOUT, "git cat-file")
    .await
    .0
  {
    return Ok(None);
  }
  let (ok, script, err) =
    git::git_stdout(worktree, &["show", &spec], GIT_READ_TIMEOUT, "git show").await;
  if !ok {
    anyhow::bail!("cannot read {spec}: {err}");
  }
  Ok(Some(script))
}

/// Runs `script`, the base's copy of the check, on the commit `sha` of the task's repository, within `bound`.
pub(super) async fn run(
  ctx: &TaskLanding,
  script: &str,
  sha: &str,
  bound: Duration,
) -> anyhow::Result<Verdict> {
  let started = Instant::now();
  let log = ctx.session_dir.join(LOG_NAME);
  let mut progress = Progress::default();
  let ended =
    tokio::time::timeout(bound, run_in_tree(ctx, script, sha, &log, bound, &mut progress)).await;
  let elapsed = started.elapsed();
  // Before this run creates its log, the file holds an earlier run's output.
  let output = if progress.log_created { read_log(&log)? } else { String::new() };
  // A run that never got the checkout spent all its time waiting for it.
  let times = Times::of(&output, elapsed, progress.lock_wait.unwrap_or(elapsed));
  let (verdict, word) = match ended {
    Ok(Ok(Some(status))) if status.success() => (Verdict::Passed, "passed"),
    Ok(Ok(Some(status))) => {
      let mut failed: Vec<String> =
        output.lines().filter(|line| line.starts_with(FAILED_PREFIX)).map(str::to_string).collect();
      if failed.is_empty() {
        failed.push(format!("{FAILED_PREFIX}{PRE_LAND_CHECK}"));
      }
      let cause = format!(
        "{PRE_LAND_CHECK} {status} on {sha} ({times})
{}",
        tail(&output)
      );
      (Verdict::Failed { failed, cause }, "failed")
    }
    Ok(Ok(None)) | Err(_) => {
      let cause = format!(
        "the pre-land check {PRE_LAND_CHECK} of {sha} did not end within {} s ({times})
{}",
        bound.as_secs(),
        tail(&output)
      );
      (Verdict::TimedOut { cause }, "timed out")
    }
    Ok(Err(error)) => return Err(error),
  };
  eprintln!("pre-land check of {sha}: {word} after {} s ({times})", elapsed.as_secs());
  Ok(verdict)
}

/// Removes the session's checkout and its registration in the repository, once no run holds the checkout, which it
/// waits for at most `wait`. A removal that fails only warns: the landing's result stands, and the disk sweep removes
/// the checkout after the session closes.
pub(super) async fn remove_checkout(ctx: &TaskLanding, wait: Duration) {
  let tree = layout::pre_land_tree_dir(&ctx.session_dir);
  if !tree.exists() {
    return;
  }
  let removed = async {
    let held = lock(&layout::pre_land_lock_path(&ctx.session_dir), Instant::now() + wait).await?;
    let _lock = held.context("a pre-land check still holds it")?;
    git::git_remove_detached_worktree(&ctx.repo_path, &tree).await
  };
  if let Err(error) = removed.await {
    // `charliebot land` installs no log subscriber, so the warning goes to its stderr.
    eprintln!("warning: the pre-land checkout {} is not removed: {error:#}", tree.display());
  }
}

/// How far a run got, kept outside its future so that it is still known when the bound drops the future.
#[derive(Default)]
struct Progress {
  /// How long the run waited for the checkout; None while it waits.
  lock_wait: Option<Duration>,
  log_created: bool,
}

/// Where one run's time went.
struct Times {
  lock_wait: Duration,
  /// The sum of the slot waits that ended.
  slot_wait: Duration,
  /// The run ended while a command still waited for a slot. The log does not tell how long that wait was, so
  /// `check_time` includes it.
  still_waiting: bool,
  check_time: Duration,
}

impl Times {
  fn of(output: &str, elapsed: Duration, lock_wait: Duration) -> Self {
    let mut slot_wait = Duration::ZERO;
    let mut still_waiting = false;
    for line in output.lines() {
      if line == SLOT_WAITING_LINE {
        still_waiting = true;
      } else if let Some(wait) = line
        .strip_prefix(SLOT_ACQUIRED_PREFIX)
        .and_then(|rest| rest.strip_suffix(" s"))
        .and_then(|seconds| seconds.parse().ok())
        .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
      {
        slot_wait += wait;
        still_waiting = false;
      }
    }
    let check_time = elapsed.saturating_sub(lock_wait).saturating_sub(slot_wait);
    Self { lock_wait, slot_wait, still_waiting, check_time }
  }
}

impl Display for Times {
  fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
    if self.lock_wait >= Duration::from_secs(1) {
      write!(f, "checkout lock wait: {} s, ", self.lock_wait.as_secs())?;
    }
    let (least, most) = if self.still_waiting { ("at least ", "at most ") } else { ("", "") };
    let (slot, check) = (self.slot_wait.as_secs(), self.check_time.as_secs());
    write!(f, "slot wait: {least}{slot} s, check time: {most}{check} s")?;
    if self.still_waiting {
      f.write_str(", still waiting for a build slot")?;
    }
    Ok(())
  }
}

/// The script's exit status, or None when another run of the session still holds the checkout after `bound`.
async fn run_in_tree(
  ctx: &TaskLanding,
  script: &str,
  sha: &str,
  log: &Path,
  bound: Duration,
  progress: &mut Progress,
) -> anyhow::Result<Option<ExitStatus>> {
  std::fs::create_dir_all(&ctx.session_dir)
    .with_context(|| format!("cannot create {}", ctx.session_dir.display()))?;
  let waiting = Instant::now();
  let Some(_lock) =
    lock(&layout::pre_land_lock_path(&ctx.session_dir), Instant::now() + bound).await?
  else {
    return Ok(None);
  };
  progress.lock_wait = Some(waiting.elapsed());
  let tree = layout::pre_land_tree_dir(&ctx.session_dir);
  check_out(&ctx.repo_path, &tree, sha).await?;
  let output = File::create(log).with_context(|| format!("cannot create {}", log.display()))?;
  progress.log_created = true;
  let errors = output.try_clone().with_context(|| format!("cannot open {}", log.display()))?;
  let mut command = std::process::Command::new("bash");
  command
    .arg("-c")
    .arg(script)
    .current_dir(&tree)
    .stdin(Stdio::null())
    .stdout(output)
    .stderr(errors)
    .process_group(0);
  let child = Command::from(command)
    .spawn()
    .with_context(|| format!("cannot run {PRE_LAND_CHECK} in {}", tree.display()))?;
  // Declared after the lock, so the processes end before the next run can take the checkout.
  let mut group = Group::of(child)?;
  let status = group.child.wait().await;
  status.map(Some).with_context(|| format!("waiting for {PRE_LAND_CHECK} in {}", tree.display()))
}

/// Puts the checkout at `tree` on `sha`, with nothing of an earlier run left beside the committed files. A checkout that
/// cannot be moved, such as one that a killed `git` left broken, is made again.
async fn check_out(repo: &Path, tree: &Path, sha: &str) -> anyhow::Result<()> {
  if tree.join(GIT_DIR_NAME).exists() {
    let checkout = ["checkout", "-q", "--force", "--detach", sha];
    let (moved, _, err) = git::git_stdout(tree, &checkout, GIT_WRITE_TIMEOUT, "git checkout").await;
    let cleaned = moved
      && git::git_stdout(tree, &["clean", "-q", "-ffd"], GIT_WRITE_TIMEOUT, "git clean").await.0;
    if cleaned {
      return Ok(());
    }
    tracing::warn!(target: "charliebot_tasks", tree = %tree.display(), error = %err, "pre_land_tree_remade");
  }
  if tree.exists() {
    std::fs::remove_dir_all(tree).with_context(|| format!("cannot remove {}", tree.display()))?;
  }
  let lock = repo_worktree_lock::lock(repo).await?;
  let (ok, _, err) =
    git::git_stdout(repo, &worktree_prune_args(), GIT_WRITE_TIMEOUT, "git worktree prune").await;
  anyhow::ensure!(ok, "git worktree prune failed in {}: {err}", repo.display());
  git::git_add_detached_releasing(lock, repo, tree, sha).await
}

/// The running script and every process it started. Dropping it stops the ones still running and returns once they are
/// gone.
struct Group {
  child: Child,
  id: Pid,
}

impl Group {
  fn of(child: Child) -> anyhow::Result<Self> {
    let id = child.id().context("the started check has no process id")?;
    Ok(Self { child, id: Pid::from_raw(i32::try_from(id)?) })
  }

  /// Signals the group. `false` once it holds no process. An ended child is reaped first, so it does not count.
  fn signal(&mut self, signal: Option<Signal>) -> bool {
    // A failed reap leaves the child in the group, which the kill after the grace then covers.
    let _ = self.child.try_wait();
    killpg(self.id, signal).is_ok()
  }
}

impl Drop for Group {
  fn drop(&mut self) {
    // A drop cannot await, and the caller's next step must find the processes gone, so this waits in place.
    let deadline = Instant::now() + STOP_GRACE;
    let mut alive = self.signal(Some(Signal::SIGTERM));
    while alive && Instant::now() < deadline {
      std::thread::sleep(STOP_POLL);
      alive = self.signal(None);
    }
    if alive {
      self.signal(Some(Signal::SIGKILL));
    }
  }
}

fn read_log(log: &Path) -> anyhow::Result<String> {
  let bytes = std::fs::read(log).with_context(|| format!("cannot read {}", log.display()))?;
  Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn tail(output: &str) -> String {
  let lines: Vec<&str> = output.lines().collect();
  lines[lines.len().saturating_sub(TAIL_LINES)..].join(
    "
",
  )
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::io::{BufRead as _, BufReader};
  use std::path::PathBuf;
  use std::process::Command as StdCommand;

  use charliebot_shell_harness::write_executable;

  use super::*;

  fn git(repo: &Path, args: &[&str]) {
    let output = StdCommand::new("git").arg("-C").arg(repo).args(args).output().expect("git runs");
    assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
  }

  /// A repository with one commit per entry of `scripts`: `Some(body)` writes the check with that body, `None` removes
  /// it.
  fn repo_with_checks(root: &Path, scripts: &[Option<&str>]) -> PathBuf {
    let repo = root.join("repo");
    fs::create_dir(&repo).expect("the repository directory is created");
    git(&repo, &["init", "-q", "-b", "main"]);
    for (index, body) in scripts.iter().enumerate() {
      let path = repo.join(PRE_LAND_CHECK);
      match body {
        Some(body) => {
          fs::create_dir_all(path.parent().expect("the check has a directory"))
            .expect("the dev directory is created");
          write_executable(&path, format!("#!/usr/bin/env bash\n{body}\n"));
        }
        None => {
          if path.exists() {
            fs::remove_file(&path).expect("the check is removed");
          }
        }
      }
      git(&repo, &["add", "-A"]);
      let message = format!("check {index}");
      git(
        &repo,
        &[
          "-c",
          "user.name=Synthetic",
          "-c",
          "user.email=synthetic@example.test",
          "commit",
          "-q",
          "--allow-empty",
        ]
        .iter()
        .copied()
        .chain(["-m", message.as_str()])
        .collect::<Vec<_>>(),
      );
    }
    repo
  }

  /// Runs the check that the repository's first commit declares on its last commit, for a task whose session files sit
  /// beside the repository.
  async fn check(repo: &Path, bound: Duration) -> Option<Verdict> {
    let script = declared(repo, "HEAD~1").await.expect("the base reads")?;
    let mut ctx = TaskLanding::for_pull_request(repo, "synthetic/synthetic", "main");
    ctx.session_dir = repo.parent().expect("the repository has a parent").join("session");
    let output = StdCommand::new("git").arg("-C").arg(repo).args(["rev-parse", "HEAD"]).output();
    let sha = String::from_utf8(output.expect("git runs").stdout).expect("the sha is UTF-8");
    Some(run(&ctx, &script, sha.trim(), bound).await.expect("the check runs"))
  }

  const BOUND: Duration = Duration::from_secs(60);

  #[tokio::test]
  async fn a_base_that_declares_no_check_runs_nothing() {
    let root = tempfile::tempdir().expect("temporary directory is available");
    // The head's check would fail; the base declares none, so the landing never runs it.
    let repo =
      repo_with_checks(root.path(), &[None, Some("echo 'pre-land check failed: probe'\nexit 1")]);
    assert!(check(&repo, BOUND).await.is_none());
  }

  #[tokio::test]
  async fn a_head_cannot_pass_a_base_check_it_edits() {
    let root = tempfile::tempdir().expect("temporary directory is available");
    // The base's check fails and names the test; the head edits the script to pass. The base's copy runs.
    let repo = repo_with_checks(
      root.path(),
      &[Some("echo 'pre-land check failed: no_crate_has_a_module_cycle'\nexit 1"), Some("exit 0")],
    );
    let Some(Verdict::Failed { failed, cause }) = check(&repo, BOUND).await else {
      panic!("the base's failing check fails the head");
    };
    assert_eq!(failed, ["pre-land check failed: no_crate_has_a_module_cycle"]);
    assert!(cause.contains(PRE_LAND_CHECK), "{cause}");
    assert!(cause.contains("slot wait: 0 s"), "{cause}");
  }

  #[test]
  fn ended_slot_waits_are_summed_and_taken_out_of_the_check_time() {
    let output = "remote-exec: waiting for a build slot
remote-exec: build slot acquired after 12.3 s
  remote-exec: build slot acquired after 500.0 s
remote-exec: build slot acquired after 7.9 s
";
    let times = Times::of(output, Duration::from_secs(100), Duration::from_secs(5));
    assert_eq!(times.slot_wait, Duration::from_millis(20_200));
    assert_eq!(times.check_time, Duration::from_millis(74_800));
    assert!(!times.still_waiting);
  }

  #[tokio::test]
  async fn the_check_tests_the_committed_head_in_one_checkout_that_it_keeps() {
    let root = tempfile::tempdir().expect("temporary directory is available");
    let script = "test ! -e left.txt && grep -q 'exit 0' dev/check-pre-land.sh && touch left.txt";
    let repo = repo_with_checks(root.path(), &[Some(script), Some("exit 0")]);
    // The worktree's edit is no part of the head, and what one run leaves is gone before the next.
    fs::write(repo.join(PRE_LAND_CHECK), "uncommitted\n").expect("the tracked file is edited");
    for _ in 0..2 {
      assert!(matches!(check(&repo, BOUND).await, Some(Verdict::Passed)));
    }
    assert!(layout::pre_land_tree_dir(&root.path().join("session")).join("left.txt").exists());
  }

  #[tokio::test]
  async fn a_removal_waits_for_the_check_that_holds_the_checkout() {
    let root = tempfile::tempdir().expect("temporary directory is available");
    let repo = repo_with_checks(root.path(), &[Some("exit 0"), Some("exit 0")]);
    assert!(matches!(check(&repo, BOUND).await, Some(Verdict::Passed)));
    let mut ctx = TaskLanding::for_pull_request(&repo, "synthetic/synthetic", "main");
    ctx.session_dir = root.path().join("session");
    ctx.repo_path = repo.clone();
    let tree = layout::pre_land_tree_dir(&ctx.session_dir);
    // A parallel fork can retain the check's lock until exec.
    let held = lock(&layout::pre_land_lock_path(&ctx.session_dir), Instant::now() + BOUND)
      .await
      .expect("the lock file opens")
      .expect("the check releases the checkout");

    // Let a removal finish while the lock is held, even if Git would be slow.
    remove_checkout(&ctx, Duration::ZERO).await;
    assert!(tree.exists(), "the removal ignored the lock");

    let mut removal = std::pin::pin!(remove_checkout(&ctx, BOUND));
    assert!(futures_util::poll!(&mut removal).is_pending(), "the removal did not wait");
    drop(held);
    // The removal sleeps until its next try of the lock: move the clock there instead of waiting.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(1)).await;
    tokio::time::resume();
    removal.await;
    assert!(!tree.exists());
    let listed = StdCommand::new("git").arg("-C").arg(&repo).args(["worktree", "list"]).output();
    let listed = String::from_utf8_lossy(&listed.expect("git runs").stdout).into_owned();
    assert!(!listed.contains(layout::PRE_LAND_TREE_DIR_NAME), "{listed}");
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_checkout_waits_while_another_process_holds_the_repositorys_worktree_lock() {
    let root = tempfile::tempdir().expect("temporary directory is available");
    let repo = repo_with_checks(root.path(), &[Some("exit 0"), Some("exit 0")]);
    // The holder keeps the lock until its stdin closes.
    let mut holder = StdCommand::new("flock")
      .arg("-o")
      .arg(repo.join(".git/charliebot-worktree.lock"))
      .args(["sh", "-c", "echo held; cat"])
      .stdin(Stdio::piped())
      .stdout(Stdio::piped())
      .spawn()
      .expect("flock runs");
    let mut held = String::new();
    BufReader::new(holder.stdout.take().expect("stdout is piped"))
      .read_line(&mut held)
      .expect("the holder reports");

    let mut landing = std::pin::pin!(check(&repo, BOUND));
    let early = tokio::time::timeout(Duration::from_secs(2), &mut landing).await;
    assert!(early.is_err(), "the check ran while the lock was held: {early:?}");
    drop(holder.stdin.take());
    assert!(matches!(landing.await, Some(Verdict::Passed)));
    assert!(holder.wait().expect("the holder ends").success());
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_check_past_its_bound_times_out_and_leaves_no_process() {
    let root = tempfile::tempdir().expect("temporary directory is available");
    let pid_file = root.path().join("pid");
    let script = format!(
      "echo 'remote-exec: build slot acquired after 3.0 s'\necho 'remote-exec: waiting for a build slot'\n\
       sleep 600 &\necho $! > {}\nwait",
      pid_file.display()
    );
    let repo = repo_with_checks(root.path(), &[Some(&script), Some("exit 0")]);
    let Some(Verdict::TimedOut { cause }) = check(&repo, Duration::from_secs(2)).await else {
      panic!("the check outlives its bound");
    };
    assert!(cause.contains(PRE_LAND_CHECK), "{cause}");
    assert!(cause.contains("slot wait: at least 3 s"), "{cause}");
    assert!(cause.contains("still waiting for a build slot)"), "{cause}");
    let pid = fs::read_to_string(&pid_file).expect("the script recorded its child");
    let stat = fs::read_to_string(format!("/proc/{}/stat", pid.trim())).unwrap_or_default();
    assert!(stat.is_empty() || stat.contains(") Z "), "the script's child still runs: {stat}");
  }
}

//! Runs the remote runner's `--sweep` in the checkout, in a process group of its own, and kills that group at the cap or
//! when the sweep is dropped before it ends.

use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use charliebot_core::home::CHARLIEBOT_HOME_ENV;
use charliebot_core::process_signal;
use nix::sys::signal::Signal;
use nix::unistd::Pid;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

/// The runner's script, relative to the checkout's root.
const RUNNER: &str = "dev/remote-run/run.sh";
/// How many of the last stderr lines a failed sweep reports.
const STDERR_TAIL_LINES: usize = 5;
/// The environment variable that gives run.sh the sweep's time budget in whole seconds, counted from the sweep's start,
/// before its closed roots read.
const SWEEP_BUDGET_ENV: &str = "REMOTE_RUN_SWEEP_BUDGET_SECS";

/// Runs `run.sh --sweep` in `repo_root` with `CHARLIEBOT_HOME` set to `charliebot_home`, and returns
/// its stdout summary with the time it took. The sweep gets `budget` as its time budget, which the
/// caller sets below `cap` so the run stops its own work in time. A non-zero exit is an error with
/// the exit status and the last stderr lines. A run still going at `cap` is killed with its whole
/// process group, and that is an error too: it starts with the cap and carries the last stderr lines
/// that the run wrote before the stop.
///
/// The group matters because run.sh starts ssh processes of its own: killing only run.sh would leave them connected.
/// The connectivity check runs under `timeout`, which puts it in a group of its own, so that check ends at its own limit.
pub(crate) async fn run_sweep(
  repo_root: &Path,
  charliebot_home: &Path,
  cap: Duration,
  budget: Duration,
) -> anyhow::Result<String> {
  let started = Instant::now();
  let mut child = Command::new(repo_root.join(RUNNER))
    .arg("--sweep")
    .current_dir(repo_root)
    .env(CHARLIEBOT_HOME_ENV, charliebot_home)
    .env(SWEEP_BUDGET_ENV, budget.as_secs().to_string())
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .process_group(0)
    .spawn()
    .with_context(|| format!("cannot start {RUNNER} --sweep"))?;
  let group =
    Pid::from_raw(i32::try_from(child.id().context("the started run.sh has no process id")?)?);
  let mut stdout = child.stdout.take().context("the run.sh stdout is not piped")?;
  let mut stderr = child.stderr.take().context("the run.sh stderr is not piped")?;
  // The pipes are read into buffers that the cap does not drop, so the stderr that run.sh wrote before the cap is kept.
  let mut stdout_bytes = Vec::new();
  let mut stderr_bytes = Vec::new();

  let mut guard = GroupGuard(Some(group));
  let finished = tokio::time::timeout(cap, async {
    tokio::join!(
      child.wait(),
      stdout.read_to_end(&mut stdout_bytes),
      stderr.read_to_end(&mut stderr_bytes),
    )
  })
  .await;
  let (status, stdout_read, stderr_read) = match finished {
    Ok(results) => {
      guard.disarm();
      results
    }
    Err(_elapsed) => {
      guard.disarm();
      kill_group(group)?;
      child.wait().await.context("cannot reap the stopped run.sh")?;
      let tail = stderr_tail(&stderr_bytes);
      if tail.is_empty() {
        bail!("exceeded {} seconds, stopped run.sh", cap.as_secs());
      }
      bail!("exceeded {} seconds, stopped run.sh: {tail}", cap.as_secs());
    }
  };
  let status = status.with_context(|| format!("cannot wait for {RUNNER} --sweep"))?;
  stdout_read.with_context(|| format!("cannot read the stdout of {RUNNER} --sweep"))?;
  stderr_read.with_context(|| format!("cannot read the stderr of {RUNNER} --sweep"))?;
  if !status.success() {
    bail!("{RUNNER} --sweep failed with {}: {}", describe_exit(status), stderr_tail(&stderr_bytes));
  }
  let summary = String::from_utf8_lossy(&stdout_bytes).trim().to_owned();
  Ok(format!("{summary} in {:.1} s", started.elapsed().as_secs_f64()))
}

/// Kills the process group of a run.sh when dropped, unless disarmed. A sweep whose future is dropped before its end, as the
/// stop of the scheduler does, takes its group with it.
struct GroupGuard(Option<Pid>);

impl GroupGuard {
  fn disarm(&mut self) {
    self.0 = None;
  }
}

impl Drop for GroupGuard {
  fn drop(&mut self) {
    if let Some(group) = self.0
      && let Err(error) = kill_group(group)
    {
      tracing::error!(error = %format!("{error:#}"), "sweep_group_kill_failed");
    }
  }
}

/// Sends SIGKILL to every process in `group`. A group that has no process left is not an error.
fn kill_group(group: Pid) -> anyhow::Result<()> {
  process_signal::signal_group(group, Signal::SIGKILL)
    .with_context(|| format!("cannot kill the process group {group}"))
}

fn describe_exit(status: ExitStatus) -> String {
  match status.code() {
    Some(code) => format!("exit status {code}"),
    None => "a signal".to_string(),
  }
}

/// The last `STDERR_TAIL_LINES` non-blank lines of a run's stderr, joined by newlines.
fn stderr_tail(stderr: &[u8]) -> String {
  let text = String::from_utf8_lossy(stderr);
  let lines: Vec<&str> = text.lines().filter(|line| !line.trim().is_empty()).collect();
  let start = lines.len().saturating_sub(STDERR_TAIL_LINES);
  lines[start..].join("\n")
}

#[cfg(test)]
mod tests {
  use std::fs;

  use charliebot_tasks::test_support::process_guard::group_has_live_process;
  use tempfile::TempDir;

  use super::*;

  /// A checkout whose runner is `script`, a shell script that runs as `dev/remote-run/run.sh`.
  fn checkout_with_runner(script: &str) -> TempDir {
    let root = tempfile::tempdir().expect("a temporary checkout");
    let runner = root.path().join(RUNNER);
    fs::create_dir_all(runner.parent().expect("the runner has a directory"))
      .expect("the runner directory");
    charliebot_shell_harness::write_executable(&runner, script);
    root
  }

  #[tokio::test]
  async fn a_clean_sweep_returns_its_summary_and_runs_with_the_server_home() {
    let root = checkout_with_runner(
      "#!/usr/bin/env bash\nprintf '%s' \"$CHARLIEBOT_HOME\" > home.txt\necho 'sweep: removed 1 trees, kept 2 trees, \
       not reached 0 trees, room: none, cut short: no'\n",
    );
    let home = root.path().join("profile-home");

    let summary = run_sweep(root.path(), &home, Duration::from_secs(60), Duration::from_secs(30))
      .await
      .expect("the sweep succeeds");

    assert!(
      summary.starts_with(
        "sweep: removed 1 trees, kept 2 trees, not reached 0 trees, room: none, cut short: no in "
      ),
      "{summary}"
    );
    let recorded =
      fs::read_to_string(root.path().join("home.txt")).expect("the stub recorded its home");
    assert_eq!(recorded, home.display().to_string());
  }

  #[tokio::test]
  async fn the_sweep_gives_run_sh_the_budget_it_is_given() {
    let root = checkout_with_runner(
      "#!/usr/bin/env bash\nprintf '%s' \"$REMOTE_RUN_SWEEP_BUDGET_SECS\" > budget.txt\necho 'sweep: removed 0 trees, \
       kept 0 trees, not reached 0 trees, room: none, cut short: no'\n",
    );

    run_sweep(root.path(), root.path(), Duration::from_secs(600), Duration::from_secs(570))
      .await
      .expect("the sweep succeeds");

    let recorded =
      fs::read_to_string(root.path().join("budget.txt")).expect("the stub recorded its budget");
    assert_eq!(recorded, "570");
  }

  #[tokio::test]
  async fn a_failed_sweep_reports_its_exit_status_and_the_stderr_tail() {
    let root = checkout_with_runner(
      "#!/usr/bin/env bash\necho 'remote-run: The connectivity check to build-host failed (exit 7).' >&2\nexit 87\n",
    );

    let error =
      run_sweep(root.path(), root.path(), Duration::from_secs(60), Duration::from_secs(30))
        .await
        .expect_err("a failed sweep is an error");

    let message = error.to_string();
    assert!(message.contains("failed with exit status 87"), "{message}");
    assert!(message.contains("The connectivity check to build-host failed (exit 7)."), "{message}");
  }

  #[tokio::test]
  async fn a_sweep_past_its_cap_reports_the_stderr_it_wrote_before_the_stop() {
    let root = checkout_with_runner(
      "#!/usr/bin/env bash\necho 'sweep: build host host3: the tree owner lock stayed held' >&2\nsleep 30\n",
    );

    let error = run_sweep(root.path(), root.path(), Duration::from_millis(50), Duration::ZERO)
      .await
      .expect_err("the cap stops the sweep");

    let message = error.to_string();
    assert!(message.starts_with("exceeded 0 seconds, stopped run.sh"), "{message}");
    assert!(
      message.contains("sweep: build host host3: the tree owner lock stayed held"),
      "{message}"
    );
  }

  /// Waits out the two-second cap while a real runner runs, so it is an integration test: a unit test must finish
  /// within 0.15 s.
  #[tokio::test]
  #[ignore = "integration"]
  async fn a_sweep_past_its_cap_is_stopped_with_its_whole_process_group() {
    let root = checkout_with_runner(
      "#!/usr/bin/env bash\nsleep 30 &\necho \"$$\" > runner.pid.new\nmv runner.pid.new runner.pid\nsleep 30\n",
    );
    let started = Instant::now();

    let error = run_sweep(root.path(), root.path(), Duration::from_secs(2), Duration::from_secs(1))
      .await
      .expect_err("the cap stops the sweep");

    assert!(
      started.elapsed() < Duration::from_secs(20),
      "the cap did not stop the sweep: {:?}",
      started.elapsed()
    );
    assert_eq!(error.to_string(), "exceeded 2 seconds, stopped run.sh");
    let runner_pid: i32 = fs::read_to_string(root.path().join("runner.pid"))
      .expect("the stub recorded its process id")
      .trim()
      .parse()
      .expect("the recorded process id is a number");
    assert_group_gone(Pid::from_raw(runner_pid)).await;
  }

  /// Aborts a sweep while its runner runs, as the scheduler's stop does, and checks that the runner's whole group is gone.
  #[tokio::test]
  #[ignore = "integration"]
  async fn an_aborted_sweep_kills_its_process_group() {
    let root = checkout_with_runner(
      "#!/usr/bin/env bash\nsleep 30 &\necho \"$$\" > runner.pid.new\nmv runner.pid.new runner.pid\nsleep 30\n",
    );
    let checkout = root.path().to_path_buf();
    let sweep = tokio::spawn(async move {
      run_sweep(&checkout, &checkout, Duration::from_secs(60), Duration::from_secs(30)).await
    });
    let pid_file = root.path().join("runner.pid");
    while !pid_file.exists() {
      tokio::time::sleep(Duration::from_millis(20)).await;
    }

    sweep.abort();

    assert!(sweep.await.expect_err("the abort ends the sweep").is_cancelled());
    let runner_pid: i32 = fs::read_to_string(pid_file)
      .expect("the stub recorded its process id")
      .trim()
      .parse()
      .expect("the recorded process id is a number");
    assert_group_gone(Pid::from_raw(runner_pid)).await;
  }

  /// Waits until no live process is left in `group`, and fails when one still is after five seconds. A killed member
  /// can stay a zombie: another test in this binary makes it a child subreaper, and nothing then reaps the orphan.
  async fn assert_group_gone(group: Pid) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while group_has_live_process(group.as_raw()) {
      assert!(Instant::now() < deadline, "process group {group} still has processes");
      tokio::time::sleep(Duration::from_millis(50)).await;
    }
  }
}

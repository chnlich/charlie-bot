//! Integration tests of the selected integration's local-compile lock and space gate. They run real lock files,
//! scripts and process groups, so they stay behind the repository's `integration` ignore.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::sync::Arc;
use std::time::{Duration, Instant};

use charliebot_core::compile_queue;
use charliebot_core::compile_queue::lock::KernelFileLock;
use charliebot_core::config::CONFIG_FILENAME;
use charliebot_shell_harness::write_executable;
use nix::sys::signal::killpg;
use nix::unistd::Pid;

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

async fn until(done: impl Fn() -> bool) {
  while !done() {
    tokio::time::sleep(Duration::from_millis(5)).await;
  }
}

fn abundant_space() -> FreeSpaceProbe {
  Arc::new(|_| Ok(100 * compile_queue::space::GIB))
}

fn compile_lock_path(root: &Path) -> PathBuf {
  root.join("run").join("full-compile.lock")
}

fn with_compile_lock(root: &Path) -> Target {
  Target { compile_lock: Some(compile_lock_path(root)), ..target(root) }
}

fn hold_compile_lock(path: &Path) -> KernelFileLock {
  compile_queue::acquire_within(path, "test holder", false, Duration::ZERO, |_| {})
    .expect("the test lock acquisition runs")
    .expect("the test holds the compile lock")
}

async fn compile_lock_is_free(path: &Path) -> bool {
  match compile_queue::acquire_within(path, "probe", false, Duration::ZERO, |_| {}) {
    Ok(Some(lock)) => {
      drop(lock);
      true
    }
    Ok(None) => true,
    Err(compile_queue::LockFailure::Busy { .. }) => false,
    Err(compile_queue::LockFailure::Io(error)) => {
      panic!("the probe lock acquisition runs: {error}")
    }
  }
}

#[test]
fn remote_run_hosts_decide_the_compile_lock_and_an_unreadable_section_stays_local() {
  let root = tempfile::tempdir().unwrap();
  let home = root.path();
  let config = home.join(CONFIG_FILENAME);
  fs::write(
    &config,
    "remote_run:
  hosts: [build-a]
",
  )
  .unwrap();
  assert!(
    local_compile_lock(home).is_none(),
    "a host with build hosts keeps the remote path unchanged"
  );
  fs::write(
    &config,
    "remote_run:
  hosts: []
",
  )
  .unwrap();
  assert_eq!(local_compile_lock(home), Some(home.join("run").join("full-compile.lock")));
  fs::write(
    &config,
    "remote_run: [
",
  )
  .unwrap();
  assert!(local_compile_lock(home).is_some(), "an unreadable section fails closed as local");
}

#[tokio::test]
#[ignore = "integration"]
async fn with_the_compile_lock_held_elsewhere_the_script_starts_after_its_release() {
  let root = tempfile::tempdir().unwrap();
  let target = with_compile_lock(root.path());
  let lock_path = compile_lock_path(root.path());
  let held = hold_compile_lock(&lock_path);
  let started = root.path().join("started");
  let gate = root.path().join("gate");
  let body = format!(
    "echo started >>'{}'; until [ -e '{}' ]; do sleep 0.01; done",
    started.display(),
    gate.display()
  );
  let program = stub(root.path(), &body, "passed");
  let run = tokio::spawn({
    let target = target.clone();
    async move { run_once_with_free(&target, &program, Duration::from_secs(5), abundant_space()).await }
  });
  tokio::time::sleep(Duration::from_millis(100)).await;
  assert!(!started.exists(), "the script starts nothing while the compile lock is held");
  drop(held);
  fs::write(&gate, "").unwrap();
  let result = tokio::time::timeout(Duration::from_secs(5), run)
    .await
    .expect("the run ends")
    .expect("the run task does not panic")
    .expect("the run reports no error");
  assert_eq!(result.map(|result| result.outcome).as_deref(), Some("passed"));
  assert!(started.exists(), "the script starts after the release");
}

#[tokio::test]
#[ignore = "integration"]
async fn when_the_budget_ends_before_the_compile_lock_the_outcome_is_not_ready() {
  let root = tempfile::tempdir().unwrap();
  let target = with_compile_lock(root.path());
  let held = hold_compile_lock(&compile_lock_path(root.path()));
  let runs = root.path().join("runs");
  let program = stub(root.path(), &format!("echo run >>'{}'", runs.display()), "passed");
  let result = settle_within(&target, &program, Duration::from_millis(100)).await;
  assert_eq!(result.outcome, "not_ready");
  assert!(!runs.exists(), "no script starts");
  drop(held);
}

#[tokio::test]
#[ignore = "integration"]
async fn with_too_little_space_the_script_never_starts() {
  let root = tempfile::tempdir().unwrap();
  let target = with_compile_lock(root.path());
  let runs = root.path().join("runs");
  let program = stub(root.path(), &format!("echo run >>'{}'", runs.display()), "passed");
  let no_space: FreeSpaceProbe = Arc::new(|_| Ok(0));
  let result = run_once_with_free(&target, &program, Duration::from_millis(120), no_space)
    .await
    .expect("the space wait reports no error");
  assert!(result.is_none(), "the run ends without a verdict");
  assert!(!runs.exists(), "no script starts");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_stopped_run_removes_a_sigterm_ignoring_cargo_before_the_locks_are_free() {
  let root = tempfile::tempdir().unwrap();
  let target = with_compile_lock(root.path());
  let compile_path = compile_lock_path(root.path());
  let cargo = root.path().join("cargo");
  let cargo_fds = root.path().join("cargo-fds");
  let cargo_ready = root.path().join("cargo-ready");
  write_executable(
    &cargo,
    format!(
      "#!/bin/sh\ntrap '' TERM\nls -l /proc/$$/fd >'{}' 2>&1 || true\necho ready >'{}'\nwhile :; do sleep 1; done\n",
      cargo_fds.display(),
      cargo_ready.display()
    ),
  );
  let driver = root.path().join("driver.mjs");
  let driver_ready = root.path().join("driver-ready");
  let driver_fds = root.path().join("driver-fds");
  let helper = Path::new(env!("CARGO_MANIFEST_DIR"))
    .join("../../../../dev/integration-selection/pre-land-legs.mjs");
  let helper_url = format!("file://{}", helper.canonicalize().unwrap().display());
  fs::write(
    &driver,
    format!(
      "import {{ spawn }} from 'node:child_process';\n\
         import {{ readlinkSync, readdirSync, writeFileSync }} from 'node:fs';\n\
         import {{ spawnWithoutInheritedFiles, stopProcessGroupsOnSigterm }} from '{}';\n\
         const stop = stopProcessGroupsOnSigterm({{ graceMs: 100 }});\n\
         const child = spawnWithoutInheritedFiles('{}', [], {{ detached: true, stdio: 'ignore' }});\n\
         stop.childStarted(child);\n\
         const fds = readdirSync('/proc/self/fd').map((fd) => {{
           try {{ return `${{fd}} -> ${{readlinkSync(`/proc/self/fd/${{fd}}`)}}`; }}
           catch {{ return `${{fd}} -> closed`; }}
         }}).join('\\n');\n\
         writeFileSync('{}', `${{fds}}\\n`);\n\
         writeFileSync('{}', String(child.pid));\n\
         setInterval(() => {{}}, 1000);\n",
      helper_url,
      cargo.display(),
      driver_fds.display(),
      driver_ready.display()
    ),
  )
  .unwrap();
  let wrapper = root.path().join("node");
  write_executable(
    &wrapper,
    format!("#!/usr/bin/env bash\nexec node '{}' \"$@\"\n", driver.display()),
  );
  let program = wrapper.display().to_string();
  let mut run =
    Box::pin(run_once_with_free(&target, &program, Duration::from_secs(10), abundant_space()));
  tokio::select! {
    result = &mut run => panic!(
      "the script runs until it is stopped: {result:?}; log: {}; error log: {}",
      fs::read_to_string(target.session_dir.join(LOG_NAME)).unwrap_or_default(),
      fs::read_to_string(target.session_dir.join(ERROR_LOG_NAME)).unwrap_or_default()
    ),
    () = until(|| cargo_ready.exists()) => {}
  }
  drop(run);
  let lock_free = async {
    while !compile_lock_is_free(&compile_path).await {
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
  };
  tokio::time::timeout(Duration::from_secs(5), lock_free)
    .await
    .expect("the compile lock is released");
  let cargo_pid: i32 = fs::read_to_string(&driver_ready).unwrap().trim().parse().unwrap();
  assert!(
    killpg(Pid::from_raw(cargo_pid), None).is_err(),
    "the SIGTERM-ignoring cargo group is gone before the lock is free"
  );
  let slot_lock = target.pool_dir.join("head-slot-0.lock");
  lock(&slot_lock, Instant::now()).await.unwrap().expect("the slot lock is free too");
  let inherited = fs::read_to_string(&driver_fds).unwrap();
  assert!(inherited.contains("full-compile.lock"), "{inherited}");
  assert!(inherited.contains("head-slot-0.lock"), "{inherited}");
  let child_fds = fs::read_to_string(&cargo_fds).unwrap();
  assert!(!child_fds.contains("full-compile.lock"), "{child_fds}");
  assert!(!child_fds.contains("head-slot-0.lock"), "{child_fds}");
}

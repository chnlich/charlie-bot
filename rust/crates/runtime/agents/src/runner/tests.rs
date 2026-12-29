use std::fs;
use std::os::unix::fs::PermissionsExt;

use charliebot_services::backend::{FinalStdoutOutcome, RemoteLaunch};
use charliebot_shell_harness::write_executable;
use serde_json::json;

mod gated_final_stdout;
mod midturn_stdin;
#[path = "tests/runner_silence_tests.rs"]
mod silence;
mod unread_prompt;

use super::*;

#[tokio::test]
#[ignore = "integration"]
async fn raw_log_runner_writes_instructions_follows_events_and_records_exit() {
  let root = tempfile::tempdir().unwrap();
  let cwd = root.path().join("cwd");
  fs::create_dir(&cwd).unwrap();
  let logs = root.path().join("logs");
  let launch = LaunchArgs {
    instructions_content: Some("synthetic instructions".to_string()),
    log_dir: Some(logs.clone()),
    extra_flags: Vec::new(),
    buffer_limit: None,
    instructions_file: None,
    resume_session_id: None,
    cgroup_session_id: None,
    remote_launch: None,
    backend_kwargs: serde_json::Map::new(),
    manager_turn: false,
  };
  // This test uses a tiny AgentBackend so the child is an explicit /bin/sh process.
  let backend: Box<dyn AgentBackend> = Box::new(ShellBackend::new(
    "printf '%s\\n' '{\"type\":\"result\"}'; printf 'synthetic stderr' >&2",
  ));
  let runner = AgentRunner::new("shell", backend, launch);
  let seen = Arc::new(Mutex::new(Vec::new()));
  let events = Arc::clone(&seen);
  let mut request = test_request(
    "prompt".to_string(),
    cwd.clone(),
    Env::from([("PATH".to_string(), "/bin".to_string())]),
    root.path().join("cgroups"),
  );
  request.cgroup_config.memory_max_mb = 0;
  request.on_event = Arc::new(move |event| {
    let events = Arc::clone(&events);
    Box::pin(async move {
      events.lock().unwrap().push(event);
      Ok(())
    })
  });
  let outcome = runner.run(request).await.unwrap();
  assert_eq!(outcome.exit_code, Some(0));
  assert_eq!(outcome.stderr_text, "synthetic stderr");
  assert_eq!(fs::read_to_string(cwd.join("HARNESS.md")).unwrap(), "synthetic instructions");
  assert_eq!(seen.lock().unwrap().len(), 1);
  assert!(logs.join(RAW_LOG_NAME).exists());
}

#[tokio::test]
#[ignore = "integration"]
async fn gated_child_waits_until_spawn_callback_finishes() {
  use tokio::sync::oneshot;

  let root = tempfile::tempdir().unwrap();
  let marker = root.path().join("backend-started");
  let runner = AgentRunner::new(
    "shell",
    Box::new(ShellBackend::new("touch \"$MARKER\"; printf '%s\\n' '{\"type\":\"result\"}'")),
    LaunchArgs {
      log_dir: Some(root.path().join("logs")),
      extra_flags: Vec::new(),
      buffer_limit: None,
      instructions_content: None,
      instructions_file: None,
      resume_session_id: None,
      cgroup_session_id: None,
      remote_launch: None,
      backend_kwargs: serde_json::Map::new(),
      manager_turn: false,
    },
  );
  let mut request = test_request(
    "prompt".to_string(),
    root.path().to_path_buf(),
    Env::from([
      ("PATH".to_string(), "/bin".to_string()),
      ("MARKER".to_string(), marker.to_string_lossy().into_owned()),
    ]),
    root.path().join("cgroups"),
  );
  request.gate_child_until_on_spawn();
  let (callback_entered, callback_entered_rx) = oneshot::channel();
  let (callback_release, callback_release_rx) = oneshot::channel();
  let callback_entered = Arc::new(Mutex::new(Some(callback_entered)));
  let callback_release_rx = Arc::new(Mutex::new(Some(callback_release_rx)));
  let callback_saw_stopped_child = Arc::new(Mutex::new(None));
  request.on_spawn = Some(Arc::new({
    let marker = marker.clone();
    let callback_entered = Arc::clone(&callback_entered);
    let callback_release_rx = Arc::clone(&callback_release_rx);
    let callback_saw_stopped_child = Arc::clone(&callback_saw_stopped_child);
    move |_| {
      let marker = marker.clone();
      let callback_entered = callback_entered
        .lock()
        .expect("spawn callback channel state is not poisoned")
        .take()
        .expect("spawn callback runs once");
      let callback_release_rx = callback_release_rx
        .lock()
        .expect("spawn callback channel state is not poisoned")
        .take()
        .expect("spawn callback runs once");
      let callback_saw_stopped_child = Arc::clone(&callback_saw_stopped_child);
      Box::pin(async move {
        callback_entered.send(()).expect("test waits for spawn callback");
        callback_release_rx.await.expect("test releases spawn callback");
        *callback_saw_stopped_child.lock().expect("spawn callback state is not poisoned") =
          Some(!marker.exists());
        Ok(())
      })
    }
  }));

  let run = tokio::spawn(async move { runner.run(request).await });
  callback_entered_rx.await.expect("spawn callback starts");
  assert!(!marker.exists());
  callback_release.send(()).expect("spawn callback is waiting");
  let outcome = tokio::time::timeout(Duration::from_secs(30), run).await.unwrap().unwrap().unwrap();

  assert_eq!(outcome.exit_code, Some(0));
  assert_eq!(
    *callback_saw_stopped_child.lock().expect("spawn callback state is not poisoned"),
    Some(true)
  );
  assert!(marker.exists());
}

/// An npm upgrade retires the CLI's symlink before it restores the CLI, so the gate finds the command missing for a
/// moment. The gate polls until the command returns, and the child then runs with exit code 0.
#[tokio::test]
#[ignore = "integration"]
async fn gated_child_waits_for_a_command_that_an_upgrade_restores() {
  let root = tempfile::tempdir().unwrap();
  let target = root.path().join("npm-prefix").join("claude");
  let link = root.path().join("bin").join("claude");
  fs::create_dir_all(target.parent().unwrap()).unwrap();
  fs::create_dir_all(link.parent().unwrap()).unwrap();
  std::os::unix::fs::symlink(&target, &link).unwrap();

  assert_gated_child_waits_for(root.path(), link, move || write_executable(&target, UPGRADED_CLI))
    .await;
}

/// An upgrade that writes the new CLI before it sets the file's mode leaves a file that exists and cannot be executed.
/// The gate polls until the mode arrives.
#[tokio::test]
#[ignore = "integration"]
async fn gated_child_waits_for_a_command_that_is_not_executable_yet() {
  let root = tempfile::tempdir().unwrap();
  let target = root.path().join("claude");
  write_executable(&target, UPGRADED_CLI);
  fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();

  assert_gated_child_waits_for(root.path(), target.clone(), move || {
    fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
  })
  .await;
}

/// The CLI an upgrade installs: it touches `$MARKER` and reports a result.
const UPGRADED_CLI: &str = "#!/bin/sh\ntouch \"$MARKER\"\nprintf '%s\\n' '{\"type\":\"result\"}'\n";

/// Runs `program` behind the gate, calls `restore` shortly after the gate opens, and asserts that the restored CLI
/// ran to exit code 0.
async fn assert_gated_child_waits_for(
  root: &Path,
  program: PathBuf,
  restore: impl Fn() + Clone + Send + Sync + 'static,
) {
  let marker = root.join("backend-started");
  let logs = root.join("logs");
  let runner = AgentRunner::new(
    "shell",
    Box::new(ShellBackend::starting(program)),
    LaunchArgs {
      log_dir: Some(logs.clone()),
      extra_flags: Vec::new(),
      buffer_limit: None,
      instructions_content: None,
      instructions_file: None,
      resume_session_id: None,
      cgroup_session_id: None,
      remote_launch: None,
      backend_kwargs: serde_json::Map::new(),
      manager_turn: false,
    },
  );
  let mut request = test_request(
    "prompt".to_string(),
    root.to_path_buf(),
    Env::from([
      ("PATH".to_string(), "/bin".to_string()),
      ("MARKER".to_string(), marker.to_string_lossy().into_owned()),
    ]),
    root.join("cgroups"),
  );
  request.gate_child_until_on_spawn();
  request.on_spawn = Some(Arc::new(move |_| {
    let restore = restore.clone();
    Box::pin(async move {
      // The gate opens once this returns, so the restore lands inside the gate's poll window.
      tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(275)).await;
        restore();
      });
      Ok(())
    })
  }));

  let outcome =
    tokio::time::timeout(Duration::from_secs(30), runner.run(request)).await.unwrap().unwrap();

  assert_eq!(outcome.exit_code, Some(0));
  assert!(marker.exists());
  assert!(fs::read_to_string(logs.join(RAW_LOG_NAME)).unwrap().contains("\"type\":\"result\""));
}

/// Kills the child a test pinned when the test ends, so a failed assertion leaves no stopped process behind.
struct PinnedChildCleanup(Arc<Mutex<Option<ProcessIdentity>>>);

impl Drop for PinnedChildCleanup {
  fn drop(&mut self) {
    let pinned = self.0.lock().expect("pinned child state is not poisoned").take();
    if let Some(ProcessIdentity { pid, pid_start: Some(pid_start) }) = pinned
      && identity::read_pid_stat(pid).is_some_and(|stat| stat.pid_start == pid_start)
    {
      // SAFETY: `kill` takes a pid and a signal and no pointer, so it reads no memory.
      unsafe { libc::kill(i32::try_from(pid).expect("process id fits pid_t"), libc::SIGKILL) };
    }
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn a_launch_dropped_in_its_spawn_callback_kills_the_gated_child() {
  use tokio::sync::oneshot;

  let root = tempfile::tempdir().unwrap();
  let marker = root.path().join("backend-started");
  let runner = AgentRunner::new(
    "shell",
    Box::new(ShellBackend::new("touch \"$MARKER\"; printf '%s\\n' '{\"type\":\"result\"}'")),
    LaunchArgs {
      log_dir: Some(root.path().join("logs")),
      extra_flags: Vec::new(),
      buffer_limit: None,
      instructions_content: None,
      instructions_file: None,
      resume_session_id: None,
      cgroup_session_id: None,
      remote_launch: None,
      backend_kwargs: serde_json::Map::new(),
      manager_turn: false,
    },
  );
  let mut request = test_request(
    "prompt".to_string(),
    root.path().to_path_buf(),
    Env::from([
      ("PATH".to_string(), "/bin".to_string()),
      ("MARKER".to_string(), marker.to_string_lossy().into_owned()),
    ]),
    root.path().join("cgroups"),
  );
  request.gate_child_until_on_spawn();
  let pinned = Arc::new(Mutex::new(None));
  let _cleanup = PinnedChildCleanup(Arc::clone(&pinned));
  let (callback_entered, callback_entered_rx) = oneshot::channel();
  let callback_entered = Mutex::new(Some(callback_entered));
  request.on_spawn = Some(Arc::new({
    let pinned = Arc::clone(&pinned);
    move |identity| {
      *pinned.lock().expect("pinned child state is not poisoned") = Some(identity);
      let entered = callback_entered
        .lock()
        .expect("spawn callback channel state is not poisoned")
        .take()
        .expect("spawn callback runs once");
      Box::pin(async move {
        entered.send(()).expect("test waits for spawn callback");
        std::future::pending::<anyhow::Result<()>>().await
      })
    }
  }));

  // The owner's callback never returns, as a launch the let-go cancels while it waits for the control lock.
  let run = tokio::spawn(async move { runner.run(request).await });
  callback_entered_rx.await.expect("spawn callback starts");
  run.abort();
  assert!(run.await.expect_err("the launch was cancelled").is_cancelled());

  let child = pinned
    .lock()
    .expect("pinned child state is not poisoned")
    .clone()
    .expect("the callback pinned the child");
  assert_gated_child_killed(&child, &marker).await;
}

/// A launch dropped while the spawn of its gated child is still in flight, as a let-go cancel can drop it, never
/// receives the child. The guard armed on the spawning thread kills it.
#[test]
#[ignore = "integration"]
fn a_launch_dropped_while_its_child_spawns_kills_the_gated_child() {
  use tokio::sync::oneshot;

  // One blocking thread, which the backend fills, so the launch's spawn waits in the pool's queue.
  let runtime = tokio::runtime::Builder::new_current_thread()
    .enable_all()
    .max_blocking_threads(1)
    .build()
    .unwrap();
  runtime.block_on(async {
    let root = tempfile::tempdir().unwrap();
    let marker = root.path().join("backend-started");
    let log_dir = root.path().join("logs");
    let (pool_filled, pool_filled_rx) = oneshot::channel();
    let (release_pool, pool_released) = std::sync::mpsc::channel();
    let runner = AgentRunner::new(
      "shell",
      Box::new(ShellBackend::filling_the_blocking_pool(
        "touch \"$MARKER\"",
        pool_filled,
        pool_released,
      )),
      LaunchArgs {
        log_dir: Some(log_dir.clone()),
        extra_flags: Vec::new(),
        buffer_limit: None,
        instructions_content: None,
        instructions_file: None,
        resume_session_id: None,
        cgroup_session_id: None,
        remote_launch: None,
        backend_kwargs: serde_json::Map::new(),
        manager_turn: false,
      },
    );
    let mut request = test_request(
      "prompt".to_string(),
      root.path().to_path_buf(),
      Env::from([
        ("PATH".to_string(), "/bin".to_string()),
        ("MARKER".to_string(), marker.to_string_lossy().into_owned()),
      ]),
      root.path().join("cgroups"),
    );
    request.gate_child_until_on_spawn();
    let pinned = Arc::new(Mutex::new(None));
    let _cleanup = PinnedChildCleanup(Arc::clone(&pinned));

    let run = tokio::spawn(async move { runner.run(request).await });
    pool_filled_rx.await.expect("the launch fills the blocking pool");
    // On this one-thread runtime the launch ran on from `prepare_env` to its spawn, which waits in the pool's queue.
    run.abort();
    assert!(run.await.expect_err("the launch was cancelled").is_cancelled());
    release_pool.send(()).expect("the pool filler waits for its release");
    // The pool runs its queue in order, so this closure runs after the dropped launch's spawn has returned.
    tokio::task::spawn_blocking(|| ()).await.unwrap();

    let raw_path = log_dir.join(RAW_LOG_NAME);
    let child = spawn::TEST_RAW_LOG_CHILDREN
      .lock()
      .expect("test raw-log child list is not poisoned")
      .iter()
      .find_map(|(path, child)| (path == &raw_path).then(|| child.clone()))
      .expect("the dropped launch spawned its gated child");
    *pinned.lock().expect("pinned child state is not poisoned") = Some(child.clone());
    assert_gated_child_killed(&child, &marker).await;
  });
}

/// Wait up to a second for a gated child to die. The killed child stays a zombie until the runtime reaps it. A
/// stopped one keeps state `T`.
async fn assert_gated_child_killed(child: &ProcessIdentity, marker: &Path) {
  let pid_start = child.pid_start.as_deref().expect("the gated child has a stat line");
  let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
  while let Some(stat) = identity::read_pid_stat(child.pid)
    .filter(|stat| stat.pid_start == pid_start && !stat.has_ended())
  {
    assert!(
      tokio::time::Instant::now() < deadline,
      "the gated child is still in state {}",
      stat.state
    );
    tokio::time::sleep(Duration::from_millis(10)).await;
  }
  assert!(!marker.exists(), "the agent command never ran");
}

#[tokio::test]
#[ignore = "integration"]
async fn run_instructions_are_written_in_the_log_dir_without_touching_the_worktree() {
  let root = tempfile::tempdir().unwrap();
  let cwd = root.path().join("worktree");
  fs::create_dir(&cwd).unwrap();
  let logs = root.path().join("logs");
  fs::create_dir(&logs).unwrap();
  let instructions = logs.join("harness_instructions.md");
  let runner = AgentRunner::new(
    "shell",
    Box::new(ShellBackend::new("printf '%s\\n' '{\"type\":\"result\"}'")),
    LaunchArgs {
      instructions_content: Some("synthetic harness rules".to_string()),
      instructions_file: Some(instructions.clone()),
      log_dir: Some(logs),
      extra_flags: Vec::new(),
      buffer_limit: None,
      resume_session_id: None,
      cgroup_session_id: None,
      remote_launch: None,
      backend_kwargs: serde_json::Map::new(),
      manager_turn: false,
    },
  );

  runner
    .run(test_request(
      "prompt".to_string(),
      cwd.clone(),
      Env::from([("PATH".to_string(), "/bin".to_string())]),
      root.path().join("cgroups"),
    ))
    .await
    .unwrap();

  assert_eq!(fs::read_to_string(instructions).unwrap(), "synthetic harness rules");
  assert!(!cwd.join("HARNESS.md").exists());
}

#[tokio::test]
#[ignore = "integration"]
async fn stderr_outcome_is_the_last_64_kilobytes() {
  let root = tempfile::tempdir().unwrap();
  let logs = root.path().join("logs");
  let runner = AgentRunner::new(
    "shell",
    Box::new(ShellBackend::new(
      r#"head -c 70000 /dev/zero | tr '\000' x >&2; printf '%s\n' '{"type":"result"}'"#,
    )),
    LaunchArgs {
      log_dir: Some(logs.clone()),
      extra_flags: Vec::new(),
      buffer_limit: None,
      instructions_content: None,
      instructions_file: None,
      resume_session_id: None,
      cgroup_session_id: None,
      remote_launch: None,
      backend_kwargs: serde_json::Map::new(),
      manager_turn: false,
    },
  );
  let outcome = runner
    .run(test_request(
      "prompt".to_string(),
      root.path().to_path_buf(),
      Env::from([("PATH".to_string(), "/bin:/usr/bin".to_string())]),
      root.path().join("cgroups"),
    ))
    .await
    .unwrap();
  assert_eq!(outcome.stderr_text.len(), 64 * 1024);
  assert!(outcome.stderr_text.bytes().all(|byte| byte == b'x'));
  assert_eq!(fs::metadata(logs.join(STDERR_LOG_NAME)).unwrap().len(), 70_000);
}

#[tokio::test]
#[ignore = "integration"]
async fn a_child_that_hangs_after_result_returns_process_diagnostics() {
  let root = tempfile::tempdir().unwrap();
  let logs = root.path().join("logs");
  let runner = AgentRunner::new(
    "shell",
    Box::new(ShellBackend::new(r#"printf '%s\n' '{"type":"result"}'; kill -STOP $$"#)),
    LaunchArgs {
      log_dir: Some(logs.clone()),
      extra_flags: Vec::new(),
      buffer_limit: None,
      instructions_content: None,
      instructions_file: None,
      resume_session_id: None,
      cgroup_session_id: None,
      remote_launch: None,
      backend_kwargs: serde_json::Map::new(),
      manager_turn: false,
    },
  );
  let mut request = test_request(
    "prompt".to_string(),
    root.path().to_path_buf(),
    Env::from([("PATH".to_string(), "/bin:/usr/bin".to_string())]),
    root.path().join("cgroups"),
  );
  request.post_result_timeout = Duration::from_millis(40);
  request.cleanup_timeout = Duration::from_millis(40);

  let outcome = runner.run(request).await.unwrap();

  let diagnostics = outcome.hang_diagnostics.unwrap();
  assert!(diagnostics["captured_at"].is_string());
  assert!(diagnostics["process_tree"].is_string());
  assert!(diagnostics["status"].is_string());
  assert!(diagnostics["fds"].is_string());
  assert!(diagnostics["children"].is_string());
  assert!(outcome.exit_code.is_some_and(|code| code != 0));
  assert_eq!(fs::read_to_string(logs.join(RAW_LOG_NAME)).unwrap(), "{\"type\":\"result\"}\n");
}

#[test]
fn diagnostic_commands_are_the_probe_strings() {
  assert_eq!(
    diagnostic_commands(4321, 4000),
    [
      ("process_tree", "ps --forest -o pid,pgid,stat,etime,wchan,cmd -g 4000 2>&1".to_string()),
      ("fds", "ls -l /proc/4321/fd 2>&1 | head -200".to_string()),
      ("status", "cat /proc/4321/status 2>&1".to_string()),
      ("children", "ps -o pid,stat,etime,cmd --ppid 4321 2>&1".to_string()),
    ]
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn capture_keeps_stdout_and_stderr_in_write_order() {
  let args = ["-c".to_string(), "echo one; echo two >&2; echo three".to_string()];
  let captured = capture_command(std::process::id(), "probe", "bash", &args).await;
  assert_eq!(captured, json!("one\ntwo\nthree\n"));
}

#[tokio::test]
#[ignore = "integration"]
async fn fds_field_keeps_the_first_200_lines() {
  // This test process holds 250 descriptors, so `ls` lists more entries than the field keeps.
  let held: Vec<fs::File> = (0..250).map(|_| fs::File::open("/dev/null").unwrap()).collect();
  let diagnostics = capture_process_diagnostics(std::process::id()).await;
  assert_eq!(diagnostics["fds"].as_str().unwrap().lines().count(), 200);
  drop(held);
}

#[tokio::test]
#[ignore = "integration"]
async fn a_probe_that_outlives_the_timeout_records_an_empty_error() {
  // The diagnostic timeout drops the probe, and `kill_on_drop` kills the `sleep`.
  let args = ["30".to_string()];
  let captured = capture_command(std::process::id(), "probe", "sleep", &args).await;
  assert_eq!(captured, json!("<capture failed: >"));
}

#[tokio::test]
#[ignore = "integration"]
async fn outcome_reports_a_session_cgroup_memory_kill_from_the_injected_base() {
  let root = tempfile::tempdir().unwrap();
  let cgroup_base = root.path().join("user@1001.service");
  let agents_slice = charliebot_core::cgroup::agents_slice_dir(&cgroup_base);
  fs::create_dir_all(&agents_slice).unwrap();
  fs::write(agents_slice.join("cgroup.subtree_control"), "").unwrap();
  let cgroup_dir = agents_slice.join("charliebot-sess-test1234");
  fs::create_dir(&cgroup_dir).unwrap();
  // The control files the kernel publishes for a cgroup, which the fake tree must carry.
  for name in [
    "cgroup.procs",
    "cgroup.threads",
    "cgroup.subtree_control",
    "memory.max",
    "memory.swap.max",
    "pids.max",
  ] {
    fs::write(cgroup_dir.join(name), "").unwrap();
  }
  fs::write(cgroup_dir.join("memory.events"), "max 0\noom_kill 0\n").unwrap();
  fs::write(cgroup_dir.join("cgroup.procs"), "").unwrap();
  let script = format!(
    "printf 'max 1\\noom_kill 0\\n' > {}; kill -KILL $$",
    cgroup_dir.join("memory.events").display()
  );
  let runner = AgentRunner::new(
    "shell",
    Box::new(ShellBackend::new(script)),
    LaunchArgs {
      log_dir: Some(root.path().join("logs")),
      cgroup_session_id: Some("test1234-session".to_string()),
      extra_flags: Vec::new(),
      buffer_limit: None,
      instructions_content: None,
      instructions_file: None,
      resume_session_id: None,
      remote_launch: None,
      backend_kwargs: serde_json::Map::new(),
      manager_turn: false,
    },
  );
  let mut request = test_request(
    "prompt".to_string(),
    root.path().to_path_buf(),
    Env::from([("PATH".to_string(), "/bin".to_string())]),
    cgroup_base,
  );
  request.cgroup_config.memory_max_mb = 64;
  let outcome = runner.run(request).await.unwrap();
  assert_eq!(outcome.exit_code, Some(-libc::SIGKILL));
  assert!(outcome.cgroup_exit_report.as_deref().unwrap().contains("session memory limit reached"));
}

/// Waits until the runner holds the spawned child, failing after 30 s.
async fn wait_for_active_child(runner: &AgentRunner) {
  let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
  while runner.active.lock().expect("active process lock poisoned").is_none() {
    assert!(tokio::time::Instant::now() < deadline, "runner never acquired the child within 30 s");
    tokio::time::sleep(Duration::from_millis(5)).await;
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn terminate_signals_the_child_group_and_waits_for_exit() {
  let root = tempfile::tempdir().unwrap();
  let runner = Arc::new(AgentRunner::new(
    "shell",
    Box::new(ShellBackend::new("exec /bin/sleep 30")),
    LaunchArgs {
      log_dir: Some(root.path().join("logs")),
      extra_flags: Vec::new(),
      buffer_limit: None,
      instructions_content: None,
      instructions_file: None,
      resume_session_id: None,
      cgroup_session_id: None,
      remote_launch: None,
      backend_kwargs: serde_json::Map::new(),
      manager_turn: false,
    },
  ));
  let run_runner = Arc::clone(&runner);
  let run_root = root.path().to_path_buf();
  let task = tokio::spawn(async move {
    run_runner
      .run(test_request(
        "prompt".to_string(),
        run_root.clone(),
        Env::from([("PATH".to_string(), "/bin".to_string())]),
        run_root.join("cgroups"),
      ))
      .await
  });
  wait_for_active_child(&runner).await;
  runner.terminate().await.unwrap();
  let outcome =
    tokio::time::timeout(Duration::from_secs(30), task).await.unwrap().unwrap().unwrap();
  assert!(outcome.exit_code.is_some_and(|code| code != 0));
}

#[tokio::test]
#[ignore = "integration"]
async fn refused_uploads_end_the_run_with_one_error_event_and_no_process() {
  let root = tempfile::tempdir().unwrap();
  let spawned = root.path().join("spawned");
  let runner = AgentRunner::new(
    "shell",
    Box::new(ShellBackend::refusing_uploads(
      format!("touch {}", spawned.display()),
      "image refused",
    )),
    LaunchArgs {
      log_dir: Some(root.path().join("logs")),
      extra_flags: Vec::new(),
      buffer_limit: None,
      instructions_content: None,
      instructions_file: None,
      resume_session_id: None,
      cgroup_session_id: None,
      remote_launch: None,
      backend_kwargs: serde_json::Map::new(),
      manager_turn: false,
    },
  );
  let seen = Arc::new(Mutex::new(Vec::new()));
  let events = Arc::clone(&seen);
  let mut request = test_request(
    "prompt".to_string(),
    root.path().to_path_buf(),
    Env::from([("PATH".to_string(), "/bin".to_string())]),
    root.path().join("cgroups"),
  );
  request.uploaded_files = vec![json!({"filename": "shot.png", "path": "/synthetic/shot.png"})];
  request.on_event = Arc::new(move |event| {
    let events = Arc::clone(&events);
    Box::pin(async move {
      events.lock().unwrap().push(event);
      Ok(())
    })
  });

  let outcome = runner.run(request).await.unwrap();

  assert_eq!(outcome.exit_code, None);
  assert_eq!(*seen.lock().unwrap(), vec![crate::event_builders::make_error_event("image refused")]);
  assert!(!spawned.exists());
}

#[tokio::test]
#[ignore = "integration"]
async fn detach_stops_following_without_signalling_the_child() {
  let root = tempfile::tempdir().unwrap();
  let finished = root.path().join("finished");
  let release = root.path().join("release-child");
  let script = format!(
    "while [ ! -e '{}' ]; do /bin/sleep 0.01; done; touch '{}'; printf '%s\\n' '{{\"type\":\"result\"}}'",
    release.display(),
    finished.display()
  );
  let runner = Arc::new(AgentRunner::new(
    "shell",
    Box::new(ShellBackend::new(script)),
    LaunchArgs {
      log_dir: Some(root.path().join("logs")),
      extra_flags: Vec::new(),
      buffer_limit: None,
      instructions_content: None,
      instructions_file: None,
      resume_session_id: None,
      cgroup_session_id: None,
      remote_launch: None,
      backend_kwargs: serde_json::Map::new(),
      manager_turn: false,
    },
  ));
  let run_runner = Arc::clone(&runner);
  let run_root = root.path().to_path_buf();
  let task = tokio::spawn(async move {
    run_runner
      .run(test_request(
        "prompt".to_string(),
        run_root.clone(),
        Env::from([("PATH".to_string(), "/bin".to_string())]),
        run_root.join("cgroups"),
      ))
      .await
  });
  wait_for_active_child(&runner).await;
  runner.detach();
  let outcome =
    tokio::time::timeout(Duration::from_secs(30), task).await.unwrap().unwrap().unwrap();
  assert_eq!(outcome.exit_code, None);
  assert!(!finished.exists());
  fs::write(&release, "continue").unwrap();
  tokio::time::timeout(Duration::from_secs(30), async {
    while !finished.exists() {
      tokio::task::yield_now().await;
    }
  })
  .await
  .expect("detached child reaches its finished marker");
  assert!(finished.exists());
}

#[tokio::test]
#[ignore = "integration"]
async fn final_stdout_run_emits_the_backend_events_before_its_guard_error() {
  let root = tempfile::tempdir().unwrap();
  let logs = root.path().join("logs");
  fs::create_dir(&logs).unwrap();
  fs::write(logs.join(FINAL_STDOUT_LOG_NAME), "stale").unwrap();
  let runner = AgentRunner::new(
    "shell",
    Box::new(FinalStdoutShell::new(
      "printf 'answer'; printf 'warned' >&2; exit 0",
      Some("envelope guard"),
      None,
    )),
    LaunchArgs {
      log_dir: Some(logs.clone()),
      extra_flags: Vec::new(),
      buffer_limit: None,
      instructions_content: None,
      instructions_file: None,
      resume_session_id: None,
      cgroup_session_id: None,
      remote_launch: None,
      backend_kwargs: serde_json::Map::new(),
      manager_turn: false,
    },
  );
  let seen = Arc::new(Mutex::new(Vec::new()));
  let events = Arc::clone(&seen);
  let mut request = test_request(
    "prompt".to_string(),
    root.path().to_path_buf(),
    Env::from([("PATH".to_string(), "/bin:/usr/bin".to_string())]),
    root.path().join("cgroups"),
  );
  request.on_event = Arc::new(move |event| {
    let events = Arc::clone(&events);
    Box::pin(async move {
      events.lock().unwrap().push(event);
      Ok(())
    })
  });

  let error = runner.run(request).await.unwrap_err();

  assert_eq!(error.to_string(), "envelope guard");
  assert_eq!(
    *seen.lock().unwrap(),
    vec![json!({"type": "seen", "stdout": "answer", "stderr": "warned", "exit_code": 0})]
  );
  assert_eq!(fs::read_to_string(logs.join(FINAL_STDOUT_LOG_NAME)).unwrap(), "answer");
  assert_eq!(fs::read_to_string(logs.join(STDERR_LOG_NAME)).unwrap(), "warned");
  assert_eq!(runner.exit_code(), Some(0));
}

#[tokio::test]
#[ignore = "integration"]
async fn final_stdout_run_records_the_exit_code_its_backend_chose() {
  let root = tempfile::tempdir().unwrap();
  let runner = AgentRunner::new(
    "shell",
    Box::new(FinalStdoutShell::new("exit 3", None, Some(1))),
    LaunchArgs {
      log_dir: Some(root.path().join("logs")),
      extra_flags: Vec::new(),
      buffer_limit: None,
      instructions_content: None,
      instructions_file: None,
      resume_session_id: None,
      cgroup_session_id: None,
      remote_launch: None,
      backend_kwargs: serde_json::Map::new(),
      manager_turn: false,
    },
  );

  let outcome = runner
    .run(test_request(
      "prompt".to_string(),
      root.path().to_path_buf(),
      Env::from([("PATH".to_string(), "/bin:/usr/bin".to_string())]),
      root.path().join("cgroups"),
    ))
    .await
    .unwrap();

  assert_eq!(outcome.exit_code, Some(1));
  assert_eq!(runner.exit_code(), Some(1));
}

#[tokio::test]
#[ignore = "integration"]
async fn final_stdout_capture_preserves_normal_and_signal_exit_codes() {
  for (script, code) in [("exit 3", 3), ("exit 137", 137), ("kill -TERM $$", -15)] {
    let root = tempfile::tempdir().unwrap();
    let runner = AgentRunner::new(
      "shell",
      Box::new(FinalStdoutShell::new(script, None, None)),
      LaunchArgs {
        log_dir: Some(root.path().join("logs")),
        extra_flags: Vec::new(),
        buffer_limit: None,
        instructions_content: None,
        instructions_file: None,
        resume_session_id: None,
        cgroup_session_id: None,
        remote_launch: None,
        backend_kwargs: serde_json::Map::new(),
        manager_turn: false,
      },
    );
    let outcome = runner
      .run(test_request(
        "test".into(),
        root.path().to_path_buf(),
        Env::new(),
        root.path().join("cgroups"),
      ))
      .await
      .unwrap();
    assert_eq!(outcome.exit_code, Some(code));
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn final_stdout_stop_preserves_the_signal_exit_code() {
  let root = tempfile::tempdir().unwrap();
  let runner = Arc::new(AgentRunner::new(
    "shell",
    Box::new(FinalStdoutShell::new("exec sleep 300", None, None)),
    LaunchArgs {
      log_dir: Some(root.path().join("logs")),
      extra_flags: Vec::new(),
      buffer_limit: None,
      instructions_content: None,
      instructions_file: None,
      resume_session_id: None,
      cgroup_session_id: None,
      remote_launch: None,
      backend_kwargs: serde_json::Map::new(),
      manager_turn: false,
    },
  ));
  let mut request = test_request(
    "test".into(),
    root.path().to_path_buf(),
    Env::from([("PATH".into(), "/bin:/usr/bin".into())]),
    root.path().join("cgroups"),
  );
  let callback_runner = Arc::clone(&runner);
  request.on_spawn = Some(Arc::new(move |_| {
    let callback_runner = Arc::clone(&callback_runner);
    Box::pin(async move { callback_runner.terminate().await })
  }));
  let task_runner = Arc::clone(&runner);
  let mut run = tokio::spawn(async move { task_runner.run(request).await });
  let outcome = tokio::time::timeout(Duration::from_secs(5), &mut run).await;
  if outcome.is_err() {
    runner.terminate().await.unwrap();
    run.await.unwrap().unwrap();
    panic!("stop requested during spawn did not stop the child");
  }
  assert_eq!(outcome.unwrap().unwrap().unwrap().exit_code, Some(-15));
}

fn test_request(prompt: String, cwd: PathBuf, values: Env, cgroup_base: PathBuf) -> RunRequest {
  // Every agent environment carries the wrapper. A test that checks the spawn path supplies its own.
  let mut values = values;
  if !values.contains_key(crate::gh_wrapper::WRAPPER_PATH_VAR) {
    let wrapper_dir =
      cgroup_base.parent().expect("the cgroup base has a parent").join("gh-wrapper-stub");
    fs::create_dir_all(&wrapper_dir).unwrap();
    let wrapper = wrapper_dir.join("gh");
    write_executable(&wrapper, "#!/bin/sh\n");
    let path = values.remove("PATH").unwrap_or_else(|| "/bin:/usr/bin".to_string());
    values.insert("PATH".to_string(), format!("{}:{path}", wrapper_dir.display()));
    values.insert(crate::gh_wrapper::WRAPPER_PATH_VAR.to_string(), wrapper.display().to_string());
  }
  let cgroup_config = SessionCgroupConfig {
    base_dir: cgroup_base,
    memory_max_mb: 0,
    swap_max_mb: 0,
    tasks_max: 0,
    enable_cpu_weight: false,
    enable_io_weight: false,
  };
  RunRequest::new(
    prompt,
    cwd,
    AgentBaseEnvironment { values },
    cgroup_config,
    Arc::new(RuntimeHooks::new()),
  )
}

/// A directory with one executable stub file, as the gh wrapper check resolves it.
fn gh_stub_dir(root: &Path, name: &str) -> PathBuf {
  let directory = root.join(name);
  fs::create_dir(&directory).unwrap();
  let script = directory.join("gh");
  write_executable(&script, "#!/bin/sh\n");
  directory
}

#[tokio::test]
#[ignore = "integration"]
async fn a_spawn_whose_path_resolves_another_gh_is_refused() {
  let root = tempfile::tempdir().unwrap();
  let wrapper_dir = gh_stub_dir(root.path(), "wrapper");
  let other_dir = gh_stub_dir(root.path(), "other");
  let backend: Box<dyn AgentBackend> = Box::new(ShellBackend::new("printf ok"));
  let runner = AgentRunner::new(
    "shell",
    backend,
    LaunchArgs {
      log_dir: Some(root.path().join("logs")),
      extra_flags: Vec::new(),
      buffer_limit: None,
      instructions_content: None,
      instructions_file: None,
      resume_session_id: None,
      cgroup_session_id: None,
      remote_launch: None,
      backend_kwargs: serde_json::Map::new(),
      manager_turn: false,
    },
  );
  let request = test_request(
    "prompt".to_string(),
    root.path().to_path_buf(),
    Env::from([
      ("PATH".to_string(), format!("{}:/bin", other_dir.display())),
      (
        crate::gh_wrapper::WRAPPER_PATH_VAR.to_string(),
        wrapper_dir.join("gh").display().to_string(),
      ),
    ]),
    root.path().join("cgroups"),
  );

  let error = runner.run(request).await.unwrap_err();

  let message = format!("{error:#}");
  assert!(message.contains(&other_dir.join("gh").display().to_string()), "{message}");
  assert!(message.contains(&wrapper_dir.join("gh").display().to_string()), "{message}");
}

/// A backend that puts a directory with the personal gh first in `prepare_env` must not bypass the wrapper. The spawn
/// goes ahead with the wrapper directory first in the final PATH.
#[tokio::test]
#[ignore = "integration"]
async fn a_backend_that_prepends_a_gh_directory_keeps_the_wrapper_first() {
  let root = tempfile::tempdir().unwrap();
  let wrapper_dir = gh_stub_dir(root.path(), "wrapper");
  let local_bin = gh_stub_dir(root.path(), "local-bin");
  let observed = root.path().join("child-path");
  let script = format!("printf '%s\\n' \"$PATH\" > '{}'", observed.display());
  let backend: Box<dyn AgentBackend> =
    Box::new(ShellBackend::prepending_path(script, local_bin.clone()));
  let runner = AgentRunner::new(
    "shell",
    backend,
    LaunchArgs {
      log_dir: Some(root.path().join("logs")),
      extra_flags: Vec::new(),
      buffer_limit: None,
      instructions_content: None,
      instructions_file: None,
      resume_session_id: None,
      cgroup_session_id: None,
      remote_launch: None,
      backend_kwargs: serde_json::Map::new(),
      manager_turn: false,
    },
  );
  let request = test_request(
    "prompt".to_string(),
    root.path().to_path_buf(),
    Env::from([
      ("PATH".to_string(), format!("{}:/bin", wrapper_dir.display())),
      (
        crate::gh_wrapper::WRAPPER_PATH_VAR.to_string(),
        wrapper_dir.join("gh").display().to_string(),
      ),
    ]),
    root.path().join("cgroups"),
  );

  let outcome = runner.run(request).await.unwrap();

  assert_eq!(outcome.exit_code, Some(0));
  let child_path = fs::read_to_string(&observed).unwrap();
  let entries: Vec<&str> = child_path.trim_end().split(':').collect();
  assert_eq!(entries, [wrapper_dir.to_str().unwrap(), local_bin.to_str().unwrap(), "/bin"]);
}

#[tokio::test]
#[ignore = "integration"]
async fn a_spawn_whose_path_resolves_the_wrapper_starts() {
  let root = tempfile::tempdir().unwrap();
  let wrapper_dir = gh_stub_dir(root.path(), "wrapper");
  let backend: Box<dyn AgentBackend> =
    Box::new(ShellBackend::new("printf '%s\\n' '{\"type\":\"result\"}'"));
  let runner = AgentRunner::new(
    "shell",
    backend,
    LaunchArgs {
      log_dir: Some(root.path().join("logs")),
      extra_flags: Vec::new(),
      buffer_limit: None,
      instructions_content: None,
      instructions_file: None,
      resume_session_id: None,
      cgroup_session_id: None,
      remote_launch: None,
      backend_kwargs: serde_json::Map::new(),
      manager_turn: false,
    },
  );
  let request = test_request(
    "prompt".to_string(),
    root.path().to_path_buf(),
    Env::from([
      ("PATH".to_string(), format!("{}:/bin", wrapper_dir.display())),
      (
        crate::gh_wrapper::WRAPPER_PATH_VAR.to_string(),
        wrapper_dir.join("gh").display().to_string(),
      ),
    ]),
    root.path().join("cgroups"),
  );

  let outcome = runner.run(request).await.unwrap();

  assert_eq!(outcome.exit_code, Some(0));
}

/// A round on another host starts through the improve launcher: the launcher is the spawned program, the whole command
/// is its arguments, and the host is in its environment. The stub launcher records what it received, then runs it.
#[tokio::test]
async fn a_round_on_another_host_starts_through_the_improve_launcher() {
  let root = tempfile::tempdir().unwrap();
  let launcher = root.path().join("remote-launch.sh");
  let record = root.path().join("record.txt");
  write_executable(
    &launcher,
    format!(
      "#!/bin/sh\nprintf '%s\\n' \"$IMPROVE_REMOTE_HOST\" \"$@\" > '{}'\nexec \"$@\"\n",
      record.display()
    ),
  );
  let backend: Box<dyn AgentBackend> = Box::new(ShellBackend::new("printf 'ran\\n'"));
  let runner = AgentRunner::new(
    "shell",
    backend,
    LaunchArgs {
      log_dir: Some(root.path().join("logs")),
      remote_launch: Some(RemoteLaunch {
        launcher: launcher.clone(),
        host: "remote-test-host".to_string(),
      }),
      extra_flags: Vec::new(),
      buffer_limit: None,
      instructions_content: None,
      instructions_file: None,
      resume_session_id: None,
      cgroup_session_id: None,
      backend_kwargs: serde_json::Map::new(),
      manager_turn: false,
    },
  );
  let request = test_request(
    "prompt".to_string(),
    root.path().to_path_buf(),
    Env::from([("PATH".to_string(), "/bin:/usr/bin".to_string())]),
    root.path().join("cgroups"),
  );

  let outcome = runner.run(request).await.unwrap();

  assert_eq!(outcome.exit_code, Some(0));
  assert_eq!(
    fs::read_to_string(&record).unwrap().lines().collect::<Vec<_>>(),
    ["remote-test-host", "/bin/sh", "-c", "printf 'ran\\n'"],
  );
}

/// The signal that the blocking pool is full, and the release that empties it.
type PoolFill = (tokio::sync::oneshot::Sender<()>, std::sync::mpsc::Receiver<()>);

struct ShellBackend {
  script: String,
  refusal: Option<String>,
  /// Taken by `prepare_env`, the launch's last step before its spawn, to hold one blocking-pool thread until release.
  pool_fill: Mutex<Option<PoolFill>>,
  /// Prepended to PATH in `prepare_env`, the way codex, antigravity and charlie-code put their CLI directory first.
  path_prepend: Option<PathBuf>,
  /// The executable `build_command` starts in place of `/bin/sh`, with `script` ignored.
  program: Option<PathBuf>,
}

impl ShellBackend {
  fn new(script: impl Into<String>) -> Self {
    Self {
      script: script.into(),
      refusal: None,
      pool_fill: Mutex::new(None),
      path_prepend: None,
      program: None,
    }
  }

  fn refusing_uploads(script: impl Into<String>, refusal: &str) -> Self {
    Self {
      script: script.into(),
      refusal: Some(refusal.to_string()),
      pool_fill: Mutex::new(None),
      path_prepend: None,
      program: None,
    }
  }

  fn prepending_path(script: impl Into<String>, directory: PathBuf) -> Self {
    Self {
      script: script.into(),
      refusal: None,
      pool_fill: Mutex::new(None),
      path_prepend: Some(directory),
      program: None,
    }
  }

  fn starting(program: PathBuf) -> Self {
    Self {
      script: String::new(),
      refusal: None,
      pool_fill: Mutex::new(None),
      path_prepend: None,
      program: Some(program),
    }
  }

  fn filling_the_blocking_pool(
    script: impl Into<String>,
    filled: tokio::sync::oneshot::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
  ) -> Self {
    Self {
      script: script.into(),
      refusal: None,
      pool_fill: Mutex::new(Some((filled, release))),
      path_prepend: None,
      program: None,
    }
  }
}

/// A final-stdout backend whose finish reports the output and exit code it was given, so a test sees the runner's
/// inputs. `exit_override` replaces the exit code it records, and `guard_error` ends the run after its events.
struct FinalStdoutShell {
  script: String,
  guard_error: Option<String>,
  exit_override: Option<i32>,
  session_store: Option<PathBuf>,
}

impl FinalStdoutShell {
  fn new(script: &str, guard_error: Option<&str>, exit_override: Option<i32>) -> Self {
    Self {
      script: script.to_string(),
      guard_error: guard_error.map(str::to_string),
      exit_override,
      session_store: None,
    }
  }
}

impl AgentBackend for FinalStdoutShell {
  fn instructions_target(&self) -> Option<(&'static str, &'static str)> {
    None
  }
  fn prepare_transport(&mut self, log_dir: &Path) -> anyhow::Result<()> {
    let session_store = log_dir.join("test-sessions.db");
    let connection = rusqlite::Connection::open(&session_store)?;
    connection.execute_batch(
      "CREATE TABLE sessions (
        id TEXT PRIMARY KEY,
        working_directory TEXT NOT NULL,
        model TEXT NOT NULL,
        created_at INTEGER NOT NULL
      );",
    )?;
    self.session_store = Some(session_store);
    Ok(())
  }
  fn build_command(&self, _: &str) -> anyhow::Result<Vec<String>> {
    Ok(vec!["/bin/sh".to_string(), "-c".to_string(), self.script.clone()])
  }
  fn prepare_env(&self, env: Env) -> anyhow::Result<Env> {
    Ok(env)
  }
  fn stdin_prompt(&self, _: &str) -> Option<String> {
    None
  }
  fn translator(&self) -> Box<dyn charliebot_services::backend::Translate> {
    unreachable!("a final-stdout run reads no translator")
  }
  fn transport(&self) -> TransportKind {
    TransportKind::FinalStdout
  }
  fn session_store(&self) -> anyhow::Result<Option<PathBuf>> {
    Ok(self.session_store.clone())
  }
  fn session_store_model(&self) -> Option<&str> {
    Some("test-model")
  }
  fn finish_final_stdout(
    &mut self,
    stdout: &str,
    stderr: &str,
    exit_code: i32,
  ) -> FinalStdoutOutcome {
    FinalStdoutOutcome {
      events: vec![
        json!({"type": "seen", "stdout": stdout, "stderr": stderr, "exit_code": exit_code}),
      ],
      exit_code: self.exit_override.unwrap_or(exit_code),
      guard_error: self.guard_error.clone(),
    }
  }
}

impl AgentBackend for ShellBackend {
  fn instructions_target(&self) -> Option<(&'static str, &'static str)> {
    Some(("HARNESS.md", "harness_instructions_written"))
  }
  fn prepare_transport(&mut self, _: &Path) -> anyhow::Result<()> {
    Ok(())
  }
  fn accept_uploads(&mut self, _: &[Value]) -> Result<(), String> {
    match &self.refusal {
      Some(message) => Err(message.clone()),
      None => Ok(()),
    }
  }
  fn build_command(&self, _: &str) -> anyhow::Result<Vec<String>> {
    match &self.program {
      Some(program) => Ok(vec![program.display().to_string()]),
      None => Ok(vec!["/bin/sh".to_string(), "-c".to_string(), self.script.clone()]),
    }
  }
  fn prepare_env(&self, env: Env) -> anyhow::Result<Env> {
    if let Some((filled, release)) =
      self.pool_fill.lock().expect("pool fill state is not poisoned").take()
    {
      drop(tokio::task::spawn_blocking(move || release.recv()));
      filled.send(()).expect("the test waits for the filled pool");
    }
    let mut env = env;
    if let Some(directory) = &self.path_prepend {
      let old_path = env.get("PATH").cloned().unwrap_or_default();
      env.insert("PATH".to_string(), format!("{}:{old_path}", directory.display()));
    }
    Ok(env)
  }
  fn stdin_prompt(&self, _: &str) -> Option<String> {
    None
  }
  fn translator(&self) -> Box<dyn charliebot_services::backend::Translate> {
    Box::new(Identity)
  }
  fn transport(&self) -> TransportKind {
    TransportKind::RawLog
  }
  fn one_shot_text<'a>(
    &'a mut self,
    _: &'a Env,
    _: &'a str,
    _: &'a str,
    _: Option<Duration>,
  ) -> Option<BoxFuture<'a, anyhow::Result<String>>> {
    None
  }
}

/// A backend whose CLI takes its prompt on stdin, as the Claude CLI does, and runs `script` once it has read it.
struct StdinPromptShell {
  script: String,
}

impl AgentBackend for StdinPromptShell {
  fn instructions_target(&self) -> Option<(&'static str, &'static str)> {
    None
  }
  fn prepare_transport(&mut self, _: &Path) -> anyhow::Result<()> {
    Ok(())
  }
  fn build_command(&self, _: &str) -> anyhow::Result<Vec<String>> {
    Ok(vec!["/bin/sh".to_string(), "-c".to_string(), self.script.clone()])
  }
  fn prepare_env(&self, env: Env) -> anyhow::Result<Env> {
    Ok(env)
  }
  fn stdin_prompt(&self, prompt: &str) -> Option<String> {
    Some(prompt.to_string())
  }
  fn translator(&self) -> Box<dyn charliebot_services::backend::Translate> {
    Box::new(Identity)
  }
  fn transport(&self) -> TransportKind {
    TransportKind::RawLog
  }
}

/// The Claude CLI's stdin wait: it reads `$OUT` from stdin for up to 3 s, and exits 1 when no prompt arrives in that time.
const STDIN_WAIT_SCRIPT: &str = "timeout 3 cat > \"$OUT\"; if [ -s \"$OUT\" ]; then printf '%s\\n' '{\"type\":\"result\"}'; else printf '%s\\n' 'Warning: no stdin data received in 3s, proceeding without it.' >&2; exit 1; fi";

/// Runs the stdin-waiting CLI with the async runtime blocked for 5 s right after its spawn. Returns the run's exit code
/// and the bytes the CLI read.
async fn run_stdin_waiting_cli_past_a_runtime_stall(prompt: &str) -> (Option<i32>, Vec<u8>) {
  let root = tempfile::tempdir().unwrap();
  let out = root.path().join("prompt-read");
  let runner = AgentRunner::new(
    "shell",
    Box::new(StdinPromptShell { script: STDIN_WAIT_SCRIPT.to_string() }),
    LaunchArgs {
      log_dir: Some(root.path().join("logs")),
      extra_flags: Vec::new(),
      buffer_limit: None,
      instructions_content: None,
      instructions_file: None,
      resume_session_id: None,
      cgroup_session_id: None,
      remote_launch: None,
      backend_kwargs: serde_json::Map::new(),
      manager_turn: false,
    },
  );
  let mut request = test_request(
    prompt.to_string(),
    root.path().to_path_buf(),
    Env::from([
      ("PATH".to_string(), "/bin".to_string()),
      ("OUT".to_string(), out.to_string_lossy().into_owned()),
    ]),
    root.path().join("cgroups"),
  );
  request.on_spawn = Some(Arc::new(|_| {
    Box::pin(async {
      // A blocking sleep holds the runtime's only worker, the way a stalled server does.
      std::thread::sleep(Duration::from_secs(5));
      Ok(())
    })
  }));
  let outcome = runner.run(request).await.unwrap();
  (outcome.exit_code, fs::read(&out).unwrap())
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "integration"]
async fn a_runtime_stall_at_spawn_does_not_cost_a_plain_prompt_its_stdin() {
  let prompt = "review this run\n";
  let (exit_code, read) = run_stdin_waiting_cli_past_a_runtime_stall(prompt).await;
  assert_eq!(exit_code, Some(0));
  assert_eq!(read, prompt.as_bytes());
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "integration"]
async fn a_plain_prompt_larger_than_the_pipe_buffer_arrives_whole_past_a_runtime_stall() {
  let prompt = format!("{}\n", "x".repeat(300_000));
  let (exit_code, read) = run_stdin_waiting_cli_past_a_runtime_stall(&prompt).await;
  assert_eq!(exit_code, Some(0));
  assert_eq!(read, prompt.as_bytes());
}

/// A translator that passes each raw event through.
struct Identity;

impl charliebot_services::backend::Translate for Identity {
  fn translate(&mut self, raw: Value) -> anyhow::Result<Vec<Value>> {
    Ok(vec![raw])
  }
}

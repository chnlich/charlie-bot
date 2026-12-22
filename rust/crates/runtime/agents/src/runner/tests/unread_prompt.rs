//! A command that ends without reading its prompt, which is larger than the pipe holds, so its write fails.

use std::io::ErrorKind;

use super::*;

/// Runs `script` with an unread prompt. Returns the run's result and the pid of the command.
async fn run_unread(script: &str) -> (anyhow::Result<RunOutcome>, u32) {
  let root = tempfile::tempdir().unwrap();
  let runner = AgentRunner::new(
    "shell",
    Box::new(StdinPromptShell { script: script.to_string() }),
    LaunchArgs { log_dir: Some(root.path().join("logs")), ..LaunchArgs::default() },
  );
  let mut request = test_request(
    "x".repeat(300_000),
    root.path().to_path_buf(),
    Env::from([("PATH".to_string(), "/bin:/usr/bin".to_string())]),
    root.path().join("cgroups"),
  );
  request.cleanup_timeout = Duration::from_secs(1);
  let pid = Arc::new(Mutex::new(None));
  let spawned = Arc::clone(&pid);
  request.on_spawn = Some(Arc::new(move |identity| {
    *spawned.lock().unwrap() = Some(identity.pid);
    Box::pin(async { Ok(()) })
  }));
  let result = tokio::time::timeout(Duration::from_secs(20), runner.run(request))
    .await
    .expect("the run ends within its bound");
  let pid = pid.lock().unwrap().expect("the command was spawned");
  (result, pid)
}

/// The improve launcher refuses a busy host this way. The exit and the write error arrive in either order, so the run
/// repeats, and one script closes its stdin first to put the write error ahead of the exit.
#[tokio::test]
#[ignore = "integration"]
async fn a_failing_command_keeps_its_exit_code_and_stderr() {
  let exits_at_once = "echo capacity-skip >&2; exit 10";
  let closes_first = "exec 0<&-; sleep 0.2; echo capacity-skip >&2; exit 10";
  for script in std::iter::repeat_n(exits_at_once, 30).chain([closes_first]) {
    let outcome = run_unread(script).await.0.unwrap();
    assert_eq!(outcome.exit_code, Some(10), "{script}");
    assert_eq!(outcome.stderr_text, "capacity-skip", "{script}");
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn a_command_that_exits_zero_without_its_prompt_fails() {
  let error = run_unread("exit 0").await.0.expect_err("the command did not do its work");
  assert!(error.to_string().contains("without reading its prompt"), "{error:#}");
  assert_eq!(error.downcast_ref::<std::io::Error>().unwrap().kind(), ErrorKind::BrokenPipe);
}

/// The command closes its stdin and stays alive, also through the SIGTERM that ends it.
#[tokio::test]
#[ignore = "integration"]
async fn a_command_that_closes_its_stdin_and_stays_is_ended() {
  for script in ["exec 0<&-; exec sleep 60", "trap 'exit 3' TERM; exec 0<&-; sleep 60 & wait"] {
    let (result, pid) = run_unread(script).await;
    let error = result.expect_err("the prompt write failed");
    assert_eq!(error.downcast_ref::<std::io::Error>().unwrap().kind(), ErrorKind::BrokenPipe);
    assert!(!Path::new("/proc").join(pid.to_string()).exists(), "{script}");
  }
}

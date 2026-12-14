use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use charliebot_services::backend::Env;

use crate::transport::silence;

use super::super::{AgentRunner, LaunchArgs, RAW_LOG_NAME, RunOutcome};
use super::{ShellBackend, test_request};

async fn run_with_limit(root: &Path, script: &str, limit: Duration) -> Result<RunOutcome> {
  let log_dir = root.join("logs");
  let raw_log = log_dir.join(RAW_LOG_NAME);
  let _limit = silence::test_silence_limit(&raw_log, limit)?;
  let runner = AgentRunner::new(
    "shell",
    Box::new(ShellBackend::new(script)),
    LaunchArgs {
      log_dir: Some(log_dir),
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
    root.to_path_buf(),
    Env::from([("PATH".to_string(), "/bin".to_string())]),
    root.join("cgroups"),
  );
  runner.run(request).await
}

#[tokio::test]
#[ignore = "integration"]
async fn a_quiet_command_can_finish_and_a_partial_line_resets_the_silence_limit() -> Result<()> {
  let root = tempfile::tempdir()?;
  let quiet = root.path().join("quiet");
  std::fs::create_dir_all(&quiet)?;
  let outcome = run_with_limit(
    &quiet,
    "sleep 0.16; printf '%s\\n' '{\"type\":\"result\"}'",
    Duration::from_millis(300),
  )
  .await?;
  assert_eq!(
    outcome.exit_code,
    Some(0),
    "a silent command that completes within the limit is kept"
  );

  let partial = root.path().join("partial");
  std::fs::create_dir_all(&partial)?;
  let script = r#"sleep 0.16; printf '%s' '{"type":"result","subtype":"success","result":"ok","usage":{"input_tokens":1,'; sleep 0.16; printf '%s\n' '"output_tokens":1}}'"#;
  let outcome = run_with_limit(&partial, script, Duration::from_millis(300)).await?;
  assert_eq!(outcome.exit_code, Some(0), "bytes in a partial line reset the silence limit");
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn a_fresh_silent_backend_run_is_terminated_by_the_shared_silence_limit() {
  let root = tempfile::tempdir().unwrap();
  let log_dir = root.path().join("logs");
  let raw_log = log_dir.join(RAW_LOG_NAME);
  let _limit = silence::test_silence_limit(&raw_log, Duration::from_millis(150)).unwrap();
  let runner = AgentRunner::new(
    "shell",
    Box::new(ShellBackend::new("exec /bin/sleep 30")),
    LaunchArgs {
      log_dir: Some(log_dir),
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
  let spawned_pid = Arc::new(Mutex::new(None));
  let spawned = Arc::clone(&spawned_pid);
  let mut request = test_request(
    "prompt".to_string(),
    root.path().to_path_buf(),
    Env::from([("PATH".to_string(), "/bin".to_string())]),
    root.path().join("cgroups"),
  );
  request.on_spawn = Some(Arc::new(move |identity| {
    let spawned = Arc::clone(&spawned);
    Box::pin(async move {
      *spawned.lock().expect("spawned pid mutex is not poisoned") = Some(identity.pid);
      Ok(())
    })
  }));

  let error = runner.run(request).await.unwrap_err();

  let message =
    error.downcast_ref::<silence::SilentTurnError>().expect("silence ending keeps its error type");
  assert!(message.to_string().contains("silence limit"), "{message}");
  assert!(message.to_string().contains("last progress at"), "{message}");
  let pid =
    spawned_pid.lock().expect("spawned pid mutex is not poisoned").expect("the backend spawned");
  tokio::time::timeout(Duration::from_secs(2), async {
    while unsafe { libc::kill(-(pid as libc::pid_t), 0) } == 0 {
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
  })
  .await
  .expect("the silent backend's process group ended");
  assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
}

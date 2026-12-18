use charliebot_services::backend::MidturnTranslate;
use charliebot_services::midturn_delivery::{
  DeliveryState, EncodedInput, ExitedProbe, MidturnCodec, Observed,
};
use tokio::io::AsyncWrite;

use super::*;

/// A mid-turn backend whose initial prompt is written through its `DeliveryState` only after the child has exited.
struct MidturnShell {
  script: String,
  state: Arc<DeliveryState>,
  /// Whether the runner writes the initial prompt from its spawn's thread (`uses_thread_stdin_prompt`).
  thread_prompt: bool,
}

impl AgentBackend for MidturnShell {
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
  fn midturn_state(&self) -> Option<Arc<DeliveryState>> {
    Some(Arc::clone(&self.state))
  }
  fn uses_thread_stdin_prompt(&self) -> bool {
    self.thread_prompt
  }
  fn write_stdin_prompt(
    &self,
    stdin: Box<dyn AsyncWrite + Send + Unpin>,
    exited: ExitedProbe,
    prompt: &str,
    _: &Path,
  ) -> Option<BoxFuture<'static, anyhow::Result<()>>> {
    let state = Arc::clone(&self.state);
    let prompt = prompt.to_string();
    Some(Box::pin(async move {
      while !exited() {
        tokio::time::sleep(Duration::from_millis(5)).await;
      }
      state.write_prompt(stdin, exited, &prompt).await
    }))
  }
  fn translator(&self) -> Box<dyn charliebot_services::backend::Translate> {
    Box::new(MidturnTranslate(Arc::clone(&self.state)))
  }
  fn transport(&self) -> TransportKind {
    TransportKind::RawLog
  }
}

/// A codec whose only write is the initial prompt, one line, with no later input.
struct PromptCodec;

impl MidturnCodec for PromptCodec {
  fn encode_prompt(&mut self, prompt: &str) -> anyhow::Result<EncodedInput> {
    Ok(EncodedInput { key: "initial".to_string(), line: format!("{prompt}\n").into_bytes() })
  }
  fn encode_input(&mut self, _: &str, _: &str) -> anyhow::Result<Option<EncodedInput>> {
    Ok(None)
  }
  fn write_failed(&mut self, _: &str) {}
  fn observe(&mut self, _: &Value) -> anyhow::Result<Observed> {
    Ok(Observed { events: Vec::new(), signals: Vec::new() })
  }
  fn turn_may_end(&self) -> bool {
    true
  }
  fn resume(&mut self, _: &[String], _: &Path, _: u64) -> anyhow::Result<()> {
    Ok(())
  }
  fn restore_undelivered(&mut self, _: &[String]) -> anyhow::Result<()> {
    Ok(())
  }
}

/// The io kind that a mid-turn run ends with when its child exits before the initial prompt is written.
async fn broken_pipe_kind_of_a_closed_child(
  thread_prompt: bool,
  prompt: &str,
) -> std::io::ErrorKind {
  let root = tempfile::tempdir().unwrap();
  let cwd = root.path().join("cwd");
  fs::create_dir(&cwd).unwrap();
  let launch = LaunchArgs {
    instructions_content: None,
    log_dir: Some(root.path().join("logs")),
    extra_flags: Vec::new(),
    buffer_limit: None,
    instructions_file: None,
    resume_session_id: None,
    cgroup_session_id: None,
    remote_launch: None,
    backend_kwargs: serde_json::Map::new(),
    manager_turn: false,
  };
  let backend: Box<dyn AgentBackend> = Box::new(MidturnShell {
    script: "exit 0".to_string(),
    state: DeliveryState::new("midturn-run", Box::new(PromptCodec)),
    thread_prompt,
  });
  let runner = AgentRunner::new("shell", backend, launch);
  let mut request = test_request(
    prompt.to_string(),
    cwd,
    Env::from([("PATH".to_string(), "/bin".to_string())]),
    root.path().join("cgroups"),
  );
  request.cgroup_config.memory_max_mb = 0;
  let error = runner.run(request).await.expect_err("the prompt write meets a closed pipe");
  let io_error = error.downcast_ref::<std::io::Error>().expect("the write error is an io error");
  io_error.kind()
}

/// Run 334e171b ended on `Broken pipe (os error 32)`: its child exited before the mid-turn initial prompt was
/// written. The write's io kind must reach the run's caller, so a stopped run can be told from a crash.
#[tokio::test]
#[ignore = "integration"]
async fn a_mid_turn_prompt_written_after_the_child_exits_keeps_its_broken_pipe_kind() {
  assert_eq!(
    broken_pipe_kind_of_a_closed_child(false, "prompt").await,
    std::io::ErrorKind::BrokenPipe
  );
}

/// The thread's write of a prompt past the pipe buffer is still pending when the child exits, so it meets a closed pipe
/// whatever the thread's timing. The thread path keeps that kind too, so a stopped run is still told from a crash.
#[tokio::test]
#[ignore = "integration"]
async fn a_thread_written_mid_turn_prompt_keeps_its_broken_pipe_kind() {
  let prompt = "x".repeat(300_000);
  assert_eq!(
    broken_pipe_kind_of_a_closed_child(true, &prompt).await,
    std::io::ErrorKind::BrokenPipe
  );
}

/// A mid-turn run whose CLI reads its first input line from stdin, which stays open, for up to 3 s.
#[tokio::test(flavor = "current_thread")]
#[ignore = "integration"]
async fn a_runtime_stall_at_spawn_does_not_cost_a_mid_turn_prompt_its_stdin() {
  let root = tempfile::tempdir().unwrap();
  let cwd = root.path().join("cwd");
  fs::create_dir(&cwd).unwrap();
  let out = root.path().join("prompt-read");
  let prompt = "review this run";
  let line_len = prompt.len() + 1;
  let script = format!(
    "timeout 3 head -c {line_len} > \"$OUT\"; if [ -s \"$OUT\" ]; then printf '%s\\n' '{{\"type\":\"result\"}}'; else exit 1; fi"
  );
  let backend: Box<dyn AgentBackend> = Box::new(MidturnShell {
    script,
    state: DeliveryState::new("midturn-run", Box::new(PromptCodec)),
    thread_prompt: true,
  });
  let runner = AgentRunner::new(
    "shell",
    backend,
    LaunchArgs {
      instructions_content: None,
      log_dir: Some(root.path().join("logs")),
      extra_flags: Vec::new(),
      buffer_limit: None,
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
    cwd,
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
  assert_eq!(outcome.exit_code, Some(0));
  assert_eq!(fs::read(&out).unwrap(), format!("{prompt}\n").as_bytes());
}

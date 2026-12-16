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

/// Run 334e171b ended on `Broken pipe (os error 32)`: its child exited before the mid-turn initial prompt was
/// written. The write's io kind must reach the run's caller, so a stopped run can be told from a crash.
#[tokio::test]
#[ignore = "integration"]
async fn a_mid_turn_prompt_written_after_the_child_exits_keeps_its_broken_pipe_kind() {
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
  });
  let runner = AgentRunner::new("shell", backend, launch);
  let mut request = test_request(
    "prompt".to_string(),
    cwd,
    Env::from([("PATH".to_string(), "/bin".to_string())]),
    root.path().join("cgroups"),
  );
  request.cgroup_config.memory_max_mb = 0;
  let error = runner.run(request).await.expect_err("the prompt write meets a closed pipe");
  let io_error = error.downcast_ref::<std::io::Error>().expect("the write error is an io error");
  assert_eq!(io_error.kind(), std::io::ErrorKind::BrokenPipe);
}

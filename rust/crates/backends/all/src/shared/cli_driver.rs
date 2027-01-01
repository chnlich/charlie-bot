//! The subprocess CLI backends. A driver names its command, its child environment and its stdin payload through
//! [`CliDriver`], and each hook it does not need keeps its default. [`CliBackend`] runs a driver as an `AgentBackend`
//! and keeps the run's transport directory, which the driver's command, live input and final-stdout reader receive.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use charliebot_agents::cli_base::CliHost;
use charliebot_services::backend::{
  AgentBackend, Env, FinalStdoutOutcome, RetryAfter, Translate, TransportKind,
};
use charliebot_services::midturn_delivery::{DeliveryState, ExitedProbe};
use futures_util::future::BoxFuture;
use serde_json::Value;
use tokio::io::AsyncWrite;

/// A subprocess CLI's command and environment. The hooks below are optional; a driver overrides the ones its run needs.
pub trait CliDriver: Send {
  /// The command of one run; `transport_dir` is the run's log directory, if it has one.
  fn command(&self, prompt: &str, transport_dir: Option<&Path>) -> anyhow::Result<Vec<String>>;

  fn translator(&self) -> Box<dyn Translate>;

  fn transport(&self) -> TransportKind;

  /// The child environment, edited from the environment the run inherits. The default keeps it.
  fn child_env(&self, env: Env) -> anyhow::Result<Env> {
    Ok(env)
  }

  /// The stdin payload of the run, or `None` when the prompt rides in the command.
  fn stdin_prompt(&self, _prompt: &str) -> Option<String> {
    None
  }

  /// The instructions file name and the log event that reports writing it, or `None` when the driver takes none.
  fn instructions_target(&self) -> Option<(&'static str, &'static str)> {
    None
  }

  /// The check of the run's uploaded files before any process starts. The default accepts them all.
  fn accept_uploads(&mut self, _uploaded_files: &[Value]) -> Result<(), String> {
    Ok(())
  }

  /// Work the run's log directory needs before its first command.
  fn prepare_transport(&self, _transport_dir: &Path) -> anyhow::Result<()> {
    Ok(())
  }

  /// The reset stated by a retryable error of the run, or `None`.
  fn retry_after(&self, _error_text: &str) -> Option<RetryAfter> {
    None
  }

  /// The CLI-native one-shot, or `None` when the driver has none. The dispatcher runs the tool-capable one-shot for
  /// `None`.
  fn one_shot_text<'a>(
    &'a self,
    _base_env: &'a Env,
    _prompt: &'a str,
    _system: &'a str,
    _timeout: Option<Duration>,
  ) -> Option<BoxFuture<'a, anyhow::Result<String>>> {
    None
  }

  /// The reader of a `FinalStdout` run's output after its process exits.
  fn finish_final_stdout(
    &self,
    _transport_dir: Option<&Path>,
    _stdout: &str,
    _stderr: &str,
    _exit_code: i32,
  ) -> FinalStdoutOutcome {
    panic!("finish_final_stdout is called only for a FinalStdout transport")
  }

  /// The local session store whose rows show a `FinalStdout` turn's progress, as its database path.
  fn session_store(&self) -> anyhow::Result<Option<PathBuf>> {
    Ok(None)
  }

  /// The span that ends a `RawLog` turn whose model has not answered at all, when the driver's raw log marks the
  /// model's first answer.
  fn no_output_silence_limit(&self) -> Option<Duration> {
    None
  }

  /// The model string written in a new session-store row, or `None` when the driver creates no such row.
  fn session_store_model(&self) -> Option<&str> {
    None
  }

  /// The run id whose stdin stays open for mid-turn delivery.
  fn midturn_run_id(&self) -> Option<String> {
    None
  }

  /// The live-input state of the process, when the turn takes live user input.
  fn midturn_state(&self) -> Option<Arc<DeliveryState>> {
    None
  }

  /// Whether the process reads its input from the runner's named pipe.
  fn input_is_fifo(&self) -> bool {
    false
  }

  /// The write of the first stdin payload, with stdin left open for mid-turn writes.
  fn write_stdin_prompt(
    &self,
    _stdin: Box<dyn AsyncWrite + Send + Unpin>,
    _exited: ExitedProbe,
    _prompt: &str,
    _cwd: &Path,
    _transport_dir: Option<&Path>,
  ) -> Option<BoxFuture<'static, anyhow::Result<()>>> {
    None
  }

  /// The handling of one event before the run's consumer sees it.
  fn on_event<'a>(&'a self, _event: &'a Value) -> Option<BoxFuture<'a, anyhow::Result<()>>> {
    None
  }
}

/// A subprocess CLI driver run as an agent backend.
pub struct CliBackend<D> {
  driver: D,
  transport_dir: Option<PathBuf>,
}

impl<D: CliDriver> CliBackend<D> {
  /// The backend of one launch. `transport_dir` is the launch's log directory: the runner passes the same directory to
  /// `prepare_transport` for a live run, and a recovered capture reads its output from it with no transport.
  pub fn new(driver: D, transport_dir: Option<PathBuf>) -> Self {
    Self { driver, transport_dir }
  }

  /// The driver, without its transport directory.
  pub fn into_driver(self) -> D {
    self.driver
  }
}

impl<D: CliDriver> AgentBackend for CliBackend<D> {
  fn retry_after(&self, error_text: &str) -> Option<RetryAfter> {
    self.driver.retry_after(error_text)
  }

  fn instructions_target(&self) -> Option<(&'static str, &'static str)> {
    self.driver.instructions_target()
  }

  fn prepare_transport(&mut self, log_dir: &Path) -> anyhow::Result<()> {
    self.transport_dir = Some(log_dir.to_path_buf());
    self.driver.prepare_transport(log_dir)
  }

  fn build_command(&self, prompt: &str) -> anyhow::Result<Vec<String>> {
    self.driver.command(prompt, self.transport_dir.as_deref())
  }

  fn prepare_env(&self, env: Env) -> anyhow::Result<Env> {
    self.driver.child_env(env)
  }

  fn stdin_prompt(&self, prompt: &str) -> Option<String> {
    self.driver.stdin_prompt(prompt)
  }

  fn midturn_run_id(&self) -> Option<String> {
    self.driver.midturn_run_id()
  }

  fn midturn_state(&self) -> Option<Arc<DeliveryState>> {
    self.driver.midturn_state()
  }

  fn input_is_fifo(&self) -> bool {
    self.driver.input_is_fifo()
  }

  fn write_stdin_prompt(
    &self,
    stdin: Box<dyn AsyncWrite + Send + Unpin>,
    exited: ExitedProbe,
    prompt: &str,
    cwd: &Path,
  ) -> Option<BoxFuture<'static, anyhow::Result<()>>> {
    self.driver.write_stdin_prompt(stdin, exited, prompt, cwd, self.transport_dir.as_deref())
  }

  fn on_event<'a>(&'a self, event: &'a Value) -> Option<BoxFuture<'a, anyhow::Result<()>>> {
    self.driver.on_event(event)
  }

  fn translator(&self) -> Box<dyn Translate> {
    self.driver.translator()
  }

  fn transport(&self) -> TransportKind {
    self.driver.transport()
  }

  fn session_store(&self) -> anyhow::Result<Option<PathBuf>> {
    self.driver.session_store()
  }

  fn no_output_silence_limit(&self) -> Option<Duration> {
    self.driver.no_output_silence_limit()
  }

  fn session_store_model(&self) -> Option<&str> {
    self.driver.session_store_model()
  }

  fn accept_uploads(&mut self, uploaded_files: &[Value]) -> Result<(), String> {
    self.driver.accept_uploads(uploaded_files)
  }

  fn finish_final_stdout(
    &mut self,
    stdout: &str,
    stderr: &str,
    exit_code: i32,
  ) -> FinalStdoutOutcome {
    self.driver.finish_final_stdout(self.transport_dir.as_deref(), stdout, stderr, exit_code)
  }

  fn one_shot_text<'a>(
    &'a mut self,
    base_env: &'a Env,
    prompt: &'a str,
    system: &'a str,
    timeout: Option<Duration>,
  ) -> Option<BoxFuture<'a, anyhow::Result<String>>> {
    self.driver.one_shot_text(base_env, prompt, system, timeout)
  }
}

/// The path of the executable `name` on the host, as text. A path that is not valid Unicode is refused by name.
pub fn resolve_binary(host: &CliHost, name: &str) -> anyhow::Result<String> {
  host
    .resolve_binary(name)?
    .into_os_string()
    .into_string()
    .map_err(|path| anyhow::anyhow!("the {name} binary path is not valid Unicode: {path:?}"))
}

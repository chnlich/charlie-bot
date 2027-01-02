//! The raw-log `AgentBackend.run` template method.

use charliebot_core::event_types::BACKEND_TERMINATE_TIMEOUT_EVENT;
use charliebot_core::logging::AGENTS_LOG_TARGET;
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, bail};
use charliebot_core::proc_status;
use charliebot_services::backend::{
  AgentBackend, Env, ExitedProbe, IMPROVE_TOKEN_MIN_SECONDS, LaunchArgs, RetryAfter,
  ServeTransport, ServeTurnArgs, TransportKind,
};
use charliebot_services::output_keys::KeyRecorder;
use charliebot_services::{RuntimeHooks, StartupStop};
use charliebot_store::run_logs::AGENT_STDOUT_LOG_NAME;
use charliebot_store::run_records::{RAW_LOG_NAME, STDERR_LOG_NAME};
use futures_util::future::BoxFuture;
use nix::sys::signal::Signal;
use nix::unistd::Pid;
use serde_json::{Map, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::unix::pipe::Receiver;
use tokio::process::Command;
use tokio::sync::RwLock;
use tokio::sync::watch::{self, Sender};
use tokio::task::JoinHandle;

use crate::launch_loop::{self, ChildEnvPolicy};
use crate::transport::cgroup::{SessionCgroup, SessionCgroupConfig};
use crate::transport::final_stdout;
use crate::transport::follow;
use crate::transport::identity::{self, ProcessIdentity};
use crate::transport::initial_stdin::InitialStdin;
use crate::transport::kill;
use crate::transport::rotation::rotate_stale_transport;
use crate::transport::run_gate;
use crate::transport::spawn::{
  self, AgentChild, RawStdin, SpawnSetup, SpawnSpec, read_stderr_tail,
};
use crate::transport::unread_prompt::{self, PromptReader};
use charliebot_services::child_env::AgentBaseEnvironment;

use active::ActiveProcess;

mod active;
mod watchdog;

pub const DEFAULT_POST_RESULT_TIMEOUT: Duration = Duration::from_secs(90);
pub const DEFAULT_CLEANUP_TIMEOUT: Duration = Duration::from_secs(30);
#[cfg(test)]
const FINAL_STDOUT_LOG_NAME: &str = charliebot_store::run_records::STDOUT_LOG_NAME;
const DIAGNOSTIC_CAPTURE_TIMEOUT: Duration = Duration::from_secs(2);

/// Callback invoked after the child identity is pinned and before tail-follow begins.
pub type OnSpawnFn =
  Arc<dyn Fn(ProcessIdentity) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;
/// Callback invoked once for each translated event.
pub type EventFn = Arc<dyn Fn(Value) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;

/// Inputs owned by the runtime for one backend process.
pub struct RunRequest {
  pub prompt: String,
  /// The attachment refs of the user message, as the message's `uploaded_files` lists them.
  pub uploaded_files: Vec<Value>,
  pub cwd: PathBuf,
  pub agent_environment: AgentBaseEnvironment,
  pub child_env_policy: ChildEnvPolicy,
  pub environment_overlay: Env,
  pub registry: Arc<RuntimeHooks>,
  pub session_id: Option<String>,
  pub cgroup_config: SessionCgroupConfig,
  pub on_spawn: Option<OnSpawnFn>,
  /// Shared from the final start check through the opening of the child gate.
  pub spawn_lock: Option<Arc<RwLock<()>>>,
  /// Executable that implements the capture supervisor entry point. None uses the running server executable.
  pub final_stdout_supervisor: Option<PathBuf>,
  child_waits_for_spawn_callback: bool,
  /// The server stop that holds this launch back; `check_start` refuses the process start once it has begun.
  pub(crate) start_stop: Option<StartupStop>,
  pub on_event: EventFn,
  /// The recorder of the run's output; `None` for a process that has no run record.
  pub recorder: Option<KeyRecorder>,
  pub post_result_timeout: Duration,
  pub cleanup_timeout: Duration,
}

impl RunRequest {
  /// Construct a request with the default post-result and cleanup timeouts.
  pub fn new(
    prompt: String,
    cwd: PathBuf,
    agent_environment: AgentBaseEnvironment,
    cgroup_config: SessionCgroupConfig,
    registry: Arc<RuntimeHooks>,
  ) -> Self {
    Self {
      prompt,
      uploaded_files: Vec::new(),
      cwd,
      agent_environment,
      child_env_policy: ChildEnvPolicy::RegisteredEdits,
      environment_overlay: Env::new(),
      registry,
      session_id: None,
      cgroup_config,
      on_spawn: None,
      spawn_lock: None,
      final_stdout_supervisor: test_final_stdout_supervisor(),
      child_waits_for_spawn_callback: false,
      start_stop: None,
      on_event: Arc::new(|_| Box::pin(async { Ok(()) })),
      recorder: None,
      post_result_timeout: DEFAULT_POST_RESULT_TIMEOUT,
      cleanup_timeout: DEFAULT_CLEANUP_TIMEOUT,
    }
  }

  /// Keep the spawned child stopped until `on_spawn` has recorded its process identity.
  ///
  /// Without the gate, the child runs while `on_spawn` records its identity. A crash in that window leaves an agent
  /// that acts with no recorded identity, and the recovery relaunch then starts a second one beside it. With the gate
  /// the child cannot act before its identity is durable. The test
  /// `gated_child_waits_until_spawn_callback_finishes` fails without the gate.
  pub fn gate_child_until_on_spawn(&mut self) {
    self.child_waits_for_spawn_callback = true;
  }
}

/// The final-stdout supervisor a process-spawning test names through `test_final_stdout`: a test binary is no
/// supervisor, so the test points at a helper that implements the supervisor entry point. Builds without the
/// `test-support` feature keep `None`, which resolves to the server executable at spawn time.
#[cfg(feature = "test-support")]
fn test_final_stdout_supervisor() -> Option<PathBuf> {
  crate::test_final_stdout::final_stdout_supervisor()
}

#[cfg(not(feature = "test-support"))]
fn test_final_stdout_supervisor() -> Option<PathBuf> {
  None
}

/// Process status and artifacts recorded after the run finishes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunOutcome {
  pub exit_code: Option<i32>,
  pub stderr_text: String,
  pub cgroup_exit_report: Option<String>,
  pub hang_diagnostics: Option<Value>,
}

impl RunOutcome {
  /// The outcome of a run that ended before any process started: no exit code, as `AgentRunner` never spawned.
  fn without_process() -> Self {
    Self {
      exit_code: None,
      stderr_text: String::new(),
      cgroup_exit_report: None,
      hang_diagnostics: None,
    }
  }
}

/// The environment name the improve launcher reads the host of a round from.
const IMPROVE_REMOTE_HOST_ENV: &str = "IMPROVE_REMOTE_HOST";

/// The environment name the improve launcher reads the least access-token life of a round's login from.
const IMPROVE_TOKEN_MIN_SECONDS_ENV: &str = "IMPROVE_TOKEN_MIN_SECONDS";

/// One registered backend instance and its single raw-log launch.
pub struct AgentRunner {
  backend_type: String,
  backend: tokio::sync::Mutex<Box<dyn AgentBackend>>,
  launch: LaunchArgs,
  active: Mutex<Option<Arc<ActiveProcess>>>,
  started: AtomicBool,
  terminated: AtomicBool,
  exit_code: Mutex<Option<i32>>,
}

impl AgentRunner {
  /// Create a runner from the backend built by `RuntimeHooks`, of the registered backend type `backend_type`.
  pub fn new(backend_type: &str, backend: Box<dyn AgentBackend>, launch: LaunchArgs) -> Self {
    Self {
      backend_type: backend_type.to_string(),
      backend: tokio::sync::Mutex::new(backend),
      launch,
      active: Mutex::new(None),
      started: AtomicBool::new(false),
      terminated: AtomicBool::new(false),
      exit_code: Mutex::new(None),
    }
  }

  /// The exit code the runner's process left with (`backend.exit_code`), or `None` before a process exits. A
  /// final-stdout run records the code its backend chose, which can differ from the process's.
  pub fn exit_code(&self) -> Option<i32> {
    *self.exit_code.lock().expect("exit code lock poisoned")
  }

  /// Ask the backend whether an error text states a retry reset.
  pub async fn retry_after(&self, error_text: &str) -> Option<RetryAfter> {
    self.backend.lock().await.retry_after(error_text)
  }

  /// Prepare, spawn and follow one registered raw-log backend.
  pub async fn run(&self, request: RunRequest) -> anyhow::Result<RunOutcome> {
    if self.started.swap(true, Ordering::AcqRel) {
      bail!("an AgentRunner can run only once");
    }
    let accepted = self.backend.lock().await.accept_uploads(&request.uploaded_files);
    if let Err(message) = accepted {
      (request.on_event)(crate::event_builders::make_error_event(&message)).await?;
      return Ok(RunOutcome::without_process());
    }
    prepare_cwd(
      &self.launch,
      &request.cwd,
      self.backend.lock().await.as_ref().instructions_target(),
    )
    .await?;

    let _temporary_log_dir;
    let log_dir = match self.launch.log_dir.as_deref() {
      Some(path) => path.to_path_buf(),
      None => {
        _temporary_log_dir = charliebot_core::tempdir::mkdtemp("charliebot-run-")?;
        _temporary_log_dir.path().to_path_buf()
      }
    };
    tokio::fs::create_dir_all(&log_dir).await?;
    let raw_path = log_dir.join(RAW_LOG_NAME);
    let stderr_path = log_dir.join(STDERR_LOG_NAME);
    let cursor_path = log_dir.join(charliebot_store::run_records::CURSOR_NAME);
    // Rotate any prior process's raw output and mid-turn ledger before loading this process's ledger state.
    rotate_stale_transport(&log_dir, &raw_path, &stderr_path, &cursor_path)?;
    let mut backend = self.backend.lock().await;
    let transport = backend.transport();
    backend.prepare_transport(&log_dir)?;
    let midturn_state = backend.midturn_state();
    let input_fifo = backend.input_is_fifo();
    let no_output_limit = backend.no_output_silence_limit();
    if let Some(state) = &midturn_state {
      state.set_run_dir(&log_dir)?;
      state.resume(&log_dir, 0)?;
    }
    let command = backend.build_command(&request.prompt)?;
    let stdin_prompt = backend.stdin_prompt(&request.prompt);
    let child_environment = launch_loop::build_child_env(
      &request.agent_environment.values,
      &request.registry,
      request.child_env_policy,
      request.session_id.as_deref(),
      &request.environment_overlay,
    );
    let mut final_env = backend.prepare_env(child_environment)?;
    // After `prepare_env`: a backend that prepends a directory to PATH (codex, antigravity and charlie-code put
    // `~/.local/bin` first, where the personal gh lives) must not silently bypass the wrapper.
    crate::gh_wrapper::require_gh_wrapper(&mut final_env)?;
    // A round that runs on another host starts through the improve launcher. The launcher takes the whole command as
    // its arguments and reads the host from `IMPROVE_REMOTE_HOST`. Every backend type takes this one path.
    let command = match &self.launch.remote_launch {
      Some(remote) => {
        let launcher =
          remote.launcher.to_str().context("the improve launcher path is not UTF-8")?;
        final_env.insert(IMPROVE_REMOTE_HOST_ENV.to_string(), remote.host.clone());
        final_env
          .insert(IMPROVE_TOKEN_MIN_SECONDS_ENV.to_string(), IMPROVE_TOKEN_MIN_SECONDS.to_string());
        std::iter::once(launcher.to_string()).chain(command).collect()
      }
      None => command,
    };
    // A Serve type with no registered transport takes the raw-log path below.
    if transport == TransportKind::Serve
      && let Some(serve) = request.registry.serve_transport(&self.backend_type)
    {
      drop(backend);
      return self.run_serve(request, serve, &command, final_env, &log_dir).await;
    }
    let buffer_limit = self.launch.buffer_limit.unwrap_or(follow::DEFAULT_BUFFER_LIMIT);
    let original_program = command.first().context("backend command is empty")?.clone();
    let (program, args): (OsString, Vec<OsString>) =
      if request.child_waits_for_spawn_callback && transport != TransportKind::FinalStdout {
        run_gate::gated_argv(
          original_program.into(),
          command.iter().skip(1).cloned().map(Into::into).collect(),
        )
      } else {
        (original_program.into(), command.iter().skip(1).cloned().map(Into::into).collect())
      };
    let spec = SpawnSpec::new(
      program,
      args,
      Some(request.cwd.clone()),
      final_env
        .into_iter()
        .map(|(key, value)| (key.into(), value.into()))
        .collect::<HashMap<_, _>>(),
      self.launch.cgroup_session_id.clone(),
      request.cgroup_config.clone(),
    );
    if transport == TransportKind::FinalStdout {
      drop(backend);
      return self.run_final_stdout(request, &spec, &log_dir, stdin_prompt).await;
    }
    let starting = request.enter_spawn().await;
    request.check_start()?;
    let gated = request.child_waits_for_spawn_callback;
    let has_prompt = stdin_prompt.is_some();
    // The first payload is written by a thread that the spawn starts (`initial_stdin`), so its arrival does not wait on
    // the async runtime. A mid-turn backend that handshakes before its prompt keeps the write below, after the gate.
    let on_thread = backend.uses_thread_stdin_prompt();
    let (initial, midturn_prompt) = match stdin_prompt {
      Some(prompt) if midturn_state.is_some() && !on_thread => (None, Some(prompt)),
      Some(prompt) => (Some(InitialStdin::new(midturn_state.clone(), prompt)), None),
      None => (None, None),
    };
    let (mut spawned, (gate, write)) = spawn::spawn_raw_log(
      &spec,
      &raw_path,
      &stderr_path,
      if input_fifo {
        RawStdin::Fifo(log_dir.join(charliebot_store::run_records::MIDTURN_INPUT_FIFO_NAME))
      } else if has_prompt {
        RawStdin::Piped
      } else {
        RawStdin::Null
      },
      move |child| {
        let gate = gated.then(|| SpawnGate::arm(child));
        let write = initial.map(|initial| initial.start(child)).transpose();
        if let (Err(_), Some(pid)) = (&write, child.id()) {
          kill::kill_process_group(pid, Signal::SIGKILL);
        }
        (gate, write)
      },
    )
    .await?;
    let write = write?;
    if gate.is_some() {
      wait_until_stopped_or_terminate(&mut spawned.child).await?;
    }
    let mut stdin_slot = spawned.child.stdin.take();
    let on_spawn = request.on_spawn.clone();
    let (mut spawned, identity) =
      spawn::pin_identity_and_on_spawn(spawned, move |identity| async move {
        match on_spawn {
          Some(callback) => callback(identity).await,
          None => Ok(()),
        }
      })
      .await?;
    if let Some(gate) = gate {
      request.check_start()?;
      gate.open()?;
    }
    drop(starting);

    let cgroup = spawned.cgroup.take();
    let child = spawned.child;
    let pid = identity.pid;
    let (sender, receiver) = watch::channel(None);
    tokio::spawn(reap_child(child, sender));
    let active = Arc::new(ActiveProcess {
      pid,
      identity: identity.clone(),
      exit: receiver,
      detached: AtomicBool::new(false),
      serve: None,
    });
    if self.register_active(Arc::clone(&active)) {
      self
        .graceful_shutdown(&active, kill::KILL_ESCALATION_GRACE, BACKEND_TERMINATE_TIMEOUT_EVENT)
        .await?;
    }

    let turn_stopped = Arc::new(AtomicBool::new(false));
    let stdin_failed = Arc::new(AtomicBool::new(false));
    let midturn = midturn_state.is_some();
    let reader = PromptReader::new(pid, active.exit.clone(), request.cleanup_timeout);
    let mut stdin_task = write.map(|write| {
      let exited: ExitedProbe = {
        let exit = active.exit.clone();
        Arc::new(move || exit.borrow().is_some())
      };
      let stdin_failed_task = Arc::clone(&stdin_failed);
      let reader = reader.clone();
      tokio::spawn(async move {
        let result = write.settle(exited).await;
        if midturn && unread_prompt::is_other_failure(&result) {
          stdin_failed_task.store(true, Ordering::Release);
          if input_fifo {
            kill::kill_process_group(pid, Signal::SIGTERM);
          }
        }
        reader.watch(result).await
      })
    });
    if let Some(prompt) = midturn_prompt {
      let stdin = stdin_slot.take().context("agent stdin was not piped")?;
      let exited: ExitedProbe = {
        let exit = active.exit.clone();
        Arc::new(move || exit.borrow().is_some())
      };
      let stdin_failed_task = Arc::clone(&stdin_failed);
      let reader = reader.clone();
      stdin_task =
        Some(match backend.write_stdin_prompt(Box::new(stdin), exited, &prompt, &request.cwd) {
          Some(write) => tokio::spawn(async move {
            let result = write.await.map_err(crate::stdin_write_error::io_error);
            if unread_prompt::is_other_failure(&result) {
              stdin_failed_task.store(true, Ordering::Release);
              if input_fifo {
                kill::kill_process_group(pid, Signal::SIGTERM);
              }
            }
            reader.watch(result).await
          }),
          None => bail!("a mid-turn backend writes its own stdin prompt"),
        });
    }

    drop(backend);

    let mut translator = self.backend.lock().await.translator();
    let mut translate = |raw| translator.translate(raw);
    let is_alive = || {
      !active.detached.load(Ordering::Acquire)
        && active.exit.borrow().is_none()
        && !turn_stopped.load(Ordering::Acquire)
        && !stdin_failed.load(Ordering::Acquire)
    };
    let handler = request.on_event.clone();
    let hook_backend = &self.backend;
    let handler_state = midturn_state.clone();
    let handler_turn_stopped = Arc::clone(&turn_stopped);
    let mut handle_event = move |event| {
      let handler = handler.clone();
      let handler_state = handler_state.clone();
      let handler_turn_stopped = Arc::clone(&handler_turn_stopped);
      async move {
        {
          // The backend hook runs before the consumer sees the event, like `tail_follow_events(on_event=...)`.
          let backend = hook_backend.lock().await;
          if let Some(hook) = backend.on_event(&event) {
            hook.await.map_err(|error| std::io::Error::other(error.to_string()))?;
          }
        }
        if let Some(state) = &handler_state
          && !state
            .delivery_event_is_committed(&event)
            .await
            .map_err(|error| std::io::Error::other(error.to_string()))?
        {
          return Ok(());
        }
        handler(event).await.map_err(|error| std::io::Error::other(error.to_string()))?;
        if input_fifo && handler_state.as_ref().is_some_and(|state| state.turn_status().is_some()) {
          handler_turn_stopped.store(true, Ordering::Release);
        }
        Ok(())
      }
    };
    let followed = watchdog::follow_raw_log(
      &self.terminated,
      || self.clear_active(&active),
      &active,
      &raw_path,
      &cursor_path,
      request.recorder.as_ref(),
      request.post_result_timeout,
      buffer_limit,
      no_output_limit,
      &mut translate,
      &mut handle_event,
      is_alive,
    )
    .await;
    // A process that ended with no prompt response leaves its last text in the codec. A detached process keeps running,
    // and its next follower reads that text again.
    if !active.detached.load(Ordering::Acquire)
      && let Some(state) = &midturn_state
    {
      for event in state.take_open_text() {
        let stored = handle_event(event).await;
        // The follow's own error outranks a failed store of the text.
        if followed.is_ok() {
          stored?;
        }
      }
    }
    followed?;

    if active.detached.load(Ordering::Acquire) {
      self.clear_active(&active);
      return Ok(RunOutcome {
        exit_code: None,
        stderr_text: String::new(),
        cgroup_exit_report: None,
        hang_diagnostics: None,
      });
    }
    let stdin_error = finish_stdin(stdin_task, request.cleanup_timeout, pid).await.err();
    let mut hang_diagnostics = None;
    let mut stopped_after_turn = false;
    let mut exit_code =
      if turn_stopped.load(Ordering::Acquire) && !self.terminated.load(Ordering::Acquire) {
        stopped_after_turn = true;
        match wait_for_exit(&active, Duration::ZERO).await? {
          Some(code) => Some(code),
          None => {
            let grace = request.cleanup_timeout.min(kill::KILL_ESCALATION_GRACE);
            self.graceful_shutdown(&active, grace, "backend_sigkill_after_result").await?;
            wait_for_exit(&active, request.cleanup_timeout).await?
          }
        }
      } else {
        match wait_for_exit(&active, request.cleanup_timeout).await? {
          Some(code) => Some(code),
          None => {
            tracing::warn!(target: AGENTS_LOG_TARGET, pid, "backend_wait_timeout_after_result");
            hang_diagnostics = Some(capture_process_diagnostics(pid).await);
            self
              .graceful_shutdown(&active, request.cleanup_timeout, "backend_sigkill_after_result")
              .await?;
            stopped_after_turn = true;
            wait_for_exit(&active, request.cleanup_timeout).await?
          }
        }
      };
    // A process the runtime stopped after its codec ended the turn ends as success: the stop is the run's close, not
    // a failure. A process that exited without the turn end keeps its own exit code.
    if stopped_after_turn
      && !self.terminated.load(Ordering::Acquire)
      && let Some(succeeded) = midturn_state.as_ref().and_then(|state| state.turn_status())
    {
      exit_code = Some(if succeeded { 0 } else { 1 });
    }
    if let Some(code) = exit_code {
      self.record_exit_code(code);
    }
    let stderr_text = read_stderr_tail(&stderr_path)?;
    let cgroup_exit_report = if self.terminated.load(Ordering::Acquire) {
      None
    } else {
      cgroup.and_then(|state: SessionCgroup| state.classify_exit(exit_code))
    };
    self.clear_active(&active);
    if let Some(error) = stdin_error {
      let stopped = stopped_after_turn || self.terminated.load(Ordering::Acquire);
      reader.judge_run(error, exit_code, stopped)?;
    }
    Ok(RunOutcome { exit_code, stderr_text, cgroup_exit_report, hang_diagnostics })
  }

  /// The serve transport: the child writes its stdout to `agent.stdout.log` and its stderr to `agent.stderr.log`, and
  /// the backend reports each event over the serve channel as the turn runs.
  async fn run_serve(
    &self,
    request: RunRequest,
    serve: Arc<dyn ServeTransport>,
    command: &[String],
    mut env: Env,
    run_directory: &Path,
  ) -> anyhow::Result<RunOutcome> {
    let serve_turn = serve.take_turn(command)?;
    let raw_path = run_directory.join(RAW_LOG_NAME);
    let stderr_path = run_directory.join(STDERR_LOG_NAME);
    let cursor_path = run_directory.join(charliebot_store::run_records::CURSOR_NAME);
    rotate_stale_transport(run_directory, &raw_path, &stderr_path, &cursor_path)?;
    fs::write(&raw_path, [])?;
    fs::write(run_directory.join(AGENT_STDOUT_LOG_NAME), [])?;
    let custom_process = serve_turn.identity_process(command, run_directory)?;
    let (mut program, mut args) = match custom_process {
      Some(process) => {
        env.extend(process.env);
        (process.program, process.args)
      }
      None => {
        let program = command.first().context("serve backend command is empty")?.clone();
        (program.into(), command.iter().skip(1).cloned().map(Into::into).collect())
      }
    };
    if request.child_waits_for_spawn_callback {
      (program, args) = run_gate::gated_argv(program, args);
    }
    let spec = SpawnSpec::new(
      program,
      args,
      Some(request.cwd.clone()),
      env
        .clone()
        .into_iter()
        .map(|(key, value)| (key.into(), value.into()))
        .collect::<HashMap<_, _>>(),
      self.launch.cgroup_session_id.clone(),
      request.cgroup_config.clone(),
    );
    let starting = request.enter_spawn().await;
    request.check_start()?;
    let mut spawned = spawn::spawn_detached_files(
      &spec,
      &run_directory.join(AGENT_STDOUT_LOG_NAME),
      &stderr_path,
      SpawnSetup::ParentSideTurnTree,
    )
    .await?;
    let gate = request.child_waits_for_spawn_callback.then(|| SpawnGate::arm(&spawned.child));
    if gate.is_some() {
      wait_until_stopped_or_terminate(&mut spawned.child).await?;
    }
    let on_spawn = request.on_spawn.clone();
    let (mut spawned, identity) =
      spawn::pin_identity_and_on_spawn(spawned, move |identity| async move {
        match on_spawn {
          Some(callback) => callback(identity).await,
          None => Ok(()),
        }
      })
      .await?;
    if let Some(gate) = gate {
      request.check_start()?;
      gate.open()?;
    }
    drop(starting);

    let cgroup = spawned.cgroup.take();
    let (sender, receiver) = watch::channel(None);
    tokio::spawn(reap_child(spawned.child, sender));
    let active = Arc::new(ActiveProcess {
      pid: identity.pid,
      identity: identity.clone(),
      exit: receiver,
      detached: AtomicBool::new(false),
      serve: Some(Arc::clone(&serve)),
    });
    if self.register_active(Arc::clone(&active)) {
      self
        .graceful_shutdown(&active, kill::KILL_ESCALATION_GRACE, BACKEND_TERMINATE_TIMEOUT_EVENT)
        .await?;
    }

    let (run_result, silence_message) = watchdog::supervise_serve_turn(
      serve_turn.run(ServeTurnArgs {
        prompt: request.prompt,
        cwd: request.cwd,
        run_directory: run_directory.to_path_buf(),
        raw_log: raw_path.clone(),
        raw_cursor: cursor_path,
        buffer_limit: self.launch.buffer_limit.unwrap_or(follow::DEFAULT_BUFFER_LIMIT),
        post_result_timeout: request.post_result_timeout,
        env,
        uploaded_files: request.uploaded_files,
        process_id: identity.pid,
        cgroup_path: cgroup.as_ref().map(|state| state.path.clone()),
        exit: active.exit.clone(),
        on_event: request.on_event.clone(),
        recorder: request.recorder.clone(),
      }),
      &raw_path,
      &active,
      Arc::clone(&serve),
      || self.terminated.load(Ordering::Acquire),
    )
    .await?;

    if wait_for_exit(&active, Duration::ZERO).await?.is_none() {
      self
        .graceful_shutdown(&active, request.cleanup_timeout, BACKEND_TERMINATE_TIMEOUT_EVENT)
        .await?;
    }
    let process_exit = wait_for_exit(&active, request.cleanup_timeout)
      .await?
      .context("serve turn process did not exit")?;
    let stderr_text = String::new();
    let custom_exit = run_result.as_ref().ok().and_then(|result| result.exit_code);
    let exit_code = custom_exit.unwrap_or(process_exit);
    self.record_exit_code(exit_code);
    let cgroup_exit_report = if self.terminated.load(Ordering::Acquire) {
      None
    } else {
      cgroup.and_then(|state| state.classify_exit(Some(process_exit)))
    };
    self.clear_active(&active);
    watchdog::check_serve_silence(&run_result, silence_message)?;
    run_result?;
    Ok(RunOutcome {
      exit_code: Some(exit_code),
      stderr_text,
      cgroup_exit_report,
      hang_diagnostics: None,
    })
  }

  async fn run_final_stdout(
    &self,
    request: RunRequest,
    spec: &SpawnSpec,
    log_dir: &Path,
    stdin_prompt: Option<String>,
  ) -> anyhow::Result<RunOutcome> {
    let mut spec = final_stdout::prepare(
      spec,
      log_dir,
      &self.launch,
      request.final_stdout_supervisor.as_deref(),
    )?;
    let watch = watchdog::new_final_stdout_watch(
      &self.backend,
      self.launch.resume_session_id.as_deref(),
      log_dir,
      &request.cwd,
    )
    .await?;
    if request.child_waits_for_spawn_callback {
      (spec.program, spec.args) = run_gate::gated_argv(spec.program, spec.args);
    }
    let starting = request.enter_spawn().await;
    request.check_start()?;
    let gated = request.child_waits_for_spawn_callback;
    let stdin_mode = if stdin_prompt.is_some() { RawStdin::Piped } else { RawStdin::Null };
    let (mut spawned, gate) = spawn::spawn_raw_log(
      &spec,
      Path::new("/dev/null"),
      &log_dir.join(STDERR_LOG_NAME),
      stdin_mode,
      move |child| gated.then(|| SpawnGate::arm(child)),
    )
    .await?;
    if gate.is_some() {
      wait_until_stopped_or_terminate(&mut spawned.child).await?;
    }
    let on_spawn = request.on_spawn.clone();
    let (mut spawned, identity) =
      spawn::pin_identity_and_on_spawn(spawned, move |identity| async move {
        match on_spawn {
          Some(callback) => callback(identity).await,
          None => Ok(()),
        }
      })
      .await?;
    if let Some(gate) = gate {
      request.check_start()?;
      gate.open()?;
    }
    drop(starting);
    let stdin = stdin_prompt
      .map(|prompt| {
        let stdin = spawned.child.stdin.take().context("final-stdout agent stdin was not piped")?;
        anyhow::Ok((stdin, prompt))
      })
      .transpose()?;
    let cgroup = spawned.cgroup.take();
    let (sender, receiver) = watch::channel(None);
    tokio::spawn(reap_child(spawned.child, sender));
    let active = Arc::new(ActiveProcess {
      pid: identity.pid,
      identity: identity.clone(),
      exit: receiver,
      detached: AtomicBool::new(false),
      serve: None,
    });
    let reader = PromptReader::new(identity.pid, active.exit.clone(), request.cleanup_timeout);
    let stdin_task = stdin.map(|(mut stdin, prompt)| {
      let reader = reader.clone();
      tokio::spawn(async move {
        let written = async {
          stdin.write_all(prompt.as_bytes()).await?;
          stdin.shutdown().await
        };
        reader.watch(written.await).await
      })
    });
    if self.register_active(Arc::clone(&active)) {
      self
        .graceful_shutdown(&active, kill::KILL_ESCALATION_GRACE, BACKEND_TERMINATE_TIMEOUT_EVENT)
        .await?;
    }
    watchdog::wait_final_stdout(&self.terminated, || self.clear_active(&active), &active, watch)
      .await?;
    if active.detached.load(Ordering::Acquire) {
      self.clear_active(&active);
      return Ok(RunOutcome {
        exit_code: None,
        stderr_text: String::new(),
        cgroup_exit_report: None,
        hang_diagnostics: None,
      });
    }
    let stdin_error = finish_stdin(stdin_task, request.cleanup_timeout, identity.pid).await.err();
    let observed_exit = wait_for_exit(&active, request.cleanup_timeout).await?;
    let outcome =
      final_stdout::materialize(self.backend.lock().await.as_mut(), log_dir, observed_exit)?;
    let process_exit_code = final_stdout::exit_status(log_dir, observed_exit)?.unwrap_or(-1);
    self.record_exit_code(outcome.exit_code);
    let raw_path = log_dir.join(RAW_LOG_NAME);
    let cursor_path = log_dir.join(charliebot_store::run_records::CURSOR_NAME);
    let handler = request.on_event;
    follow::tail_follow_events(
      &raw_path,
      |event| Ok(vec![event]),
      move |event| {
        let handler = handler.clone();
        async move { handler(event).await.map_err(|error| std::io::Error::other(error.to_string())) }
      },
      || false,
      Some(&cursor_path),
      request.recorder.as_ref(),
      0,
      request.post_result_timeout,
      usize::MAX,
      follow::TAIL_POLL_INTERVAL,
    )
    .await?;
    let stderr_text = read_stderr_tail(&log_dir.join(STDERR_LOG_NAME))?;
    let cgroup_exit_report = if self.terminated.load(Ordering::Acquire) {
      None
    } else {
      cgroup.and_then(|state| state.classify_exit(Some(process_exit_code)))
    };
    self.clear_active(&active);
    if let Some(guard_error) = outcome.guard_error {
      bail!(guard_error);
    }
    if let Some(error) = stdin_error {
      reader.judge_run(error, Some(process_exit_code), self.terminated.load(Ordering::Acquire))?;
    }
    Ok(RunOutcome {
      exit_code: Some(outcome.exit_code),
      stderr_text,
      cgroup_exit_report,
      hang_diagnostics: None,
    })
  }

  /// Send SIGTERM to the process group and escalate to SIGKILL after five seconds.
  pub async fn terminate(&self) -> anyhow::Result<()> {
    let active = {
      let active = self.active.lock().expect("active process lock poisoned");
      self.terminated.store(true, Ordering::Release);
      active.clone()
    };
    if let Some(active) = active {
      let finish = match &active.serve {
        Some(serve) => serve.finish_active_turn(active.pid).await,
        None => Ok(()),
      };
      let shutdown = self
        .graceful_shutdown(&active, kill::KILL_ESCALATION_GRACE, BACKEND_TERMINATE_TIMEOUT_EVENT)
        .await;
      finish?;
      shutdown?;
    }
    Ok(())
  }

  /// Drop the runner's process handle without sending a signal.
  pub fn detach(&self) {
    if let Some(active) = self.active.lock().expect("active process lock poisoned").take() {
      active.detached.store(true, Ordering::Release);
    }
  }

  async fn graceful_shutdown(
    &self,
    active: &ActiveProcess,
    timeout: Duration,
    timeout_event: &'static str,
  ) -> anyhow::Result<bool> {
    if active.exit.borrow().is_some()
      || !kill::kill_process_group_for_identity(&active.identity, Signal::SIGTERM)?
    {
      return Ok(false);
    }
    if wait_for_exit(active, timeout).await?.is_none() {
      log_timeout(timeout_event, active.pid);
      if active.exit.borrow().is_none() {
        kill::kill_process_group_for_identity(&active.identity, Signal::SIGKILL)?;
      }
      wait_for_exit(active, Duration::from_secs(30)).await?;
    }
    Ok(true)
  }

  fn record_exit_code(&self, exit_code: i32) {
    *self.exit_code.lock().expect("exit code lock poisoned") = Some(exit_code);
  }

  fn register_active(&self, active: Arc<ActiveProcess>) -> bool {
    let mut active_slot = self.active.lock().expect("active process lock poisoned");
    *active_slot = Some(active);
    self.terminated.load(Ordering::Acquire)
  }

  fn clear_active(&self, active: &Arc<ActiveProcess>) {
    let mut slot = self.active.lock().expect("active process lock poisoned");
    if slot.as_ref().is_some_and(|current| Arc::ptr_eq(current, active)) {
      slot.take();
    }
  }
}

/// The gated child of a launch until its gate opens. A launch dropped before then leaves the gate shell stopped before
/// `exec` with no recorded owner, so the guard's drop kills it. One example is a launch the server's let-go cancels in
/// its spawn callback. The agent never starts, and the next boot launches the run. The start tick pinned at spawn keeps
/// a reaped child's reused pid from being signalled. A raw-log launch arms its guard on the spawning thread, so a
/// launch dropped while the spawn is still in flight drops an armed guard too.
struct SpawnGate {
  child: ProcessIdentity,
  opened: bool,
}

impl SpawnGate {
  fn arm(child: &AgentChild) -> Self {
    Self {
      child: identity::pin_process_identity(child.id().expect("spawned child has a process id")),
      opened: false,
    }
  }

  /// Continue the stopped child and disarm the guard.
  fn open(mut self) -> std::io::Result<()> {
    spawn::continue_stopped_child(self.child.pid)?;
    self.opened = true;
    Ok(())
  }
}

impl Drop for SpawnGate {
  fn drop(&mut self) {
    let ProcessIdentity { pid, pid_start } = &self.child;
    if self.opened || pid_start.is_none() {
      return;
    }
    if identity::read_pid_stat(*pid).is_some_and(|stat| Some(&stat.pid_start) == pid_start.as_ref())
    {
      let process = Pid::from_raw(i32::try_from(*pid).expect("process id fits pid_t"));
      if let Err(error) = nix::sys::signal::kill(process, Signal::SIGKILL) {
        tracing::warn!(target: AGENTS_LOG_TARGET, pid, error = %error, "spawn_gate_kill_failed");
      }
    }
  }
}

async fn wait_until_stopped_or_terminate(child: &mut AgentChild) -> anyhow::Result<()> {
  if let Err(wait_error) = spawn::wait_until_stopped(child).await {
    kill::terminate_child(child).await.with_context(|| {
      format!("terminating and reaping the child after the spawn gate failed: {wait_error}")
    })?;
    return Err(wait_error.into());
  }
  Ok(())
}

async fn reap_child(mut child: AgentChild, sender: Sender<Option<Result<i32, String>>>) {
  let result = child
    .wait()
    .await
    .map(|status| proc_status::code_of(status).expect("an exit status has a code or signal"))
    .map_err(|error| error.to_string());
  sender.send_replace(Some(result));
}

fn log_timeout(event: &str, pid: u32) {
  match event {
    BACKEND_TERMINATE_TIMEOUT_EVENT => {
      tracing::warn!(target: AGENTS_LOG_TARGET, pid, "{}", BACKEND_TERMINATE_TIMEOUT_EVENT)
    }
    "backend_sigkill_after_result" => {
      tracing::warn!(target: AGENTS_LOG_TARGET, pid, "backend_sigkill_after_result")
    }
    _ => unreachable!("runner only uses named timeout events"),
  }
}

async fn wait_for_exit(active: &ActiveProcess, timeout: Duration) -> anyhow::Result<Option<i32>> {
  let mut receiver = active.exit.clone();
  if let Some(result) = receiver.borrow().clone() {
    return result.map(Some).map_err(anyhow::Error::msg);
  }
  match tokio::time::timeout(timeout, async {
    while receiver.borrow().is_none() {
      receiver.changed().await.context("agent process exit watcher stopped")?;
    }
    anyhow::Ok(())
  })
  .await
  {
    Err(_) => return Ok(None),
    Ok(Err(error)) => return Err(error),
    Ok(Ok(())) => {}
  }
  receiver.borrow().clone().expect("exit watcher completed").map(Some).map_err(anyhow::Error::msg)
}

async fn finish_stdin(
  task: Option<JoinHandle<std::io::Result<()>>>,
  timeout: Duration,
  pid: u32,
) -> anyhow::Result<()> {
  let Some(mut task) = task else { return Ok(()) };
  match tokio::time::timeout(timeout, &mut task).await {
    Ok(joined) => Ok(joined.context("waiting for agent stdin writer failed")??),
    Err(error) => {
      tracing::warn!(target: AGENTS_LOG_TARGET, pid, timeout = timeout.as_secs_f64(), "backend_stdin_write_timeout");
      task.abort();
      if let Err(error) = task.await
        && !error.is_cancelled()
      {
        tracing::debug!(target: AGENTS_LOG_TARGET, pid, error = %error, "backend_stdin_write_cancelled");
      }
      Err(error.into())
    }
  }
}

/// A best-effort snapshot of a process that outlives its result: its pgid, `ps` process tree, `/proc` status, open fds
/// and children. A probe that fails is recorded in its own field, so the snapshot always comes back.
pub async fn capture_process_diagnostics(pid: u32) -> Value {
  // SAFETY: `getpgid` takes the pid by value and no pointer; an exited pid returns -1, which the check below records.
  let pgid = unsafe { libc::getpgid(pid as libc::pid_t) };
  let pgid_field = if pgid < 0 {
    let error = std::io::Error::last_os_error();
    tracing::warn!(target: AGENTS_LOG_TARGET, pid, error = %error, "hang_diagnostics_pgid_failed");
    Value::String(format!("<error: {error}>"))
  } else {
    Value::from(pgid)
  };
  let pgid_for_command = pgid_field.as_i64().unwrap_or(i64::from(pid));
  let mut diagnostics = Map::from_iter([
    ("captured_at".to_string(), Value::String(charliebot_core::timefmt::utc_now_iso())),
    ("pid".to_string(), Value::from(pid)),
    ("pgid".to_string(), pgid_field),
  ]);
  for (key, command) in diagnostic_commands(pid, pgid_for_command) {
    let args = ["-c".to_string(), command];
    diagnostics.insert(key.to_string(), capture_command(pid, key, "bash", &args).await);
  }
  Value::Object(diagnostics)
}

/// The `bash -c` command of each field. The strings are fixed text, and each one's `2>&1` is part of the string.
fn diagnostic_commands(pid: u32, pgid: i64) -> [(&'static str, String); 4] {
  [
    ("process_tree", format!("ps --forest -o pid,pgid,stat,etime,wchan,cmd -g {pgid} 2>&1")),
    ("fds", format!("ls -l /proc/{pid}/fd 2>&1 | head -200")),
    ("status", format!("cat /proc/{pid}/status 2>&1")),
    ("children", format!("ps -o pid,stat,etime,cmd --ppid {pid} 2>&1")),
  ]
}

/// Runs `program args` under the diagnostic timeout and returns its output, or `<capture failed: <error>>`.
async fn capture_command(pid: u32, key: &str, program: &str, args: &[String]) -> Value {
  let error =
    match tokio::time::timeout(DIAGNOSTIC_CAPTURE_TIMEOUT, read_merged_output(program, args)).await
    {
      Ok(Ok(bytes)) => return Value::String(String::from_utf8_lossy(&bytes).into_owned()),
      Ok(Err(error)) => error.to_string(),
      // A timeout carries no text, and the field records that empty text.
      Err(_) => String::new(),
    };
  tracing::warn!(target: AGENTS_LOG_TARGET, pid, key, error = %error, "hang_diagnostics_capture_failed");
  Value::String(format!("<capture failed: {error}>"))
}

/// Reads the child's stdout and stderr from one pipe, so the bytes come back in write order.
/// The exit status is not part of the field.
async fn read_merged_output(program: &str, args: &[String]) -> std::io::Result<Vec<u8>> {
  let (reader, writer) = std::io::pipe()?;
  let stderr = writer.try_clone()?;
  // The command holds the write ends until this statement ends, so the reader sees EOF when the child exits.
  let mut child = Command::new(program)
    .args(args)
    .stdin(Stdio::null())
    .stdout(writer)
    .stderr(stderr)
    .kill_on_drop(true)
    .spawn()?;
  let mut output = Receiver::from_owned_fd(reader.into())?;
  let mut bytes = Vec::new();
  output.read_to_end(&mut bytes).await?;
  child.wait().await?;
  Ok(bytes)
}

async fn prepare_cwd(
  launch: &LaunchArgs,
  cwd: &Path,
  target: Option<(&'static str, &'static str)>,
) -> anyhow::Result<()> {
  let (path, event) = match launch.instructions_file.as_deref() {
    Some(path) => (Some(path.to_path_buf()), Some("run_instructions_written")),
    None => target.map(|(name, event)| (Some(cwd.join(name)), Some(event))).unwrap_or((None, None)),
  };
  if let (Some(content), Some(path), Some(event)) = (&launch.instructions_content, path, event)
    && !content.is_empty()
  {
    tokio::fs::write(&path, content).await?;
    tracing::debug!(target: AGENTS_LOG_TARGET, path = %path.display(), "{event}");
  }
  Ok(())
}

#[cfg(test)]
mod tests;

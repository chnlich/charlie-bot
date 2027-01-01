//! The task-run process manager. A task run's process is placed through the backend lifecycle,
//! relayed when the lifecycle asks, and each of its events is persisted to the run's events log and broadcast on the
//! thread's channel. The terminal events close the run.

use std::fmt::{Display, Formatter};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::Context;
use charliebot_agents::agent_environment;
use charliebot_agents::backend_pool::{self, BackendPool, MemberFailure, QUOTA_ERROR_PATTERNS};
use charliebot_agents::backend_types::{self, BuiltBackend};
use charliebot_agents::event_builders;
use charliebot_agents::gh_wrapper;
use charliebot_agents::launch_loop::{self, ProcessResult, RunProcess};
use charliebot_agents::runner::{
  AgentRunner, DEFAULT_CLEANUP_TIMEOUT, DEFAULT_POST_RESULT_TIMEOUT, OnSpawnFn, RunRequest,
  capture_process_diagnostics,
};
use charliebot_agents::runs;
use charliebot_agents::transport::cgroup::SessionCgroupConfig;
use charliebot_agents::transport::cursor;
use charliebot_agents::transport::final_stdout::GuardError;
use charliebot_agents::transport::follow;
use charliebot_agents::transport::follow::EventEndedRun;
use charliebot_agents::transport::identity::ProcessIdentity;
use charliebot_agents::transport::kill;
use charliebot_agents::transport::recovery;
use charliebot_agents::transport::silence::SilenceWatch;
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::event_types as ET;
use charliebot_core::text_repr::{self, JsonStyle};
use charliebot_core::timefmt;
use charliebot_services::backend::{
  BackendLifecycle, CLAUDE_SESSION_ID_FIELD, EXTRA_FLAGS_BACKEND_KWARG, Env, FallbackDetector,
  IMPROVE_TOKEN_SHORT_EXIT, Launch, LaunchArgs, LaunchContext, LaunchKind, LaunchWatch,
  RemoteLaunch, RetryAfter, ServeTransport,
};
use charliebot_services::midturn_delivery::DeliveryState;
use charliebot_store::metadata::{EXIT_CODE_FIELD, SessionMetadata, ThreadMetadata};
use charliebot_store::run_records::{
  CURSOR_NAME, RAW_LOG_NAME, RunKind, STDERR_LOG_NAME, event_line,
};
use charliebot_store::{Store, run_logs};
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};
use time::OffsetDateTime;

use charliebot_services::hooks::FeatureContext;

use crate::backend_retry;
use crate::backend_retry::RetryCounters;
use crate::completion::TaskCompletion;
use crate::midturn_delivery::FreshTranslate;
use crate::rate_wait::{self, Target};
use crate::refusal_retry::{self, PendingLaunch, RefusalRetry};
use crate::run_support::{
  StreamEvent, extra_flags_of, read_stderr_tail, stream_event_channel, subprocess_buffer_bytes,
};

mod live_input;
mod turns;
mod watchdog;

/// The stash-guard `git` wrapper directory, under the checkout. It rides first on every child's PATH.
const GIT_STASH_GUARD_DIR: &str = "rust/crates/runtime/tasks/git_stash_guard";

/// The improve launcher a round starts through, under the served checkout.
const IMPROVE_LAUNCHER_PATH: &str = "dev/improve/remote-launch.sh";
/// The launcher's token-short marker distinguishes its preflight exit 8 from an agent's ordinary exit 8.
const IMPROVE_TOKEN_SHORT_MARKER: &str = "improve launch: token-short:";
/// The instructions file of a task run, kept beside its events log.
pub const HARNESS_INSTRUCTIONS_NAME: &str = "harness_instructions.md";
/// The diagnostics file of a run whose process outlives its result.
pub const HANG_DIAGNOSTICS_NAME: &str = "hang_diagnostics.json";
/// How many characters of a stderr tail the warning log carries.
const STDERR_LOG_CHARS: usize = 500;
/// The quota message of an error event that carries none.
const QUOTA_MESSAGE_FALLBACK: &str = "Quota exhausted";
/// The failure message of an error event that carries none.
const REFUSED_MESSAGE_FALLBACK: &str = "Access refused";
/// The failover message of an error event that carries none.
const TEMPORARY_MESSAGE_FALLBACK: &str = "Backend temporarily unavailable";

/// Receives the session-level notices of a run, such as the login-required event (`Worker.on_session_event`).
pub type SessionEventFn =
  Arc<dyn Fn(Value) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;
/// Receives the task node after its process spawns, with `pid` and `pid_start` set (`Worker._on_spawn`).
pub type SpawnedFn =
  Arc<dyn Fn(ThreadMetadata) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;
/// Builds the environment of a run's processes when one of them spawns (`Worker::set_run_env`).
pub type RunEnvFn = Arc<dyn Fn() -> anyhow::Result<Env> + Send + Sync>;

/// The run's backend failed on its member: a spent quota, a refusal of authentication or model access, or a token
/// shortage. `resets_at` is when a spent quota's member recovers, `None` when the backend names no time. A token
/// shortage records no member out; the failure's own class says so.
#[derive(Debug)]
pub struct QuotaExhaustedError {
  message: String,
  pub resets_at: Option<OffsetDateTime>,
  retry_after: Option<RetryAfter>,
  failure: MemberFailure,
  account_label: Option<String>,
  /// A temporary provider or gateway failure, which the run may rerun on the same backend before it fails over.
  temporary: bool,
}

impl QuotaExhaustedError {
  pub fn new(message: impl Into<String>, resets_at: Option<OffsetDateTime>) -> Self {
    Self::with_failure(message, resets_at, MemberFailure::Quota)
  }

  /// The error of a member that refused authentication or model access.
  pub fn refused(message: impl Into<String>) -> Self {
    Self::with_failure(message, None, MemberFailure::AccessRefused)
  }

  pub(crate) fn with_failure(
    message: impl Into<String>,
    resets_at: Option<OffsetDateTime>,
    failure: MemberFailure,
  ) -> Self {
    Self {
      message: message.into(),
      resets_at,
      retry_after: None,
      failure,
      account_label: None,
      temporary: false,
    }
  }

  /// How the shared classification sorts this failure.
  pub fn failure(&self) -> MemberFailure {
    self.failure
  }

  pub fn account_label(&self) -> Option<&str> {
    self.account_label.as_deref()
  }

  /// Records the reset the backend read from this error's text. Where the text states none, the error keeps the reset
  /// it already carries.
  fn record_stated_reset(&mut self, retry: Option<RetryAfter>) {
    if let Some(retry) = retry {
      self.resets_at = Some(retry.resets_at);
    }
    self.retry_after = retry;
  }

  fn with_account_label(mut self, account_label: Option<String>) -> Self {
    self.account_label = account_label;
    self
  }
}

impl Display for QuotaExhaustedError {
  fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
    formatter.write_str(&self.message)
  }
}

impl std::error::Error for QuotaExhaustedError {}

/// The inputs of one task run's worker.
pub struct WorkerSpec {
  /// The task node. The run writes its `pid` and `pid_start` when the process spawns.
  pub thread: ThreadMetadata,
  pub working_dir: PathBuf,
  pub events_log: PathBuf,
  pub task_description: String,
  pub cfg: Arc<CharlieBotConfig>,
  pub backend_option: Option<BackendOption>,
  /// The launch's own environment: the child's session id, its run token and the selected home. It applies after the
  /// agent base environment.
  pub extra_env: Env,
  pub on_spawned: Option<SpawnedFn>,
  pub instructions_content: Option<String>,
  pub session_meta: Option<SessionMetadata>,
  pub held_native_id: Option<String>,
  pub run_kind: RunKind,
  /// The task execution's completion, which the turn-end checkpoint of each turn reads through.
  pub completion: Arc<TaskCompletion>,
}

/// The process manager of one task run. A run is one process, or a chain of processes when the backend lifecycle relays
/// it; every process of the run appends to the same events log, and the terminal events close the last one.
pub struct Worker {
  features: Arc<FeatureContext>,
  cfg: Arc<CharlieBotConfig>,
  thread: Arc<Mutex<ThreadMetadata>>,
  thread_id: String,
  session_id: String,
  working_dir: PathBuf,
  events_log: PathBuf,
  data_dir: PathBuf,
  task_description: String,
  backend_option: Option<BackendOption>,
  extra_env: Env,
  run_env: Option<RunEnvFn>,
  on_spawned: Option<SpawnedFn>,
  instructions_content: Option<String>,
  session_meta: Option<Arc<Mutex<SessionMetadata>>>,
  held_native_id: Option<String>,
  run_kind: RunKind,
  on_session_event: Option<SessionEventFn>,
  /// The pool whose records a rate-limit wait cools its member in. A run with no pool records none.
  pool: Option<Arc<BackendPool>>,
  post_result_timeout: Duration,
  cleanup_timeout: Duration,
  relays: AtomicUsize,
  active: Mutex<Option<Arc<AgentRunner>>>,
  last: Mutex<Option<LastProcess>>,
  completion: Arc<TaskCompletion>,
  /// The prompt that a turn-end continuation sends: the next launch takes it, and a launch's own prompt wins.
  turn_prompt: Mutex<Option<String>>,
  /// Whether the run's backend takes the refusal-retry loop, decided once at construction.
  refusal_supported: bool,
  /// The refusal-retry state of the current turn's episode, shared by the event stream and the process runner.
  refusal: tokio::sync::Mutex<RefusalRetry>,
}

/// What the last process of a run left behind, which the terminal events read.
struct LastProcess {
  exit_code: i32,
  stderr_text: String,
  hang_diagnostics: Option<Value>,
  cgroup_exit_report: Option<String>,
}

impl Worker {
  pub fn new(features: Arc<FeatureContext>, spec: WorkerSpec) -> anyhow::Result<Self> {
    let data_dir =
      spec.events_log.parent().context("the events log path has no directory")?.to_path_buf();
    let refusal_supported = match &spec.backend_option {
      Some(option) => features
        .hooks
        .lifecycle_for(&option.backend_type)
        .is_ok_and(|lifecycle| lifecycle.supports_refusal_retry(option)),
      None => false,
    };
    Ok(Self {
      features,
      cfg: spec.cfg,
      thread_id: spec.thread.id.clone(),
      session_id: spec.thread.session_id.clone(),
      thread: Arc::new(Mutex::new(spec.thread)),
      working_dir: spec.working_dir,
      events_log: spec.events_log,
      data_dir,
      task_description: spec.task_description,
      backend_option: spec.backend_option,
      extra_env: spec.extra_env,
      run_env: None,
      on_spawned: spec.on_spawned,
      instructions_content: spec.instructions_content,
      session_meta: spec.session_meta.map(|meta| Arc::new(Mutex::new(meta))),
      held_native_id: spec.held_native_id,
      run_kind: spec.run_kind,
      on_session_event: None,
      pool: None,
      post_result_timeout: DEFAULT_POST_RESULT_TIMEOUT,
      cleanup_timeout: DEFAULT_CLEANUP_TIMEOUT,
      relays: AtomicUsize::new(0),
      active: Mutex::new(None),
      last: Mutex::new(None),
      completion: spec.completion,
      turn_prompt: Mutex::new(None),
      refusal_supported,
      refusal: tokio::sync::Mutex::new(RefusalRetry::new(refusal_supported)),
    })
  }

  /// Binds the session-level notice hook (`Worker.on_session_event`).
  pub fn set_on_session_event(&mut self, hook: SessionEventFn) {
    self.on_session_event = Some(hook);
  }

  /// Binds the pool that records the member of a rate-limit wait as cooling.
  pub fn set_pool(&mut self, pool: Arc<BackendPool>) {
    self.pool = Some(pool);
  }

  /// Builds each process's environment when the process spawns, in place of `WorkerSpec.extra_env`. A run whose
  /// processes never spawn builds none, so following a live process needs no run-token key.
  pub fn set_run_env(&mut self, build: RunEnvFn) {
    self.run_env = Some(build);
  }

  /// Shortens the follow after a result and the cleanup that follows it, so a run whose process outlives its result
  /// reaches the hang path within a test.
  #[cfg(feature = "test-hooks")]
  pub fn with_hang_timeouts(
    mut self,
    post_result_timeout: Duration,
    cleanup_timeout: Duration,
  ) -> Self {
    self.post_result_timeout = post_result_timeout;
    self.cleanup_timeout = cleanup_timeout;
    self
  }

  /// The number of account relays the run has made (`Worker.account_relays`).
  pub fn account_relays(&self) -> usize {
    self.relays.load(Ordering::Acquire)
  }

  /// Runs the task's process, relaying it as the lifecycle asks, and emits the terminal events. Returns the exit code of
  /// the last process (`Worker.run`).
  pub async fn run(&self) -> anyhow::Result<i32> {
    let sink = self.open_sink()?;
    let mut process = WorkerProcess::new(self, Arc::clone(&sink));
    match self.backend_option.as_ref() {
      None => {
        let launch = Launch {
          backend_kwargs: Map::new(),
          resume_id: None,
          prompt: None,
          account_label: None,
          login_record: None,
          private: None,
        };
        process.run(&launch, None, 0).await?;
      }
      Some(option) => self.run_turns(&mut process, &sink, option, None).await?,
    }
    let last = self
      .last
      .lock()
      .expect("last process mutex is not poisoned")
      .take()
      .context("the run ended without a process")?;
    let completion = recovery::raw_completion_time(&self.raw_log_path());
    self
      .emit_terminal_events(
        &sink,
        last.exit_code,
        &last.stderr_text,
        last.hang_diagnostics.as_ref(),
        last.cgroup_exit_report.as_deref(),
        completion,
      )
      .await?;
    tracing::info!(target: "charliebot_tasks", thread = %self.thread_id, exit_code = last.exit_code, "worker_finished");
    Ok(last.exit_code)
  }

  /// Re-attaches to an interrupted run and streams its remaining output, then emits the terminal events (`Worker.resume`).
  /// The process still running is the run's first process, and the follow reads it to its exit. A run whose task
  /// names an improve host follows it without placement: that host holds the process's login and conversation, and
  /// this machine holds neither. Any other run with a conversation id is placed by its lifecycle, which attaches the
  /// watch that relays a rejected login to another login once the process exits. A run with no conversation id follows
  /// its process without a relay watch. `is_alive` judges the process from its pinned identity, and the shared silence
  /// watch is rechecked while the follow runs.
  pub async fn resume(&self, is_alive: Arc<dyn Fn() -> bool + Send + Sync>) -> anyhow::Result<i32> {
    let raw_path = self.raw_log_path();
    let silence = self.resumed_watch()?;
    self.recover_final_stdout(&silence, &*is_alive).await?;
    let cursor_path = self.data_dir.join(CURSOR_NAME);
    let sink = self.open_sink()?;
    // Replay the delivered prefix through a dedicated translator to restore stateful backend accumulators.
    let built = self.build_resumed_backend()?;
    let midturn_state = built.backend.midturn_state();
    let midturn_run_id = built.backend.midturn_run_id();
    let input_fifo = built.backend.input_is_fifo();
    let mut translator = crate::midturn_delivery::translator_from_backend(
      built.backend.as_ref(),
      Some(&self.data_dir),
    )?;
    let cursor_offset = cursor::read_raw_cursor(&cursor_path);
    let replay_path = raw_path.clone();
    let prefix = tokio::task::spawn_blocking(move || {
      charliebot_agents::transport::recovery::raw_events_before_cursor(&replay_path, cursor_offset)
    })
    .await
    .context("joining OpenCode translator prefix replay")??;
    for raw in prefix {
      translator(raw)?;
    }
    if let Some(state) = &midturn_state {
      state.settle_turn().await?;
      self.reattach_live_input(state, input_fifo, midturn_run_id.as_deref(), &is_alive).await?;
    }
    let buffer_limit = charliebot_agents::transport::final_stdout::event_buffer_limit(
      &self.data_dir,
      subprocess_buffer_bytes(&self.cfg)?,
    );
    let serve_transport = self
      .backend_option
      .as_ref()
      .and_then(|option| self.features.hooks.serve_transport(&option.backend_type));
    let follow = ResumeFollow {
      translator,
      midturn_state,
      input_fifo,
      cursor_offset,
      is_alive,
      silence,
      buffer_limit,
      serve_transport,
    };
    let mut process = ResumeProcess {
      worker: self,
      sink: Arc::clone(&sink),
      follow: Some(follow),
      spawn: WorkerProcess::new(self, Arc::clone(&sink)),
    };
    // The dead process's rotated raw logs rebuild the refusal episode it died inside, so the first turn's first
    // decision matches the one the dead process would have made.
    let recovered = if self.refusal_supported {
      self
        .backend_option
        .as_ref()
        .map(|option| refusal_retry::recover(&self.data_dir, &option.model))
        .transpose()?
    } else {
      None
    };
    match self.backend_option.as_ref() {
      Some(option) if self.held_native_id.is_some() && self.improve_host().is_none() => {
        self.run_turns(&mut process, &sink, option, recovered).await?
      }
      _ => {
        if let Some(recovered) = recovered {
          *self.refusal.lock().await = RefusalRetry::recovered(
            recovered.state,
            recovered.pre_fork_session_id,
            recovered.refused_now.then_some(recovered.dead_refusal).flatten(),
            recovered.attempt_output,
          );
        }
        let launch = Launch {
          backend_kwargs: Map::new(),
          resume_id: None,
          prompt: None,
          account_label: None,
          login_record: None,
          private: None,
        };
        process.run(&launch, None, 0).await?;
      }
    }
    let last = self
      .last
      .lock()
      .expect("last process mutex is not poisoned")
      .take()
      .context("the resumed run ended without a process")?;
    let completion = recovery::raw_completion_time(&raw_path);
    self
      .emit_terminal_events(
        &sink,
        last.exit_code,
        &last.stderr_text,
        last.hang_diagnostics.as_ref(),
        last.cgroup_exit_report.as_deref(),
        completion,
      )
      .await?;
    tracing::info!(target: "charliebot_tasks", thread = %self.thread_id, exit_code = last.exit_code, "worker_resume_finished");
    Ok(last.exit_code)
  }

  /// Follows the resumed run's first process from the cursor to its exit, the watch seeing each event (`Worker.resume`'s
  /// follow). Returns the process's exit code and stderr tail, and records the process as the run's last.
  async fn follow_resumed(
    &self,
    sink: &Arc<RunSink>,
    follow: ResumeFollow,
    watch: Option<&mut dyn LaunchWatch>,
    account: Option<&str>,
  ) -> anyhow::Result<ProcessResult> {
    let raw_path = self.raw_log_path();
    let stderr_path = self.data_dir.join(STDERR_LOG_NAME);
    let cursor_path = self.data_dir.join(CURSOR_NAME);
    let ResumeFollow {
      translator,
      midturn_state,
      input_fifo,
      cursor_offset,
      is_alive,
      silence,
      buffer_limit,
      serve_transport,
    } = follow;
    let failure: Arc<Mutex<Option<anyhow::Error>>> = Arc::new(Mutex::new(None));
    // The watch and the fallback detector are shared by the follow's handler, which awaits each once per event.
    let watch = tokio::sync::Mutex::new(watch);
    let notices = Arc::new(tokio::sync::Mutex::new(self.fallback_detector()?));
    let reject_transport = serve_transport.clone();
    let mut translator = translator;
    let stopped_after_turn = Arc::new(AtomicBool::new(
      input_fifo && midturn_state.as_ref().is_some_and(|state| state.turn_status().is_some()),
    ));
    let handler_state = midturn_state.clone();
    let handler_stopped_after_turn = Arc::clone(&stopped_after_turn);
    let follow_stopped_after_turn = Arc::clone(&stopped_after_turn);
    let mut translate = move |raw| {
      if let Some(transport) = &reject_transport {
        transport.reject_event(&raw)?;
      }
      translator(raw)
    };
    let refusal_state = &self.refusal;
    let mut handle_follow_event = |event| {
      let sink = Arc::clone(sink);
      let failure = Arc::clone(&failure);
      let watch = &watch;
      let notices = Arc::clone(&notices);
      let handler_state = handler_state.clone();
      let handler_stopped_after_turn = Arc::clone(&handler_stopped_after_turn);
      async move {
        if let Some(state) = &handler_state {
          state.settle_turn().await.map_err(|error| std::io::Error::other(error.to_string()))?;
          if !state
            .delivery_event_is_committed(&event)
            .await
            .map_err(|error| std::io::Error::other(error.to_string()))?
          {
            return Ok(());
          }
        }
        // The followed process's refusal signals feed the same watch a spawned attempt's do; its errored result is
        // held back so the refusal decision, not the member-failure sort, records how the attempt ended.
        {
          let mut retry = refusal_state.lock().await;
          retry.observe(&event);
          if retry.supported() && refusal_retry::refusal_error_result(&event) {
            return Ok(());
          }
        }
        let mut watch = watch.lock().await;
        let mut notices = notices.lock().await;
        match handle_event(&sink, event, watch.as_deref_mut(), account, notices.as_deref_mut())
          .await
        {
          Ok(_) => {
            if input_fifo
              && handler_state.as_ref().is_some_and(|state| state.turn_status().is_some())
            {
              handler_stopped_after_turn.store(true, Ordering::Release);
            }
            Ok(())
          }
          Err(error) => {
            // A quota rejection is the run's ending, and its event is already in the events log: the follow
            // checkpoints the line and hands the error to the end handling.
            let ended = error.downcast_ref::<QuotaExhaustedError>().is_some();
            let message = format!("{error:#}");
            *failure.lock().expect("resume failure mutex is not poisoned") = Some(error);
            Err(if ended {
              std::io::Error::other(EventEndedRun)
            } else {
              std::io::Error::other(message)
            })
          }
        }
      }
    };
    let followed = follow::tail_follow_events_with_silence(
      &raw_path,
      &mut translate,
      &mut handle_follow_event,
      silence.clone(),
      {
        let alive = Arc::clone(&is_alive);
        move || alive() && !follow_stopped_after_turn.load(Ordering::Acquire)
      },
      Some(&cursor_path),
      cursor_offset,
      self.post_result_timeout,
      buffer_limit,
      follow::TAIL_POLL_INTERVAL,
    )
    .await;
    // A process that ended with no prompt response leaves its last text in the codec.
    if !is_alive()
      && let Some(state) = &midturn_state
    {
      for event in state.take_open_text() {
        handle_follow_event(event).await?;
      }
    }
    self.end_silent_resume(&silence, &*is_alive, true).await?;
    // The event's own error outranks the follow's wrapper of it, so a quota error keeps its type.
    let stored = failure.lock().expect("resume failure mutex is not poisoned").take();
    if let Some(error) = stored {
      return Err(error);
    }
    let follow_failed = match followed {
      Ok(_) => false,
      Err(error) if serve_transport.is_some() => {
        let message = format!("OpenCode backend failed: {error}");
        handle_event(sink, event_builders::make_error_event(&message), None, None, None).await?;
        let pid = self.thread.lock().expect("thread metadata mutex is not poisoned").pid;
        let pid = pid.context("a failed resumed run has no recorded pid")?;
        if is_alive() {
          kill::kill_owned_group_escalating(pid, &self.cfg.charliebot_home, || is_alive()).await;
        }
        true
      }
      Err(error) => return Err(error),
    };

    if let Some(outcome) = charliebot_agents::transport::final_stdout::read_outcome(&self.data_dir)?
      && let Some(error) = outcome.guard_error
    {
      return Err(GuardError(error).into());
    }

    let exit_code = if follow_failed {
      -1
    } else {
      let built = self.build_backend(None, false)?;
      let scanned = crate::midturn_delivery::translator_from_backend(
        built.backend.as_ref(),
        Some(&self.data_dir),
      )?;
      let (events, _, exit_code) = recovery::scan_result_exit(&raw_path, scanned)?;
      // The full log also holds the failure delivered before the re-attach, which the follow does not replay.
      for event in &events {
        sink.record_failure(event);
      }
      exit_code
    };
    // The follow ends with a live process only on the post-result timeout or an expected FIFO turn-end stop.
    let hang_diagnostics = if is_alive() {
      let pid = self.thread.lock().expect("thread metadata mutex is not poisoned").pid;
      let pid = pid.context("a live resumed run has no recorded pid")?;
      if stopped_after_turn.load(Ordering::Acquire) {
        kill::kill_owned_group_escalating(pid, &self.cfg.charliebot_home, || is_alive()).await;
        None
      } else {
        let diagnostics = capture_process_diagnostics(pid).await;
        kill::kill_owned_group_escalating(pid, &self.cfg.charliebot_home, || is_alive()).await;
        Some(diagnostics)
      }
    } else {
      None
    };
    let stderr_text = read_stderr_tail(&stderr_path).await?;
    *self.last.lock().expect("last process mutex is not poisoned") = Some(LastProcess {
      exit_code,
      stderr_text: stderr_text.clone(),
      hang_diagnostics,
      cgroup_exit_report: None,
    });
    Ok((exit_code, stderr_text))
  }

  /// Terminates the running process, if one runs (`Worker.terminate`).
  pub async fn terminate(&self) -> anyhow::Result<()> {
    let active = self.active.lock().expect("active runner mutex is not poisoned").clone();
    match active {
      Some(runner) => runner.terminate().await,
      None => Ok(()),
    }
  }

  /// Drops the running process's handle without a signal, for the shutdown let-go (`Worker.detach`).
  pub fn detach(&self) {
    let active = self.active.lock().expect("active runner mutex is not poisoned").clone();
    if let Some(runner) = active {
      runner.detach();
    }
  }

  fn raw_log_path(&self) -> PathBuf {
    self.data_dir.join(RAW_LOG_NAME)
  }

  fn open_sink(&self) -> anyhow::Result<Arc<RunSink>> {
    fs::create_dir_all(&self.data_dir)
      .with_context(|| format!("creating run directory {}", self.data_dir.display()))?;
    let mut sink = RunSink::open(
      &self.events_log,
      Arc::clone(&self.features.store),
      self.session_id.clone(),
      self.thread_id.clone(),
      self.on_session_event.clone(),
    )?;
    sink.wait_cooling = rate_wait::target(&self.features, &self.pool, &self.backend_option);
    Ok(Arc::new(sink))
  }

  /// The child environment overlay of every process: the launch's own variables, with the agent `gh` wrapper first
  /// on PATH and the stash-guard directory directly after it (`Worker.run`).
  fn process_env(&self) -> anyhow::Result<Env> {
    let base_env = self.features.services.agent_base.clone();
    let checkout = self.features.services.repo_root.clone();
    let guard_dir = checkout.path().join(GIT_STASH_GUARD_DIR);
    let gh_wrapper_dir = gh_wrapper::dir_under(checkout.path());
    let mut env = match &self.run_env {
      Some(build) => build()?,
      None => self.extra_env.clone(),
    };
    let inherited = env.get("PATH").or_else(|| base_env.values.get("PATH")).cloned();
    // The gh wrapper leads the agent PATH (agent_environment puts it there); the stash guard never displaces it.
    let mut entries: Vec<PathBuf> =
      inherited.map(|path| std::env::split_paths(&path).collect()).unwrap_or_default();
    if entries.first().is_none_or(|first| first != &gh_wrapper_dir) {
      entries.insert(0, gh_wrapper_dir);
    }
    entries.insert(1, guard_dir);
    let path = std::env::join_paths(&entries)
      .context("the worker PATH entries join with the path separator")?
      .into_string()
      .map_err(|_| anyhow::anyhow!("the worker PATH is not valid Unicode"))?;
    env.insert("PATH".to_string(), path);
    Ok(env)
  }

  fn thread_native_id(&self, lifecycle: &dyn BackendLifecycle) -> Option<String> {
    let thread = self.thread.lock().expect("thread metadata mutex is not poisoned");
    lifecycle.thread_native_id(&thread)
  }

  /// The launch context of the run: its events go to the events log and the session hook (`Worker._launch_context`).
  fn launch_context(
    &self,
    option: &BackendOption,
    lifecycle: &dyn BackendLifecycle,
    sink: &Arc<RunSink>,
  ) -> anyhow::Result<LaunchContext> {
    let session_meta = self
      .session_meta
      .clone()
      .context("a task run with a backend option needs its session metadata")?;
    let account_session_id =
      session_meta.lock().expect("the session metadata mutex is not poisoned").id.clone();
    let account_features = Arc::clone(&self.features);
    let base_env = agent_environment::spawn_base_environment(&self.features)?;
    let emit_sink = Arc::clone(sink);
    let context_sink = Arc::clone(sink);
    let record_account = Arc::new(move |label: String| {
      let features = Arc::clone(&account_features);
      let session_id = account_session_id.clone();
      Box::pin(async move {
        features.store.persist_account_label(&session_id, &label).await?;
        Ok(())
      }) as BoxFuture<'static, anyhow::Result<()>>
    });
    Ok(LaunchContext {
      cfg: Arc::clone(&self.cfg),
      option: option.clone(),
      session_meta,
      kind: LaunchKind::Task,
      run_kind: self.run_kind,
      cwd: self.working_dir.clone(),
      base_env: Arc::new(base_env.values.clone()),
      held_native_id: self.held_native_id.clone(),
      preassigned_native_id: self.thread_native_id(lifecycle),
      emit: Arc::new(move |event| {
        let sink = Arc::clone(&emit_sink);
        Box::pin(async move { sink.emit(event).await })
      }),
      record_account,
      context_state: Arc::new(move || {
        let tokens = context_sink.context_tokens();
        Box::pin(async move { Ok((tokens, None)) })
      }),
      running_turns: None,
      // The task thread is bound to its run (`worker_binding`, `execution/support.rs`), so the thread id is the run id.
      run_id: Some(self.thread_id.clone()),
      can_delegate: false,
      resumed: false,
    })
  }

  /// The improve launcher and host this worker's round starts through, when its task names an `improve_host`. The
  /// launcher is the one the served checkout ships.
  fn remote_launch(&self) -> anyhow::Result<Option<RemoteLaunch>> {
    let Some(host) = self.improve_host() else {
      return Ok(None);
    };
    let checkout = self.features.services.repo_root.clone();
    Ok(Some(RemoteLaunch { launcher: checkout.path().join(IMPROVE_LAUNCHER_PATH), host }))
  }

  /// The ssh alias of the improve host this run's process executes on, when its task names one.
  fn improve_host(&self) -> Option<String> {
    let meta = self.session_meta.as_ref()?;
    let meta = meta.lock().expect("the session metadata mutex is not poisoned");
    meta.improve_host().map(str::to_string)
  }

  /// The detector of the next process's events; a re-attached run may announce a fallback the dead process announced.
  fn fallback_detector(&self) -> anyhow::Result<Option<Box<dyn FallbackDetector>>> {
    let Some(option) = &self.backend_option else { return Ok(None) };
    Ok(self.features.hooks.lifecycle_for(&option.backend_type)?.fallback_detector(option))
  }

  /// The lifecycle of the run's backend option, when the run has one.
  fn lifecycle(&self) -> anyhow::Result<Option<Arc<dyn BackendLifecycle>>> {
    let Some(option) = &self.backend_option else { return Ok(None) };
    Ok(Some(self.features.hooks.lifecycle_for(&option.backend_type)?))
  }

  /// The backend of one process (`Worker._build_backend`). A launcher build fails loudly. A translate-only build falls
  /// back to the binary-free translate backend when the backend cannot be constructed.
  fn build_backend(&self, launch: Option<&Launch>, launcher: bool) -> anyhow::Result<BuiltBackend> {
    let registry = Arc::clone(&self.features.hooks);
    let base = LaunchArgs {
      extra_flags: Vec::new(),
      buffer_limit: Some(subprocess_buffer_bytes(&self.cfg)?),
      instructions_content: self.instructions_content.clone(),
      instructions_file: Some(self.data_dir.join(HARNESS_INSTRUCTIONS_NAME)),
      resume_session_id: None,
      log_dir: Some(self.data_dir.clone()),
      cgroup_session_id: Some(self.session_id.clone()),
      remote_launch: self.remote_launch()?,
      backend_kwargs: Map::new(),
      manager_turn: false,
    };
    if let Some(option) = &self.backend_option {
      let mut backend_kwargs =
        launch.map(|launch| launch.backend_kwargs.clone()).unwrap_or_default();
      let mut args = base.clone();
      let mut extra_flags = extra_flags_of(&backend_kwargs)?;
      backend_kwargs.remove(EXTRA_FLAGS_BACKEND_KWARG);
      if let Some(resume_id) =
        launch.and_then(|launch| launch.resume_id.as_deref()).filter(|id| !id.is_empty())
      {
        let (resume_flags, native_id) =
          self.features.hooks.resume_parts(&option.backend_type, resume_id)?;
        extra_flags = [resume_flags, extra_flags].concat();
        args.resume_session_id = native_id;
      }
      args.extra_flags = extra_flags;
      args.backend_kwargs = backend_kwargs;
      match backend_types::build_backend(Arc::clone(&registry), option, &self.cfg, args) {
        Ok(built) => return Ok(built),
        Err(error) if launcher => return Err(error),
        Err(error) => tracing::warn!(
          target: "charliebot_tasks",
          thread_id = %self.thread_id,
          backend = %option.id,
          backend_type = %option.backend_type,
          error = %error,
          "translate_backend_unresolved"
        ),
      }
    }
    backend_types::build_translate_fallback(registry, &self.cfg, base)
  }

  fn spawn_hook(&self) -> OnSpawnFn {
    let thread = Arc::clone(&self.thread);
    let on_spawned = self.on_spawned.clone();
    Arc::new(move |identity: ProcessIdentity| {
      let thread = Arc::clone(&thread);
      let on_spawned = on_spawned.clone();
      Box::pin(async move {
        let snapshot = {
          let mut thread = thread.lock().expect("thread metadata mutex is not poisoned");
          thread.pid = Some(identity.pid);
          thread.pid_start = identity.pid_start.clone();
          thread.clone()
        };
        tracing::info!(target: "charliebot_tasks", thread = %snapshot.id, pid = identity.pid, "worker_spawned");
        if let Some(on_spawned) = on_spawned {
          on_spawned(snapshot).await?;
        }
        Ok(())
      })
    })
  }

  /// Runs one planned process and streams its events through the sink until it exits (`Worker._run_process`).
  async fn run_process(
    &self,
    sink: &Arc<RunSink>,
    env: &Env,
    launch: &Launch,
    mut watch: Option<&mut (dyn LaunchWatch + '_)>,
    relays: usize,
  ) -> anyhow::Result<ProcessResult> {
    self.relays.store(relays, Ordering::Release);
    let built = self.build_backend(Some(launch), true)?;
    crate::midturn_delivery::bind_launched(built.backend.as_ref());
    let mut notices = self.fallback_detector()?;
    let runner = Arc::new(AgentRunner::new(&built.backend_type, built.backend, built.launch));
    tracing::info!(
      target: "charliebot_tasks",
      thread = %self.thread_id,
      cwd = %self.working_dir.display(),
      account = launch.account_label.as_deref(),
      relays,
      "worker_starting"
    );
    let turn_prompt = self.turn_prompt.lock().expect("turn prompt mutex is not poisoned").clone();
    let prompt =
      launch.prompt.clone().or(turn_prompt).unwrap_or_else(|| self.task_description.clone());
    let (on_event, mut receiver) =
      stream_event_channel("event consumer stopped", "event acknowledgement stopped");
    let base_env = agent_environment::spawn_base_environment(&self.features)?;
    let mut request = RunRequest::new(
      prompt,
      self.working_dir.clone(),
      base_env,
      SessionCgroupConfig::from_config(&self.cfg),
      Arc::clone(&self.features.hooks),
    );
    request.environment_overlay = env.clone();
    request.session_id = env.get(launch_loop::SESSION_ID_ENV).cloned();
    request.post_result_timeout = self.post_result_timeout;
    request.cleanup_timeout = self.cleanup_timeout;
    request.on_event = on_event;
    request.gate_child_until_on_spawn();
    request.spawn_lock = watch.as_deref().and_then(LaunchWatch::spawn_lock);
    request.refuse_start_after(self.features.services.startup_stop.clone());
    request.on_spawn = Some(self.spawn_hook());
    *self.active.lock().expect("active runner mutex is not poisoned") = Some(Arc::clone(&runner));

    let run_future = runner.run(request);
    tokio::pin!(run_future);
    let outcome = loop {
      tokio::select! {
        result = &mut run_future => {
          match result {
            Ok(outcome) => break outcome,
            Err(error) => {
              let error = if backend_retry::is_temporary_failure(&Value::Null, &error.to_string()) {
                let mut quota = QuotaExhaustedError::new(error.to_string(), None);
                quota.temporary = true;
                anyhow::Error::from(quota)
              } else {
                error
              };
              return Err(self.stop_after(&runner, error).await);
            }
          }
        }
        Some(stream_event) = receiver.recv() => {
          let StreamEvent { event, acknowledged } = stream_event;
          // A refusal's errored result is held back: persisting it would end the run as a quota or member
          // failure before the refusal decision at the attempt's end retries, falls back, or reports the refusal.
          let held = {
            let mut retry = self.refusal.lock().await;
            retry.observe(&event);
            retry.supported() && refusal_retry::refusal_error_result(&event)
          };
          if held {
            let _ = acknowledged.send(Ok(()));
            continue;
          }
          let result = async {
            let terminate_now = handle_event(
              sink,
              event,
              watch.as_deref_mut(),
              launch.account_label.as_deref(),
              notices.as_deref_mut(),
            )
            .await?;
            if terminate_now {
              runner.terminate().await?;
            }
            Ok::<(), anyhow::Error>(())
          }
          .await;
          let acknowledgement = result.as_ref().map(|_| ()).map_err(|error| format!("{error:#}"));
          // The send fails only when the runner's follow is gone, and the error below ends this process either way.
          let _ = acknowledged.send(acknowledgement);
          if let Err(mut error) = result {
            if let Some(quota) = error.downcast_mut::<QuotaExhaustedError>() {
              quota.record_stated_reset(runner.retry_after(&quota.message).await);
            }
            return Err(self.stop_after(&runner, error).await);
          }
        }
      }
    };
    self.clear_active();
    let exit_code = outcome.exit_code.unwrap_or(-1);
    let stderr_text = outcome.stderr_text.clone();
    *self.last.lock().expect("last process mutex is not poisoned") = Some(LastProcess {
      exit_code,
      stderr_text: stderr_text.clone(),
      hang_diagnostics: outcome.hang_diagnostics,
      cgroup_exit_report: outcome.cgroup_exit_report,
    });
    Ok((exit_code, stderr_text))
  }

  fn clear_active(&self) {
    *self.active.lock().expect("active runner mutex is not poisoned") = None;
  }

  /// Stops the process of a run that an error ends, and returns that error. A stop that fails replaces it, carrying the
  /// error as its context.
  async fn stop_after(&self, runner: &AgentRunner, error: anyhow::Error) -> anyhow::Error {
    self.clear_active();
    match runner.terminate().await {
      Ok(()) => error,
      Err(stop_error) => stop_error.context(format!("stopping the agent after: {error:#}")),
    }
  }

  /// Persists and broadcasts the synthesized events that close a run (`Worker._emit_terminal_events`).
  async fn emit_terminal_events(
    &self,
    sink: &RunSink,
    exit_code: i32,
    stderr_text: &str,
    hang_diagnostics: Option<&Value>,
    cgroup_report: Option<&str>,
    clamp_to: Option<OffsetDateTime>,
  ) -> anyhow::Result<()> {
    if let Some(diagnostics) = hang_diagnostics {
      let diag_path = self.data_dir.join(HANG_DIAGNOSTICS_NAME);
      let written = hang_diagnostics_json(diagnostics);
      match tokio::fs::write(&diag_path, written).await {
        Ok(()) => tracing::warn!(
          target: "charliebot_tasks",
          thread = %self.thread_id,
          path = %diag_path.display(),
          "worker_wrote_hang_diagnostics"
        ),
        Err(error) => tracing::error!(
          target: "charliebot_tasks",
          thread = %self.thread_id,
          error = %error,
          "worker_write_hang_diagnostics_failed"
        ),
      }
      let diag_event = json!({
        "type": ET::SYSTEM,
        "subtype": ET::HANG_DIAGNOSTICS,
        "diagnostics_path": diag_path.display().to_string(),
        (EXIT_CODE_FIELD): exit_code,
        "timestamp": clamp_ts(clamp_to),
      });
      sink.append_durable(&diag_event)?;
      sink.broadcast(diag_event).await?;
    }

    if !stderr_text.is_empty() {
      tracing::warn!(
        target: "charliebot_tasks",
        thread = %self.thread_id,
        stderr = %stderr_text.chars().take(STDERR_LOG_CHARS).collect::<String>(),
        "worker_stderr"
      );
    }
    let failure_message =
      if exit_code == 0 { None } else { runs::last_failure_message(&sink.failure_messages()) };
    if let Some(message) = failure_message {
      // The run's own failure text closes the log, so a stderr warning does not mask the cause.
      let failure_event =
        json!({"type": ET::ERROR, "content": message, "timestamp": clamp_ts(clamp_to)});
      sink.append_durable(&failure_event)?;
      sink.broadcast(failure_event).await?;
    } else if !stderr_text.is_empty() {
      let mut stderr_event = json!({
        "type": if exit_code == 0 { ET::SYSTEM } else { ET::ERROR },
        "content": stderr_text,
        "timestamp": clamp_ts(clamp_to),
      });
      if exit_code == 0 {
        stderr_event["subtype"] = json!("stderr");
      }
      sink.append_durable(&stderr_event)?;
      sink.broadcast(stderr_event).await?;
    }

    if let Some(report) = cgroup_report {
      // The session memory-cap or host-OOM attribution, on the failure channel the finalize path reads.
      let cap_event =
        json!({"type": ET::ERROR, "content": report, "timestamp": clamp_ts(clamp_to)});
      sink.append_durable(&cap_event)?;
      sink.broadcast(cap_event).await?;
      tracing::warn!(target: "charliebot_tasks", thread = %self.thread_id, report, "worker_cgroup_exit_report");
    }

    let final_event = json!({
      "type": if exit_code == 0 { ET::COMPLETE } else { ET::ERROR },
      "status": if exit_code == 0 { "success" } else { "failed" },
      (EXIT_CODE_FIELD): exit_code,
      "timestamp": clamp_ts(clamp_to),
    });
    sink.broadcast(final_event).await
  }
}

/// The process runner of a task run: each `run` plans one process, which streams through the run's sink.
struct WorkerProcess<'a> {
  worker: &'a Worker,
  sink: Arc<RunSink>,
  retries: RetryCounters,
}

impl<'a> WorkerProcess<'a> {
  fn new(worker: &'a Worker, sink: Arc<RunSink>) -> Self {
    Self { worker, sink, retries: Default::default() }
  }
}

impl RunProcess for WorkerProcess<'_> {
  fn run<'a>(
    &'a mut self,
    launch: &'a Launch,
    watch: Option<&'a mut dyn LaunchWatch>,
    relays: usize,
  ) -> BoxFuture<'a, anyhow::Result<ProcessResult>> {
    Box::pin(async move {
      let mut watch = watch;
      let mut launch = launch.clone();
      let mut env = self.worker.process_env()?;
      let lifecycle = self.worker.lifecycle()?;
      // Only this run's processes carry the refusal fallback switch; one-shots, lookups and idle compactions of
      // the same backend keep the CLI's own behavior.
      if self.worker.refusal_supported
        && let Some(lifecycle) = lifecycle.as_ref()
        && let Some((name, value)) = lifecycle.refusal_retry_env()
      {
        env.insert(name.to_string(), value.to_string());
      }
      // A fallback model decided before a relay or a re-attach keeps its `--model` flag on the fresh launch.
      self.worker.refusal.lock().await.apply_fallback_flag(&mut launch);
      // The prompt the run's own launch carries, before any refusal retry rewrites it.
      let base_prompt = launch
        .prompt
        .clone()
        .or_else(|| {
          self.worker.turn_prompt.lock().expect("turn prompt mutex is not poisoned").clone()
        })
        .unwrap_or_else(|| self.worker.task_description.clone());
      loop {
        // A refusal the last attempt ended on, live or recovered from the dead process's logs, decides the next
        // launch here: retry on the configured model, fork and rewrite, fall back by category, or end the run.
        {
          let mut retry = self.worker.refusal.lock().await;
          if retry.attempt_refused() {
            let Some(option) = self.worker.backend_option.as_ref() else {
              return Err(anyhow::anyhow!("a refusal retry without a backend option"));
            };
            let Some(lifecycle) = lifecycle.as_ref() else {
              return Err(anyhow::anyhow!("a refusal retry without a backend lifecycle"));
            };
            let session_id = launch
              .resume_id
              .clone()
              .or_else(|| {
                launch
                  .backend_kwargs
                  .get(CLAUDE_SESSION_ID_FIELD)
                  .and_then(Value::as_str)
                  .map(str::to_string)
              })
              .or_else(|| self.worker.thread_native_id(lifecycle.as_ref()))
              .or_else(|| self.worker.held_native_id.clone());
            let pending = retry
              .plan_next(
                lifecycle.as_ref(),
                &self.worker.cfg,
                option,
                &launch.backend_kwargs,
                session_id.as_deref(),
                &base_prompt,
              )
              .await?;
            match &pending {
              PendingLaunch::Terminal { message } => {
                return Err(anyhow::anyhow!(message.clone()));
              }
              PendingLaunch::Launch { resume_id, fresh, notice, model, .. } => {
                let progress_model = model.as_deref().unwrap_or(option.model.as_str());
                let event = retry.progress_event(notice, Some(progress_model));
                self.sink.persist_and_broadcast(event).await?;
                RefusalRetry::apply_pending(&mut launch, &pending);
                retry.apply_fallback_flag(&mut launch);
                retry.begin_attempt();
                if *fresh {
                  // The fork found no clean predecessor: the fresh conversation takes a new preassigned id, so
                  // the refused session's id never names it. The first retry already moved the preassigned id
                  // into `resume_id`, so the kwarg may be gone; the rotation needs one to replace.
                  launch
                    .backend_kwargs
                    .entry(CLAUDE_SESSION_ID_FIELD.to_string())
                    .or_insert_with(|| json!(uuid::Uuid::new_v4().to_string()));
                  backend_retry::rotate_preassigned_session_id(
                    &mut launch.backend_kwargs,
                    &self.worker.features,
                    Some(option.backend_type.as_str()),
                    &self.worker.thread,
                  )?;
                } else if let Some(resume_id) = resume_id {
                  let mut thread =
                    self.worker.thread.lock().expect("thread metadata mutex is not poisoned");
                  lifecycle.assign_thread_native_id(&mut thread, Some(resume_id.as_str()));
                }
              }
            }
          }
        }
        backend_retry::reset_worker_attempt(
          &self.sink.produced_output,
          &self.sink.failure_messages,
        );
        let result =
          self.worker.run_process(&self.sink, &env, &launch, watch.as_deref_mut(), relays).await;
        // The improve launcher marks its token-life exit before it starts the round. Match both the code and marker,
        // because a remote agent can exit with the same numeric code during an ordinary run.
        let result = match result {
          Ok((exit_code, stderr)) => {
            let is_remote_launch = is_improve_token_short_exit(exit_code, &stderr)
              && self.worker.remote_launch()?.is_some();
            match improve_token_short_failure(exit_code, &stderr, is_remote_launch) {
              Some(failure) => Err(failure.into()),
              None => Ok((exit_code, stderr)),
            }
          }
          other => other,
        };
        // A refused attempt's exit is not the run's end: the loop's top decides the retry, the fork, the
        // fallback, or the refusal's own report.
        if result.is_ok() {
          let mut retry = self.worker.refusal.lock().await;
          if retry.attempt_refused() {
            retry.note_attempt_output(self.sink.produced_output.load(Ordering::Acquire));
            continue;
          }
        }
        let Err(error) = result else { return result };
        let error = keyed_run_failure(error, self.worker.improve_host().is_some());
        let Some(quota) = error.downcast_ref::<QuotaExhaustedError>() else { return Err(error) };
        let w = self.worker;
        let opt = w.backend_option.as_ref().map(|o| (o.id.as_str(), o.backend_type.as_str()));
        let scope = (
          &w.cfg,
          &w.features,
          w.session_meta.as_deref(),
          &w.thread,
          w.run_kind == RunKind::Review,
          opt,
        );
        let inputs = (
          quota.temporary,
          quota.failure(),
          quota.retry_after.filter(|r| !r.waited_in_run).map(|r| r.after),
        );
        let state = (&self.sink.produced_output, &mut launch.backend_kwargs, &mut self.retries);
        if let Some((notice, delay)) =
          backend_retry::plan_worker_retry(inputs, scope, state).await?
        {
          if let Some(notice) = notice {
            self.sink.persist_and_broadcast(notice).await?;
          }
          tokio::time::sleep(delay).await;
          continue;
        }
        // Only a spent quota waits on its stated reset on this member; a refusal never retries where it was refused.
        if quota.failure() != MemberFailure::Quota {
          return Err(error);
        }
        let Some(retry) = quota.retry_after else { return Err(error) };
        let message = backend_retry::terminal_quota_message(self.retries.automatic, &quota.message);
        let mut quota = QuotaExhaustedError::new(message, quota.resets_at)
          .with_account_label(quota.account_label().map(str::to_string));
        quota.retry_after = Some(retry);
        return Err(quota.into());
      }
    })
  }
}

/// What the follow of a resumed run's first process needs: the translator that replays the delivered prefix, the cursor
/// where the follow starts, and the liveness and silence checks of that process.
struct ResumeFollow {
  translator: FreshTranslate,
  midturn_state: Option<Arc<DeliveryState>>,
  input_fifo: bool,
  cursor_offset: u64,
  is_alive: Arc<dyn Fn() -> bool + Send + Sync>,
  silence: Option<Arc<SilenceWatch>>,
  buffer_limit: usize,
  serve_transport: Option<Arc<dyn ServeTransport>>,
}

/// The process runner of a resumed run. Its first process is the one still running, which the follow reads to its exit
/// with the lifecycle's watch. Each relay after it spawns through the run's ordinary runner.
struct ResumeProcess<'a> {
  worker: &'a Worker,
  sink: Arc<RunSink>,
  follow: Option<ResumeFollow>,
  spawn: WorkerProcess<'a>,
}

impl RunProcess for ResumeProcess<'_> {
  fn run<'a>(
    &'a mut self,
    launch: &'a Launch,
    watch: Option<&'a mut dyn LaunchWatch>,
    relays: usize,
  ) -> BoxFuture<'a, anyhow::Result<ProcessResult>> {
    Box::pin(async move {
      match self.follow.take() {
        Some(follow) => {
          if watch.is_some() {
            tracing::info!(
              target: "charliebot_tasks",
              run_id = %self.worker.thread_id,
              account = launch.account_label.as_deref(),
              "account_watch_attached"
            );
          }
          let keyed = self.worker.improve_host().is_some();
          let result = self
            .worker
            .follow_resumed(&self.sink, follow, watch, launch.account_label.as_deref())
            .await;
          // The dead process's refusal decision is still owed: the spawn runner plans it on the recovered state
          // instead of reporting the recorded refusal outcome. The follow's watch is spent; the retry needs none.
          // The followed process's own output joins the dead scan's in the attempt's output flag.
          if result.is_ok() && self.worker.refusal.lock().await.attempt_refused() {
            self
              .worker
              .refusal
              .lock()
              .await
              .note_attempt_output(self.sink.produced_output.load(Ordering::Acquire));
            return self.spawn.run(launch, None, relays).await;
          }
          let Err(mut error) = result else { return result };
          if let Some(quota) = error.downcast_mut::<QuotaExhaustedError>() {
            let built = self.worker.build_resumed_backend()?;
            quota.record_stated_reset(built.backend.retry_after(&quota.message));
          }
          Err(keyed_run_failure(error, keyed))
        }
        None => self.spawn.run(launch, watch, relays).await,
      }
    })
  }
}

fn is_improve_token_short_exit(exit_code: i32, stderr: &str) -> bool {
  exit_code == IMPROVE_TOKEN_SHORT_EXIT
    && stderr.lines().any(|line| line.starts_with(IMPROVE_TOKEN_SHORT_MARKER))
}

fn improve_token_short_failure(
  exit_code: i32,
  stderr: &str,
  is_remote_launch: bool,
) -> Option<QuotaExhaustedError> {
  if is_remote_launch && is_improve_token_short_exit(exit_code, stderr) {
    Some(QuotaExhaustedError::with_failure(stderr, None, MemberFailure::TokenShort))
  } else {
    None
  }
}

/// A keyed run's access refusal is a token shortage. The round's token is forwarded once, so a refused token ends the
/// round on this member, and the pool's next member runs it with no member recorded out. A run with a login watch
/// decides its own refusal, so only a run without one, such as a reattached run, reaches this as an access refusal.
/// Unkeyed runs keep their refusal, and every other failure passes through unchanged.
fn keyed_run_failure(error: anyhow::Error, keyed: bool) -> anyhow::Error {
  let Some(quota) = error.downcast_ref::<QuotaExhaustedError>() else { return error };
  if keyed && quota.failure().is_refusal() {
    QuotaExhaustedError::with_failure(quota.message.clone(), None, MemberFailure::TokenShort).into()
  } else {
    error
  }
}

/// The events log of one run, held open for the whole run, and the broadcast channel of its thread.
struct RunSink {
  path: PathBuf,
  file: Mutex<File>,
  store: Arc<Store>,
  /// The session whose chat holds each live-input delivery, the fact the run's finish claim reads.
  session_id: String,
  channel: String,
  on_session_event: Option<SessionEventFn>,
  context_tokens: Mutex<Option<i64>>,
  failure_messages: Mutex<Vec<String>>,
  /// Whether the current attempt has produced output a rerun would repeat.
  produced_output: AtomicBool,
  wait_cooling: Option<Target>,
}

impl RunSink {
  fn open(
    path: &Path,
    store: Arc<Store>,
    session_id: String,
    channel: String,
    on_session_event: Option<SessionEventFn>,
  ) -> anyhow::Result<Self> {
    let file = OpenOptions::new()
      .create(true)
      .append(true)
      .open(path)
      .with_context(|| format!("opening events log {}", path.display()))?;
    Ok(Self {
      path: path.to_path_buf(),
      file: Mutex::new(file),
      store,
      session_id,
      channel,
      on_session_event,
      wait_cooling: None,
      context_tokens: Mutex::new(None),
      failure_messages: Mutex::new(Vec::new()),
      produced_output: AtomicBool::new(false),
    })
  }

  /// Records the structured failure message an event carries, if any.
  fn record_failure(&self, event: &Value) {
    if let Some(message) = runs::failure_message(event) {
      self.failure_messages.lock().expect("failure message mutex is not poisoned").push(message);
    }
  }

  fn failure_messages(&self) -> Vec<String> {
    self.failure_messages.lock().expect("failure message mutex is not poisoned").clone()
  }

  /// Appends one event line (`Worker._append_event_line`).
  fn append(&self, event: &Value) -> anyhow::Result<()> {
    let mut file = self.file.lock().expect("events log mutex is not poisoned");
    append_run_event(&mut file, &self.path, event)
  }

  /// Appends one event line and syncs its data before returning, as the durable chat append does.
  fn append_durable(&self, event: &Value) -> anyhow::Result<()> {
    self.append(event)?;
    let file = self.file.lock().expect("events log mutex is not poisoned");
    file.sync_data().with_context(|| format!("syncing events log {}", self.path.display()))
  }

  async fn broadcast(&self, event: Value) -> anyhow::Result<()> {
    self.store.broadcast(&self.channel, event).await?;
    Ok(())
  }

  /// Fills the event's timestamp, appends it and broadcasts it (`Worker._persist_and_broadcast`).
  async fn persist_and_broadcast(&self, mut event: Value) -> anyhow::Result<()> {
    fill_timestamp(&mut event);
    self.append(&event)?;
    self.broadcast(event).await
  }

  /// The lifecycle's `emit`: persist and broadcast the event, then hand it to the session hook.
  async fn emit(&self, mut event: Value) -> anyhow::Result<()> {
    fill_timestamp(&mut event);
    self.persist_and_broadcast(event.clone()).await?;
    if let Some(hook) = &self.on_session_event {
      hook(event).await?;
    }
    Ok(())
  }

  fn context_tokens(&self) -> Option<i64> {
    *self.context_tokens.lock().expect("context tokens mutex is not poisoned")
  }
}

fn append_run_event(file: &mut File, path: &Path, event: &Value) -> anyhow::Result<()> {
  append_run_event_with_context(file, path, event, "appending to events log")
}

pub(crate) fn append_run_event_to_path(path: &Path, event: &Value) -> anyhow::Result<()> {
  let mut file = OpenOptions::new()
    .create(true)
    .append(true)
    .open(path)
    .with_context(|| format!("opening {}", path.display()))?;
  append_run_event_with_context(&mut file, path, event, "writing")?;
  file.flush().with_context(|| format!("flushing {}", path.display()))
}

fn append_run_event_with_context(
  file: &mut File,
  path: &Path,
  event: &Value,
  write_context: &str,
) -> anyhow::Result<()> {
  if run_logs::is_thinking_tokens_event(event) {
    return Ok(());
  }
  file.write_all(&event_line(event)).with_context(|| format!("{write_context} {}", path.display()))
}

/// Processes one event of a run's process. The watch folds the event, a quota or rate-limit rejection ends the run,
/// and the event is persisted, broadcast and followed by its compaction events. `notices` is the running process's
/// fallback detector. Returns whether the watch asks the process to stop now (`Worker._process_event`).
async fn handle_event(
  sink: &RunSink,
  mut event: Value,
  watch: Option<&mut (dyn LaunchWatch + '_)>,
  account: Option<&str>,
  notices: Option<&mut (dyn FallbackDetector + '_)>,
) -> anyhow::Result<bool> {
  let event_type = event.get("type").and_then(Value::as_str).unwrap_or_default().to_string();
  sink.record_failure(&event);
  if let Some((features, pool, backend_id)) = &sink.wait_cooling {
    rate_wait::cool(features, pool, &sink.session_id, backend_id, &event).await?;
  }
  backend_retry::record_output_if_any(&sink.produced_output, &event);
  // The run-start adoption signal carries no renderable content, so it is persisted and not broadcast.
  if event_type == ET::SESSION_ATTACHED {
    fill_timestamp(&mut event);
    sink.append(&event)?;
    return Ok(false);
  }
  let (message, content) = if event_type == ET::ERROR {
    (lowered_text(event.get("message")), lowered_text(event.get("content")))
  } else {
    (String::new(), String::new())
  };

  fill_timestamp(&mut event);
  let watched = watch.is_some();
  let relay_decided = watch.as_deref().is_some_and(LaunchWatch::decided_relay);
  let terminate_now = match watch {
    Some(watch) => watch.observe(&event),
    None => false,
  };

  if event_type == ET::RATE_LIMIT_EVENT {
    let info = event.get(ET::RATE_LIMIT_INFO).cloned().unwrap_or(Value::Null);
    if info.get(ET::RATE_LIMIT_STATUS).and_then(Value::as_str)
      == Some(ET::RATE_LIMIT_STATUS_REJECTED)
    {
      let rate_type = info.get(ET::RATE_LIMIT_TYPE).and_then(Value::as_str).unwrap_or("unknown");
      let resets_at_epoch = info.get(ET::RATE_LIMIT_RESETS_AT);
      let resets_at = resets_at_of(resets_at_epoch)?;
      let epoch_text = text_repr::value_str(resets_at_epoch.unwrap_or(&Value::Null));
      tracing::warn!(
        target: "charliebot_tasks",
        thread = %sink.channel,
        rate_type,
        resets_at = %epoch_text,
        account,
        "worker_rate_limited"
      );
      if !watched {
        sink.append(&event)?;
        let message = format!("Rate limited ({rate_type}), resets at {epoch_text}");
        return Err(
          QuotaExhaustedError::new(message, resets_at)
            .with_account_label(account.map(str::to_string))
            .into(),
        );
      }
    }
  }

  if event_type == ET::ASSISTANT
    && let Some(usage) = event.pointer(ET::MESSAGE_USAGE_POINTER).and_then(Value::as_object)
  {
    let tokens = prompt_token_sum(usage);
    if tokens > 0 {
      *sink.context_tokens.lock().expect("context tokens mutex is not poisoned") = Some(tokens);
    }
  }

  if event_type == ET::ERROR
    && QUOTA_ERROR_PATTERNS
      .iter()
      .any(|pattern| message.contains(pattern) || content.contains(pattern))
  {
    sink.append(&event)?;
    let text = event.get("message").and_then(Value::as_str).unwrap_or(QUOTA_MESSAGE_FALLBACK);
    return Err(
      QuotaExhaustedError::new(text, None).with_account_label(account.map(str::to_string)).into(),
    );
  }

  if event_type == ET::ERROR && backend_retry::is_temporary_failure(&event, &message) {
    sink.append(&event)?;
    let text = event.get("message").and_then(Value::as_str).unwrap_or(TEMPORARY_MESSAGE_FALLBACK);
    let mut err = QuotaExhaustedError::new(text, None);
    err.temporary = true;
    return Err(err.into());
  }

  // A refused model access ends the run as a member failure. The quota patterns ran first, so a quota text keeps its
  // verdict; the refusal's own text becomes the row's detail. A login watch owns the refusal of its login: it relays
  // the turn to the next login when the process exits, so a watched run does not end here.
  if event_type == ET::ERROR
    && !watched
    && (backend_pool::is_access_refused_error(&message)
      || backend_pool::is_access_refused_error(&content))
  {
    sink.append(&event)?;
    let text = text_repr::value_str(
      event.get("message").or_else(|| event.get("content")).unwrap_or(&Value::Null),
    );
    let text = if text.is_empty() { REFUSED_MESSAGE_FALLBACK.to_string() } else { text };
    return Err(
      QuotaExhaustedError::refused(text).with_account_label(account.map(str::to_string)).into(),
    );
  }

  // Only an errored Claude Code result is classified here, by the shared member-failure sort. A temporary failure
  // keeps today's quota-class failover. A spent quota or a refusal ends the run as its own class, and anything else
  // is an ordinary error event that falls through.
  if event_type == ET::RESULT && event.get(ET::IS_ERROR) == Some(&Value::Bool(true)) {
    let text = text_repr::value_str(
      event.get("result").context("an errored result carries its result text")?,
    );
    let failure = if backend_pool::is_temporary_unavailable_result(&event) {
      MemberFailure::Quota
    } else {
      backend_pool::classify_member_failure(&text, None)
    };
    // A watch that already decided to move the run owns the errored result too: a rejected login's 429 result is the
    // same quota the watch relays past, so the run continues on another login instead of ending here.
    let owned_by_watch = watched && (failure.is_refusal() || relay_decided);
    if failure != MemberFailure::Other && !owned_by_watch {
      sink.append(&event)?;
      let account_label = (!backend_pool::is_temporary_unavailable_result(&event))
        .then(|| account.map(str::to_string))
        .flatten();
      let mut err = QuotaExhaustedError::with_failure(text.clone(), None, failure)
        .with_account_label(account_label);
      err.temporary = backend_retry::is_temporary_failure(&event, &text);
      return Err(err.into());
    }
  }

  if let Some(notice) = notices.and_then(|detector| detector.observe(&event)) {
    sink.persist_and_broadcast(notice).await?;
  }
  sink.persist_input_delivery(&event_type, &event).await?;
  sink.append(&event)?;
  sink.broadcast(event.clone()).await?;
  handle_compaction_events(sink, &event).await?;
  if terminate_now {
    tracing::warn!(
      target: "charliebot_tasks",
      thread = %sink.channel,
      account,
      "worker_account_relay_safe_point"
    );
  }
  Ok(terminate_now)
}

/// Synthesizes the context event that a compaction notice of the process implies, and persists it.
async fn handle_compaction_events(sink: &RunSink, event: &Value) -> anyhow::Result<()> {
  if event.get("type").and_then(Value::as_str) != Some(ET::SYSTEM) {
    return Ok(());
  }
  match event.get("subtype").and_then(Value::as_str) {
    Some(ET::COMPACT_BOUNDARY) => {
      let metadata = event.get(ET::COMPACT_METADATA).cloned().unwrap_or_else(|| json!({}));
      let trigger =
        metadata.get("trigger").and_then(Value::as_str).unwrap_or("unknown").to_string();
      tracing::info!(
        target: "charliebot_tasks",
        thread = %sink.channel,
        trigger = %trigger,
        pre_tokens = ?metadata.get(ET::COMPACT_PRE_TOKENS),
        post_tokens = ?metadata.get(ET::COMPACT_POST_TOKENS),
        "{}",
        ET::CC_CONTEXT_COMPACTED_EVENT
      );
      sink
        .persist_and_broadcast(event_builders::make_context_compacted_event(
          &trigger,
          Some(metadata),
          None,
        ))
        .await
    }
    Some("status") if event.get(ET::COMPACT_RESULT).and_then(Value::as_str) == Some("failed") => {
      let error = event.get(ET::COMPACT_ERROR).and_then(Value::as_str);
      tracing::info!(
        target: "charliebot_tasks",
        thread = %sink.channel,
        error = ?error,
        "{}",
        ET::CC_CONTEXT_COMPACT_FAILED_EVENT
      );
      sink
        .persist_and_broadcast(event_builders::make_context_compact_failed_event(error, None, None))
        .await
    }
    _ => Ok(()),
  }
}

/// Input, cache-creation and cache-read tokens of a Claude Code usage block (`session_usage._prompt_token_sum`).
fn prompt_token_sum(usage: &Map<String, Value>) -> i64 {
  [ET::USAGE_INPUT_TOKENS, ET::USAGE_CACHE_CREATION_INPUT_TOKENS, ET::USAGE_CACHE_READ_INPUT_TOKENS]
    .iter()
    .map(|key| usage.get(*key).and_then(Value::as_i64).unwrap_or(0))
    .sum()
}

/// The lowercase text of an event field, for the quota pattern check; empty when the field is absent.
fn lowered_text(value: Option<&Value>) -> String {
  value.map(text_repr::value_str).unwrap_or_default().to_lowercase()
}

/// The reset moment of a rate-limit rejection: a number of Unix seconds, `None` for anything else.
fn resets_at_of(epoch: Option<&Value>) -> anyhow::Result<Option<OffsetDateTime>> {
  let Some(seconds) = epoch.and_then(Value::as_f64) else { return Ok(None) };
  let moment = OffsetDateTime::from_unix_timestamp_nanos((seconds * 1e9).round() as i128)
    .with_context(|| format!("rate-limit reset {seconds} is outside the calendar"))?;
  Ok(Some(moment))
}

/// Sets the event's timestamp when it has none (`Worker._process_event`).
fn fill_timestamp(event: &mut Value) {
  let missing = match event.get("timestamp") {
    None | Some(Value::Null) => true,
    Some(Value::String(text)) => text.is_empty(),
    Some(_) => false,
  };
  if missing && let Some(object) = event.as_object_mut() {
    object.insert("timestamp".to_string(), json!(timefmt::utc_now_iso()));
  }
}

/// The timestamp of a synthesized event: now, capped at the run's end so every event stays at or before the raw log's
/// final mtime.
fn clamp_ts(clamp_to: Option<OffsetDateTime>) -> String {
  let now = OffsetDateTime::now_utc();
  match clamp_to {
    Some(clamp_to) if clamp_to < now => timefmt::iso_from_system_time(SystemTime::from(clamp_to)),
    _ => timefmt::iso_from_system_time(SystemTime::from(now)),
  }
}

/// The JSON the hang diagnostics are written as: two-space indentation, non-ASCII escaped.
fn hang_diagnostics_json(diagnostics: &Value) -> String {
  let style = JsonStyle {
    ensure_ascii: true,
    sort_keys: false,
    item_separator: ",",
    key_separator: ": ",
    indent: Some(2),
  };
  text_repr::json_dumps(diagnostics, &style)
}

#[cfg(feature = "test-hooks")]
impl Worker {
  /// Builds the backend of one process, as a run's launch does (`Worker._build_backend`).
  pub fn build_process_backend_for_test(
    &self,
    launch: Option<&Launch>,
    launcher: bool,
  ) -> anyhow::Result<BuiltBackend> {
    self.build_backend(launch, launcher)
  }

  /// Persists and broadcasts one event of a run's process (`Worker._process_event`). Returns whether the watch asks the
  /// process to stop now.
  pub async fn process_event_for_test(
    &self,
    event: Value,
    watch: Option<&mut dyn LaunchWatch>,
  ) -> anyhow::Result<bool> {
    let sink = self.open_sink()?;
    handle_event(&sink, event, watch, None, None).await
  }
}

#[cfg(test)]
mod run_log_tests {
  use super::*;

  #[test]
  fn run_event_writer_omits_only_thinking_token_events() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("events.jsonl");
    let mut file = File::create(&path).unwrap();
    let thinking = json!({"type": "system", "subtype": "thinking_tokens", "estimated_tokens": 1});
    let assistant = json!({"type": "assistant", "subtype": "thinking_tokens"});
    let other_system = json!({"type": "system", "subtype": "compact_boundary"});

    append_run_event(&mut file, &path, &thinking).unwrap();
    append_run_event(&mut file, &path, &assistant).unwrap();
    append_run_event(&mut file, &path, &other_system).unwrap();

    let mut expected = event_line(&assistant);
    expected.extend(event_line(&other_system));
    assert_eq!(fs::read(path).unwrap(), expected);
    assert_eq!(
      thinking["subtype"], "thinking_tokens",
      "the stored-line filter does not mutate forwarded events"
    );
  }
}

#[cfg(test)]
mod improve_exit_tests {
  use super::*;

  #[test]
  fn a_marked_exit_eight_on_a_remote_launch_maps_to_token_short() {
    let stderr = "improve launch: token-short: access token life is short";
    let failure = improve_token_short_failure(8, stderr, true)
      .expect("the launcher refusal maps to a member failure");

    assert_eq!(failure.failure(), MemberFailure::TokenShort);
    assert_eq!(failure.resets_at, None);
    assert_eq!(failure.to_string(), stderr);
  }

  #[test]
  fn an_unmarked_exit_eight_or_a_local_exit_does_not_map_to_token_short() {
    assert!(improve_token_short_failure(8, "agent finished with exit code 8", true).is_none());
    assert!(
      improve_token_short_failure(8, "improve launch: token-short: short", false).is_none(),
      "a local agent does not use the improve launcher's exit contract"
    );
    assert!(
      improve_token_short_failure(1, "improve launch: token-short: short", true).is_none(),
      "the stderr marker cannot override another exit code"
    );
  }

  #[test]
  fn a_keyed_access_refusal_is_a_token_shortage_and_the_other_classes_keep_theirs() {
    let text = "Failed to authenticate: OAuth token revoked.";
    let failure_of = |error: anyhow::Error| {
      let quota =
        error.downcast_ref::<QuotaExhaustedError>().expect("the run ends in a member failure");
      (quota.failure(), quota.resets_at, quota.to_string())
    };

    let keyed = keyed_run_failure(QuotaExhaustedError::refused(text).into(), true);
    assert_eq!(failure_of(keyed), (MemberFailure::TokenShort, None, text.to_string()));
    let unkeyed = keyed_run_failure(QuotaExhaustedError::refused(text).into(), false);
    assert_eq!(failure_of(unkeyed).0, MemberFailure::AccessRefused);
    let quota = keyed_run_failure(QuotaExhaustedError::new("quota spent", None).into(), true);
    assert_eq!(
      failure_of(quota).0,
      MemberFailure::Quota,
      "a keyed spent quota keeps its quota class"
    );
  }
}

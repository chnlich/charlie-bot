//! Manager turn process execution and recovery.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow};
use charliebot_agents::agent_environment;
use charliebot_agents::backend_types;
use charliebot_agents::launch_loop::{self, ProcessResult, RunProcess};
use charliebot_agents::model_pool::unresolved;
use charliebot_agents::runner::{AgentRunner, RunRequest};
use charliebot_agents::start_gate::StartRefusedByStop;
use charliebot_agents::transport::cgroup::SessionCgroupConfig;
use charliebot_agents::transport::{cursor, follow, identity, recovery};
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::event_types;
use charliebot_services::backend::{
  ContextStateFn as TurnContextStateFn, EXTRA_FLAGS_BACKEND_KWARG, Env, FallbackDetector, Launch,
  LaunchArgs, LaunchContext, LaunchKind, LaunchRefused, LaunchWatch, MemberFailure,
};
use charliebot_services::hooks::FeatureContext;
use charliebot_store::StoreError;
use charliebot_store::metadata::{NATIVE_BACKEND, SessionMetadata, TaskProfile, UtcDateTime};
use charliebot_store::run_records::{CURSOR_NAME, RunKind, STDERR_LOG_NAME};
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};
use time::OffsetDateTime;

use crate::backend_retry;
use crate::backend_retry::TurnAttemptRetry;
use crate::completion::RUN_NOT_RERUN_CLOSING;
use crate::launch_stop::is_stopped_stdin_write;
use crate::master_state::{ContextStateFn, RunTracking, SessionCallbacks, WorkItem};
use crate::midturn_delivery::FreshTranslate;
use crate::native_session;
use crate::rate_wait;
use crate::refusal_retry::{self, PendingLaunch, RefusalRetry};
use crate::refused_turn;
use crate::run_error;
use crate::run_support::{
  extra_flags_of, read_stderr_tail, route_resume_session, stream_event_channel,
  subprocess_buffer_bytes,
};
use live_record::LiveRecord;
use stop_return::hold_back_run;
pub(crate) use stop_return::{TurnCancelled, TurnLetGo, is_stop_return};

mod live_record;
mod stop_return;
mod turn_launch;
mod watchdog;
use crate::spawner_backends;

const NOTICE: &str = "[The model wrote no answer text; its thinking follows.]";
const POST_RESULT_TIMEOUT: Duration = Duration::from_secs(90);

/// The finish-extras key saying an Auto session's manager turn ended on a quota error.
pub const FINISH_QUOTA_EXHAUSTED: &str = event_types::QUOTA_EXHAUSTED;
/// The finish-extras key carrying the manager turn's error text for an Auto session.
pub const FINISH_ERROR_MESSAGE: &str = "error_message";
/// The finish-extras key carrying the reset a retryable quota error stated, for an Auto session.
pub const FINISH_QUOTA_RESETS_AT: &str = "quota_resets_at";
/// The finish-extras key carrying the availability reason the shared classification recorded, for an Auto session.
pub const FINISH_FAILURE_REASON: &str = "failure_reason";
/// Set to true when the member failure is a policy refusal. Its availability reason is also an access refusal's, and the
/// finish recorder must not run these inputs again on a backend that refused them on policy.
pub const FINISH_POLICY_REFUSED: &str = "policy_refused";
/// The finish-extras key carrying the account that refused the manager turn.
pub const FINISH_FAILURE_ACCOUNT_LABEL: &str = "failure_account_label";

/// The log event a recovered manager turn logs when it resumes a session's recorded Claude Code run. The
/// release-switch script tests' fake server emits the same line, so both read the name here.
pub const MASTER_CC_RESUMING_EVENT: &str = "master_cc_resuming";

/// The per-round result consumed by the session queue.
pub(crate) struct MasterRunOutcome {
  pub cc_session_id: Option<String>,
  pub exit_code: i32,
  pub error_msg: Option<String>,
  pub finish_extras: Map<String, Value>,
  pub cancelled: bool,
  /// The cancellation was a covered let-go: the process keeps running in its detached transport.
  pub let_go: bool,
}

struct RunTimingTracker {
  session_id: String,
  backend_type: String,
  model: Option<String>,
  started: Instant,
  spawned: Option<Instant>,
  first_event: Option<Instant>,
  first_assistant: Option<Instant>,
  thinking_text: Vec<String>,
  saw_result: bool,
  saw_zero_usage: bool,
  saw_assistant_text: bool,
  saw_thinking: bool,
  saw_tool_use: bool,
  saw_manual_compact: bool,
}

impl RunTimingTracker {
  fn new(session_id: &str, backend_type: &str, model: Option<&str>) -> Self {
    Self {
      session_id: session_id.to_string(),
      backend_type: backend_type.to_string(),
      model: model.map(str::to_string),
      started: Instant::now(),
      spawned: None,
      first_event: None,
      first_assistant: None,
      thinking_text: Vec::new(),
      saw_result: false,
      saw_zero_usage: false,
      saw_assistant_text: false,
      saw_thinking: false,
      saw_tool_use: false,
      saw_manual_compact: false,
    }
  }

  fn on_spawn(&mut self, pid: u32) {
    self.spawned = Some(Instant::now());
    tracing::info!(
      target: "charliebot_tasks",
      session = %self.session_id,
      pid,
      backend = %self.backend_type,
      model = self.model.as_deref(),
      "master_cc_spawned"
    );
  }

  fn on_event(&mut self, event: &Value) {
    let now = Instant::now();
    if self.first_event.is_none() {
      self.first_event = Some(now);
      let reference = self.spawned.unwrap_or(self.started);
      let millis = elapsed_ms(reference, now);
      tracing::info!(
        target: "charliebot_tasks",
        session = %self.session_id,
        event_type = event.get("type").and_then(|value| value.as_str()),
        spawn_to_first_event_ms = millis,
        "master_cc_first_event"
      );
      if millis > 10_000 {
        tracing::warn!(target: "charliebot_tasks", session = %self.session_id, spawn_to_first_event_ms = millis, "master_cc_slow_first_event");
      }
    }

    if event.get("type").and_then(Value::as_str) == Some(event_types::RESULT) {
      self.saw_result = true;
      if let Some(usage) = event.get("usage").and_then(Value::as_object) {
        self.saw_zero_usage = [
          event_types::USAGE_INPUT_TOKENS,
          event_types::USAGE_OUTPUT_TOKENS,
          event_types::USAGE_CACHE_READ_INPUT_TOKENS,
          event_types::USAGE_CACHE_CREATION_INPUT_TOKENS,
        ]
        .iter()
        .all(|key| usage.get(*key).is_none_or(is_zero));
      }
    }
    self.saw_manual_compact |= is_manual_compact_boundary(event);
    if event.get("type").and_then(Value::as_str) == Some(event_types::TOOL_USE) {
      self.saw_tool_use = true;
    }
    if event.get("type").and_then(Value::as_str) == Some(event_types::THINKING)
      && let Some(content) =
        event.get("content").and_then(Value::as_str).filter(|value| !value.is_empty())
    {
      self.thinking_text.push(content.to_string());
      self.saw_thinking = true;
    }
    if self.saw_assistant_text {
      return;
    }
    let Some(blocks) =
      event.pointer(event_types::MESSAGE_CONTENT_POINTER).and_then(Value::as_array)
    else {
      return;
    };
    if event.get("type").and_then(Value::as_str) != Some(event_types::ASSISTANT) {
      return;
    }
    for block in blocks {
      if block.get("type").and_then(Value::as_str) == Some("thinking")
        && let Some(text) =
          block.get("thinking").and_then(Value::as_str).filter(|value| !value.is_empty())
      {
        self.thinking_text.push(text.to_string());
        self.saw_thinking = true;
      }
      if block.get("type").and_then(Value::as_str) == Some(event_types::TOOL_USE) {
        self.saw_tool_use = true;
      }
      if block.get("type").and_then(Value::as_str) == Some("text")
        && block.get("text").and_then(Value::as_str).is_some_and(|value| !value.is_empty())
      {
        self.saw_assistant_text = true;
        self.first_assistant = Some(Instant::now());
        tracing::info!(
          target: "charliebot_tasks",
          session = %self.session_id,
          first_assistant_ms = elapsed_ms(self.started, self.first_assistant.expect("assistant time was recorded")),
          "master_cc_first_assistant_text"
        );
        break;
      }
    }
  }

  fn zero_output_guard(&self) -> bool {
    self.saw_result
      && self.saw_zero_usage
      && !self.saw_assistant_text
      && !self.saw_thinking
      && !self.saw_tool_use
      && !self.saw_manual_compact
  }

  fn finish_extras(&self) -> Map<String, Value> {
    let total_ms = elapsed_ms(self.started, Instant::now());
    let mut extras = Map::from_iter([
      ("backend".to_string(), json!(self.backend_type)),
      ("model".to_string(), json!(self.model)),
      ("total_ms".to_string(), json!(total_ms)),
    ]);
    if self.zero_output_guard() {
      extras.insert("zero_output".to_string(), json!(true));
    }
    if let Some(first_event) = self.first_event {
      extras.insert(
        "spawn_to_first_event_ms".to_string(),
        json!(elapsed_ms(self.spawned.unwrap_or(self.started), first_event)),
      );
    }
    if let Some(first_assistant) = self.first_assistant {
      extras
        .insert("first_assistant_ms".to_string(), json!(elapsed_ms(self.started, first_assistant)));
    }
    if total_ms > 120_000 {
      tracing::warn!(target: "charliebot_tasks", session = %self.session_id, total_ms, "master_cc_slow_total");
    }
    extras
  }

  fn reset_attempt(&mut self) {
    let mut fresh = Self::new(&self.session_id, &self.backend_type, self.model.as_deref());
    (fresh.started, fresh.spawned, fresh.first_event) =
      (self.started, self.spawned, self.first_event);
    *self = fresh;
  }

  fn salvage_thinking_text(&self) -> Option<String> {
    if self.saw_result && !self.saw_assistant_text {
      let thinking = self.thinking_text.concat();
      if !thinking.trim().is_empty() {
        return Some(thinking);
      }
    }
    None
  }
}

fn elapsed_ms(start: Instant, end: Instant) -> u128 {
  end.saturating_duration_since(start).as_millis()
}

fn is_zero(value: &Value) -> bool {
  value.as_f64().is_some_and(|number| number == 0.0)
}

fn is_manual_compact_boundary(event: &Value) -> bool {
  event.get("type").and_then(Value::as_str) == Some(event_types::SYSTEM)
    && event.get("subtype").and_then(Value::as_str) == Some(event_types::COMPACT_BOUNDARY)
    && event.pointer("/compact_metadata/trigger").and_then(Value::as_str) == Some("manual")
}

async fn salvage_silent_turn(
  tracker: &Arc<Mutex<RunTimingTracker>>,
  error_msg: Option<&str>,
  callbacks: &SessionCallbacks,
  session_id: &str,
) -> anyhow::Result<()> {
  if error_msg.is_some() {
    return Ok(());
  }
  let thinking = tracker.lock().expect("run timing mutex is not poisoned").salvage_thinking_text();
  let Some(thinking) = thinking else { return Ok(()) };
  (callbacks.persist_and_broadcast)(
    session_id.to_string(),
    charliebot_agents::event_builders::make_text_event(&format!("{NOTICE}\n\n{thinking}")),
  )
  .await?;
  tracing::info!(target: "charliebot_tasks", session = session_id, "master_cc_silent_turn_salvaged");
  Ok(())
}

fn build_extra_flags(
  features: &FeatureContext,
  option: &BackendOption,
  launch: &Launch,
  item: &WorkItem,
) -> anyhow::Result<(Vec<String>, Option<String>)> {
  let (mut flags, resume_id) = route_resume_session(features, option, launch.resume_id.as_deref())?;
  flags.extend(extra_flags_of(&launch.backend_kwargs)?);
  if let Some(extra_flags) = &item.extra_claude_flags {
    flags.extend(extra_flags.iter().cloned());
  }
  Ok((flags, resume_id))
}

fn build_master_env(item: &WorkItem) -> Env {
  let mut env = Env::new();
  agent_environment::confine_git_to_home(&mut env, &item.cfg);
  if let Some(extra) = &item.extra_env {
    env.extend(extra.iter().map(|(key, value)| (key.clone(), value.clone())));
  }
  env
}

async fn handle_event(
  features: &FeatureContext,
  callbacks: &SessionCallbacks,
  session_id: &str,
  event: Value,
  cc_session_id: &mut Option<String>,
  backend_id: &str,
) -> anyhow::Result<()> {
  if cc_session_id.is_none()
    && let Some(session_id) =
      event.get("session_id").and_then(Value::as_str).filter(|id| !id.is_empty())
  {
    *cc_session_id = Some(session_id.to_string());
  }
  rate_wait::cool(features, &callbacks.pool, session_id, backend_id, &event).await?;
  (callbacks.persist_and_broadcast)(session_id.to_string(), event.clone()).await?;
  features.store.handle_compaction_event(session_id, &event).await?;
  Ok(())
}

fn agent_error_event(message: &str, quota_exhausted: Option<bool>) -> Value {
  let mut event = Map::from_iter([
    ("type".to_string(), json!(event_types::ASSISTANT_ERROR)),
    ("content".to_string(), json!(format!("Agent error: {message}"))),
  ]);
  if let Some(quota_exhausted) = quota_exhausted {
    event.insert(event_types::QUOTA_EXHAUSTED.to_string(), json!(quota_exhausted));
  }
  Value::Object(event)
}

async fn report_turn_error_and_salvage(
  tracker: &Arc<Mutex<RunTimingTracker>>,
  item: &WorkItem,
  error_msg: Option<&str>,
  quota_exhausted: Option<bool>,
) -> anyhow::Result<()> {
  let metadata = item.session_metadata();
  if let Some(message) = error_msg {
    (item.callbacks.persist_and_broadcast)(
      metadata.id.clone(),
      agent_error_event(message, quota_exhausted),
    )
    .await?;
  }
  salvage_silent_turn(tracker, error_msg, &item.callbacks, &metadata.id).await
}

/// Tell a child manager's parent that the live turn `item` ended with `message`. A root session has no parent to tell.
/// The finish recorder owns quota notices because it records availability before building the exhausted message.
/// The notice's id is the run's, so a second end of the same run admits no second notice.
async fn notify_parent_of_run_error(item: &WorkItem, message: &str) -> anyhow::Result<()> {
  let metadata = item.session_metadata();
  if metadata.task_parent_id.is_none() {
    return Ok(());
  }
  let completion = Arc::clone(&item.callbacks.completion);
  completion
    .notify_initiator_of_run_error(
      &metadata.id,
      &item.task_run.run_id,
      message,
      &[],
      RUN_NOT_RERUN_CLOSING,
    )
    .await?;
  Ok(())
}

/// Ends a turn that starts no agent: the error shows on the session and the session is marked unread, then a child
/// manager's parent hears the refusal. `run_cc` is this function's only caller, so the end is live. A restart replays
/// a refused run through the recovery pass, which launches nothing. A pool whose members are all out ends its turn in
/// the dispatch layer, not here, so a pool-cooling end sends no notice.
async fn refuse_turn(
  item: &WorkItem,
  message: &str,
  quota_exhausted: Option<bool>,
) -> anyhow::Result<MasterRunOutcome> {
  let session_id = item.session_metadata().id;
  (item.callbacks.persist_and_broadcast)(
    session_id.clone(),
    agent_error_event(message, quota_exhausted),
  )
  .await?;
  (item.callbacks.mark_unread)(session_id).await?;
  // This refusal never launched, so no quota notice is due here: the parent hears it as plan 1's run-error notice.
  notify_parent_of_run_error(item, message).await?;
  Ok(MasterRunOutcome {
    cc_session_id: None,
    exit_code: 1,
    error_msg: Some(message.to_string()),
    finish_extras: Map::new(),
    cancelled: false,
    let_go: false,
  })
}

async fn mark_turn_end_unread(
  item: &WorkItem,
  error_msg: Option<&str>,
  exit_code: i32,
  finish_extras: &Map<String, Value>,
) -> anyhow::Result<()> {
  let clean = error_msg.is_none()
    && exit_code == 0
    && !finish_extras.get("zero_output").and_then(Value::as_bool).unwrap_or(false);
  let metadata = item.session_metadata();
  if clean && item.callbacks.features.hooks.turn_end_unread_claimed(&metadata) {
    return Ok(());
  }
  (item.callbacks.mark_unread)(metadata.id).await
}

/// The option a manager run's process launches on. An item that names an option keeps it: a turn's member, chosen at
/// turn start. Any other item (a re-attached run, or the turn-end continuation of one) reads the session's member
/// through the normal wake path, so a pool session resolves to its recorded member. A session that pins no backend is
/// a refusal, not a fall back to `backends.options[0]`.
fn resolve_run_option(item: &WorkItem) -> anyhow::Result<BackendOption> {
  if let Some(option) = &item.backend_option {
    return Ok(option.clone());
  }
  let metadata = item.session_metadata();
  if metadata.backend.is_empty() {
    anyhow::bail!(concat!(
      "no backend option was given and this session pins none — refusing to fall back to backends.options[0]; ",
      "this run did not execute."
    ));
  }
  let (backend_id, _model) =
    spawner_backends::resolve_session_default_backend_model(&item.cfg, &metadata)?;
  item.cfg.get_backend_option(&backend_id).cloned().ok_or_else(|| {
    anyhow!(
      "session '{}' runs on backend '{backend_id}', which backends.options does not list",
      metadata.id
    )
  })
}

fn turn_launch_context(
  tracking: Arc<dyn RunTracking>,
  item: &WorkItem,
  option: BackendOption,
  cwd: PathBuf,
  held_native_id: Option<String>,
) -> anyhow::Result<LaunchContext> {
  let callbacks = item.callbacks.clone();
  let base_env = agent_environment::spawn_base_environment(&callbacks.features)?;
  let session_id = item.session_metadata().id;
  // The gate's refusal is the answer `false`; any other store failure fails the launch.
  let can_delegate = match item.callbacks.features.store.check_task_authorization(&session_id) {
    Ok(_) => true,
    Err(StoreError::Forbidden(_)) => false,
    Err(error) => return Err(error.into()),
  };
  let running_session_id = session_id.clone();
  let shared_metadata = Arc::clone(&item.session_meta);
  let running_tracking = Arc::clone(&tracking);
  let record_account = Arc::new(move |label: String| {
    let callbacks = callbacks.clone();
    let session_id = session_id.clone();
    Box::pin(async move {
      if let Some(persist) = &callbacks.persist_account_label {
        persist(session_id, label).await?;
      }
      Ok(())
    }) as BoxFuture<'static, anyhow::Result<()>>
  });
  let context_state = turn_context_state(
    item.callbacks.context_state.clone(),
    item.session_metadata().id,
    Arc::clone(&item.session_meta),
  );
  Ok(LaunchContext {
    cfg: Arc::clone(&item.cfg),
    option,
    session_meta: shared_metadata,
    kind: LaunchKind::Turn,
    run_kind: RunKind::ManagerTurn,
    cwd,
    base_env: Arc::new(base_env.values.clone()),
    held_native_id,
    preassigned_native_id: None,
    emit: Arc::new({
      let callbacks = item.callbacks.clone();
      let session_id = item.session_metadata().id;
      move |event| {
        let callbacks = callbacks.clone();
        let session_id = session_id.clone();
        Box::pin(async move { (callbacks.persist_and_broadcast)(session_id, event).await })
      }
    }),
    record_account,
    context_state,
    running_turns: Some(Arc::new(move || {
      running_tracking.running_turns_except(&running_session_id)
    })),
    run_id: Some(item.task_run.run_id.clone()),
    can_delegate,
    resumed: false,
  })
}

fn turn_context_state(
  read: Option<ContextStateFn>,
  session_id: String,
  session_meta: Arc<Mutex<SessionMetadata>>,
) -> TurnContextStateFn {
  Arc::new(move || {
    let read = read.clone();
    let session_id = session_id.clone();
    let session_meta = Arc::clone(&session_meta);
    Box::pin(async move {
      let session_meta =
        { session_meta.lock().expect("work item metadata mutex is not poisoned").clone() };
      match read {
        Some(read) => read(session_id, session_meta).await,
        None => Ok((None, None)),
      }
    }) as BoxFuture<'static, anyhow::Result<(Option<i64>, Option<UtcDateTime>)>>
  })
}

struct TurnProcess<'a> {
  item: &'a mut WorkItem,
  live: LiveRecord,
  /// The prompt of this run's processes that no relay replaces: the turn-end continuation, else the run's own prompt.
  continuation: Option<String>,
  features: Arc<FeatureContext>,
  option: BackendOption,
  cwd: PathBuf,
  env: Env,
  tracker: Arc<Mutex<RunTimingTracker>>,
  cc_session_id: Arc<Mutex<Option<String>>>,
  error_event_messages: Vec<String>,
  log_dir: PathBuf,
  record_persisted: Arc<AtomicBool>,
  cancelled: Arc<Mutex<Option<bool>>>,
  last_exit_code: Option<i32>,
  relay_count: Arc<AtomicUsize>,
  was_built: bool,
  automatic_retries: usize,
  temporary_retries: usize,
  /// The reset a retryable backend error stated. A later failure event that states none keeps it: an ACP turn ends with
  /// an empty error result after its error event.
  quota_resets_at: Option<OffsetDateTime>,
  failure_account_label: Option<String>,
  /// The detector of the running process's events, fresh for each process the launch loop builds.
  notices: Option<Box<dyn FallbackDetector>>,
  /// The refusal-retry state of this turn's refusal episode; disabled on backends without the loop.
  refusal: RefusalRetry,
  /// The session id the running attempt's events last reported, which the refusal decision resumes or forks.
  attempt_session_id: Option<String>,
}

impl TurnProcess<'_> {
  async fn handle_attempt_event(
    &mut self,
    attempt: &mut TurnAttemptRetry,
    runner: &AgentRunner,
    event: Value,
    watch: Option<&mut (dyn LaunchWatch + '_)>,
  ) -> anyhow::Result<()> {
    self.refusal.observe(&event);
    let failure_message = charliebot_agents::runs::failure_message(&event);
    crate::midturn_delivery::record_ack(
      &mut self.item.user_event_ids,
      &self.item.task_run.run_id,
      &event,
    )?;
    // A refusal's errored result is held with the attempt's other held errors: the refusal decision at the
    // attempt's end retries, falls back, or ends the turn on the refusal's own report, and it must not read as a
    // quota or temporary failure first.
    if self.refusal.supported() && refusal_retry::refusal_error_result(&event) {
      attempt.held_api_error_events.push(event.clone());
      return TurnAttemptRetry::observe_watch(runner, watch, &event).await;
    }
    if attempt.observe_stream_event(&event, failure_message.is_some()) {
      return TurnAttemptRetry::observe_watch(runner, watch, &event).await;
    }
    self.tracker.lock().expect("run timing mutex is not poisoned").on_event(&event);
    let retry_after = match failure_message.as_deref() {
      Some(message) => runner.retry_after(message).await,
      None => None,
    };
    if let Some(retry) = retry_after {
      self.quota_resets_at = Some(retry.resets_at);
    }
    let retry_after = retry_after
      .filter(|retry| !retry.waited_in_run)
      .filter(|retry| backend_retry::waits(self.automatic_retries, retry.after))
      .map(|retry| retry.after);
    let forward = failure_message
      .and_then(|msg| attempt.classify_failure(&event, msg, retry_after, self.temporary_retries));
    if attempt.candidate.is_none() || forward.is_some() {
      if let Some(message) = forward {
        self.error_event_messages.push(message);
      }
      self.emit_turn_event(event.clone()).await?;
      TurnAttemptRetry::observe_watch(runner, watch, &event).await?;
    }
    Ok(())
  }

  async fn emit_turn_event(&mut self, event: Value) -> anyhow::Result<()> {
    if let Some(id) = event.get("session_id").and_then(Value::as_str).filter(|id| !id.is_empty()) {
      self.attempt_session_id = Some(id.to_string());
    }
    let session_id = self.item.session_metadata().id;
    if let Some(notice) = self.notices.as_mut().and_then(|detector| detector.observe(&event)) {
      (self.item.callbacks.persist_and_broadcast)(session_id.clone(), notice).await?;
    }
    self.live.observe(&event);
    let mut cc_session_id =
      self.cc_session_id.lock().expect("native session id mutex is not poisoned").clone();
    let known = cc_session_id.is_some();
    handle_event(
      &self.features,
      &self.item.callbacks,
      &session_id,
      event,
      &mut cc_session_id,
      &self.option.id,
    )
    .await?;
    *self.cc_session_id.lock().expect("native session id mutex is not poisoned") = cc_session_id;
    if !known {
      self.live.record();
    }
    Ok(())
  }

  /// Notes on a failed turn's error that the automatic or temporary retries ran out.
  fn note_spent_retries(&self, message: String) -> String {
    if self.automatic_retries == backend_retry::MAX_AUTOMATIC_RETRIES
      || self.temporary_retries == backend_retry::MAX_TEMPORARY_RETRIES
    {
      backend_retry::exhausted_message(&message)
    } else {
      message
    }
  }

  async fn flush_attempt_events(&mut self, attempt: &mut TurnAttemptRetry) -> anyhow::Result<()> {
    for event in std::mem::take(&mut attempt.held_api_error_events) {
      self.tracker.lock().expect("run timing mutex is not poisoned").on_event(&event);
      self.emit_turn_event(event).await?;
    }
    if let Some(candidate) = attempt.candidate.take() {
      self.error_event_messages.push(candidate.message);
      self.emit_turn_event(candidate.event).await?;
    }
    Ok(())
  }
}

impl RunProcess for TurnProcess<'_> {
  fn run<'a>(
    &'a mut self,
    launch: &'a Launch,
    watch: Option<&'a mut dyn LaunchWatch>,
    relays: usize,
  ) -> BoxFuture<'a, anyhow::Result<ProcessResult>> {
    Box::pin(async move {
      let mut watch = watch;
      let mut launch = launch.clone();
      let lifecycle = self.features.hooks.lifecycle_for(&self.option.backend_type)?;
      if self.refusal.supported()
        && let Some((name, value)) = lifecycle.refusal_retry_env()
      {
        self.env.insert(name.to_string(), value.to_string());
      }
      // The prompt the run's own launch carries, before any refusal retry rewrites it.
      let base_prompt = launch
        .prompt
        .clone()
        .or_else(|| self.continuation.clone())
        .unwrap_or_else(|| self.item.user_content.clone());
      self.attempt_session_id = None;
      loop {
        let metadata = self.item.session_metadata();
        self.relay_count.store(relays, Ordering::Release);
        if *self.item.cancel.borrow() {
          *self.cancelled.lock().expect("cancel state mutex is not poisoned") = Some(false);
          return Err(TurnCancelled.into());
        }
        if self.was_built {
          self.record_persisted.store(false, Ordering::Release);
        }
        // A refusal the last attempt ended on, live or recovered from the dead process's logs, decides the next
        // launch here: retry on the configured model, fork and rewrite, fall back by category, or end the turn.
        if self.refusal.attempt_refused() {
          let session_id = self.attempt_session_id.clone().or_else(|| {
            self.cc_session_id.lock().expect("native session id mutex is not poisoned").clone()
          });
          let pending = self
            .refusal
            .plan_next(
              lifecycle.as_ref(),
              &self.item.cfg,
              &self.option,
              &launch.backend_kwargs,
              session_id.as_deref(),
              &base_prompt,
            )
            .await?;
          match &pending {
            PendingLaunch::Terminal { message } => {
              self.error_event_messages.push(message.clone());
              return Err(anyhow!(message.clone()));
            }
            PendingLaunch::Launch { resume_id, fresh, notice, model, .. } => {
              let progress_model = model.as_deref().unwrap_or(self.option.model.as_str());
              (self.item.callbacks.persist_and_broadcast)(
                metadata.id.clone(),
                self.refusal.progress_event(notice, Some(progress_model)),
              )
              .await?;
              RefusalRetry::apply_pending(&mut launch, &pending);
              self.refusal.apply_fallback_flag(&mut launch);
              // The conversation id follows the attempt that will answer: the fork's id, the pre-fork id the
              // frontier fallback returns to, or nothing while a fresh session's id is still unknown.
              let next_native = if *fresh {
                None
              } else {
                resume_id.clone().or_else(|| {
                  self
                    .cc_session_id
                    .lock()
                    .expect("native session id mutex is not poisoned")
                    .clone()
                })
              };
              *self.cc_session_id.lock().expect("native session id mutex is not poisoned") =
                next_native;
              self.refusal.begin_attempt();
              self.attempt_session_id = None;
              self.tracker.lock().expect("run timing mutex is not poisoned").reset_attempt();
            }
          }
        }
        // Read after the refusal block: a pending retry's rewritten prompt lives on the launch now.
        let process_prompt = launch
          .prompt
          .clone()
          .or_else(|| self.continuation.clone())
          .unwrap_or_else(|| self.item.user_content.clone());
        if relays == 0 && self.automatic_retries == 0 && self.temporary_retries == 0 {
          let resume_id = launch.resume_id.as_deref();
          if resume_id.is_none()
            && !self.item.task_run.fresh_native_context
            && metadata.cc_session_id.is_some()
          {
            tracing::error!(
              target: "charliebot_tasks",
              session = %metadata.id,
              backend = %self.option.backend_type,
              reason = event_types::RESUME_REASON_TRANSCRIPT_MISSING,
              "master_cc_resume_anchor_missing"
            );
            (self.item.callbacks.persist_and_broadcast)(
              metadata.id.clone(),
              json!({
                "type": event_types::RESUME_CONTEXT_DROPPED,
                "reason": event_types::RESUME_REASON_TRANSCRIPT_MISSING
              }),
            )
            .await?;
          }
          turn_launch::log_turn_start(
            &metadata.id,
            &self.option,
            process_prompt.chars().count(),
            resume_id.is_some_and(|id| !id.is_empty()),
            &self.cwd,
            &launch,
          );
        }
        self.live.account_label = launch.account_label.clone();
        self.live.record();
        let (extra_flags, resume_session_id) =
          build_extra_flags(&self.features, &self.option, &launch, self.item)?;
        let mut launch_args = LaunchArgs {
          extra_flags,
          buffer_limit: Some(subprocess_buffer_bytes(&self.item.cfg)?),
          instructions_content: self.item.task_instructions.clone(),
          instructions_file: None,
          resume_session_id,
          log_dir: Some(self.log_dir.clone()),
          cgroup_session_id: Some(metadata.id.clone()),
          remote_launch: None,
          backend_kwargs: Map::new(),
          manager_turn: true,
        };
        launch_args.backend_kwargs = launch
          .backend_kwargs
          .iter()
          .filter(|(key, _)| key.as_str() != EXTRA_FLAGS_BACKEND_KWARG)
          .map(|(key, value)| (key.clone(), value.clone()))
          .collect();
        let built = backend_types::build_backend(
          Arc::clone(&self.features.hooks),
          &self.option,
          &self.item.cfg,
          launch_args,
        )?;
        crate::midturn_delivery::bind_launched(built.backend.as_ref());
        let runner =
          Arc::new(AgentRunner::new(&built.backend_type, built.backend, built.launch.clone()));
        self.was_built = true;
        let session_id = metadata.id.clone();
        let (on_event, mut receiver) = stream_event_channel(
          "manager event consumer stopped",
          "manager event acknowledgement stopped",
        );
        let task_session_id = self
          .item
          .extra_env
          .as_ref()
          .and_then(|env| env.get(launch_loop::SESSION_ID_ENV))
          .cloned()
          .unwrap_or_else(|| session_id.clone());
        let mut request = RunRequest::new(
          process_prompt.to_string(),
          self.cwd.clone(),
          agent_environment::spawn_base_environment(&self.features)?,
          SessionCgroupConfig::from_config(&self.item.cfg),
          Arc::clone(&self.features.hooks),
        );
        request.environment_overlay = self.env.clone();
        request.uploaded_files = self.item.uploaded_files.clone().unwrap_or_default();
        request.session_id = Some(task_session_id);
        request.on_event = on_event;
        request.gate_child_until_on_spawn();
        request.spawn_lock = watch.as_deref().and_then(LaunchWatch::spawn_lock);
        request.refuse_start_after(self.features.services.startup_stop.clone());
        request.on_spawn = Some({
          let tracker = Arc::clone(&self.tracker);
          let on_task_spawn = Arc::clone(&self.item.on_task_spawn);
          let record_persisted = Arc::clone(&self.record_persisted);
          Arc::new(move |identity| {
            let tracker = Arc::clone(&tracker);
            let on_task_spawn = Arc::clone(&on_task_spawn);
            let record_persisted = Arc::clone(&record_persisted);
            Box::pin(async move {
              tracker.lock().expect("run timing mutex is not poisoned").on_spawn(identity.pid);
              on_task_spawn(identity.pid, identity.pid_start).await?;
              record_persisted.store(true, Ordering::Release);
              Ok(())
            })
          })
        });
        let run_future = runner.run(request);
        tokio::pin!(run_future);
        self.notices = self
          .features
          .hooks
          .lifecycle_for(&self.option.backend_type)?
          .fallback_detector(&self.option);
        let mut attempt = TurnAttemptRetry::new(&self.item.cfg, &metadata, &self.option.id)?;
        let outcome = loop {
          tokio::select! {
            result = &mut run_future => {
              match result {
                Ok(outcome) => break Ok(outcome),
                Err(error) => {
                  let _ = runner.terminate().await;
                  break Err(error);
                }
              }
            }
            Some(stream_event) = receiver.recv() => {
              let result =
                self.handle_attempt_event(&mut attempt, &runner, stream_event.event, watch.as_deref_mut()).await;
              let ack_result = match &result {
                Ok(()) => Ok(()),
                Err(error) => Err(error.to_string()),
              };
              let _ = stream_event.acknowledged.send(ack_result);
              if let Err(error) = result {
                runner.terminate().await?;
                return Err(error);
              }
            }
            changed = self.item.cancel.changed() => {
              if changed.is_err() || *self.item.cancel.borrow() {
                let covered = self
                  .features
                  .hooks
                  .backend_type_of(&self.option.backend_type)
                  .context("manager backend type is not registered")?
                  .traits
                  .restart_reattach
                  && self.record_persisted.load(Ordering::Acquire);
                if covered {
                  runner.detach();
                } else {
                  runner.terminate().await?;
                }
                *self.cancelled.lock().expect("cancel state mutex is not poisoned") = Some(covered);
                return Err(TurnCancelled.into());
              }
            }
          }
        };
        if let Some(covered) = *self.cancelled.lock().expect("cancel state mutex is not poisoned") {
          let _ = covered;
          return Err(TurnCancelled.into());
        }
        // A refused attempt's error events stay held: the refusal decision at the loop's top either retries,
        // falls back, or ends the turn on the refusal's own report.
        if self.refusal.attempt_refused() {
          self.refusal.note_attempt_output(attempt.attempt_output);
          continue;
        }
        let retry_step = attempt.take_process_retry_step(
          &outcome,
          &self.option.backend_type,
          &mut self.automatic_retries,
          &mut self.temporary_retries,
        );
        if let Some((delay, notice)) = retry_step {
          (self.item.callbacks.persist_and_broadcast)(metadata.id.clone(), notice).await?;
          self.tracker.lock().expect("run timing mutex is not poisoned").reset_attempt();
          if launch.resume_id.is_none() {
            *self.cc_session_id.lock().expect("native session id mutex is not poisoned") = None;
          }
          self.attempt_session_id = None;
          if *self.item.cancel.borrow() {
            *self.cancelled.lock().expect("cancel state mutex is not poisoned") = Some(false);
            return Err(TurnCancelled.into());
          }
          tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            _ = self.item.cancel.changed() => {
              *self.cancelled.lock().expect("cancel state mutex is not poisoned") = Some(false);
              return Err(TurnCancelled.into());
            }
          }
          continue;
        }
        let outcome = match outcome {
          Ok(outcome) => outcome,
          Err(error) => {
            let _ = self.flush_attempt_events(&mut attempt).await;
            return Err(error);
          }
        };
        let exit_code = outcome.exit_code.unwrap_or(-1);
        self.flush_attempt_events(&mut attempt).await?;
        self.last_exit_code = Some(exit_code);
        let relayed = watch.as_deref().is_some_and(LaunchWatch::decided_relay);
        self.failure_account_label =
          (exit_code != 0 && !relayed).then(|| launch.account_label.clone()).flatten();
        if !outcome.stderr_text.is_empty() {
          tracing::warn!(target: "charliebot_tasks", session = %session_id, stderr = %outcome.stderr_text, "master_cc_stderr");
        }
        return Ok((exit_code, outcome.stderr_text));
      }
    })
  }
}

/// A re-attached turn's first process. The follow has read it to its end, so the launch loop's watch observes the events
/// the follow delivered, and the process's exit is its outcome. Each later launch runs as a turn.
struct SurvivorProcess<'a> {
  observed: Vec<Value>,
  exit_code: i32,
  stderr: String,
  turn: TurnProcess<'a>,
}

impl RunProcess for SurvivorProcess<'_> {
  fn run<'a>(
    &'a mut self,
    launch: &'a Launch,
    watch: Option<&'a mut dyn LaunchWatch>,
    relays: usize,
  ) -> BoxFuture<'a, anyhow::Result<ProcessResult>> {
    // A recovered refusal decision still owes the dead attempt's retry or fallback: the survivor runs it as a
    // turn instead of answering with the recorded refusal outcome.
    if relays > 0 || self.turn.refusal.attempt_refused() {
      return self.turn.run(launch, watch, relays);
    }
    Box::pin(async move {
      if let Some(watch) = watch {
        tracing::info!(
          target: "charliebot_tasks",
          session = %self.turn.item.session_metadata().id,
          run_id = %self.turn.item.task_run.run_id,
          account = launch.account_label.as_deref(),
          "account_watch_attached"
        );
        for event in &self.observed {
          watch.observe(event);
        }
      }
      Ok((self.exit_code, self.stderr.clone()))
    })
  }
}

/// Runs the run's process as a new process of the run. `continuation` is the prompt that a turn-end block sends to the
/// same conversation; `None` sends the run's own prompt.
pub(crate) async fn run_cc(
  tracking: Arc<dyn RunTracking>,
  item: &mut WorkItem,
  continuation: Option<String>,
) -> anyhow::Result<MasterRunOutcome> {
  let metadata = item.session_metadata();
  tokio::fs::create_dir_all(item.cfg.sessions_dir().join(&metadata.id)).await?;
  let option = match resolve_run_option(item) {
    Ok(option) => option,
    Err(error) => {
      let message =
        unresolved::turn_message(&item.callbacks.pool, &item.cfg, &metadata.backend, &error)?;
      tracing::error!(
        target: "charliebot_tasks",
        session = %metadata.id,
        requested = %metadata.backend,
        error = %message,
        "master_cc_backend_unresolved"
      );
      return refuse_turn(item, &message, None).await;
    }
  };
  let features = Arc::clone(&item.callbacks.features);
  features
    .hooks
    .backend_type_of(&option.backend_type)
    .with_context(|| format!("unknown backend type {}", option.backend_type))?;
  let lifecycle = features.hooks.lifecycle_for(&option.backend_type)?;
  let fresh_native = item.task_run.fresh_native_context;
  if fresh_native {
    item.session_meta.lock().expect("work item metadata mutex is not poisoned").cc_session_id =
      None;
  }
  let metadata = item.session_metadata();
  let held_native_id = (!fresh_native).then(|| metadata.cc_session_id.clone()).flatten();
  let cwd = item.cfg.sessions_dir().join(&metadata.id);
  let context = turn_launch_context(
    Arc::clone(&tracking),
    item,
    option.clone(),
    cwd.clone(),
    held_native_id.clone(),
  )?;
  let mut env = build_master_env(item);
  // Only this turn's processes carry the refusal fallback switch; one-shots, lookups and idle compactions of the
  // same backend keep the CLI's own behavior.
  let refusal_supported = lifecycle.supports_refusal_retry(&option);
  if refusal_supported && let Some((name, value)) = lifecycle.refusal_retry_env() {
    env.insert(name.to_string(), value.to_string());
  }
  let tracker = Arc::new(Mutex::new(RunTimingTracker::new(
    &metadata.id,
    &option.backend_type,
    Some(&option.model),
  )));
  let log_dir = item.task_run.transport_dir.clone();
  let cc_session_id = Arc::new(Mutex::new(held_native_id));
  let record_persisted = Arc::new(AtomicBool::new(false));
  let cancelled = Arc::new(Mutex::new(None));
  let relay_count = Arc::new(AtomicUsize::new(0));
  let session_id = metadata.id.clone();
  let live = LiveRecord::new(&tracking, item, &option, &cc_session_id)?;
  let mut process = TurnProcess {
    item,
    live,
    continuation,
    features: Arc::clone(&features),
    option: option.clone(),
    cwd,
    env,
    tracker: Arc::clone(&tracker),
    cc_session_id: Arc::clone(&cc_session_id),
    error_event_messages: Vec::new(),
    log_dir: log_dir.clone(),
    record_persisted: Arc::clone(&record_persisted),
    cancelled: Arc::clone(&cancelled),
    last_exit_code: None,
    relay_count: Arc::clone(&relay_count),
    was_built: false,
    automatic_retries: 0,
    temporary_retries: 0,
    quota_resets_at: None,
    failure_account_label: None,
    notices: None,
    refusal: RefusalRetry::new(refusal_supported),
    attempt_session_id: None,
  };
  let _on_relay = {
    let relay_count = Arc::clone(&relay_count);
    move |count| relay_count.store(count, Ordering::Release)
  };
  let launches = launch_loop::run_launches(
    &context,
    lifecycle.as_ref(),
    &mut process,
    {
      let cc_session_id = Arc::clone(&cc_session_id);
      move || cc_session_id.lock().expect("session id mutex is not poisoned").clone()
    },
    _on_relay,
  )
  .await;
  let mut exit_code = 1;
  let mut error_msg = None;
  let mut failure = None;
  let mut refusal_resets_at = None;
  if let Err(error) = launches {
    // The stop refused an agent start: the turn has no end. Its run records none, and the next boot launches it.
    if error.downcast_ref::<StartRefusedByStop>().is_some() {
      // A continuation of a re-attached turn has no launcher to clear the ended process's identity, and the refused
      // start has already rotated that process's logs away.
      hold_back_run(&features.store, &session_id, &process.item.task_run.run_id).await?;
      tracing::info!(target: "charliebot_tasks", session = %session_id, error = %error, "master_cc_launch_stopped");
      return Err(error);
    }
    if error.downcast_ref::<TurnCancelled>().is_some() {
      charliebot_services::midturn_delivery::release_run(&process.item.task_run.run_id);
      let covered = cancelled.lock().expect("cancel state mutex is not poisoned").unwrap_or(false);
      tracing::warn!(target: "charliebot_tasks", session = %session_id, action = if covered { "let_go" } else { "terminate" }, "master_cc_cancelled");
    } else if let Some(refusal) = error.downcast_ref::<LaunchRefused>() {
      tracing::error!(target: "charliebot_tasks", session = %session_id, error = %refusal, failure = ?refusal.failure, "master_cc_launch_refused");
      error_msg = Some(refusal.to_string());
      failure = Some(refusal.failure);
      refusal_resets_at = refusal.resets_at.map(UtcDateTime::into_inner);
    } else if is_launch_stopped(&error)
      || is_stopped_stdin_write(&error, || {
        process
          .item
          .callbacks
          .features
          .store
          .run_stop_requested(&session_id, &process.item.task_run.run_id)
      })?
    {
      tracing::info!(target: "charliebot_tasks", session = %session_id, error = %error, "master_cc_launch_stopped");
    } else {
      tracing::error!(target: "charliebot_tasks", session = %session_id, error = %error, "master_cc_crashed");
      error_msg = Some(process.note_spent_retries(error.to_string()));
    }
  } else {
    exit_code = process.last_exit_code.unwrap_or(1);
    if exit_code != 0 {
      let stderr = read_stderr_tail(&log_dir.join(STDERR_LOG_NAME)).await?;
      error_msg =
        charliebot_agents::runs::select_error_hint(&process.error_event_messages, &stderr);
      error_msg = error_msg.map(|message| process.note_spent_retries(message));
      (error_msg, failure) =
        charliebot_agents::policy_refusal::report_exit_error(error_msg, failure);
    }
  }
  let mut finish_extras = tracker.lock().expect("run timing mutex is not poisoned").finish_extras();
  if process.was_built {
    finish_extras.insert(NATIVE_BACKEND.to_string(), json!(option.id));
  }
  let relays = relay_count.load(Ordering::Acquire);
  if relays > 0 {
    finish_extras.insert("account_relays".to_string(), json!(relays));
  }
  add_auto_failure_extras(
    error_msg.as_deref(),
    failure,
    refusal_resets_at.or(process.quota_resets_at),
    &mut finish_extras,
  );
  if let Some(label) = process.failure_account_label.as_deref()
    && finish_extras.contains_key(FINISH_FAILURE_REASON)
  {
    finish_extras.insert(FINISH_FAILURE_ACCOUNT_LABEL.to_string(), json!(label));
  }
  let quota_exhausted = failure.map(|failure| failure == MemberFailure::Quota);
  if !is_manager_member_end(&metadata, &finish_extras) {
    report_turn_error_and_salvage(&tracker, process.item, error_msg.as_deref(), quota_exhausted)
      .await?;
  }
  let was_cancelled = cancelled.lock().expect("cancel state mutex is not poisoned").is_some();
  let covered = cancelled.lock().expect("cancel state mutex is not poisoned").unwrap_or(false);
  if !was_cancelled || !covered {
    mark_turn_end_unread(process.item, error_msg.as_deref(), exit_code, &finish_extras).await?;
    tracing::info!(target: "charliebot_tasks", session = %session_id, exit_code, finish_extras = ?finish_extras, "master_cc_finished");
  }
  // This turn's end is live: its process ended under this server. A restart resumes a turn through resume_cc. The
  // notice follows the unread mark. The parent's dispatch only schedules the parent's turn, so this turn does not wait
  // for that turn to end. A member failure belongs to the finish recorder, which tells the parent only when the inputs
  // do not run again.
  if !is_manager_member_end(&metadata, &finish_extras)
    && let Some(message) = error_msg.as_deref()
  {
    notify_parent_of_run_error(process.item, message).await?;
  }
  let cc_session_id = cc_session_id.lock().expect("session id mutex is not poisoned").clone();
  Ok(MasterRunOutcome {
    cc_session_id,
    exit_code,
    error_msg,
    finish_extras,
    cancelled: was_cancelled,
    let_go: was_cancelled && covered,
  })
}

/// Whether a launch error is the refusal of a run that carries a stop request. The store has recorded that run as
/// stopped, so the turn ends as a stop and the master keeps running; no caller logs it as a crash or a failure.
pub(crate) fn is_launch_stopped(error: &anyhow::Error) -> bool {
  matches!(error.downcast_ref::<StoreError>(), Some(StoreError::LaunchStopped(_)))
}

/// Record a run's member failure in the finish extras. The finish recorder writes the member's "out until" row from
/// them and, for a pool session, switches the turn to its next member. `failure` is the classification a refused
/// launch carried; another error's text decides it. A turn that ends for any other reason records nothing. A concrete
/// session's extras reach no switch, and its turn still posts the error.
fn add_auto_failure_extras(
  error_msg: Option<&str>,
  failure: Option<MemberFailure>,
  resets_at: Option<OffsetDateTime>,
  extras: &mut Map<String, Value>,
) {
  let Some(message) = error_msg else { return };
  // One decision rule serves this suppression and the finish recorder's switch.
  let failure = failure
    .unwrap_or_else(|| charliebot_agents::backend_pool::classify_member_failure(message, None));
  if !failure.records_out() {
    return;
  }
  let quota = crate::backend_retry::is_quota_end(message, Some(failure == MemberFailure::Quota));
  extras.insert(FINISH_QUOTA_EXHAUSTED.to_string(), json!(quota));
  extras.insert(FINISH_ERROR_MESSAGE.to_string(), json!(message));
  extras.insert(FINISH_FAILURE_REASON.to_string(), json!(failure.availability_reason()));
  if failure == MemberFailure::PolicyRefused {
    extras.insert(FINISH_POLICY_REFUSED.to_string(), json!(true));
  }
  if let Some(reset) = resets_at {
    extras.insert(FINISH_QUOTA_RESETS_AT.to_string(), json!(UtcDateTime::from(reset).to_str()));
  }
}

/// Whether this turn is a manager's member failure. Its finish recorder continues it, waits it out or posts the error,
/// so the turn posts none of its own.
fn is_manager_member_end(metadata: &SessionMetadata, extras: &Map<String, Value>) -> bool {
  metadata.profile == TaskProfile::Manager && extras.contains_key(FINISH_FAILURE_REASON)
}

pub(crate) fn build_fresh_translate(
  features: &FeatureContext,
  cfg: &CharlieBotConfig,
  option: Option<&BackendOption>,
  meta: &SessionMetadata,
  run_kind: RunKind,
  run_id: &str,
  log_dir: &Path,
) -> anyhow::Result<FreshTranslate> {
  crate::midturn_delivery::fresh_translate(
    features,
    cfg,
    option,
    meta,
    run_kind,
    run_id,
    Some(log_dir),
  )
}

/// The conversation a re-attached turn runs on: the id the follow learned, the session's recorded id, or the id the
/// run's recorded events carry. A first turn cut before its finish has not persisted its id in the session metadata,
/// so its raw log is the only record until the turn ends; the worker's re-attach reads the same source.
fn resolved_native_id(
  callback_cc_session_id: &Arc<Mutex<Option<String>>>,
  metadata: &SessionMetadata,
  events: &[Value],
) -> Option<String> {
  let followed =
    callback_cc_session_id.lock().expect("native session id mutex is not poisoned").clone();
  followed
    .filter(|id| !id.is_empty())
    .or_else(|| metadata.cc_session_id.clone().filter(|id| !id.is_empty()))
    .or_else(|| {
      events.iter().find_map(|event| {
        event
          .get("session_id")
          .and_then(Value::as_str)
          .filter(|id| !id.is_empty())
          .map(str::to_string)
      })
    })
}

pub(crate) async fn resume_cc(
  tracking: Arc<dyn RunTracking>,
  item: &mut WorkItem,
) -> anyhow::Result<MasterRunOutcome> {
  let metadata = item.session_metadata();
  let record = item.resume_record.as_ref().context("resume item has no recorded run")?.clone();
  let is_alive = item.resume_is_alive.clone().context("resume item has no liveness probe")?;
  let raw_path = record.raw_log.clone();
  let log_dir = raw_path.parent().context("resume raw log has no parent directory")?.to_path_buf();
  let cursor_path = log_dir.join(CURSOR_NAME);
  let stderr_path = log_dir.join(STDERR_LOG_NAME);
  let option = resolve_run_option(item)?;
  // A process already dead here is drained: no server watched it end.
  let drained = !is_alive();
  tracing::info!(target: "charliebot_tasks", session = %metadata.id, pid = record.pid, raw_log = %raw_path.display(), "{}", MASTER_CC_RESUMING_EVENT);
  let backend_type = option.backend_type.as_str();
  let model = Some(option.model.as_str());
  let tracker = Arc::new(Mutex::new(RunTimingTracker::new(&metadata.id, backend_type, model)));
  // The run's own log names its conversation. The session metadata holds that id only from the turn's end, and a side
  // question beside this run needs it now.
  let own_native_id =
    native_session::native_session_id(&item.callbacks.features, &raw_path, &option).await?;
  let callback_cc_session_id =
    Arc::new(Mutex::new(own_native_id.or_else(|| metadata.cc_session_id.clone())));
  let mut exit_code = -1;
  let mut error_msg = None;
  let features = Arc::clone(&item.callbacks.features);
  let callbacks = item.callbacks.clone();
  let cfg = Arc::clone(&item.cfg);
  let cwd = cfg.sessions_dir().join(&metadata.id);
  let session_id = metadata.id.clone();
  let buffer_limit = charliebot_agents::transport::final_stdout::event_buffer_limit(
    &log_dir,
    subprocess_buffer_bytes(&cfg)?,
  );
  let live_record = Arc::new(LiveRecord::new(&tracking, item, &option, &callback_cc_session_id)?);
  live_record.record();
  let resume_meta = metadata.clone();
  let resume_run_id = item.task_run.run_id.clone();
  let resume_silence = watchdog::resumed_turn_watch_for_manager(
    &features.hooks,
    &option,
    &cfg,
    &log_dir,
    &cwd,
    &record,
  )?;
  let mut silence_error = watchdog::recover_final_stdout_for_manager(
    &resume_silence,
    &record,
    Arc::clone(&features.hooks),
    &option,
    &cfg,
    &log_dir,
    &features,
    &session_id,
    &resume_run_id,
    &*is_alive,
    || *item.cancel.borrow(),
  )
  .await?;
  let cursor_read = cursor::read_raw_cursor(&cursor_path);
  let resumed = crate::midturn_delivery::build_resumed_backend(
    &features,
    &cfg,
    &option,
    &resume_meta,
    RunKind::ManagerTurn,
    &resume_run_id,
    &log_dir,
  )?;
  let (mut translate_stream, midturn_state, input_fifo, midturn_run_id) = match resumed {
    Some(built) => {
      let state = built.backend.midturn_state();
      let input_fifo = built.backend.input_is_fifo();
      let midturn_run_id = built.backend.midturn_run_id();
      let mut translator = built.backend.translator();
      let translate: FreshTranslate = Box::new(move |event| translator.translate(event));
      (translate, state, input_fifo, midturn_run_id)
    }
    None => (Box::new(|event| Ok(vec![event])) as FreshTranslate, None, false, None),
  };
  let replay_path = raw_path.clone();
  let prefix = tokio::task::spawn_blocking(move || {
    charliebot_agents::transport::recovery::raw_events_before_cursor(&replay_path, cursor_read)
  })
  .await
  .context("joining manager translator prefix replay")??;
  for raw in prefix {
    translate_stream(raw)?;
  }
  if let Some(state) = &midturn_state {
    state.settle_turn().await?;
    let delivered =
      crate::resumed_inputs::recorded_input_ids(&features.store, &session_id, &resume_run_id)
        .await?;
    crate::midturn_delivery::reattach_resumed(
      state,
      input_fifo,
      midturn_run_id.as_deref(),
      &delivered,
      &log_dir,
      &is_alive,
    )
    .await?;
  }
  let stopped_after_turn = Arc::new(AtomicBool::new(
    input_fifo && midturn_state.as_ref().is_some_and(|state| state.turn_status().is_some()),
  ));
  let cancel = item.cancel.clone();
  // The resume follow's acknowledgements join the item's web-reply binding like a fresh turn's do. The item keeps its
  // own ids: the follow's acknowledgements go to a copy, so the item keeps its ids when the follow fails.
  let ack_run_id = item.task_run.run_id.clone();
  let ack_ids = Arc::new(Mutex::new(item.user_event_ids.clone()));
  let stream_tracker = Arc::clone(&tracker);
  let stream_callbacks = callbacks.clone();
  let stream_features = Arc::clone(&features);
  let stream_cc_session_id = Arc::clone(&callback_cc_session_id);
  let stream_events = Arc::new(Mutex::new(Vec::<Value>::new()));
  let persisted_events = Arc::clone(&stream_events);
  let stream_ack_ids = Arc::clone(&ack_ids);
  let serve_transport = features.hooks.serve_transport(&option.backend_type);
  let handler_state = midturn_state.clone();
  let handler_stopped_after_turn = Arc::clone(&stopped_after_turn);
  let follow_stopped_after_turn = Arc::clone(&stopped_after_turn);
  let follow_is_alive = Arc::clone(&is_alive);
  let stream_session_id = session_id.clone();
  let stream_backend_id = option.id.clone();
  let translate_transport = serve_transport.clone();
  let mut notices = features.hooks.lifecycle_for(&option.backend_type)?.fallback_detector(&option);
  let mut translate_follow = move |raw| {
    if let Some(transport) = &translate_transport {
      transport.reject_event(&raw)?;
    }
    translate_stream(raw)
  };
  let mut handle_follow_event = move |event| {
    let live = Arc::clone(&live_record);
    let tracker = Arc::clone(&stream_tracker);
    let callbacks = stream_callbacks.clone();
    let features = Arc::clone(&stream_features);
    let session_id = stream_session_id.clone();
    let cc_session_id = Arc::clone(&stream_cc_session_id);
    let events = Arc::clone(&persisted_events);
    let ack_ids = Arc::clone(&stream_ack_ids);
    let ack_run_id = ack_run_id.clone();
    let resume_backend_id = stream_backend_id.clone();
    let handler_state = handler_state.clone();
    let handler_stopped_after_turn = Arc::clone(&handler_stopped_after_turn);
    let notice = notices.as_deref_mut().and_then(|detector| detector.observe(&event));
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
      if let Some(notice) = notice {
        (callbacks.persist_and_broadcast)(session_id.clone(), notice)
          .await
          .map_err(|error| std::io::Error::other(error.to_string()))?;
      }
      tracker.lock().expect("run timing mutex is not poisoned").on_event(&event);
      crate::midturn_delivery::record_ack(
        &mut ack_ids.lock().expect("resume acknowledgement mutex is not poisoned"),
        &ack_run_id,
        &event,
      )
      .map_err(|error| std::io::Error::other(error.to_string()))?;
      live.observe(&event);
      let mut cc_session_id_value =
        cc_session_id.lock().expect("native session id mutex is not poisoned").clone();
      handle_event(
        &features,
        &callbacks,
        &session_id,
        event.clone(),
        &mut cc_session_id_value,
        &resume_backend_id,
      )
      .await
      .map_err(|error| std::io::Error::other(error.to_string()))?;
      *cc_session_id.lock().expect("native session id mutex is not poisoned") = cc_session_id_value;
      live.record();
      events.lock().expect("resume event mutex is not poisoned").push(event);
      if input_fifo && handler_state.as_ref().is_some_and(|state| state.turn_status().is_some()) {
        handler_stopped_after_turn.store(true, Ordering::Release);
      }
      Ok(())
    }
  };
  let follow_result = follow::tail_follow_events_with_silence(
    &raw_path,
    &mut translate_follow,
    &mut handle_follow_event,
    resume_silence.clone(),
    move || {
      follow_is_alive() && !*cancel.borrow() && !follow_stopped_after_turn.load(Ordering::Acquire)
    },
    Some(&cursor_path),
    cursor_read,
    POST_RESULT_TIMEOUT,
    buffer_limit,
    follow::TAIL_POLL_INTERVAL,
  )
  .await;
  if let Err(error) = follow_result {
    error_msg = Some(error.to_string());
  }
  if silence_error.is_none()
    && let Some(message) = watchdog::end_if_silent(
      &resume_silence,
      &record,
      &features,
      &option.backend_type,
      &session_id,
      &resume_run_id,
      &*is_alive,
      || *item.cancel.borrow(),
      true,
    )
    .await?
  {
    silence_error = Some(message);
  }
  if let Some(outcome) = charliebot_agents::transport::final_stdout::read_outcome(&log_dir)?
    && let Some(error) = outcome.guard_error
  {
    error_msg = Some(error);
  }
  let mut cancelled = *item.cancel.borrow();
  let restart_reattach = features
    .hooks
    .backend_type_of(&option.backend_type)
    .is_some_and(|registration| registration.traits.restart_reattach);
  let has_process_identity = record.pid.is_some() && record.pid_start.is_some();
  let mut let_go = cancelled && restart_reattach && has_process_identity;
  // The launches after the survivor: a relay runs the turn on another login, and its outcome is the turn's.
  let mut relays = 0;
  let mut failure = None;
  let mut refusal_resets_at = None;
  let mut quota_resets_at = None;
  let mut failure_account_label: Option<String> = None;
  // A follow that lets its process go leaves the held text to the next follower, which reads it again.
  if !let_go && let Some(state) = &midturn_state {
    for event in state.take_open_text() {
      handle_follow_event(event).await?;
    }
  }
  // The follow's acknowledgements join the item before any relayed turn records its own.
  item.user_event_ids =
    std::mem::take(&mut *ack_ids.lock().expect("resume acknowledgement mutex is not poisoned"));
  if cancelled {
    charliebot_services::midturn_delivery::release_run(&resume_run_id);
    // A resume follow owns no process handle. A covered run only drops this follower; an uncovered process is
    // terminated using the persisted identity, as the fresh-turn cancellation path does.
    error_msg = None;
    exit_code = 1;
    if !let_go {
      let pid = record.pid.context("resumed run cancellation has no process id")?;
      let host_boot = identity::read_host_boot_time()
        .context("reading host boot time for resumed cancellation")?;
      let alive = charliebot_agents::runs::run_alive_probe(
        Some(pid),
        record.pid_start.clone(),
        Some(record.started_at.into_inner()),
        host_boot,
      );
      if alive() && silence_error.is_none() {
        charliebot_agents::transport::kill::kill_owned_group_escalating(
          pid,
          &item.cfg.charliebot_home,
          alive,
        )
        .await;
      }
    }
    tracing::warn!(
      target: "charliebot_tasks",
      session = %metadata.id,
      action = if let_go { "let_go" } else { "terminate" },
      "master_cc_resume_cancelled"
    );
  } else {
    let mut events = stream_events.lock().expect("resume event mutex is not poisoned").clone();
    // Replay from the start of the stored stream to preserve completion and manual-compaction evidence.
    let translate_scan = build_fresh_translate(
      &features,
      &cfg,
      Some(&option),
      &resume_meta,
      RunKind::ManagerTurn,
      &resume_run_id,
      &log_dir,
    )?;
    let scanned = recovery::scan_result_exit(&raw_path, translate_scan);
    match scanned {
      Ok((projected, _, code)) => {
        events = projected;
        exit_code = code;
        if events.iter().any(is_manual_compact_boundary) {
          tracker.lock().expect("run timing mutex is not poisoned").saw_manual_compact = true;
        }
      }
      Err(error) => error_msg = Some(error.to_string()),
    }
    if let Some(message) = &silence_error {
      exit_code = 1;
      error_msg = Some(message.clone());
    }
    let stderr = read_stderr_tail(&stderr_path).await?;
    if !stderr.is_empty() {
      tracing::warn!(target: "charliebot_tasks", session = %metadata.id, stderr, "master_cc_stderr");
    }
    if exit_code != 0 && error_msg.is_none() {
      if drained && !features.store.run_stop_requested(&session_id, &resume_run_id)? {
        error_msg = run_error::unwatched_end_error(&log_dir, &events, &stderr)?;
      }
      error_msg = error_msg.or_else(|| charliebot_agents::runs::select_run_error(&events, &stderr));
    }
    if let Some(pid) = record.pid {
      let host_boot =
        identity::read_host_boot_time().context("reading host boot time for resumed run")?;
      let alive = charliebot_agents::runs::run_alive_probe(
        Some(pid),
        record.pid_start.clone(),
        Some(record.started_at.into_inner()),
        host_boot,
      );
      if alive() && silence_error.is_none() {
        if !stopped_after_turn.load(Ordering::Acquire) {
          tracing::warn!(target: "charliebot_tasks", session = %metadata.id, pid, "master_cc_resumed_run_hung_after_result");
        }
        charliebot_agents::transport::kill::kill_owned_group_escalating(
          pid,
          &item.cfg.charliebot_home,
          alive,
        )
        .await;
      }
    }
    // The survivor's exit is in hand, so the launch loop may relay it. The relay watch observes the events the follow
    // delivered, as a live turn's watch observes each event as it arrives. A turn with no conversation id has nothing
    // to continue on another login, so it builds no watch and keeps its follow-only behavior (plan section 6).
    let held_native_id = resolved_native_id(&callback_cc_session_id, &metadata, &events);
    if let Some(native_id) = held_native_id.as_ref() {
      *callback_cc_session_id.lock().expect("native session id mutex is not poisoned") =
        Some(native_id.clone());
    }
    if held_native_id.is_some() && silence_error.is_none() {
      let context = LaunchContext {
        resumed: true,
        ..turn_launch_context(
          Arc::clone(&tracking),
          item,
          option.clone(),
          cwd.clone(),
          held_native_id.clone(),
        )?
      };
      let lifecycle = features.hooks.lifecycle_for(&option.backend_type)?;
      let refusal_supported = lifecycle.supports_refusal_retry(&option);
      let mut env = build_master_env(item);
      if refusal_supported && let Some((name, value)) = lifecycle.refusal_retry_env() {
        env.insert(name.to_string(), value.to_string());
      }
      // The dead process's rotated raw logs rebuild the refusal episode it died inside, so the survivor's first
      // decision matches the one the dead process would have made.
      let recovered = if refusal_supported {
        refusal_retry::recover(&log_dir, &option.model)?
      } else {
        refusal_retry::RecoveredRefusal::default()
      };
      let live = LiveRecord::new(&tracking, item, &option, &callback_cc_session_id)?;
      let mut survivor = SurvivorProcess {
        observed: stream_events.lock().expect("resume event mutex is not poisoned").clone(),
        exit_code,
        stderr: stderr.clone(),
        turn: TurnProcess {
          item: &mut *item,
          live,
          // A re-attached turn's relays carry the run's own prompt, never a turn-end continuation.
          continuation: None,
          features: Arc::clone(&features),
          option: option.clone(),
          cwd,
          env,
          tracker: Arc::clone(&tracker),
          cc_session_id: Arc::clone(&callback_cc_session_id),
          error_event_messages: Vec::new(),
          log_dir: log_dir.clone(),
          record_persisted: Arc::new(AtomicBool::new(false)),
          cancelled: Arc::new(Mutex::new(None)),
          last_exit_code: None,
          relay_count: Arc::new(AtomicUsize::new(0)),
          was_built: false,
          automatic_retries: 0,
          temporary_retries: 0,
          quota_resets_at: None,
          failure_account_label: None,
          notices: None,
          refusal: if refusal_supported {
            RefusalRetry::recovered(
              recovered.state,
              recovered.pre_fork_session_id,
              recovered.refused_now.then_some(recovered.dead_refusal).flatten(),
              recovered.attempt_output,
            )
          } else {
            RefusalRetry::new(false)
          },
          attempt_session_id: recovered.dead_session_id,
        },
      };
      let launches = launch_loop::run_launches(
        &context,
        lifecycle.as_ref(),
        &mut survivor,
        {
          let cc_session_id = Arc::clone(&callback_cc_session_id);
          move || cc_session_id.lock().expect("native session id mutex is not poisoned").clone()
        },
        |_: usize| {},
      )
      .await;
      match launches {
        Ok(count) => {
          relays = count;
          // A refusal retry runs inside the survivor's own loop, so it counts no relay; its built process still
          // decides the turn's outcome over the dead process's recorded one.
          if count > 0 || survivor.turn.was_built {
            exit_code = survivor.turn.last_exit_code.unwrap_or(1);
            error_msg = None;
            if exit_code != 0 {
              let relayed_stderr = read_stderr_tail(&stderr_path).await?;
              error_msg = charliebot_agents::runs::select_error_hint(
                &survivor.turn.error_event_messages,
                &relayed_stderr,
              );
              error_msg = error_msg.map(|message| survivor.turn.note_spent_retries(message));
              (error_msg, failure) =
                charliebot_agents::policy_refusal::report_exit_error(error_msg, failure);
            }
          }
        }
        Err(error) => {
          if error.downcast_ref::<StartRefusedByStop>().is_some() {
            // No launcher clears a re-attached run. The refused relay has already rotated the old process's logs away,
            // so the next boot launches the run instead of draining that process.
            hold_back_run(&features.store, &session_id, &resume_run_id).await?;
            tracing::info!(target: "charliebot_tasks", session = %metadata.id, error = %error, "master_cc_resume_launch_stopped");
            return Err(error);
          }
          if error.downcast_ref::<TurnCancelled>().is_some() {
            // The relayed turn already ended its process: a covered one was let go, an uncovered one terminated.
            let covered = survivor
              .turn
              .cancelled
              .lock()
              .expect("cancel state mutex is not poisoned")
              .unwrap_or(false);
            tracing::warn!(target: "charliebot_tasks", session = %metadata.id, covered, "master_cc_resume_relay_cancelled");
            cancelled = true;
            let_go = covered;
            error_msg = None;
            exit_code = 1;
          } else if let Some(refusal) = error.downcast_ref::<LaunchRefused>() {
            tracing::error!(target: "charliebot_tasks", session = %metadata.id, error = %refusal, failure = ?refusal.failure, "master_cc_resume_launch_refused");
            error_msg = Some(refusal.to_string());
            failure = Some(refusal.failure);
            refusal_resets_at = refusal.resets_at.map(UtcDateTime::into_inner);
          } else if is_launch_stopped(&error) {
            tracing::info!(target: "charliebot_tasks", session = %metadata.id, error = %error, "master_cc_resume_launch_stopped");
          } else {
            tracing::error!(target: "charliebot_tasks", session = %metadata.id, error = %error, "master_cc_resume_crashed");
            error_msg = Some(survivor.turn.note_spent_retries(error.to_string()));
          }
        }
      }
      quota_resets_at = survivor.turn.quota_resets_at;
      failure_account_label = survivor.turn.failure_account_label.take();
    }
  }
  // The turn ran on this option, whether or not this process built its conversation: the idle timer reads it.
  let mut finish_extras = tracker.lock().expect("run timing mutex is not poisoned").finish_extras();
  finish_extras.insert(NATIVE_BACKEND.to_string(), json!(option.id));
  if relays > 0 {
    finish_extras.insert("account_relays".to_string(), json!(relays));
  }
  add_auto_failure_extras(
    error_msg.as_deref(),
    failure,
    refusal_resets_at.or(quota_resets_at),
    &mut finish_extras,
  );
  if let Some(label) = failure_account_label.as_deref()
    && finish_extras.contains_key(FINISH_FAILURE_REASON)
  {
    finish_extras.insert(FINISH_FAILURE_ACCOUNT_LABEL.to_string(), json!(label));
  }
  // The drain takes the same path as a live turn: a member failure posts no error of its own.
  if !is_manager_member_end(&metadata, &finish_extras) {
    let quota_exhausted = failure.map(|failure| failure == MemberFailure::Quota);
    report_turn_error_and_salvage(&tracker, item, error_msg.as_deref(), quota_exhausted).await?;
  }
  if !let_go {
    mark_turn_end_unread(item, error_msg.as_deref(), exit_code, &finish_extras).await?;
  }
  // The parent hears a resumed end once (`refused_turn`). A member failure belongs to the finish recorder.
  if !is_manager_member_end(&metadata, &finish_extras)
    && let Some(message) = error_msg.as_deref()
  {
    let handed_off = finish_extras.contains_key(FINISH_ERROR_MESSAGE);
    let dispatcher = item.callbacks.completion.dispatcher()?;
    refused_turn::notify_resumed_turn(
      &features,
      &dispatcher,
      &session_id,
      &resume_run_id,
      message,
      handed_off,
    )
    .await?;
  }
  tracing::info!(target: "charliebot_tasks", session = %metadata.id, exit_code, finish_extras = ?finish_extras, "master_cc_resume_finished");
  Ok(MasterRunOutcome {
    cc_session_id: callback_cc_session_id
      .lock()
      .expect("native session id mutex is not poisoned")
      .clone(),
    exit_code,
    error_msg,
    finish_extras,
    cancelled,
    let_go,
  })
}

#[cfg(test)]
mod side_fork_tests;
#[cfg(test)]
mod turn_launch_tests;
#[cfg(test)]
mod unresolved_turn_tests;
#[cfg(test)]
mod tests {
  use charliebot_backends::drivers::claude_code::claude_accounts;
  use charliebot_backends::drivers::claude_code::claude_idle_run::{self, IdleProcessIdentity};
  use charliebot_backends::drivers::claude_code::claude_lifecycle::ClaudeCodeLifecycle;
  use charliebot_services::backend::BackendLifecycle;
  use charliebot_store::metadata::TaskProfile;

  use super::*;
  use crate::test_fixtures;

  const CC_SESSION_ID: &str = "11111111-2222-3333-4444-555555555555";

  #[tokio::test]
  async fn turn_context_state_reads_the_current_shared_metadata() {
    let session_meta = Arc::new(Mutex::new(SessionMetadata::new(
      "synthetic-session",
      "Synthetic",
      TaskProfile::Manager,
    )));
    let read: crate::master_queue::ContextStateFn = Arc::new(|_, meta| {
      Box::pin(async move {
        let tokens = (meta.backend == "synthetic-updated-backend").then_some(17);
        Ok((tokens, None))
      })
    });
    let context_state =
      turn_context_state(Some(read), "synthetic-session".to_string(), Arc::clone(&session_meta));

    session_meta.lock().unwrap().backend = "synthetic-updated-backend".to_string();

    assert_eq!(context_state().await.unwrap(), (Some(17), None));
  }

  #[test]
  fn a_vertex_policy_refusal_turn_reports_its_own_error_not_an_authentication_failure() {
    let refusal = "Failed to authenticate. API Error: 403 litellm.BadRequestError: Vertex_ai_betaException \
                   BadRequestError - Request rejected in accordance with our terms of use and policies.";
    let (message, failure) =
      charliebot_agents::policy_refusal::report_exit_error(Some(refusal.to_string()), None);
    let mut extras = Map::new();
    add_auto_failure_extras(message.as_deref(), failure, None, &mut extras);
    assert_eq!(extras[FINISH_FAILURE_REASON], json!("access_refused"));
    assert_eq!(extras[FINISH_POLICY_REFUSED], json!(true));
    assert!(
      !extras[FINISH_ERROR_MESSAGE].to_string().contains("Failed to authenticate"),
      "{extras:?}"
    );
  }

  #[tokio::test]
  async fn idle_argv_matches_the_master_turn_except_for_wait_guard_and_json_mode() {
    let root = tempfile::tempdir().unwrap();
    let account_dir = root.path().join("account-a");
    test_fixtures::write_login(&account_dir);
    test_fixtures::write_transcript(&account_dir, CC_SESSION_ID);
    let tasks = test_fixtures::claude_tasks(
      &root.path().join("home"),
      &test_fixtures::claude_config(Some(account_dir.as_path())),
    );
    let features = &tasks.features;
    let queue = Arc::clone(&tasks.queue);
    let meta = test_fixtures::manager_session(
      features,
      "idle_argv_matches_the_master_turn_except_for_wait_guard_and_json_mode",
      "fable",
      Some("acct-a"),
      CC_SESSION_ID,
    )
    .await;
    let cfg = features.config.get().unwrap();
    let option = cfg.get_backend_option("fable").unwrap().clone();
    let item = test_fixtures::work_item(&queue, features, meta.clone());
    let ctx = turn_launch_context(
      Arc::clone(&queue) as Arc<dyn RunTracking>,
      &item,
      option.clone(),
      root.path().join("session"),
      Some(CC_SESSION_ID.to_string()),
    )
    .unwrap();

    // The master turn path, as TurnProcess::run builds one process of a turn.
    let lifecycle = ClaudeCodeLifecycle::new();
    lifecycle.bind_pool(Arc::clone(&tasks.pool)).unwrap();
    let launch = lifecycle.place(&ctx).await.unwrap();
    let (extra_flags, resume_session_id) =
      build_extra_flags(features, &option, &launch, &item).unwrap();
    let launch_args = LaunchArgs {
      extra_flags,
      buffer_limit: Some(subprocess_buffer_bytes(&cfg).unwrap()),
      instructions_content: item.task_instructions.clone(),
      instructions_file: None,
      resume_session_id,
      log_dir: Some(root.path().join("run")),
      cgroup_session_id: Some(meta.id.clone()),
      remote_launch: None,
      backend_kwargs: launch
        .backend_kwargs
        .iter()
        .filter(|(key, _)| key.as_str() != "extra_flags")
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect(),
      manager_turn: false,
    };
    let turn =
      backend_types::build_backend(Arc::clone(&features.hooks), &option, &cfg, launch_args)
        .unwrap();
    let expected = turn.backend.build_command(&item.user_content).unwrap();

    // The idle path, as the trigger path builds its process for the same account.
    let account =
      claude_accounts::account_by_label(&cfg, launch.account_label.as_deref()).unwrap().unwrap();
    let identity = IdleProcessIdentity {
      session_id: meta.id.clone(),
      cc_session_id: CC_SESSION_ID.to_string(),
      run_kind: RunKind::ManagerTurn,
    };
    let (argv, _env) = claude_idle_run::build_idle_process(
      Arc::clone(&features.hooks),
      &cfg,
      &option,
      &account,
      identity,
      &Env::new(),
    )
    .unwrap();

    let settings_index = expected.iter().position(|value| value == "--settings").unwrap();
    let turn_settings: Value = serde_json::from_str(&expected[settings_index + 1]).unwrap();
    let idle_settings: Value = serde_json::from_str(&argv[settings_index + 1]).unwrap();
    assert!(turn_settings.pointer("/hooks/PreToolUse").is_some());
    assert_eq!(
      idle_settings.pointer("/hooks/PreToolUse"),
      Some(&serde_json::json!([{
        "matcher": "Bash",
        "hooks": [{"type": "command", "command": "charliebot foreground-cap"}]
      }])),
      "the idle process carries the foreground cap and no guard"
    );

    let mut comparable_expected = expected.clone();
    comparable_expected[settings_index + 1] = idle_settings.to_string();
    let format_index =
      comparable_expected.iter().position(|value| value == "--input-format").unwrap();
    assert_eq!(
      &expected[format_index..format_index + 3],
      &["--input-format", "stream-json", "--replay-user-messages"]
    );
    assert!(!argv.iter().any(|value| value == "--input-format"));
    assert_eq!(
      argv,
      [&comparable_expected[..format_index], &comparable_expected[format_index + 3..]].concat()
    );
  }
}

//! Per-session queue for serialized manager turns.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, Weak};

use crate::completion::TaskCompletion;
use anyhow::{Context, anyhow};
use charliebot_agents::agent_environment;
use charliebot_agents::backend_pool::BackendPool;
use charliebot_agents::transport::cgroup::SessionCgroupConfig;
use charliebot_agents::transport::turn_weight::TurnWeight;
use charliebot_agents::usage::SessionUsage;
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::event_types;
use charliebot_services::backend::{
  BackendLifecycle, EmitFn, Env, IdleArmContext, IdleStartGate, SessionContextStateFn,
};
use charliebot_services::hooks::FeatureContext;
use charliebot_store::metadata::{NATIVE_BACKEND, SessionMetadata, UtcDateTime};
use charliebot_store::run_logs;
use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use tokio::sync::watch::Sender;
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;

use crate::autonamer;
use crate::master_run;
use crate::master_run::{TurnCancelled, TurnLetGo};
use crate::master_state::{MasterResumeRequest, MasterTurnRequest, WorkItem};
use crate::running_changed::broadcast_running_changed;
use crate::session_conversations::SessionConversations;
use crate::turn_hooks;
use crate::turn_hooks::Checkpoint;

pub use crate::master_state::{
  AfterRoundFn, ContextStateFn, MarkUnreadFn, PersistAccountLabelFn, PersistAndBroadcastFn,
  PersistNativeIdFn, SessionCallbacks, TaskTreeActivityFn,
};
use crate::master_state::{LiveConversation, RequestIdentity, RunTracking};

#[derive(Default)]
struct QueueState {
  session_queues: HashMap<String, VecDeque<WorkItem>>,
  session_consumers: HashMap<String, JoinHandle<()>>,
  consumer_cancel: HashMap<String, Sender<bool>>,
  /// The sessions whose consumer is running a turn. Only the session key matters: the running turn's input ids live on
  /// its work item and its `master_done`, not in the queue.
  current_items: HashSet<String>,
  idle_reservations: HashMap<String, Sender<bool>>,
  running_turns: HashMap<String, Arc<Mutex<SessionMetadata>>>,
  shutdown: bool,
}

/// The idle compaction runner: `claude_compaction::run_compaction` in production.
pub use charliebot_services::backend::CompactionRunFn;

/// Owns per-session queues, consumers, current work items, and running turns.
pub struct MasterQueue {
  state: Mutex<QueueState>,
  backend_pool: Arc<BackendPool>,
  /// The server-wide session usage owner the context state reads.
  usage: Arc<SessionUsage>,
  /// The idle compaction runner tests install; the round's backend supplies its own when this is `None`.
  pub(crate) compaction: Option<CompactionRunFn>,
  pub conversations: SessionConversations,
}

struct PersistedAccountLabel {
  label: String,
  read_back: Option<Option<String>>,
}

impl MasterQueue {
  pub fn new(backend_pool: Arc<BackendPool>, usage: Arc<SessionUsage>) -> Self {
    Self {
      state: Mutex::new(QueueState::default()),
      backend_pool,
      usage,
      compaction: None,
      conversations: Default::default(),
    }
  }

  /// The queue with the idle compaction runner the trigger path starts. Tests replace only the runner.
  pub fn with_compaction_runner(
    backend_pool: Arc<BackendPool>,
    usage: Arc<SessionUsage>,
    compaction: CompactionRunFn,
  ) -> Self {
    Self {
      state: Mutex::new(QueueState::default()),
      backend_pool,
      usage,
      compaction: Some(compaction),
      conversations: Default::default(),
    }
  }

  /// The time of the session's last model request, as the context usage reads it.
  pub fn last_request_at(
    &self,
    session_id: &str,
    metadata: &SessionMetadata,
  ) -> anyhow::Result<Option<UtcDateTime>> {
    Ok(self.usage.context_state(session_id, metadata)?.1)
  }

  pub fn session_callbacks(
    self: &Arc<Self>,
    features: Arc<FeatureContext>,
    completion: Arc<TaskCompletion>,
    task_tree_activity: TaskTreeActivityFn,
  ) -> SessionCallbacks {
    let persist_and_broadcast = persist_and_broadcast_of(&features);
    let unread_features = Arc::clone(&features);
    let mark_unread = Arc::new(move |session_id: String| {
      let features = Arc::clone(&unread_features);
      Box::pin(async move {
        features.store.mark_unread(&session_id).await?;
        Ok(())
      }) as BoxFuture<'static, anyhow::Result<()>>
    });
    let anchor_features = Arc::clone(&features);
    let persist_cc_session_id =
      Arc::new(move |session_id: String, value: String, native_backend: Option<String>| {
        let features = Arc::clone(&anchor_features);
        Box::pin(async move {
          Ok(
            features
              .store
              .persist_cc_session_id(&session_id, &value, native_backend.as_deref())
              .await?,
          )
        }) as BoxFuture<'static, anyhow::Result<Option<String>>>
      });
    let account_features = Arc::clone(&features);
    let persist_account_label = Arc::new(move |session_id: String, label: String| {
      let features = Arc::clone(&account_features);
      Box::pin(async move { Ok(features.store.persist_account_label(&session_id, &label).await?) })
        as BoxFuture<'static, anyhow::Result<Option<String>>>
    });
    let usage = Arc::clone(&self.usage);
    let context_state = Arc::new(move |session_id: String, session_meta: SessionMetadata| {
      let usage = Arc::clone(&usage);
      Box::pin(async move { Ok(usage.context_state(&session_id, &session_meta)?) })
        as BoxFuture<'static, anyhow::Result<(Option<i64>, Option<UtcDateTime>)>>
    });
    let after_features = Arc::clone(&features);
    let pool = Arc::clone(&self.backend_pool);
    let after_round = Arc::new(move |cfg: Arc<CharlieBotConfig>, session_id: String| {
      let features = Arc::clone(&after_features);
      let pool = Arc::clone(&pool);
      Box::pin(async move { autonamer::name_after_round(&features, &cfg, &session_id, pool).await })
        as BoxFuture<'static, anyhow::Result<()>>
    });
    SessionCallbacks {
      features,
      completion,
      pool: Arc::clone(&self.backend_pool),
      persist_and_broadcast,
      mark_unread,
      persist_cc_session_id,
      persist_account_label: Some(persist_account_label),
      context_state: Some(context_state),
      task_tree_activity,
      after_round: Some(after_round),
    }
  }

  pub async fn run_message(
    self: &Arc<Self>,
    request: MasterTurnRequest,
  ) -> anyhow::Result<Option<String>> {
    let MasterTurnRequest {
      cfg,
      session_meta,
      user_content,
      callbacks,
      user_event_ids,
      task_instructions,
      task_run,
      on_task_spawn,
      on_task_finish,
      backend_option,
      extra_claude_flags,
      uploaded_files,
      extra_env,
    } = request;
    let features = Arc::clone(&callbacks.features);
    let session_dir = cfg.sessions_dir().join(&session_meta.id);
    tokio::fs::create_dir_all(&session_dir)
      .await
      .with_context(|| format!("creating session directory {}", session_dir.display()))?;
    features.hooks.before_turn(&session_meta, &cfg, &features).await?;
    let (completion, result) = oneshot::channel();
    let (_cancel_sender, cancel) = watch::channel(false);
    let item = WorkItem {
      cfg,
      session_meta: Arc::new(Mutex::new(session_meta)),
      user_content,
      callbacks,
      backend_option,
      extra_claude_flags,
      task_run,
      user_event_ids,
      uploaded_files,
      resume_record: None,
      resume_is_alive: None,
      task_instructions: Some(task_instructions),
      on_task_spawn,
      on_task_finish,
      extra_env,
      cancel,
      completion: Some(completion),
    };
    self.enqueue_and_notify(item).await?;
    result.await.context("manager turn consumer stopped before returning its result")?
  }

  pub async fn enqueue_master_resume(
    self: &Arc<Self>,
    request: MasterResumeRequest,
  ) -> anyhow::Result<oneshot::Receiver<anyhow::Result<Option<String>>>> {
    let MasterResumeRequest {
      cfg,
      session_meta,
      record,
      callbacks,
      is_alive,
      task_run,
      on_task_spawn,
      on_task_finish,
      extra_env,
      backend_option,
    } = request;
    let (completion, result) = oneshot::channel();
    let (_cancel_sender, cancel) = watch::channel(false);
    let item = WorkItem {
      cfg,
      session_meta: Arc::new(Mutex::new(session_meta)),
      user_content: String::new(),
      callbacks,
      backend_option: Some(backend_option),
      extra_claude_flags: None,
      task_run,
      user_event_ids: record.user_event_ids.clone(),
      uploaded_files: None,
      resume_record: Some(record),
      resume_is_alive: Some(is_alive),
      task_instructions: None,
      on_task_spawn,
      on_task_finish,
      extra_env,
      cancel,
      completion: Some(completion),
    };
    self.enqueue_and_notify(item).await?;
    Ok(result)
  }

  /// Whether the session has a manager turn running or waiting in the queue.
  pub fn session_is_busy(&self, session_id: &str) -> bool {
    let state = self.state.lock().expect("master queue mutex is not poisoned");
    state.current_items.contains(session_id)
      || state.session_queues.get(session_id).is_some_and(|queue| !queue.is_empty())
      || state.idle_reservations.contains_key(session_id)
  }

  /// Arms `session_id`'s idle compaction from its stored last request time, at server start. The timing is the round
  /// end's own arm path (`ClaudeCodeLifecycle::arm_idle_compaction`), so a restart arms what the round would have.
  pub(crate) async fn arm_idle_for_session(
    self: &Arc<Self>,
    features: Arc<FeatureContext>,
    cfg: Arc<CharlieBotConfig>,
    session_id: &str,
    session_backend: &str,
    backend_id: &str,
  ) -> anyhow::Result<()> {
    let persist_and_broadcast = persist_and_broadcast_of(&features);
    arm_idle_compaction(
      features,
      Arc::downgrade(self),
      cfg,
      session_id.to_string(),
      session_backend.to_string(),
      backend_id.to_string(),
      persist_and_broadcast,
    )
    .await
  }

  /// Reserve an idle-compaction start only while no session turn is running or queued.
  pub(crate) fn reserve_idle_compaction(&self, session_id: &str) -> bool {
    let mut state = self.state.lock().expect("master queue mutex is not poisoned");
    let busy = state.current_items.contains(session_id)
      || state.session_queues.get(session_id).is_some_and(|queue| !queue.is_empty())
      || state.idle_reservations.contains_key(session_id);
    if busy {
      return false;
    }
    let (sender, _receiver) = watch::channel(true);
    state.idle_reservations.insert(session_id.to_string(), sender);
    true
  }

  fn release_idle_compaction_reservation(&self, session_id: &str) {
    if let Some(sender) = self
      .state
      .lock()
      .expect("master queue mutex is not poisoned")
      .idle_reservations
      .remove(session_id)
    {
      sender.send_replace(false);
    }
  }

  async fn wait_for_idle_compaction_reservation(&self, session_id: &str) -> anyhow::Result<()> {
    loop {
      let receiver = self
        .state
        .lock()
        .expect("master queue mutex is not poisoned")
        .idle_reservations
        .get(session_id)
        .map(Sender::subscribe);
      let Some(mut receiver) = receiver else {
        return Ok(());
      };
      while *receiver.borrow() {
        receiver.changed().await.context("waiting for idle compaction start reservation")?;
      }
    }
  }

  /// Cancel every per-session consumer at server stop.
  pub async fn shutdown(&self) -> anyhow::Result<()> {
    let handles = {
      let mut state = self.state.lock().expect("master queue mutex is not poisoned");
      state.shutdown = true;
      for cancel in state.consumer_cancel.values() {
        cancel.send_replace(true);
      }
      std::mem::take(&mut state.session_consumers).into_values().collect::<Vec<_>>()
    };
    for handle in handles {
      handle.await.context("joining a master queue consumer")?;
    }
    Ok(())
  }

  async fn enqueue_and_notify(self: &Arc<Self>, item: WorkItem) -> anyhow::Result<()> {
    let session_id = item.session_metadata().id;
    let resumed_start = item.resume_record.as_ref().map(|record| record.started_at);
    let callbacks = item.callbacks.clone();
    let (thinking_since, created) = {
      let mut state = self.state.lock().expect("master queue mutex is not poisoned");
      if state.shutdown {
        return Err(anyhow!("master queue shutdown has started"));
      }
      let (thinking_since, created) = callbacks
        .features
        .store
        .mark_busy(&session_id, resumed_start.unwrap_or_else(UtcDateTime::now))?;
      state.session_queues.entry(session_id.clone()).or_default().push_back(item);
      if !state.session_consumers.contains_key(&session_id) {
        let (cancel_sender, cancel) = watch::channel(false);
        state.consumer_cancel.insert(session_id.clone(), cancel_sender);
        let queue = Arc::clone(self);
        let task_session = session_id.clone();
        let handle =
          tokio::spawn(async move { queue.session_consumer(task_session, cancel).await });
        state.session_consumers.insert(session_id.clone(), handle);
      }
      (thinking_since, created)
    };
    if created {
      broadcast_running_changed(&callbacks.features.store, &session_id, true, Some(thinking_since))
        .await?;
    }
    Ok(())
  }

  /// Drain the session's queue, then retire this consumer. A queue that is empty after a turn ends the consumer, so the
  /// busy interval closes when the last turn finishes.
  async fn session_consumer(self: Arc<Self>, session_id: String, cancel: watch::Receiver<bool>) {
    let mut last_cc_session_id: Option<String> = None;
    let mut last_account_label: Option<String> = None;
    let mut last_turn: Option<SessionCallbacks> = None;
    let retired = loop {
      let mut item = {
        let mut state = self.state.lock().expect("master queue mutex is not poisoned");
        match state.session_queues.get_mut(&session_id).and_then(VecDeque::pop_front) {
          Some(item) => {
            state.current_items.insert(session_id.clone());
            state.running_turns.insert(session_id.clone(), Arc::clone(&item.session_meta));
            last_turn = Some(item.callbacks.clone());
            item
          }
          // The consumer pops its first item before it can retire: the enqueue that spawned it pushed that item.
          None => {
            let turn =
              last_turn.as_ref().expect("a consumer pops an item before it retires").clone();
            drop(state);
            let active = (turn.task_tree_activity)(&session_id).map(|(active, _)| active);
            let mut state = self.state.lock().expect("master queue mutex is not poisoned");
            match state.session_queues.get_mut(&session_id).and_then(VecDeque::pop_front) {
              Some(item) => {
                state.current_items.insert(session_id.clone());
                state.running_turns.insert(session_id.clone(), Arc::clone(&item.session_meta));
                last_turn = Some(item.callbacks.clone());
                item
              }
              None => {
                self.conversations.end_turn(&session_id);
                break Self::retire_locked(&mut state, &session_id, &turn, active);
              }
            }
          }
        }
      };
      item.cancel = cancel.clone();

      let outcome = self
        .process_item(&session_id, &mut item, &mut last_cc_session_id, &mut last_account_label)
        .await;
      {
        let mut state = self.state.lock().expect("master queue mutex is not poisoned");
        state.current_items.remove(&session_id);
        state.running_turns.remove(&session_id);
        self.conversations.end_turn(&session_id);
      }
      if let Err(error) = outcome {
        if error.downcast_ref::<TurnLetGo>().is_none()
          && error.downcast_ref::<TurnCancelled>().is_none()
        {
          tracing::error!(target: "charliebot_tasks", session = %session_id, error = %error, "session_consumer_item_error");
        }
        if let Some(completion) = item.completion.take() {
          let _ = completion.send(Err(error));
        }
      } else if *cancel.borrow()
        && let Some(completion) = item.completion.take()
      {
        let _ = completion.send(Err(anyhow!("manager turn cancelled during server shutdown")));
      }
      if *cancel.borrow() {
        let turn = last_turn.as_ref().expect("a consumer pops an item before it retires");
        break self.retire(&session_id, turn);
      }
    };

    let (callbacks, active) = retired;
    if let Err(error) = &active {
      tracing::error!(target: "charliebot_tasks", session = %session_id, error = %error, "task_tree_activity_failed");
    }
    let has_running_tasks = active.unwrap_or(false);
    if let Err(error) =
      broadcast_running_changed(&callbacks.features.store, &session_id, has_running_tasks, None)
        .await
    {
      tracing::error!(target: "charliebot_tasks", session = %session_id, error = %error, "master_queue_running_changed_failed");
    }
  }

  /// Retire the session's consumer and clear its busy interval, in one section under the queue mutex with no await.
  /// The caller holds the mutex across its empty-queue check, so an enqueue cannot interleave. It either finds the
  /// queue non-empty and extends this consumer, or finds no consumer and starts one that marks busy again.
  fn retire_locked(
    state: &mut QueueState,
    session_id: &str,
    turn: &SessionCallbacks,
    active: anyhow::Result<bool>,
  ) -> (SessionCallbacks, anyhow::Result<bool>) {
    state.session_consumers.remove(session_id);
    state.consumer_cancel.remove(session_id);
    state.current_items.remove(session_id);
    state.running_turns.remove(session_id);
    let queued = state.session_queues.remove(session_id).unwrap_or_default();
    for mut item in queued {
      if let Some(completion) = item.completion.take() {
        let _ = completion.send(Err(anyhow!("manager turn cancelled during server shutdown")));
      }
    }
    turn.features.store.clear_busy(session_id);
    (turn.clone(), active)
  }

  /// Retire the consumer after a cancelled turn, taking the queue mutex for the retirement section.
  fn retire(
    &self,
    session_id: &str,
    turn: &SessionCallbacks,
  ) -> (SessionCallbacks, anyhow::Result<bool>) {
    let active = (turn.task_tree_activity)(session_id).map(|(active, _)| active);
    self.conversations.end_turn(session_id);
    let mut state = self.state.lock().expect("master queue mutex is not poisoned");
    Self::retire_locked(&mut state, session_id, turn, active)
  }

  async fn process_item(
    self: &Arc<Self>,
    session_id: &str,
    item: &mut WorkItem,
    last_cc_session_id: &mut Option<String>,
    last_account_label: &mut Option<String>,
  ) -> anyhow::Result<()> {
    // Held to the turn's end; every way out of this function but a let-go writes the session's weight back.
    let weight = turn_weight_of(session_id, item)?;
    // A re-attach is queued while its run is live, so the run can end before the item dequeues. An ended run has
    // nothing to resume: the item writes no checkpoint, `master_done` or message, and its waiter gets no turn.
    if item.resume_record.is_some()
      && item
        .callbacks
        .features
        .store
        .run_has_terminal_outcome(session_id, &item.task_run.run_id)?
    {
      tracing::info!(
        target: "charliebot_tasks",
        session = %session_id,
        run_id = %item.task_run.run_id,
        "master_resume_dropped_ended_run"
      );
      if let Some(completion) = item.completion.take() {
        let _ = completion.send(Ok(None));
      }
      return Ok(());
    }
    item.callbacks.features.hooks.settle_idle_compaction(session_id).await?;
    self.wait_for_idle_compaction_reservation(session_id).await?;
    item.callbacks.features.hooks.settle_idle_compaction(session_id).await?;
    refresh_anchors_from_disk(item, last_cc_session_id, last_account_label)?;
    let tracking: Arc<dyn RunTracking> = self.clone();
    let mut continuation = None;
    let (result, ran_backend) = loop {
      let mut result = if item.resume_record.is_some() {
        master_run::resume_cc(Arc::clone(&tracking), item).await?
      } else {
        master_run::run_cc(Arc::clone(&tracking), item, continuation.take()).await?
      };
      // Only the run's first process resumes a recorded process; a continuation is a run_cc of the same conversation.
      item.resume_record = None;
      let ran_backend =
        result.finish_extras.get(NATIVE_BACKEND).and_then(Value::as_str).map(str::to_string);
      if result.let_go || result.cancelled {
        arm_idle_after_round(self, item, session_id, ran_backend).await;
        if result.let_go {
          weight.keep();
          return Err(TurnLetGo.into());
        }
        return Err(TurnCancelled.into());
      }
      if result.finish_extras.get("zero_output").and_then(Value::as_bool) == Some(true) {
        if result.error_msg.is_none() {
          let resume_ref = result.cc_session_id.as_deref().unwrap_or("fresh session");
          let message = format!(
            "Master run produced zero model output (cc_session_id={resume_ref}): the turn settled with an all-zero usage result and no assistant text, thinking, tool use, or manual compaction. The triggering message was left unread. One known cause: opencode message-ID wraparound (LESSONS.md, 2026-08-14)."
          );
          (item.callbacks.persist_and_broadcast)(
            session_id.to_string(),
            charliebot_agents::event_builders::make_error_event(&message),
          )
          .await?;
        }
        result.exit_code = 1;
      }
      if item.task_run.fresh_native_context {
        *last_cc_session_id = None;
      }
      if let Some(cc_session_id) = result.cc_session_id.as_ref().filter(|id| !id.is_empty()) {
        {
          let mut metadata =
            item.session_meta.lock().expect("work item metadata mutex is not poisoned");
          metadata.cc_session_id = Some(cc_session_id.clone());
          if let Some(backend) = &ran_backend {
            metadata.native_backend = Some(backend.clone());
          }
        }
        *last_cc_session_id = Some(cc_session_id.clone());
        let read_back = (item.callbacks.persist_cc_session_id)(
          session_id.to_string(),
          cc_session_id.clone(),
          ran_backend.clone(),
        )
        .await?;
        if read_back.as_deref() != Some(cc_session_id) {
          persist_mismatch(
            item,
            "resume_anchor",
            "Resume anchor",
            cc_session_id,
            read_back.as_deref(),
          )
          .await?;
        }
      }
      let lifecycles = item.callbacks.features.hooks.lifecycles();
      if let Some(account_label) = persist_shared_account_label(
        &item.session_meta,
        &lifecycles,
        session_id,
        item.callbacks.persist_account_label.as_ref(),
      )
      .await?
      {
        *last_account_label = Some(account_label.label.clone());
        if let Some(read_back) = account_label.read_back
          && read_back.as_deref() != Some(account_label.label.as_str())
        {
          persist_mismatch(
            item,
            "account",
            "Account label",
            &account_label.label,
            read_back.as_deref(),
          )
          .await?;
        }
      }

      let features = Arc::clone(&item.callbacks.features);
      let meta = item.session_metadata();
      let has_conversation = meta.cc_session_id.as_deref().is_some_and(|id| !id.is_empty());
      let checkpoint = if turn_hooks::skips_checkpoint(&result.finish_extras) {
        Checkpoint::Finish
      } else {
        turn_hooks::checkpoint(
          &features,
          &item.callbacks.completion,
          session_id,
          &item.task_run.run_id,
          &meta,
          i64::from(result.exit_code),
          has_conversation,
        )
        .await?
      };
      match checkpoint {
        Checkpoint::Finish => break (result, ran_backend),
        Checkpoint::Continue(prompt) => {
          // The continuation resumes the conversation that the previous process persisted.
          item.task_run.fresh_native_context = false;
          item.user_content = prompt.clone();
          continuation = Some(prompt);
        }
      }
    };
    drop(weight);
    // The turn is over, failed or not. Each contribution settles it while the run is still running, so
    // its inputs are still the turn's (`after_turn_end`).
    let turn_metadata = item.session_metadata();
    for contribution in item
      .callbacks
      .features
      .hooks
      .turn_contributions_for(&item.callbacks.features, &turn_metadata)?
    {
      if let Err(error) = contribution.after_turn_end(&item.callbacks.features, session_id).await {
        tracing::error!(
          target: "charliebot_tasks",
          session = %session_id,
          error = %error,
          "turn-end contribution failed"
        );
      }
    }
    arm_idle_after_round(self, item, session_id, ran_backend).await;

    let still_thinking = self
      .state
      .lock()
      .expect("master queue mutex is not poisoned")
      .session_queues
      .get(session_id)
      .is_some_and(|queue| !queue.is_empty());
    let thinking_seconds = if !still_thinking {
      item
        .callbacks
        .features
        .store
        .busy_since(session_id)
        .map(|since| (UtcDateTime::now().into_inner() - since.into_inner()).whole_seconds())
    } else {
      None
    };
    let mut done_event =
      charliebot_agents::event_builders::make_master_done_event(result.exit_code, still_thinking);
    let done_object = done_event.as_object_mut().expect("master_done builder returns an object");
    done_object.insert(event_types::RUN_ID.to_string(), json!(item.task_run.run_id.clone()));
    if !item.user_event_ids.is_empty() {
      done_object.insert(event_types::INPUT_EVENT_IDS.to_string(), json!(item.user_event_ids));
    }
    if let Some(seconds) = thinking_seconds {
      done_object.insert(event_types::THINKING_SECONDS.to_string(), json!(seconds));
    }
    done_object.extend(result.finish_extras.clone());
    let failed_turn_event = done_event.clone();
    let finish_handled = (item.on_task_finish)(
      result.cc_session_id.clone(),
      result.exit_code,
      result.finish_extras.clone(),
      done_event.clone(),
      result.error_msg.clone(),
    )
    .await?;
    if !finish_handled {
      (item.callbacks.persist_and_broadcast)(session_id.to_string(), done_event).await?;
    }
    if turn_hooks::skips_checkpoint(&result.finish_extras) {
      let metadata = item.session_metadata();
      for contribution in
        item.callbacks.features.hooks.turn_contributions_for(&item.callbacks.features, &metadata)?
      {
        if let Err(error) = contribution
          .after_failed_turn(&item.callbacks.features, session_id, &failed_turn_event)
          .await
        {
          tracing::error!(
            target: "charliebot_tasks",
            session = %session_id,
            error = %error,
            "failed-turn contribution failed"
          );
        }
      }
    }
    if let Some(completion) = item.completion.take() {
      let _ = completion.send(Ok(result.cc_session_id.clone()));
    }
    if let Some(after_round) = &item.callbacks.after_round {
      let after_round = Arc::clone(after_round);
      let cfg = Arc::clone(&item.cfg);
      let session_id = session_id.to_string();
      tokio::spawn(async move {
        if let Err(error) = after_round(cfg, session_id.clone()).await {
          tracing::error!(target: "charliebot_tasks", task = %format!("after-round-{session_id}"), error = %error, "after-round callback failed");
        }
      });
    }
    Ok(())
  }
}

/// The turn's hold on its session cgroup's cpu weight, raised when an input of the turn is a message of the user.
fn turn_weight_of(session_id: &str, item: &WorkItem) -> anyhow::Result<TurnWeight> {
  let from_user = item
    .callbacks
    .features
    .store
    .chat_events_by_ids_in_history_order_sync(session_id, &item.user_event_ids)?
    .iter()
    .any(|event| event_types::operator_message_text(event).is_some());
  Ok(TurnWeight::begin(&SessionCgroupConfig::from_config(&item.cfg), session_id, from_user))
}

/// Construct callbacks over the existing session store and an injected task-tree activity read.
pub fn session_callbacks(
  queue: &Arc<MasterQueue>,
  features: Arc<FeatureContext>,
  completion: Arc<TaskCompletion>,
  task_tree_activity: TaskTreeActivityFn,
) -> SessionCallbacks {
  queue.session_callbacks(features, completion, task_tree_activity)
}

/// The writer of one event to a session's stored log and its subscribers.
pub(crate) fn persist_and_broadcast_of(features: &Arc<FeatureContext>) -> PersistAndBroadcastFn {
  let features = Arc::clone(features);
  Arc::new(move |session_id: String, event: Value| {
    let features = Arc::clone(&features);
    Box::pin(async move {
      // The page renders no thinking-token frame, and no reader of the stored log uses the line, so the event is
      // neither appended nor broadcast. The backend's raw run log still keeps it.
      if run_logs::is_thinking_tokens_event(&event) {
        return Ok(());
      }
      features.store.persist_and_broadcast(&session_id, event).await?;
      Ok(())
    }) as BoxFuture<'static, anyhow::Result<()>>
  })
}

/// The base environment of an idle compaction process: the agent base environment, with git confined to the profile home.
pub(crate) fn idle_base_env(
  features: &Arc<FeatureContext>,
  cfg: &CharlieBotConfig,
) -> anyhow::Result<Env> {
  let mut base_env = agent_environment::spawn_base_environment(features)?.values;
  agent_environment::confine_git_to_home(&mut base_env, cfg);
  Ok(base_env)
}

/// Arm the session's idle compaction when a round ends on any exit.
async fn arm_idle_after_round(
  queue: &Arc<MasterQueue>,
  item: &WorkItem,
  session_id: &str,
  ran_backend: Option<String>,
) {
  let Some(backend_id) = ran_backend else {
    item.callbacks.features.hooks.disarm_idle_compaction(session_id);
    return;
  };
  let armed = arm_idle_compaction(
    Arc::clone(&item.callbacks.features),
    Arc::downgrade(queue),
    Arc::clone(&item.cfg),
    session_id.to_string(),
    item.session_metadata().backend,
    backend_id,
    Arc::clone(&item.callbacks.persist_and_broadcast),
  )
  .await;
  if let Err(error) = armed {
    tracing::error!(target: "charliebot_tasks", session = %session_id, error = %error, "claude_idle_compaction_arm_failed");
  }
}

async fn arm_idle_compaction(
  features: Arc<FeatureContext>,
  queue: Weak<MasterQueue>,
  cfg: Arc<CharlieBotConfig>,
  session_id: String,
  session_backend: String,
  backend_id: String,
  persist_and_broadcast: PersistAndBroadcastFn,
) -> anyhow::Result<()> {
  features.hooks.disarm_idle_compaction(&session_id);
  let Some(option) = cfg.get_backend_option(&backend_id).cloned() else {
    return Ok(());
  };
  let lifecycle = features.hooks.lifecycle_for(&option.backend_type)?;
  let queue =
    queue.upgrade().context("master queue disappeared before idle compaction was armed")?;
  let usage = Arc::clone(&queue.usage);
  let context_session_id = session_id.clone();
  let context_state: SessionContextStateFn =
    Arc::new(move |metadata| Ok(usage.context_state(&context_session_id, metadata)?));
  let base_env = idle_base_env(&features, &cfg)?;
  let cwd = cfg.sessions_dir().join(&session_id);
  let emit_session_id = session_id.clone();
  let emit: EmitFn = Arc::new(move |event| {
    let persist = Arc::clone(&persist_and_broadcast);
    let session_id = emit_session_id.clone();
    Box::pin(async move { persist(session_id, event).await })
  });
  let compaction = queue.compaction.clone();
  lifecycle
    .arm_idle_compaction(IdleArmContext {
      features: &features,
      option: &option,
      session_id: &session_id,
      session_backend: &session_backend,
      context_state,
      cwd,
      base_env,
      emit,
      compaction,
      gate: Arc::new(QueueIdleStartGate(Arc::downgrade(&queue))),
    })
    .await
}

/// The queue side of a backend's idle compaction: its start reservation outlives the arm call.
struct QueueIdleStartGate(Weak<MasterQueue>);

impl IdleStartGate for QueueIdleStartGate {
  fn reserve(&self, session_id: &str) -> anyhow::Result<bool> {
    let queue =
      self.0.upgrade().ok_or_else(|| anyhow!("master queue disappeared before idle compaction"))?;
    Ok(queue.reserve_idle_compaction(session_id))
  }

  fn release(&self, session_id: &str) -> anyhow::Result<()> {
    let queue =
      self.0.upgrade().context("master queue disappeared after idle compaction was reserved")?;
    queue.release_idle_compaction_reservation(session_id);
    Ok(())
  }
}

/// The queue's run tracking, as the live turn module reads it.
impl RunTracking for MasterQueue {
  fn record_live_conversation(&self, session_id: &str, conversation: LiveConversation) {
    self.conversations.record_live(session_id, conversation);
  }

  fn record_request(&self, session_id: &str, identity: RequestIdentity) {
    self.conversations.record_request(session_id, identity);
  }

  fn running_turns_except(&self, session_id: &str) -> Vec<SessionMetadata> {
    let metadata = {
      let state = self.state.lock().expect("master queue mutex is not poisoned");
      state
        .running_turns
        .iter()
        .filter(|(running_id, _)| running_id.as_str() != session_id)
        .map(|(_, metadata)| Arc::clone(metadata))
        .collect::<Vec<_>>()
    };
    metadata
      .into_iter()
      .map(|metadata| metadata.lock().expect("running turn metadata mutex is not poisoned").clone())
      .collect()
  }
}

/// Whether one session has a manager turn running or waiting in its queue.
pub fn session_is_busy(queue: &MasterQueue, session_id: &str) -> bool {
  queue.session_is_busy(session_id)
}

fn refresh_anchors_from_disk(
  item: &mut WorkItem,
  last_cc_session_id: &Option<String>,
  last_account_label: &Option<String>,
) -> anyhow::Result<()> {
  let session_id = item.session_metadata().id;
  let fresh = item.callbacks.features.store.read_metadata_fresh(&session_id)?;
  let mut metadata = item.session_meta.lock().expect("work item metadata mutex is not poisoned");
  if let Some(fresh) = fresh {
    if metadata.cc_session_id.is_some() {
      metadata.cc_session_id = fresh.cc_session_id.clone();
    }
    if metadata.native_backend.is_some() {
      metadata.native_backend = fresh.native_backend.clone();
    }
    if let Some(backend_id) = metadata.native_backend.as_deref()
      && let Some(lifecycle) = account_lifecycle(item, backend_id)
      && let Some(label) = lifecycle.account_label(&fresh)
    {
      lifecycle.record_account_label(&mut metadata, Some(&label));
    }
  }
  if let Some(last) = last_cc_session_id.as_ref()
    && metadata.cc_session_id.is_none()
  {
    metadata.cc_session_id = Some(last.clone());
  }
  if let Some(last) = last_account_label.as_deref()
    && let Some(backend_id) = metadata.native_backend.as_deref()
    && let Some(lifecycle) = account_lifecycle(item, backend_id)
    && lifecycle.account_label(&metadata).is_none()
  {
    lifecycle.record_account_label(&mut metadata, Some(last));
  }
  Ok(())
}

fn account_lifecycle(item: &WorkItem, backend_id: &str) -> Option<Arc<dyn BackendLifecycle>> {
  let backend_type = item
    .cfg
    .get_backend_option(backend_id)
    .map(|option| option.backend_type.as_str())
    .or_else(|| item.callbacks.features.hooks.type_for_family_prefix(backend_id))?;
  item.callbacks.features.hooks.lifecycle_for(backend_type).ok()
}

async fn persist_shared_account_label(
  session_meta: &Arc<Mutex<SessionMetadata>>,
  lifecycles: &[Arc<dyn BackendLifecycle>],
  session_id: &str,
  persist: Option<&PersistAccountLabelFn>,
) -> anyhow::Result<Option<PersistedAccountLabel>> {
  let metadata = session_meta.lock().expect("work item metadata mutex is not poisoned").clone();
  // The label's keeper is the first lifecycle that reads one.
  let label = lifecycles.iter().find_map(|lifecycle| lifecycle.account_label(&metadata));
  let Some(label) = label.filter(|label| !label.is_empty()) else {
    return Ok(None);
  };
  let read_back = if let Some(persist) = persist {
    Some(persist(session_id.to_string(), label.clone()).await?)
  } else {
    None
  };
  Ok(Some(PersistedAccountLabel { label, read_back }))
}

async fn persist_mismatch(
  item: &WorkItem,
  source: &str,
  subject: &str,
  written: &str,
  read_back: Option<&str>,
) -> anyhow::Result<()> {
  let session_id = item.session_metadata().id;
  tracing::error!(target: "charliebot_tasks", session = %session_id, written, read_back, "persist_mismatch");
  let message =
    format!("{subject} persist mismatch: wrote {written:?}, read back {read_back:?} from disk");
  (item.callbacks.persist_and_broadcast)(
    session_id,
    json!({"type": event_types::ERROR, "source": source, "message": message}),
  )
  .await
}

#[cfg(test)]
pub(crate) mod tests;

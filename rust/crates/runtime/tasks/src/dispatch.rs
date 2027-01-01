//! Durable task input admission, claims, finishes, and child reports.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};

use charliebot_core::event_types;
use charliebot_core::step_laps::{lap, lap_with};
use charliebot_core::text_repr::{field_text, is_truthy, truthy_field_text};
use charliebot_services::caller_identity::CallerIdentity;
use charliebot_services::hooks::FeatureContext;
use charliebot_services::sequence::{SequenceCompletion, SequenceDispatch};
use charliebot_store::compact::CompactValue;
use charliebot_store::control_events::{ACTOR_AGENT, ACTOR_SYSTEM, ACTOR_USER, REPORT_TO_FIELD};
use charliebot_store::live_append;
use charliebot_store::metadata::{SessionMetadata, TaskProfile, UtcDateTime};
use charliebot_store::run_records::{
  RunKind, RunOutcome, RunOutcomeKind, RunRecord, run_not_found_in_task_text,
};
use charliebot_store::session_fork::CloseReportRedelivery;
use charliebot_store::{
  ChatEvent, ControlGuard, SharedChatEvent, Store, StoreError, StoreHookFuture, StoreResult,
  StructuralBlockers,
};
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};
use tokio::sync::oneshot::Sender;

use crate::midturn_delivery::ClaimEchoedInputs;
use crate::running_changed::broadcast_running_changed;
use crate::turn_merge;

mod admission;
#[cfg(test)]
mod admit_cost_tests;
mod archived_relay;
mod child_report;
mod closed_ancestor;
pub mod deferred_delivery;
mod input_body;
mod message_sent;
mod page_answer;
mod read_ahead;
mod report_hold;
mod wake_retry;

pub(crate) use admission::Admission;
pub use archived_relay::check_session_reopen;
/// The stop-request id of a worker run withheld for low free disk. The withhold is durable: the run
/// never launches again, even after the disk recovers, and the parent re-dispatches the work.
pub use charliebot_store::launch_withheld_stop_request_id;
pub use wake_retry::{WAKE_RETRY_EVERY, WAKE_RETRY_LOG_EVERY};

/// The time a user message's node is lifted to.
fn user_input_time(event: &Value) -> StoreResult<UtcDateTime> {
  let timestamp = event
    .get("timestamp")
    .and_then(Value::as_str)
    .ok_or_else(|| StoreError::new("user input event has no timestamp"))?;
  UtcDateTime::parse(timestamp).map_err(|error| StoreError::new(error.to_string()))
}

const ADMIT_FIELDS: [&str; 8] = [
  event_types::INPUT_ID,
  event_types::REQUEST_ID,
  event_types::UPLOADED_FILES,
  "timestamp",
  event_types::FROM_SESSION,
  event_types::FROM_SESSION_NAME,
  event_types::INPUT_MODE,
  "fields",
];

/// The executor that reserves a run and launches the claimed input batch.
pub trait DispatchExecutor: Send + Sync {
  fn launch<'a>(
    &'a self,
    session_id: &'a str,
    pending_inputs: &'a [ChatEvent],
    launch_run_id: Option<&'a str>,
  ) -> BoxFuture<'a, StoreResult<Option<String>>>;

  /// A run of the session finished successfully on `backend`.
  fn run_succeeded(&self, _session_id: &str, _backend: Option<&str>) {}
}

/// The completion operation that follows a successful durable run finish.
pub trait RunFinishedCompletion: Send + Sync {
  fn after_run_finished<'a>(
    &'a self,
    session_id: &'a str,
    run_id: &'a str,
  ) -> BoxFuture<'a, StoreResult<()>>;
}

/// The armed child-report holds, one pending timer per parent session (`report_hold`). A clone of
/// the dispatcher shares the map, and a successful dispatch retires its timer.
type ReportHolds = Arc<Mutex<HashMap<String, Sender<()>>>>;

/// The task input, run claim, and child report owner over the shared store.
#[derive(Clone)]
pub struct Dispatcher {
  store: Arc<Store>,
  features: Arc<FeatureContext>,
  sequence_completion: Arc<dyn SequenceCompletion>,
  run_completion: Arc<dyn RunFinishedCompletion>,
  /// Shared with the clones that the wake retries hold, so they launch through the installed executor.
  executor: Arc<RwLock<Option<Arc<dyn DispatchExecutor>>>>,
  /// The armed child-report holds, one timer per parent (`report_hold`).
  report_holds: ReportHolds,
}

impl Dispatcher {
  pub(crate) fn store(&self) -> &Store {
    &self.store
  }

  /// Build a dispatcher whose executor can be installed by the execution stage.
  pub fn new(
    store: Arc<Store>,
    features: Arc<FeatureContext>,
    sequence_completion: Arc<dyn SequenceCompletion>,
    run_completion: Arc<dyn RunFinishedCompletion>,
  ) -> Dispatcher {
    Dispatcher {
      store,
      features,
      sequence_completion,
      run_completion,
      executor: Arc::default(),
      report_holds: Arc::default(),
    }
  }

  /// Install the execution adapter used by later dispatch decisions.
  pub fn set_executor(&self, executor: Option<Arc<dyn DispatchExecutor>>) {
    *self.executor.write().expect("dispatcher executor lock is not poisoned") = executor;
  }

  /// Persist one task input, replaying an existing event with the same id.
  pub async fn admit_input(
    &self,
    session_id: &str,
    event_type: &str,
    content: &str,
    actor: &str,
    fields: Value,
  ) -> StoreResult<ChatEvent> {
    let admit = self.admit_input_with_admission(
      session_id,
      event_type,
      content,
      actor,
      fields,
      Admission { relay_from: None, on_admitted: || {} },
    );
    // A user's own send rests only on what the admission reads. Any other input may carry what its sender decided on.
    if event_type == event_types::USER { self.store.narrowed(admit).await } else { admit.await }
  }

  /// Persist one task input as `admit_input` does, calling `admission.on_admitted` only after this
  /// call appends a new event and before it announces the event. A replay with the same request or
  /// input id does not call it.
  pub(crate) async fn admit_input_with_admission<F>(
    &self,
    session_id: &str,
    event_type: &str,
    content: &str,
    actor: &str,
    fields: Value,
    admission: Admission<'_, F>,
  ) -> StoreResult<ChatEvent>
  where
    F: FnOnce() + Send,
  {
    let Admission { relay_from, on_admitted } = admission;
    if !event_types::INPUT_EVENT_TYPES.contains(&event_type) {
      return Err(StoreError::invalid(format!("{event_type} is not a task input type")));
    }
    let fields_object = fields
      .as_object()
      .ok_or_else(|| StoreError::invalid("task input fields must be an object"))?;
    if fields_object.get(event_types::INPUT_MODE).is_some_and(|value| !value.is_null())
      && event_type != event_types::USER
    {
      return Err(StoreError::invalid(format!(
        "input_mode applies to a user message, not to {event_type}"
      )));
    }
    if event_type == event_types::USER && actor != ACTOR_USER {
      return Err(StoreError::forbidden("only verified operator input is a real user message"));
    }
    if event_type == event_types::SCHEDULED_TRIGGER && actor != ACTOR_SYSTEM {
      return Err(StoreError::forbidden(
        "only the server's own scheduler mints scheduled triggers",
      ));
    }
    let fields = admit_fields(&fields)?;
    let collisions: Vec<_> = fields
      .extra_fields
      .keys()
      .filter(|key| {
        charliebot_store::control_events::REQUEST_EVENT_CORE_FIELDS.contains(&key.as_str())
      })
      .cloned()
      .collect();
    if !collisions.is_empty() {
      return Err(StoreError::invalid(format!(
        "fields may not replace core event fields: {}",
        collisions.join(", ")
      )));
    }
    if fields.input_id.is_some() && fields.request_id.is_some() {
      return Err(StoreError::invalid("input_id and request_id are mutually exclusive"));
    }
    input_body::refuse_bodiless(
      event_type,
      content,
      fields.input_id.as_deref().or(fields.request_id.as_deref()),
      fields.uploaded_files.as_deref(),
    )?;

    let closed_items = page_answer::check(&self.features, session_id, event_type, content).await;

    // The node state folds before the lock and loads no log, so the reads under the lock answer from the memo.
    self.store.warm_node_state(session_id)?;
    self.read_ahead_admission(session_id, event_type, relay_from, &fields).await;
    let stored_id = (fields.request_id.as_deref())
      .map(|id| charliebot_store::control_events::stable_request_event_id(session_id, id))
      .or_else(|| fields.input_id.clone());
    lap("load");
    let live_epoch = self.store.live_aggregator_epoch(session_id);
    crate::session_archive::checkpoint(
      crate::session_archive::point::INPUT_BEFORE_ADMISSION,
      session_id,
    )
    .await;
    let mut restore_announcements = Vec::new();
    let event = {
      let lock_holder = self.store.control_lock_holder();
      let named = [session_id];
      let lock = || async {
        Ok(if relay_from.is_some() || event_type == event_types::AGENT_MESSAGE {
          self.store.control_lock_after_tree_index()?.await?
        } else if event_type == event_types::USER {
          self.store.control_lock_for_user().await
        } else {
          self.store.control_lock().await
        })
      };
      let (guard, stored) = self
        .store
        .lock_with_stored_event(session_id, stored_id.as_deref(), || {
          self.store.lock_with_warm_state(&named, lock)
        })
        .await?;
      lap_with("lock", lock_holder);
      let meta = self.store.load_task_meta(session_id).await?;
      let state = self.store.node_state(session_id)?;
      let task_state = state.task_state()?;
      let reopen = self
        .reopen_for_input(session_id, task_state, event_type, relay_from, &fields.extra_fields)
        .await?;
      self.authorize_agent_message(&meta, event_type, fields.from_session.as_deref())?;
      lap("state");
      let mut event_id = fields.input_id.clone();
      if let Some(request_id) = fields.request_id.as_deref() {
        let stable_id =
          charliebot_store::control_events::stable_request_event_id(session_id, request_id);

        let extra_fields = Value::Object(fields.extra_fields.clone());
        if let Some(existing) = charliebot_store::control_events::replay_request_event(
          stored.iter(),
          &stable_id,
          request_id,
          event_type,
          content,
          Some(&extra_fields),
        )? {
          guard.release().await?;
          return Ok(existing.into());
        }
        event_id = Some(stable_id);
      } else if let Some(existing) = stored {
        guard.release().await?;
        return Ok(existing);
      }
      lap("replay");
      // A user message reopens an archived chain (`restore_chain_locked`). A worker that finished on its own (completed
      // or cancelled) is not reopened: it is refused after the replay lookups, so a retry of an admitted message still
      // returns its event, and before the restore, so no input is queued.
      if task_state != "open" && meta.profile == TaskProfile::Worker && task_state != "archived" {
        return Err(StoreError::forbidden(finished_worker_refusal(session_id, task_state)));
      }
      // A cold-read worker refuses a user message in every state, so it is checked before the
      // restore as well.
      crate::cold_read_input::refuse_user_message(&meta, event_type)?;
      let mut payload = vec![("content".to_string(), Value::String(content.to_string()))];
      if let Some(request_id) = fields.request_id.as_deref() {
        payload.push((event_types::REQUEST_ID.to_string(), Value::String(request_id.to_string())));
      }
      if let Some(uploaded_files) = fields.uploaded_files.as_ref().filter(|files| !files.is_empty())
      {
        payload
          .push((event_types::UPLOADED_FILES.to_string(), Value::Array(uploaded_files.clone())));
      }
      if let Some(from_session) = fields.from_session.as_deref() {
        payload
          .push((event_types::FROM_SESSION.to_string(), Value::String(from_session.to_string())));
      }
      if let Some(from_session_name) = fields.from_session_name.as_deref() {
        payload.push((
          event_types::FROM_SESSION_NAME.to_string(),
          Value::String(from_session_name.to_string()),
        ));
      }
      if let Some(input_mode) = fields.input_mode.as_deref() {
        payload.push((event_types::INPUT_MODE.to_string(), Value::String(input_mode.to_string())));
      }
      payload.extend(fields.extra_fields.clone());
      closed_items.stamp(&mut payload);
      let mut event = charliebot_store::control_events::build_control_event(
        event_type,
        actor,
        session_id,
        event_id.as_deref(),
        None,
        payload,
      );
      if let Some(timestamp) = fields.timestamp.as_deref() {
        event["timestamp"] = Value::String(timestamp.to_string());
      }
      if let Some((reopen_actor, reason)) = reopen {
        let request_id = event
          .get("id")
          .and_then(Value::as_str)
          .ok_or_else(|| StoreError::new("admitted input event has no id"))?;
        let (_restored, announcements) = self
          .sequence_completion
          .restore_chain_locked(&guard, session_id, request_id, reopen_actor, reason)
          .await?;
        restore_announcements = announcements;
        lap("reopen");
      }
      // A real user message is the one input that reorders the sidebar. It lifts only the node it
      // was sent to, to the event's time, and never backward. Rows order by updated_at, so that
      // node moves to the front of its siblings while its parent and ancestors keep their places.
      // The time is read here, so a message without a usable one is refused before it is stored.
      let lift_to =
        if event_type == event_types::USER { Some(user_input_time(&event)?) } else { None };
      let finish = self.store.append_input(&guard, session_id, event).await?;
      lap("append");
      guard.release().await?;
      lap("durable");
      // The lift replaces `metadata.json`, a disk write that can stall, so it runs with the control lock free. It is
      // still after the archived-chain restore above, so a message to an archived node lifts the reopened node. The
      // append's task_tree_changed notice may have had the browser read the old order, so a second notice follows.
      // The message is stored by now: a failed lift is logged, because an error here would report a stored message
      // as unsent, and the replay of a retry does not lift. The next message lifts the node.
      if let Some(when) = lift_to {
        match self.lift_user_message_node(session_id, when).await {
          Ok(()) => self.store.notify_task_tree_changed(session_id).await,
          Err(error) => tracing::error!(session_id, %error, "user_message_lift_failed"),
        }
        lap("lift");
      }
      finish()?
    };
    on_admitted();
    for hook in &self.features.hooks.stored_input_hooks {
      let hook = Arc::clone(hook);
      let input = event.clone();
      tokio::spawn(async move { hook(input).await });
    }
    closed_items.notify(&self.features, session_id).await;
    for (node_id, reopened, reopen_epoch) in restore_announcements {
      live_append::announce_without_cold_build(&self.store, &node_id, &reopened, reopen_epoch)
        .await?;
    }
    live_append::announce_without_cold_build(&self.store, session_id, &event, live_epoch).await?;
    lap("announce");
    Ok(event)
  }

  fn authorize_agent_message(
    &self,
    meta: &SessionMetadata,
    event_type: &str,
    from_session: Option<&str>,
  ) -> StoreResult<()> {
    if event_type != event_types::AGENT_MESSAGE || meta.profile != TaskProfile::Worker {
      return Ok(());
    }
    if from_session != meta.task_parent_id.as_deref() {
      return Err(StoreError::forbidden(format!(
        "agent messages to worker task {} must come from its parent task {}; this message names sender {}",
        meta.id,
        meta.task_parent_id.as_deref().unwrap_or("None"),
        from_session.unwrap_or("None")
      )));
    }
    self.store.check_task_authorization(from_session.unwrap_or(""))?;
    Ok(())
  }

  /// Lift only the node a real user message was sent to, forward only, so its parent and ancestors
  /// keep their sidebar places.
  async fn lift_user_message_node(&self, session_id: &str, when: UtcDateTime) -> StoreResult<()> {
    self.store.update_thinking_state(session_id, when).await?;
    self.store.refresh_tree_index_input(session_id)?;
    Ok(())
  }

  pub(crate) fn features(&self) -> &FeatureContext {
    &self.features
  }

  /// Return the pending inputs that ask for a turn: every pending input but the deferred ones
  /// (`deferred_delivery`).
  pub fn pending_inputs(&self, session_id: &str) -> StoreResult<Vec<ChatEvent>> {
    Ok(deferred_delivery::waking(self.all_pending_inputs(session_id)?))
  }

  /// The pending inputs a round may claim: all but the ones a listener move holds back (`Store::hold_inputs`). A close
  /// or an archive reads every pending input instead.
  pub(crate) fn claimable_inputs(&self, session_id: &str) -> StoreResult<Vec<ChatEvent>> {
    let mut inputs = self.all_pending_inputs(session_id)?;
    inputs.retain(|event| {
      !event.get("id").and_then(CompactValue::as_str).is_some_and(|id| self.store.input_held(id))
    });
    Ok(inputs)
  }

  /// The claimable inputs that ask for a turn (`pending_inputs`, without the held ones).
  pub(crate) fn claimable_turn_inputs(&self, session_id: &str) -> StoreResult<Vec<ChatEvent>> {
    Ok(deferred_delivery::waking(self.claimable_inputs(session_id)?))
  }

  /// Return the task's currently pending input facts from the durable boundary and run records,
  /// deferred ones included.
  pub fn all_pending_inputs(&self, session_id: &str) -> StoreResult<Vec<ChatEvent>> {
    let facts = self.store.node_state(session_id)?;
    let task = facts.task()?;
    if task.boundary_index.is_none() && task.imported_pending_ids.is_empty() {
      return Err(charliebot_store::task_node_absence::not_a_task_tree_node(session_id));
    }
    // Claimed inputs only remove candidates, so with none the run listing can matter only through
    // an unknown outcome.
    if task.input_candidates.is_empty() && !facts.runs.has_unknown_outcome() {
      return Ok(Vec::new());
    }
    let run_records = self.store.list_run_records_sync(session_id)?;
    let mut claimed = HashSet::new();
    for run in run_records {
      let launched = run.pid.is_some() || facts.runs.terminal_outcome(&run.id)?.is_some();
      // A run withheld for low disk keeps its inputs claimed: the parent re-dispatches them, and no
      // later batch runs them.
      let withheld =
        facts.runs.stop_requested(&run.id, Some(&launch_withheld_stop_request_id(&run.id)));
      if !launched && !withheld && facts.runs.stop_requested(&run.id, None) {
        continue;
      }
      claimed.extend(run.input_event_ids);
    }
    Ok(deduplicate_pending_inputs(
      task.input_candidates.iter(),
      &task.confirmed_input_ids,
      &claimed,
    ))
  }

  /// Return the structural blocker for this task's pending inputs.
  pub fn pending_input_blockers(&self, session_id: &str) -> StoreResult<Vec<String>> {
    let pending = self.pending_inputs(session_id)?;
    if pending.is_empty() {
      return Ok(Vec::new());
    }
    Ok(vec![unprocessed_input_blocker(&pending)])
  }

  /// Bind an exact pending batch to a queued run while the caller holds the control lock.
  pub fn claim_input_batch_locked(
    &self,
    guard: &ControlGuard,
    session_id: &str,
    run_id: &str,
    input_ids: Option<&[String]>,
  ) -> StoreResult<Vec<String>> {
    let run = self
      .store
      .read_run_sync(session_id, run_id)?
      .ok_or_else(|| StoreError::not_found(run_not_found_in_task_text(run_id, session_id)))?;
    let state = self.store.node_state(session_id)?;
    if state.runs.terminal_outcome(run_id)?.is_some() {
      return Err(StoreError::conflict(vec![format!(
        "run {run_id} already finished; it claims no new inputs"
      )]));
    }
    if run.pid.is_some() {
      return Err(StoreError::conflict(vec![format!(
        "run {run_id} already launched; it owns its bound batch"
      )]));
    }
    if state.runs.stop_requested(run_id, None) {
      return Err(StoreError::conflict(vec![format!(
        "run {run_id} has a durable stop request; it never launches"
      )]));
    }
    let claimable = turn_merge::claimed_at_start(&self.claimable_inputs(session_id)?);
    let batch = match input_ids {
      None => claimable,
      Some(input_ids) => {
        let unknown =
          input_ids.iter().filter(|id| !claimable.contains(id)).cloned().collect::<Vec<_>>();
        if !unknown.is_empty() {
          return Err(StoreError::conflict(vec![inputs_not_pending_conflict(
            session_id, &unknown,
          )]));
        }
        input_ids.to_vec()
      }
    };
    self.store.claim_input_events_locked(guard, session_id, run_id, &batch)?;
    Ok(batch)
  }

  /// Append the still-pending USER events that this launched Run echoed
  /// (`claim_echoed_user_inputs`). The caller decides which Runs take live input
  /// (`midturn_delivery::claim_finish_inputs`).
  pub async fn claim_echoed_user_inputs(
    &self,
    session_id: &str,
    run_id: &str,
    echoed_ids: &HashSet<String>,
  ) -> StoreResult<Vec<String>> {
    let _run_lists = self.store.hold_session_run_lists(session_id);
    // Warm the run listing outside the lock; the in-lock read answers from the held listing.
    let _ = self.store.list_run_records_sync(session_id)?;
    let _run_lock = self.store.run_lock(session_id, run_id).await;
    let guard = self.store.control_lock_with_facts(&[session_id]).await?;
    let run = self
      .store
      .read_run_sync(session_id, run_id)?
      .ok_or_else(|| StoreError::not_found(run_not_found_in_task_text(run_id, session_id)))?;
    let facts = self.store.node_state(session_id)?;
    if facts.runs.has_terminal_fact(run_id) {
      return Err(StoreError::conflict(vec![format!(
        "run {run_id} already finished; it claims no new inputs"
      )]));
    }
    if run.pid.is_none() {
      return Err(StoreError::conflict(vec![format!(
        "run {run_id} has no launched process to echo inputs"
      )]));
    }
    if facts.runs.stop_requested(run_id, None) {
      return Ok(Vec::new());
    }
    let claimed = run.input_event_ids.iter().cloned().collect::<HashSet<_>>();
    let appended = self
      .pending_inputs(session_id)?
      .into_iter()
      .filter(|event| {
        let id =
          event.get("id").and_then(CompactValue::as_str).map_or("None".to_string(), str::to_string);
        event.get("type").and_then(CompactValue::as_str) == Some(event_types::USER)
          && echoed_ids.contains(&id)
          && !claimed.contains(&id)
      })
      .map(|event| {
        event.get("id").and_then(CompactValue::as_str).map_or("None".to_string(), str::to_string)
      })
      .collect::<Vec<_>>();
    if appended.is_empty() {
      guard.release().await?;
      return Ok(Vec::new());
    }
    self.store.claim_input_events_locked(&guard, session_id, run_id, &appended)?;
    guard.release().await?;
    Ok(appended)
  }

  /// The decision behind `dispatch_pending` (`report_hold`), which also ends a parent's hold.
  async fn dispatch_inputs(&self, session_id: &str) -> StoreResult<Value> {
    // A dispatch lists the session's run records in several steps (the claimed-input check, the
    // queued-run scan, the claim); the session hold reads them once and answers the later steps
    // from that listing.
    let _run_lists = self.store.hold_session_run_lists(session_id);
    let meta = self.store.load_task_meta(session_id).await?;
    let pending = self.claimable_turn_inputs(session_id)?;
    lap("pending");
    let mut decision = Map::from_iter([
      ("session_id".to_string(), Value::String(session_id.to_string())),
      ("pending".to_string(), json!(pending.len())),
    ]);
    if self.store.node_facts(session_id)?.task()?.task_state != "open" {
      decision.insert("launch".to_string(), Value::Bool(false));
      decision.insert("reason".to_string(), json!("task is closed; input retained as history"));
      return Ok(Value::Object(decision));
    }
    if let Some(blocker) = self.store.closed_ancestor_blocker(session_id)? {
      return self.refuse_under_closed_ancestor(decision, session_id, &pending, &blocker).await;
    }
    let queued = {
      let facts = self.store.node_state(session_id)?;
      let mut queued = Vec::new();
      for run in self.store.list_run_records_sync(session_id)? {
        if facts.runs.terminal_outcome(&run.id)?.is_some() {
          continue;
        }
        if self.store.skip_foreign_run(session_id, &run)? {
          continue;
        }
        if run.pid.is_some() {
          crate::midturn_delivery::offer(&self.features, &meta, &run, &pending)
            .await
            .map_err(|error| StoreError::new(error.to_string()))?;
          decision.insert("launch".to_string(), Value::Bool(false));
          decision.insert(
            "reason".to_string(),
            json!(format!("run {} already consumes this node's inputs", run.id)),
          );
          return Ok(Value::Object(decision));
        }
        if facts.runs.stop_requested(&run.id, None) {
          continue;
        }
        if run.sequence_ref.is_some() {
          continue;
        }
        if run.kind == RunKind::ManagerTurn && run.input_event_ids.is_empty() && pending.is_empty()
        {
          continue;
        }
        queued.push(run);
      }
      queued
    };
    lap("inputs");
    let executor = self.executor.read().expect("dispatcher executor lock is not poisoned").clone();
    if let Some(run) = queued.first() {
      let Some(executor) = executor else {
        return Ok(self.executor_pending(decision, session_id, pending.len()));
      };
      let launched = executor.launch(session_id, &pending, Some(&run.id)).await?;
      let Some(run_id) = launched else {
        decision.insert("launch".to_string(), Value::Bool(false));
        decision.insert(
          "reason".to_string(),
          json!(format!("queued run {} was not launched by this call", run.id)),
        );
        return Ok(Value::Object(decision));
      };
      decision.insert("launch".to_string(), Value::Bool(true));
      decision.insert(event_types::RUN_ID.to_string(), Value::String(run_id));
      return Ok(Value::Object(decision));
    }
    if pending.is_empty() {
      decision.insert("launch".to_string(), Value::Bool(false));
      decision.insert("reason".to_string(), json!("no pending inputs"));
      return Ok(Value::Object(decision));
    }
    let Some(executor) = executor else {
      return Ok(self.executor_pending(decision, session_id, pending.len()));
    };
    let launched = executor.launch(session_id, &pending, None).await?;
    let Some(run_id) = launched else {
      decision.insert("launch".to_string(), Value::Bool(false));
      decision.insert("reason".to_string(), json!("another dispatch reserved this batch"));
      return Ok(Value::Object(decision));
    };
    decision.insert("launch".to_string(), Value::Bool(true));
    decision.insert(event_types::RUN_ID.to_string(), Value::String(run_id));
    Ok(Value::Object(decision))
  }

  fn executor_pending(
    &self,
    mut decision: Map<String, Value>,
    session_id: &str,
    pending: usize,
  ) -> Value {
    decision.insert("launch".to_string(), Value::Bool(false));
    decision.insert("reason".to_string(), json!("execution adapters register in the next stage"));
    tracing::info!(target: "charliebot_tasks", session_id, pending, "task_input_executor_pending");
    Value::Object(decision)
  }

  /// Reopen the archived chain that holds `session_id`, through the restore an operator's message
  /// runs, so that an input from an external thread mention is admitted to it. An open node has no
  /// chain and reopens nothing.
  pub async fn reopen_chain_for_input(
    &self,
    session_id: &str,
    request_id: &str,
    reason: &str,
  ) -> StoreResult<Vec<String>> {
    self.sequence_completion.restore_chain(session_id, request_id, reason).await
  }

  /// Dispatch the parent's newly delivered report through its durable input queue. A deferred
  /// report starts no turn: the parent's next turn claims it with its other inputs.
  pub async fn wake_parent(&self, parent_id: &str, report: &ChatEvent) -> StoreResult<bool> {
    if deferred_delivery::is_deferred(report) {
      return Ok(false);
    }
    if self.hold_report_wake(parent_id, report).await? {
      return Ok(false);
    }
    self.dispatch_pending(parent_id).await?;
    Ok(false)
  }

  /// Persist a run's terminal fact, then run its liveness and successful completion follow-ups.
  pub async fn finish_run(
    &self,
    session_id: &str,
    run_id: &str,
    outcome: RunOutcome,
  ) -> StoreResult<RunRecord> {
    if !outcome.input_event_ids.is_empty()
      && let Some(run) = self.store.read_run_sync(session_id, run_id)?
      && run.input_event_ids.is_empty()
    {
      let pending = self
        .all_pending_inputs(session_id)?
        .iter()
        .map(|event| {
          event.get("id").and_then(CompactValue::as_str).map_or("None".to_string(), str::to_string)
        })
        .collect::<HashSet<_>>();
      let foreign = outcome
        .input_event_ids
        .iter()
        .filter(|input_id| !pending.contains(input_id.as_str()))
        .cloned()
        .collect::<Vec<_>>();
      if !foreign.is_empty() {
        return Err(StoreError::conflict(vec![inputs_not_pending_conflict(session_id, &foreign)]));
      }
    }
    let run = self.store.record_finish(session_id, run_id, outcome).await?;
    let terminal = self.store.node_state(session_id)?.runs.terminal_outcome(run_id)?;
    if terminal == Some(RunOutcomeKind::Success) {
      if let Some(executor) =
        self.executor.read().expect("dispatcher executor lock is not poisoned").as_ref()
      {
        executor.run_succeeded(session_id, run.backend.as_deref());
      }
      match self.run_completion.after_run_finished(session_id, run_id).await {
        Err(StoreError::Conflict(blockers)) => {
          tracing::info!(target: "charliebot_tasks", session_id, run_id, blockers = ?blockers, "post_finish_completion_blocked");
        }
        Err(error) => return Err(error),
        Ok(()) => {}
      }
    }
    Ok(run)
  }

  /// Return the newest durable finish or creation fact that can source a child report.
  pub fn report_source_event(
    &self,
    child_session_id: &str,
    child_kind: &str,
  ) -> StoreResult<ChatEvent> {
    let events = self.store.load_all_facts_view_sync(child_session_id)?;
    events
      .iter()
      .rev()
      .find(|event| {
        matches!(
          event.get("type").and_then(CompactValue::as_str),
          Some(event_types::RUN_FINISHED | event_types::TASK_CREATED)
        )
      })
      .cloned()
      .ok_or_else(|| {
        StoreError::new(format!(
          "{child_kind} {child_session_id} has no durable fact to source its report from"
        ))
      })
  }

  /// Return the fork or elone provenance used by one child report header.
  pub async fn child_report_provenance(
    &self,
    child_session_id: &str,
  ) -> StoreResult<Option<String>> {
    let Some(child) = self.store.load_meta(child_session_id).await? else { return Ok(None) };
    let Some(parent_session_id) = child.parent_session_id.as_deref() else { return Ok(None) };
    let source = self.store.load_meta(parent_session_id).await?;
    if source
      .as_ref()
      .is_some_and(|source| source.successor_session_id.as_deref() == Some(child.id.as_str()))
    {
      Ok(Some(format!("elone of {parent_session_id}")))
    } else {
      Ok(Some(format!("clone of {parent_session_id}")))
    }
  }

  /// Return report provenance once per distinct child in the input batch.
  pub async fn child_report_provenances(
    &self,
    events: &[ChatEvent],
  ) -> StoreResult<Map<String, Value>> {
    let mut provenance = Map::new();
    for event in events {
      let event = event.to_value();
      if event.get("type").and_then(Value::as_str) != Some(event_types::CHILD_REPORT) {
        continue;
      }
      let child_id = field_text(event.get(event_types::CHILD_SESSION_ID));
      if provenance.contains_key(&child_id) {
        continue;
      }
      if let Some(fragment) = self.child_report_provenance(&child_id).await? {
        provenance.insert(child_id, Value::String(fragment));
      }
    }
    Ok(provenance)
  }

  /// Persist and announce a report to its fixed recipient, then dispatch that recipient.
  pub async fn deliver_child_report(
    &self,
    child_session_id: &str,
    source_event: ChatEvent,
    outcome: &str,
    summary: &str,
    result_refs: Option<&[String]>,
    recipient: Option<&str>,
  ) -> StoreResult<(ChatEvent, bool)> {
    self
      .deliver_child_report_as(ChildReportInput {
        child_session_id,
        source_event,
        outcome,
        summary,
        result_refs,
        recipient,
        actor: ACTOR_AGENT,
        deferred: false,
      })
      .await
  }

  /// Persist a report while the caller holds the shared control lock.
  #[allow(clippy::too_many_arguments)]
  pub async fn deliver_child_report_locked(
    &self,
    guard: &ControlGuard,
    child_session_id: &str,
    source_event: ChatEvent,
    outcome: &str,
    summary: &str,
    result_refs: Option<&[String]>,
    recipient: Option<&str>,
  ) -> StoreResult<(ChatEvent, bool)> {
    self
      .deliver_child_report_locked_as_actor(
        guard,
        child_session_id,
        source_event,
        outcome,
        summary,
        result_refs,
        recipient,
        ACTOR_AGENT,
        false,
      )
      .await
  }

  /// Persist a report with an explicit actor while the caller holds the shared control lock. A
  /// `deferred` report is stored with the no-wake mark, so its parent reads it at the parent's next
  /// turn and no wake starts.
  #[allow(clippy::too_many_arguments)]
  pub async fn deliver_child_report_locked_as_actor(
    &self,
    guard: &ControlGuard,
    child_session_id: &str,
    source_event: ChatEvent,
    outcome: &str,
    summary: &str,
    result_refs: Option<&[String]>,
    recipient: Option<&str>,
    actor: &str,
    deferred: bool,
  ) -> StoreResult<(ChatEvent, bool)> {
    if recipient.is_none() {
      return Ok((ChatEvent::Object(Box::new([])), false));
    }
    self
      .deliver_child_report_locked_as(
        guard,
        ChildReportInput {
          child_session_id,
          source_event,
          outcome,
          summary,
          result_refs,
          recipient,
          actor,
          deferred,
        },
      )
      .await
  }

  async fn deliver_child_report_as(
    &self,
    report_input: ChildReportInput<'_>,
  ) -> StoreResult<(ChatEvent, bool)> {
    let Some(recipient) = report_input.recipient else { return Ok((ChatEvent::Null, false)) };
    let child_session_id = report_input.child_session_id;
    let epoch = self.store.prime_aggregator(recipient).await?;
    let report_id = Self::child_report_id(child_session_id, &report_input.source_event, recipient);
    let (report, created) = {
      // A repeated delivery finds its report here, with no first fold of the recipient's log under the lock.
      let (guard, stored) = self
        .store
        .lock_with_stored_event(recipient, Some(&report_id), || async {
          self.store.control_lock_with_facts(&[recipient]).await
        })
        .await?;
      let result = match stored {
        Some(existing) => Ok((existing, false)),
        None => self.append_child_report_locked(&guard, report_input, recipient, &report_id).await,
      };
      guard.release().await?;
      result?
    };
    if created {
      self.store.announce_appended_event(recipient, &report, epoch).await?;
      if self.store.task_state(recipient)? != "open" {
        tracing::info!(
          target: "charliebot_tasks",
          parent = recipient,
          child = child_session_id,
          report = %field_text(report.to_value().get("id")),
          "child_report_into_archived_parent_kept_as_history"
        );
        return Ok((report, true));
      }
      self.wake_parent_or_retry(recipient, &report, "close_report_delivery").await;
    }
    Ok((report, created))
  }

  /// Redeliver every close report absent from its recipient's durable history.
  pub async fn recover_pending_reports(&self, session_id: &str) -> StoreResult<Vec<ChatEvent>> {
    self.store.load_task_meta(session_id).await?;
    let mut delivered = Vec::new();
    for (close, recipient) in self.undelivered_close_recipients(session_id)? {
      let close_value = close.to_value();
      let result_refs = close_result_refs(&close_value);
      let summary = truthy_field_text(close_value.get("summary"));
      let (report, created) = self
        .deliver_child_report_as(ChildReportInput {
          child_session_id: session_id,
          source_event: close.as_ref().clone(),
          outcome: close_report_outcome(&close_value),
          summary: &summary,
          result_refs: Some(&result_refs),
          recipient: Some(&recipient),
          actor: ACTOR_SYSTEM,
          deferred: deferred_delivery::close_report_is_deferred(close.as_ref()),
        })
        .await?;
      if created {
        delivered.push(report);
      }
    }
    Ok(delivered)
  }

  /// Redeliver every close report while the caller holds the shared control lock.
  pub async fn recover_pending_reports_locked(
    &self,
    guard: &ControlGuard,
    session_id: &str,
  ) -> StoreResult<Vec<ChatEvent>> {
    self.store.load_task_meta(session_id).await?;
    let mut delivered = Vec::new();
    for (close, recipient) in self.undelivered_close_recipients(session_id)? {
      let close_value = close.to_value();
      let result_refs = close_result_refs(&close_value);
      let summary = truthy_field_text(close_value.get("summary"));
      let (report, created) = self
        .deliver_child_report_locked_as(
          guard,
          ChildReportInput {
            child_session_id: session_id,
            source_event: close.as_ref().clone(),
            outcome: close_report_outcome(&close_value),
            summary: &summary,
            result_refs: Some(&result_refs),
            recipient: Some(&recipient),
            actor: ACTOR_SYSTEM,
            deferred: deferred_delivery::close_report_is_deferred(close.as_ref()),
          },
        )
        .await?;
      if created {
        delivered.push(report);
      }
    }
    Ok(delivered)
  }

  /// Return one blocker for every close report still owed to its fixed recipient.
  pub fn undelivered_report_blockers(&self, session_id: &str) -> StoreResult<Vec<String>> {
    Ok(
      self
        .undelivered_close_recipients(session_id)?
        .iter()
        .map(|(close, _)| {
          format!(
            "has an undelivered parent report for close event {}",
            field_text(close.to_value().get("id"))
          )
        })
        .collect(),
    )
  }

  fn undelivered_close_recipients(
    &self,
    session_id: &str,
  ) -> StoreResult<Vec<(SharedChatEvent, String)>> {
    let close_events = self.store.node_facts(session_id)?.task()?.close_events.clone();
    let mut undelivered = Vec::new();
    for close in close_events {
      let close_value = close.to_value();
      let recipient = close_value.get(REPORT_TO_FIELD);
      if !recipient.is_some_and(is_truthy) {
        continue;
      }
      if self.store.close_names_foreign_run(session_id, &close_value)? {
        continue;
      }
      let recipient = field_text(recipient);
      let source_event_id = field_text(close_value.get("id"));
      let report_id = charliebot_store::control_events::stable_child_report_id(
        session_id,
        &source_event_id,
        &recipient,
      );
      if !self.store.stored_event_present_sync(&recipient, &report_id)? {
        undelivered.push((close, recipient));
      }
    }
    Ok(undelivered)
  }
}

impl StructuralBlockers for Dispatcher {
  fn pending_input_blockers(&self, session_id: &str) -> StoreResult<Vec<String>> {
    Dispatcher::pending_input_blockers(self, session_id)
  }

  fn undelivered_report_blockers(&self, session_id: &str) -> StoreResult<Vec<String>> {
    Dispatcher::undelivered_report_blockers(self, session_id)
  }
}

impl CloseReportRedelivery for Dispatcher {
  fn redeliver_close_reports_locked<'a>(
    &'a self,
    guard: &'a ControlGuard,
    session_id: &'a str,
  ) -> StoreHookFuture<'a, ()> {
    Box::pin(async move {
      Dispatcher::recover_pending_reports_locked(self, guard, session_id).await.map(|_| ())
    })
  }
}

impl SequenceDispatch for Dispatcher {
  fn admit_input<'a>(
    &'a self,
    session_id: &'a str,
    event_type: &'a str,
    content: &'a str,
    actor: &'a str,
    fields: Value,
  ) -> BoxFuture<'a, StoreResult<ChatEvent>> {
    Box::pin(async move {
      Dispatcher::admit_input(self, session_id, event_type, content, actor, fields).await
    })
  }

  fn dispatch_pending<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, StoreResult<()>> {
    Box::pin(async move { Dispatcher::dispatch_pending(self, session_id).await.map(|_| ()) })
  }

  fn report_source_event(
    &self,
    child_session_id: &str,
    child_kind: &str,
  ) -> StoreResult<ChatEvent> {
    Dispatcher::report_source_event(self, child_session_id, child_kind)
  }

  fn deliver_child_report_locked<'a>(
    &'a self,
    guard: &'a ControlGuard,
    child_session_id: &'a str,
    source_event: ChatEvent,
    outcome: &'a str,
    summary: &'a str,
    result_refs: Option<&'a [String]>,
    recipient: Option<&'a str>,
  ) -> BoxFuture<'a, StoreResult<(ChatEvent, bool)>> {
    Box::pin(async move {
      Dispatcher::deliver_child_report_locked(
        self,
        guard,
        child_session_id,
        source_event,
        outcome,
        summary,
        result_refs,
        recipient,
      )
      .await
    })
  }

  fn deliver_child_report<'a>(
    &'a self,
    child_session_id: &'a str,
    source_event: ChatEvent,
    outcome: &'a str,
    summary: &'a str,
    result_refs: Option<&'a [String]>,
    recipient: Option<&'a str>,
  ) -> BoxFuture<'a, StoreResult<(ChatEvent, bool)>> {
    Box::pin(async move {
      Dispatcher::deliver_child_report(
        self,
        child_session_id,
        source_event,
        outcome,
        summary,
        result_refs,
        recipient,
      )
      .await
    })
  }

  fn wake_parent_or_retry<'a>(
    &'a self,
    parent_id: &'a str,
    report: ChatEvent,
    wake: &'static str,
  ) -> BoxFuture<'a, ()> {
    Box::pin(async move { Dispatcher::wake_parent_or_retry(self, parent_id, &report, wake).await })
  }
}

/// Open the busy interval of a worker run at its recorded start. The launch and the re-attach of a
/// worker run both call it. The run's terminal fact closes the interval
/// (`Store::record_finish_locked`).
pub async fn note_run_liveness(store: &Store, session_id: &str, run: &RunRecord) {
  let result = note_run_liveness_inner(store, session_id, run).await;
  if let Err(error) = result {
    tracing::error!(
      target: "charliebot_tasks",
      session_id,
      run_id = %run.id,
      error = %error,
      "run_liveness_notify_failed"
    );
  }
}

async fn note_run_liveness_inner(
  store: &Store,
  session_id: &str,
  run: &RunRecord,
) -> StoreResult<()> {
  store.note_live_run(session_id, run);
  if let Some(backend) = run.backend.as_deref() {
    store.note_run_backend(session_id, backend);
  }
  let Some(meta) = store.get_session(session_id).await? else { return Ok(()) };
  if meta.profile == TaskProfile::Worker {
    let started_at = run.started_at.unwrap_or_else(UtcDateTime::now);
    store.mark_run_busy(session_id, &run.id, started_at);
    // The row leaves the queued verdict at once, as a manager turn's start repaints: no poll waits for the start.
    broadcast_running_changed(store, session_id, true, store.busy_since(session_id)).await?;
  }
  Ok(())
}

/// The task-tree blocker sentence for a non-empty pending batch.
pub fn unprocessed_input_blocker(pending: &[ChatEvent]) -> String {
  let ids = pending
    .iter()
    .take(8)
    .map(|event| {
      event.get("id").and_then(CompactValue::as_str).map_or("None".to_string(), str::to_string)
    })
    .collect::<Vec<_>>()
    .join(", ");
  let more =
    if pending.len() <= 8 { String::new() } else { format!(" (+{} more)", pending.len() - 8) };
  format!("has unprocessed input: {ids}{more}")
}

/// The conflict sentence for input ids outside one task's pending set.
pub fn inputs_not_pending_conflict(session_id: &str, unknown: &[String]) -> String {
  format!("input(s) not pending for {session_id}: {}", unknown.join(", "))
}

/// The refusal sentence for a user message to a worker that finished (`task_state` names how it
/// closed). The sender sees it in the web UI, so it names the state and where new work goes.
fn finished_worker_refusal(session_id: &str, task_state: &str) -> String {
  format!(
    "worker task {session_id} has finished ({task_state}) and takes no new messages; new work goes through its parent \
     manager session"
  )
}

/// Format a child report as the parent's typed turn input (`task_input_prompt.child_report_text`
/// owns the format).
pub use crate::task_input_prompt::child_report_text;

/// Return the task input type of a caller's words: the user's own, or a message from a session.
pub fn input_event_type_for_caller(caller: &CallerIdentity) -> &'static str {
  match caller {
    CallerIdentity::Operator => event_types::USER,
    CallerIdentity::Session { .. } | CallerIdentity::Agent { .. } => event_types::AGENT_MESSAGE,
  }
}

/// Return the source provenance for agent-relayed input, or no provenance for the operator.
pub fn agent_provenance(caller: &CallerIdentity) -> (Option<String>, Option<String>) {
  (caller.session_id().map(str::to_string), None)
}

fn deduplicate_pending_inputs<E: AsRef<CompactValue>>(
  candidates: impl IntoIterator<Item = E>,
  confirmed: &imbl::HashSet<String>,
  claimed: &HashSet<String>,
) -> Vec<CompactValue> {
  let mut positions = HashMap::new();
  let mut pending = Vec::new();
  for candidate in candidates {
    let event = candidate.as_ref();
    let input_id =
      event.get("id").and_then(CompactValue::as_str).map_or("None".to_string(), str::to_string);
    if confirmed.contains(&input_id) || claimed.contains(&input_id) {
      continue;
    }
    if let Some(position) = positions.get(&input_id).copied() {
      pending[position] = event.clone();
    } else {
      positions.insert(input_id, pending.len());
      pending.push(event.clone());
    }
  }
  pending
}

struct AdmitFields {
  input_id: Option<String>,
  request_id: Option<String>,
  uploaded_files: Option<Vec<Value>>,
  timestamp: Option<String>,
  from_session: Option<String>,
  from_session_name: Option<String>,
  input_mode: Option<String>,
  extra_fields: Map<String, Value>,
}

struct ChildReportInput<'a> {
  child_session_id: &'a str,
  source_event: ChatEvent,
  outcome: &'a str,
  summary: &'a str,
  result_refs: Option<&'a [String]>,
  recipient: Option<&'a str>,
  actor: &'a str,
  /// Whether the report is a deferred input that starts no parent turn (`deferred_delivery`).
  deferred: bool,
}

fn admit_fields(fields: &Value) -> StoreResult<AdmitFields> {
  let object =
    fields.as_object().ok_or_else(|| StoreError::invalid("task input fields must be an object"))?;
  if let Some(unknown) = object.keys().find(|key| !ADMIT_FIELDS.contains(&key.as_str())) {
    return Err(StoreError::invalid(format!("unexpected task input field {unknown}")));
  }
  let optional_string = |name: &str| -> StoreResult<Option<String>> {
    match object.get(name) {
      None | Some(Value::Null) => Ok(None),
      Some(Value::String(value)) => Ok(Some(value.clone())),
      Some(_) => {
        Err(StoreError::invalid(format!("task input field {name} must be a string or null")))
      }
    }
  };
  let uploaded_files = match object.get(event_types::UPLOADED_FILES) {
    None | Some(Value::Null) => None,
    Some(Value::Array(files)) => Some(files.clone()),
    Some(_) => {
      return Err(StoreError::invalid("task input field uploaded_files must be a list or null"));
    }
  };
  let extra_fields = match object.get("fields") {
    None | Some(Value::Null) => Map::new(),
    Some(Value::Object(fields)) => fields.clone(),
    Some(_) => {
      return Err(StoreError::invalid("task input field fields must be an object or null"));
    }
  };
  Ok(AdmitFields {
    input_id: optional_string(event_types::INPUT_ID)?,
    request_id: optional_string(event_types::REQUEST_ID)?,
    uploaded_files,
    timestamp: optional_string("timestamp")?,
    from_session: optional_string(event_types::FROM_SESSION)?,
    from_session_name: optional_string(event_types::FROM_SESSION_NAME)?,
    input_mode: optional_string(event_types::INPUT_MODE)?,
    extra_fields,
  })
}

fn close_report_outcome(close: &Value) -> &str {
  close
    .get(event_types::SEQUENCE_OUTCOME)
    .and_then(Value::as_str)
    .filter(|value| !value.is_empty())
    .or_else(|| close.get("outcome").and_then(Value::as_str).filter(|value| !value.is_empty()))
    .unwrap_or("completed")
}

fn close_result_refs(close: &Value) -> Vec<String> {
  close
    .get(event_types::RESULT_REFS)
    .and_then(Value::as_array)
    .map(|values| values.iter().map(|value| field_text(Some(value))).collect())
    .unwrap_or_default()
}

/// The dispatcher's replay-evidence claim, as `midturn_delivery`'s finish scan reads it.
impl ClaimEchoedInputs for Dispatcher {
  fn claim_echoed_user_inputs<'a>(
    &'a self,
    session_id: &'a str,
    run_id: &'a str,
    echoed_ids: &'a HashSet<String>,
  ) -> BoxFuture<'a, anyhow::Result<Vec<String>>> {
    Box::pin(
      async move { Ok(self.claim_echoed_user_inputs(session_id, run_id, echoed_ids).await?) },
    )
  }
}

#[cfg(test)]
mod tests {
  use super::{
    Dispatcher, agent_provenance, deduplicate_pending_inputs, input_event_type_for_caller,
  };
  use crate::completion::TaskCompletion;
  use crate::test_fixtures;
  use charliebot_core::event_types;
  use charliebot_core::run_token::RunTokenClaims;
  use charliebot_services::caller_identity::CallerIdentity;
  use charliebot_services::hooks::FeatureContext;
  use charliebot_store::compact::CompactValue;
  use charliebot_store::metadata::TaskProfile;
  use charliebot_store::run_records::{RunKind, RunRecord};
  use charliebot_store::{CreateTask, StoreError, TaskCaller};
  use serde_json::{Map, json};
  use std::collections::HashSet;
  use std::sync::Arc;
  use tempfile::TempDir;

  async fn features() -> (TempDir, Arc<FeatureContext>) {
    let home = tempfile::tempdir().unwrap();
    let features = test_fixtures::claude_features(
      &home.path().join("home"),
      &test_fixtures::claude_config(None),
    );
    (home, features)
  }

  fn dispatcher(features: &Arc<FeatureContext>) -> Arc<Dispatcher> {
    TaskCompletion::with_dispatcher(Arc::clone(features)).1
  }

  fn run_record(session_id: &str, run_id: &str) -> RunRecord {
    RunRecord {
      charliebot_home: None,
      id: run_id.to_string(),
      session_id: session_id.to_string(),
      kind: RunKind::ManagerTurn,
      input_event_ids: Vec::new(),
      task_spec_hash: None,
      task_spec_ref: None,
      prompt_snapshot_ref: None,
      retry_of_run_id: None,
      review_of_run_id: None,
      backend: Some("fable".to_string()),
      model: None,
      native_session_id: None,
      pid: None,
      pid_start: None,
      started_at: None,
      ended_at: None,
      exit_code: None,
      error: None,
      repo_path: None,
      base_branch: None,
      branch_name: None,
      worktree_path: None,
      work_commits: None,
      review_start_sha: None,
      force_push_start_sha: None,
      sequence_ref: None,
      raw_log_ref: None,
      events_ref: None,
      result_ref: None,
      claimed_at: None,
      held_since: None,
      extra: Map::new(),
    }
  }

  #[test]
  fn pending_input_ids_keep_the_first_position_and_last_event() {
    let pending = deduplicate_pending_inputs(
      vec![
        Arc::new(json!({"id":"same","content":"first"}).into()),
        Arc::new(json!({"id":"other","content":"other"}).into()),
        Arc::new(json!({"id":"same","content":"last"}).into()),
      ],
      &Default::default(),
      &HashSet::new(),
    );
    let expected = [json!({"id":"same","content":"last"}), json!({"id":"other","content":"other"})];
    assert_eq!(pending.iter().map(|event| event.to_value()).collect::<Vec<_>>(), expected);
  }

  #[test]
  fn caller_input_type_and_provenance_follow_the_verified_identity() {
    let operator = CallerIdentity::Operator;
    assert_eq!(input_event_type_for_caller(&operator), event_types::USER);
    assert_eq!(agent_provenance(&operator), (None, None));

    let session = CallerIdentity::Session { session_id: "synthetic-agent".to_string() };
    let agent = CallerIdentity::Agent {
      claims: RunTokenClaims {
        session_id: "synthetic-agent".to_string(),
        run_id: "synthetic-run".to_string(),
        agent: "synthetic-manager".to_string(),
      },
    };
    for caller in [session, agent] {
      assert_eq!(input_event_type_for_caller(&caller), event_types::AGENT_MESSAGE);
      assert_eq!(agent_provenance(&caller), (Some("synthetic-agent".to_string()), None));
    }
  }

  #[tokio::test]
  async fn reservation_claim_uses_memoized_facts_without_owned_history_copy() {
    let (_home, features) = features().await;
    let meta = test_fixtures::manager_session(
      &features,
      "reservation-count",
      "fable",
      None,
      "claude-reservation",
    )
    .await;
    features
      .store
      .append_chat_event(&meta.id, json!({"id":"input-a","type":"user","content":"input"}))
      .await
      .unwrap();
    let guard = features.store.control_lock().await;
    features
      .store
      .register_run_locked(&guard, &meta.id, run_record(&meta.id, "queued-a"), None)
      .await
      .unwrap();
    let before = features.store.history_work();

    let claimed =
      dispatcher(&features).claim_input_batch_locked(&guard, &meta.id, "queued-a", None).unwrap();

    let after = features.store.history_work();
    assert_eq!(claimed, ["input-a"]);
    assert_eq!(after.owned_event_clones - before.owned_event_clones, 0);
    let node_state_folds = after.node_state_full_folds - before.node_state_full_folds;
    assert_eq!(node_state_folds, 1, "the terminal and stop checks share one node-state fold");
    assert_eq!(
      after.full_folds - before.full_folds - node_state_folds,
      0,
      "pending inputs reuse the node-state facts fold"
    );
  }

  #[tokio::test]
  async fn input_replay_search_reads_the_event_index_and_no_history() {
    let (_home, features) = features().await;
    let meta = test_fixtures::manager_session(
      &features,
      "input-replay-count",
      "fable",
      None,
      "claude-input-replay",
    )
    .await;
    let existing = features
      .store
      .append_chat_event(&meta.id, json!({"id":"input-replay","type":"user","content":"same"}))
      .await
      .unwrap();
    features.store.node_state(&meta.id).unwrap();
    features.store.prime_aggregator(&meta.id).await.unwrap();
    let before = features.store.history_work();

    let replay = dispatcher(&features)
      .admit_input(
        &meta.id,
        event_types::USER,
        "ignored",
        "user",
        json!({"input_id":"input-replay"}),
      )
      .await
      .unwrap();

    let after = features.store.history_work();
    assert_eq!(replay, test_fixtures::stored_form(&existing));
    assert_eq!(after.owned_event_clones - before.owned_event_clones, 0);
    assert_eq!(after.event_history_views - before.event_history_views, 0);
  }

  #[tokio::test]
  async fn request_id_replay_returns_one_event_and_conflicts_on_changed_payload() {
    let (_home, features) = features().await;
    let meta = test_fixtures::manager_session(
      &features,
      "request-replay",
      "fable",
      None,
      "claude-request-replay",
    )
    .await;
    let dispatcher = dispatcher(&features);
    let first = dispatcher
      .admit_input(
        &meta.id,
        event_types::USER,
        "same",
        "user",
        json!({"request_id": "browser-send-1"}),
      )
      .await;
    assert!(first.is_ok(), "request_id admission failed: {first:?}");
    let first = first.unwrap();
    let replay = dispatcher
      .admit_input(
        &meta.id,
        event_types::USER,
        "same",
        "user",
        json!({"request_id": "browser-send-1"}),
      )
      .await;
    assert!(
      replay.as_ref().is_ok_and(|event| event == &test_fixtures::stored_form(&first)),
      "replay did not return the stored event: {replay:?}"
    );
    assert_eq!(first["request_id"], "browser-send-1");
    assert_eq!(
      features
        .store
        .load_all_facts_view_sync(&meta.id)
        .unwrap()
        .iter()
        .filter(
          |event| event.get("request_id").and_then(CompactValue::as_str) == Some("browser-send-1")
        )
        .count(),
      1
    );

    let changed = dispatcher
      .admit_input(
        &meta.id,
        event_types::USER,
        "changed",
        "user",
        json!({"request_id": "browser-send-1"}),
      )
      .await;
    assert!(changed.unwrap_err().to_string().contains("different type or content"));
  }

  #[tokio::test]
  async fn request_id_and_input_id_are_mutually_exclusive() {
    let (_home, features) = features().await;
    let meta = test_fixtures::manager_session(
      &features,
      "request-input-exclusive",
      "fable",
      None,
      "claude-exclusive",
    )
    .await;
    let error = dispatcher(&features)
      .admit_input(
        &meta.id,
        event_types::USER,
        "same",
        "user",
        json!({"input_id": "manual-id", "request_id": "browser-send-1"}),
      )
      .await
      .unwrap_err();

    assert!(error.to_string().contains("mutually exclusive"), "{error}");
  }

  #[tokio::test]
  async fn an_input_with_no_body_is_refused_and_never_appended() {
    let (_home, features) = features().await;
    let meta =
      test_fixtures::manager_session(&features, "empty-input", "fable", None, "claude-empty-input")
        .await;
    let error = dispatcher(&features)
      .admit_input(&meta.id, event_types::USER, " \n", "user", json!({"input_id": "blank-message"}))
      .await
      .unwrap_err();
    assert!(error.to_string().contains("blank-message"), "{error}");
    let facts = features.store.load_all_facts_view_sync(&meta.id).unwrap();
    assert!(
      facts.iter().all(|event| event["id"] != "blank-message"),
      "a refused input is never appended"
    );
  }

  #[tokio::test]
  async fn concurrent_request_id_admission_appends_one_event() {
    let (_home, features) = features().await;
    let meta = test_fixtures::manager_session(
      &features,
      "request-concurrent",
      "fable",
      None,
      "claude-concurrent",
    )
    .await;
    let dispatcher = dispatcher(&features);
    let (first, second) = tokio::join!(
      dispatcher.admit_input(
        &meta.id,
        event_types::USER,
        "same",
        "user",
        json!({"request_id": "browser-race"}),
      ),
      dispatcher.admit_input(
        &meta.id,
        event_types::USER,
        "same",
        "user",
        json!({"request_id": "browser-race"}),
      ),
    );
    assert!(first.is_ok() && second.is_ok(), "admission failed: {first:?} {second:?}");
    assert_eq!(
      test_fixtures::stored_form(&first.unwrap()),
      test_fixtures::stored_form(&second.unwrap())
    );
    assert_eq!(
      features
        .store
        .load_all_facts_view_sync(&meta.id)
        .unwrap()
        .iter()
        .filter(
          |event| event.get("request_id").and_then(CompactValue::as_str) == Some("browser-race")
        )
        .count(),
      1
    );
  }

  #[tokio::test]
  async fn request_event_replay_compares_extra_fields_and_rejects_core_collisions() {
    let (_home, features) = features().await;
    let meta = test_fixtures::manager_session(
      &features,
      "request-fields",
      "fable",
      None,
      "claude-request-fields",
    )
    .await;
    let dispatcher = dispatcher(&features);

    let collision = dispatcher
      .admit_input(
        &meta.id,
        event_types::USER,
        "message",
        "user",
        json!({"request_id": "collision", "fields": {"content": "replacement"}}),
      )
      .await;
    assert!(
      matches!(&collision, Err(StoreError::Invalid(detail)) if detail == "fields may not replace core event fields: content"),
      "core event field collision was not refused: {collision:?}"
    );

    let fields = json!({"request_id": "extra-fields", "fields": {"summon": {"mention_id": "m1"}}});
    let event =
      dispatcher.admit_input(&meta.id, event_types::USER, "message", "user", fields.clone()).await;
    assert!(event.is_ok(), "extra event fields were refused: {event:?}");
    let event = event.unwrap();
    let replay =
      dispatcher.admit_input(&meta.id, event_types::USER, "message", "user", fields).await;
    assert!(
      replay.as_ref().is_ok_and(|replay| replay == &test_fixtures::stored_form(&event)),
      "matching extra fields did not replay: {replay:?}"
    );
    assert_eq!(event["request_id"], "extra-fields");
    assert_eq!(event["summon"].to_value(), json!({"mention_id": "m1"}));

    let omitted = dispatcher
      .admit_input(
        &meta.id,
        event_types::USER,
        "message",
        "user",
        json!({"request_id": "extra-fields"}),
      )
      .await;
    assert!(omitted.is_err(), "omitting stored extra fields did not conflict");
    let changed = dispatcher
      .admit_input(
        &meta.id,
        event_types::USER,
        "message",
        "user",
        json!({"request_id": "extra-fields", "fields": {"summon": {"mention_id": "m2"}}}),
      )
      .await;
    assert!(changed.is_err(), "changed extra fields did not conflict");
    let events = features.store.load_all_facts_view_sync(&meta.id).unwrap();
    assert_eq!(
      events
        .iter()
        .filter(
          |event| event.get("request_id").and_then(CompactValue::as_str) == Some("extra-fields")
        )
        .count(),
      1
    );
  }

  #[tokio::test]
  async fn close_report_scan_resolves_each_recipient_once_through_its_id_index() {
    let (_home, features) = features().await;
    let parent = test_fixtures::manager_session(
      &features,
      "report-parent-count",
      "fable",
      None,
      "claude-report-parent",
    )
    .await;
    let child = features
      .store
      .create_task(
        CreateTask {
          request_id: "report-child-count".to_string(),
          task_parent_id: Some(parent.id.clone()),
          profile: TaskProfile::Manager,
          task: None,
          name: Some("Synthetic report child".to_string()),
          backend: Some("fable".to_string()),
          group: None,
          session_id: None,
        },
        TaskCaller::System,
        Map::new(),
      )
      .await
      .unwrap();
    for index in 0..8 {
      features
        .store
        .append_chat_event(
          &child.id,
          json!({"id":format!("close-{index}"),"type":"task_closed","outcome":"completed","report_to":parent.id}),
        )
        .await
        .unwrap();
    }
    // Fold neither side before the first scan. It folds the child and the recipient once each, and
    // every close event then asks the recipient's id index instead of walking its event history.
    let dispatcher = dispatcher(&features);
    let before = features.store.history_work();

    let blockers = dispatcher.undelivered_report_blockers(&child.id).unwrap();

    let after = features.store.history_work();
    assert_eq!(blockers.len(), 8);
    assert_eq!(after.owned_event_clones - before.owned_event_clones, 0);
    assert_eq!(
      after.event_history_views - before.event_history_views,
      0,
      "no recipient event view is scanned"
    );

    let before_again = features.store.history_work();
    let blockers_again = dispatcher.undelivered_report_blockers(&child.id).unwrap();
    let after_again = features.store.history_work();
    assert_eq!(blockers_again.len(), 8);
    assert_eq!(
      after_again.full_folds - before_again.full_folds,
      0,
      "a repeated scan reuses both folds"
    );
  }
}

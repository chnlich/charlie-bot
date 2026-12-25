//! Sequence hooks: a package that owns durable sequences registers a controller. The controller owns every run whose
//! sequence kind it declares, and it answers for its sessions in the listings and in the bindings the runtime asks
//! for.
//!
//! The run lifecycle methods of a sequence controller (`redrive`, `launch_context`, `after_run`, `recover_run`,
//! `reconcile_interrupted`) run over the store's run records and task tree through `SequenceTree`.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use charliebot_core::config::CharlieBotConfig;
use charliebot_core::event_types;
use charliebot_store::metadata::{SessionMetadata, UtcDateTime};
use charliebot_store::{
  ChatEvent, ControlGuard, RunRecord, SharedChatEvent, StopRequest, Store, StoreResult,
};
use futures_util::future::BoxFuture;
use serde_json::{Map, Value};

use charliebot_store::compact::CompactValue;

use crate::startup_stop::StartupStop;

/// One run's member failure: the reset the backend stated, if any, the error text the availability owner records, and
/// the reason the shared failure classification gave it. A failure that records no member out (a token shortage) has no
/// reason.
#[derive(Clone, Debug)]
pub struct QuotaFailure {
  pub resets_at: Option<UtcDateTime>,
  pub message: String,
  pub reason: Option<String>,
  pub account_label: Option<String>,
}

/// A node's binding to a sequence (`sequence_controllers.SequenceBinding`). A scheduled task's binding is the loaded
/// task whose session id names the node.
pub trait SequenceBinding: Send + Sync {
  fn name(&self) -> &str;
  /// The reason a backend switch of the node to `backend` is refused, or `None` when the switch may proceed.
  fn backend_refusal(
    &self,
    cfg: &CharlieBotConfig,
    backend: &str,
  ) -> anyhow::Result<Option<String>>;
  /// The node's wake duties, which return an optional turn-input prefix.
  fn on_wake<'a>(
    &'a self,
    meta: &'a SessionMetadata,
    input_events: &'a [Value],
  ) -> BoxFuture<'a, anyhow::Result<Option<String>>>;
  /// The sequence's archive duty for this node.
  fn on_archive<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<()>>;
}

/// One controller's listing contribution: the sessions it binds, and the row fields it renders for them.
pub type ListingContribution = (Option<Vec<String>>, HashMap<String, Map<String, Value>>);

/// The stop that a sequence puts on one of its runs that must not launch because the sequence ended.
pub struct EndedRunStop {
  /// The reason the run's launch is withheld with.
  pub reason: String,
  /// The durable stop request the run records, under which it never launches.
  pub stop_request: String,
}

/// A package's runtime interface for one kind of durable sequence (`sequence_controllers.SequenceController`).
pub trait SequenceController: Send + Sync {
  /// The sequence kind this controller owns: the `sequence_ref.kind` of its runs.
  fn sequence_kind(&self) -> &'static str;

  /// Redrive the sequence that owns a durable run reference.
  fn redrive<'a>(
    &'a self,
    session_id: &'a str,
    tree: &'a dyn SequenceTree,
  ) -> BoxFuture<'a, anyhow::Result<()>>;

  /// Compose one sequence run's task and input context.
  fn launch_context<'a>(
    &'a self,
    meta: &'a SessionMetadata,
    run: &'a RunRecord,
    launch_text: &'a str,
  ) -> BoxFuture<'a, anyhow::Result<Option<String>>>;

  /// The owning sequence's durable finish duty. `quota` is the spent quota the run ended on, when the run did.
  fn after_run<'a>(
    &'a self,
    session_id: &'a str,
    run: &'a RunRecord,
    _quota: Option<&'a QuotaFailure>,
    tree: &'a dyn SequenceTree,
  ) -> BoxFuture<'a, anyhow::Result<()>>;

  /// Recover one terminal or unlaunched sequence run.
  fn recover_run<'a>(
    &'a self,
    session_id: &'a str,
    run: &'a RunRecord,
    outcome: Option<&'a str>,
    tree: &'a dyn SequenceTree,
  ) -> BoxFuture<'a, anyhow::Result<bool>>;

  /// Reconcile sequence state before ordinary run recovery.
  fn reconcile_interrupted<'a>(
    &'a self,
    tree: &'a dyn SequenceTree,
  ) -> BoxFuture<'a, anyhow::Result<()>>;

  /// The stop that a run of this sequence takes at its launch decision when the sequence has ended, or `None` when the
  /// run may launch. Each launch decision reads it, a fresh launch and a held run's start alike, so a run held while its
  /// sequence ended ends instead of starting. The default is for a sequence that never ends its runs this way.
  fn ended_run_stop(
    &self,
    _cfg: &CharlieBotConfig,
    _run: &RunRecord,
  ) -> anyhow::Result<Option<EndedRunStop>> {
    Ok(None)
  }

  /// Whether a run of this sequence that an outside SIGTERM ends continues once, in the same task,
  /// worktree and conversation, and the owner awaits that continuation. The default is for a
  /// sequence whose runs end their own way.
  fn continues_outside_stop(&self) -> bool {
    false
  }

  /// Whether a trigger's input to `meta` waits for this controller, which launches the run that takes it, so a
  /// dispatch starts no run for it. The default is for a sequence whose sessions run their inputs as any other.
  fn holds_trigger_inputs(
    &self,
    _cfg: &CharlieBotConfig,
    _meta: &SessionMetadata,
  ) -> anyhow::Result<bool> {
    Ok(false)
  }

  /// The binding of `session_id`, if this controller binds it.
  ///
  /// A write path decides from the binding, so a controller whose binding read fingerprints mutable state reads it
  /// fresh here. A read that only renders the binding asks [`Self::binding_for_render`] instead.
  fn binding(&self, session_id: &str) -> Option<Arc<dyn SequenceBinding>>;

  /// The binding of `session_id` for a request that only renders it.
  ///
  /// A render shows the binding's facts and decides nothing from them, so a controller whose binding read
  /// fingerprints mutable state answers this from the snapshot its listing already serves. The default answers as
  /// [`Self::binding`] does: a controller that reads no such state has one answer.
  fn binding_for_render(&self, session_id: &str) -> Option<Arc<dyn SequenceBinding>> {
    self.binding(session_id)
  }

  /// Whether `meta` carries this controller's legacy ownership marker.
  fn owns_session(&self, meta: &SessionMetadata) -> bool;

  /// This controller's per-row listing fields for one batch of session ids, omitting a session that owns none.
  ///
  /// The map is an overlay on the row writer's defaults, so an omitted session renders the same row as one whose
  /// entry repeats those defaults.
  fn listing_fields(
    &self,
    session_ids: &[String],
    now: UtcDateTime,
  ) -> HashMap<String, Map<String, Value>>;

  /// The sessions [`listing_fields`](Self::listing_fields) can give an entry for, or `None` when it cannot name them.
  ///
  /// A listing asks the controllers about their bound sessions instead of every row, so a home of thousands of
  /// sessions costs one lookup per bound session. A controller that cannot name its sessions keeps every id.
  fn bound_session_ids(&self) -> Option<Vec<String>> {
    None
  }

  /// This controller's bound sessions and their listing fields, read together for one listing.
  ///
  /// A listing needs both: the bound ids name the rows that carry a field, and the fields are what those rows render.
  /// A controller that loads a snapshot to answer either reads that snapshot once here, so a page request that walks
  /// the listing does not reread it for the same answer. The default reads the two separately. `rows` names the
  /// listing's rows for a controller whose [`bound_session_ids`](Self::bound_session_ids) answers `None`.
  fn listing_bound_and_fields(
    &self,
    rows: &[Arc<SessionMetadata>],
    now: UtcDateTime,
  ) -> ListingContribution {
    let bound = self.bound_session_ids();
    let ids = match &bound {
      Some(ids) => ids.clone(),
      None => rows.iter().map(|row| row.id.clone()).collect(),
    };
    let fields = self.listing_fields(&ids, now);
    (bound, fields)
  }

  /// Whether a worker that `request_id` created resumes its conversation and branch when a user message reopens it.
  /// A controller whose workers each run one round or one iteration answers `false` for those requests. The default
  /// answers `true`.
  fn resumes_reopened_worker(&self, _request_id: Option<&str>) -> bool {
    true
  }

  /// The move of every binding of `source` onto `new`, the node that replaced it. `true` when a binding moved.
  fn move_bindings<'a>(
    &'a self,
    _source: &'a str,
    _new: &'a str,
  ) -> BoxFuture<'a, anyhow::Result<bool>> {
    Box::pin(async { Ok(false) })
  }
}

/// The ids one listing passes to the controllers, narrowed to their bound sessions when every controller names them.
///
/// The controllers report the same ids that [`SequenceController::listing_fields`] would answer for; a controller that
/// cannot name them keeps the whole `session_ids` list.
pub fn listing_session_ids<'a>(
  controllers: impl Iterator<Item = &'a Arc<dyn SequenceController>>,
  session_ids: &'a [String],
) -> Cow<'a, [String]> {
  let mut bound = Vec::new();
  for controller in controllers {
    match controller.bound_session_ids() {
      Some(ids) => bound.extend(ids),
      None => return Cow::Borrowed(session_ids),
    }
  }
  Cow::Owned(bound)
}

/// The shared adapter's settled launch/wait verdict.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SequenceLaunchSettlement {
  pub outcome: Option<String>,
  pub withheld: Option<String>,
}

/// The task execution adapter available to sequence-owned work.
pub trait SequenceExecutor: Send + Sync {
  fn launch<'a>(
    &'a self,
    session_id: &'a str,
    run_id: &'a str,
    prompt: Option<&'a str>,
  ) -> BoxFuture<'a, StoreResult<()>>;

  fn launch_and_settle<'a>(
    &'a self,
    session_id: &'a str,
    run_id: &'a str,
    prompt: Option<&'a str>,
  ) -> BoxFuture<'a, StoreResult<SequenceLaunchSettlement>>;
}

/// The dispatcher calls exposed to sequence controllers.
pub trait SequenceDispatch: Send + Sync {
  fn admit_input<'a>(
    &'a self,
    session_id: &'a str,
    event_type: &'a str,
    content: &'a str,
    actor: &'a str,
    fields: Value,
  ) -> BoxFuture<'a, StoreResult<ChatEvent>>;

  fn dispatch_pending<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, StoreResult<()>>;

  fn report_source_event(&self, child_session_id: &str, child_kind: &str)
  -> StoreResult<ChatEvent>;

  #[allow(clippy::too_many_arguments)]
  fn deliver_child_report_locked<'a>(
    &'a self,
    guard: &'a ControlGuard,
    child_session_id: &'a str,
    source_event: ChatEvent,
    outcome: &'a str,
    summary: &'a str,
    result_refs: Option<&'a [String]>,
    recipient: Option<&'a str>,
  ) -> BoxFuture<'a, StoreResult<(ChatEvent, bool)>>;

  fn deliver_child_report<'a>(
    &'a self,
    child_session_id: &'a str,
    source_event: ChatEvent,
    outcome: &'a str,
    summary: &'a str,
    result_refs: Option<&'a [String]>,
    recipient: Option<&'a str>,
  ) -> BoxFuture<'a, StoreResult<(ChatEvent, bool)>>;

  /// Wake the parent for a stored report. A failed wake is logged under `wake` and tried again.
  fn wake_parent_or_retry<'a>(
    &'a self,
    parent_id: &'a str,
    report: ChatEvent,
    wake: &'static str,
  ) -> BoxFuture<'a, ()>;
}

/// A restore's result: the restored ids, topmost first, and one
/// `(node, event, epoch)` announcement per `task_reopened` fact the call wrote. The caller sends each announcement
/// with its epoch after it releases the control lock.
pub type RestoreOutcome = (Vec<String>, Vec<(String, ChatEvent, u64)>);

/// Completion calls exposed to sequence controllers.
pub trait SequenceCompletion: Send + Sync {
  fn evaluate_automatic_completion<'a>(
    &'a self,
    session_id: &'a str,
    run_id: &'a str,
    summary: Option<&'a str>,
    result_refs: Option<&'a [String]>,
    request_id: Option<&'a str>,
  ) -> BoxFuture<'a, StoreResult<(usize, Value)>>;

  fn close_sequence_child<'a>(
    &'a self,
    session_id: &'a str,
    request_id: &'a str,
    outcome: &'a str,
    evidence: &'a Value,
  ) -> BoxFuture<'a, StoreResult<(usize, Value)>>;

  fn restore_chain<'a>(
    &'a self,
    session_id: &'a str,
    request_id: &'a str,
    reason: &'a str,
  ) -> BoxFuture<'a, StoreResult<Vec<String>>>;

  /// The restore's core for a caller that holds the control lock; returns the `(restored, announcements)` pair. `actor` is
  /// the actor of each reopen record: the user for an operator restore, the calling session for an agent message.
  fn restore_chain_locked<'a>(
    &'a self,
    guard: &'a ControlGuard,
    session_id: &'a str,
    request_id: &'a str,
    actor: &'a str,
    reason: &'a str,
  ) -> BoxFuture<'a, StoreResult<RestoreOutcome>>;

  /// Archive a failed worker whose report has landed, when the completion owner finds no remaining work.
  fn archive_unsuccessful_worker<'a>(
    &'a self,
    session_id: &'a str,
    run_id: &'a str,
    outcome: &'a str,
  ) -> BoxFuture<'a, StoreResult<bool>>;
}

/// Session-event aggregation calls exposed to sequence controllers.
pub trait SequenceSessionEvents: Send + Sync {
  fn prime_aggregator<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, StoreResult<u64>>;

  fn announce_appended_event<'a>(
    &'a self,
    session_id: &'a str,
    event: &'a ChatEvent,
    epoch: u64,
  ) -> BoxFuture<'a, StoreResult<()>>;
}

/// Runtime-owned collaborators used by `SequenceTree`; all are supplied by the application composition root.
pub struct SequenceTreeRuntime {
  pub dispatch: Arc<dyn SequenceDispatch>,
  pub completion: Arc<dyn SequenceCompletion>,
  pub session_events: Arc<dyn SequenceSessionEvents>,
  pub executor: Option<Arc<dyn SequenceExecutor>>,
  pub startup_stop: StartupStop,
}

/// Task-tree and run operations that the store owns, available to a sequence controller.
pub trait SequenceTree: Send + Sync {
  fn startup_stop(&self) -> StartupStop;

  fn load_meta<'a>(
    &'a self,
    session_id: &'a str,
  ) -> BoxFuture<'a, StoreResult<Option<SessionMetadata>>>;

  fn task_state(&self, session_id: &str) -> StoreResult<String>;

  #[track_caller]
  fn control_lock<'a>(&'a self) -> BoxFuture<'a, ControlGuard>;

  fn config(&self) -> &CharlieBotConfig;

  fn run_dir(&self, session_id: &str, run_id: &str) -> PathBuf;

  fn read_run_sync(&self, session_id: &str, run_id: &str) -> StoreResult<Option<RunRecord>>;

  fn get_run<'a>(
    &'a self,
    session_id: &'a str,
    run_id: &'a str,
  ) -> BoxFuture<'a, StoreResult<Option<RunRecord>>>;

  fn list_run_records_sync(&self, session_id: &str) -> StoreResult<Vec<RunRecord>>;

  /// Whether `run` was launched under another home, logging it once for the startup recovery summary.
  fn skip_foreign_run(&self, session_id: &str, run: &RunRecord) -> StoreResult<bool>;

  fn last_ended_run_id(&self, session_id: &str) -> StoreResult<Option<String>>;

  fn load_events_sync(&self, session_id: &str) -> StoreResult<Arc<Vec<SharedChatEvent>>>;

  fn terminal_outcome(&self, events: &[SharedChatEvent], run_id: &str) -> Option<String>;

  fn terminal_outcome_of<'a>(
    &'a self,
    session_id: &'a str,
    run_id: &'a str,
  ) -> BoxFuture<'a, StoreResult<Option<String>>>;

  fn run_has_terminal_fact(&self, run: &RunRecord, events: &[SharedChatEvent]) -> bool;

  fn register_run_locked<'a>(
    &'a self,
    guard: &'a ControlGuard,
    session_id: &'a str,
    run: RunRecord,
    task_spec: Option<&'a str>,
  ) -> BoxFuture<'a, StoreResult<RunRecord>>;

  /// Change one session slot's fields under the tree control lock, for a controller that records a member with the run
  /// it registers.
  fn set_slot_fields_locked<'a>(
    &'a self,
    guard: &'a ControlGuard,
    session_id: &'a str,
    owner: &'a str,
    values: Map<String, Value>,
  ) -> BoxFuture<'a, StoreResult<()>>;

  fn request_stop<'a>(
    &'a self,
    session_id: &'a str,
    run_id: &'a str,
    reason: &'a str,
  ) -> BoxFuture<'a, StoreResult<StopRequest>>;

  fn deliver_to_successor<'a>(
    &'a self,
    session_id: &'a str,
    event: Value,
  ) -> BoxFuture<'a, StoreResult<Option<String>>>;

  /// The event with `event_id` in the session or one of its successors: what a `deliver_to_successor` call with that
  /// id already delivered.
  fn successor_event(&self, session_id: &str, event_id: &str) -> StoreResult<Option<ChatEvent>>;

  fn dispatch(&self) -> &dyn SequenceDispatch;

  fn completion(&self) -> &dyn SequenceCompletion;

  fn session_events(&self) -> &dyn SequenceSessionEvents;

  fn executor(&self) -> Option<Arc<dyn SequenceExecutor>>;
}

/// The task-tree handle backed by one store instance.
pub struct StoreSequenceTree {
  store: Arc<Store>,
  runtime: SequenceTreeRuntime,
}

impl StoreSequenceTree {
  /// The binding of a sequence tree to the server's store.
  pub fn new(store: Arc<Store>, runtime: SequenceTreeRuntime) -> Self {
    Self { store, runtime }
  }
}

impl SequenceTree for StoreSequenceTree {
  fn startup_stop(&self) -> StartupStop {
    self.runtime.startup_stop.clone()
  }

  fn load_meta<'a>(
    &'a self,
    session_id: &'a str,
  ) -> BoxFuture<'a, StoreResult<Option<SessionMetadata>>> {
    Box::pin(async move { self.store.load_meta(session_id).await })
  }

  fn task_state(&self, session_id: &str) -> StoreResult<String> {
    self.store.task_state(session_id)
  }

  fn config(&self) -> &CharlieBotConfig {
    self.store.config()
  }

  #[track_caller]
  fn control_lock<'a>(&'a self) -> BoxFuture<'a, ControlGuard> {
    // Taken outside an async block, which would report its own position as the caller.
    Box::pin(self.store.control_lock())
  }

  fn run_dir(&self, session_id: &str, run_id: &str) -> PathBuf {
    self.store.run_dir(session_id, run_id)
  }

  fn read_run_sync(&self, session_id: &str, run_id: &str) -> StoreResult<Option<RunRecord>> {
    self.store.read_run_sync(session_id, run_id)
  }

  fn get_run<'a>(
    &'a self,
    session_id: &'a str,
    run_id: &'a str,
  ) -> BoxFuture<'a, StoreResult<Option<RunRecord>>> {
    Box::pin(async move { self.store.read_run_sync(session_id, run_id) })
  }

  fn list_run_records_sync(&self, session_id: &str) -> StoreResult<Vec<RunRecord>> {
    self.store.list_run_records_sync(session_id)
  }

  fn skip_foreign_run(&self, session_id: &str, run: &RunRecord) -> StoreResult<bool> {
    self.store.skip_foreign_run(session_id, run)
  }

  fn last_ended_run_id(&self, session_id: &str) -> StoreResult<Option<String>> {
    self.store.last_ended_run_id(session_id)
  }

  fn load_events_sync(&self, session_id: &str) -> StoreResult<Arc<Vec<SharedChatEvent>>> {
    // Readers get the store's cached live-facts list by reference, never a copy.
    self.store.load_all_facts_shared_sync(session_id)
  }

  fn terminal_outcome(&self, events: &[SharedChatEvent], run_id: &str) -> Option<String> {
    events
      .iter()
      .rfind(|event| {
        event.get("type").and_then(CompactValue::as_str) == Some(event_types::RUN_FINISHED)
          && event.get(event_types::RUN_ID).and_then(CompactValue::as_str) == Some(run_id)
      })
      .and_then(|event| event.get("outcome").and_then(CompactValue::as_str))
      .map(str::to_string)
  }

  fn terminal_outcome_of<'a>(
    &'a self,
    session_id: &'a str,
    run_id: &'a str,
  ) -> BoxFuture<'a, StoreResult<Option<String>>> {
    Box::pin(async move {
      let events = self.store.load_all_facts_shared_sync(session_id)?;
      Ok(self.terminal_outcome(&events, run_id))
    })
  }

  fn run_has_terminal_fact(&self, run: &RunRecord, events: &[SharedChatEvent]) -> bool {
    self.terminal_outcome(events, &run.id).is_some()
  }

  fn register_run_locked<'a>(
    &'a self,
    guard: &'a ControlGuard,
    session_id: &'a str,
    run: RunRecord,
    task_spec: Option<&'a str>,
  ) -> BoxFuture<'a, StoreResult<RunRecord>> {
    Box::pin(async move { self.store.register_run_locked(guard, session_id, run, task_spec).await })
  }

  fn set_slot_fields_locked<'a>(
    &'a self,
    guard: &'a ControlGuard,
    session_id: &'a str,
    owner: &'a str,
    values: Map<String, Value>,
  ) -> BoxFuture<'a, StoreResult<()>> {
    Box::pin(async move {
      self.store.update_task_slot_fields_locked(guard, session_id, owner, values).await.map(|_| ())
    })
  }

  fn request_stop<'a>(
    &'a self,
    session_id: &'a str,
    run_id: &'a str,
    reason: &'a str,
  ) -> BoxFuture<'a, StoreResult<StopRequest>> {
    Box::pin(async move { self.store.request_stop(session_id, run_id, reason).await })
  }

  fn deliver_to_successor<'a>(
    &'a self,
    session_id: &'a str,
    event: Value,
  ) -> BoxFuture<'a, StoreResult<Option<String>>> {
    Box::pin(async move { self.store.deliver_to_successor(session_id, event).await })
  }

  fn successor_event(&self, session_id: &str, event_id: &str) -> StoreResult<Option<ChatEvent>> {
    for meta in self.store.resolve_successor_chain(session_id)? {
      if let Some(event) = self.store.stored_event_sync(&meta.id, event_id)? {
        return Ok(Some(event));
      }
    }
    Ok(None)
  }

  fn dispatch(&self) -> &dyn SequenceDispatch {
    self.runtime.dispatch.as_ref()
  }

  fn completion(&self) -> &dyn SequenceCompletion {
    self.runtime.completion.as_ref()
  }

  fn session_events(&self) -> &dyn SequenceSessionEvents {
    self.runtime.session_events.as_ref()
  }

  fn executor(&self) -> Option<Arc<dyn SequenceExecutor>> {
    self.runtime.executor.as_ref().map(Arc::clone)
  }
}

#[cfg(test)]
mod tests {
  use std::collections::HashMap;
  use std::sync::Mutex;
  use std::sync::OnceLock;

  use charliebot_store::metadata::{SessionMetadata, TaskProfile};
  use charliebot_store::{
    AccountLabelKeeper, AnchorFieldReconciler, CreateTask, RunKind, RunRecord, SequenceArchiveHook,
    SequenceBindingMover, SequenceListingFields, StoreError, StoreHookFuture, StoreHooks,
    TaskCaller,
  };
  use serde_json::{Map, Value};

  use super::*;

  struct TestAccountLabels;

  impl AccountLabelKeeper for TestAccountLabels {
    fn record_account_label(
      &self,
      _meta: &mut SessionMetadata,
      _label: Option<&str>,
    ) -> Result<bool, StoreError> {
      Ok(false)
    }

    fn account_label(&self, _meta: &SessionMetadata) -> Option<String> {
      None
    }
  }

  struct TestAnchorReconciler;

  impl AnchorFieldReconciler for TestAnchorReconciler {
    fn reconcile(
      &self,
      _disk: &SessionMetadata,
      _attempted: &mut SessionMetadata,
    ) -> Result<(), StoreError> {
      Ok(())
    }
  }

  struct TestSequenceHooks;

  impl SequenceListingFields for TestSequenceHooks {
    fn owns_session(&self, _meta: &SessionMetadata) -> bool {
      false
    }

    fn listing_fields(
      &self,
      _session_ids: &[String],
      _now: UtcDateTime,
    ) -> StoreResult<HashMap<String, Map<String, Value>>> {
      Ok(HashMap::new())
    }

    fn sequence_subtree_roots(
      &self,
      _metas: &[Arc<SessionMetadata>],
    ) -> StoreResult<HashMap<String, String>> {
      Ok(HashMap::new())
    }

    fn view_subtree_roots(
      &self,
      _metas: &[Arc<SessionMetadata>],
    ) -> StoreResult<HashMap<String, HashMap<String, String>>> {
      Ok(HashMap::new())
    }
  }

  impl SequenceArchiveHook for TestSequenceHooks {
    fn on_archive<'a>(&'a self, _session_id: &'a str) -> StoreHookFuture<'a, ()> {
      Box::pin(async { Ok(()) })
    }
  }

  impl SequenceBindingMover for TestSequenceHooks {
    fn move_bindings<'a>(&'a self, _source: &'a str, _new: &'a str) -> StoreHookFuture<'a, bool> {
      Box::pin(async { Ok(false) })
    }
  }

  struct TestSequenceRuntime;

  impl SequenceDispatch for TestSequenceRuntime {
    fn admit_input<'a>(
      &'a self,
      _session_id: &'a str,
      _event_type: &'a str,
      _content: &'a str,
      _actor: &'a str,
      _fields: Value,
    ) -> BoxFuture<'a, StoreResult<ChatEvent>> {
      Box::pin(async { Err(StoreError::new("dispatch test seam was called")) })
    }

    fn dispatch_pending<'a>(&'a self, _session_id: &'a str) -> BoxFuture<'a, StoreResult<()>> {
      Box::pin(async { Err(StoreError::new("dispatch test seam was called")) })
    }

    fn report_source_event(
      &self,
      _child_session_id: &str,
      _child_kind: &str,
    ) -> StoreResult<ChatEvent> {
      Err(StoreError::new("dispatch test seam was called"))
    }

    fn deliver_child_report_locked<'a>(
      &'a self,
      _guard: &'a ControlGuard,
      _child_session_id: &'a str,
      _source_event: ChatEvent,
      _outcome: &'a str,
      _summary: &'a str,
      _result_refs: Option<&'a [String]>,
      _recipient: Option<&'a str>,
    ) -> BoxFuture<'a, StoreResult<(ChatEvent, bool)>> {
      Box::pin(async { Err(StoreError::new("dispatch test seam was called")) })
    }

    fn deliver_child_report<'a>(
      &'a self,
      _child_session_id: &'a str,
      _source_event: ChatEvent,
      _outcome: &'a str,
      _summary: &'a str,
      _result_refs: Option<&'a [String]>,
      _recipient: Option<&'a str>,
    ) -> BoxFuture<'a, StoreResult<(ChatEvent, bool)>> {
      Box::pin(async { Err(StoreError::new("dispatch test seam was called")) })
    }

    fn wake_parent_or_retry<'a>(
      &'a self,
      _parent_id: &'a str,
      _report: ChatEvent,
      _wake: &'static str,
    ) -> BoxFuture<'a, ()> {
      Box::pin(async { panic!("dispatch test seam was called") })
    }
  }

  impl SequenceCompletion for TestSequenceRuntime {
    fn evaluate_automatic_completion<'a>(
      &'a self,
      _session_id: &'a str,
      _run_id: &'a str,
      _summary: Option<&'a str>,
      _result_refs: Option<&'a [String]>,
      _request_id: Option<&'a str>,
    ) -> BoxFuture<'a, StoreResult<(usize, Value)>> {
      Box::pin(async { Err(StoreError::new("completion test seam was called")) })
    }

    fn close_sequence_child<'a>(
      &'a self,
      _session_id: &'a str,
      _request_id: &'a str,
      _outcome: &'a str,
      _evidence: &'a Value,
    ) -> BoxFuture<'a, StoreResult<(usize, Value)>> {
      Box::pin(async { Err(StoreError::new("completion test seam was called")) })
    }

    fn restore_chain<'a>(
      &'a self,
      _session_id: &'a str,
      _request_id: &'a str,
      _reason: &'a str,
    ) -> BoxFuture<'a, StoreResult<Vec<String>>> {
      Box::pin(async { Err(StoreError::new("completion test seam was called")) })
    }

    fn restore_chain_locked<'a>(
      &'a self,
      _guard: &'a ControlGuard,
      _session_id: &'a str,
      _request_id: &'a str,
      _actor: &'a str,
      _reason: &'a str,
    ) -> BoxFuture<'a, StoreResult<RestoreOutcome>> {
      Box::pin(async { Err(StoreError::new("completion test seam was called")) })
    }

    fn archive_unsuccessful_worker<'a>(
      &'a self,
      _session_id: &'a str,
      _run_id: &'a str,
      _outcome: &'a str,
    ) -> BoxFuture<'a, StoreResult<bool>> {
      Box::pin(async { Err(StoreError::new("completion test seam was called")) })
    }
  }

  impl SequenceSessionEvents for TestSequenceRuntime {
    fn prime_aggregator<'a>(&'a self, _session_id: &'a str) -> BoxFuture<'a, StoreResult<u64>> {
      Box::pin(async { Err(StoreError::new("session-event test seam was called")) })
    }

    fn announce_appended_event<'a>(
      &'a self,
      _session_id: &'a str,
      _event: &'a ChatEvent,
      _epoch: u64,
    ) -> BoxFuture<'a, StoreResult<()>> {
      Box::pin(async { Err(StoreError::new("session-event test seam was called")) })
    }
  }

  struct TestController {
    session_id: String,
    calls: Arc<Mutex<Vec<&'static str>>>,
    /// The ids the controller names for a listing; `None` keeps every id.
    bound: Option<Vec<String>>,
  }

  impl SequenceController for TestController {
    fn sequence_kind(&self) -> &'static str {
      "synthetic"
    }

    fn redrive<'a>(
      &'a self,
      session_id: &'a str,
      tree: &'a dyn SequenceTree,
    ) -> BoxFuture<'a, anyhow::Result<()>> {
      Box::pin(async move {
        assert_eq!(tree.task_state(session_id)?, "open");
        assert!(tree.load_meta(session_id).await?.is_some());
        self.calls.lock().unwrap().push("redrive");
        Ok(())
      })
    }

    fn launch_context<'a>(
      &'a self,
      meta: &'a SessionMetadata,
      run: &'a RunRecord,
      launch_text: &'a str,
    ) -> BoxFuture<'a, anyhow::Result<Option<String>>> {
      Box::pin(async move {
        assert_eq!(meta.id, self.session_id);
        assert_eq!(run.session_id, self.session_id);
        self.calls.lock().unwrap().push("launch_context");
        Ok(Some(format!("{}:{launch_text}", run.id)))
      })
    }

    fn after_run<'a>(
      &'a self,
      session_id: &'a str,
      _run: &'a RunRecord,
      _quota: Option<&'a QuotaFailure>,
      tree: &'a dyn SequenceTree,
    ) -> BoxFuture<'a, anyhow::Result<()>> {
      Box::pin(async move {
        assert_eq!(tree.list_run_records_sync(session_id)?.len(), 1);
        self.calls.lock().unwrap().push("after_run");
        Ok(())
      })
    }

    fn recover_run<'a>(
      &'a self,
      session_id: &'a str,
      run: &'a RunRecord,
      outcome: Option<&'a str>,
      tree: &'a dyn SequenceTree,
    ) -> BoxFuture<'a, anyhow::Result<bool>> {
      Box::pin(async move {
        assert_eq!(tree.read_run_sync(session_id, &run.id)?.as_ref(), Some(run));
        self.calls.lock().unwrap().push("recover_run");
        Ok(outcome.is_some())
      })
    }

    fn reconcile_interrupted<'a>(
      &'a self,
      tree: &'a dyn SequenceTree,
    ) -> BoxFuture<'a, anyhow::Result<()>> {
      Box::pin(async move {
        let _guard = tree.control_lock().await;
        assert!(!tree.load_events_sync(&self.session_id)?.is_empty());
        self.calls.lock().unwrap().push("reconcile_interrupted");
        Ok(())
      })
    }

    fn binding(&self, _session_id: &str) -> Option<Arc<dyn SequenceBinding>> {
      None
    }

    fn owns_session(&self, _meta: &SessionMetadata) -> bool {
      false
    }

    fn listing_fields(
      &self,
      _session_ids: &[String],
      _now: UtcDateTime,
    ) -> HashMap<String, Map<String, Value>> {
      HashMap::new()
    }

    fn bound_session_ids(&self) -> Option<Vec<String>> {
      self.bound.clone()
    }
  }

  fn controller_calls() -> Arc<Mutex<Vec<&'static str>>> {
    static CALLS: OnceLock<Arc<Mutex<Vec<&'static str>>>> = OnceLock::new();
    Arc::clone(CALLS.get_or_init(|| Arc::new(Mutex::new(Vec::new()))))
  }

  fn naming_controller(bound: Option<Vec<String>>) -> Arc<dyn SequenceController> {
    Arc::new(TestController {
      session_id: "sequence-node".to_string(),
      calls: controller_calls(),
      bound,
    })
  }

  #[test]
  fn a_listing_asks_only_about_the_sessions_every_controller_names() {
    let controller = naming_controller(Some(vec!["sequence-node".to_string()]));
    let ids = ["sequence-node".to_string(), "plain-session".to_string()];

    let narrowed = listing_session_ids([&controller].into_iter(), &ids);

    assert_eq!(narrowed.as_ref(), ["sequence-node".to_string()]);
  }

  #[test]
  fn a_controller_that_cannot_name_its_sessions_keeps_every_id() {
    let controller = naming_controller(None);
    let ids = ["sequence-node".to_string(), "plain-session".to_string()];

    let narrowed = listing_session_ids([&controller].into_iter(), &ids);

    assert_eq!(narrowed.as_ref(), ids.as_slice());
  }

  #[tokio::test]
  async fn controller_drives_every_run_method_over_store_sequence_tree() {
    controller_calls().lock().unwrap().clear();
    let controller: Arc<dyn SequenceController> = Arc::new(TestController {
      session_id: "sequence-node".to_string(),
      calls: controller_calls(),
      bound: None,
    });

    let home = tempfile::tempdir().unwrap();
    let cfg = charliebot_core::config::load_config(
      home.path(),
      &charliebot_core::config::ConfigSchema::default(),
    )
    .unwrap();
    let hooks = Arc::new(TestSequenceHooks);
    let store = Arc::new(
      Store::new(
        cfg,
        Vec::new(),
        StoreHooks {
          account_labels: Some(Arc::new(TestAccountLabels)),
          anchor_reconciler: Some(Arc::new(TestAnchorReconciler)),
          sequence_listing: Some(hooks.clone()),
          sequence_archive: Some(hooks.clone()),
          sequence_binding_mover: Some(hooks.clone()),
          runtime_events: Some(Arc::new(charliebot_store::EmptyRuntimeEventHooks)),
        },
      )
      .unwrap(),
    );
    let session_id = "sequence-node";
    let meta = store
      .create_task(
        CreateTask {
          request_id: "sequence-node-request".to_string(),
          task_parent_id: None,
          profile: TaskProfile::Manager,
          task: None,
          name: Some("Sequence node".to_string()),
          backend: Some("synthetic".to_string()),
          group: None,
          session_id: Some(session_id.to_string()),
        },
        TaskCaller::System,
        Map::new(),
      )
      .await
      .unwrap();
    let run = RunRecord {
      charliebot_home: None,
      id: "sequence-run".to_string(),
      session_id: session_id.to_string(),
      kind: RunKind::Work,
      input_event_ids: Vec::new(),
      task_spec_hash: None,
      task_spec_ref: None,
      prompt_snapshot_ref: None,
      retry_of_run_id: None,
      review_of_run_id: None,
      backend: Some("synthetic".to_string()),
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
    };
    let run = {
      let guard = store.control_lock().await;
      store.register_run_locked(&guard, session_id, run, Some("synthetic task")).await.unwrap()
    };
    let runtime = Arc::new(TestSequenceRuntime);
    let tree_store = Arc::clone(&store);
    let tree = StoreSequenceTree::new(
      store,
      SequenceTreeRuntime {
        dispatch: runtime.clone(),
        completion: runtime.clone(),
        session_events: runtime,
        executor: None,
        startup_stop: StartupStop::default(),
      },
    );
    tree_store.clear_chat_events_cache(session_id);
    let reads_before_facts = tree_store.history_work().file_reads;
    let first_facts = tree.load_events_sync(session_id).unwrap();
    let reads_after_first_facts = tree_store.history_work().file_reads;
    let second_facts = tree.load_events_sync(session_id).unwrap();
    assert!(Arc::ptr_eq(&first_facts, &second_facts));
    assert_eq!(reads_after_first_facts, reads_before_facts + 1);
    assert_eq!(tree_store.history_work().file_reads, reads_after_first_facts);
    controller.redrive(session_id, &tree).await.unwrap();
    assert_eq!(
      controller.launch_context(&meta, &run, "launch").await.unwrap().as_deref(),
      Some("sequence-run:launch")
    );
    controller.after_run(session_id, &run, None, &tree).await.unwrap();
    assert!(controller.recover_run(session_id, &run, Some("success"), &tree).await.unwrap());
    controller.reconcile_interrupted(&tree).await.unwrap();

    assert_eq!(
      *controller_calls().lock().unwrap(),
      ["redrive", "launch_context", "after_run", "recover_run", "reconcile_interrupted"]
    );
  }
}

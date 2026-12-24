//! Durable task nodes, fact-derived tree state, and delegation authorization.

use charliebot_core::off_worker::off_worker;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::fs::{self, File};
use std::io::ErrorKind;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, LazyLock};
use std::time::Duration;
#[cfg(any(test, feature = "test-hooks"))]
use std::time::Instant;

use charliebot_core::home::{PROMPT_BODIES_DIR_NAME, prompt_body_file_name};
use charliebot_core::metadata_slot::{METADATA_FILE_NAME, MetadataFile, MetadataSlot};
use charliebot_core::text_repr::sha256_hex;
use charliebot_core::{event_types, fsutil};
use regex::Regex;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::chat_event_type::{ChatEventType, UnnamedPass, log_unnamed};
use crate::chat_events;
use crate::compact::CompactValue;
use crate::event_types::ChatEvent;
use crate::model_switch_events;

use crate::control_events::{self, ACTOR_AGENT, ACTOR_SYSTEM, ACTOR_USER};
use crate::event_types::{FileIdentity, SharedChatEvent};
use crate::events::LiveHistory;
use crate::handed_page;
use crate::layout;
use crate::lifecycle_replay::{LIFECYCLE_STATE_TYPES, replays_lifecycle_fact};
use crate::metadata::{
  EventRef, HAS_RUNNING_TASKS, PARENT_SESSION_ID, PENDING_TRIGGER_COUNT, PROMPT_RULES_FIELD,
  SUCCESSOR_SESSION_ID, SessionMetadata, SessionStatus, TASK_SCHEDULE_SLOTS, TASK_STATE,
  THINKING_SINCE, TaskApprover, TaskProfile, TaskSpec, UtcDateTime, WORK_STATE,
};
use crate::page_links::{FoldSession, record_links};
use crate::path_error;
use crate::request_probe::{self, Lap};
use crate::run_facts::{CachedRunFacts, RunFacts};
use crate::run_records::{HostBoot, RunDisplayState, RunOutcomeKind, RunRecord};
use crate::task_reparent;
#[cfg(test)]
pub(crate) use crate::task_tree_state::IdentityStage;
pub(crate) use crate::task_tree_state::{
  CachedActivity, CachedNodeFacts, CachedNodeState, CachedRunFactsAt, CachedTreePage, EventIdIndex,
  NodeFactsKey, NodeStateKey, TreeIndex, TreeIndexInput,
};
pub use crate::task_tree_state::{NodeFacts, TaskFacts, TaskState, TaskTreeActivity, TaskTreeRow};
use crate::task_tree_state::{
  TASK_ANCESTOR_HOP_LIMIT, TreeIndexSlot, ancestor_ids, index_meta, revision_of, structural_line,
  task_below_caller, within_caller_subtree,
};
use crate::trigger_files;
use crate::waiting_clicks::fold_click_message;
use crate::waiting_item_id::web_status_item_ids;
use crate::{ControlGuard, Store, StoreError, StoreResult};

pub(crate) const TREE_INDEX_TTL: Duration = Duration::from_secs(2);

// The facts a node's Run verdicts read: terminal outcomes and stop requests.
const RUN_FACT_TYPES: &[&str] = &[event_types::RUN_FINISHED, event_types::RUN_STOP_REQUESTED];
// Bound on the non-archived descendants one subtree walk may hold. Archived ones do not count.
pub(crate) const TASK_DESCENDANT_NODE_LIMIT: usize = 1000;
const SUCCESSOR_HOP_LIMIT: usize = 100;
const TASK_FACTS_STOP_CHECK_INTERVAL: usize = 256;
/// The refusal for an agent create outside its own open manager task (`task_sessions.AGENT_CREATE_SCOPE_REFUSAL`).
pub const AGENT_CREATE_SCOPE_REFUSAL: &str =
  "an agent may only create a task directly under its own open manager task";
/// The refusal for a task create without a request id (`task_sessions.TASK_CREATE_REQUEST_ID_REQUIRED`).
pub const TASK_CREATE_REQUEST_ID_REQUIRED: &str = "request_id is required for task creation";

/// One create request, including its stable identity inputs.
#[derive(Clone, Debug)]
pub struct CreateTask {
  pub request_id: String,
  pub task_parent_id: Option<String>,
  pub profile: TaskProfile,
  pub task: Option<TaskSpec>,
  pub name: Option<String>,
  pub backend: Option<String>,
  pub group: Option<String>,
  pub session_id: Option<String>,
}

/// The verified source of a task create request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TaskCaller {
  Operator,
  System,
  Agent { session_id: String },
}

/// The task fields of one PATCH body. A `None` field is absent from the body and changes nothing. `Some(None)` is an
/// explicit null, which clears the field where the model allows it. `name` has no explicit null: a `None` name
/// changes nothing.
#[derive(Clone, Debug, Default)]
pub struct PatchTask {
  pub name: Option<String>,
  pub task_parent_id: Option<Option<String>>,
  pub profile: Option<Option<TaskProfile>>,
  pub task: Option<Option<TaskSpec>>,
  pub subtree_prompt: Option<Option<String>>,
  pub node_prompt: Option<Option<String>>,
  pub approver: Option<TaskApprover>,
}

impl PatchTask {
  /// Whether the body sets `task_parent_id` and no other field: the one change the system caller may make.
  fn sets_only_parent(&self) -> bool {
    self.task_parent_id.is_some()
      && self.name.is_none()
      && self.profile.is_none()
      && self.task.is_none()
      && self.subtree_prompt.is_none()
      && self.node_prompt.is_none()
      && self.approver.is_none()
  }

  /// Whether the body sets `task_parent_id` or `approver` and no other field: the two changes an agent may ask for.
  fn sets_only_agent_fields(&self) -> bool {
    let other_fields = self.name.is_some()
      || self.profile.is_some()
      || self.task.is_some()
      || self.subtree_prompt.is_some()
      || self.node_prompt.is_some();
    !other_fields && self.task_parent_id.is_some() != self.approver.is_some()
  }
}

/// The structural guards that the task dispatcher answers for a node (`TaskTreeManager.pending_input_blockers` and
/// `TaskInputDispatcher.undelivered_report_blockers`). The store does not own them. The dispatcher reads the input
/// boundary and the report deliveries through the store, so the dispatcher implements this trait and the caller passes
/// it in.
pub trait StructuralBlockers: Send + Sync {
  /// The blockers of the node's unprocessed task inputs. Empty when it has none.
  fn pending_input_blockers(&self, session_id: &str) -> StoreResult<Vec<String>>;
  /// One blocker for each close report that the node still owes its fixed recipient.
  fn undelivered_report_blockers(&self, session_id: &str) -> StoreResult<Vec<String>>;
}

/// A read-path view of the facts already retained for this node.
///
/// Keeping a second Run-facts fold here duplicated the task facts' outcomes and stop requests for every read node.
/// Sharing the fact snapshot preserves one fold, one invalidation key, and one owner for the event history.
#[derive(Clone, Debug)]
pub struct NodeState {
  facts: Arc<NodeFacts>,
  pub runs: Arc<RunFacts>,
  malformed_task_events: Option<Arc<Vec<SharedChatEvent>>>,
}

impl NodeState {
  /// The task state, or the error that [`Store::facts_of`] returns for the same history.
  pub fn task_state(&self) -> StoreResult<&str> {
    Ok(self.facts.task()?.task_state.as_str())
  }

  /// The actor of the newest `task_closed` fact, or None when that fact has no actor. A reopen keeps the older close
  /// facts, so this names the archiving close only while the node is archived.
  /// An archived node's newest close is the fact that archived it: `user` for an operator archive, `agent` for a
  /// manager's archive, `system` for the session's own archive and `server` for the archive time limit.
  pub fn latest_close_actor(&self) -> StoreResult<Option<String>> {
    Ok(
      self
        .facts
        .task()?
        .close_events
        .last()
        .and_then(|close| close.get(crate::control_events::ACTOR_FIELD))
        .and_then(CompactValue::as_str)
        .map(str::to_string),
    )
  }

  pub fn display_state(
    &self,
    run: &RunRecord,
    boot: &mut HostBoot,
  ) -> StoreResult<RunDisplayState> {
    self.runs.display_state(run, boot, || self.withheld_reason(&run.id))
  }

  /// Whether the node's history records a `run_launch_withheld` reason for `run_id`, the question that
  /// `withheld_reason_in_events` answers for a queued run. The scan runs only when [`Self::display_state`]'s closure
  /// asks it, so a settled run never walks the history.
  fn withheld_reason(&self, run_id: &str) -> bool {
    match (self.facts.task.as_ref(), self.malformed_task_events.as_deref()) {
      (Ok(task), None) => has_withheld_reason(
        task.events_by_id.events_naming(run_id).iter().map(|event| event.as_ref()),
        run_id,
      ),
      (Err(_), Some(events)) => {
        has_withheld_reason(events.iter().map(|event| event.as_ref()), run_id)
      }
      (Err(_), None) => {
        unreachable!("an invalid task fold retains the source events for Run display-state reads")
      }
      (Ok(_), Some(_)) => unreachable!("valid task facts do not retain a fallback event view"),
    }
  }
}

fn has_withheld_reason<'a>(events: impl Iterator<Item = &'a ChatEvent>, run_id: &str) -> bool {
  let mut withheld = None;
  for event in events {
    if event.get("type").and_then(CompactValue::as_str) == Some(event_types::RUN_LAUNCH_WITHHELD)
      && event.get(event_types::RUN_ID).and_then(CompactValue::as_str) == Some(run_id)
    {
      withheld =
        event.get("reason").and_then(CompactValue::as_str).filter(|reason| !reason.is_empty());
    }
  }
  withheld.is_some()
}

impl Deref for NodeState {
  type Target = NodeFacts;

  fn deref(&self) -> &Self::Target {
    &self.facts
  }
}

impl Default for TaskFacts {
  fn default() -> Self {
    Self {
      task_state: "open".to_string(),
      run_outcomes: HashMap::new(),
      run_outcome_string_none_ids: HashSet::new(),
      run_finish_positions: HashMap::new(),
      confirmed_input_ids: HashSet::new(),
      input_candidates: Vec::new(),
      imported_pending_ids: HashSet::new(),
      boundary_index: None,
      boundary_open: true,
      close_events: Vec::new(),
      close_requests: Vec::new(),
      page_handed_over: false,
      user_spoke_after_page: false,
      close_request_ids: HashSet::new(),
      first_close_by_request: HashMap::new(),
      delivered_reports: HashSet::new(),
      linked_pages: BTreeSet::new(),
      clicked: Vec::new(),
      model_switches: Vec::new(),
      events_by_id: EventIdIndex::default(),
      covered: 0,
    }
  }
}

impl TaskFacts {
  /// The terminal outcome represented by this task-facts snapshot.
  pub fn terminal_run_outcome(&self, run_id: &str) -> StoreResult<Option<RunOutcomeKind>> {
    let Some(outcome) = self.run_outcomes.get(run_id) else {
      return Ok(None);
    };
    if outcome == "None" && !self.run_outcome_string_none_ids.contains(run_id) {
      return Ok(None);
    }
    RunOutcomeKind::parse(outcome).map(Some).ok_or_else(|| {
      StoreError::new(format!("run {run_id} has unknown terminal outcome {outcome:?}"))
    })
  }
}

/// The prompt rule scope whose fact is being reconciled.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PromptScope {
  Subtree,
  Node,
}

impl PromptScope {
  pub(crate) fn as_str(self) -> &'static str {
    match self {
      Self::Subtree => "subtree",
      Self::Node => "node",
    }
  }

  fn metadata_ref(self, meta: &SessionMetadata) -> Option<&str> {
    match self {
      Self::Subtree => meta.subtree_prompt_ref.as_deref(),
      Self::Node => meta.node_prompt_ref.as_deref(),
    }
  }

  fn set_metadata_ref(self, meta: &mut SessionMetadata, value: Option<String>) {
    match self {
      Self::Subtree => meta.subtree_prompt_ref = value,
      Self::Node => meta.node_prompt_ref = value,
    }
  }
}

/// One page of a parent's child rows, and whether a further matching row follows them.
///
/// The rows are shared. A page the memo serves hands out the same allocation as the pass that rendered it. So the
/// pointer names the page a repeat request reads.
pub struct TaskTreePage {
  pub rows: Arc<Vec<TaskTreeRow>>,
  pub has_more: bool,
}

/// The inputs that name one tree page: the index build, the run-record generation and the request's page fields.
#[derive(Clone, Copy)]
struct TreePageKey<'a> {
  build_id: u64,
  records_generation: u64,
  parent_id: Option<&'a str>,
  include_archived: bool,
  after: Option<&'a (UtcDateTime, String)>,
  limit: usize,
}

/// The identity of one session's live history file, resolved from the open sessions directory.
fn history_identity_at(sessions_dir: &File, session_id: &str) -> StoreResult<Option<FileIdentity>> {
  FileIdentity::read_at_cstr(sessions_dir, &history_path(session_id)?)
}

/// One session's live history file, relative to the sessions directory.
fn history_path(session_id: &str) -> StoreResult<CString> {
  let relative =
    format!("{session_id}/{}/{}", layout::DATA_DIR_NAME, layout::CHAT_EVENTS_FILE_NAME);
  CString::new(relative.as_str())
    .map_err(|_| StoreError::new(format!("{relative}: the path holds a NUL byte")))
}

/// The history paths of `ids`, in the argument order.
///
/// A page memo stores these with the page, so a repeat request stats the paths it read instead of formatting one path
/// per row.
fn history_paths(ids: &[String]) -> StoreResult<Vec<CString>> {
  ids.iter().map(|session_id| history_path(session_id)).collect()
}

/// A shared task-tree index snapshot for read-only projections.
#[derive(Clone)]
pub struct TaskTreeSnapshot {
  pub(crate) index: Arc<TreeIndex>,
}

impl TaskTreeSnapshot {
  /// The revision that binds task-tree page cursors to this snapshot.
  pub fn revision(&self) -> &str {
    &self.index.revision
  }

  /// Identifies the index build this snapshot was taken from.
  pub fn build_id(&self) -> u64 {
    self.index.build_id
  }

  /// Return one task's metadata from the snapshot.
  pub fn meta(&self, session_id: &str) -> StoreResult<&SessionMetadata> {
    index_meta(&self.index, session_id)
  }

  /// Return direct children in the snapshot's creation order.
  pub fn child_ids(&self, parent_id: Option<&str>) -> &[String] {
    let key = parent_id.map(str::to_string);
    self.index.children.get(&key).map_or(&[], Vec::as_slice)
  }
}

/// One read pass over task-tree nodes: each node's history identity, lifecycle state and activity, read once.
///
/// A row reads a node from several places: its own state and activity, its descendants' open and running counts,
/// and the archive inheritance of its subtree. The pass holds one verdict per node, so an append that lands during
/// the pass is seen by every read of that node or by none. Each activity verdict is keyed on its node's own
/// run-record generation, read before the node's run records.
pub(crate) struct NodeReads<'a> {
  store: &'a Store,
  identities: HashMap<String, Option<FileIdentity>>,
  states: HashMap<String, TaskState>,
  activities: HashMap<String, TaskTreeActivity>,
  /// Whether a verdict judged a process through `/proc`. Such a verdict depends on state no file records, so the
  /// page it belongs to cannot be served from the memo.
  proc_dependent: bool,
}

impl<'a> NodeReads<'a> {
  pub(crate) fn new(store: &'a Store) -> Self {
    Self {
      store,
      identities: HashMap::new(),
      states: HashMap::new(),
      activities: HashMap::new(),
      proc_dependent: false,
    }
  }

  /// Take identities already read for this pass, so the page reads no history twice.
  fn seed_identities(&mut self, ids: Vec<String>, identities: Vec<Option<FileIdentity>>) {
    let id_identity_pairs = ids.into_iter().zip(identities);
    for (session_id, identity) in id_identity_pairs {
      self.identities.entry(session_id).or_insert(identity);
    }
  }

  /// The histories this pass read, with the identity each was read at.
  fn identities_read(&self) -> Vec<(String, Option<FileIdentity>)> {
    self.identities.iter().map(|(session_id, identity)| (session_id.clone(), *identity)).collect()
  }

  fn identity(&mut self, session_id: &str) -> StoreResult<Option<FileIdentity>> {
    if let Some(identity) = self.identities.get(session_id) {
      return Ok(*identity);
    }
    let identity = self.store.history_identity(session_id)?;
    self.identities.insert(session_id.to_string(), identity);
    Ok(identity)
  }

  /// The node's lifecycle state from its history at the pass's identity.
  pub(crate) fn task_state(&mut self, session_id: &str) -> StoreResult<TaskState> {
    if let Some(state) = self.states.get(session_id) {
      return Ok(state.clone());
    }
    let identity = self.identity(session_id)?;
    let state = self.store.task_state_at(session_id, identity, false)?;
    self.states.insert(session_id.to_string(), state.clone());
    Ok(state)
  }

  /// Whether the node is archived, counting an archived ancestor, with this pass's states.
  fn archived(
    &mut self,
    index: &TreeIndex,
    session_id: &str,
    memo: &mut HashMap<String, bool>,
  ) -> StoreResult<bool> {
    archived_with(index, session_id, memo, &mut |node_id| self.task_state(node_id))
  }

  /// Every descendant of the node in depth-first order, judged archived with this pass's states.
  fn descendant_ids(&mut self, index: &TreeIndex, session_id: &str) -> StoreResult<Vec<String>> {
    let mut never_stop = || false;
    let mut memo = HashMap::new();
    let mut is_archived = |node: &str| self.archived(index, node, &mut memo);
    Ok(
      descendant_ids_until(index, session_id, &mut is_archived, &mut never_stop)?
        .expect("the no-stop descendant walk completes"),
    )
  }

  /// The node's activity. A queued run reads this pass's task state for its gate.
  pub(crate) fn activity(&mut self, session_id: &str) -> StoreResult<TaskTreeActivity> {
    if let Some(activity) = self.activities.get(session_id) {
      return Ok(activity.clone());
    }
    self.store.task_tree_activity_calls.fetch_add(1, Ordering::Relaxed);
    let identity = self.identity(session_id)?;
    // The generation is read before the derivation, so a write during it leaves the verdict stale when it is stored.
    let session_gen = self.store.session_records_generation(session_id);
    let activity = match self.store.memoized_activity(session_id, identity, session_gen) {
      Some(activity) => activity,
      None => {
        let (activity, read_proc) = self.derive_activity(session_id, identity)?;
        self.proc_dependent |= read_proc;
        if !read_proc {
          self.store.memoize_activity(session_id, identity, session_gen, activity.clone());
        }
        activity
      }
    };
    self.activities.insert(session_id.to_string(), activity.clone());
    Ok(activity)
  }

  /// Derive the activity from the run records and, when a run is unsettled, the run facts at the pass's identity.
  ///
  /// Returns whether the derivation read `/proc` for a launched run's liveness. Such a verdict is not memoized.
  fn derive_activity(
    &mut self,
    session_id: &str,
    identity: Option<FileIdentity>,
  ) -> StoreResult<(TaskTreeActivity, bool)> {
    let runs = self.store.list_run_records_sync(session_id)?;
    let facts = if runs.iter().any(|run| run.ended_at.is_none()) {
      self.store.run_facts_at(session_id, identity)?
    } else {
      Arc::new(RunFacts::default())
    };
    let mut boot = HostBoot::default();
    let mut running = false;
    let mut waiting = false;
    for run in &runs {
      // A record with ended_at is settled: the finish path writes ended_at only after the terminal fact lands.
      if run.ended_at.is_some() {
        continue;
      }
      // The activity's queued verdict reads the task-open gate below, never a withheld reason.
      match facts.display_state(run, &mut boot, || false)? {
        RunDisplayState::Running => running = true,
        // Queued and withheld runs both wait on an open task. A closed task's queued run never launches.
        RunDisplayState::Queued | RunDisplayState::Withheld => {
          if self.task_state(session_id)? == "open" {
            waiting = true;
          }
        }
        RunDisplayState::Attention
        | RunDisplayState::Stopped
        | RunDisplayState::Success
        | RunDisplayState::Failed
        | RunDisplayState::Interrupted => {}
      }
    }
    let work_state = if running {
      "running"
    } else if waiting {
      "waiting"
    } else {
      "idle"
    };
    let activity =
      TaskTreeActivity { has_running_tasks: running, work_state: work_state.to_string() };
    Ok((activity, boot.was_read()))
  }
}

impl Store {
  /// Read one session through the metadata cache.
  pub async fn load_meta(&self, session_id: &str) -> StoreResult<Option<SessionMetadata>> {
    self.get_session(session_id).await
  }

  /// Read one required task node through the metadata cache.
  pub async fn load_task_meta(&self, session_id: &str) -> StoreResult<SessionMetadata> {
    self
      .load_meta(session_id)
      .await?
      .ok_or_else(|| StoreError::not_found(format!("task {session_id} not found")))
  }

  /// Return the selected home’s immutable prompt body directory.
  pub fn prompt_bodies_dir(&self) -> PathBuf {
    self.cfg.charliebot_home.join(PROMPT_BODIES_DIR_NAME)
  }

  /// Read all durable facts and fold the task lifecycle and input boundary.
  pub fn facts_of(&self, session_id: &str) -> StoreResult<TaskFacts> {
    Ok(self.node_facts(session_id)?.task()?.clone())
  }

  /// The node's folded facts, shared. A read after appends folds only the events appended since the last read.
  ///
  /// The memo answers what a fold of [`Store::load_all_facts`] answers because its key covers every input of that
  /// read: the live-cache generation and the archived extent. A list-identity key and suffix cursor keep the fold
  /// incremental. `node_facts_cache` stays resident across recovery eviction. A load from disk takes a new
  /// generation. Within one
  /// generation the cached list changes only by `append_chat_event` pushes, which the suffix fold extends.
  pub fn node_facts(&self, session_id: &str) -> StoreResult<Arc<NodeFacts>> {
    let mut never_stop = || false;
    Ok(self.node_facts_until(session_id, &mut never_stop)?.expect("the no-stop fold completes"))
  }

  /// The current run facts from the 64-history memo.
  pub fn run_facts(&self, session_id: &str) -> StoreResult<Arc<RunFacts>> {
    let mut never_stop = || false;
    Ok(
      self
        .run_facts_until(session_id, &mut never_stop)?
        .expect("the no-stop run-facts read completes"),
    )
  }

  /// Whether the session's run facts give `run_id` a terminal outcome. A run with one has ended, so a resume of it has
  /// nothing to follow.
  pub fn run_has_terminal_outcome(&self, session_id: &str, run_id: &str) -> StoreResult<bool> {
    Ok(self.run_facts(session_id)?.terminal_outcome(run_id)?.is_some())
  }

  /// Read run facts with the memo bound and check the stop flag between event blocks.
  pub fn run_facts_until(
    &self,
    session_id: &str,
    should_stop: &mut impl FnMut() -> bool,
  ) -> StoreResult<Option<Arc<RunFacts>>> {
    if self.node_facts_until(session_id, should_stop)?.is_none() {
      return Ok(None);
    }
    let node_entry = self
      .node_facts_cache
      .lock()
      .expect("node facts cache mutex is not poisoned")
      .get(session_id)
      .cloned()
      .expect("a node facts read stores its covered history");
    let archived = node_entry.archived;
    let (identity, live) = match self.live_history(session_id)? {
      LiveHistory::Cached { identity, events, .. } => (identity, events),
      LiveHistory::Cold(file) => {
        // Node facts sealed at this log identity: the outcomes memo's facts at the same identity fold the same history.
        if let Some(file) = file
          && node_entry.key == NodeFactsKey::File(file)
          && let Some(sealed) = self
            .run_facts_by_session
            .lock()
            .expect("run facts by session mutex is not poisoned")
            .get(session_id)
            .filter(|cached| cached.identity == Some(file))
        {
          return Ok(Some(Arc::clone(&sealed.facts)));
        }
        let Some((_generation, identity, events)) =
          self.live_events_with_generation_until(session_id, should_stop)?
        else {
          return Ok(None);
        };
        (identity, events)
      }
    };
    let cached =
      self.run_facts_memo.lock().expect("run facts memo mutex is not poisoned").get(&identity);
    if let Some(cached) = cached.as_ref().filter(|cached| cached.covered == live.len()) {
      return Ok(Some(Arc::clone(&cached.facts)));
    }
    let (covered, mut facts) = if let Some(cached) = &cached {
      if cached.covered > live.len() {
        return Err(StoreError::new("run facts memo covers more events than the current history"));
      }
      (cached.covered, cached.facts.as_ref().clone())
    } else {
      let Some(start) = self.covered_facts(session_id, archived, live.len(), should_stop)? else {
        return Ok(None);
      };
      (start.covered, start.runs)
    };
    if !off_worker(|| observe_run_facts(&mut facts, &live[covered..], should_stop))? {
      return Ok(None);
    }
    let facts = Arc::new(facts);
    self.run_facts_memo.lock().expect("run facts memo mutex is not poisoned").insert(
      CachedRunFacts {
        identity,
        events: Arc::clone(&live),
        covered: live.len(),
        facts: Arc::clone(&facts),
      },
    );
    Ok(Some(facts))
  }

  /// Fold a node's task and run facts, checking `should_stop` every bounded block of history events.
  ///
  /// A stopped fold returns `None` and leaves the previous memo intact.
  pub fn node_facts_until(
    &self,
    session_id: &str,
    should_stop: &mut impl FnMut() -> bool,
  ) -> StoreResult<Option<Arc<NodeFacts>>> {
    if should_stop() {
      return Ok(None);
    }
    let (generation, list_identity, live) = match self.live_history(session_id)? {
      LiveHistory::Cached { generation, identity, events, .. } => (generation, identity, events),
      LiveHistory::Cold(identity) => {
        let archived = self.read_archive_offset(session_id)?;
        if let Some(identity) = identity
          && let Some(entry) = self
            .node_facts_cache
            .lock()
            .expect("node facts cache mutex is not poisoned")
            .get(session_id)
          && entry.key == NodeFactsKey::File(identity)
          && entry.archived == archived
        {
          return Ok(Some(Arc::clone(&entry.facts)));
        }
        // A boot checkpoint covers this log's prefix: it answers the same fold from the appended bytes, without the
        // whole-log load. It validates against the log first, so a stale one falls through to the scan below.
        if let Some(identity) = identity
          && let Some(facts) =
            self.checkpoint_facts_until(session_id, identity, archived, should_stop)?
        {
          return Ok(Some(facts));
        }
        if identity.is_some() {
          // A cold log folds from its scan and seal, which parse no chat content and keep no history.
          return self.cold_node_facts_until(session_id, should_stop);
        }
        let Some(events) = self.live_events_with_generation_until(session_id, should_stop)? else {
          return Ok(None);
        };
        events
      }
    };
    self.node_facts_of(session_id, generation, list_identity, &live, should_stop)
  }

  pub(crate) fn node_facts_of(
    &self,
    session_id: &str,
    generation: u64,
    list_identity: Arc<()>,
    live: &Arc<Vec<SharedChatEvent>>,
    should_stop: &mut impl FnMut() -> bool,
  ) -> StoreResult<Option<Arc<NodeFacts>>> {
    if should_stop() {
      return Ok(None);
    }
    let archived = self.read_archive_offset(session_id)?;
    let run_facts_identity = Arc::clone(&list_identity);
    let cached_runs = self
      .run_facts_memo
      .lock()
      .expect("run facts memo mutex is not poisoned")
      .get(&run_facts_identity);
    let cached = self
      .node_facts_cache
      .lock()
      .expect("node facts cache mutex is not poisoned")
      .get(session_id)
      .cloned();
    let mut folded_runs = None;
    let mut entry = match cached {
      Some(entry)
        if entry.key == (NodeFactsKey::Cached { generation, covered: entry.covered })
          && entry.archived == archived
          && entry.covered <= live.len() =>
      {
        entry
      }
      _ => {
        let Some(start) = self.covered_facts(session_id, archived, live.len(), should_stop)? else {
          return Ok(None);
        };
        if start.covered == 0 {
          self.history_work.full_folds.fetch_add(1, Ordering::Relaxed);
          self.history_work.folded_events.fetch_add(archived as u64, Ordering::Relaxed);
        }
        folded_runs = Some(start.runs);
        CachedNodeFacts {
          key: NodeFactsKey::Cached { generation, covered: start.covered },
          list_identity: Arc::clone(&list_identity),
          archived,
          covered: start.covered,
          facts: Arc::new(start.facts),
        }
      }
    };
    if entry.covered < live.len() {
      let suffix = &live[entry.covered..];
      let mut runs = if let Some(runs) = folded_runs.take() {
        Some(runs)
      } else {
        cached_runs
          .as_ref()
          .filter(|cached| cached.covered == entry.covered)
          .map(|cached| cached.facts.as_ref().clone())
      };
      if !off_worker(|| {
        fold_node_facts_from(
          &self.fold_session(session_id),
          Arc::make_mut(&mut entry.facts),
          suffix,
          archived + entry.covered,
          should_stop,
          runs.as_mut(),
        )
      })? {
        return Ok(None);
      }
      self.history_work.folded_events.fetch_add(suffix.len() as u64, Ordering::Relaxed);
      entry.covered = live.len();
      folded_runs = runs;
    }
    if let Some(runs) = folded_runs {
      self.run_facts_memo.lock().expect("run facts memo mutex is not poisoned").insert(
        CachedRunFacts {
          identity: Arc::clone(&run_facts_identity),
          events: Arc::clone(live),
          covered: live.len(),
          facts: Arc::new(runs),
        },
      );
    } else if !cached_runs.as_ref().is_some_and(|cached| cached.covered == live.len()) {
      let mut runs = cached_runs.map(|cached| (cached.covered, cached.facts.as_ref().clone()));
      if let Some((covered, facts)) = &mut runs {
        if *covered < live.len()
          && !off_worker(|| observe_run_facts(facts, &live[*covered..], should_stop))?
        {
          return Ok(None);
        }
      } else {
        let Some(mut start) = self.covered_facts(session_id, archived, live.len(), should_stop)?
        else {
          return Ok(None);
        };
        if !off_worker(|| observe_run_facts(&mut start.runs, &live[start.covered..], should_stop))?
        {
          return Ok(None);
        }
        runs = Some((live.len(), start.runs));
      }
      if let Some((covered, facts)) = runs {
        self.run_facts_memo.lock().expect("run facts memo mutex is not poisoned").insert(
          CachedRunFacts {
            identity: Arc::clone(&run_facts_identity),
            events: Arc::clone(live),
            covered: live.len().max(covered),
            facts: Arc::new(facts),
          },
        );
      }
    }
    let facts = Arc::clone(&entry.facts);
    entry.list_identity = list_identity;
    entry.key = NodeFactsKey::Cached { generation, covered: entry.covered };
    self
      .node_facts_cache
      .lock()
      .expect("node facts cache mutex is not poisoned")
      .insert(session_id.to_string(), entry);
    Ok(Some(facts))
  }

  /// Keep a node's folded task facts past recovery eviction, keyed by the file identity they cover.
  pub(crate) fn seal_node_facts(
    &self,
    session_id: &str,
    evicted: Option<(u64, usize, FileIdentity)>,
  ) {
    let Some((generation, covered, identity)) = evicted else { return };
    let mut cache = self.node_facts_cache.lock().expect("node facts mutex is not poisoned");
    if let Some(entry) = cache.get_mut(session_id)
      && entry.key == (NodeFactsKey::Cached { generation, covered })
    {
      entry.key = NodeFactsKey::File(identity);
    }
  }

  /// A view of the node's shared facts, keyed and invalidated by the same history as [`Store::node_facts`].
  pub fn node_state(&self, session_id: &str) -> StoreResult<Arc<NodeState>> {
    Ok(self.node_state_versioned(session_id)?.1)
  }

  /// [`Store::node_state`] and the version of the memo entry that answered it.
  ///
  /// While the event cache is cold, a state sealed by [`Store::evict_recovery_history`] answers when the log file and
  /// the archived extent are the ones it covers. The read parses no history. A cold read with no sealed state folds the
  /// log's fact checkpoint and the bytes past it when one covers the log. That memoizes the same facts and runs under
  /// the log's identity. Otherwise the log is scanned as one snapshot and sealed, which parses no chat content and
  /// keeps no history; the cache stays cold.
  fn node_state_versioned(&self, session_id: &str) -> StoreResult<(u64, Arc<NodeState>)> {
    let (generation, list_identity, live) = match self.live_history(session_id)? {
      LiveHistory::Cached { generation, identity, events, .. } => (generation, identity, events),
      LiveHistory::Cold(identity) => {
        let archived = self.read_archive_offset(session_id)?;
        // A session with no live log has nothing to scan: its history is the archives, which the whole-log load reads.
        let Some(identity) = identity else {
          let (generation, list_identity, live) = self.live_events_with_generation(session_id)?;
          return self.node_state_of(session_id, generation, list_identity, &live);
        };
        if let Some(version) = self.sealed_state_version(session_id, identity, archived) {
          let Some(facts) = self.node_facts_until(session_id, &mut || false)? else {
            unreachable!("the no-stop facts lookup completes")
          };
          return Ok((version, self.node_state_view(session_id, facts)?));
        }
        // The checkpoint answers the fold the whole log answers, and memoizes it under the log's identity, so the
        // state and run facts below need no history read. A checkpoint that is absent, torn or stale folds nothing,
        // and the scan below answers.
        if let Some(facts) =
          self.checkpoint_facts_until(session_id, identity, archived, &mut || false)?
        {
          let version = self
            .sealed_state_version(session_id, identity, archived)
            .expect("the checkpoint fold memoizes its state under the log identity");
          return Ok((version, self.node_state_view(session_id, facts)?));
        }
        // The scan folds the log's snapshot and its seal memoizes the state, so a later read answers without a scan.
        return self.cold_node_state(session_id);
      }
    };
    self.node_state_of(session_id, generation, list_identity, &live)
  }

  /// The version of the memoized state that covers `identity` at `archived`, when one does.
  pub(crate) fn sealed_state_version(
    &self,
    session_id: &str,
    identity: FileIdentity,
    archived: usize,
  ) -> Option<u64> {
    let states = self.node_state_cache.lock().expect("node-state cache mutex is not poisoned");
    states
      .get(session_id)
      .filter(|entry| entry.key == NodeStateKey::File(identity) && entry.archived == archived)
      .map(|entry| entry.version)
  }

  /// [`Store::node_state_versioned`] for a caller that holds the live events and their cache generation.
  pub(crate) fn node_state_of(
    &self,
    session_id: &str,
    generation: u64,
    list_identity: Arc<()>,
    live: &Arc<Vec<SharedChatEvent>>,
  ) -> StoreResult<(u64, Arc<NodeState>)> {
    let archived = self.read_archive_offset(session_id)?;
    let current = NodeStateKey::Cached { generation, covered: live.len() };
    let previous = self
      .node_state_cache
      .lock()
      .expect("node-state cache mutex is not poisoned")
      .get(session_id)
      .cloned();
    let (version, state_fold_count) = match previous {
      Some(entry) if entry.key == current && entry.archived == archived => {
        let mut never_stop = || false;
        let Some(facts) = self.node_facts_of(
          session_id,
          generation,
          Arc::clone(&list_identity),
          live,
          &mut never_stop,
        )?
        else {
          unreachable!("the no-stop facts lookup completes")
        };
        return Ok((entry.version, self.node_state_view(session_id, facts)?));
      }
      Some(CachedNodeState {
        key: NodeStateKey::Cached { generation: cached_generation, covered },
        archived: cached_archived,
        ..
      }) if cached_generation == generation
        && cached_archived == archived
        && covered <= live.len() =>
      {
        (
          self.next_node_state_version.fetch_add(1, Ordering::Relaxed),
          Some((live.len() - covered) as u64),
        )
      }
      _ => (self.next_node_state_version.fetch_add(1, Ordering::Relaxed), None),
    };
    let mut never_stop = || false;
    let Some(facts) =
      self.node_facts_of(session_id, generation, list_identity, live, &mut never_stop)?
    else {
      unreachable!("the no-stop facts lookup completes")
    };
    if let Some(folded_events) = state_fold_count {
      self.history_work.node_state_folded_events.fetch_add(folded_events, Ordering::Relaxed);
    } else {
      self.history_work.node_state_full_folds.fetch_add(1, Ordering::Relaxed);
      let folded_events = (archived + live.len()) as u64;
      self.history_work.node_state_folded_events.fetch_add(folded_events, Ordering::Relaxed);
    }
    let state = self.node_state_view(session_id, facts)?;
    let entry = CachedNodeState { key: current, archived, version };
    self
      .node_state_cache
      .lock()
      .expect("node-state cache mutex is not poisoned")
      .insert(session_id.to_string(), entry);
    Ok((version, state))
  }

  fn node_state_view(
    &self,
    session_id: &str,
    facts: Arc<NodeFacts>,
  ) -> StoreResult<Arc<NodeState>> {
    let runs = match self.cached_run_facts(session_id) {
      Some(runs) => runs,
      None => self.run_facts(session_id)?,
    };
    self.node_state_from(session_id, facts, runs)
  }

  /// A node state from the facts and run facts one fold produced. Malformed task facts keep the session's whole event
  /// list for the state's report, which is the one history load a state read makes, and only for a malformed task.
  pub(crate) fn node_state_from(
    &self,
    session_id: &str,
    facts: Arc<NodeFacts>,
    runs: Arc<RunFacts>,
  ) -> StoreResult<Arc<NodeState>> {
    let malformed_task_events =
      if facts.task.is_err() { Some(self.load_all_facts_shared_sync(session_id)?) } else { None };
    Ok(Arc::new(NodeState { facts, runs, malformed_task_events }))
  }

  fn cached_run_facts(&self, session_id: &str) -> Option<Arc<RunFacts>> {
    let node_entry = self
      .node_facts_cache
      .lock()
      .expect("node facts cache mutex is not poisoned")
      .get(session_id)
      .cloned()?;
    self
      .run_facts_memo
      .lock()
      .expect("run facts memo mutex is not poisoned")
      .get(&node_entry.list_identity)
      .filter(|cached| cached.covered == node_entry.covered)
      .map(|cached| Arc::clone(&cached.facts))
  }

  /// Keep a node's state past the eviction of its cached events, keyed by the log file's identity.
  ///
  /// `evicted` holds the dropped list's generation and length and the identity of the file read under the same session
  /// lock, so the file holds exactly the dropped list. A state memo that covers that whole list keeps its version. One
  /// that does not gives way to the node's [`NodeFacts`] memo when that one covers the whole list. A state keyed by a
  /// file outlives an eviction that finds the cache already cold. Anything else leaves the memo.
  pub(crate) fn seal_node_state(
    &self,
    session_id: &str,
    evicted: Option<(u64, usize, FileIdentity, Arc<()>)>,
  ) {
    let mut states = self.node_state_cache.lock().expect("node state cache mutex is not poisoned");
    let entry = states.remove(session_id);
    let sealed = match (evicted, entry) {
      (Some((generation, len, identity, _)), Some(entry))
        if entry.key == (NodeStateKey::Cached { generation, covered: len }) =>
      {
        Some(CachedNodeState {
          key: NodeStateKey::File(identity),
          archived: entry.archived,
          version: entry.version,
        })
      }
      (Some((generation, len, identity, _)), _) => {
        let node_facts =
          self.node_facts_cache.lock().expect("node facts cache mutex is not poisoned");
        node_facts
          .get(session_id)
          .filter(|entry| {
            entry.key == (NodeFactsKey::Cached { generation, covered: len }) && entry.covered == len
          })
          .map(|entry| CachedNodeState {
            key: NodeStateKey::File(identity),
            archived: entry.archived,
            version: self.next_node_state_version.fetch_add(1, Ordering::Relaxed),
          })
      }
      (None, Some(entry)) if matches!(entry.key, NodeStateKey::File(_)) => Some(entry),
      (None, _) => None,
    };
    if let Some(sealed) = sealed {
      states.insert(session_id.to_string(), sealed);
    }
  }

  /// Read the node’s fact-derived lifecycle state.
  pub fn task_state(&self, session_id: &str) -> StoreResult<TaskState> {
    Ok(self.node_state(session_id)?.task_state()?.to_string())
  }

  /// Read the task lifecycle state from the history's newest lifecycle fact, without loading the history.
  ///
  /// The verdict is memoized by the history identity `(inode, size, mtime)`.
  ///
  /// It equals [`Store::task_state`] when three things hold for the history: no lifecycle fact repeats the id of an
  /// earlier event that is not a lifecycle fact; every `task_imported` lists well-formed pending inputs; and the
  /// archive files hold exactly the events that the metadata's archive offset counts. The full fold skips a repeated
  /// id, except a replayed lifecycle fact; it fails on a malformed import; and it reads only the events the archive
  /// offset counts. This read does none of these: it does not skip repeats, it does not read imports, and it walks
  /// every archive file. Where one of the three fails, the two can disagree.
  pub fn task_state_fast(&self, session_id: &str) -> StoreResult<TaskState> {
    let identity = self.history_identity(session_id)?;
    self.task_state_at(session_id, identity, false)
  }

  /// State for a task-tree index, using the sealed recovery fold before opening the bounded history tail.
  ///
  /// This avoids re-reading a node's tail when task recovery just folded the same `(inode, size, mtime)` file.
  pub fn task_state_for_tree_index(&self, session_id: &str) -> StoreResult<TaskState> {
    let identity = self.history_identity(session_id)?;
    self.task_state_at(session_id, identity, true)
  }

  /// The task state at one history identity, memoized by that identity.
  fn task_state_at(
    &self,
    session_id: &str,
    identity: Option<FileIdentity>,
    use_sealed_recovery_state: bool,
  ) -> StoreResult<TaskState> {
    if let Some(cached) = self
      .task_state_tail_cache
      .lock()
      .expect("task-state tail cache mutex is not poisoned")
      .get(session_id)
      && cached.identity == identity
    {
      return Ok(cached.state.clone());
    }

    if use_sealed_recovery_state {
      let archived = self.read_archive_offset(session_id)?;
      let sealed = {
        let facts = self.node_facts_cache.lock().expect("node facts cache mutex is not poisoned");
        identity.and_then(|identity| match facts.get(session_id) {
          Some(entry)
            if entry.key == NodeFactsKey::File(identity) && entry.archived == archived =>
          {
            Some(entry.facts.task().map(|task| task.task_state.clone()))
          }
          _ => None,
        })
      };
      if let Some(state) = sealed.transpose()? {
        // Recovery already folded this file. Use the same (inode, size, mtime) verdict before opening its tail again.
        self.cache_task_state_tail(session_id, identity, None, &state);
        return Ok(state);
      }
    }

    self.task_state_on_miss(session_id, identity)
  }

  /// The task state of the history at `identity`: its newest lifecycle fact, or open when it holds none. The result
  /// also carries the bytes the walk examined.
  ///
  /// The walk reads back through the live log and then the archives, and caches nothing but the verdict.
  pub(crate) fn lifecycle_state_at(
    &self,
    session_id: &str,
    identity: Option<FileIdentity>,
  ) -> StoreResult<(TaskState, u64)> {
    self.task_state_tail_reads.fetch_add(1, Ordering::Relaxed);
    let live_end = live_end(identity);
    let (state, examined) =
      self.visit_chat_facts_from_end(session_id, LIFECYCLE_STATE_TYPES, live_end, |event| {
        lifecycle_state_of(&event)
      })?;
    Ok((state.unwrap_or_else(|| "open".to_string()), examined))
  }

  /// Count actual lifecycle-tail file scans since the store opened.
  pub fn task_state_tail_read_count(&self) -> u64 {
    self.task_state_tail_reads.load(Ordering::Relaxed)
  }

  /// Bump the task-tree generation, so the next read takes the generation-miss path.
  ///
  /// With the incremental switch on, the cached snapshot and its pending marks stay: the next read serves the snapshot
  /// patched with the marks while one background build runs. With the switch off, no mark can patch a snapshot, so the
  /// whole index is dropped, as before.
  pub fn invalidate_tree_index(&self) {
    if !self.incremental_tree_index {
      self.discard_tree_index();
      return;
    }
    self.task_tree_generation.fetch_add(1, Ordering::AcqRel);
  }

  /// Bump the generation and drop the cached index and its pending marks, so the next read builds the index from disk.
  pub(crate) fn discard_tree_index(&self) {
    self.task_tree_generation.fetch_add(1, Ordering::AcqRel);
    *self.task_tree_index.lock().expect("task tree index mutex is not poisoned") =
      TreeIndexSlot::default();
  }

  /// Mark the appended node stale in the cached task index after an appended history event that can move its task state.
  ///
  /// A build derives `task_state` from the newest of [`LIFECYCLE_STATE_TYPES`] in the session's history, so only an
  /// append of one of those types can change what a build would produce. Any other event leaves the cached index
  /// correct, and a busy turn appends them far too often to mark the node for each.
  pub(crate) fn note_tree_state_event(&self, session_id: &str, event_type: Option<&str>) -> bool {
    if let Some(event_type) = event_type
      && LIFECYCLE_STATE_TYPES.contains(&event_type)
    {
      self.invalidate_tree_index_session(session_id);
      true
    } else {
      false
    }
  }

  /// Return a node’s task ancestors, nearest first.
  pub fn ancestor_ids(&self, session_id: &str) -> StoreResult<Vec<String>> {
    let index = self.tree_index()?;
    ancestor_ids(&index, session_id)
  }

  /// Whether the task sits strictly below `caller_task`, per the subtree test reparent and archive share.
  pub fn task_below_caller(&self, caller_task: &str, session_id: &str) -> StoreResult<bool> {
    let index = self.tree_index()?;
    task_below_caller(&index, caller_task, session_id)
  }

  /// Whether `session_id` is `caller_task` or sits below it: the subtree test reparent scope and cron binding share.
  pub fn within_caller_subtree(&self, caller_task: &str, session_id: &str) -> StoreResult<bool> {
    let index = self.tree_index()?;
    within_caller_subtree(&index, caller_task, session_id)
  }

  /// Return one node’s direct task children in creation order.
  pub fn child_ids(&self, session_id: &str) -> StoreResult<Vec<String>> {
    let index = self.tree_index()?;
    if !index.metas.contains_key(session_id) {
      return Err(StoreError::not_found(format!("task {session_id} not found")));
    }
    Ok(index.children.get(&Some(session_id.to_string())).cloned().unwrap_or_default())
  }

  /// Return every descendant in the task index’s depth-first order.
  pub fn descendant_ids(&self, session_id: &str) -> StoreResult<Vec<String>> {
    let mut never_stop = || false;
    Ok(
      self
        .descendant_ids_until(session_id, &mut never_stop)?
        .expect("the no-stop descendant walk completes"),
    )
  }

  /// Return every descendant in depth-first order, or `None` if startup recovery asks the walk to stop.
  pub fn descendant_ids_until(
    &self,
    session_id: &str,
    should_stop: &mut impl FnMut() -> bool,
  ) -> StoreResult<Option<Vec<String>>> {
    let Some(index) = self.tree_index_until(should_stop)? else {
      return Ok(None);
    };
    let mut memo = HashMap::new();
    let mut is_archived = |node: &str| archived_of(self, &index, node, &mut memo);
    descendant_ids_until(&index, session_id, &mut is_archived, should_stop)
  }

  /// Return the open descendants of a session in depth-first order: each one reads its metadata, has an open task
  /// state, and is neither archived nor under an archived ancestor. The status panel counts these sessions' Waiting on
  /// you items.
  pub fn open_descendants(&self, session_id: &str) -> StoreResult<Vec<SessionMetadata>> {
    Ok(self.status_subtree(session_id)?.1)
  }

  /// Return every task node whose effective archive state is inherited or fact-derived.
  ///
  /// The list belongs to the shared task index. A reader that only compares or filters it shares the index's
  /// copy instead of cloning one entry per session on every request.
  pub fn derived_archived_ids(&self) -> StoreResult<Arc<Vec<String>>> {
    Ok(Arc::clone(&self.tree_index()?.derived_archived_ids))
  }

  /// Return a shared snapshot for a task-tree read page.
  pub fn task_tree_snapshot(&self) -> StoreResult<TaskTreeSnapshot> {
    Ok(TaskTreeSnapshot { index: self.tree_index()? })
  }

  /// One page of one parent's children, in the snapshot's order, with an archived row that has running work kept.
  ///
  /// An archived row stays navigable while running work lives at or below it: dropping it would sever the path to that
  /// work in a partial client tree. The row's own work state counts, so a running leaf below a retained archived parent
  /// keeps that parent's child page visible. The row still reports `archived`.
  ///
  /// `after` is the `(created_at, session_id)` of the previous page's last row, and `limit` is the page size. The page
  /// computes its own rows and the one row that proves `has_more`, never the parent's whole child list. On a home whose
  /// root holds thousands of sessions, the whole list costs about 5 microseconds per row. A 100-row page of 7,160 rows
  /// therefore paid for the 7,060 it truncated away.
  ///
  /// The rows are computed under the parent's lock in `tree_page_locks`, which serializes that
  /// parent's page computations. A page whose stored identities all still hold is served without
  /// that lock. A hit reads the store's history-change count alone. It reads the identities only
  /// when a write moved that count.
  pub fn task_tree_page(
    &self,
    snapshot: &TaskTreeSnapshot,
    parent_id: Option<&str>,
    include_archived: bool,
    after: Option<(UtcDateTime, &str)>,
    limit: usize,
  ) -> StoreResult<TaskTreePage> {
    let build_id = snapshot.build_id();
    let records_generation = self.records_generation();
    let after_key = after.map(|(created_at, session_id)| (created_at, session_id.to_string()));
    let key = TreePageKey {
      build_id,
      records_generation,
      parent_id,
      include_archived,
      after: after_key.as_ref(),
      limit,
    };
    if let Some(page) = self.memoized_tree_page(key)? {
      request_probe::note(|probe| probe.tree_page_memo_hit = Some(true));
      return Ok(page);
    }
    let lock_wait = Lap::start(|probe| &mut probe.tree_rows_lock_wait);
    let page_lock = self.tree_page_locks.of(parent_id);
    let _computing = page_lock.lock().expect("tree page lock is not poisoned");
    drop(lock_wait);
    self.tree_rows_lock_acquisitions.fetch_add(1, Ordering::Relaxed);
    // Another request may have filled the memo while this one waited for the computation lock.
    if let Some(page) = self.memoized_tree_page(key)? {
      request_probe::note(|probe| probe.tree_page_memo_hit = Some(true));
      return Ok(page);
    }
    request_probe::note(|probe| probe.tree_page_memo_hit = Some(false));
    let _compute = Lap::start(|probe| &mut probe.page_compute);
    #[cfg(test)]
    {
      let hook = self.tree_rows_hook.lock().expect("tree rows hook mutex is not poisoned").clone();
      if let Some(hook) = hook {
        hook();
      }
    }
    let mut reads = NodeReads::new(self);
    let candidates = self.page_candidates(snapshot, parent_id, after, limit)?;
    // Read before the identities, so the stamp names a change count the pass's identities already cover.
    let history_changes = self.history_changes();
    let identities = self.history_identities(&candidates)?;
    reads.seed_identities(candidates, identities);
    let mut rows = Vec::new();
    let mut has_more = false;
    for session_id in snapshot.child_ids(parent_id) {
      if let Some((after_time, after_id)) = after
        && (snapshot.meta(session_id)?.created_at, session_id.as_str()) <= (after_time, after_id)
      {
        continue;
      }
      let row = self.tree_row(&snapshot.index, &mut reads, session_id)?;
      if !include_archived
        && row.archived
        && row.work_state != "running"
        && row.running_descendant_count == 0
      {
        continue;
      }
      if rows.len() == limit {
        has_more = true;
        break;
      }
      rows.push(row);
    }
    request_probe::note(|probe| probe.sessions_visited = Some(reads.identities.len()));
    // A run record written during the pass leaves the rows a mix of two verdicts. No memo entry names that page.
    if self.records_generation() == records_generation && !reads.proc_dependent {
      let (ids, identity_values): (Vec<String>, Vec<Option<FileIdentity>>) =
        reads.identities_read().into_iter().unzip();
      let paths = Arc::new(history_paths(&ids)?);
      let rows = Arc::new(rows);
      *self.tree_page_memo.lock().expect("tree page memo mutex is not poisoned") =
        Some(CachedTreePage {
          build_id,
          records_generation,
          history_changes,
          parent_id: parent_id.map(str::to_string),
          include_archived,
          after: after_key,
          limit,
          ids: Arc::new(ids),
          paths,
          identity_values,
          rows: Arc::clone(&rows),
          has_more,
        });
      return Ok(TaskTreePage { rows, has_more });
    }
    Ok(TaskTreePage { rows: Arc::new(rows), has_more })
  }

  /// The child ids a page can return, in order: one more than `limit` names the row that proves `has_more`.
  ///
  /// The archived filter runs on a computed row, so this list may hold ids the page drops. The row pass reads any
  /// further id it needs one stat at a time.
  fn page_candidates(
    &self,
    snapshot: &TaskTreeSnapshot,
    parent_id: Option<&str>,
    after: Option<(UtcDateTime, &str)>,
    limit: usize,
  ) -> StoreResult<Vec<String>> {
    let mut ids = Vec::with_capacity(limit.saturating_add(1));
    for session_id in snapshot.child_ids(parent_id) {
      if let Some((after_time, after_id)) = after
        && (snapshot.meta(session_id)?.created_at, session_id.as_str()) <= (after_time, after_id)
      {
        continue;
      }
      ids.push(session_id.clone());
      if ids.len() == limit.saturating_add(1) {
        break;
      }
    }
    Ok(ids)
  }

  /// The stored page for `key`, when every history it read still holds the identity it was read at.
  ///
  /// The identity read is the cost of a validated hit. The rows, their activity and their lifecycle states were derived
  /// from exactly these histories. The key's generations name every metadata and run-record write since. A hit the
  /// store has written no history for since the pass reads no identity at all, because the store writes every live
  /// history in the home.
  fn memoized_tree_page(&self, key: TreePageKey<'_>) -> StoreResult<Option<TaskTreePage>> {
    let history_changes = self.history_changes();
    let (ids, paths, identity_values, stamped_changes, rows, has_more) = {
      let memo = self.tree_page_memo.lock().expect("tree page memo mutex is not poisoned");
      let Some(memo) = memo.as_ref() else { return Ok(None) };
      if memo.build_id != key.build_id
        || memo.records_generation != key.records_generation
        || memo.parent_id.as_deref() != key.parent_id
        || memo.include_archived != key.include_archived
        || memo.after.as_ref() != key.after
        || memo.limit != key.limit
      {
        return Ok(None);
      }
      (
        Arc::clone(&memo.ids),
        Arc::clone(&memo.paths),
        memo.identity_values.clone(),
        memo.history_changes,
        Arc::clone(&memo.rows),
        memo.has_more,
      )
    };
    if history_changes == stamped_changes {
      return Ok(Some(TaskTreePage { rows, has_more }));
    }
    let current = self.history_identities_at(&ids, &paths)?;
    if current != identity_values {
      return Ok(None);
    }
    if self.records_generation() != key.records_generation {
      return Ok(None);
    }
    self.stamp_tree_page(&rows, history_changes);
    Ok(Some(TaskTreePage { rows, has_more }))
  }

  /// Record that the page holding `rows` still holds at `history_changes`.
  ///
  /// A validated hit whose histories did not move refreshes the count, so the requests after it answer without the
  /// identity read that the change made necessary. The count was read before those identities, so a write landing
  /// during the validation still counts as a change for the requests after it.
  fn stamp_tree_page(&self, rows: &Arc<Vec<TaskTreeRow>>, history_changes: u64) {
    let mut memo = self.tree_page_memo.lock().expect("tree page memo mutex is not poisoned");
    if let Some(memo) = memo.as_mut()
      && Arc::ptr_eq(&memo.rows, rows)
    {
      memo.history_changes = history_changes;
    }
  }

  fn tree_row(
    &self,
    index: &TreeIndex,
    reads: &mut NodeReads,
    session_id: &str,
  ) -> StoreResult<TaskTreeRow> {
    let descendants = reads.descendant_ids(index, session_id)?;
    let mut open_descendant_count = 0;
    let mut running_descendant_count = 0;
    for descendant in descendants {
      if reads.task_state(&descendant)? == "open" {
        open_descendant_count += 1;
      }
      if reads.activity(&descendant)?.work_state == "running" {
        running_descendant_count += 1;
      }
    }
    let activity = reads.activity(session_id)?;
    Ok(TaskTreeRow {
      session_id: session_id.to_string(),
      task_state: reads.task_state(session_id)?,
      work_state: activity.work_state,
      archived: reads.archived(index, session_id, &mut HashMap::new())?,
      child_count: index.children.get(&Some(session_id.to_string())).map_or(0, Vec::len),
      open_descendant_count,
      running_descendant_count,
    })
  }

  /// The identity of a node's live history file, read before and after its stat by the test hook.
  ///
  /// Every task-state and activity memo keys on this value, so the read is the one place a test can pause between
  /// a memo's key and its history read. The stat resolves from the open sessions directory: a page reads a hundred
  /// of these, and the home's prefix would otherwise be walked a hundred times.
  pub(crate) fn history_identity(&self, session_id: &str) -> StoreResult<Option<FileIdentity>> {
    #[cfg(test)]
    self.run_identity_hook(session_id, IdentityStage::BeforeStat);
    let identity = match self.sessions_dir_handle()? {
      Some(sessions_dir) => history_identity_at(&sessions_dir, session_id)?,
      None => None,
    };
    #[cfg(test)]
    self.run_identity_hook(session_id, IdentityStage::AfterStat);
    Ok(identity)
  }

  /// The history identities of `ids`, in the argument order.
  fn history_identities(&self, ids: &[String]) -> StoreResult<Vec<Option<FileIdentity>>> {
    self.history_identities_at(ids, &history_paths(ids)?)
  }

  /// The history identities at `paths`, in the argument order, resolved from the open sessions directory.
  ///
  /// A page validation stats a hundred of these on every repeat request. So it opens the directory once and stats the
  /// stored paths as they are. A missing sessions directory holds no history.
  #[cfg_attr(not(test), allow(unused_variables))]
  fn history_identities_at(
    &self,
    ids: &[String],
    paths: &[CString],
  ) -> StoreResult<Vec<Option<FileIdentity>>> {
    let Some(sessions_dir) = self.sessions_dir_handle()? else {
      return Ok(vec![None; paths.len()]);
    };
    ids
      .iter()
      .zip(paths)
      .map(|(session_id, path)| {
        #[cfg(test)]
        self.run_identity_hook(session_id, IdentityStage::BeforeStat);
        let identity = FileIdentity::read_at_cstr(&sessions_dir, path)?;
        #[cfg(test)]
        self.run_identity_hook(session_id, IdentityStage::AfterStat);
        Ok(identity)
      })
      .collect()
  }

  #[cfg(test)]
  fn run_identity_hook(&self, session_id: &str, stage: IdentityStage) {
    let hook = self.identity_hook.lock().expect("identity hook mutex is not poisoned").clone();
    if let Some(hook) = hook {
      hook(session_id, stage);
    }
  }

  /// Count full task-tree index builds since the store opened.
  pub fn task_tree_index_build_count(&self) -> u64 {
    self.task_tree_index_builds.load(Ordering::Relaxed)
  }

  /// Return a task’s effective archive state, including archived ancestors.
  pub fn archived_of(&self, session_id: &str) -> StoreResult<bool> {
    archived_of(self, &*self.tree_index()?, session_id, &mut HashMap::new())
  }

  /// Require every ancestor of a node to remain open.
  pub fn require_open_ancestry(&self, session_id: &str) -> StoreResult<Vec<String>> {
    if let Some(blocker) = self.closed_ancestor_blocker(session_id)? {
      return Err(StoreError::conflict(vec![blocker]));
    }
    let index = self.tree_index()?;
    ancestor_ids(&index, session_id)
  }

  /// The blocker sentence naming the closed ancestors of a node, or `None` when every ancestor stays open.
  pub fn closed_ancestor_blocker(&self, session_id: &str) -> StoreResult<Option<String>> {
    let index = self.tree_index()?;
    let mut closed = Vec::new();
    for ancestor_id in ancestor_ids(&index, session_id)? {
      if self.task_state(&ancestor_id)? != "open" {
        closed.push(ancestor_id);
      }
    }
    Ok((!closed.is_empty()).then(|| closed_ancestors_blocker(&closed)))
  }

  /// Verify that `session_id` is an open manager task and every ancestor on its chain is open. A refusal is
  /// `forbidden`, which routes answer as 403.
  pub fn check_task_authorization(&self, session_id: &str) -> StoreResult<()> {
    let index = self.tree_index()?;
    let mut current = session_id.to_string();
    for _ in 0..TASK_ANCESTOR_HOP_LIMIT {
      let metadata = index.metas.get(&current);
      let (parent_id, profile) =
        metadata.map_or((None, None), |meta| (meta.task_parent_id.as_deref(), Some(meta.profile)));
      let is_start = current == session_id;
      if is_start && profile != Some(TaskProfile::Manager) {
        return Err(StoreError::forbidden(format!(
          "task {current} is not a manager; agent calls run only under a manager task"
        )));
      }
      let state = if metadata.is_some() { self.task_state(&current)? } else { "open".to_string() };
      if state != "open" {
        let kind = if is_start { "task" } else { "ancestor task" };
        return Err(StoreError::forbidden(format!(
          "Delegation blocked: {kind} {current} is {state}; open it first"
        )));
      }
      let Some(parent_id) = parent_id else {
        return Ok(());
      };
      current = parent_id.to_string();
    }
    Err(StoreError::forbidden(format!(
      "Delegation blocked: the task chain from task {session_id} exceeds {TASK_ANCESTOR_HOP_LIMIT} hops without reaching a root"
    )))
  }

  /// Check the caller scope and task gate for an agent create request.
  pub fn runtime_gate(&self, request: &CreateTask, caller: &TaskCaller) -> StoreResult<()> {
    let TaskCaller::Agent { session_id } = caller else { return Ok(()) };
    if request.session_id.is_some() {
      return Err(StoreError::forbidden(AGENT_CREATE_SCOPE_REFUSAL));
    }
    if request.task_parent_id.as_deref() != Some(session_id.as_str()) {
      return Err(StoreError::forbidden(AGENT_CREATE_SCOPE_REFUSAL));
    }
    let parent = self.read_metadata_fresh(session_id)?;
    if parent.as_ref().is_none_or(|meta| meta.profile != TaskProfile::Manager) {
      return Err(StoreError::forbidden(AGENT_CREATE_SCOPE_REFUSAL));
    }
    if request.profile == TaskProfile::Worker {
      self.check_task_authorization(session_id)?;
    }
    Ok(())
  }

  /// Create one task node and replay the original product for a repeated request id.
  pub async fn create_task(
    &self,
    request: CreateTask,
    caller: TaskCaller,
    slot_values: Map<String, Value>,
  ) -> StoreResult<SessionMetadata> {
    let prepared = self.prepare_task_create(&request, &caller)?;
    let guard = self.control_lock().await;
    let created =
      self.create_prepared_task_locked(&guard, request, caller, slot_values, prepared).await;
    guard.release().await?;
    created
  }

  /// Create a task node while the caller holds the tree control lock. A caller that checks the tree before creating
  /// holds one guard across both, so no other creation lands between the check and this node.
  pub async fn create_task_locked(
    &self,
    guard: &ControlGuard,
    request: CreateTask,
    caller: TaskCaller,
    slot_values: Map<String, Value>,
  ) -> StoreResult<SessionMetadata> {
    self.create_prepared_task_locked(guard, request, caller, slot_values, None).await
  }

  /// The slow half of a create, run before the control lock: it warms the reads a parented create makes under the lock
  /// (the ancestry check's index and the parent's state) and writes and syncs the new node's creation fact in a staging
  /// directory. `None` when the node already exists, so the locked create only replays it. The create checks the request
  /// under the lock; a refused create drops the staging directory.
  pub fn prepare_task_create(
    &self,
    request: &CreateTask,
    caller: &TaskCaller,
  ) -> StoreResult<Option<StagedTaskNode>> {
    if request.request_id.is_empty() {
      return Ok(None);
    }
    if let Some(parent_id) = request.task_parent_id.as_deref() {
      let _ = self.tree_index();
      let _ = self.task_state(parent_id);
    }
    if self.read_metadata_fresh(&created_task_id(request))?.is_some() {
      return Ok(None);
    }
    self.stage_task_node(request, caller).map(Some)
  }

  /// [`Store::create_task_locked`] with the node that [`Store::prepare_task_create`] staged for the same request.
  pub async fn create_prepared_task_locked(
    &self,
    guard: &ControlGuard,
    request: CreateTask,
    caller: TaskCaller,
    slot_values: Map<String, Value>,
    prepared: Option<StagedTaskNode>,
  ) -> StoreResult<SessionMetadata> {
    if request.request_id.is_empty() {
      return Err(StoreError::invalid(TASK_CREATE_REQUEST_ID_REQUIRED));
    }
    if !matches!(request.profile, TaskProfile::Manager | TaskProfile::Worker) {
      return Err(StoreError::invalid("profile must be 'manager' or 'worker'"));
    }
    let task_id = created_task_id(&request);
    self.require_control_guard(guard)?;

    if let Some(existing) = self.read_metadata_fresh(&task_id)? {
      if matches!(caller, TaskCaller::Agent { .. }) {
        let replay = CreateTask {
          request_id: request.request_id,
          task_parent_id: request.task_parent_id,
          profile: existing.profile,
          task: existing.task.clone(),
          name: request.name,
          backend: request.backend,
          group: request.group,
          session_id: request.session_id,
        };
        self.runtime_gate(&replay, &caller)?;
      }
      return Ok(existing);
    }
    self.runtime_gate(&request, &caller)?;
    if request.profile == TaskProfile::Worker
      && !crate::task_goal::has_task_text(request.task.as_ref())
    {
      return Err(StoreError::invalid("a worker task requires non-empty task text"));
    }

    let parent_meta = match request.task_parent_id.as_deref() {
      None => None,
      Some(parent_id) => {
        let parent = self
          .read_metadata_fresh(parent_id)?
          .ok_or_else(|| StoreError::not_found(format!("task {parent_id} not found")))?;
        if parent.profile == TaskProfile::Worker {
          return Err(StoreError::invalid(format!("parent task {parent_id} is not a manager")));
        }
        let parent_state = self.task_state(parent_id)?;
        if parent_state != "open" {
          return Err(StoreError::conflict(vec![format!(
            "parent task {parent_id} is {parent_state}"
          )]));
        }
        self.require_open_ancestry(parent_id)?;
        Some(parent)
      }
    };

    let mut metadata = SessionMetadata::new(task_id.clone(), "".to_string(), request.profile);
    metadata.name = match request.name.as_deref().filter(|name| !name.is_empty()) {
      Some(name) => name.to_string(),
      None => match request.task.as_ref().and_then(|task| default_task_name(task, request.profile))
      {
        Some(name) => name,
        None => self.next_session_name()?,
      },
    };
    metadata.task_parent_id = request.task_parent_id.clone();
    metadata.task = request.task.clone();
    metadata.group = request.group.clone();
    metadata.backend = request
      .backend
      .as_deref()
      .filter(|backend| !backend.is_empty())
      .or_else(|| {
        parent_meta
          .as_ref()
          .map(|parent| parent.backend.as_str())
          .filter(|backend| !backend.is_empty())
      })
      .map(str::to_string)
      .or_else(|| self.new_session_backend())
      .ok_or_else(|| StoreError::new("task create requires a configured backend"))?;
    set_registered_slot_values(&self.slots, &mut metadata, slot_values)?;

    let staged = match prepared {
      Some(staged) => staged,
      None => self.stage_task_node(&request, &caller)?,
    };
    metadata.created_by_event =
      Some(EventRef { session_id: task_id.clone(), event_id: Some(staged.event_id.clone()) });

    self.publish_task_node(&metadata, staged)?;
    self.invalidate_metadata_cache_entry(&task_id);
    self.invalidate_tree_index_session(&task_id);
    let fresh = self
      .read_metadata_fresh(&task_id)?
      .ok_or_else(|| StoreError::new(format!("created task {task_id} is missing")))?;
    // The creation fact is published by the rename above, which appends no control fact. The signal follows the
    // publication and the index invalidation, so a receiver can read the node at once (`task_sessions.create_task`).
    self.notify_task_tree_changed(&task_id).await;
    Ok(fresh)
  }

  /// Change registered slot values while the caller holds the tree control lock.
  pub async fn update_task_slot_fields_locked(
    &self,
    guard: &ControlGuard,
    session_id: &str,
    owner: &str,
    values: Map<String, Value>,
  ) -> StoreResult<SessionMetadata> {
    let metadata = self
      .update_slot_fields_locked(guard, session_id, owner, values)
      .await?
      .ok_or_else(|| StoreError::not_found(format!("session {session_id} not found")))?;
    self.refresh_tree_index_input(session_id)?;
    Ok(metadata)
  }

  /// Persist native anchor provenance and optionally clear a superseded native conversation.
  pub async fn record_native_anchor_with_reset(
    &self,
    session_id: &str,
    prompt_hash: &str,
    backend: &str,
    model: Option<&str>,
    reset_anchor: bool,
  ) -> StoreResult<()> {
    let _guard = self.control_lock().await;
    self.persist_native_anchor_provenance(session_id, prompt_hash, backend, model).await?;
    if reset_anchor {
      let fresh = self
        .read_metadata_fresh(session_id)?
        .ok_or_else(|| StoreError::new(format!("session {session_id} not found")))?;
      if fresh.cc_session_id.is_some() {
        self.clear_cc_session_anchor(session_id).await?;
      }
    }
    self.refresh_tree_index_input(session_id)?;
    Ok(())
  }

  /// Store a prompt body once by its SHA-256 reference.
  pub fn store_prompt_body(&self, body: &str) -> StoreResult<String> {
    let digest = sha256_hex(body);
    let path = self.prompt_bodies_dir().join(prompt_body_file_name(&digest));
    if path.exists() {
      let existing = fs::read_to_string(&path).map_err(|error| path_error(&path, error))?;
      if existing != body {
        return Err(StoreError::new(format!(
          "prompt body store corrupted at {}: fingerprint content mismatch",
          path.display()
        )));
      }
      return Ok(digest);
    }
    let parent = path.parent().expect("prompt body path has a parent");
    fs::create_dir_all(parent).map_err(|error| path_error(parent, error))?;
    fsutil::atomic_write_text(&path, body).map_err(|error| path_error(&path, error))?;
    Ok(digest)
  }

  /// Reconcile the prompt-change fact implied by one metadata snapshot.
  pub async fn ensure_prompt_changed_fact(
    &self,
    session_id: &str,
    meta: &SessionMetadata,
    scope: PromptScope,
  ) -> StoreResult<()> {
    let guard = self.control_lock().await;
    let ensured = self.ensure_prompt_changed_fact_locked(&guard, session_id, meta, scope).await;
    guard.release().await?;
    ensured
  }

  /// Reconcile a prompt-change fact while the caller owns the control lock.
  pub async fn ensure_prompt_changed_fact_locked(
    &self,
    guard: &ControlGuard,
    session_id: &str,
    meta: &SessionMetadata,
    scope: PromptScope,
  ) -> StoreResult<()> {
    self.require_control_guard(guard)?;
    let last = self.newest_live_prompt_change(session_id, scope)?;
    let last = last.as_deref();
    let scope_name = scope.as_str();
    let current_ref = scope.metadata_ref(meta);
    if last.is_some_and(|event| event.get("new_ref").and_then(CompactValue::as_str) == current_ref)
    {
      return Ok(());
    }
    if last.is_none() && current_ref.is_none() {
      return Ok(());
    }
    let previous_ref = last
      .and_then(|event| event.get("new_ref"))
      .map(CompactValue::to_value)
      .unwrap_or(Value::Null);
    let event = control_events::build_control_event(
      event_types::PROMPT_CHANGED,
      ACTOR_USER,
      session_id,
      None,
      None,
      [
        ("scope".to_string(), Value::String(scope_name.to_string())),
        ("previous_ref".to_string(), previous_ref),
        (
          "new_ref".to_string(),
          current_ref.map_or(Value::Null, |value| Value::String(value.to_string())),
        ),
      ],
    );
    self.append_control_fact(guard, session_id, event).await?;
    Ok(())
  }

  /// The live log's newest `prompt_changed` fact of `scope`. A cold cache whose log keeps the identity of a sealed boot
  /// scan answers from that scan. Any other read takes it from the live events.
  pub(crate) fn newest_live_prompt_change(
    &self,
    session_id: &str,
    scope: PromptScope,
  ) -> StoreResult<Option<SharedChatEvent>> {
    if let LiveHistory::Cold(Some(identity)) = self.live_history(session_id)?
      && let Some(sealed) = self
        .sealed_prompt_changes
        .lock()
        .expect("sealed prompt changes mutex is not poisoned")
        .get(session_id)
        .filter(|sealed| sealed.identity == identity)
    {
      return Ok(sealed.changes.newest(scope));
    }
    Ok(newest_prompt_change(&self.load_chat_events_shared_sync(session_id)?, scope))
  }

  /// Run the sequence binding's archive duty for one node (`sequence_controllers.binding_for(sid).on_archive`).
  pub async fn sequence_archive_on_archive(&self, session_id: &str) -> StoreResult<()> {
    self.sequence_archive.on_archive(session_id).await
  }

  /// Permanently delete an empty, unreferenced task while holding the tree control lock.
  pub async fn delete_permanently(
    &self,
    session_id: &str,
    caller: TaskCaller,
  ) -> StoreResult<bool> {
    if caller != TaskCaller::Operator {
      return Err(StoreError::forbidden("permanent delete requires operator credentials"));
    }
    // Warm the metadata set, every session's facts and the deleted session's run listing outside
    // the lock — but only when the task exists: a missing id returns before the locked body reads
    // any history, so warming it would fold every session for an error answer. The in-lock reads
    // answer from the listings revision, the fact memos and the held listing while nothing they
    // name has changed.
    let metas = self.fresh_session_metas()?;
    let listings_revision = self.listings_revision.load(Ordering::Acquire);
    let _run_lists = self.hold_session_run_lists(session_id);
    if metas.contains_key(session_id) {
      for warm_id in metas.keys() {
        // Best-effort: a session whose facts cannot fold reports its error at the in-lock read, in
        // the order the locked body meets it.
        let _ = self.node_facts(warm_id);
      }
      self.list_run_records_sync(session_id)?;
    }
    let _guard = self.control_lock().await;
    let metas = if self.listings_revision.load(Ordering::Acquire) == listings_revision {
      metas
    } else {
      self.fresh_session_metas()?
    };
    if !metas.contains_key(session_id) {
      return Err(StoreError::not_found(format!("task {session_id} not found")));
    }

    let mut blockers = Vec::new();
    let children = self.session_children_from_metas(&metas, session_id);
    if !children.is_empty() {
      blockers.push(format!("has child task(s): {}", children.join(", ")));
    }
    let runs = self.list_run_records_sync(session_id)?;
    if !runs.is_empty() {
      blockers.push(format!(
        "has run record(s): {}",
        runs.iter().map(|run| run.id.as_str()).collect::<Vec<_>>().join(", ")
      ));
    }
    let triggers_dir = layout::triggers_dir(&self.session_dir(session_id));
    if triggers_dir.is_dir() {
      let mut has_trigger = false;
      for entry in fs::read_dir(&triggers_dir).map_err(|error| path_error(&triggers_dir, error))? {
        let entry = entry.map_err(|error| path_error(&triggers_dir, error))?;
        if entry.file_name().to_string_lossy().ends_with(".json") {
          has_trigger = true;
          break;
        }
      }
      if has_trigger {
        blockers.push("has saved trigger reference(s)".to_string());
      }
    }

    let facts = self.node_facts(session_id)?;
    let facts = facts.task()?;
    let mut substance = facts
      .events_by_id
      .values()
      .filter(|event| {
        event.get("type").and_then(CompactValue::as_str) != Some(event_types::TASK_CREATED)
      })
      .map(|event| event.get("type").and_then(CompactValue::as_str).unwrap_or("None").to_string())
      .collect::<Vec<_>>();
    substance.sort();
    substance.dedup();
    if !substance.is_empty() {
      blockers.push(format!("has preserved conversation/evidence: {}", substance.join(", ")));
    }

    for (other_id, other) in &metas {
      if other_id == session_id {
        continue;
      }
      let mut refs = Vec::new();
      if other.parent_session_id.as_deref() == Some(session_id) {
        refs.push(PARENT_SESSION_ID);
      }
      if other.successor_session_id.as_deref() == Some(session_id) {
        refs.push(SUCCESSOR_SESSION_ID);
      }
      if other.origin_ref.as_ref().is_some_and(|reference| reference.session_id == session_id) {
        refs.push("origin_ref");
      }
      if other.created_by_event.as_ref().is_some_and(|reference| reference.session_id == session_id)
      {
        refs.push("created_by_event");
      }
      if !refs.is_empty() {
        blockers.push(format!("referenced by task {other_id} ({})", refs.join(", ")));
        continue;
      }
      let other_facts = self.node_facts(other_id)?;
      if other_facts.task()?.delivered_reports.iter().any(|(child_id, _)| child_id == session_id) {
        blockers.push(format!("referenced by a child report in task {other_id}"));
      }
    }

    blockers.sort();
    blockers.dedup();
    if !blockers.is_empty() {
      return Err(StoreError::conflict(blockers));
    }
    let deleted = self.delete_session_permanently(session_id).await?;
    if deleted {
      self.invalidate_tree_index_session(session_id);
    }
    Ok(deleted)
  }

  /// Apply one PATCH of a task node with its structural guards (`TaskTreeManager.patch_task`).
  ///
  /// The operator may change every field. An agent may only reparent within its own subtree, with a body that sets
  /// `task_parent_id` alone. The move keeps each moved session's subtree rules (`task_reparent`). Under the control
  /// lock the guards of every node that the change moves or restructures are collected before any write, so a refusal
  /// writes nothing. The field write is a fresh read-modify-write, so a rename that landed meanwhile is kept. Each
  /// prompt scope then swaps its reference and lands its fact. A changed parent leaves one `task_reparented` fact.
  pub async fn patch_task(
    &self,
    session_id: &str,
    patch: PatchTask,
    caller: TaskCaller,
    guards: &dyn StructuralBlockers,
  ) -> StoreResult<SessionMetadata> {
    let caller_session_id = match &caller {
      TaskCaller::Operator => None,
      // The system caller may only move a node: the same structural and reparent guards answer its move, and the
      // reparent event records the system actor.
      TaskCaller::System if patch.sets_only_parent() => None,
      TaskCaller::Agent { session_id: caller_task } if patch.sets_only_agent_fields() => {
        Some(caller_task.clone())
      }
      _ => {
        return Err(StoreError::forbidden("task metadata mutations require operator credentials"));
      }
    };
    // Warm the task-index build and the session's live events outside the lock; the in-lock index
    // read merges only the sessions marked since, and the prompt-change reads answer from the
    // event cache.
    let (index, tree_index_fields_changed, prompt_change_requested) =
      self.prepare_task_patch_index(session_id, &patch, caller_session_id.is_some())?;
    let _ = self.load_chat_events_shared_sync(session_id);
    let guard = self.control_lock().await;
    let index = if index.is_some() { Some(self.tree_index()?) } else { None };
    let PatchTask { name, task_parent_id, profile, task, subtree_prompt, node_prompt, approver } =
      patch;
    let meta = self.load_task_meta(session_id).await?;
    if let Some(caller_task) = caller_session_id.as_deref() {
      // An approver change keeps the task's parent, so the same subtree scope decides it.
      let new_parent = match &task_parent_id {
        Some(parent) => parent.as_deref(),
        None => meta.task_parent_id.as_deref(),
      };
      task_reparent::check_agent_scope(
        index.as_deref().expect("agent scope checks require the task index"),
        &self.cfg.charliebot_home,
        caller_task,
        session_id,
        new_parent,
      )?;
    }
    let structural = task.is_some() || profile.is_some() || task_parent_id.is_some();
    let mut blockers =
      if structural { self.structural_blockers(session_id, guards)? } else { Vec::new() };
    if profile == Some(Some(TaskProfile::Worker)) && meta.profile != TaskProfile::Worker {
      let children = index
        .as_ref()
        .expect("profile changes load the task index")
        .children
        .get(&Some(session_id.to_string()))
        .map_or(0, Vec::len);
      if children > 0 {
        blockers.push("demotion to worker requires a task with no child tasks".to_string());
      }
    }
    let reparent = task_parent_id.clone().filter(|parent| *parent != meta.task_parent_id);
    let mut carried = None;
    if let Some(parent) = &reparent {
      let index = index.as_deref().expect("reparent checks require the task index");
      blockers.extend(self.reparent_blockers(index, session_id, parent.as_deref(), guards)?);
      if caller_session_id.is_some()
        && let Some(parent_id) = parent.as_deref()
      {
        let (prompt_blockers, carry) = task_reparent::prompt_check(index, session_id, parent_id)?;
        blockers.extend(prompt_blockers);
        carried = carry;
      }
    }
    if !blockers.is_empty() {
      blockers.sort();
      blockers.dedup();
      return Err(StoreError::conflict(blockers));
    }
    if task.is_some() || profile.is_some() {
      let resulting_profile = match profile {
        Some(Some(profile)) => profile,
        _ => meta.profile,
      };
      let resulting_task = match &task {
        Some(inner) => inner.as_ref(),
        None => meta.task.as_ref(),
      };
      if resulting_profile == TaskProfile::Worker
        && !crate::task_goal::has_task_text(resulting_task)
      {
        return Err(StoreError::invalid("a worker task requires non-empty task text"));
      }
    }

    if let Some(parent) = &reparent {
      // Logged before the writes, so the caller of a move that stops between them stays on record.
      tracing::info!(
        session_id,
        previous_parent_id = ?meta.task_parent_id,
        task_parent_id = ?parent,
        caller_session_id = ?caller_session_id,
        carried_subtree_ref = ?carried.as_ref().map(|rule| &rule.reference),
        "task_reparent"
      );
    }
    if carried.is_some() {
      // An interrupted earlier subtree edit lands its own fact first, so the carry's fact folds no second transition.
      self
        .ensure_prompt_changed_fact_locked(&guard, session_id, &meta, PromptScope::Subtree)
        .await?;
    }
    let carried_ref = carried.as_ref().map(|rule| rule.reference.clone());
    let moved = self
      .mutate_fresh(session_id, false, true, move |meta| {
        if let Some(name) = name {
          meta.name = name;
        }
        if let Some(Some(profile)) = profile {
          meta.profile = profile;
        }
        if let Some(task) = task {
          // A task body carries no approver, so the replaced record keeps the approver it had.
          let approver = meta.task.as_ref().map_or(TaskApprover::User, |current| current.approver);
          // A task body carries no force-push grant either: only the manager's dispatch sets it, so the replaced record
          // keeps the grant it had.
          let force_push_branch =
            meta.task.as_ref().and_then(|current| current.force_push_branch.clone());
          meta.task = task.map(|task| TaskSpec {
            goal: task.goal,
            repo_path: task.repo_path,
            base_branch: task.base_branch,
            task_type: task.task_type,
            keep_worktree: task.keep_worktree,
            cold_read: task.cold_read,
            approver,
            improve_host: task.improve_host,
            force_push_branch,
          });
        }
        if let Some(approver) = approver {
          meta.task.get_or_insert_with(TaskSpec::default).approver = approver;
        }
        if let Some(parent) = task_parent_id {
          meta.task_parent_id = parent;
        }
        if let Some(reference) = carried_ref {
          meta.subtree_prompt_ref = Some(reference);
        }
        meta.schema_version = 2;
        meta.updated_at = UtcDateTime::now();
        Ok(true)
      })
      .await?
      .ok_or_else(|| StoreError::not_found(format!("task {session_id} not found")))?;
    if tree_index_fields_changed {
      self.invalidate_tree_index_session(session_id);
    } else if !prompt_change_requested {
      self.refresh_tree_index_input(session_id)?;
    }
    if carried.is_some() {
      self
        .ensure_prompt_changed_fact_locked(&guard, session_id, &moved, PromptScope::Subtree)
        .await?;
    }
    if let Some(parent) = &reparent {
      let event = task_reparent::reparented_event(
        caller_actor(&caller),
        session_id,
        meta.task_parent_id.as_deref(),
        parent.as_deref(),
        caller_session_id.as_deref(),
        carried.as_ref(),
      );
      self.append_control_fact(&guard, session_id, event).await?;
    }

    if let Some(body) = subtree_prompt {
      self.apply_prompt_change(&guard, session_id, PromptScope::Subtree, body.as_deref()).await?;
    }
    if let Some(body) = node_prompt {
      self.apply_prompt_change(&guard, session_id, PromptScope::Node, body.as_deref()).await?;
    }
    self.notify_task_tree_changed(session_id).await;
    let fresh = self
      .read_metadata_fresh(session_id)?
      .ok_or_else(|| StoreError::not_found(format!("task {session_id} not found")))?;
    guard.release().await?;
    Ok(fresh)
  }

  /// Swap one prompt scope's reference and land its fact. An interrupted earlier edit (metadata ahead of its fact) is
  /// landed first, so a retry or a later edit never folds two transitions into one fact. Bodies are content-addressed,
  /// so a retried PATCH stores the same bytes under the same reference.
  async fn apply_prompt_change(
    &self,
    guard: &ControlGuard,
    session_id: &str,
    scope: PromptScope,
    body: Option<&str>,
  ) -> StoreResult<()> {
    let current = self.load_task_meta(session_id).await?;
    self.ensure_prompt_changed_fact_locked(guard, session_id, &current, scope).await?;
    let new_ref = body.map(|text| self.store_prompt_body(text)).transpose()?;
    if new_ref.as_deref() == scope.metadata_ref(&current) {
      self.refresh_tree_index_input(session_id)?;
      return Ok(());
    }
    let fresh = self
      .mutate_fresh(session_id, false, true, move |meta| {
        scope.set_metadata_ref(meta, new_ref);
        meta.updated_at = UtcDateTime::now();
        Ok(true)
      })
      .await?
      .ok_or_else(|| StoreError::not_found(format!("task {session_id} not found")))?;
    match scope {
      PromptScope::Node => self.refresh_tree_index_input(session_id)?,
      PromptScope::Subtree => self.invalidate_tree_index_session(session_id),
    }
    self.ensure_prompt_changed_fact_locked(guard, session_id, &fresh, scope).await
  }

  /// The structural blockers of one node: its unprocessed task inputs, then its unfinished runs.
  fn structural_blockers(
    &self,
    session_id: &str,
    guards: &dyn StructuralBlockers,
  ) -> StoreResult<Vec<String>> {
    let mut blockers = guards.pending_input_blockers(session_id)?;
    blockers.extend(self.run_blockers(session_id)?.into_iter().map(|blocker| blocker.reason));
    Ok(blockers)
  }

  /// The refusals for moving a node under `new_parent`: the target is an open manager, the move does not enter the
  /// node's own subtree, and the target's ancestors are open. Every node in the moving subtree must also be idle, with
  /// no undelivered close report.
  fn reparent_blockers(
    &self,
    index: &TreeIndex,
    session_id: &str,
    new_parent: Option<&str>,
    guards: &dyn StructuralBlockers,
  ) -> StoreResult<Vec<String>> {
    let mut blockers = Vec::new();
    if let Some(parent_id) = new_parent {
      let target = index_meta(index, parent_id)?;
      if target.profile != TaskProfile::Manager {
        blockers.push(format!("reparent target {parent_id} is not a manager task"));
      }
      let target_state = self.task_state(parent_id)?;
      if target_state != "open" {
        blockers.push(format!("reparent target {parent_id} is {target_state}"));
      }
      let chain = ancestor_ids(index, parent_id)?;
      if session_id == parent_id || chain.iter().any(|id| id == session_id) {
        blockers.push(format!("reparent target {parent_id} is inside {session_id}'s own subtree"));
      } else {
        let mut closed = Vec::new();
        for ancestor in &chain {
          if self.task_state(ancestor)? != "open" {
            closed.push(ancestor.clone());
          }
        }
        if !closed.is_empty() {
          blockers.push(closed_ancestors_blocker(&closed));
        }
      }
    }
    let subtree =
      std::iter::once(session_id.to_string()).chain(descendant_ids(self, index, session_id)?);
    for node in subtree {
      for blocker in self.structural_blockers(&node, guards)? {
        blockers.push(format!("{node}: {blocker}"));
      }
      for blocker in guards.undelivered_report_blockers(&node)? {
        blockers.push(format!("{node}: {blocker}"));
      }
    }
    Ok(blockers)
  }

  /// Move sequence bindings from an elone source and copy its scheduled-run bookkeeping.
  pub async fn rebind_elone_bindings_locked(
    &self,
    guard: &ControlGuard,
    source_session_id: &str,
    new_session_id: &str,
  ) -> StoreResult<bool> {
    self.require_control_guard(guard)?;
    let moved =
      self.sequence_binding_mover.move_bindings(source_session_id, new_session_id).await?;
    if !moved {
      return Ok(false);
    }
    let source = self
      .read_metadata_fresh(source_session_id)?
      .ok_or_else(|| StoreError::not_found(format!("session {source_session_id} not found")))?;
    let slot = self
      .slots
      .iter()
      .find(|slot| slot.owner == "cron" && slot.on == MetadataFile::Session)
      .ok_or_else(|| StoreError::new("cron registered no fields on session metadata"))?;
    let field = slot
      .fields
      .iter()
      .find(|field| field.name == TASK_SCHEDULE_SLOTS)
      .ok_or_else(|| StoreError::new(format!("cron has no field {TASK_SCHEDULE_SLOTS:?}")))?;
    let selected =
      vec![(field.name, source.extra.get(field.name).unwrap_or(&field.default).clone())];
    let updated = self
      .mutate_fresh(new_session_id, false, true, move |meta| {
        for (name, value) in selected {
          meta.set_extra(name, value);
        }
        meta.updated_at = UtcDateTime::now();
        Ok(true)
      })
      .await?;
    if updated.is_none() {
      return Err(StoreError::not_found(format!("session {new_session_id} not found")));
    }
    self.refresh_tree_index_input(new_session_id)?;
    Ok(true)
  }

  /// Resolve every existing metadata row from a session through its successor chain.
  pub fn resolve_successor_chain(&self, session_id: &str) -> StoreResult<Vec<SessionMetadata>> {
    let mut chain = Vec::new();
    let Some(mut current) = self.read_metadata_fresh(session_id)? else { return Ok(chain) };
    chain.push(current.clone());
    for _ in 0..SUCCESSOR_HOP_LIMIT {
      let Some(successor_id) = current.successor_session_id.as_deref() else { return Ok(chain) };
      let Some(successor) = self.read_metadata_fresh(successor_id)? else {
        tracing::error!(session_id, missing_session_id = successor_id, "successor_chain_broken");
        return Ok(chain);
      };
      chain.push(successor.clone());
      current = successor;
    }
    if current.successor_session_id.is_some() {
      return Err(StoreError::new(format!(
        "successor chain from {session_id} exceeds {SUCCESSOR_HOP_LIMIT} hops; aborting to avoid a cycle"
      )));
    }
    Ok(chain)
  }

  /// Append an event to the current successor-chain tail while holding that session’s lock.
  pub async fn deliver_to_successor(
    &self,
    session_id: &str,
    mut event: Value,
  ) -> StoreResult<Option<String>> {
    for _ in 0..=SUCCESSOR_HOP_LIMIT {
      let Some(tail) = self.resolve_successor_chain(session_id)?.last().cloned() else {
        tracing::error!(session_id, "deliver_to_successor_origin_missing");
        return Ok(None);
      };
      let _session_guard = self.lock_for(&tail.id).await;
      let Some(fresh_tail) = self.read_metadata_fresh(&tail.id)? else {
        tracing::error!(session_id, tail_id = %tail.id, "deliver_to_successor_tail_missing");
        return Ok(None);
      };
      if fresh_tail.successor_session_id.is_some() {
        continue;
      }
      if !self.metadata_path(&fresh_tail.id).is_file() {
        tracing::error!(session_id, tail_id = %fresh_tail.id, "deliver_to_successor_metadata_missing");
        return Ok(None);
      }
      if fresh_tail.id != session_id {
        event
          .as_object_mut()
          .ok_or_else(|| StoreError::new("successor event must be a JSON object"))?
          .insert("origin_session_id".to_string(), Value::String(session_id.to_string()));
      }
      self.append_chat_event(&fresh_tail.id, event).await?;
      return Ok(Some(fresh_tail.id));
    }
    Err(StoreError::new(format!(
      "deliver_to_successor from {session_id} retried {SUCCESSOR_HOP_LIMIT} times; aborting to avoid a loop"
    )))
  }

  /// Derive live and waiting work for one task node, as `TaskSessions.activity_of` does.
  ///
  /// A node without runs is idle, and its derivation reads no history. Otherwise one [`Store::node_state`] read answers
  /// the task state and the facts of every run. The verdict is memoized on the run-record generation and, for a node
  /// with runs, on the version of that state. A verdict that judged a process through `/proc` is not stored: a process
  /// exit writes no file that would move the key.
  pub fn task_tree_activity(&self, session_id: &str) -> StoreResult<TaskTreeActivity> {
    NodeReads::new(self).activity(session_id)
  }

  /// The memoized activity at `identity` and the session's run-record generation `session_gen`, or None when the
  /// verdict must be derived.
  fn memoized_activity(
    &self,
    session_id: &str,
    identity: Option<FileIdentity>,
    session_gen: u64,
  ) -> Option<TaskTreeActivity> {
    let cache = self.activity_cache.lock().expect("activity cache mutex is not poisoned");
    cache
      .get(session_id)
      .filter(|cached| {
        cached.session_records_generation == session_gen && cached.identity == identity
      })
      .map(|cached| cached.activity.clone())
  }

  /// Store a verdict derived at `session_gen`, unless a write to the session has moved its generation on since. Such a
  /// verdict would never hit, so it is not stored.
  pub(crate) fn memoize_activity(
    &self,
    session_id: &str,
    identity: Option<FileIdentity>,
    session_gen: u64,
    activity: TaskTreeActivity,
  ) {
    let mut cache = self.activity_cache.lock().expect("activity cache mutex is not poisoned");
    if self.session_records_generation(session_id) != session_gen {
      return;
    }
    let entry = CachedActivity { session_records_generation: session_gen, identity, activity };
    cache.insert(session_id.to_string(), entry);
  }

  /// The session's run-record generation, the key of its activity verdict.
  pub(crate) fn session_records_generation(&self, session_id: &str) -> u64 {
    self.session_records_gen.get(session_id)
  }

  /// The node's run facts at `identity`, folded from a walk over its history and memoized by that identity.
  ///
  /// The walk collects the run facts newest first and folds them oldest first, so the last fact of each kind wins as
  /// [`RunFacts::observe`] requires.
  fn run_facts_at(
    &self,
    session_id: &str,
    identity: Option<FileIdentity>,
  ) -> StoreResult<Arc<RunFacts>> {
    let cached = self
      .run_facts_by_session
      .lock()
      .expect("run facts by session mutex is not poisoned")
      .get(session_id)
      .filter(|cached| cached.identity == identity)
      .map(|cached| Arc::clone(&cached.facts));
    if let Some(facts) = cached {
      return Ok(facts);
    }
    let mut newest_first = Vec::new();
    self.visit_chat_facts_from_end(session_id, RUN_FACT_TYPES, live_end(identity), |event| {
      newest_first.push(event);
      None::<()>
    })?;
    let mut facts = RunFacts::default();
    let mut unnamed = UnnamedPass::new("run_facts_at");
    let oldest_first = newest_first.iter().rev();
    for event in oldest_first {
      unnamed.note_type(
        event.get("type").and_then(CompactValue::as_str),
        event.get("id").and_then(CompactValue::as_str),
      );
      facts.observe(event);
    }
    let facts = Arc::new(facts);
    let entry = CachedRunFactsAt { identity, facts: Arc::clone(&facts) };
    self
      .run_facts_by_session
      .lock()
      .expect("run facts by session mutex is not poisoned")
      .insert(session_id.to_string(), entry);
    Ok(facts)
  }

  /// Count chat-history walks that read facts since the store opened.
  pub fn history_fact_walk_count(&self) -> u64 {
    self.history_fact_walks.load(Ordering::Relaxed)
  }

  /// Count the archive files those walks opened since the store opened.
  pub fn history_fact_walk_archive_count(&self) -> u64 {
    self.history_fact_walk_archives.load(Ordering::Relaxed)
  }

  /// Count task-tree activity derivations that read passes started since the store opened.
  pub fn task_tree_activity_call_count(&self) -> u64 {
    self.task_tree_activity_calls.load(Ordering::Relaxed)
  }

  /// Build the session detail projection used by the session read and completion routes.
  ///
  /// The session metadata comes from the metadata cache; its pending-trigger count comes from the session's trigger
  /// files. The task-tree index serves the ancestors and the descendants.
  pub fn session_detail(&self, session_id: &str) -> StoreResult<Value> {
    let index = self.tree_index()?;
    let meta = self
      .get_session_cached_or_read_sync(session_id)?
      .ok_or_else(|| StoreError::not_found(format!("task {session_id} not found")))?;
    let mut detail = self.session_metadata_value(meta.as_ref());
    let mut reads = NodeReads::new(self);
    let object = detail.as_object_mut().expect("session metadata serializes to an object");
    let (pending_trigger_count, _) =
      trigger_files::pending_trigger_state(layout::triggers_dir(&self.session_dir(session_id)));
    object.insert(PENDING_TRIGGER_COUNT.to_string(), Value::from(pending_trigger_count));
    object.insert(TASK_STATE.to_string(), Value::String(reads.task_state(session_id)?));
    // The live fields are the status answer's: its activity verdict and its busy interval. The stored record carries
    // none of them, so its serialized defaults would contradict the status answer.
    let activity = reads.activity(session_id)?;
    object.insert(HAS_RUNNING_TASKS.to_string(), Value::Bool(activity.has_running_tasks));
    object.insert(WORK_STATE.to_string(), Value::String(activity.work_state));
    object.insert(
      THINKING_SINCE.to_string(),
      self.busy_since(session_id).map_or(Value::Null, |since| json!(since.to_isoformat_text())),
    );
    object.insert(
      "archived".to_string(),
      Value::Bool(reads.archived(&index, session_id, &mut HashMap::new())?),
    );

    let mut ancestors = Vec::new();
    for ancestor_id in ancestor_ids(&index, session_id)? {
      let ancestor = index
        .metas
        .get(&ancestor_id)
        .ok_or_else(|| StoreError::not_found(format!("task {ancestor_id} not found")))?;
      ancestors.push(json!({"id": ancestor.id, "name": ancestor.name}));
    }
    object.insert("ancestors".to_string(), Value::Array(ancestors));

    let descendants = reads.descendant_ids(&index, session_id)?.len();
    let prompt_rules = json!({
      "subtree": self.prompt_rule_summary(meta.subtree_prompt_ref.as_deref())?,
      "node": self.prompt_rule_summary(meta.node_prompt_ref.as_deref())?,
      "affected_descendants": descendants,
    });
    object.insert(PROMPT_RULES_FIELD.to_string(), prompt_rules);
    Ok(detail)
  }

  fn prompt_rule_summary(&self, prompt_ref: Option<&str>) -> StoreResult<Value> {
    let Some(prompt_ref) = prompt_ref else {
      return Ok(json!({"ref": null, "source": null, "chars": 0, "text": null}));
    };
    let path = self.prompt_bodies_dir().join(prompt_body_file_name(prompt_ref));
    let body = fs::read_to_string(&path).map_err(|error| path_error(&path, error))?;
    Ok(json!({
      "ref": prompt_ref,
      "source": path.to_string_lossy(),
      "chars": body.chars().count(),
      "text": body,
    }))
  }

  /// The task index, shared: every reader within one build's lifetime reads the same index, as `_get_index` hands out.
  pub(crate) fn tree_index(&self) -> StoreResult<Arc<TreeIndex>> {
    let mut never_stop = || false;
    Ok(self.tree_index_until(&mut never_stop)?.expect("the no-stop task index build completes"))
  }

  /// Let a read that finds the task-tree index past its TTL serve the cached snapshot while a background thread
  /// rebuilds it.
  ///
  /// A rebuild walks every session of the home, so on the production-sized home it outlasts the request that
  /// triggers it. The server installs this handle once, after it wraps the store in its `Arc`. A store without the
  /// handle keeps rebuilding on the reading thread.
  pub fn enable_tree_index_background_refresh(self: &Arc<Self>) {
    let _ = self.tree_index_self.set(Arc::downgrade(self));
  }

  /// Age the cached index past its TTL, so the next read takes the stale path. Test builds and the `test-hooks` feature
  /// expose it.
  #[cfg(any(test, feature = "test-hooks"))]
  pub fn expire_tree_index_for_test(&self) {
    if let Some(cached) =
      self.task_tree_index.lock().expect("task tree index mutex is not poisoned").cached.as_mut()
    {
      cached.built_at = Instant::now() - TREE_INDEX_TTL - Duration::from_secs(1);
    }
  }

  /// Write and sync a new node's creation fact in a staging directory beside the sessions.
  fn stage_task_node(
    &self,
    request: &CreateTask,
    caller: &TaskCaller,
  ) -> StoreResult<StagedTaskNode> {
    let task_id = created_task_id(request);
    let event_id = Uuid::new_v4().to_string();
    let event = control_events::build_task_created_event(
      caller_actor(caller),
      &task_id,
      &request.request_id,
      request.task_parent_id.as_deref(),
      request.task.as_ref().map(task_spec_hash).transpose()?.as_deref(),
      Some(&event_id),
      None,
    );
    let sessions_dir = self.cfg.sessions_dir();
    fs::create_dir_all(&sessions_dir).map_err(|error| path_error(&sessions_dir, error))?;
    let temp_dir = sessions_dir.join(staging_dir_name(&task_id));
    fs::create_dir(&temp_dir).map_err(|error| path_error(&temp_dir, error))?;
    let staged = StagedTaskNode { temp_dir, event_id };
    let data_dir = staged.temp_dir.join("data");
    fs::create_dir(&data_dir).map_err(|error| path_error(&data_dir, error))?;
    let events_path = layout::chat_events_path(&staged.temp_dir);
    #[cfg(any(test, feature = "write-faults"))]
    self.fail_chat_append(&task_id, &event, &events_path)?;
    chat_events::append_event(&events_path, &event)?;
    Ok(staged)
  }

  fn publish_task_node(&self, meta: &SessionMetadata, staged: StagedTaskNode) -> StoreResult<()> {
    let final_dir = self.cfg.sessions_dir().join(&meta.id);
    let temp_dir = &staged.temp_dir;
    let operation = (|| {
      let metadata_path = temp_dir.join(METADATA_FILE_NAME);
      fsutil::atomic_write_text(&metadata_path, &meta.to_json_string(&self.slots, true))
        .map_err(|error| path_error(&metadata_path, error))?;
      match fs::rename(temp_dir, &final_dir) {
        Ok(()) => Ok(()),
        Err(rename_error) => {
          if let Some(existing) = self.read_metadata_path(&final_dir.join(METADATA_FILE_NAME))? {
            return if existing.id == meta.id {
              Ok(())
            } else {
              Err(StoreError::new(format!(
                "task create target {} contains another id",
                final_dir.display()
              )))
            };
          }
          Err(path_error(&final_dir, rename_error))
        }
      }
    })();
    if temp_dir.exists() {
      fs::remove_dir_all(temp_dir).map_err(|error| path_error(temp_dir, error))?;
    }
    operation
  }

  /// Name the next session from `sessions/.counter`. An unreadable or unparsable counter takes the
  /// session-directory count, and the counter is rewritten after it.
  fn next_session_name(&self) -> StoreResult<String> {
    let sessions_dir = self.cfg.sessions_dir();
    fs::create_dir_all(&sessions_dir).map_err(|error| path_error(&sessions_dir, error))?;
    let counter = sessions_dir.join(".counter");
    let number = match fs::read_to_string(&counter) {
      Ok(value) => match value.trim().parse::<i64>() {
        Ok(number) => number,
        Err(error) => {
          tracing::warn!(path = %counter.display(), %error, "session_counter_unparsable");
          count_session_dirs(&sessions_dir)?
        }
      },
      Err(error) if error.kind() == ErrorKind::NotFound => count_session_dirs(&sessions_dir)?,
      Err(error) => {
        tracing::warn!(path = %counter.display(), %error, "session_counter_unreadable");
        count_session_dirs(&sessions_dir)?
      }
    };
    fsutil::atomic_write_text(&counter, &(number + 1).to_string())
      .map_err(|error| path_error(&counter, error))?;
    Ok(format!("Session {number}"))
  }
}

/// The session directory names the tree index reads, sorted, as the home holds them now.
pub(crate) fn session_dir_names(sessions_dir: &Path) -> StoreResult<Vec<String>> {
  let entries = match fs::read_dir(sessions_dir) {
    Ok(entries) => entries,
    Err(error) => return Err(path_error(sessions_dir, error)),
  };
  let mut names = Vec::new();
  for entry in entries {
    let entry = entry.map_err(|error| path_error(sessions_dir, error))?;
    if !entry.file_type().map_err(|error| path_error(&entry.path(), error))?.is_dir() {
      continue;
    }
    let name = entry.file_name().to_string_lossy().into_owned();
    if is_staging_name(&name) {
      continue;
    }
    names.push(name);
  }
  names.sort();
  Ok(names)
}

/// The two values one session contributes to the tree index, read without the id the input list records beside them.
pub(crate) struct TreeInputValues {
  pub(crate) metadata: Option<(u64, i64, i64)>,
  pub(crate) history: Option<FileIdentity>,
}

/// The input one session contributes to the tree index: its metadata file's `(inode, mtime_ns, size)` and its live
/// history's identity. The metadata is replaced by a rename on each write, so the inode changes with it; the timestamp
/// alone can repeat within one clock tick, and then the other two values would match the file it replaced.
///
/// A missing metadata file is `None`, as is a session without a live history. The index also reads the session's
/// archive segments. Those move only in the write that replaces the live log and raises the metadata's archive offset.
/// So both are read here, and an archive write moves this input too.
///
/// Both reads resolve from the open sessions directory. So a scan over the home walks a session's own components, not
/// the home's whole prefix for each file. `relative` is the one path buffer the scan reuses. Each path is overwritten
/// in place and ends in the NUL byte the stat call reads, so a session costs no path allocation.
pub(crate) fn tree_input_values(
  sessions_dir: &File,
  session_id: &str,
  relative: &mut Vec<u8>,
) -> StoreResult<TreeInputValues> {
  relative.clear();
  relative.extend_from_slice(session_id.as_bytes());
  relative.push(b'/');
  relative.extend_from_slice(METADATA_FILE_NAME.as_bytes());
  let metadata = FileIdentity::read_at_cstr(sessions_dir, terminated(relative))
    .ok()
    .flatten()
    .map(|identity| (identity.inode, identity.mtime_ns as i64, identity.size as i64));
  relative.clear();
  relative.extend_from_slice(session_id.as_bytes());
  relative.push(b'/');
  relative.extend_from_slice(layout::DATA_DIR_NAME.as_bytes());
  relative.push(b'/');
  relative.extend_from_slice(layout::CHAT_EVENTS_FILE_NAME.as_bytes());
  Ok(TreeInputValues {
    metadata,
    history: FileIdentity::read_at_cstr(sessions_dir, terminated(relative))?,
  })
}

/// The path buffer as the C string a stat call reads: `path` holds no NUL byte, and this one ends it.
fn terminated(path: &mut Vec<u8>) -> &CStr {
  path.push(0);
  CStr::from_bytes_with_nul(path).expect("a session path holds no NUL byte before its end")
}

pub(crate) fn read_tree_input(
  sessions_dir: &File,
  session_id: &str,
  relative: &mut Vec<u8>,
) -> StoreResult<TreeIndexInput> {
  let values = tree_input_values(sessions_dir, session_id, relative)?;
  Ok(TreeIndexInput {
    session_id: session_id.to_string(),
    metadata: values.metadata,
    history: values.history,
  })
}

/// One completed index walk: the index and the sessions directory's identity, read before its names.
pub(crate) struct BuiltTreeIndex {
  pub(crate) index: TreeIndex,
  pub(crate) sessions_dir: Option<FileIdentity>,
}

pub(crate) fn build_tree_index_until(
  store: &Store,
  should_stop: &mut impl FnMut() -> bool,
) -> StoreResult<Option<BuiltTreeIndex>> {
  if should_stop() {
    return Ok(None);
  }
  let sessions_dir = store.cfg.sessions_dir();
  // The directory's identity is read before its names. A session that appears or leaves between the two moves the
  // identity past the one recorded here. So the next refresh walks the names instead of trusting this build's list.
  let sessions_dir_identity = FileIdentity::read(&sessions_dir)?;
  // A home has no sessions directory until its first session is created, so a missing one holds no session.
  let entries = match fs::read_dir(&sessions_dir) {
    Ok(entries) => Some(entries),
    Err(error) if error.kind() == ErrorKind::NotFound => None,
    Err(error) => return Err(path_error(&sessions_dir, error)),
  };
  let mut names = Vec::new();
  for entry in entries.into_iter().flatten() {
    if should_stop() {
      return Ok(None);
    }
    let entry = entry.map_err(|error| path_error(&sessions_dir, error))?;
    if !entry.file_type().map_err(|error| path_error(&entry.path(), error))?.is_dir() {
      continue;
    }
    let name = entry.file_name().to_string_lossy().into_owned();
    if is_staging_name(&name) {
      continue;
    }
    names.push(name);
  }
  names.sort();
  // The inputs are read before any session's content, never after it. A write that lands between the two moves an input
  // past the value recorded here. So the next refresh rebuilds instead of renewing an index of older content.
  let mut relative = Vec::with_capacity(96);
  let mut inputs = Vec::with_capacity(names.len());
  if !names.is_empty() {
    let dir = match File::open(&sessions_dir) {
      Ok(dir) => dir,
      Err(error) => return Err(path_error(&sessions_dir, error)),
    };
    for name in &names {
      if should_stop() {
        return Ok(None);
      }
      inputs.push(read_tree_input(&dir, name, &mut relative)?);
    }
  }
  // `fresh_cached_metas` uses the same per-entry stat check the listing build uses and returns shared metadata. The
  // index owns Arcs, so cached metadata incurs no deep clone while building or serving the index.
  let Some(mut cached) = store.fresh_cached_metas_until(should_stop)? else {
    return Ok(None);
  };
  let mut metas = HashMap::new();
  for name in names {
    if should_stop() {
      return Ok(None);
    }
    if let Some(meta) = cached.remove(&name) {
      metas.insert(name, meta);
    } else if let Some(meta) = store.read_metadata_fresh(&name)? {
      #[cfg(test)]
      store.tree_index_metadata_reads.fetch_add(1, Ordering::Relaxed);
      metas.insert(name, Arc::new(meta));
    }
  }
  let mut children: HashMap<Option<String>, Vec<String>> = HashMap::new();
  for (session_id, meta) in &metas {
    if should_stop() {
      return Ok(None);
    }
    children.entry(meta.task_parent_id.clone()).or_default().push(session_id.clone());
  }
  for child_ids in children.values_mut() {
    if should_stop() {
      return Ok(None);
    }
    child_ids.sort_by(|left, right| {
      let left_meta = &metas[left];
      let right_meta = &metas[right];
      left_meta.created_at.cmp(&right_meta.created_at).then_with(|| left.cmp(right))
    });
  }
  let mut index = TreeIndex {
    metas,
    children,
    revision: String::new(),
    derived_archived_ids: Arc::new(Vec::new()),
    archive_by_id: HashMap::new(),
    build_id: store.next_tree_index_build_id.fetch_add(1, Ordering::Relaxed),
    inputs,
    structural_lines: HashMap::new(),
  };
  let mut memo = HashMap::new();
  let mut derived_archived_ids = Vec::new();
  for meta in index.metas.values() {
    if should_stop() {
      return Ok(None);
    }
    let task_state = store.task_state_for_tree_index(&meta.id)?;
    let archived = archived_of(store, &index, &meta.id, &mut memo)?;
    index.archive_by_id.insert(meta.id.clone(), archived);
    if meta.status != SessionStatus::Archived && archived {
      derived_archived_ids.push(meta.id.clone());
    }
    index.structural_lines.insert(meta.id.clone(), structural_line(meta, &task_state, archived));
  }
  if should_stop() {
    return Ok(None);
  }
  derived_archived_ids.sort();
  if should_stop() {
    return Ok(None);
  }
  index.revision = revision_of(&index.structural_lines);
  index.derived_archived_ids = Arc::new(derived_archived_ids);
  Ok(Some(BuiltTreeIndex { index, sessions_dir: sessions_dir_identity }))
}

/// The live-log byte offset that a history identity covers: the walk of that history starts here.
fn live_end(identity: Option<FileIdentity>) -> u64 {
  identity.map_or(0, |identity| identity.size())
}

/// The task state a lifecycle fact sets, or None for any other event.
pub(crate) fn lifecycle_state_of(event: &ChatEvent) -> Option<TaskState> {
  match ChatEventType::of(event.get("type").and_then(CompactValue::as_str)) {
    ChatEventType::DiscordReply => None,
    ChatEventType::SlackReply => None,
    ChatEventType::WebAskCheck => None,
    ChatEventType::ColdReadCheck => None,
    ChatEventType::DraftFailed => None,
    ChatEventType::DraftRegistered => None,
    ChatEventType::DraftSent => None,
    ChatEventType::AutoReplySkipped => None,
    ChatEventType::AutoReplySeen | ChatEventType::AutoReplyHeld => None,
    ChatEventType::DiscordAck => None,
    ChatEventType::WebStatusConfirmed => None,
    ChatEventType::Assistant => None,
    ChatEventType::System => None,
    ChatEventType::ContextCompacted => None,
    ChatEventType::Result => None,
    ChatEventType::AgentMessage => None,
    ChatEventType::AssistantError => None,
    ChatEventType::BackendOverlayInactive => None,
    ChatEventType::BackendOverlayUndeclared => None,
    ChatEventType::BackendSwitched => None,
    ChatEventType::ChildReport => None,
    ChatEventType::CloneStart => Some("open".to_string()),
    ChatEventType::ContextCompactFailed => None,
    ChatEventType::HandlerResult => None,
    ChatEventType::MasterDone => None,
    ChatEventType::ModelFallbackNotice => None,
    ChatEventType::PromptChanged => None,
    ChatEventType::ResumeContextDropped => None,
    ChatEventType::RunDelivery => None,
    ChatEventType::RunFinished => None,
    ChatEventType::RunHeader => None,
    ChatEventType::RunLaunchWithheld => None,
    ChatEventType::RunStopRequested => None,
    ChatEventType::ScheduledRunSkipped => None,
    ChatEventType::ScheduledTrigger => None,
    ChatEventType::SessionAttached => None,
    ChatEventType::SessionRenamed => None,
    ChatEventType::TaskCloseRequested => None,
    ChatEventType::TaskClosed => Some(
      event
        .get("outcome")
        .and_then(CompactValue::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or("completed")
        .to_string(),
    ),
    ChatEventType::TaskCreated => None,
    ChatEventType::TaskDelegated => None,
    ChatEventType::TaskImported => None,
    ChatEventType::TaskInputAcknowledged | ChatEventType::ListenerMoved => None,
    ChatEventType::TaskReopened => Some("open".to_string()),
    ChatEventType::TaskTriggered => None,
    ChatEventType::Thinking => None,
    ChatEventType::ToolResult => None,
    ChatEventType::ToolUse => None,
    ChatEventType::User => None,
    ChatEventType::WebReply => None,
    ChatEventType::WebReplyNotice => None,
    ChatEventType::WebReplyCheck => None,
    ChatEventType::WebStatus => None,
    ChatEventType::TurnHooks => None,
    ChatEventType::ContinuationRan => None,
    ChatEventType::FeishuAck => None,
    ChatEventType::SlackAck => None,
    ChatEventType::InputDelivered => None,
    ChatEventType::ImproveFailed => None,
    ChatEventType::ImproveIterationCompleted => None,
    ChatEventType::Error => None,
    ChatEventType::Message => None,
    ChatEventType::Text => None,
    ChatEventType::QuotaFailover => None,
    ChatEventType::FeishuReply => None,
    ChatEventType::PolicyTableChanged => None,
    ChatEventType::WorkerSummary => None,
    ChatEventType::RunEnd => None,
    ChatEventType::RunError => None,
    ChatEventType::TaskReparented => None,
    ChatEventType::ClaudeAccountLoginRequired => None,
    ChatEventType::CommandLifecycle => None,
    ChatEventType::FeatureEvent => None,
    ChatEventType::RateLimitEvent => None,
    ChatEventType::Stream => None,
    ChatEventType::WebStatusSubtree => None,
    ChatEventType::AiTitle => None,
    ChatEventType::AtisLatch => None,
    ChatEventType::Attachment => None,
    ChatEventType::Command => None,
    ChatEventType::Context => None,
    ChatEventType::CostState => None,
    ChatEventType::FileHistorySnapshot => None,
    ChatEventType::FileWrite => None,
    ChatEventType::ImproveCompleted => None,
    ChatEventType::ImproveStopped => None,
    ChatEventType::LastPrompt => None,
    ChatEventType::Mode => None,
    ChatEventType::Observation => None,
    ChatEventType::PermissionMode => None,
    ChatEventType::PrLink => None,
    ChatEventType::QueueOperation => None,
    ChatEventType::Session => None,
    ChatEventType::Thought => None,
    ChatEventType::ToolProgress => None,
    ChatEventType::Untyped => None,
    ChatEventType::Unnamed(name) => {
      log_unnamed(
        "lifecycle_state_of",
        "event type",
        &name,
        event.get("id").and_then(CompactValue::as_str),
      );
      None
    }
  }
}

/// The 409 blocker sentence naming a node's closed ancestor tasks.
fn closed_ancestors_blocker(closed: &[String]) -> String {
  format!("closed ancestor task(s): {}", closed.join(", "))
}

/// Every transitive descendant in depth-first order. Only non-archived nodes count toward the cap, so a closed
/// subtree of any size stays walkable.
fn descendant_ids(store: &Store, index: &TreeIndex, session_id: &str) -> StoreResult<Vec<String>> {
  let mut never_stop = || false;
  let mut memo = HashMap::new();
  let mut is_archived = |node: &str| archived_of(store, index, node, &mut memo);
  Ok(
    descendant_ids_until(index, session_id, &mut is_archived, &mut never_stop)?
      .expect("the no-stop descendant walk completes"),
  )
}

/// The descendant walk over `index`, asking `is_archived` for each node's archive decision.
pub(crate) fn descendant_ids_until(
  index: &TreeIndex,
  session_id: &str,
  is_archived: &mut impl FnMut(&str) -> StoreResult<bool>,
  should_stop: &mut impl FnMut() -> bool,
) -> StoreResult<Option<Vec<String>>> {
  if should_stop() {
    return Ok(None);
  }
  if !index.metas.contains_key(session_id) {
    return Err(StoreError::not_found(format!("task {session_id} not found")));
  }
  let children_of =
    |parent: &str| index.children.get(&Some(parent.to_string())).cloned().unwrap_or_default();
  let mut stack = children_of(session_id);
  // A leaf answers with no descendants, so it never pays for the walk's cycle set and output buffer.
  if stack.is_empty() {
    return Ok(if should_stop() { None } else { Some(Vec::new()) });
  }
  let mut output = Vec::new();
  let mut seen = HashSet::from([session_id.to_string()]);
  let mut open_count = 0;
  while let Some(next) = stack.pop() {
    if should_stop() {
      return Ok(None);
    }
    if !seen.insert(next.clone()) {
      return Err(StoreError::conflict(vec![format!("task relation cycle through {next}")]));
    }
    output.push(next.clone());
    stack.extend(children_of(&next));
    let meta = index_meta(index, &next)?;
    if meta.status != SessionStatus::Archived && !is_archived(&next)? {
      open_count += 1;
      if open_count > TASK_DESCENDANT_NODE_LIMIT {
        return Err(StoreError::conflict(vec![format!(
          "subtree of {session_id} exceeds {TASK_DESCENDANT_NODE_LIMIT} non-archived nodes"
        )]));
      }
    }
  }
  if should_stop() {
    return Ok(None);
  }
  Ok(Some(output))
}

/// Whether a node is archived, counting an archived ancestor. A store-level caller reads the build's verdict when the
/// index holds it. A tree row reads its pass's states through [`NodeReads::archived`].
fn archived_of(
  store: &Store,
  index: &TreeIndex,
  session_id: &str,
  memo: &mut HashMap<String, bool>,
) -> StoreResult<bool> {
  if let Some(archived) = index.archive_by_id.get(session_id) {
    return Ok(*archived);
  }
  archived_with(index, session_id, memo, &mut |node_id| store.task_state_fast(node_id))
}

/// Whether a node is archived, counting an archived ancestor: a node is archived when its own task state or any
/// ancestor's is not open. The memo keeps each resolved node, so one pass over many nodes stays linear.
pub(crate) fn archived_with(
  index: &TreeIndex,
  session_id: &str,
  memo: &mut HashMap<String, bool>,
  task_state: &mut impl FnMut(&str) -> StoreResult<TaskState>,
) -> StoreResult<bool> {
  let mut chain = Vec::new();
  let mut seen = HashSet::new();
  let mut current_id = session_id;
  let mut inherited = loop {
    if let Some(&known) = memo.get(current_id) {
      break known;
    }
    if !seen.insert(current_id) || chain.len() > TASK_ANCESTOR_HOP_LIMIT {
      return Err(StoreError::conflict(vec![format!("task relation cycle through {current_id}")]));
    }
    chain.push(current_id);
    match index_meta(index, current_id)?.task_parent_id.as_deref() {
      Some(parent_id) => current_id = parent_id,
      None => break false,
    }
  };
  let root_first = chain.into_iter().rev();
  for node_id in root_first {
    if !inherited {
      inherited = task_state(node_id)? != "open";
    }
    memo.insert(node_id.to_string(), inherited);
  }
  Ok(inherited)
}

fn fold_task_facts_from(
  session: &FoldSession<'_>,
  facts: &mut TaskFacts,
  events: &[SharedChatEvent],
  offset: usize,
  should_stop: &mut impl FnMut() -> bool,
  run_facts: Option<&mut RunFacts>,
) -> StoreResult<bool> {
  let mut run_facts = run_facts;
  let mut unnamed = UnnamedPass::new("fold_task_facts_from");
  let indexed_events = events.iter().enumerate();
  for (index, event) in indexed_events {
    if index % TASK_FACTS_STOP_CHECK_INTERVAL == 0 && should_stop() {
      return Ok(false);
    }
    let event = event.as_ref();
    if let Some(run_facts) = run_facts.as_deref_mut() {
      run_facts.observe(event);
    }
    let position = offset + index;
    // A close-request replay looks for these lines in the raw history, so they are kept before the id check below.
    let event_type = ChatEventType::of(event.get("type").and_then(CompactValue::as_str));
    let request_id = event.get(event_types::REQUEST_ID).and_then(CompactValue::as_str);
    match &event_type {
      ChatEventType::TaskCloseRequested => {
        if let Some(request_id) = request_id {
          facts.close_request_ids.insert(request_id.to_string());
        }
      }
      ChatEventType::TaskClosed => {
        if let Some(request_id) = request_id {
          facts
            .first_close_by_request
            .entry(request_id.to_string())
            .or_insert_with(|| events[index].clone());
        }
      }
      ChatEventType::DiscordReply => {}
      ChatEventType::SlackReply => {}
      ChatEventType::WebAskCheck => {}
      ChatEventType::ColdReadCheck => {}
      ChatEventType::DraftFailed => {}
      ChatEventType::DraftRegistered => {}
      ChatEventType::DraftSent => {}
      ChatEventType::AutoReplySkipped => {}
      ChatEventType::AutoReplySeen | ChatEventType::AutoReplyHeld => {}
      ChatEventType::DiscordAck => {}
      ChatEventType::WebStatusConfirmed => {}
      ChatEventType::Assistant => {}
      ChatEventType::System => {}
      ChatEventType::ContextCompacted => {}
      ChatEventType::Result => {}
      ChatEventType::AgentMessage => {}
      ChatEventType::AssistantError => {}
      ChatEventType::BackendOverlayInactive => {}
      ChatEventType::BackendOverlayUndeclared => {}
      ChatEventType::BackendSwitched => {}
      ChatEventType::ChildReport => {}
      ChatEventType::CloneStart => {}
      ChatEventType::ContextCompactFailed => {}
      ChatEventType::HandlerResult => {}
      ChatEventType::MasterDone => {}
      ChatEventType::ModelFallbackNotice => {}
      ChatEventType::PromptChanged => {}
      ChatEventType::ResumeContextDropped => {}
      ChatEventType::RunDelivery => {}
      ChatEventType::RunFinished => {}
      ChatEventType::RunHeader => {}
      ChatEventType::RunLaunchWithheld => {}
      ChatEventType::RunStopRequested => {}
      ChatEventType::ScheduledRunSkipped => {}
      ChatEventType::ScheduledTrigger => {}
      ChatEventType::SessionAttached => {}
      ChatEventType::SessionRenamed => {}
      ChatEventType::TaskCreated => {}
      ChatEventType::TaskDelegated => {}
      ChatEventType::TaskImported => {}
      ChatEventType::TaskInputAcknowledged | ChatEventType::ListenerMoved => {}
      ChatEventType::TaskReopened => {}
      ChatEventType::TaskTriggered => {}
      ChatEventType::Thinking => {}
      ChatEventType::ToolResult => {}
      ChatEventType::ToolUse => {}
      ChatEventType::User => {}
      // A page link is read before the id check below: a line whose id repeats still delivers its page.
      ChatEventType::WebReply | ChatEventType::WebStatus => {
        record_links(event, session, &mut facts.linked_pages);
      }
      ChatEventType::WebReplyNotice => {}
      ChatEventType::WebReplyCheck => {}
      ChatEventType::TurnHooks => {}
      ChatEventType::ContinuationRan => {}
      ChatEventType::FeishuAck => {}
      ChatEventType::SlackAck => {}
      ChatEventType::InputDelivered => {}
      ChatEventType::ImproveFailed => {}
      ChatEventType::ImproveIterationCompleted => {}
      ChatEventType::Error => {}
      ChatEventType::Message => {}
      ChatEventType::Text => {}
      ChatEventType::QuotaFailover => {}
      ChatEventType::FeishuReply => {}
      ChatEventType::PolicyTableChanged => {}
      ChatEventType::WorkerSummary => {}
      ChatEventType::RunEnd => {}
      ChatEventType::RunError => {}
      ChatEventType::TaskReparented => {}
      ChatEventType::ClaudeAccountLoginRequired => {}
      ChatEventType::CommandLifecycle => {}
      ChatEventType::FeatureEvent => {}
      ChatEventType::RateLimitEvent => {}
      ChatEventType::Stream => {}
      ChatEventType::WebStatusSubtree => {}
      ChatEventType::AiTitle => {}
      ChatEventType::AtisLatch => {}
      ChatEventType::Attachment => {}
      ChatEventType::Command => {}
      ChatEventType::Context => {}
      ChatEventType::CostState => {}
      ChatEventType::FileHistorySnapshot => {}
      ChatEventType::FileWrite => {}
      ChatEventType::ImproveCompleted => {}
      ChatEventType::ImproveStopped => {}
      ChatEventType::LastPrompt => {}
      ChatEventType::Mode => {}
      ChatEventType::Observation => {}
      ChatEventType::PermissionMode => {}
      ChatEventType::PrLink => {}
      ChatEventType::QueueOperation => {}
      ChatEventType::Session => {}
      ChatEventType::Thought => {}
      ChatEventType::ToolProgress => {}
      ChatEventType::Untyped => {}
      ChatEventType::Unnamed(name) => {
        unnamed.note("event type", name, event.get("id").and_then(CompactValue::as_str));
      }
    }
    let repeated_id = event.get("id").and_then(CompactValue::as_str).is_some()
      && !facts.events_by_id.insert(events[index].clone());
    if repeated_id && !replays_lifecycle_fact(&facts.events_by_id, event) {
      continue;
    }
    match event_type {
      ChatEventType::DiscordReply => {}
      ChatEventType::SlackReply => {}
      ChatEventType::WebAskCheck => {}
      ChatEventType::ColdReadCheck => {}
      ChatEventType::DraftFailed => {}
      ChatEventType::DraftRegistered => {}
      ChatEventType::DraftSent => {}
      ChatEventType::AutoReplySkipped => {}
      ChatEventType::AutoReplySeen | ChatEventType::AutoReplyHeld => {}
      ChatEventType::DiscordAck => {}
      ChatEventType::WebStatusConfirmed => {}
      ChatEventType::Assistant => {}
      ChatEventType::System => {}
      ChatEventType::ContextCompacted => {}
      ChatEventType::Result => {}
      ChatEventType::AgentMessage => {}
      ChatEventType::AssistantError => {}
      ChatEventType::BackendOverlayInactive => {}
      ChatEventType::BackendOverlayUndeclared => {}
      ChatEventType::BackendSwitched => {}
      ChatEventType::ChildReport => {
        if let (Some(child_id), Some(child_event_id)) = (
          event.get(event_types::CHILD_SESSION_ID).and_then(CompactValue::as_str),
          event.get(event_types::CHILD_EVENT_ID).and_then(CompactValue::as_str),
        ) {
          facts.delivered_reports.insert((child_id.to_string(), child_event_id.to_string()));
        }
      }
      ChatEventType::CloneStart => {
        facts.task_state = "open".to_string();
        facts.boundary_index = None;
        facts.boundary_open = true;
        facts.input_candidates.clear();
        facts.imported_pending_ids.clear();
        facts.close_events.clear();
        facts.close_requests.clear();
        facts.page_handed_over = false;
        facts.user_spoke_after_page = false;
        facts.delivered_reports.clear();
        facts.clicked.clear();
        facts.model_switches.clear();
      }
      ChatEventType::ContextCompactFailed => {}
      ChatEventType::HandlerResult => {}
      ChatEventType::MasterDone => {}
      ChatEventType::ModelFallbackNotice => {
        model_switch_events::record(&mut facts.model_switches, &events[index]);
      }
      ChatEventType::PromptChanged => {}
      ChatEventType::ResumeContextDropped => {}
      ChatEventType::RunDelivery => {}
      ChatEventType::RunFinished => {
        if let Some(run_id) = event.get(event_types::RUN_ID).and_then(CompactValue::as_str) {
          let outcome =
            event.get("outcome").and_then(CompactValue::as_str).unwrap_or("None").to_string();
          if event.get("outcome").and_then(CompactValue::as_str) == Some("None") {
            facts.run_outcome_string_none_ids.insert(run_id.to_string());
          } else {
            facts.run_outcome_string_none_ids.remove(run_id);
          }
          facts.run_outcomes.insert(run_id.to_string(), outcome.clone());
          facts.run_finish_positions.entry(run_id.to_string()).or_insert(position);
          if outcome == RunOutcomeKind::Success.as_str()
            && let Some(input_ids) =
              event.get(event_types::INPUT_EVENT_IDS).and_then(CompactValue::as_array)
          {
            facts
              .confirmed_input_ids
              .extend(input_ids.iter().filter_map(CompactValue::as_str).map(str::to_string));
          }
        }
      }
      ChatEventType::RunHeader => {}
      ChatEventType::RunLaunchWithheld => {}
      ChatEventType::RunStopRequested => {}
      ChatEventType::ScheduledRunSkipped => {}
      ChatEventType::ScheduledTrigger => {}
      ChatEventType::SessionAttached => {}
      ChatEventType::SessionRenamed => {}
      ChatEventType::TaskCloseRequested => {
        facts.close_requests.push(events[index].clone());
      }
      ChatEventType::TaskClosed => {
        facts.task_state = event
          .get("outcome")
          .and_then(CompactValue::as_str)
          .filter(|value| !value.is_empty())
          .unwrap_or("completed")
          .to_string();
        facts.close_events.push(events[index].clone());
        facts.boundary_index = Some(position);
        facts.boundary_open = false;
        facts.imported_pending_ids.clear();
        facts.input_candidates.clear();
      }
      ChatEventType::TaskCreated => {
        if facts.boundary_index.is_none() {
          facts.boundary_index = Some(position);
          facts.input_candidates.clear();
        }
      }
      ChatEventType::TaskDelegated => {}
      ChatEventType::TaskImported => {
        facts.boundary_index = Some(position);
        facts.imported_pending_ids.clear();
        for input_id in imported_pending_input_ids(event)? {
          facts.imported_pending_ids.insert(input_id.to_string());
        }
        facts.input_candidates.clear();
        // Each pending id is found through the index's table, so a checkpoint's prefix parses only matching lines.
        let pending = facts.events_by_id.events_in_history_order(&facts.imported_pending_ids);
        for (index, prior) in pending.into_iter().enumerate() {
          if index % TASK_FACTS_STOP_CHECK_INTERVAL == 0 && should_stop() {
            return Ok(false);
          }
          if admits_input(&prior) {
            facts.input_candidates.push(prior);
          }
        }
      }
      ChatEventType::TaskInputAcknowledged | ChatEventType::ListenerMoved => {
        if let Some(input_ids) = event.get(event_types::INPUT_IDS).and_then(CompactValue::as_array)
        {
          facts
            .confirmed_input_ids
            .extend(input_ids.iter().filter_map(CompactValue::as_str).map(str::to_string));
        }
      }
      ChatEventType::TaskReopened => {
        facts.task_state = "open".to_string();
        facts.boundary_index = Some(position);
        facts.boundary_open = true;
        // A reopen voids every saved request: a second request id could close the session after the first did.
        facts.close_requests.clear();
      }
      ChatEventType::TaskTriggered => {}
      ChatEventType::Thinking => {}
      ChatEventType::ToolResult => {}
      ChatEventType::ToolUse => {}
      ChatEventType::User => {
        fold_click_message(&mut facts.clicked, event, session.id)?;
        if facts.page_handed_over
          && event.get("actor").and_then(CompactValue::as_str) == Some(ACTOR_USER)
        {
          facts.user_spoke_after_page = true;
        }
      }
      ChatEventType::WebReply => {
        if event.get("content").and_then(CompactValue::as_str).is_some_and(handed_page::links_page)
        {
          facts.page_handed_over = true;
        }
      }
      ChatEventType::WebReplyNotice => {}
      ChatEventType::WebReplyCheck => {}
      ChatEventType::WebStatus => {
        // A click stays while its item stays on the list. An item that was removed, or whose own text, context or
        // link changed, has a new id, so its click leaves the facts here.
        let current = web_status_item_ids(event);
        facts.clicked.retain(|record| current.contains(&record.item_id));
      }
      ChatEventType::TurnHooks => {}
      ChatEventType::ContinuationRan => {}
      ChatEventType::FeishuAck => {}
      ChatEventType::SlackAck => {}
      ChatEventType::InputDelivered => {}
      ChatEventType::ImproveFailed => {}
      ChatEventType::ImproveIterationCompleted => {}
      ChatEventType::Error => {}
      ChatEventType::Message => {}
      ChatEventType::Text => {}
      ChatEventType::QuotaFailover => {
        model_switch_events::record(&mut facts.model_switches, &events[index]);
      }
      ChatEventType::FeishuReply => {}
      ChatEventType::PolicyTableChanged => {}
      ChatEventType::WorkerSummary => {}
      ChatEventType::RunEnd => {}
      ChatEventType::RunError => {}
      ChatEventType::TaskReparented => {}
      ChatEventType::ClaudeAccountLoginRequired => {}
      ChatEventType::CommandLifecycle => {}
      ChatEventType::FeatureEvent => {}
      ChatEventType::RateLimitEvent => {}
      ChatEventType::Stream => {}
      ChatEventType::WebStatusSubtree => {}
      ChatEventType::AiTitle => {}
      ChatEventType::AtisLatch => {}
      ChatEventType::Attachment => {}
      ChatEventType::Command => {}
      ChatEventType::Context => {}
      ChatEventType::CostState => {}
      ChatEventType::FileHistorySnapshot => {}
      ChatEventType::FileWrite => {}
      ChatEventType::ImproveCompleted => {}
      ChatEventType::ImproveStopped => {}
      ChatEventType::LastPrompt => {}
      ChatEventType::Mode => {}
      ChatEventType::Observation => {}
      ChatEventType::PermissionMode => {}
      ChatEventType::PrLink => {}
      ChatEventType::QueueOperation => {}
      ChatEventType::Session => {}
      ChatEventType::Thought => {}
      ChatEventType::ToolProgress => {}
      ChatEventType::Untyped => {}
      // The dispatch above counts an unnamed type in the pass.
      ChatEventType::Unnamed(_) => {}
    }
    let imported = event
      .get("id")
      .and_then(CompactValue::as_str)
      .is_some_and(|event_id| facts.imported_pending_ids.contains(event_id));
    if admits_input(event)
      && facts.boundary_open
      && (facts.boundary_index.is_none_or(|boundary| position > boundary) || imported)
    {
      facts.input_candidates.push(events[index].clone());
    }
  }
  facts.covered = offset + events.len();
  Ok(!should_stop())
}

/// The stable input ids that a `task_imported` fact lists as pending. A list that is not an array, or an entry without
/// a non-empty `input_id`, is the task fold's error.
fn imported_pending_input_ids(event: &ChatEvent) -> StoreResult<Vec<&str>> {
  let pending = match event.get("pending_inputs") {
    None | Some(CompactValue::Null) => return Ok(Vec::new()),
    Some(CompactValue::Array(pending)) => pending,
    Some(_) => return Err(StoreError::new("task_imported pending_inputs must be an array")),
  };
  pending
    .iter()
    .map(|entry| {
      entry
        .get(event_types::INPUT_ID)
        .and_then(CompactValue::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
          StoreError::new(format!(
            "task_imported event {:?} lists a pending input without a stable input_id",
            event.get("id")
          ))
        })
    })
    .collect()
}

/// Fold `events`, which start at absolute history position `offset`, into the node's facts. A task fold error stays:
/// the rejected fact remains in the history for as long as the memo covers it.
pub(crate) fn fold_node_facts_from(
  session: &FoldSession<'_>,
  facts: &mut NodeFacts,
  events: &[SharedChatEvent],
  offset: usize,
  should_stop: &mut impl FnMut() -> bool,
  run_facts: Option<&mut RunFacts>,
) -> StoreResult<bool> {
  if should_stop() {
    return Ok(false);
  }
  let mut run_facts = run_facts;
  let mut unnamed = UnnamedPass::new("fold_node_facts_from");
  let mut task_error = None;
  if let Ok(task) = &mut facts.task {
    match fold_task_facts_from(session, task, events, offset, should_stop, run_facts.as_deref_mut())
    {
      Ok(true) => return Ok(true),
      Ok(false) => return Ok(false),
      Err(error) => task_error = Some(error.to_string()),
    }
  }
  if let Some(error) = task_error {
    facts.task = Err(error);
  }
  // A malformed task fold still has complete Run facts, since the Run-facts memo is independent.
  // Valid histories collect both sets during the task fold above.
  let indexed_events = events.iter().enumerate();
  for (index, event) in indexed_events {
    if index % TASK_FACTS_STOP_CHECK_INTERVAL == 0 && should_stop() {
      return Ok(false);
    }
    if let Some(run_facts) = run_facts.as_deref_mut() {
      let record = event.as_ref();
      unnamed.note_type(
        record.get("type").and_then(CompactValue::as_str),
        record.get("id").and_then(CompactValue::as_str),
      );
      run_facts.observe(record);
    }
  }
  Ok(!should_stop())
}

/// The newest `prompt_changed` fact of `scope` in `events`.
pub(crate) fn newest_prompt_change(
  events: &[SharedChatEvent],
  scope: PromptScope,
) -> Option<SharedChatEvent> {
  events
    .iter()
    .rev()
    .find(|event| {
      event.get("type").and_then(CompactValue::as_str) == Some(event_types::PROMPT_CHANGED)
        && event.get("scope").and_then(CompactValue::as_str) == Some(scope.as_str())
    })
    .cloned()
}

/// The node and run facts of a session's whole history, folded as [`Store::node_facts_of`] folds them: the archived
/// events from position 0, then the live list from position `archived`.
pub(crate) fn fold_scanned_history(
  session: &FoldSession<'_>,
  archive: &[SharedChatEvent],
  live: &[SharedChatEvent],
  archived: usize,
) -> StoreResult<(NodeFacts, RunFacts)> {
  let mut facts = NodeFacts::default();
  let mut runs = RunFacts::default();
  if !archive.is_empty() {
    fold_node_facts_from(session, &mut facts, archive, 0, &mut || false, Some(&mut runs))?;
  }
  if !live.is_empty() {
    fold_node_facts_from(session, &mut facts, live, archived, &mut || false, Some(&mut runs))?;
  }
  Ok((facts, runs))
}

/// Fold the events past a fact checkpoint onto the facts it holds. `offset` is the absolute history position of
/// `events`' first line: the archived extent plus the live events the checkpoint covered. The fold continues the same
/// accumulation a whole-history fold makes, so its facts equal a full scan's.
pub(crate) fn fold_appended_history(
  session: &FoldSession<'_>,
  facts: &mut NodeFacts,
  runs: &mut RunFacts,
  events: &[SharedChatEvent],
  offset: usize,
) -> StoreResult<()> {
  if events.is_empty() {
    return Ok(());
  }
  fold_node_facts_from(session, facts, events, offset, &mut || false, Some(runs))?;
  Ok(())
}

fn observe_run_facts(
  facts: &mut RunFacts,
  events: &[SharedChatEvent],
  should_stop: &mut impl FnMut() -> bool,
) -> StoreResult<bool> {
  let mut unnamed = UnnamedPass::new("observe_run_facts");
  let indexed_events = events.iter().enumerate();
  for (index, event) in indexed_events {
    if index % TASK_FACTS_STOP_CHECK_INTERVAL == 0 && should_stop() {
      return Ok(false);
    }
    let record = event.as_ref();
    unnamed.note_type(
      record.get("type").and_then(CompactValue::as_str),
      record.get("id").and_then(CompactValue::as_str),
    );
    facts.observe(record);
  }
  Ok(!should_stop())
}

/// Whether `event` is an input a turn consumes. A turn-end check shows its reason in the session. Its continuation
/// carries the same reason to the agent, so that display is no input. A message carrying `TURN_HOOKS_ID` names the
/// check result it shows.
fn admits_input(event: &ChatEvent) -> bool {
  match ChatEventType::of(event.get("type").and_then(CompactValue::as_str)) {
    ChatEventType::DiscordReply => false,
    ChatEventType::SlackReply => false,
    ChatEventType::WebAskCheck => false,
    ChatEventType::ColdReadCheck => false,
    ChatEventType::DraftFailed => false,
    ChatEventType::DraftRegistered => false,
    ChatEventType::AutoReplySkipped => false,
    ChatEventType::AutoReplySeen | ChatEventType::AutoReplyHeld => false,
    ChatEventType::DraftSent => true,
    ChatEventType::DiscordAck => false,
    ChatEventType::WebStatusConfirmed => false,
    ChatEventType::Assistant => false,
    ChatEventType::System => false,
    ChatEventType::ContextCompacted => false,
    ChatEventType::Result => false,
    ChatEventType::AgentMessage => event.get(event_types::TURN_HOOKS_ID).is_none(),
    ChatEventType::AssistantError => false,
    ChatEventType::BackendOverlayInactive => false,
    ChatEventType::BackendOverlayUndeclared => false,
    ChatEventType::BackendSwitched => false,
    ChatEventType::ChildReport => true,
    ChatEventType::CloneStart => false,
    ChatEventType::ContextCompactFailed => false,
    ChatEventType::HandlerResult => false,
    ChatEventType::MasterDone => false,
    ChatEventType::ModelFallbackNotice => false,
    ChatEventType::PromptChanged => false,
    ChatEventType::ResumeContextDropped => false,
    ChatEventType::RunDelivery => false,
    ChatEventType::RunFinished => false,
    ChatEventType::RunHeader => false,
    ChatEventType::RunLaunchWithheld => false,
    ChatEventType::RunStopRequested => false,
    ChatEventType::ScheduledRunSkipped => false,
    ChatEventType::ScheduledTrigger => true,
    ChatEventType::SessionAttached => false,
    ChatEventType::SessionRenamed => false,
    ChatEventType::TaskCloseRequested => false,
    ChatEventType::TaskClosed => false,
    ChatEventType::TaskCreated => false,
    ChatEventType::TaskDelegated => false,
    ChatEventType::TaskImported => false,
    ChatEventType::TaskInputAcknowledged | ChatEventType::ListenerMoved => false,
    ChatEventType::TaskReopened => false,
    ChatEventType::TaskTriggered => false,
    ChatEventType::Thinking => false,
    ChatEventType::ToolResult => false,
    ChatEventType::ToolUse => false,
    ChatEventType::User => event.get("content").is_some_and(CompactValue::is_string),
    ChatEventType::WebReply => false,
    ChatEventType::WebReplyNotice => false,
    ChatEventType::WebReplyCheck => false,
    ChatEventType::WebStatus => false,
    ChatEventType::TurnHooks => false,
    ChatEventType::ContinuationRan => false,
    ChatEventType::FeishuAck => false,
    ChatEventType::SlackAck => false,
    ChatEventType::InputDelivered => false,
    ChatEventType::ImproveFailed => false,
    ChatEventType::ImproveIterationCompleted => false,
    ChatEventType::Error => false,
    ChatEventType::Message => false,
    ChatEventType::Text => false,
    ChatEventType::QuotaFailover => false,
    ChatEventType::FeishuReply => false,
    ChatEventType::PolicyTableChanged => false,
    ChatEventType::WorkerSummary => false,
    ChatEventType::RunEnd => false,
    ChatEventType::RunError => false,
    ChatEventType::TaskReparented => false,
    ChatEventType::ClaudeAccountLoginRequired => false,
    ChatEventType::CommandLifecycle => false,
    ChatEventType::FeatureEvent => false,
    ChatEventType::RateLimitEvent => false,
    ChatEventType::Stream => false,
    ChatEventType::WebStatusSubtree => false,
    ChatEventType::AiTitle => false,
    ChatEventType::AtisLatch => false,
    ChatEventType::Attachment => false,
    ChatEventType::Command => false,
    ChatEventType::Context => false,
    ChatEventType::CostState => false,
    ChatEventType::FileHistorySnapshot => false,
    ChatEventType::FileWrite => false,
    ChatEventType::ImproveCompleted => false,
    ChatEventType::ImproveStopped => false,
    ChatEventType::LastPrompt => false,
    ChatEventType::Mode => false,
    ChatEventType::Observation => false,
    ChatEventType::PermissionMode => false,
    ChatEventType::PrLink => false,
    ChatEventType::QueueOperation => false,
    ChatEventType::Session => false,
    ChatEventType::Thought => false,
    ChatEventType::ToolProgress => false,
    ChatEventType::Untyped => false,
    // The task fold's dispatch counts an unnamed type, so each record counts once in its pass.
    ChatEventType::Unnamed(_) => false,
  }
}

/// The hash of a task spec's serialized form. A delegation whose request id names an existing child compares it with
/// the child's stored spec.
pub fn task_spec_hash(task: &TaskSpec) -> StoreResult<String> {
  let serialized =
    serde_json::to_string(task).map_err(|error| StoreError::new(error.to_string()))?;
  Ok(sha256_hex(&serialized))
}

fn caller_actor(caller: &TaskCaller) -> &'static str {
  match caller {
    TaskCaller::Operator => ACTOR_USER,
    TaskCaller::System => ACTOR_SYSTEM,
    TaskCaller::Agent { .. } => ACTOR_AGENT,
  }
}

fn set_registered_slot_values(
  slots: &[MetadataSlot],
  meta: &mut SessionMetadata,
  values: Map<String, Value>,
) -> StoreResult<()> {
  for (name, value) in values {
    let matches = slots
      .iter()
      .filter(|slot| slot.on == MetadataFile::Session)
      .flat_map(|slot| slot.fields.iter())
      .filter(|field| field.name == name)
      .count();
    if matches == 0 {
      return Err(StoreError::new(format!("no owner registered the key {name:?}")));
    }
    if matches > 1 {
      return Err(StoreError::new(format!(
        "metadata slot key {name:?} is registered more than once"
      )));
    }
    meta.set_extra(name, value);
  }
  Ok(())
}

fn default_task_name(task: &TaskSpec, profile: TaskProfile) -> Option<String> {
  let lines: Vec<&str> = task.goal.lines().filter(|line| !line.trim().is_empty()).collect();
  let content = lines.iter().copied().find(|line| !is_markdown_heading(line));
  let selected = content.or_else(|| lines.first().copied().map(strip_heading))?;
  let selected = selected.trim();
  if selected.is_empty() {
    return Some(format!("New {} task", profile.as_str()));
  }
  Some(selected.chars().take(80).collect())
}

/// The heading rule: up to three leading whitespace characters, one to six marks, then whitespace or the line's end.
/// Rust's regex `\s` is Unicode-aware, so a non-ASCII whitespace character counts too.
static MARKDOWN_HEADING: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"^\s{0,3}#{1,6}(\s|$)").expect("the markdown heading pattern compiles")
});

fn is_markdown_heading(line: &str) -> bool {
  MARKDOWN_HEADING.is_match(line)
}

fn strip_heading(line: &str) -> &str {
  let trimmed = line.trim_start();
  trimmed.trim_start_matches('#').trim_start()
}

fn count_session_dirs(sessions_dir: &Path) -> StoreResult<i64> {
  let mut count = 0;
  for entry in fs::read_dir(sessions_dir).map_err(|error| path_error(sessions_dir, error))? {
    let entry = entry.map_err(|error| path_error(sessions_dir, error))?;
    // Path::is_dir follows symlinks. DirEntry::file_type would not.
    if !is_staging_name(&entry.file_name().to_string_lossy()) && entry.path().is_dir() {
      count += 1;
    }
  }
  Ok(count)
}

/// The prefix and suffix of an unpublished create's staging directory, `.task-{task_id}-{pid}-{uuid}.tmp`.
const STAGING_PREFIX: &str = ".task-";
const STAGING_SUFFIX: &str = ".tmp";

/// A new task node whose synced creation fact waits in a staging directory. Publishing renames the directory into
/// place; dropping an unpublished value removes it.
pub struct StagedTaskNode {
  temp_dir: PathBuf,
  event_id: String,
}

impl Drop for StagedTaskNode {
  fn drop(&mut self) {
    // A published node's staging directory is gone already.
    let _ = fs::remove_dir_all(&self.temp_dir);
  }
}

fn created_task_id(request: &CreateTask) -> String {
  request.session_id.clone().unwrap_or_else(|| {
    control_events::stable_task_id(request.task_parent_id.as_deref(), &request.request_id)
  })
}

/// The unpublished create's staging directory name.
pub fn staging_dir_name(task_id: &str) -> String {
  format!(
    "{STAGING_PREFIX}{}-{}-{}{STAGING_SUFFIX}",
    task_id,
    std::process::id(),
    Uuid::new_v4().simple()
  )
}

/// Whether `name` is an unpublished create's staging directory, which a listing of the sessions directory skips.
pub fn is_staging_name(name: &str) -> bool {
  name.starts_with(STAGING_PREFIX) && name.ends_with(STAGING_SUFFIX)
}

#[cfg(test)]
#[path = "task_tree_tests.rs"]
pub(crate) mod tests;

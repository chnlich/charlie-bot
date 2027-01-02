use std::any::{Any, TypeId};
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::fs::{self, File};
use std::future::Future;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock, Weak};
use std::time::Instant;

use charliebot_core::config::CharlieBotConfig;
use charliebot_core::fsutil;
use charliebot_core::metadata_slot::{METADATA_FILE_NAME, MetadataFile, MetadataSlot};
use charliebot_state_db::{FileMark, StateDb};
use serde_json::{Map, Value};
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::aggregator::MessageAggregator;
use crate::append_sync::AppendSyncs;
use crate::boot_proof::BootLifecyclePass;
use crate::chat_event_type::ChatEventType;
use crate::control::ControlLock;
use crate::event_cache_ledger::EventCacheLedger;
use crate::event_state::EventReadCaches;
use crate::event_types::SharedChatEvent;
use crate::held_inputs::HeldInputs;
use crate::held_run_lists::HeldRunLists;
use crate::hold_timing::FactsMutex;
use crate::hooks::{EventRenderers, RuntimeEventHooks};
use crate::layout;
use crate::listing_corpus_state::{
  CachedMetadata, ListingCorpus, METADATA_CACHE_TTL, settled_signature, stat_signature,
};
use crate::lock::lock;
use crate::lock_order::KeyedLocks;
use crate::mention_names_memo::MentionNamesMemo;
use crate::metadata::{
  HAS_UNREAD, MetadataReadError, RoundRating, SESSION_DECLARED_FIELDS, SessionMetadata,
  SessionStatus, THREAD_DECLARED_FIELDS, UtcDateTime,
};
use crate::newest_backends::NewestBackends;
use crate::run_facts::RunFactsMemo;
use crate::run_record::RunRecord;
use crate::scan_flight::ScanFlights;
use crate::scan_memo::ScanMemo;
use crate::session_records_gen::SessionRecordsGen;
use crate::state_notes::StateLive;
use crate::state_owed::{DocKey, Owed};
use crate::streaming::StreamingManager;
#[cfg(test)]
use crate::task_tree_state::IdentityHook;
use crate::task_tree_state::{
  ArtifactSessions, CachedActivity, CachedNodeFacts, CachedNodeState, CachedRunFactsAt,
  CachedTaskStateTail, CachedTreePage, LinkedPagesMemo, SealedPromptChanges, TreeIndexSlot,
};
use crate::tree_index_flight_state::TreeIndexFlight;
use crate::tree_index_patch_state::incremental_tree_index_on;
use crate::tree_page_locks::TreePageLocks;
use crate::unbuilt_checkpoint_log::UnbuiltCheckpointLog;
use crate::unsettled_runs::UnsettledRuns;
#[cfg(any(test, feature = "write-faults"))]
use crate::write_fault_types::WriteFaults;
use crate::{ControlGuard, StoreError, StoreResult};

/// Backend lifecycle owner for the account label held by a session.
pub trait AccountLabelKeeper: Send + Sync {
  /// Record a label on the metadata fields this lifecycle owns.
  fn record_account_label(
    &self,
    meta: &mut SessionMetadata,
    label: Option<&str>,
  ) -> StoreResult<bool>;
  /// Read the label back from its owning fields.
  fn account_label(&self, meta: &SessionMetadata) -> Option<String>;
}

/// Reconcile resume-anchor fields against the on-disk metadata before ordinary saves.
pub trait AnchorFieldReconciler: Send + Sync {
  /// Restore protected anchor values from `disk` onto `attempted`.
  fn reconcile(&self, disk: &SessionMetadata, attempted: &mut SessionMetadata) -> StoreResult<()>;
}

/// Runtime sequence contributions used by session listings.
pub trait SequenceListingFields: Send + Sync {
  /// Whether a sequence controller owns this session.
  fn owns_session(&self, meta: &SessionMetadata) -> bool;
  /// Return the derived sequence fields for the requested ids.
  fn listing_fields(
    &self,
    session_ids: &[String],
    now: UtcDateTime,
  ) -> StoreResult<HashMap<String, Map<String, Value>>>;
  /// The ids the controllers bind, or `None` when a controller reads every id a listing holds.
  ///
  /// A listing asks only about these ids instead of building one id string per listed session. The answer must name
  /// every id [`listing_fields`](Self::listing_fields) would return a field for. `None` keeps the full listing.
  fn bound_listing_ids(&self) -> Option<Vec<String>> {
    None
  }
  /// Return the derived sequence fields of a listing's rows, each controller's bound set and fields read from one pass.
  ///
  /// A controller that loads a snapshot for both answers reads it once here, where the default reads the bound ids
  /// and then asks for their fields.
  fn listing_fields_for_rows(
    &self,
    rows: &[Arc<SessionMetadata>],
    now: UtcDateTime,
  ) -> StoreResult<HashMap<String, Map<String, Value>>> {
    let ids = match self.bound_listing_ids() {
      Some(ids) => ids,
      None => rows.iter().map(|row| row.id.clone()).collect(),
    };
    self.listing_fields(&ids, now)
  }
  /// Return sequence subtree roots over a metadata snapshot, borrowing the memoized rows.
  fn sequence_subtree_roots(
    &self,
    metas: &[Arc<SessionMetadata>],
  ) -> StoreResult<HashMap<String, String>>;
  /// Return view subtree roots over a metadata snapshot, borrowing the memoized rows.
  fn view_subtree_roots(
    &self,
    metas: &[Arc<SessionMetadata>],
  ) -> StoreResult<HashMap<String, HashMap<String, String>>>;
}

/// The sequence binding archive callback for one task-tree node.
pub trait SequenceArchiveHook: Send + Sync {
  /// Run the registered binding's archive duty when it exists.
  fn on_archive<'a>(&'a self, session_id: &'a str) -> StoreHookFuture<'a, ()>;
}

/// Rebind sequence-owned state when an elone replaces a node.
pub trait SequenceBindingMover: Send + Sync {
  /// Move bindings from `source_session_id` to `new_session_id`.
  fn move_bindings<'a>(
    &'a self,
    source_session_id: &'a str,
    new_session_id: &'a str,
  ) -> StoreHookFuture<'a, bool>;
}

/// A future returned by a store hook.
pub type StoreHookFuture<'a, T> = Pin<Box<dyn Future<Output = StoreResult<T>> + Send + 'a>>;

/// Required runtime hooks. Missing implementations fail store construction.
#[derive(Default)]
pub struct StoreHooks {
  /// The backend lifecycle that owns account labels.
  pub account_labels: Option<Arc<dyn AccountLabelKeeper>>,
  /// Backend lifecycle anchor reconciliation.
  pub anchor_reconciler: Option<Arc<dyn AnchorFieldReconciler>>,
  /// Sequence-controller listing contributions.
  pub sequence_listing: Option<Arc<dyn SequenceListingFields>>,
  /// Feature event renderers and runtime-state callbacks.
  pub runtime_events: Option<Arc<dyn RuntimeEventHooks>>,
  /// Sequence-binding archive callback.
  pub sequence_archive: Option<Arc<dyn SequenceArchiveHook>>,
  /// Sequence-binding elone rebind callback.
  pub sequence_binding_mover: Option<Arc<dyn SequenceBindingMover>>,
}

/// One status corpus in newest-first order, kept while the corpus it sorted still holds.
pub(crate) struct CachedSortedListing {
  /// The immutable corpus the sorted rows came from.
  pub(crate) snapshot: Arc<Vec<Arc<SessionMetadata>>>,
  /// The corpus rows in newest-first order.
  pub(crate) rows: Arc<Vec<Arc<SessionMetadata>>>,
}

pub(crate) struct CachedSubtreeRoots {
  /// The memoized metadata corpus the maps were built from. A different corpus rebuilds them.
  pub(crate) metadata_snapshot: Arc<Vec<Arc<SessionMetadata>>>,
  pub(crate) sequence: Arc<HashMap<String, String>>,
  pub(crate) views: Arc<HashMap<String, HashMap<String, String>>>,
}

#[cfg(test)]
pub(crate) type MetadataStatHook = Arc<dyn Fn(&Path) + Send + Sync>;

pub(crate) struct CachedChatEvents {
  pub(crate) generation: u64,
  pub(crate) identity: Arc<()>,
  /// The parsed live events in stored form: no `event_index` stamp, so fact folds share these payloads with the
  /// history readers. `indices[i]` is the global event index of `events[i]`.
  pub(crate) events: Arc<Vec<SharedChatEvent>>,
  /// Each cached event's global event index, parallel to `events`: the archive offset plus the event's physical
  /// line in the live log. A blank or malformed line takes an index and yields no event, so the two vecs differ
  /// in length from the log's line count but never from each other.
  pub(crate) indices: Arc<Vec<usize>>,
  /// The global event index the next appended line takes: the archive offset plus the live log's
  /// physical line count.
  pub(crate) next_event_index: usize,
}

#[cfg(any(test, feature = "test-hooks"))]
type WarmLockHook = Arc<dyn Fn(&Store) + Send + Sync>;

/// Work done on node histories since the store opened, read through [`Store::history_work`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct HistoryWork {
  /// Live-log reads from disk, each a cache miss.
  pub file_reads: u64,
  /// Bytes of those reads: each log's length when its read opened it.
  pub file_read_bytes: u64,
  /// Folds that start from a node's first event.
  pub full_folds: u64,
  /// Events folded, counting each event once for every fold that covers it.
  pub folded_events: u64,
  /// Parsed events deep-cloned into owned history vectors.
  pub owned_event_clones: u64,
  /// Calls that load an archived-plus-live history view.
  pub event_history_views: u64,
  /// Full node-state folds, distinct from the suffix extensions and memo hits.
  pub node_state_full_folds: u64,
  /// Events visited by node-state folds and suffix extensions.
  pub node_state_folded_events: u64,
  /// Run event-log bytes parsed for the worker transcript rebuilds.
  pub run_event_bytes_read: u64,
  /// Stored events parsed by a bounded walk of a session's history: `stored_walk` parses each line that names its
  /// needle, and the id lookup (`chat_events_by_ids_sync`) counts each event it returns for a requested id.
  pub stored_events_parsed: u64,
  /// Fact checkpoint files parsed for a node-state or run-facts read.
  pub checkpoint_parses: u64,
}

#[derive(Default)]
pub(crate) struct HistoryWorkCounters {
  pub(crate) file_reads: AtomicU64,
  pub(crate) file_read_bytes: AtomicU64,
  pub(crate) full_folds: AtomicU64,
  pub(crate) folded_events: AtomicU64,
  pub(crate) owned_event_clones: AtomicU64,
  pub(crate) event_history_views: AtomicU64,
  pub(crate) node_state_full_folds: AtomicU64,
  pub(crate) node_state_folded_events: AtomicU64,
  pub(crate) run_event_bytes_read: AtomicU64,
  pub(crate) stored_events_parsed: AtomicU64,
  pub(crate) checkpoint_parses: AtomicU64,
}

/// One status filter's listing and the listings revision it was assembled at.
pub(crate) struct CachedListing {
  pub(crate) revision: u64,
  pub(crate) generation: u64,
  pub(crate) rows: Arc<Vec<Arc<SessionMetadata>>>,
}

/// Per-session aggregator state.
pub(crate) struct SessionEventState {
  pub(crate) aggregators: StdMutex<HashMap<String, Arc<Mutex<MessageAggregator>>>>,
  /// The live events that each session's last aggregator build had fed when it published.
  pub(crate) build_fed_events: StdMutex<HashMap<String, usize>>,
  pub(crate) init_locks: StdMutex<HashMap<String, Arc<Mutex<()>>>>,
  pub(crate) event_locks: StdMutex<HashMap<String, Arc<Mutex<()>>>>,
  pub(crate) epochs: StdMutex<HashMap<String, u64>>,
}

impl Default for SessionEventState {
  fn default() -> Self {
    Self {
      aggregators: StdMutex::new(HashMap::new()),
      build_fed_events: StdMutex::new(HashMap::new()),
      init_locks: StdMutex::new(HashMap::new()),
      event_locks: StdMutex::new(HashMap::new()),
      epochs: StdMutex::new(HashMap::new()),
    }
  }
}

#[derive(Default)]
struct ThinkingMaps {
  busy_since: HashMap<String, UtcDateTime>,
  run_busy: HashMap<String, String>,
  run_backends: HashMap<String, String>,
  live_runs: HashMap<String, RunRecord>,
}

/// In-memory busy intervals and worker display backends.
#[derive(Default)]
pub(crate) struct ThinkingState {
  maps: StdMutex<ThinkingMaps>,
}

impl Store {
  /// Open a busy interval, keeping the earlier start when the session is already busy.
  pub fn mark_busy(
    &self,
    session_id: &str,
    since: UtcDateTime,
  ) -> StoreResult<(UtcDateTime, bool)> {
    Ok(self.mark_busy_inner(session_id, since))
  }

  fn mark_busy_inner(&self, session_id: &str, since: UtcDateTime) -> (UtcDateTime, bool) {
    let mut maps = self.thinking_state.maps.lock().expect("thinking state mutex is not poisoned");
    let result = match maps.busy_since.get(session_id) {
      Some(existing) => (*existing, false),
      None => {
        maps.busy_since.insert(session_id.to_string(), since);
        (since, true)
      }
    };
    drop(maps);
    if result.1 {
      self.runtime_hooks.mark_sidebar_dirty(session_id);
    }
    result
  }

  /// Clear a busy interval when one is present.
  pub fn clear_busy(&self, session_id: &str) {
    let removed = self
      .thinking_state
      .maps
      .lock()
      .expect("thinking state mutex is not poisoned")
      .busy_since
      .remove(session_id);
    if removed.is_some() {
      self.runtime_hooks.mark_sidebar_dirty(session_id);
    }
  }

  /// Return the current busy interval start.
  pub fn busy_since(&self, session_id: &str) -> Option<UtcDateTime> {
    self
      .thinking_state
      .maps
      .lock()
      .expect("thinking state mutex is not poisoned")
      .busy_since
      .get(session_id)
      .copied()
  }

  /// Open the busy interval owned by one worker run.
  pub fn mark_run_busy(&self, session_id: &str, run_id: &str, since: UtcDateTime) {
    self
      .thinking_state
      .maps
      .lock()
      .expect("thinking state mutex is not poisoned")
      .run_busy
      .insert(session_id.to_string(), run_id.to_string());
    self.mark_busy_inner(session_id, since);
  }

  /// Clear a worker busy interval only when the run id owns it.
  pub fn clear_run_busy(&self, session_id: &str, run_id: &str) {
    let cleared = {
      let mut maps = self.thinking_state.maps.lock().expect("thinking state mutex is not poisoned");
      if maps.run_busy.get(session_id).map(String::as_str) != Some(run_id) {
        false
      } else {
        maps.run_busy.remove(session_id);
        maps.busy_since.remove(session_id).is_some()
      }
    };
    if cleared {
      self.runtime_hooks.mark_sidebar_dirty(session_id);
    }
  }

  /// Keep the session's newest launched or re-attached run, whose inputs no log row names until it ends.
  pub fn note_live_run(&self, session_id: &str, run: &RunRecord) {
    let mut maps = self.thinking_state.maps.lock().expect("thinking state mutex is not poisoned");
    maps.live_runs.insert(session_id.to_string(), run.clone());
  }

  pub(crate) fn live_run(&self, session_id: &str) -> Option<RunRecord> {
    let maps = self.thinking_state.maps.lock().expect("thinking state mutex is not poisoned");
    maps.live_runs.get(session_id).cloned()
  }

  /// Record the newest worker run backend for display.
  pub fn note_run_backend(&self, session_id: &str, backend: &str) {
    if backend.is_empty() {
      return;
    }
    let previous = self
      .thinking_state
      .maps
      .lock()
      .expect("thinking state mutex is not poisoned")
      .run_backends
      .insert(session_id.to_string(), backend.to_string());
    // A run backend is a sidebar row input, and a sidebar memo proves its inputs hold from the derived generation.
    // A backend that changes bumps that generation, so a row never serves the text of an older backend.
    if previous.as_deref() != Some(backend) {
      self.runtime_hooks.mark_sidebar_dirty(session_id);
    }
  }

  /// Return the newest worker run backend known for display.
  pub fn run_backend(&self, session_id: &str) -> Option<String> {
    self
      .thinking_state
      .maps
      .lock()
      .expect("thinking state mutex is not poisoned")
      .run_backends
      .get(session_id)
      .cloned()
  }
}

pub(crate) type SessionSlots = HashMap<(String, TypeId), Arc<dyn Any + Send + Sync>>;

/// Session metadata and event-log persistence for one configured CharlieBot home.
pub struct Store {
  pub(crate) cfg: CharlieBotConfig,
  new_session_backend: StdMutex<Option<String>>,
  /// The open sessions directory that anchors each history-identity read to a shorter path walk.
  sessions_dir: OnceLock<Arc<File>>,
  pub(crate) slots: Vec<MetadataSlot>,
  pub(crate) account_labels: Arc<dyn AccountLabelKeeper>,
  pub(crate) anchor_reconciler: Arc<dyn AnchorFieldReconciler>,
  pub(crate) sequence_listing: Arc<dyn SequenceListingFields>,
  pub(crate) runtime_hooks: Arc<dyn RuntimeEventHooks>,
  pub(crate) event_renderers: EventRenderers,
  pub(crate) sequence_archive: Arc<dyn SequenceArchiveHook>,
  pub(crate) sequence_binding_mover: Arc<dyn SequenceBindingMover>,
  pub(crate) metadata_cache: StdMutex<HashMap<String, CachedMetadata>>,
  /// Moves on every metadata write and every eviction of a cache entry, as `_listings_revision` does.
  pub(crate) listings_revision: AtomicU64,
  /// Identifies each status-filtered metadata corpus refresh for search memo invalidation.
  pub(crate) next_listing_generation: AtomicU64,
  /// The last listing assembled for each status filter (see [`Store::load_session_metas`]).
  pub(crate) listings_memo: StdMutex<HashMap<Option<SessionStatus>, CachedListing>>,
  /// The newest-first order of each status filter's last corpus.
  pub(crate) sorted_listings: StdMutex<HashMap<Option<SessionStatus>, CachedSortedListing>>,
  /// The session list's in-memory corpus and its disk check.
  pub(crate) listing_corpus: ListingCorpus,
  #[cfg(test)]
  pub(crate) directory_scans: AtomicU64,
  pub(crate) subtree_roots_cache: StdMutex<Option<CachedSubtreeRoots>>,
  pub(crate) metadata_locks: StdMutex<HashMap<String, Arc<Mutex<()>>>>,
  pub(crate) run_locks: KeyedLocks,
  pub(crate) place_locks: KeyedLocks,
  pub(crate) held_inputs: Arc<HeldInputs>,
  pub(crate) mention_names_memo: StdMutex<MentionNamesMemo>,
  /// The kept typed history scans ([`crate::scan_memo`]).
  pub(crate) scan_memo: ScanMemo,
  pub(crate) events_cache: StdMutex<HashMap<String, Arc<StdMutex<Option<CachedChatEvents>>>>>,
  /// The sessions whose parsed logs `events_cache` holds, for the bound's least-recently-used eviction.
  pub(crate) event_cache_ledger: Arc<StdMutex<EventCacheLedger>>,
  /// The bound that tests set in place of the constant; zero means the constant.
  #[cfg(test)]
  pub(crate) event_cache_test_bound: std::sync::atomic::AtomicUsize,
  pub(crate) node_facts_cache: FactsMutex<HashMap<String, CachedNodeFacts>>,
  /// Each searched session's linked page paths ([`Store::linked_pages`]), and nothing else of its facts.
  pub(crate) linked_pages_memo: StdMutex<HashMap<String, LinkedPagesMemo>>,
  /// The sessions whose artifact pages the page search lists, and the one walk of the sessions directory that fills
  /// it ([`crate::page_links`]).
  pub(crate) artifact_sessions: Arc<StdMutex<ArtifactSessions>>,
  /// Serializes that walk; a caller that arrives while it runs waits for it here.
  pub(crate) artifact_walk: Arc<StdMutex<()>>,
  pub(crate) run_facts_memo: FactsMutex<RunFactsMemo>,
  pub(crate) event_read_caches: StdMutex<EventReadCaches>,
  pub(crate) node_state_cache: FactsMutex<HashMap<String, CachedNodeState>>,
  pub(crate) task_state_tail_cache: FactsMutex<HashMap<String, CachedTaskStateTail>>,
  pub(crate) task_state_tail_reads: AtomicU64,
  /// The boot pass's lifecycle verdicts; `None` outside a pass.
  pub(crate) boot_lifecycle: StdMutex<Option<BootLifecyclePass>>,
  /// The activity memo: each node's verdict keyed by the node's run-record generation and history identity.
  pub(crate) activity_cache: StdMutex<HashMap<String, CachedActivity>>,
  /// Each session's run-record generation, the key of its activity verdict.
  pub(crate) session_records_gen: SessionRecordsGen,
  /// The outcomes memo: each node's run facts keyed by the history identity they were folded from.
  pub(crate) run_facts_by_session: FactsMutex<HashMap<String, CachedRunFactsAt>>,
  /// Each boot-scanned node's newest live `prompt_changed` fact of each scope, keyed by the log identity scanned.
  pub(crate) sealed_prompt_changes: FactsMutex<HashMap<String, SealedPromptChanges>>,
  /// Chat-history walks that read a node's facts from its files without caching them.
  pub(crate) history_fact_walks: AtomicU64,
  /// Archive files that those walks opened and read backward.
  pub(crate) history_fact_walk_archives: AtomicU64,
  /// Archive bytes that those walks examined.
  pub(crate) history_fact_walk_archive_bytes: AtomicU64,
  /// Live-log bytes those walks examined. A walk maps a large log, so no read counter of the process sees them.
  #[cfg(test)]
  pub(crate) history_fact_walk_live_bytes: AtomicU64,
  pub(crate) run_record_reads: AtomicU64,
  /// The sessions whose run-record metadata was read while the control lock was held.
  #[cfg(any(test, feature = "test-hooks"))]
  pub(crate) control_lock_run_read_sessions: StdMutex<Vec<String>>,
  pub(crate) held_run_lists: HeldRunLists,
  pub(crate) newest_backends: NewestBackends,
  /// The log bytes [`Store::load_window_facts_sync`] has walked.
  pub(crate) window_read_bytes: AtomicU64,
  /// What features keep per session in memory ([`Store::session_slot`]).
  pub(crate) session_slots: StdMutex<SessionSlots>,
  pub(crate) unsettled_runs: UnsettledRuns,
  pub(crate) foreign_sessions: StdMutex<BTreeSet<String>>,
  /// The foreign runs this process has skipped, as (session, run) pairs, so each is logged once (`skip_foreign_run`).
  pub(crate) foreign_runs: StdMutex<BTreeSet<(String, String)>>,
  pub(crate) task_tree_activity_calls: AtomicU64,
  /// One tree page row computation runs at a time per parent.
  pub(crate) tree_page_locks: TreePageLocks,
  pub(crate) tree_rows_lock_acquisitions: AtomicU64,
  pub(crate) history_work: HistoryWorkCounters,
  /// Reads of a node's history, each a call that hands out the live event list, cached or not.
  #[cfg(test)]
  pub(crate) history_reads: AtomicU64,
  /// Each session's load lock ([`crate::live_load`]).
  pub(crate) load_locks: StdMutex<HashMap<String, Arc<StdMutex<()>>>>,
  pub(crate) next_events_cache_generation: AtomicU64,
  /// The next version a node-state memo entry takes when its state changes.
  pub(crate) next_node_state_version: AtomicU64,
  #[cfg(test)]
  pub(crate) metadata_stat_hook: StdMutex<Option<MetadataStatHook>>,
  #[cfg(any(test, feature = "test-hooks"))]
  pub(crate) event_read_hook: StdMutex<Option<Arc<dyn Fn() + Send + Sync>>>,
  /// Runs after each acquisition of [`Store::lock_with_warm_state`], before its check of the facts.
  #[cfg(any(test, feature = "test-hooks"))]
  pub(crate) warm_lock_hook: StdMutex<Option<WarmLockHook>>,
  /// Runs once between the fold of a run-facts read and its read of the fold's memo.
  #[cfg(test)]
  pub(crate) facts_reread_hook: StdMutex<Option<fn(&Store)>>,
  #[cfg(test)]
  pub(crate) identity_hook: StdMutex<Option<IdentityHook>>,
  #[cfg(test)]
  pub(crate) tree_rows_hook: StdMutex<Option<Arc<dyn Fn() + Send + Sync>>>,
  #[cfg(test)]
  pub(crate) tree_index_metadata_reads: AtomicU64,
  pub(crate) control: ControlLock,
  /// The deferred data syncs of appended log lines.
  pub(crate) append_syncs: Arc<AppendSyncs>,
  /// The [`AppendSyncs::failures`] count whose rollbacks the caches already dropped.
  pub(crate) sync_failures_applied: StdMutex<u64>,
  pub(crate) records_generation: AtomicU64,
  /// Counts the live-history changes this store knows: every append and rewrite it writes, and every change a caller
  /// announces by clearing the parsed-events cache. The task-tree page memo stamps itself with this count, so a repeat
  /// request whose stamp still holds serves its rows without a path walk per row.
  pub(crate) history_changes: AtomicU64,
  pub(crate) control_event_ids: StdMutex<Option<VecDeque<String>>>,
  pub(crate) session_events: SessionEventState,
  pub(crate) streaming_manager: StreamingManager,
  pub(crate) thinking_state: ThinkingState,
  pub(crate) task_tree_index: StdMutex<TreeIndexSlot>,
  /// Whether a single-session mutation patches the cached index, as the switch set when the store opened.
  pub(crate) incremental_tree_index: bool,
  /// One lock for each session's recycle, so two recycles of a session never stage from the same log.
  pub(crate) recycle_locks: StdMutex<HashMap<String, Arc<Mutex<()>>>>,
  pub(crate) task_tree_index_builds: AtomicU64,
  /// The identity the next task-tree index build takes, so a reader can tell two builds apart.
  pub(crate) next_tree_index_build_id: AtomicU64,
  /// The v1 session count of the last error an index build logged.
  pub(crate) reported_v1_sessions: AtomicUsize,
  pub(crate) task_tree_generation: AtomicU64,
  /// The store's own handle, set once by [`Store::enable_background_refresh`]. While it is set, a read
  /// that finds the task-tree index past its TTL or the list's disk check due serves what memory holds and does the
  /// disk work on a background thread.
  pub(crate) self_handle: OnceLock<Weak<Store>>,
  /// The single-flight coordinator of the index's cold build, shared by foreground reads and background refreshes.
  pub(crate) tree_index_flight: Arc<TreeIndexFlight>,
  /// The live-log fact scans in flight, by session. A reader of a log that a scan is reading joins that scan.
  pub(crate) scan_flights: ScanFlights,
  /// The sessions whose fact checkpoint could not be built, each logged once.
  pub(crate) unbuilt_checkpoints: UnbuiltCheckpointLog,
  /// Set by [`Store::stop_checkpoint_writes`]; a scan then writes no checkpoint.
  pub(crate) checkpoint_writes_stopped: AtomicBool,
  /// Whether a by-type history read takes its events from the fact checkpoint ([`crate::checkpoint_typed`]).
  pub(crate) use_checkpoint_typed_reads: bool,
  /// Whether a long run listing reads its records on several threads ([`crate::parallel_run_scan`]).
  pub(crate) use_parallel_run_scan: bool,
  /// Whether an append whose event no one reads skips the log's line count ([`crate::unindexed_append`]).
  pub(crate) use_unindexed_appends: bool,
  /// The live state writer's notes, its fault record and the rebuild report ([`crate::state_live`]).
  pub(crate) state_live: Arc<StateLive>,
  /// The shared `state.sqlite3` write handle, opened on first use by the import or a live write.
  pub(crate) state_db_slot: StdMutex<Option<Arc<StateDb>>>,
  /// The slot's handle again, for the write funnels to queue jobs on. The open holds the slot's lock across its
  /// disk work; nothing holds this one across any, so a writer waits here for another writer's queueing at most.
  pub(crate) state_queue: Arc<StdMutex<Option<Arc<StateDb>>>>,
  /// Whether the database decides, and the settle steps of what it owes ([`crate::state_owed`]).
  pub(crate) owed: Arc<Owed>,
  /// The sessions a live write touched, so the import's finish check exempts them from its loss count.
  pub(crate) state_live_written: Arc<StdMutex<BTreeSet<String>>>,
  /// The last tree page computed, kept while the index build, the run-record generation and every history it read
  /// still hold.
  pub(crate) tree_page_memo: StdMutex<Option<CachedTreePage>>,
  #[cfg(any(test, feature = "write-faults"))]
  pub(crate) write_faults: Arc<WriteFaults>,
}

impl Store {
  /// Build a store after package registration has supplied slots and every required hook.
  pub fn new(
    cfg: CharlieBotConfig,
    slots: Vec<MetadataSlot>,
    hooks: StoreHooks,
  ) -> StoreResult<Self> {
    let account_labels = hooks
      .account_labels
      .ok_or_else(|| StoreError::new("store requires an account label keeper"))?;
    let anchor_reconciler = hooks
      .anchor_reconciler
      .ok_or_else(|| StoreError::new("store requires an anchor field reconciler"))?;
    let sequence_listing = hooks
      .sequence_listing
      .ok_or_else(|| StoreError::new("store requires sequence listing fields"))?;
    let runtime_hooks =
      hooks.runtime_events.ok_or_else(|| StoreError::new("store requires runtime event hooks"))?;
    let mut event_renderers = HashMap::new();
    for (event_type, renderer) in runtime_hooks.event_renderers()? {
      if ChatEventType::of(Some(event_type.as_str())).is_builtin() {
        return Err(StoreError::new(format!(
          "event type {event_type:?} already has a built-in renderer"
        )));
      }
      if event_renderers.insert(event_type.clone(), renderer).is_some() {
        return Err(StoreError::new(format!("event type {event_type:?} already has a renderer")));
      }
    }
    let sequence_archive = hooks
      .sequence_archive
      .ok_or_else(|| StoreError::new("store requires sequence archive hooks"))?;
    let sequence_binding_mover = hooks
      .sequence_binding_mover
      .ok_or_else(|| StoreError::new("store requires sequence binding mover"))?;
    validate_slots(&slots)?;
    let new_session_backend = cfg.backends.new_session_backend();
    let store_id = Uuid::new_v4();
    let state_live = Arc::new(StateLive::new(&cfg.charliebot_home));
    let state_queue = Arc::new(StdMutex::new(None));
    let owed = Owed::new(Arc::clone(&state_queue), Arc::clone(&state_live));
    let append_syncs =
      Arc::new(AppendSyncs::new(Arc::clone(&state_live), Arc::<Owed>::clone(&owed)));
    let control = ControlLock::new(store_id, Arc::clone(&append_syncs));
    let store = Self {
      cfg,
      new_session_backend: StdMutex::new(new_session_backend),
      sessions_dir: OnceLock::new(),
      slots,
      account_labels,
      anchor_reconciler,
      sequence_listing,
      event_renderers: EventRenderers {
        by_type: event_renderers,
        hooks: Arc::clone(&runtime_hooks),
      },
      runtime_hooks,
      sequence_archive,
      sequence_binding_mover,
      metadata_cache: StdMutex::new(HashMap::new()),
      listings_revision: AtomicU64::new(0),
      next_listing_generation: AtomicU64::new(1),
      listings_memo: StdMutex::new(HashMap::new()),
      sorted_listings: StdMutex::new(HashMap::new()),
      listing_corpus: ListingCorpus::default(),
      #[cfg(test)]
      directory_scans: AtomicU64::new(0),
      subtree_roots_cache: StdMutex::new(None),
      metadata_locks: StdMutex::new(HashMap::new()),
      run_locks: KeyedLocks::default(),
      place_locks: KeyedLocks::default(),
      held_inputs: Arc::default(),
      mention_names_memo: StdMutex::default(),
      events_cache: StdMutex::new(HashMap::new()),
      scan_memo: Default::default(),
      event_cache_ledger: Arc::new(StdMutex::new(EventCacheLedger::default())),
      #[cfg(test)]
      event_cache_test_bound: std::sync::atomic::AtomicUsize::new(0),
      node_facts_cache: FactsMutex::new(HashMap::new(), control.hold_steps()),
      linked_pages_memo: StdMutex::new(HashMap::new()),
      artifact_sessions: Arc::default(),
      artifact_walk: Arc::default(),
      run_facts_memo: FactsMutex::new(RunFactsMemo::default(), control.hold_steps()),
      event_read_caches: StdMutex::new(EventReadCaches::default()),
      node_state_cache: FactsMutex::new(HashMap::new(), control.hold_steps()),
      task_state_tail_cache: FactsMutex::new(HashMap::new(), control.hold_steps()),
      task_state_tail_reads: AtomicU64::new(0),
      boot_lifecycle: StdMutex::new(None),
      activity_cache: StdMutex::new(HashMap::new()),
      session_records_gen: SessionRecordsGen::default(),
      run_facts_by_session: FactsMutex::new(HashMap::new(), control.hold_steps()),
      sealed_prompt_changes: FactsMutex::new(HashMap::new(), control.hold_steps()),
      history_fact_walks: AtomicU64::new(0),
      history_fact_walk_archives: AtomicU64::new(0),
      history_fact_walk_archive_bytes: AtomicU64::new(0),
      #[cfg(test)]
      history_fact_walk_live_bytes: AtomicU64::new(0),
      run_record_reads: AtomicU64::new(0),
      #[cfg(any(test, feature = "test-hooks"))]
      control_lock_run_read_sessions: StdMutex::new(Vec::new()),
      held_run_lists: Default::default(),
      newest_backends: Default::default(),
      window_read_bytes: AtomicU64::new(0),
      session_slots: Default::default(),
      unsettled_runs: Default::default(),
      foreign_sessions: Default::default(),
      foreign_runs: Default::default(),
      task_tree_activity_calls: AtomicU64::new(0),
      tree_page_locks: TreePageLocks::default(),
      tree_rows_lock_acquisitions: AtomicU64::new(0),
      history_work: HistoryWorkCounters::default(),
      #[cfg(test)]
      history_reads: AtomicU64::new(0),
      load_locks: StdMutex::default(),
      next_events_cache_generation: AtomicU64::new(1),
      next_node_state_version: AtomicU64::new(1),
      #[cfg(test)]
      metadata_stat_hook: StdMutex::new(None),
      #[cfg(any(test, feature = "test-hooks"))]
      event_read_hook: StdMutex::new(None),
      #[cfg(any(test, feature = "test-hooks"))]
      warm_lock_hook: StdMutex::new(None),
      #[cfg(test)]
      facts_reread_hook: StdMutex::new(None),
      #[cfg(test)]
      identity_hook: StdMutex::new(None),
      #[cfg(test)]
      tree_rows_hook: StdMutex::new(None),
      #[cfg(test)]
      tree_index_metadata_reads: AtomicU64::new(0),
      control,
      append_syncs,
      sync_failures_applied: StdMutex::new(0),
      records_generation: AtomicU64::new(0),
      history_changes: AtomicU64::new(0),
      control_event_ids: StdMutex::new(None),
      session_events: SessionEventState::default(),
      streaming_manager: StreamingManager::new(),
      thinking_state: ThinkingState::default(),
      task_tree_index: StdMutex::new(TreeIndexSlot::default()),
      incremental_tree_index: incremental_tree_index_on(),
      recycle_locks: StdMutex::default(),
      task_tree_index_builds: AtomicU64::new(0),
      next_tree_index_build_id: AtomicU64::new(0),
      reported_v1_sessions: AtomicUsize::new(0),
      task_tree_generation: AtomicU64::new(0),
      self_handle: OnceLock::new(),
      tree_index_flight: Arc::new(TreeIndexFlight::new()),
      scan_flights: ScanFlights::default(),
      unbuilt_checkpoints: UnbuiltCheckpointLog::default(),
      checkpoint_writes_stopped: AtomicBool::new(false),
      use_checkpoint_typed_reads: true,
      use_parallel_run_scan: true,
      use_unindexed_appends: true,
      state_live,
      state_db_slot: StdMutex::new(None),
      state_queue,
      owed,
      state_live_written: Arc::new(StdMutex::new(BTreeSet::new())),
      tree_page_memo: StdMutex::new(None),
      #[cfg(any(test, feature = "write-faults"))]
      write_faults: Arc::default(),
    };
    #[cfg(any(test, feature = "write-faults"))]
    store.append_syncs.set_faults(Arc::clone(&store.write_faults));
    Ok(store)
  }

  /// The mark a document's job carries, or `None` when the write leaves a note instead.
  pub(crate) fn file_mark_for_job(&self, path: &Path) -> Option<FileMark> {
    match FileMark::of(path) {
      Ok(Some(mark)) => Some(mark),
      _ => self.owed.enabled().then(|| FileMark::due(0, 0)),
    }
  }

  /// The session directory for `session_id`.
  pub fn session_dir(&self, session_id: &str) -> PathBuf {
    self.cfg.sessions_dir().join(session_id)
  }

  /// The open sessions directory, or None while no sessions directory exists.
  ///
  /// The handle is opened once and held for the store's life. A read through it resolves the current
  /// directory entry, so a replaced history file still reads its new inode.
  pub(crate) fn sessions_dir_handle(&self) -> StoreResult<Option<Arc<File>>> {
    if let Some(handle) = self.sessions_dir.get() {
      return Ok(Some(Arc::clone(handle)));
    }
    let dir = self.cfg.sessions_dir();
    let handle = match File::open(&dir) {
      Ok(handle) => handle,
      Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
      Err(error) => return Err(crate::path_error(&dir, error)),
    };
    Ok(Some(Arc::clone(self.sessions_dir.get_or_init(|| Arc::new(handle)))))
  }

  /// The typed configuration this store was built from.
  pub fn config(&self) -> &CharlieBotConfig {
    &self.cfg
  }

  /// Refreshes the default backend used when a new task node does not name one.
  pub fn refresh_new_session_backend(&self, backend: Option<String>) {
    *self.new_session_backend.lock().expect("new-session backend mutex is not poisoned") = backend;
  }

  pub(crate) fn new_session_backend(&self) -> Option<String> {
    self.new_session_backend.lock().expect("new-session backend mutex is not poisoned").clone()
  }

  pub(crate) fn next_events_cache_generation(&self) -> u64 {
    self.next_events_cache_generation.fetch_add(1, Ordering::Relaxed)
  }

  /// The session's cache entry. Every access goes through here, so each one counts as a use for the bound's LRU order.
  pub(crate) fn events_cache_entry(
    &self,
    session_id: &str,
  ) -> Arc<StdMutex<Option<CachedChatEvents>>> {
    // A cached answer names no path, so the entry counts as a touch of the log.
    self.chat_events_path(session_id);
    self.drop_caches_after_sync_failure();
    let entry = {
      let mut cache = self.events_cache.lock().expect("event cache mutex is not poisoned");
      Arc::clone(
        cache.entry(session_id.to_string()).or_insert_with(|| Arc::new(StdMutex::new(None))),
      )
    };
    lock(&self.event_cache_ledger, "event cache ledger mutex").touch(session_id);
    entry
  }

  /// The metadata file for `session_id`.
  pub fn metadata_path(&self, session_id: &str) -> PathBuf {
    layout::metadata_path(&self.session_dir(session_id))
  }

  /// Serialize one session with every registered field's model default.
  pub fn session_metadata_value(&self, metadata: &SessionMetadata) -> Value {
    metadata.to_response_value(&self.slots)
  }

  /// Return cached session metadata, revalidating expired active entries by `(mtime_ns, size)`.
  pub async fn get_session(&self, session_id: &str) -> StoreResult<Option<SessionMetadata>> {
    if let Some(meta) = self.fresh_cached_meta(session_id)? {
      return Ok(Some(meta.as_ref().clone()));
    }
    let path = self.metadata_path(session_id);
    let signature = settled_signature(&path);
    let meta = self.read_metadata_path(&path)?;
    let mut cache = self.metadata_cache.lock().expect("metadata cache mutex is not poisoned");
    if let Some(entry) = cache.get(session_id) {
      return Ok(Some(entry.value.as_ref().clone()));
    }
    let Some(meta) = meta else { return Ok(None) };
    let meta = Arc::new(meta);
    cache.insert(
      session_id.to_string(),
      CachedMetadata {
        value: Arc::clone(&meta),
        at: Instant::now(),
        signature,
        identity: Arc::new(()),
      },
    );
    Ok(Some(meta.as_ref().clone()))
  }

  /// Read `metadata.json` from disk without consulting or populating the cache.
  pub fn read_metadata_fresh(&self, session_id: &str) -> StoreResult<Option<SessionMetadata>> {
    self.read_metadata_path(&self.metadata_path(session_id))
  }

  /// Return cached metadata when fresh, reading and populating the cache only on a miss.
  ///
  /// The cache hands out its own allocation, so a caller that reads many rows in one request shares each row's metadata
  /// instead of deep-cloning it. The status poll reads every painted row on each rebuild, and cloning a session's
  /// metadata map per row was a fifth of that route's CPU. The metadata behind the pointer never moves. A cache entry
  /// is replaced with a new allocation, never written in place. So an `Arc` a caller holds keeps the content it read.
  pub fn get_session_cached_or_read_sync(
    &self,
    session_id: &str,
  ) -> StoreResult<Option<Arc<SessionMetadata>>> {
    if let Some(meta) = self.fresh_cached_meta(session_id)? {
      return Ok(Some(meta));
    }
    let path = self.metadata_path(session_id);
    let signature = settled_signature(&path);
    let meta = self.read_metadata_path(&path)?;
    let mut cache = self.metadata_cache.lock().expect("metadata cache mutex is not poisoned");
    if let Some(entry) = cache.get(session_id) {
      return Ok(Some(Arc::clone(&entry.value)));
    }
    let Some(meta) = meta else { return Ok(None) };
    let meta = Arc::new(meta);
    cache.insert(
      session_id.to_string(),
      CachedMetadata {
        value: Arc::clone(&meta),
        at: Instant::now(),
        signature,
        identity: Arc::new(()),
      },
    );
    Ok(Some(meta))
  }

  /// Return the directory where the live event log is stored.
  pub fn chat_events_path(&self, session_id: &str) -> PathBuf {
    let path = layout::chat_events_path(&self.session_dir(session_id));
    crate::read_set::note(&path);
    path
  }

  /// The startup-only fact checkpoint of the session's history ([`crate::fact_checkpoint`]).
  pub fn fact_checkpoint_path(&self, session_id: &str) -> PathBuf {
    layout::fact_checkpoint_path(&self.session_dir(session_id))
  }

  /// Path to a legacy thread's metadata file.
  pub fn thread_metadata_path(&self, session_id: &str, thread_id: &str) -> PathBuf {
    layout::threads_dir(&self.session_dir(session_id)).join(thread_id).join(METADATA_FILE_NAME)
  }

  /// Invalidate cached metadata and listing snapshots after an external write or deletion.
  pub fn invalidate_cache(&self, session_id: &str) {
    self.invalidate_metadata_cache_entry(session_id);
  }

  /// Forget the session's cached metadata and activity after an external write or a deletion. The new generation makes
  /// any verdict still being derived for the session stale when it is stored.
  pub(crate) fn invalidate_metadata_cache_entry(&self, session_id: &str) {
    self.write_listing_entry(session_id, true, |cache| {
      cache.remove(session_id);
    });
    self.held_run_lists.drop_list(session_id, || self.session_records_gen.bump(session_id));
    self.newest_backends.forget(session_id);
    self.activity_cache.lock().expect("activity cache mutex is not poisoned").remove(session_id);
  }

  pub(crate) fn fresh_cached_meta(
    &self,
    session_id: &str,
  ) -> StoreResult<Option<Arc<SessionMetadata>>> {
    let (identity, signature) = {
      let cache = self.metadata_cache.lock().expect("metadata cache mutex is not poisoned");
      let Some(entry) = cache.get(session_id) else { return Ok(None) };
      if entry.value.status == SessionStatus::Archived || entry.at.elapsed() < METADATA_CACHE_TTL {
        return Ok(Some(Arc::clone(&entry.value)));
      }
      (Arc::clone(&entry.identity), entry.signature)
    };
    let path = self.metadata_path(session_id);
    #[cfg(test)]
    self.run_metadata_stat_hook(&path);
    let current_signature = stat_signature(&path);
    let mut cache = self.metadata_cache.lock().expect("metadata cache mutex is not poisoned");
    let Some(current) = cache.get_mut(session_id) else { return Ok(None) };
    if !Arc::ptr_eq(&current.identity, &identity) {
      return Ok(Some(Arc::clone(&current.value)));
    }
    if signature.is_some() && current_signature == signature {
      current.at = Instant::now();
      return Ok(Some(Arc::clone(&current.value)));
    }
    cache.remove(session_id);
    // The file moved without a write through this store: the next listing walks again instead of serving the rows
    // this eviction proved stale.
    self.listings_revision.fetch_add(1, Ordering::AcqRel);
    Ok(None)
  }

  #[cfg(test)]
  pub(crate) fn run_metadata_stat_hook(&self, path: &Path) {
    let hook =
      self.metadata_stat_hook.lock().expect("metadata stat hook mutex is not poisoned").clone();
    if let Some(hook) = hook {
      hook(path);
    }
  }

  pub(crate) fn fresh_cached_metas_until(
    &self,
    should_stop: &mut impl FnMut() -> bool,
  ) -> StoreResult<Option<HashMap<String, Arc<SessionMetadata>>>> {
    if should_stop() {
      return Ok(None);
    }
    let ids: Vec<String> = self
      .metadata_cache
      .lock()
      .expect("metadata cache mutex is not poisoned")
      .keys()
      .cloned()
      .collect();
    let mut fresh = HashMap::new();
    for id in ids {
      if should_stop() {
        return Ok(None);
      }
      if let Some(meta) = self.fresh_cached_meta(&id)? {
        fresh.insert(id, meta);
      }
    }
    if should_stop() {
      return Ok(None);
    }
    Ok(Some(fresh))
  }

  pub(crate) fn read_metadata_path(&self, path: &Path) -> StoreResult<Option<SessionMetadata>> {
    match crate::metadata::read_session_metadata(path) {
      Ok(Some(meta)) => Ok(Some(meta)),
      Ok(None) => Ok(None),
      Err(MetadataReadError::Io(error)) => Err(crate::path_error(path, error)),
      Err(MetadataReadError::Json(error)) => Err(StoreError::new(error)),
    }
  }

  pub(crate) async fn mutate_fresh<F>(
    &self,
    session_id: &str,
    anchor_write: bool,
    always_write: bool,
    mutate: F,
  ) -> StoreResult<Option<SessionMetadata>>
  where
    F: FnOnce(&mut SessionMetadata) -> StoreResult<bool>,
  {
    let _guard = self.lock_for(session_id).await;
    self.mutate_fresh_locked(session_id, anchor_write, always_write, mutate)
  }

  /// [`Store::mutate_fresh`] for a caller that already holds the session's metadata lock.
  pub(crate) fn mutate_fresh_locked<F>(
    &self,
    session_id: &str,
    anchor_write: bool,
    always_write: bool,
    mutate: F,
  ) -> StoreResult<Option<SessionMetadata>>
  where
    F: FnOnce(&mut SessionMetadata) -> StoreResult<bool>,
  {
    let Some(mut meta) = self.read_metadata_fresh(session_id)? else { return Ok(None) };
    let changed = mutate(&mut meta)?;
    if changed || always_write {
      self.save_metadata_locked(&mut meta, anchor_write)?;
    }
    self.read_metadata_fresh(session_id)
  }

  pub(crate) fn save_metadata_locked(
    &self,
    meta: &mut SessionMetadata,
    anchor_write: bool,
  ) -> StoreResult<()> {
    if !anchor_write && let Some(disk) = self.read_metadata_fresh(&meta.id)? {
      self.anchor_reconciler.reconcile(&disk, meta)?;
    }
    let path = self.metadata_path(&meta.id);
    let parent = path.parent().expect("metadata file path has a parent");
    fs::create_dir_all(parent).map_err(|error| crate::path_error(parent, error))?;
    let serialized = meta.to_json_string(&self.slots, true);
    let observer = self.owed.doc_observer(DocKey::Meta(meta.id.clone()));
    fsutil::atomic_write_text_observed(&path, &serialized, observer)
      .map_err(|error| crate::path_error(&path, error))?;
    let parsed =
      Arc::new(SessionMetadata::from_json(&serialized, Some(&path.display().to_string()))?);
    // The metadata job queues under the caller's lock, before it is freed; a mark the file cannot
    // give keeps the note.
    // While the database decides, the job owes the document and needs no mark of the file.
    if let Some(mark) = self.file_mark_for_job(&path) {
      self.queue_state_meta(&meta.id, serialized.clone(), mark);
    } else {
      self.note_state_session(&meta.id);
    }
    let signature = settled_signature(&path);
    self.write_listing_entry(&meta.id, true, |cache| {
      cache.insert(
        meta.id.clone(),
        CachedMetadata { value: parsed, at: Instant::now(), signature, identity: Arc::new(()) },
      );
    });
    crate::sidebar_state::mark_sidebar_dirty(&meta.id);
    Ok(())
  }

  /// Persist the native session id and return the value read back from disk.
  pub async fn persist_cc_session_id(
    &self,
    session_id: &str,
    cc_session_id: &str,
    native_backend: Option<&str>,
  ) -> StoreResult<Option<String>> {
    self
      .persist_cc_session_id_at(session_id, cc_session_id, native_backend, UtcDateTime::now())
      .await
  }

  /// Persist the native session id with an explicit clock value for deterministic replay.
  pub async fn persist_cc_session_id_at(
    &self,
    session_id: &str,
    cc_session_id: &str,
    native_backend: Option<&str>,
    now: UtcDateTime,
  ) -> StoreResult<Option<String>> {
    let saved = self
      .mutate_fresh(session_id, true, true, |meta| {
        if meta.cc_session_id.as_deref() != Some(cc_session_id) {
          meta.cc_session_id = Some(cc_session_id.to_string());
          meta.cc_session_started_at = Some(now);
        }
        if let Some(backend) = native_backend {
          meta.native_backend = Some(backend.to_string());
        }
        Ok(true)
      })
      .await?;
    Ok(saved.and_then(|meta| meta.cc_session_id))
  }

  /// Persist the backend that produced the native conversation.
  pub async fn persist_native_backend(
    &self,
    session_id: &str,
    native_backend: &str,
  ) -> StoreResult<Option<String>> {
    let saved = self
      .mutate_fresh(session_id, true, false, |meta| {
        if meta.native_backend.as_deref() == Some(native_backend) {
          return Ok(false);
        }
        meta.native_backend = Some(native_backend.to_string());
        Ok(true)
      })
      .await?;
    Ok(saved.and_then(|meta| meta.native_backend))
  }

  /// Persist provenance for the held native conversation.
  pub async fn persist_native_anchor_provenance(
    &self,
    session_id: &str,
    prompt_hash: &str,
    native_backend: &str,
    model: Option<&str>,
  ) -> StoreResult<()> {
    let _guard = self.lock_for(session_id).await;
    self.persist_native_anchor_provenance_locked(session_id, prompt_hash, native_backend, model)
  }

  /// [`Store::persist_native_anchor_provenance`] for a caller that holds the session's metadata lock.
  pub(crate) fn persist_native_anchor_provenance_locked(
    &self,
    session_id: &str,
    prompt_hash: &str,
    native_backend: &str,
    model: Option<&str>,
  ) -> StoreResult<()> {
    self.mutate_fresh_locked(session_id, true, true, |meta| {
      meta.native_prompt_hash = Some(prompt_hash.to_string());
      meta.native_backend = Some(native_backend.to_string());
      meta.native_model = model.map(str::to_string);
      Ok(true)
    })?;
    Ok(())
  }

  /// Clear the held conversation id and its start timestamp.
  pub async fn clear_cc_session_anchor(&self, session_id: &str) -> StoreResult<()> {
    let _guard = self.lock_for(session_id).await;
    self.clear_cc_session_anchor_locked(session_id)
  }

  /// [`Store::clear_cc_session_anchor`] for a caller that holds the session's metadata lock.
  pub(crate) fn clear_cc_session_anchor_locked(&self, session_id: &str) -> StoreResult<()> {
    self.mutate_fresh_locked(session_id, true, true, |meta| {
      meta.cc_session_id = None;
      meta.cc_session_started_at = None;
      Ok(true)
    })?;
    Ok(())
  }

  /// Persist an account label through its registered lifecycle and read it back.
  pub async fn persist_account_label(
    &self,
    session_id: &str,
    label: &str,
  ) -> StoreResult<Option<String>> {
    let saved = self
      .mutate_fresh(session_id, true, false, |meta| {
        self.account_labels.record_account_label(meta, Some(label))
      })
      .await?;
    Ok(saved.and_then(|meta| self.account_labels.account_label(&meta)))
  }

  /// Set `updated_at`, without saving a cached metadata object; a time earlier than the stored one writes nothing. The
  /// comparison runs under the session's metadata lock, so concurrent callers cannot move it back.
  pub async fn update_thinking_state(
    &self,
    session_id: &str,
    updated_at: UtcDateTime,
  ) -> StoreResult<()> {
    self
      .mutate_fresh(session_id, false, false, |meta| {
        let not_earlier = updated_at >= meta.updated_at;
        if not_earlier {
          meta.updated_at = updated_at;
        }
        Ok(not_earlier)
      })
      .await?
      .ok_or_else(|| StoreError::task_not_found(session_id))?;
    Ok(())
  }

  /// Change one registered slot's fields and read the metadata back from disk.
  pub async fn update_slot_fields(
    &self,
    session_id: &str,
    owner: &str,
    values: Map<String, Value>,
  ) -> StoreResult<Option<SessionMetadata>> {
    self.update_slot_fields_fresh(session_id, owner, values, None).await
  }

  /// Change one registered slot's fields and activity timestamp in one fresh metadata write.
  pub async fn update_slot_fields_at(
    &self,
    session_id: &str,
    owner: &str,
    values: Map<String, Value>,
    updated_at: UtcDateTime,
  ) -> StoreResult<Option<SessionMetadata>> {
    self.update_slot_fields_fresh(session_id, owner, values, Some(updated_at)).await
  }

  /// Change one registered slot's fields under the tree-wide control lock and session lock.
  pub async fn update_slot_fields_locked(
    &self,
    guard: &ControlGuard,
    session_id: &str,
    owner: &str,
    values: Map<String, Value>,
  ) -> StoreResult<Option<SessionMetadata>> {
    self.require_control_guard(guard)?;
    self.update_slot_fields_fresh(session_id, owner, values, None).await
  }

  /// Merge `values` into one entry of a registered slot field that holds an object keyed by name. The entry for `key`
  /// is created on its first write, and the field's other entries keep their values.
  pub async fn update_slot_entry_fields(
    &self,
    session_id: &str,
    owner: &str,
    field: &str,
    key: &str,
    values: Map<String, Value>,
  ) -> StoreResult<Option<SessionMetadata>> {
    if values.is_empty() {
      return Err(StoreError::new("update_slot_entry_fields requires at least one field"));
    }
    let slot = self
      .slots
      .iter()
      .find(|slot| slot.owner == owner && slot.on == MetadataFile::Session)
      .ok_or_else(|| StoreError::new(format!("{owner:?} registered no session metadata fields")))?;
    if !slot.fields.iter().any(|registered| registered.name == field) {
      return Err(StoreError::new(format!("{owner:?} has no field {field:?}")));
    }
    let key = key.to_string();
    self
      .mutate_fresh(session_id, false, true, move |meta| {
        // A registered field starts at its default, null, which is the empty map.
        let slot_value = meta.extra.entry(field.to_string()).or_insert(Value::Null);
        if slot_value.is_null() {
          *slot_value = Value::Object(Map::new());
        }
        let entries = slot_value
          .as_object_mut()
          .ok_or_else(|| StoreError::new(format!("{field:?} is not an object")))?;
        let entry = entries.entry(key).or_insert_with(|| Value::Object(Map::new()));
        let entry = entry
          .as_object_mut()
          .ok_or_else(|| StoreError::new(format!("{field:?} entry is not an object")))?;
        entry.extend(values);
        Ok(true)
      })
      .await
  }

  async fn update_slot_fields_fresh(
    &self,
    session_id: &str,
    owner: &str,
    values: Map<String, Value>,
    updated_at: Option<UtcDateTime>,
  ) -> StoreResult<Option<SessionMetadata>> {
    if values.is_empty() {
      return Err(StoreError::new("update_slot_fields requires at least one field"));
    }
    let slot = self
      .slots
      .iter()
      .find(|slot| slot.owner == owner && slot.on == MetadataFile::Session)
      .ok_or_else(|| StoreError::new(format!("{owner:?} registered no session metadata fields")))?;
    for key in values.keys() {
      if !slot.fields.iter().any(|field| field.name == key) {
        return Err(StoreError::new(format!("{owner:?} has no field {key:?}")));
      }
    }
    self
      .mutate_fresh(session_id, false, true, move |meta| {
        for (key, value) in values {
          meta.set_extra(key, value);
        }
        if let Some(updated_at) = updated_at {
          meta.updated_at = updated_at;
        }
        Ok(true)
      })
      .await
  }

  /// Rename a session and update its activity timestamp.
  pub async fn rename_session(
    &self,
    session_id: &str,
    name: &str,
  ) -> StoreResult<Option<SessionMetadata>> {
    self.rename_session_at(session_id, name, UtcDateTime::now()).await
  }

  /// Rename a session with an explicit activity timestamp for deterministic replay.
  pub async fn rename_session_at(
    &self,
    session_id: &str,
    name: &str,
    updated_at: UtcDateTime,
  ) -> StoreResult<Option<SessionMetadata>> {
    self
      .update_field(
        session_id,
        |meta| {
          meta.name = name.to_string();
          Ok(())
        },
        updated_at,
      )
      .await
  }

  /// Assign the session to a group and update its activity timestamp.
  pub async fn set_group(
    &self,
    session_id: &str,
    group: Option<&str>,
  ) -> StoreResult<Option<SessionMetadata>> {
    let meta = self.set_group_at(session_id, group, UtcDateTime::now()).await?;
    if meta.is_some() {
      tracing::info!(session_id, group = ?group, "session_group_set");
    }
    Ok(meta)
  }

  /// Set a group with an explicit activity timestamp for deterministic replay.
  pub async fn set_group_at(
    &self,
    session_id: &str,
    group: Option<&str>,
    updated_at: UtcDateTime,
  ) -> StoreResult<Option<SessionMetadata>> {
    self
      .update_field(
        session_id,
        |meta| {
          meta.group = group.map(str::to_string);
          Ok(())
        },
        updated_at,
      )
      .await
  }

  /// Star a session and update its activity timestamp.
  pub async fn star_session(&self, session_id: &str) -> StoreResult<Option<SessionMetadata>> {
    let meta = self
      .update_field(
        session_id,
        |meta| {
          meta.starred = true;
          Ok(())
        },
        UtcDateTime::now(),
      )
      .await?;
    if meta.is_some() {
      tracing::info!(session_id, "session_starred");
    }
    Ok(meta)
  }

  /// Remove a session star and update its activity timestamp.
  pub async fn unstar_session(&self, session_id: &str) -> StoreResult<Option<SessionMetadata>> {
    let meta = self
      .update_field(
        session_id,
        |meta| {
          meta.starred = false;
          Ok(())
        },
        UtcDateTime::now(),
      )
      .await?;
    if meta.is_some() {
      tracing::info!(session_id, "session_unstarred");
    }
    Ok(meta)
  }

  /// Set or clear one round's rating and update the session's activity timestamp.
  pub async fn rate_round(
    &self,
    session_id: &str,
    round_id: &str,
    rating: Option<RoundRating>,
  ) -> StoreResult<Option<SessionMetadata>> {
    let meta = self
      .update_field(
        session_id,
        |meta| {
          meta.round_ratings.set(round_id.to_string(), rating);
          Ok(())
        },
        UtcDateTime::now(),
      )
      .await?;
    if meta.is_some() {
      let rating_name = rating.map(RoundRating::as_str);
      tracing::info!(session_id, round_id, rating = ?rating_name, "round_rated");
    }
    Ok(meta)
  }

  /// Rename one group across all matching sessions.
  pub async fn rename_group(&self, old_name: &str, new_name: &str) -> StoreResult<usize> {
    let count = self.rewrite_group(old_name, Some(new_name), None).await?;
    if count > 0 {
      tracing::info!(old_name, new_name, count, "group_renamed");
    }
    Ok(count)
  }

  /// Clear one group from every matching session.
  pub async fn delete_group(&self, group: &str) -> StoreResult<usize> {
    let count = self.rewrite_group(group, None, None).await?;
    if count > 0 {
      tracing::info!(group, count, "group_deleted");
    }
    Ok(count)
  }

  /// Rename the group, or clear it when `new_name` is None. `updated_at` fixes the activity timestamp for a
  /// deterministic replay; None stamps the current time.
  pub async fn rewrite_group(
    &self,
    old_name: &str,
    new_name: Option<&str>,
    updated_at: Option<UtcDateTime>,
  ) -> StoreResult<usize> {
    let sessions = self.load_session_metas(None)?;
    let mut count = 0;
    for snapshot in sessions {
      if snapshot.group.as_deref() != Some(old_name) {
        continue;
      }
      let _guard = self.lock_for(&snapshot.id).await;
      let Some(mut fresh) = self.read_metadata_fresh(&snapshot.id)? else { continue };
      if fresh.group.as_deref() != Some(old_name) {
        continue;
      }
      fresh.group = new_name.map(str::to_string);
      fresh.updated_at = updated_at.unwrap_or_else(UtcDateTime::now);
      self.save_metadata_locked(&mut fresh, false)?;
      count += 1;
    }
    Ok(count)
  }

  /// Remove a session directory and its empty cgroup, then clear its runtime state.
  pub async fn delete_session_permanently(&self, session_id: &str) -> StoreResult<bool> {
    let _guard = self.lock_for(session_id).await;
    let session_dir = self.session_dir(session_id);
    if !session_dir.exists() {
      return Ok(false);
    }
    let remove_dir = session_dir.clone();
    let walk = Arc::clone(&self.artifact_walk);
    let index = Arc::clone(&self.artifact_sessions);
    let id = session_id.to_owned();
    let removal = tokio::task::spawn_blocking(move || {
      fs::remove_dir_all(&remove_dir)?;
      // A walk that saw the directory must publish its result before we remove the id.
      let _walk = lock(&walk, "artifact walk mutex");
      lock(&index, "artifact sessions mutex").sessions.remove(id.as_str());
      Ok::<(), std::io::Error>(())
    })
    .await;
    // A removal that stops partway has still changed the run records, so the barrier runs before its error returns.
    self.held_run_lists.drop_list(session_id, || self.session_records_gen.bump(session_id));
    self.newest_backends.forget(session_id);
    self.note_state_session(session_id);
    removal
      .map_err(|error| crate::path_error(&session_dir, error))?
      .map_err(|error| crate::path_error(&session_dir, error))?;
    let base_dir = charliebot_core::cgroup::session_cgroup_base_dir();
    // The browsers end before the cleanup: it removes only an empty cgroup.
    let sweep_session = session_id.to_string();
    let sweep_base = base_dir.clone();
    let sweep_home = self.cfg.charliebot_home.clone();
    tokio::task::spawn_blocking(move || {
      charliebot_core::cgroup::end_session_browsers(&sweep_base, &sweep_session, &sweep_home)
    })
    .await
    .map_err(|error| {
      StoreError::new(format!("ending the browsers of session {session_id} failed: {error}"))
    })?;
    charliebot_core::cgroup::cleanup_session_cgroup(&base_dir, session_id);
    self.drop_session_runtime_state(session_id);
    self.invalidate_metadata_cache_entry(session_id);
    self.write_listing_entry(session_id, false, |cache| {
      cache.remove(session_id);
    });
    crate::sidebar_state::mark_sidebar_dirty(session_id);
    self.metadata_locks.lock().expect("metadata lock map mutex is not poisoned").remove(session_id);
    tracing::info!(session_id, "session_deleted_permanently");
    Ok(true)
  }

  /// Switch the session's selected backend. A switch is no activity: `updated_at` stays, so the session keeps its
  /// place in the list and in search.
  pub async fn switch_backend(
    &self,
    session_id: &str,
    backend: &str,
  ) -> StoreResult<Option<SessionMetadata>> {
    self
      .mutate_fresh(session_id, false, true, |meta| {
        self.record_run_at_backend_switch(meta)?;
        meta.backend = backend.to_string();
        Ok(true)
      })
      .await
  }

  /// Archive a session without removing its files.
  pub async fn archive_session(&self, session_id: &str) -> StoreResult<Option<SessionMetadata>> {
    self.archive_session_at(session_id, UtcDateTime::now()).await
  }

  /// Archive a session with an explicit activity timestamp for deterministic replay.
  pub async fn archive_session_at(
    &self,
    session_id: &str,
    updated_at: UtcDateTime,
  ) -> StoreResult<Option<SessionMetadata>> {
    let archived = self
      .update_field(
        session_id,
        |meta| {
          meta.status = SessionStatus::Archived;
          Ok(())
        },
        updated_at,
      )
      .await?;
    self.drop_session_slots(session_id);
    Ok(archived)
  }

  /// Restore an archived session.
  pub async fn unarchive_session(&self, session_id: &str) -> StoreResult<Option<SessionMetadata>> {
    self.unarchive_session_at(session_id, UtcDateTime::now()).await
  }

  /// Restore a session with an explicit activity timestamp for deterministic replay.
  pub async fn unarchive_session_at(
    &self,
    session_id: &str,
    updated_at: UtcDateTime,
  ) -> StoreResult<Option<SessionMetadata>> {
    self
      .update_field(
        session_id,
        |meta| {
          meta.status = SessionStatus::Active;
          Ok(())
        },
        updated_at,
      )
      .await
  }

  /// Mark a session unread without changing its activity timestamp, and notify the sidebar only when the flag flips.
  pub async fn mark_unread(&self, session_id: &str) -> StoreResult<Option<SessionMetadata>> {
    let meta = {
      let _guard = self.lock_for(session_id).await;
      let Some(mut meta) = self.read_metadata_fresh(session_id)? else { return Ok(None) };
      if meta.has_unread {
        return Ok(Some(meta));
      }
      meta.has_unread = true;
      self.save_metadata_locked(&mut meta, false)?;
      self.invalidate_tree_index_session(session_id);
      self.read_metadata_fresh(session_id)?
    };
    let Some(meta) = meta else { return Ok(None) };
    let mut fields = Map::new();
    fields.insert(HAS_UNREAD.to_string(), Value::Bool(true));
    self
      .broadcast_sidebar(session_id, charliebot_core::event_types::UNREAD_CHANGED, fields)
      .await?;
    Ok(Some(meta))
  }

  /// Acquire the process-wide, non-reentrant task-tree control lock. Every session shares it, so a holder that reads a
  /// long history holds every session's writes for that read.
  #[track_caller]
  pub fn control_lock(&self) -> impl Future<Output = ControlGuard> + Send + use<> {
    self.control.lock()
  }

  /// [`Store::control_lock`] ahead of every queued ordinary caller, for the write a user's send waits on.
  #[track_caller]
  pub fn control_lock_for_user(&self) -> impl Future<Output = ControlGuard> + Send + use<> {
    self.control.lock_for_user()
  }

  /// The source position that holds the control lock now, which a caller about to wait for the lock logs.
  pub fn control_lock_holder(&self) -> Option<String> {
    self.control.holder()
  }

  /// Check that `guard` proves ownership of this store's control lock.
  pub(crate) fn require_control_guard(&self, guard: &ControlGuard) -> StoreResult<()> {
    self.control.validate(guard).map_err(StoreError::new)
  }

  async fn update_field<F>(
    &self,
    session_id: &str,
    mutate: F,
    updated_at: UtcDateTime,
  ) -> StoreResult<Option<SessionMetadata>>
  where
    F: FnOnce(&mut SessionMetadata) -> StoreResult<()>,
  {
    self
      .mutate_fresh(session_id, false, true, |meta| {
        mutate(meta)?;
        meta.updated_at = updated_at;
        Ok(true)
      })
      .await
  }
}

fn validate_slots(slots: &[MetadataSlot]) -> StoreResult<()> {
  let mut owners = Vec::new();
  let mut names = Vec::new();
  for slot in slots {
    if owners.contains(&(slot.owner, slot.on)) {
      return Err(StoreError::new(format!(
        "metadata owner {:?} is already registered for {:?}",
        slot.owner, slot.on
      )));
    }
    owners.push((slot.owner, slot.on));
    let declared: &[&str] = match slot.on {
      MetadataFile::Session => SESSION_DECLARED_FIELDS,
      MetadataFile::Thread => THREAD_DECLARED_FIELDS,
    };
    if let Some(after) = slot.after
      && !declared.contains(&after)
    {
      return Err(StoreError::new(format!(
        "{after:?} is not a declared {:?} metadata field",
        slot.on
      )));
    }
    for field in &slot.fields {
      if declared.contains(&field.name) || names.contains(&(slot.on, field.name)) {
        return Err(StoreError::new(format!(
          "metadata slot field {:?} collides with another field",
          field.name
        )));
      }
      names.push((slot.on, field.name));
    }
  }
  Ok(())
}

#[cfg(test)]
#[path = "test_support.rs"]
pub(crate) mod test_support;

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;

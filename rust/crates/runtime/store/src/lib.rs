//! The single writer for session metadata and chat event logs.

pub mod aggregator;
mod aggregator_hold;
mod append_sync;
mod archive_cursor;
mod archive_range;
mod archive_recycle;
mod archive_tail;
mod archive_write;
mod arrival_role;
mod backend_switch;
mod boot_lifecycle;
pub mod boot_proof;
mod chat_event_type;
pub mod chat_events;
mod chat_history_append;
mod checkpoint_extend;
pub mod checkpoint_refresh;
#[cfg(test)]
mod checkpoint_refresh_tests;
mod checkpoint_typed;
pub mod checkpoint_versions;
#[cfg(test)]
mod checkpoint_versions_tests;
mod checkpoint_write;
mod commit_count;
pub mod compact;
mod control;
pub mod control_events;
mod covered_facts;
#[cfg(test)]
mod covered_facts_tests;
mod cron_binding;
pub mod cron_ids;
pub mod devin_store;
mod dialog_projection;
pub mod draft_origin;
mod error;
mod event_cache;
mod event_cache_ledger;
#[cfg(test)]
mod event_cache_tests;
mod event_origin;
mod event_state;
mod event_text;
mod event_types;
mod events;
mod events_indexed;
mod events_lines;
mod fact_checkpoint;
#[cfg(test)]
mod fact_fixture_tests;
pub mod fact_prewarm;
#[cfg(test)]
mod fact_prewarm_tests;
mod fact_scan;
mod file_scan;
mod first_finish;
pub mod for_you;
mod foreign_runs;
pub mod handed_page;
pub mod held_inputs;
mod held_run_lists;
mod history_change;
mod history_copy;
pub mod history_lookup;
mod history_since;
mod history_spawn;
mod history_version;
mod hold_step;
mod hold_timing;
pub mod holder_counts;
pub mod hooks;
mod input_receipts;
pub mod layout;
mod lifecycle_replay;
pub mod listener_files;
pub mod listener_moved;
pub mod listener_posts;
mod listener_render;
mod listing;
mod listing_corpus;
mod listing_corpus_state;
pub mod live_append;
mod live_load;
mod live_turn;
mod lock;
mod lock_order;
mod log_anchor;
mod log_growth;
mod log_prefix;
pub mod mention_names;
mod mention_names_memo;
pub mod message_events;
mod message_sig;
pub mod message_utils;
pub mod metadata;
mod metadata_lock;
mod model_switch_events;
mod narrowed;
mod ndjson;
mod newest_backends;
mod non_finite_constants;
mod page_links;
mod parallel_run_scan;
mod parallel_scan;
pub mod pending_trigger_sessions;
mod pickups;
pub mod project_brief;
pub mod projection;
mod prompt_change;
mod read_memos;
pub mod read_set;
mod recovery_idle;
mod recycle_repair;
mod recycle_split;
#[cfg(test)]
mod replaced_files_tests;
mod replay_window;
pub mod reply_order;
pub mod request_probe;
pub mod requester_quotes;
mod resumed_facts;
pub mod run_conclusion;
mod run_display_state;
pub mod run_event_scan;
mod run_facts;
pub mod run_identity;
mod run_lock;
pub use run_lock::RECEIVING_SESSION;
pub mod run_logs;
mod run_record;
pub mod run_records;
mod run_stop_target;
mod run_text;
mod run_turn_facts;
mod scan_flight;
#[cfg(test)]
mod scan_flight_tests;
mod scan_memo;
mod scanned_facts;
mod sealed_node_state;
mod session_events;
pub mod session_fork;
pub mod session_history;
pub mod session_lifecycle;
mod session_records_gen;
#[cfg(test)]
mod session_records_gen_tests;
#[cfg(test)]
mod session_take_over_tests;
mod settled_runs;
pub mod sidebar_state;
pub mod sqlite_copy;
mod state_copy;
mod state_jobs;
mod state_live;
#[cfg(test)]
mod state_live_tests;
mod state_messages;
mod state_notes;
mod state_owed;
#[cfg(any(test, feature = "test-hooks"))]
mod state_owed_hooks;
mod state_repair;
#[cfg(test)]
mod state_repair_tests;
mod state_seed;
mod state_sync;
mod status_facts;
mod status_tree;
mod store;
mod stored_walk;
pub mod streaming;
pub mod task_child;
pub mod task_goal;
pub mod task_node_absence;
mod task_reparent;
mod task_state_tail;
mod task_tree;
mod task_tree_create;
mod task_tree_queued;
mod task_tree_state;
mod task_tree_wake;
pub mod test_conditions;
#[cfg(any(test, feature = "test-hooks"))]
pub mod test_doubles;
mod thinking;
mod tool_rows;
mod tree_index_control;
mod tree_index_flight;
mod tree_index_flight_state;
mod tree_index_hold;
mod tree_index_patch;
mod tree_index_patch_state;
mod tree_index_prewarm;
mod tree_index_rebuild_log;
mod tree_index_renew;
mod tree_index_states;
mod tree_page_locks;
pub mod trigger_files;
mod typed_reads;
mod unbuilt_checkpoint_log;
mod undelivered;
#[cfg(test)]
mod undelivered_tests;
mod unindexed_append;
mod unsettled_runs;
pub mod v1_session_conversion;
mod v1_sessions;
mod waiting_clicks;
pub mod waiting_item_id;
mod window_cut;
#[cfg(any(test, feature = "write-faults"))]
mod write_fault_types;
#[cfg(any(test, feature = "write-faults"))]
pub mod write_faults;

pub use aggregator::{MessageAggregator, TOOL_PREVIEW_CHARS};
pub use aggregator_hold::hold_aggregator_builds;
pub use archive_cursor::ArchiveCursor;
/// The state database's file name, for a crate that names it in a message and uses no database.
pub use charliebot_state_db::FILE_NAME as STATE_DB_FILE_NAME;
pub use chat_event_type::{
  NAMED_CHAT_EVENT_TYPES, NAMED_SYSTEM_SUBTYPES, UnnamedPass, is_untyped_session_marker,
};
pub use compact::CompactValue;
pub use control::{ControlGuard, LockWait, LockWaits};
pub use cron_binding::enabled_bound_sessions;
pub use error::{StoreError, StoreResult, path_error};
pub use event_types::FileIdentity;
pub use event_types::event_index_of;
pub use events::{ChatEvent, ChatEventHistory, SharedChatEvent};
pub use events_indexed::thread_history_read_bytes;
pub use held_run_lists::RunListHold;
pub use hooks::{EmptyRuntimeEventHooks, EventRenderer, EventRenderers, RuntimeEventHooks};
pub use input_receipts::{PICKED_UP_AT, RECEIVED_INDEX};
pub use listing::{ArchivedPage, MetadataListing, SharedSubtreeRoots};
pub use lock_order::{PlaceGuard, RunGuard};
pub use log_growth::{LiveLogMark, LiveLogRead};
pub use message_utils::{MessageProvenance, SESSION_NOT_FOUND_DETAIL};
pub use ndjson::encode_line;
pub use projection::MessageProjection;
pub use prompt_change::PromptScope;
pub use replay_window::ReplayWindow;
pub use run_records::{
  RetryRunFields, RunBlocker, RunDisplayState, RunFacts, RunKind, RunOrder, RunOutcome,
  RunOutcomeKind, RunPage, RunRecord, SequenceRef, StopRequest, StopResult,
  launch_withheld_stop_request_id,
};
pub use scan_memo::FactFilter;
pub use scanned_facts::ScannedLiveFacts;
pub use state_copy::StateCopyOutcome;
pub use state_messages::run_holds_inputs;
pub use store::{
  AccountLabelKeeper, AnchorFieldReconciler, HistoryWork, SequenceArchiveHook,
  SequenceBindingMover, SequenceListingFields, Store, StoreHookFuture, StoreHooks,
};
pub use streaming::{
  SIDEBAR_CHANNEL, STREAM_COALESCE_INTERVAL, StreamingManager, Subscription, session_channel,
};
pub use task_reparent::{AGENT_REPARENT_SCOPE_REFUSAL, CALLER_SESSION_ID_FIELD};
pub use task_tree::{
  AGENT_CREATE_SCOPE_REFUSAL, CreateTask, NodeFacts, NodeState, PatchTask, StructuralBlockers,
  TASK_CREATE_REQUEST_ID_REQUIRED, TaskCaller, TaskFacts, TaskState, TaskTreeActivity,
  TaskTreePage, TaskTreeRow, TaskTreeSnapshot, is_staging_name, staging_dir_name, task_spec_hash,
};
pub use task_tree_create::StagedTaskNode;
pub use tree_index_hold::hold_tree_index_age;
pub use waiting_clicks::{ClickRecord, clicked_items};

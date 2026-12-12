//! Manager turns and task execution adapters.

pub mod archive_gate;
pub mod archive_scanner;
pub mod auto_switch;
pub mod autonamer;
mod backend_retry;
mod boot_marker;
pub mod branch_delivery;
pub mod caller_identity;
pub mod cold_read;
pub mod cold_read_answer;
pub mod cold_read_boundaries;
mod cold_read_format;
pub mod cold_read_opening;
pub mod cold_read_optional;
pub mod cold_read_probe;
pub mod cold_read_reread;
pub mod cold_read_shorthand;
pub mod cold_read_trim;
pub mod completion;
pub mod completion_evidence;
pub mod delegate_origin;
mod delegate_replay;
pub mod delivery_mode;
pub mod dispatch;
mod entry;
pub mod execution;
pub mod existing_pr_landing;
pub mod expected_outputs;
pub mod expected_outputs_turn;
pub mod git;
pub mod github_api;
pub mod handoff;
mod initiator_notice;
mod kept_worktree_detach;
pub mod land;
mod land_push;
pub mod land_queue;
pub mod landing_caller;
pub mod landing_worktree;
mod lost_trigger;
pub mod master_queue;
pub mod master_run;
pub mod master_state;
pub mod master_trigger;
pub mod midturn_delivery;
mod native_session;
mod no_work;
pub mod page_read;
pub mod prompts;
pub mod push_guard;
pub mod push_guard_env;
pub mod recovery;
mod recovery_refusal;
mod refused_turn;
mod reopen_catch_up;
mod resume_refusal;
pub mod review;
pub mod review_text;
pub mod routes;
mod run_error;
pub mod run_support;
pub mod session_anchors;
pub mod session_archive;
pub mod session_relay;
pub mod session_turn;
pub mod spawner_backends;
pub mod spawner_prompt;
pub mod ssh_gpu_guard;
pub mod task_input_prompt;
pub mod task_runtime;
pub mod task_sessions;
pub mod text_length;
pub mod tool_line;
pub mod turn_handbacks;
pub mod turn_hooks;
pub mod turn_merge;
pub mod upload;
pub mod verify_trailer;
mod waiting_block;
pub mod web_screenshots;
mod work_branch;
mod work_commits;
mod work_landing;
pub mod worker;
mod worker_blocker;
mod worker_processes;
pub mod worktree_target;

pub use entry::register;

#[cfg(test)]
mod test_fixtures;

/// The fixtures that this crate's integration tests and `charliebot-improve` run against. Off by default; only test
/// dev-dependencies turn the feature on, so a production build carries none of the fake backends or scripts.
#[cfg(feature = "test-fixtures")]
pub mod test_support;

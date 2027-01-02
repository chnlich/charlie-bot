//! Scheduled tasks in `config.d/cron.d`: routes, file loading, scheduling and sequence recovery.

#[macro_use(println)]
extern crate charliebot_core;

mod agent_binding;
mod api;
mod auto_bind;
pub mod backup;
pub mod handler_bindings;
pub use api::TASKS_PATH;
mod boundary;
mod checkout_freshness;
pub mod config;
mod default_manager;
#[cfg(test)]
mod default_manager_tests;
pub use default_manager::default_manager_session_id;
mod earlier_work;
mod entry;
pub use entry::register;
#[cfg(test)]
mod entry_tests;
mod error_chain;
mod fire_log;
mod fire_runs;
mod fire_timing;
#[cfg(test)]
mod handler_scheduler_tests;
mod host_gate;
mod late_scheduler;
mod loader;
pub mod must_schedule;
mod occurrence;
mod pacing;
#[cfg(test)]
mod pacing_tests;
#[cfg(test)]
mod prompt_release_tests;
mod remote_tree_sweep;
mod rounds;
#[cfg(test)]
mod rounds_tests;
mod run_log_compaction;
mod schedule;
mod scheduler;
pub use scheduler::post_to_default_manager;
mod scheduler_service;
pub mod seed;
mod sequence_controller;
#[cfg(test)]
mod sequence_report_wake_tests;
pub mod session_files;
mod session_input;
mod slot_validation;
mod steps;
pub use steps::SEQUENCE_KIND;
mod task_slots;
#[cfg(test)]
mod test_support;
mod trigger_retry;
#[cfg(test)]
mod trigger_retry_tests;
mod turn;
pub mod yaml;

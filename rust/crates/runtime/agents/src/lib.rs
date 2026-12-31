//! Agent process transport, backend implementations, launch planning, and environment setup.

pub mod acp;
pub mod agent_environment;
pub mod backend_pool;
pub mod backend_run;
pub mod backend_types;
pub mod call_resolve;
pub mod cli_base;
pub mod cli_host;
mod entry;
pub mod event_builders;
pub mod fake_probe;
pub mod foreground;
pub mod gh_wrapper;
pub mod hold_release;
pub mod hook_commands;
pub mod launch_loop;
pub mod local_work_guard;
pub mod model_pool;
pub mod one_shot;
pub mod one_shot_dir;
pub mod policy_refusal;
pub mod pool_display;
pub mod pool_recovery;
pub mod provider_refusal;
pub mod quota_ledger;
pub mod runner;
pub mod runs;
pub mod slot_environment;
pub mod slot_failure;
pub mod slot_reservation;
pub mod slot_scoring;
pub mod slot_selector;
mod slot_skip;
pub mod ssh_guard;
pub mod start_gate;
mod stdin_write_error;
pub mod temporary_unavailable;
#[cfg(feature = "test-support")]
pub mod test_final_stdout;
#[cfg(feature = "test-support")]
pub mod test_scripted;
pub mod tool_less_pool;
pub mod transport;
pub mod upstream_refusal;
pub mod usage;
pub mod usage_refresh;

pub use backend_types::build_backend;
pub use entry::register;
pub use one_shot::{agent_one_shot_text, one_shot_text};

//! The typed runtime services of the Rust server, and the hooks every feature and backend crate fills through its
//! `register` function. [`RuntimeServices`] holds the runtime-layer services the features read; [`RuntimeHooks`] holds
//! the registrations the wiring collects before the server starts.
//!
//! The server builds one registry at startup, calling each listed package's `register` in the composition order
//! (`charliebot_wiring`), then shares it read-only. Each hook kind has one typed registration method and one
//! reader. `docs/registry.md` gives the contracts that their signatures do not show.

mod account_provider_registration;
pub mod account_usage;
pub mod acp_update;
pub mod acp_usage;
pub mod auto_reply;
pub mod backend;
pub mod caller;
pub mod caller_identity;
pub mod child_env;
pub mod colleague_gate;
pub mod draft;
pub mod held_run_hooks;
mod held_run_slots;
pub mod hooks;
pub mod host_row;
mod host_row_ledger;
pub mod icons;
pub mod improve_members;
mod inlined_markup;
pub mod late;
pub mod lifespan;
pub mod listener;
pub mod log_vanished;
pub mod lost_turn;
pub mod member_failure;
pub mod memory_hooks;
mod memory_slots;
pub mod midturn_delivery;
mod must_schedule;
pub mod option_model;
pub mod output_keys;
pub mod page_answer;
pub mod page_gate;
pub mod page_genre;
pub mod pages;
pub mod quota_paced;
mod render;
mod render_binding;
pub mod route_claims;
pub mod runtime_services;
pub mod sequence;
pub mod service_names;
pub mod service_task;
pub mod session_news;
pub mod session_path_removal;
pub mod sidebar;
pub mod startup_deferral;
mod startup_stop;
pub mod startup_timing;
mod sudo_request_ledger;
pub mod task_errors;
pub mod taste_hooks;
mod taste_slots;
pub mod templating;
pub mod test_home;
pub mod thread_origin;
pub mod turn;
pub mod usage;
mod watch;
pub mod websocket;
pub mod worktree_removal;

pub use hooks::FeatureContext;
pub use hooks::{AutoReplyStatus, DraftOps, HookError, RuntimeHooks, registration_step};
pub use late::Late;
pub use runtime_services::RuntimeServices;
pub use startup_stop::StartupStop;
pub use websocket::{WebSocketAdmission, WebSocketHandler, WebSocketMatch, WebSocketRequest};

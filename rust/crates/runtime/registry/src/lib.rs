//! The plug-in seam of the Rust server. The [`Registry`] is what every feature and backend crate fills through its
//! `register` function. The seam also carries the lifespan steps of the crash-recovery task, and the typed startup
//! state that steps, services and route handlers share.
//!
//! The server builds one registry at startup, calling each listed package's `register` in the composition order
//! (`charliebot_packages`), then shares it read-only. Each hook kind has one typed registration method and one
//! reader. `docs/registry.md` lists them.

mod account_provider_registration;
pub mod account_usage;
pub mod backend;
pub mod caller;
mod child_env;
pub mod colleague_gate;
pub mod context;
pub mod draft;
pub mod host_row;
mod host_row_ledger;
pub mod icons;
mod inlined_literal;
mod inlined_markup;
mod inlined_script;
mod inlined_style;
pub mod lifespan;
pub mod listener;
pub mod lost_turn;
pub mod member_failure;
pub mod midturn_delivery;
mod must_schedule;
pub mod option_model;
pub mod page_genre;
pub mod pages;
pub mod registry;
mod render_binding;
pub mod route_claims;
pub mod sequence;
pub mod service_names;
mod service_task;
pub mod sidebar;
mod startup_stop;
pub mod startup_timing;
pub mod store_hooks;
mod sudo_request_ledger;
pub mod task_errors;
pub mod taste_hooks;
mod taste_slots;
pub mod templating;
pub mod thread_origin;
pub mod turn;
pub mod usage;
pub mod usage_sweep;
mod watch;
pub mod wiring;
pub mod worktree_removal;

pub use context::{FeatureContext, StartupState, StartupStop, StateError};
pub use registry::{RegisterFn, Registry, RegistryError, registration_step};
pub use wiring::{WebSocketHandler, WebSocketMatch, WebSocketRequest};

//! Session listing routes and the shared listing helpers.

pub mod api;
pub use handles::{Handles, SessionRouteState, build_handles};
#[cfg(test)]
mod archived_cursor_tests;
mod backend_routes;
mod concurrency;
pub mod detail;
mod entry;
mod fork_routes;
mod handles;
#[cfg(test)]
mod hash_count_tests;
pub mod listener_move;
mod listener_overlay;
#[cfg(test)]
mod listener_overlay_tests;
pub mod listing;
mod long_log_warmup;
mod model_switch;
pub mod page_phases;
mod probe_flight;
mod prompt_routes;
mod route_support;
mod routes;
mod running_rows;
mod search;
pub mod shell_config;
mod sidebar;
mod sidebar_probe;
mod slow_request;
mod status_delta;
#[cfg(test)]
mod test_support;
pub mod tree;
mod websocket;
mod worker_transcript;
#[cfg(test)]
mod write_route_archive_tests;
mod write_routes;
mod writes;

// The replay bin rebuilds a worker session's transcript per recorded open; the transcript type and its loader
// are the route's own, so the bin reads the same projection the page's older pages serve.
pub use worker_transcript::{TranscriptEntry, load_worker_transcript};

pub use entry::{register, routes};
pub use running_rows::running_sessions;

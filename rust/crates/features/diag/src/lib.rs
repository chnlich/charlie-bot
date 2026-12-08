//! The diag routes. The write-only client timing telemetry route takes one client timing event per
//! interaction: a session switch, a message send, a socket disconnect episode, a page load or one
//! tab-minute of background traffic. The event goes to `POST /api/diag/client-events`, and the
//! route logs it as one `diag_client` line. No state is kept.
//!
//! The guard start failure route takes the reports of foreground guard units that did not start. A streak of them sends
//! the host owner one Slack DM and writes one server log line.

mod api;
mod client_event_common;
mod context_fields;
mod entry;
mod guard_start;
mod reload_events;
mod reload_fields;
mod resource_timing_fields;
mod send_fields;
mod socket_fields;
mod switch_fields;
mod traffic_fields;

pub use entry::register;
pub use guard_start::GUARD_START_FAILURE_PATH;

#[cfg(test)]
mod tests {
  use charliebot_registry::Registry;

  use super::*;

  #[test]
  fn register_mounts_the_diag_routers() {
    let mut registry = Registry::new();
    registry.register_package("features.diag", register).expect("the package registers");
    assert_eq!(registry.routers().len(), 2);
  }
}

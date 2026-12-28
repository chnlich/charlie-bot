//! `web/features/host_auth`: the host login panel. A standing poller probes every ssh alias in the operator's config
//! and keeps the result in `<home>/host_auth.json`. The feature serves that result at `/host-auth` and
//! `/api/host-auth/*`, with the browser logins on that same page.

#[macro_use(print, eprintln)]
extern crate charliebot_core;

mod already_signed_in;
mod api;
mod ask_dm;
mod attention;
mod attention_rows;
mod browser_login;
mod checking;
mod claude_row;
pub mod cli;
mod concurrent_wait;
mod config;
mod debug_backends;
mod debug_message;
mod entry;
mod host_auth;
mod label_parts;
mod link_probe;
mod login_state;
mod page;
mod poller;
mod probe;
mod process_tree;
mod readback_kernel;
mod readback_rule;
mod readback_sandbox;
mod readback_shell;
mod readback_task;
mod readback_watch;
mod readers;
mod redirect;
mod registration;
mod route_paths;
mod row;
mod rows;
mod ssh_config;
mod stale_ok;
mod state_file;
mod sudo_api;
mod sudo_exec;
mod sudo_lock;
mod sudo_request;
mod sudo_store;
mod tailscale_borrow;
mod terminal_controls;
mod timestamps;

pub use config::check_labels;
pub use entry::{READBACK_SUPERVISOR_ARG, readback_supervisor_entry, register};
pub use sudo_store::DIR_NAME;

/// The lock every test takes before it claims or holds the process-wide round slot.
///
/// `poller_round_with` skips a round whose slot another test holds, so an unlocked holder makes an unrelated
/// test's round vanish. The tests that would otherwise collide share this lock.
#[cfg(test)]
pub(crate) mod test_support {
  use std::io;
  use std::sync::atomic::{AtomicUsize, Ordering};
  use std::sync::{LazyLock, Mutex};

  pub(crate) fn round_slot_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(tokio::sync::Mutex::default);
    &LOCK
  }

  /// The answer of the single-host probe that a host-bound login's check runs under test: a return code and output.
  /// The tests that set it hold `round_slot_lock`, so no two of them answer differently at once.
  static BOUND_ANSWER: Mutex<(i32, String)> = Mutex::new((0, String::new()));
  /// How many times the probe has run, so a test can count the checks a login ran.
  static BOUND_CALLS: AtomicUsize = AtomicUsize::new(0);

  pub(crate) fn set_bound_answer(returncode: i32, output: &str) {
    *BOUND_ANSWER.lock().expect("the answer lock is never poisoned") =
      (returncode, output.to_string());
  }

  pub(crate) fn bound_probe_calls() -> usize {
    BOUND_CALLS.load(Ordering::SeqCst)
  }

  /// The probe a host-bound login's check and a host row's check run under test. It answers from `BOUND_ANSWER`, so no
  /// ssh runs.
  pub(crate) async fn bound_probe(_alias: String) -> io::Result<(i32, String)> {
    BOUND_CALLS.fetch_add(1, Ordering::SeqCst);
    Ok(BOUND_ANSWER.lock().expect("the answer lock is never poisoned").clone())
  }
}

#[cfg(test)]
mod tests {
  use charliebot_services::hooks::Phase;
  use charliebot_services::{Late, RuntimeHooks};

  use super::*;

  #[test]
  fn register_mounts_the_router_starts_the_service_and_lists_the_card() {
    let mut registry = RuntimeHooks::new();
    registry
      .install_package("features.host_auth", |hooks| register(hooks, &Late::default()))
      .expect("the package registers");
    assert_eq!(registry.routers().len(), 1);
    let services = registry.services_in(Phase::Ready);
    assert_eq!(services.iter().map(|service| service.name()).collect::<Vec<_>>(), ["host_auth"]);
    assert!(registry.services_in(Phase::Early).is_empty());
    let cards = registry.home_cards();
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].url, "/host-auth");
    assert_eq!(cards[0].name, "Host login authorization");
  }
}

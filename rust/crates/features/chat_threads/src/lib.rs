//! `web/features/chat_threads`: the chat thread sessions. The subtree of each top-level thread session is the Threads
//! view, and `GET /api/sessions/chat-threads` lists that view. The reply contract that the platform turn contributions
//! share is in `thread_entry`, the window their read commands
//! answer with is in `thread_read`, and the chat line their reply events render is in `reply_event`.

#[macro_use(print, println)]
extern crate charliebot_core;

mod api;
pub mod archive_policy;
pub mod backfill;
#[cfg(test)]
mod channel_harness;
pub mod channel_service;
pub mod config;
pub mod driver;
mod entry;
mod link_platforms;
pub mod listener;
pub mod listener_connection;
pub mod platforms;
mod posted_text;
pub mod reply_event;
pub mod session_line;
mod session_lock;
mod sidebar;
pub mod summon;
pub mod summon_backlog;
#[cfg(feature = "test-support")]
pub mod test_support;
pub mod thread_base;
mod thread_contract;
pub mod thread_entry;
mod thread_event;
mod thread_message;
pub mod thread_read;
mod thread_reply_cli;
pub mod turn_contribution;

pub use entry::register;

#[cfg(test)]
mod tests {
  use charliebot_services::{Late, RuntimeHooks};

  #[test]
  fn register_adds_the_router_and_the_sidebar_view() {
    let mut registry = RuntimeHooks::new();
    registry
      .install_package("features.chat_threads", |hooks| super::register(hooks, &Late::default()))
      .expect("the package registers");
    assert_eq!(registry.routers().len(), 2);
    assert_eq!(registry.sidebar_contributions().count(), 1);
  }
}

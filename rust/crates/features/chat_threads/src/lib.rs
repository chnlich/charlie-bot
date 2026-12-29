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

/// Fixtures that unit tests in several modules of this crate share.
#[cfg(test)]
pub(crate) mod unit_fixtures {
  use std::ffi::OsString;
  use std::fs;

  use charliebot_core::RepoRoot;
  use charliebot_core::credentials::{Credentials, load_credentials};
  use charliebot_store::metadata::UtcDateTime;
  use tempfile::TempDir;

  pub(crate) fn credentials(text: &str) -> (TempDir, Credentials) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("credentials.yaml"), text).unwrap();
    let credentials = load_credentials(dir.path()).unwrap();
    (dir, credentials)
  }

  /// A date far enough in the past that a `ttl` session with it as its only activity is due at once.
  pub(crate) fn long_ago() -> UtcDateTime {
    UtcDateTime::parse("2020-01-01T00:00:00Z").expect("the fixed timestamp parses")
  }

  /// The reply-contract fixture: a synthetic checkout whose `prompts/` holds the given docs.
  pub(crate) fn checkout(docs: &[(&str, &str)]) -> (TempDir, RepoRoot) {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("prompts")).unwrap();
    for (name, text) in docs {
      fs::write(dir.path().join("prompts").join(name), text).unwrap();
    }
    let repo = RepoRoot::new(Some(OsString::from(dir.path()))).unwrap();
    (dir, repo)
  }
}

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

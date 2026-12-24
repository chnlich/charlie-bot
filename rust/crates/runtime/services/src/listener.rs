//! The listener platform hook: what each chat platform tells the session listener about its links and places.
//!
//! A platform registers one `ListenerPlatform` under its name. The shared listener code asks the platforms, in
//! registration order, which of them a link names, and the one that claims it resolves the link and reads the place.
//! The hook speaks only in plain strings and JSON, so the registry does not depend on the thread-entry types of the
//! feature crates.

use std::sync::Arc;

pub use crate::hooks::{ListenerPlace, ListenerPlatform, ResolvedPlace};
use crate::{HookError, RuntimeHooks};

/// A thread-follow batch sleeps out this quiet delay from its newest message.
pub const FOLLOW_QUIET_SECONDS: i64 = 10;

/// Whether a listener file key names one thread of a channel (`thread`) or the whole channel (`channel`). The
/// platform's own key reader decides it: a thread key reads back as an origin, a channel key does not.
pub fn scope_of_key(platform: &dyn ListenerPlatform, key: &str) -> &'static str {
  if (platform.place().origin_of_key)(key).is_some() { "thread" } else { "channel" }
}

impl RuntimeHooks {
  /// The registration of one chat platform's listener hook. A name that another hook of this server holds fails.
  pub fn listener_platform(
    &mut self,
    name: &'static str,
    platform: Arc<dyn ListenerPlatform>,
  ) -> Result<(), HookError> {
    self.listener_platforms.insert(name, platform)
  }

  /// Every registered listener hook with its platform name, in registration order.
  pub fn listener_platforms(
    &self,
  ) -> impl Iterator<Item = (&'static str, Arc<dyn ListenerPlatform>)> {
    self.listener_platforms.entries.iter().map(|(name, platform)| (*name, Arc::clone(platform)))
  }
}

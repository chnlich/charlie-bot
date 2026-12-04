//! The listener platform hook: what each chat platform tells the session listener about its links and places.
//!
//! A platform registers one `ListenerPlatform` under its name. The shared listener code asks the platforms, in
//! registration order, which of them a link names, and the one that claims it resolves the link and reads the place.
//! The hook speaks only in plain strings and JSON, so the registry does not depend on the thread-entry types of the
//! feature crates.

use std::sync::{Arc, Mutex};

use futures_util::future::BoxFuture;

use crate::FeatureContext;

/// A chat place a link names, as the platform reads it when a listener attaches: the key of its listener file, the
/// read-point key of the thread it names (`""` for a channel's top-level posts), the display label and the newest message
/// id in it when it has one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedPlace {
  pub key: String,
  pub read_key: String,
  pub label: String,
  pub newest: Option<String>,
}

/// How a platform names its places in the listener files: the file key of a thread origin, the key of the channel that
/// holds the thread, the thread id that keys the read point, and the origin a thread's file key names. None from any of
/// them means the origin or key does not name that place.
#[derive(Clone, Copy, Debug)]
pub struct ListenerPlace {
  /// The listener file key of the thread `origin` names: its address fields joined by `-`.
  pub key_of: fn(&serde_json::Value) -> Option<String>,
  /// The listener file key of the channel that holds the thread `origin` names.
  pub channel_key_of: fn(&serde_json::Value) -> Option<String>,
  /// The thread id that keys the read point of the thread `origin` names (`read_points` in the listener file).
  pub thread_of: fn(&serde_json::Value) -> Option<String>,
  /// The origin a thread's listener file key names.
  pub origin_of_key: fn(&str) -> Option<serde_json::Value>,
  /// The origin of one thread of the channel a channel's listener file key names: the thread id is the reply target.
  pub thread_origin_in_channel: fn(&str, &str) -> Option<serde_json::Value>,
}

/// One platform's listener hook.
pub trait ListenerPlatform: Send + Sync {
  /// The place functions of the platform's thread origins.
  fn place(&self) -> &'static ListenerPlace;

  /// The session metadata field that holds the platform's thread origin.
  fn origin_field(&self) -> &'static str;

  /// The session metadata field of the platform's old read point, which the one-time conversion reads and clears.
  fn watermark_field(&self) -> &'static str;

  /// Resolve a link into the place it names and read that place from the platform. None when the link is not one of
  /// this platform's; `Some(Err)` when the platform cannot read the place it names.
  fn resolve_link<'a>(
    &'a self,
    features: &'a FeatureContext,
    link: &'a str,
  ) -> BoxFuture<'a, Option<anyhow::Result<ResolvedPlace>>>;

  /// The label prefix of this platform's thread wake records.
  fn wake_prefix(&self) -> &'static str;

  /// The label of a thread wake record. A wake only wakes: the messages it batches are already stored as inputs.
  fn wake_label(&self) -> String;

  /// Whether this platform's posts carry the session that posted them, so a listened place skips its own posts.
  /// A place of a platform without that mark cannot be attached.
  fn marks_own_posts(&self) -> bool;

  /// Catch the session's listened places of this platform up, after the session was reopened from archive. A session
  /// that listens to no place of the platform does nothing.
  fn session_reopened<'a>(
    &'a self,
    features: &'a Arc<FeatureContext>,
    session_id: &'a str,
  ) -> BoxFuture<'a, anyhow::Result<()>>;

  /// Whether `sender`, the platform user id of a message's author, is the operator's account on this platform. The
  /// turn rule reads a message from any other sender as not the operator's; a bot's post is marked by its stored block,
  /// not by a missing sender.
  fn is_operator(&self, features: &FeatureContext, sender: &str) -> anyhow::Result<bool>;
}

/// Whether a listener file key names one thread of a channel (`thread`) or the whole channel (`channel`). The
/// platform's own key reader decides it: a thread key reads back as an origin, a channel key does not.
pub fn scope_of_key(platform: &dyn ListenerPlatform, key: &str) -> &'static str {
  if (platform.place().origin_of_key)(key).is_some() { "thread" } else { "channel" }
}

/// The registered listener hooks, in registration order (`LISTENER_PLATFORMS`).
static LISTENER_PLATFORMS: Mutex<Vec<(&'static str, Arc<dyn ListenerPlatform>)>> = Mutex::new(Vec::new());

/// The registration of one chat platform's listener hook. Recording a platform again changes nothing, so the package
/// registrations and every test's registry share one process-wide list (`register_origin_field` is the precedent).
pub fn register_platform(name: &'static str, platform: Arc<dyn ListenerPlatform>) {
  let mut platforms = LISTENER_PLATFORMS.lock().expect("the listener platform list is not poisoned");
  if !platforms.iter().any(|(known, _)| *known == name) {
    platforms.push((name, platform));
  }
}

/// Every registered listener hook with its platform name, in registration order.
pub fn listener_platforms() -> impl Iterator<Item = (&'static str, Arc<dyn ListenerPlatform>)> {
  let platforms = LISTENER_PLATFORMS.lock().expect("the listener platform list is not poisoned");
  platforms.iter().map(|(name, platform)| (*name, Arc::clone(platform))).collect::<Vec<_>>().into_iter()
}

impl crate::Registry {
  /// The registration of one chat platform's listener hook.
  pub fn listener_platform(&self, name: &'static str, platform: Arc<dyn ListenerPlatform>) {
    register_platform(name, platform)
  }

  /// Every registered listener hook with its platform name, in registration order.
  pub fn listener_platforms(&self) -> impl Iterator<Item = (&'static str, Arc<dyn ListenerPlatform>)> {
    listener_platforms()
  }
}

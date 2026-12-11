//! The session's own posts on a platform whose posts carry no session mark of their own (Discord, Feishu). A reply records
//! the key of each post it makes under the posting session, and a listened place skips a message whose key names the
//! session that listens to it. The record itself lives in the store (`listener_posts`); this module is the one place
//! that writes it and reads it on the listener's side.

use charliebot_services::FeatureContext;
use charliebot_store::listener_posts;

use crate::listener::arrival::home_of;
use crate::thread_base::{ThreadPlatform, ThreadReplyError};

/// Record that `session_id` posted the message or nonce `key`, under the control lock. The record must be written before
/// the platform can echo the post, which is why a nonce is recorded before its post is sent.
pub async fn record_post(
  features: &FeatureContext,
  platform: &ThreadPlatform,
  key: &str,
  session_id: &str,
) -> Result<(), ThreadReplyError> {
  let home = home_of(features)?;
  let guard = features.store.control_lock().await;
  listener_posts::record_post(&home, platform.name, key, session_id, &guard)?;
  Ok(())
}

/// The session that posted the message or nonce `key`, or None when no post record names it.
pub fn posted_session(
  features: &FeatureContext,
  platform: &ThreadPlatform,
  key: &str,
) -> Result<Option<String>, ThreadReplyError> {
  Ok(listener_posts::posted_by(&home_of(features)?, platform.name, key)?)
}

//! The operator-DM checks, a leaf the flows share: whether an origin's address names the operator's one-to-one
//! direct-message chat with the bot (`is_operator_dm_place`, the adapter's `is_operator_dm` call) and whether a
//! message's sender is the operator (`is_operator_message`, the platform listener hook's `is_operator`).
//! `operator_dm` acts on a yes and `backfill` asks it for the archived-session exception; neither direction imports
//! the other.

use std::sync::Arc;

use charliebot_services::FeatureContext;
use serde_json::Value;

use crate::thread_base::{ThreadAdapter, ThreadReplyError};
use crate::thread_message::ThreadMessage;

/// Whether `address` names the operator's direct-message place: the adapter decides it (`is_operator_dm`).
pub async fn is_operator_dm_place(
  adapter: &Arc<dyn ThreadAdapter>,
  origin: &Value,
) -> Result<bool, ThreadReplyError> {
  adapter.is_operator_dm(&adapter.address_of(origin)).await
}

/// Whether `message` is a person's message whose sender the platform calls the operator: no bot marker and an
/// operator sender. The platform's listener hook answers the sender check.
pub fn is_operator_message(
  features: &FeatureContext,
  platform_name: &str,
  message: &ThreadMessage,
) -> Result<bool, ThreadReplyError> {
  if message.bot_id.is_some() {
    return Ok(false);
  }
  let Some(user) = message.user.as_deref() else {
    return Ok(false);
  };
  let hook = features
    .hooks
    .listener_platforms()
    .find(|(name, _)| *name == platform_name)
    .map(|(_, hook)| hook)
    .ok_or_else(|| {
      ThreadReplyError::failure(format!("no {platform_name} listener hook is registered"))
    })?;
  hook.is_operator(user).map_err(ThreadReplyError::failure)
}

/// Whether any of `messages` is the operator's own message.
pub fn any_operator_message(
  features: &FeatureContext,
  platform_name: &str,
  messages: &[ThreadMessage],
) -> Result<bool, ThreadReplyError> {
  for message in messages {
    if is_operator_message(features, platform_name, message)? {
      return Ok(true);
    }
  }
  Ok(false)
}

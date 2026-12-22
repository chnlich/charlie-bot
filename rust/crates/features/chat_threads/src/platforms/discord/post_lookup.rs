//! Whether a thread's messages already hold a post the bot is about to make, so a retry does not post it twice.

use anyhow::{Context, Result};
use charliebot_store::metadata::UtcDateTime;
use serde_json::Value;

use crate::platforms::discord::operator_dm;
use crate::thread_message::ThreadMessage;

/// Whether `thread`, the messages of the place `address` names, holds a message of the bot with the text `text` made
/// at or after `created_after`. An empty `created_after` sets no bound.
pub(crate) fn holds_post(
  address: &Value,
  thread: &[ThreadMessage],
  bot_user_id: &str,
  text: &str,
  created_after: &str,
) -> Result<bool> {
  let created_after =
    (!created_after.is_empty()).then(|| UtcDateTime::parse(created_after)).transpose()?;
  for message in operator_dm::candidate_posts(address, thread) {
    if message.user.as_deref() == Some(bot_user_id) && message.text == text {
      let timestamp =
        message.created_at.as_deref().context("Discord thread message has no timestamp")?;
      let timestamp = UtcDateTime::parse(timestamp)?;
      if created_after.as_ref().is_none_or(|bound| timestamp >= *bound) {
        return Ok(true);
      }
    }
  }
  Ok(false)
}

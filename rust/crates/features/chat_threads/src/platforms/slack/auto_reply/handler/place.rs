//! The place of a conversation, read from its Slack object. The place decides whether a draft may go out by itself.

use anyhow::Result;
use charliebot_core::reply_to::Place;
use serde_json::Value;

use super::super::message;

/// The place of a conversation object from `conversations.info`: a direct message, a group direct message, a private
/// channel, or a public channel.
pub fn of(conversation: &Value) -> Result<Place> {
  if message::flag(conversation, "is_im")? {
    return Ok(Place::Dm);
  }
  if message::flag(conversation, "is_mpim")? {
    return Ok(Place::GroupDm);
  }
  if message::flag(conversation, "is_private")? {
    return Ok(Place::PrivateChannel);
  }
  Ok(Place::PublicChannel)
}

/// Whether the place is a direct message or a group direct message, where a thread burst reads the top level into
/// its context and a top-level post of the operator answers it.
pub fn direct(place: Place) -> bool {
  matches!(place, Place::Dm | Place::GroupDm)
}

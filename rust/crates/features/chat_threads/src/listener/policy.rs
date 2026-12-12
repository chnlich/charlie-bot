//! The listener's shared rule: which Socket Mode message subtypes are new messages that a listened place takes.

/// Which Socket Mode message subtypes are new messages that a listened place takes. Only the new messages are taken: a
/// plain message, a reply with a file, a reply also sent to the channel, and a bot's post. An edit, a deletion and every
/// other subtype stay out. An edit or a deletion joins this list only once its arrival id is designed.
pub fn is_new_message_subtype(subtype: Option<&str>) -> bool {
  matches!(subtype, None | Some("file_share" | "thread_broadcast" | "bot_message"))
}

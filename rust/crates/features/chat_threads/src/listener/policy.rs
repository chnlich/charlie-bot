//! The switch points of the three open trade-offs of plan 1 v3 (§5). Each trade-off is answered in exactly one place:
//! the constant or predicate below, which the listener reads. The values are today's rules until the answer arrives.

/// Fork 1: a thread that an `@` opened keeps the roster and the colleague admission check (true). False lets every new
/// message of that thread reach the session, as a listened place does.
pub const USE_SUMMON_ROSTER_GATE: bool = true;

/// Fork 2: the session may reply in a thread that a person outside the roster started (true). False keeps today's rule:
/// the reply is refused, and the answer belongs on the session page.
pub const ENABLE_OUTSIDER_REPLIES: bool = false;

/// Fork 5: which Socket Mode message subtypes are new messages that a listened place takes. Only the new messages are
/// taken: a plain message, a reply with a file, a reply also sent to the channel, and a bot's post. An edit, a deletion
/// and every other subtype stay out. An edit or a deletion joins this list only once its arrival id is designed.
pub fn is_new_message_subtype(subtype: Option<&str>) -> bool {
  matches!(subtype, None | Some("file_share" | "thread_broadcast" | "bot_message"))
}

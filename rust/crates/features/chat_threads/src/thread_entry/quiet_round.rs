//! The quiet end of a round that answers no summon from another person. The reply format gives no reply to a message that
//! people address to each other or to an announcement, so a clean round that posts none ends with no notice in the thread.
//! An errored round and a summon from the operator or the bot keep the no-reply notice.

use serde_json::Value;

use crate::listener::sender_role::{SENDER_ROLE, SenderRole};

/// Whether a round that posted no reply ends quietly: it exited cleanly, and its summon's platform block carries another
/// person's sender role. The session decides from `thread_reply_format.md` whether that message called for a reply.
pub fn ends_quietly(summon_block: &Value, exit_code: i64) -> bool {
  exit_code == 0
    && summon_block.get(SENDER_ROLE).and_then(Value::as_str) == Some(SenderRole::Other.as_str())
}

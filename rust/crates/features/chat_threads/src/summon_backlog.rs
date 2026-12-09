//! The thread messages a summon carries into its round. A mention moves the session's read point to its own id, so
//! each human message between the old read point and the mention must reach the round input first. Otherwise the
//! read point passes a message that no session has read.

use crate::thread_message::{IdOrdering, ThreadMessage, unread_after};

/// The round input's lead line, which names the backlog it introduces.
const BACKLOG_LEAD: &str = "Thread messages posted before this mention that no session had read:";

/// Eligible thread messages after the session's read point and before `mention_id`, oldest first. Without a read point,
/// every eligible message before the mention is returned.
pub fn unread_before_mention(
  messages: &[ThreadMessage],
  read_point: Option<&str>,
  mention_id: &str,
  id_ordering: IdOrdering,
) -> Vec<ThreadMessage> {
  unread_after(messages, |message| message.eligible, |message| message.id.as_str(), read_point, id_ordering)
    .into_iter()
    .filter(|message| id_ordering.key(&message.id) < id_ordering.key(mention_id))
    .cloned()
    .collect()
}

/// The round input for a summon: the backlog's messages, oldest first, under their lead line, then the mention's
/// `content`. An empty backlog leaves `content` as it is.
pub fn with_backlog(content: &str, backlog: &[ThreadMessage]) -> String {
  if backlog.is_empty() {
    return content.to_string();
  }
  let lines: Vec<String> = backlog
    .iter()
    .map(|message| format!("{}: {}", message.user.as_deref().unwrap_or("unknown"), message.text))
    .collect();
  format!("{BACKLOG_LEAD}\n{}\n\n{content}", lines.join("\n"))
}

#[cfg(test)]
mod tests {
  use super::with_backlog;

  #[test]
  fn an_empty_backlog_leaves_the_mention_content_alone() {
    assert_eq!(with_backlog("the mention", &[]), "the mention");
  }
}

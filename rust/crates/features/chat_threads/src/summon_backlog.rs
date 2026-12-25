//! The thread messages a summon carries into its round. A mention moves the session's read point to its own id, so
//! each message between the old read point and the mention must reach the round input first. Otherwise the read point
//! passes a message that no session has read.

use charliebot_core::event_types::SUMMON_BACKLOG_PREFIX;

use crate::thread_message::{IdOrdering, ThreadMessage, unread_after};

/// Thread messages after the session's read point and before `mention_id`, oldest first. Without a read point, every
/// message before the mention is returned.
pub fn unread_before_mention(
  messages: &[ThreadMessage],
  read_point: Option<&str>,
  mention_id: &str,
  id_ordering: IdOrdering,
) -> Vec<ThreadMessage> {
  unread_after(messages, |message| message.id.as_str(), read_point, id_ordering)
    .into_iter()
    .filter(|message| id_ordering.key(&message.id) < id_ordering.key(mention_id))
    .cloned()
    .collect()
}

/// The round input for a summon: the backlog's messages, oldest first, each under its sender's label, under their
/// lead line, then the mention's `content`. An empty backlog leaves `content` as it is. A message's continuation lines
/// are indented, so the first blank line ends the backlog; `event_types::operator_message_text` cuts there.
pub fn with_backlog(content: &str, backlog: &[ThreadMessage], labels: &[String]) -> String {
  if backlog.is_empty() {
    return content.to_string();
  }
  debug_assert_eq!(backlog.len(), labels.len());
  let lines: Vec<String> = backlog
    .iter()
    .zip(labels.iter())
    .map(|(message, label)| format!("{label}: {}", message.text.replace('\n', "\n  ")))
    .collect();
  format!("{SUMMON_BACKLOG_PREFIX}{}\n\n{content}", lines.join("\n"))
}

#[cfg(test)]
mod tests {
  use super::with_backlog;
  use crate::thread_message::ThreadMessage;

  #[test]
  fn an_empty_backlog_leaves_the_mention_content_alone() {
    assert_eq!(with_backlog("the mention", &[], &[]), "the mention");
  }

  #[test]
  fn a_backlog_names_each_sender_by_its_label() {
    let message = ThreadMessage {
      id: "om_1".to_string(),
      user: Some("ou_synthetic".to_string()),
      text: "hi\n\nagain".to_string(),
      created_at: None,
      metadata: None,
      bot_id: None,
      author_name: None,
    };
    assert_eq!(
      with_backlog("the mention", &[message], &["Alice".to_string()]),
      "Thread messages posted before this mention that no session had read:\nAlice: hi\n  \n  again\n\nthe mention"
    );
  }
}

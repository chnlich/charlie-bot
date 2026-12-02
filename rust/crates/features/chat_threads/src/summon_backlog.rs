//! The thread messages a summon carries into its round. A mention moves the session's read watermark to its own id, so
//! each human message between the old watermark and the mention must reach the round input first. Otherwise the
//! watermark passes a message that no session has read.

use charliebot_registry::FeatureContext;
use serde_json::Value;

use crate::thread_entry::{ThreadAdapter, ThreadMessage, ThreadReplyError, unread_after, watermark_of};

/// The round input's lead line, which names the backlog it introduces.
const BACKLOG_LEAD: &str = "Thread messages posted before this mention that no session had read:";

/// The eligible thread messages posted after the session's watermark and before `mention_id`, oldest first. A session
/// without a watermark takes every eligible message before the mention. A failed thread read is a failure of the summon.
pub async fn summon_backlog(
  adapter: &dyn ThreadAdapter,
  features: &FeatureContext,
  session_id: &str,
  origin: &Value,
  mention_id: &str,
) -> Result<Vec<ThreadMessage>, ThreadReplyError> {
  let platform = adapter.platform();
  let meta = features
    .store
    .get_session(session_id)
    .await?
    .ok_or_else(|| ThreadReplyError::failure(format!("the summon path resolves session {session_id} first")))?;
  let config = features.config.get().map_err(ThreadReplyError::failure)?;
  let messages = adapter.read_eligible(origin, &config).await.map_err(ThreadReplyError::failure)?;
  let watermark = watermark_of(&meta, platform);
  Ok(
    unread_after(
      &messages,
      |message| message.eligible,
      |message| message.id.as_str(),
      watermark.as_deref(),
      platform.id_key,
    )
    .into_iter()
    .filter(|message| platform.id_key.key(&message.id) < platform.id_key.key(mention_id))
    .cloned()
    .collect(),
  )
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

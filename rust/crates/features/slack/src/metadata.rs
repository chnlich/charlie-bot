//! The Slack fields of a session.

use charliebot_registry::thread_origin;
use charliebot_store::metadata::SessionMetadata;
use serde::Deserialize;

/// The session-metadata field holding the Slack thread a session was summoned from.
pub const SLACK_ORIGIN: &str = "slack_origin";
/// The session-metadata field holding the Slack id the session's turn has read up to.
pub const SLACK_WATERMARK_TS: &str = "slack_watermark_ts";
/// The key of the Slack thread id in the stored origin and the thread block. Its bytes are Slack's `thread_ts`, the
/// same bytes as `slack_client::THREAD_TS`, and `SlackOrigin` reads it through its `thread_ts` field. The two
/// constants stay apart, so a change to Slack's payload key does not move the stored records, and the reverse.
pub(crate) const STORED_THREAD_TS: &str = "thread_ts";

/// The Slack thread a session was summoned from. It is set at creation and never changes.
#[derive(Clone, Debug, Deserialize)]
pub struct SlackOrigin {
  pub team_id: String,
  pub channel_id: String,
  pub thread_ts: String,
}

/// The session's Slack origin, or `None` when the field is absent or null (`fields_of(meta, "slack").slack_origin`).
/// A stored value that is not a Slack origin fails.
pub fn slack_origin(meta: &SessionMetadata) -> anyhow::Result<Option<SlackOrigin>> {
  thread_origin::read_origin(meta, SLACK_ORIGIN, "a Slack origin")
}

#[cfg(test)]
mod tests {
  use super::{STORED_THREAD_TS, SlackOrigin};

  #[test]
  fn a_stored_origin_reads_under_the_stored_key() {
    let stored = serde_json::json!({"team_id": "T1", "channel_id": "C1", (STORED_THREAD_TS): "1700000000.000100"});
    let origin: SlackOrigin = serde_json::from_value(stored).expect("a record under the stored key deserializes");
    assert_eq!(origin.thread_ts, "1700000000.000100");
    assert_eq!(STORED_THREAD_TS, "thread_ts", "the stored records keep their bytes");
  }
}

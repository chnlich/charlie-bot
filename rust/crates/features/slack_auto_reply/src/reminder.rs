//! The reminder row: one Waiting on you row for each session that a scheduled task bound to the `slack_auto_reply`
//! handler holds while messages in its log need the operator. The count comes from the log on each read.

use std::collections::BTreeSet;
use std::sync::Arc;

use charliebot_core::cron_handler::SLACK_AUTO_REPLY;
use charliebot_services::FeatureContext;
use charliebot_services::hooks::OpenWaitingRow;
use charliebot_store::metadata::UtcDateTime;
use futures_util::future::BoxFuture;
use time::{Duration, OffsetDateTime};

use crate::log::session_events;
use crate::paths::page_link;
use crate::record::{Message, derive};

/// The key the reminder reader registers under.
pub const READER_KEY: &str = "slack_auto_reply_reminder";

/// The reader that `derived_waiting_items` registers. Each bound session with messages that need the operator gives one
/// row; a session with none gives no row.
pub fn derived_waiting_rows(
  features: &FeatureContext,
) -> BoxFuture<'_, anyhow::Result<Vec<OpenWaitingRow>>> {
  Box::pin(async move {
    let read = features.hooks.handler_sessions_reader()?;
    let sessions: BTreeSet<String> = read(features, SLACK_AUTO_REPLY)?.into_iter().collect();
    let store = Arc::clone(&features.store);
    tokio::task::spawn_blocking(move || {
      let mut rows = Vec::new();
      for session_id in &sessions {
        rows.extend(session_row(session_id, &derive(&session_events(&store, session_id)?)?));
      }
      Ok(rows)
    })
    .await?
  })
}

/// The row of one session: the count of its messages that need the operator and have no Done mark, dated from the
/// oldest of them. `None` when no message waits.
fn session_row(session_id: &str, messages: &[Message]) -> Option<OpenWaitingRow> {
  let waiting: Vec<f64> = messages
    .iter()
    .filter(|message| message.is_unhandled_needs_you())
    .map(|message| message.slack_ts)
    .collect();
  let oldest_micros = (waiting.iter().copied().reduce(f64::min)? * 1_000_000.0).round() as i64;
  let text = match waiting.len() {
    1 => "1 Slack message needs you".to_string(),
    count => format!("{count} Slack messages need you"),
  };
  Some(OpenWaitingRow {
    session_id: session_id.to_string(),
    text,
    context: None,
    link: Some(page_link(session_id)),
    since: UtcDateTime::from(OffsetDateTime::UNIX_EPOCH + Duration::microseconds(oldest_micros)),
    task: None,
  })
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::fixtures::{draft, in_thread, seen, sent, skipped};

  #[test]
  fn the_row_counts_the_open_messages_and_dates_from_the_oldest() {
    let held = |draft_id, ts| draft(draft_id, "needs_operator", &[ts]);
    let done = vec![
      held("d1", "1000.0"),
      seen("1000.0"),
      draft("d2", "answer", &["2000.0"]),
      skipped("no_reply", &["3000.0"]),
    ];
    let mut one_open = done.clone();
    one_open.extend([
      in_thread(held("d3", "1000.5")),
      sent("d3"),
      in_thread(skipped("no_reply", &["1000.9"])),
    ]);
    let mut all_open = one_open.clone();
    all_open.extend([
      skipped("sensitive", &["900.0"]),
      skipped("external", &["4000.0"]),
      skipped("undecided", &["5000.0"]),
    ]);
    for (events, expected) in [
      (done, None),
      (one_open, Some(("1 Slack message needs you", 1_000_500))),
      (all_open, Some(("4 Slack messages need you", 900_000))),
    ] {
      let row = session_row("e3c1", &derive(&events).unwrap());
      let since =
        |millis| UtcDateTime::from(OffsetDateTime::UNIX_EPOCH + Duration::milliseconds(millis));
      assert_eq!(
        row.map(|row| (row.session_id, row.text, row.link, row.since.to_str())),
        expected.map(|(text, millis)| (
          "e3c1".to_string(),
          text.to_string(),
          Some("/slack-auto-reply?session=e3c1".to_string()),
          since(millis).to_str(),
        ))
      );
    }
  }
}

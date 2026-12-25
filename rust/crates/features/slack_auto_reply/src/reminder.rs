//! The reminder row: one Waiting on you row for each session that a scheduled task bound to the `slack_auto_reply`
//! handler holds while messages in its log need the operator. The count comes from the log on each read.

use std::collections::BTreeSet;
use std::sync::Arc;

use charliebot_services::FeatureContext;
use charliebot_services::hooks::OpenWaitingRow;
use charliebot_store::metadata::UtcDateTime;
use futures_util::future::BoxFuture;
use time::{Duration, OffsetDateTime};

use crate::log::session_events;
use crate::paths::page_link;
use crate::record::{Message, derive};

/// The handler that the cron task files bind a session to.
pub const HANDLER: &str = charliebot_core::cron_handler::SLACK_AUTO_REPLY;

/// The key the reminder reader registers under.
pub const READER_KEY: &str = "slack_auto_reply_reminder";

/// The reader that `derived_waiting_items` registers. Each bound session with messages that need the operator gives one
/// row; a session with none gives no row.
pub fn derived_waiting_rows(
  features: &FeatureContext,
) -> BoxFuture<'_, anyhow::Result<Vec<OpenWaitingRow>>> {
  Box::pin(rows(features))
}

async fn rows(features: &FeatureContext) -> anyhow::Result<Vec<OpenWaitingRow>> {
  let read = features.hooks.handler_sessions_reader()?;
  let sessions: BTreeSet<String> = read(features, HANDLER)?.into_iter().collect();
  let store = Arc::clone(&features.store);
  tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<OpenWaitingRow>> {
    let mut rows = Vec::new();
    for session_id in &sessions {
      let messages = derive(&session_events(&store, session_id)?)?;
      rows.extend(session_row(session_id, &messages));
    }
    Ok(rows)
  })
  .await?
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
  Some(OpenWaitingRow {
    session_id: session_id.to_string(),
    text: count_text(waiting.len()),
    context: None,
    link: Some(page_link(session_id)),
    since: UtcDateTime::from(OffsetDateTime::UNIX_EPOCH + Duration::microseconds(oldest_micros)),
    task: None,
  })
}

fn count_text(count: usize) -> String {
  if count == 1 {
    "1 Slack message needs you".to_string()
  } else {
    format!("{count} Slack messages need you")
  }
}

#[cfg(test)]
mod tests {
  use serde_json::Value;

  use super::*;
  use crate::fixtures::{
    registered, reply_to, seen, sent, skipped, thread_registered, thread_skipped,
  };

  fn row_of(events: &[Value]) -> Option<OpenWaitingRow> {
    session_row("e3c1", &derive(events).unwrap())
  }

  fn since_of(unix_seconds: i64) -> String {
    UtcDateTime::from(OffsetDateTime::from_unix_timestamp(unix_seconds).unwrap()).to_str()
  }

  #[test]
  fn a_session_with_nothing_waiting_gives_no_row() {
    let events = vec![
      registered("d1", reply_to("1000.1", "answer"), "[AI auto reply] one"),
      sent("d1"),
      skipped("1000.2", "no_reply"),
    ];
    assert!(row_of(&events).is_none());
  }

  #[test]
  fn a_message_still_counts_after_the_ai_drafted_its_reply() {
    let events =
      vec![registered("d1", reply_to("1000.0", "needs_operator"), "[AI auto reply] held")];
    let row = row_of(&events).expect("a held message gives a row");
    assert_eq!(row.text, "1 Slack message needs you");
    assert_eq!(row.since.to_str(), since_of(1000));
  }

  #[test]
  fn a_sensitive_or_external_message_counts_as_well() {
    let events = vec![skipped("1000.0", "sensitive"), skipped("2000.0", "external")];
    let row = row_of(&events).expect("a held message gives a row");
    assert_eq!(row.text, "2 Slack messages need you");
  }

  #[test]
  fn a_done_mark_drops_the_message_from_the_count() {
    let events = vec![
      registered("d1", reply_to("1000.0", "needs_operator"), "[AI auto reply] held"),
      registered("d2", reply_to("2000.0", "needs_operator"), "[AI auto reply] held two"),
      seen("1000.0"),
    ];
    let row = row_of(&events).expect("the other message still waits");
    assert_eq!(row.text, "1 Slack message needs you");
  }

  #[test]
  fn a_done_mark_on_the_only_message_gives_no_row() {
    let events = vec![
      registered("d1", reply_to("1000.0", "needs_operator"), "[AI auto reply] held"),
      seen("1000.0"),
    ];
    assert!(row_of(&events).is_none());
  }

  #[test]
  fn a_later_no_reply_burst_of_a_thread_still_counts_the_earlier_open_row() {
    let events = vec![
      thread_registered("d1", "1000.0", &["1000.5"], "needs_operator", "[AI auto reply] held"),
      sent("d1"),
      thread_skipped("1000.0", &["1000.9"], "no_reply"),
    ];
    let row = row_of(&events).expect("the held row still waits");
    assert_eq!(row.text, "1 Slack message needs you");
    let oldest =
      UtcDateTime::from(OffsetDateTime::UNIX_EPOCH + Duration::microseconds(1_000_500_000));
    assert_eq!(row.since.to_str(), oldest.to_str());
  }

  #[test]
  fn the_row_names_the_session_page_and_dates_from_the_oldest_message() {
    let events = vec![
      registered("d1", reply_to("2000.0", "needs_operator"), "[AI auto reply] held"),
      registered("d2", reply_to("1000.0", "needs_operator"), "[AI auto reply] held two"),
      registered("d3", reply_to("3000.0", "answer"), "[AI auto reply] answered"),
    ];
    let row = row_of(&events).expect("two messages wait");
    assert_eq!(row.session_id, "e3c1");
    assert_eq!(row.text, "2 Slack messages need you");
    assert_eq!(row.context, None);
    assert_eq!(row.link, Some("/slack-auto-reply?session=e3c1".to_string()));
    assert_eq!(row.since.to_str(), since_of(1000));
    assert_eq!(row.task, None);
  }
}

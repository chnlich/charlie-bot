//! The TTL archive path through Slack's real summon and follow entries: a TTL-archived thread skips an unmentioned
//! follow-up, an @ reopens it, and the reopened round carries the follow-up.

use std::sync::Arc;

use charliebot_tasks::archive_scanner;
use charliebot_tasks::session_archive;
use charliebot_triggers::triggers::TriggerManager;
use serde_json::{Map, json};

use crate::slack_listener::{handle_app_mention, handle_thread_message, summon_session_id};
use crate::test_support::{FakeApi, Home};

const TS: &str = "1700000000.000100";
const TEAM: &str = "T_TEST";

/// A fixed timestamp far enough back that a `ttl` session with it as its only activity is due at once.
fn long_ago() -> charliebot_store::metadata::UtcDateTime {
  charliebot_store::metadata::UtcDateTime::parse("2020-01-01T00:00:00Z").expect("the fixed timestamp parses")
}

#[tokio::test]
async fn a_ttl_archived_thread_skips_an_unmentioned_follow_up_and_an_at_reopens_it_with_the_follow_up() {
  const FOLLOW_TS: &str = "1700000000.000200";
  const MENTION_TS: &str = "1700000000.000300";
  let home = Home::new();
  let api = FakeApi::start(&[]).await;
  let session_id = summon_session_id("T_TEST", "C_TEST", TS);
  home.thread_session(&session_id, TS).await;
  home
    .features
    .store
    .update_slot_fields(&session_id, "slack", Map::from_iter([("slack_watermark_ts".to_string(), json!(TS))]))
    .await
    .unwrap()
    .expect("the Slack session remains present");
  session_archive::write_fields(&home.features.store, &session_id, "ttl", Some(long_ago())).await.unwrap();
  assert_eq!(archive_scanner::scan_once(&home.features).await.unwrap(), 1);
  assert_eq!(home.features.store.task_state(&session_id).unwrap(), "archived");

  let follow = json!({
    "type": "message", "team": TEAM, "channel": "C_TEST", "user": "U_ALLOWED", "thread_ts": TS, "ts": FOLLOW_TS,
    "text": "follow-up without a mention",
  });
  let armed = handle_thread_message(&follow, &home.features, Arc::clone(&api.client)).await.unwrap();
  assert_eq!(armed, None);
  let triggers = home.features.startup.require::<Arc<TriggerManager>>().unwrap();
  assert!(triggers.list_triggers(&session_id).await.unwrap().is_empty());

  api.set_thread_messages(vec![
    json!({"type": "message", "user": "U_ALLOWED", "ts": TS, "text": "first question"}),
    json!({"type": "message", "user": "U_ALLOWED", "ts": FOLLOW_TS, "text": "follow-up without a mention"}),
    json!({"type": "message", "user": "U_ALLOWED", "ts": MENTION_TS, "text": "please answer"}),
  ]);
  let mention = json!({
    "type": "app_mention", "user": "U_ALLOWED", "channel": "C_TEST", "thread_ts": TS, "ts": MENTION_TS,
  });
  let accepted = handle_app_mention(&mention, Some(TEAM), &home.features, Arc::clone(&api.client)).await.unwrap();

  assert_eq!(accepted.as_deref(), Some(session_id.as_str()));
  assert_eq!(home.features.store.task_state(&session_id).unwrap(), "open");
  let meta = home.features.store.get_session(&session_id).await.unwrap().unwrap();
  assert_eq!(session_archive::mode_of(&meta).unwrap(), session_archive::ArchiveMode::Ttl);
  let stored: String = home
    .features
    .store
    .load_chat_events_sync(&session_id)
    .unwrap()
    .iter()
    .map(|event| event.to_value().to_string())
    .collect();
  assert!(stored.contains("follow-up without a mention"), "{stored}");
}

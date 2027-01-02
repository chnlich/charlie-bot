use std::time::Instant;

use crate::thread_entry::{ThreadAdapter, ThreadDetail};
use charliebot_store::ChatEvent;
use charliebot_store::compact::CompactValue;
use charliebot_store::metadata::SessionStatus;
use charliebot_store::write_faults::Hit;
use http::StatusCode;
use serde_json::json;

use super::*;
use crate::listener_connection::CLOSE_TIMEOUT;
use crate::platforms::slack::test_support::{FakeApi, Home, SocketPlan, recent_ts, wait_until};
use crate::platforms::slack::thread_adapter::ACCEPTANCE_REACTION;
use crate::thread_entry::ThreadMessage;

mod team_source_tests;

const TS: &str = "1700000000.000100";
/// The workspace id in these tests, which the envelope's top-level `team_id` carries for an app_mention and a thread
/// message alike. The inner events carry no team field, as Slack sends them.
const TEAM: &str = "T_TEST";

fn mention() -> Value {
  json!({"type": "app_mention", "user": "U_ALLOWED", "channel": "C_TEST", "ts": TS})
}

#[tokio::test]
async fn keyed_slack_post_sends_metadata_for_lookup() {
  let api = FakeApi::start(&[]).await;

  api.client.post_message("C_TEST", "hello", TS, "reply#1", "synthetic-session").await.unwrap();

  assert_eq!(
    api.posts()[0]["metadata"],
    json!({"event_type": "charliebot_post", "event_payload": {"key": "reply#1", "session_id": "synthetic-session"}})
  );
}

#[tokio::test]
async fn slack_thread_reads_request_all_metadata_and_one_hundred_messages() {
  let home = Home::new();
  let api = FakeApi::start(&[]).await;
  let adapter =
    SlackThreadAdapter::with_client(Arc::clone(&home.features), Arc::clone(&api.client));
  let origin = json!({"channel_id": "C_TEST", "thread_ts": TS});
  let config = home.features.config.get().unwrap();

  adapter.read_thread(&origin, &config).await.unwrap();

  let replies =
    api.calls().into_iter().find(|call| call.1 == "/api/conversations.replies").unwrap().2;
  assert_eq!(replies["include_all_metadata"], "true");
  assert_eq!(replies["limit"], "100");
}

#[tokio::test]
async fn allowed_user_creates_session_and_persists_agent_message() {
  let home = Home::new();
  let api = FakeApi::start(&[]).await;
  let event = mention();
  let expected_id = summon_session_id("T_TEST", "C_TEST", TS);
  assert_eq!(expected_id, "43570b06-d31a-5613-a2ae-7ba251bdef29");

  let accepted =
    handle_app_mention(&event, Some(TEAM), &home.handles, Arc::clone(&api.client)).await.unwrap();
  assert_eq!(accepted.as_deref(), Some(expected_id.as_str()));
  wait_until(|| {
    home.launches().len() == 1 && api.calls().iter().any(|call| call.1 == "/api/reactions.add")
  })
  .await;

  let metadata = home.features.store.get_session(&expected_id).await.unwrap().unwrap();
  assert!(metadata.name.starts_with("Slack #synthetic-room "), "{}", metadata.name);
  let origin = crate::platforms::slack::metadata::slack_origin(&metadata).unwrap().unwrap();
  assert_eq!(
    (origin.team_id.as_str(), origin.channel_id.as_str(), origin.thread_ts.as_str()),
    ("T_TEST", "C_TEST", TS)
  );
  assert_eq!(metadata.group.as_deref(), Some("Slack #synthetic-room"));

  let events = home
    .features
    .store
    .load_chat_events_sync(&expected_id)
    .unwrap()
    .iter()
    .map(ChatEvent::to_value)
    .collect::<Vec<_>>();
  let summon = events
    .iter()
    .find(|event| event.get("slack").is_some())
    .expect("the Slack mention is persisted");
  assert_eq!(summon["content"], SLACK.summon_line);
  assert_eq!(
    summon["slack"],
    json!({
      "channel_id": "C_TEST", "thread_ts": TS, "mention_ts": TS, "sender_user_id": "U_ALLOWED", "sender_role": "operator",
    }),
  );
  assert_eq!(home.launches()[0].0, expected_id);
  assert_eq!(home.launches()[0].1[0]["id"], summon["id"]);
  assert!(api.posts().is_empty());
  let reactions: Vec<Value> = api
    .calls()
    .into_iter()
    .filter(|call| call.1 == "/api/reactions.add")
    .map(|call| call.2)
    .collect();
  assert_eq!(reactions, [json!({"channel": "C_TEST", "name": "eyes", "timestamp": TS})]);
  assert_eq!(
    api.calls().iter().filter(|call| call.1 == "/api/conversations.info").count(),
    1,
    "the name is resolved once",
  );
  assert_eq!(
    api.calls().iter().filter(|call| call.1 == "/api/conversations.replies").count(),
    1,
    "the summon reads the thread once, for the backlog it carries into its round",
  );
}

/// A message that an app posted in the operator's account carries no `bot_id`, and is not the operator's own words.
#[tokio::test]
async fn an_app_posted_mention_in_the_operators_account_lands_as_a_bots() {
  let home = Home::new();
  let api = FakeApi::start(&[]).await;
  let mut event = mention();
  event["app_id"] = json!("A_TEST");
  event["app_attribution"] = json!({"type": "mcp"});

  let session =
    handle_app_mention(&event, Some(TEAM), &home.handles, Arc::clone(&api.client)).await.unwrap();

  let events = home.features.store.load_chat_events_sync(&session.unwrap()).unwrap();
  let summon = events
    .iter()
    .map(ChatEvent::to_value)
    .find(|event| event.get("slack").is_some())
    .expect("the Slack mention is persisted");
  assert_eq!(summon["slack"]["sender_role"], "bot");
  assert_eq!(summon["slack"]["bot_id"], "A_TEST");
}

#[tokio::test]
#[ignore = "integration"]
async fn duplicate_mention_reuses_one_summon_and_ack() {
  let home = Home::new();
  let api = FakeApi::start(&[]).await;
  let event = mention();
  let first = handle_app_mention(&event, Some(TEAM), &home.handles, Arc::clone(&api.client))
    .await
    .unwrap()
    .unwrap();
  wait_until(|| {
    home.launches().len() == 1 && api.calls().iter().any(|call| call.1 == "/api/reactions.add")
  })
  .await;
  let second = handle_app_mention(&event, Some(TEAM), &home.handles, Arc::clone(&api.client))
    .await
    .unwrap()
    .unwrap();

  assert_eq!(first, second);
  assert_eq!(home.features.store.list_sessions_readonly(SessionStatus::Active).unwrap().len(), 1,);
  assert_eq!(
    home
      .features
      .store
      .load_chat_events_sync(&first)
      .unwrap()
      .iter()
      .filter(|event| event.get("type").and_then(CompactValue::as_str) == Some("agent_message"))
      .count(),
    1,
  );
  assert_eq!(home.launches().len(), 1);
  assert_eq!(api.calls().iter().filter(|call| call.1 == "/api/reactions.add").count(), 1);
  assert_eq!(api.calls().iter().filter(|call| call.1 == "/api/conversations.info").count(), 1);
}

#[tokio::test]
async fn accepted_slack_post_timeout_is_recovered_by_its_metadata_key() {
  let home = Home::new();
  let api = FakeApi::start(&[]).await;
  let session = home.thread_session("slack-timeout", TS).await;
  home.store_summon(&session.id, TS, TS, "U_ALLOWED").await;
  api.set_thread_messages(vec![json!({"ts": TS, "user": "U_ALLOWED", "text": "summon"})]);
  api.set_accepted_post_failure_once();
  let adapter: Arc<dyn ThreadAdapter> =
    Arc::new(SlackThreadAdapter::with_client(Arc::clone(&home.features), Arc::clone(&api.client)));

  let reply = crate::test_support::post_reply_with_request_id(
    &adapter,
    &home.handles,
    &session.id,
    "accepted before the response failed",
    Some("timeout-request"),
  )
  .await
  .unwrap();

  assert_eq!(reply["posted"], true);
  assert_eq!(api.posts().len(), 1);
  assert_eq!(
    api.posts()[0]["metadata"],
    json!({"event_type": "charliebot_post", "event_payload": {"key": "timeout-request#1", "session_id": session.id}})
  );
  let replies = home.features.store.load_chat_events_sync(&session.id).unwrap();
  assert_eq!(replies.iter().filter(|event| event["type"] == SLACK.reply_event_type).count(), 1);
}

#[tokio::test]
async fn retry_after_reply_event_write_failure_finds_the_accepted_post() {
  let home = Home::new();
  let api = FakeApi::start(&[]).await;
  let session = home.thread_session("slack-event-write", TS).await;
  home.store_summon(&session.id, TS, TS, "U_ALLOWED").await;
  api.set_thread_messages(vec![json!({"ts": TS, "user": "U_ALLOWED", "text": "summon"})]);
  let adapter: Arc<dyn ThreadAdapter> =
    Arc::new(SlackThreadAdapter::with_client(Arc::clone(&home.features), Arc::clone(&api.client)));
  let fault = charliebot_store::write_faults::inject_chat_append_fault(
    &home.features.store,
    SLACK.reply_event_type,
    &[&session.id],
    1,
    5,
  );

  let first = crate::test_support::post_reply_with_request_id(
    &adapter,
    &home.handles,
    &session.id,
    "post before event write",
    Some("write-request"),
  )
  .await;
  assert!(first.is_err());
  assert_eq!(fault.hits(), [Hit::Failed]);
  drop(fault);

  let second = crate::test_support::post_reply_with_request_id(
    &adapter,
    &home.handles,
    &session.id,
    "post before event write",
    Some("write-request"),
  )
  .await
  .unwrap();

  assert_eq!(second["posted"], true);
  assert_eq!(api.posts().len(), 1);
  let replies = home.features.store.load_chat_events_sync(&session.id).unwrap();
  assert_eq!(replies.iter().filter(|event| event["type"] == SLACK.reply_event_type).count(), 1);
}

#[tokio::test]
async fn retry_of_a_partial_slack_reply_posts_only_the_missing_segment() {
  let home = Home::new();
  let api = FakeApi::start(&[]).await;
  let session = home.thread_session("slack-partial", TS).await;
  home.store_summon(&session.id, TS, TS, "U_ALLOWED").await;
  let adapter: Arc<dyn ThreadAdapter> =
    Arc::new(SlackThreadAdapter::with_client(Arc::clone(&home.features), Arc::clone(&api.client)));
  let segment = "x".repeat(SLACK.max_post_chars);
  let text = format!("{segment}y");
  api.set_thread_messages(vec![
    json!({"ts": TS, "user": "U_ALLOWED", "text": "summon"}),
    json!({
      "ts": "1700000000.000001",
      "user": "U_BOT",
      "bot_id": "B_BOT",
      "text": segment,
      "metadata": {
        "event_type": "charliebot_post",
        "event_payload": {"key": "partial-request#1", "session_id": session.id}
      },
    }),
  ]);

  let reply = crate::test_support::post_reply_with_request_id(
    &adapter,
    &home.handles,
    &session.id,
    &text,
    Some("partial-request"),
  )
  .await
  .unwrap();

  assert_eq!(reply["chunks"], 2);
  assert_eq!(api.posts().len(), 1);
  assert_eq!(api.posts()[0]["text"], "y");
}

const COLLEAGUE: &str = "U_COLLEAGUE";
const LATER_TS: &str = "1700000000.000200";

fn colleague_mention() -> Value {
  json!({"type": "app_mention", "user": COLLEAGUE, "channel": "C_TEST", "ts": TS})
}

#[tokio::test]
async fn other_mention_in_a_thread_with_the_operator_starts_a_summon_that_records_its_sender() {
  // Typed, then posted by an app in the colleague's account (the field names Slack sends on such a post).
  let mut posted_by_app = colleague_mention();
  posted_by_app["app_id"] = json!("A_TEST");
  posted_by_app["mcp_app"] = json!({});
  posted_by_app["app_attribution"] = json!({"type": "mcp", "name": "TestApp"});
  for mention in [colleague_mention(), posted_by_app] {
    assert_colleague_mention_summons(mention).await;
  }
}

async fn assert_colleague_mention_summons(mention: Value) {
  let home = Home::new();
  let api = FakeApi::start(&[]).await;
  api.set_member_pages(&[&["U_ALLOWED"]]);
  api.set_thread_messages(vec![json!({"ts": TS, "user": COLLEAGUE, "text": "<@U_ALLOWED> help"})]);
  let expected_id = summon_session_id("T_TEST", "C_TEST", TS);

  let accepted =
    handle_app_mention(&mention, Some(TEAM), &home.handles, Arc::clone(&api.client)).await.unwrap();

  assert_eq!(accepted.as_deref(), Some(expected_id.as_str()));
  wait_until(|| home.launches().len() == 1).await;
  let events = home
    .features
    .store
    .load_chat_events_sync(&expected_id)
    .unwrap()
    .iter()
    .map(ChatEvent::to_value)
    .collect::<Vec<_>>();
  let summon = events
    .iter()
    .find(|event| event.get("slack").is_some())
    .expect("the colleague mention is persisted");
  assert_eq!(summon["slack"]["sender_user_id"], COLLEAGUE);
  assert_eq!(summon["slack"]["sender_role"], "other", "intake's verdict is the turn's sender role");
}

#[tokio::test]
async fn colleague_mention_in_a_channel_without_the_operator_starts_no_summon() {
  let home = Home::new();
  let api = FakeApi::start(&[]).await;
  api.set_member_pages(&[&["U_OTHER"]]);
  api.set_thread_messages(vec![json!({"ts": TS, "user": COLLEAGUE, "text": "<@U_ALLOWED> help"})]);

  let accepted =
    handle_app_mention(&colleague_mention(), Some(TEAM), &home.handles, Arc::clone(&api.client))
      .await
      .unwrap();

  assert_eq!(accepted, None);
  assert!(
    home
      .features
      .store
      .get_session(&summon_session_id("T_TEST", "C_TEST", TS))
      .await
      .unwrap()
      .is_none()
  );
  assert!(home.launches().is_empty());
}

#[tokio::test]
async fn a_failed_colleague_summon_admission_sends_one_owner_dm_and_starts_no_summon() {
  let home = Home::new();
  let api = FakeApi::start(&[]).await;
  api.set_members_error(json!({"ok": false, "error": "missing_scope", "needed": "mpim:read"}));

  let accepted =
    handle_app_mention(&colleague_mention(), Some(TEAM), &home.handles, Arc::clone(&api.client))
      .await
      .unwrap();

  assert_eq!(accepted, None);
  assert!(
    home
      .features
      .store
      .get_session(&summon_session_id("T_TEST", "C_TEST", TS))
      .await
      .unwrap()
      .is_none()
  );
  assert!(home.launches().is_empty());
  let dms = home.owner_dms();
  assert_eq!(dms.len(), 1, "one owner DM reports the failed admission: {dms:?}");
  for expected in
    ["colleague message admission", "C_TEST", TS, COLLEAGUE, "missing_scope", "mpim:read"]
  {
    assert!(dms[0].contains(expected), "owner DM lacks {expected}: {}", dms[0]);
  }
}

#[tokio::test]
async fn backfill_arms_a_follow_only_for_an_admitted_colleague_thread() {
  let api = FakeApi::start(&[]).await;
  let home = Home::with_api(&api);
  let later = recent_ts(200);
  let session_id = summon_session_id("T_TEST", "C_TEST", TS);
  home.thread_session(&session_id, TS).await;
  let triggers = home.handles.triggers.clone();
  api.set_thread_messages(vec![json!({"ts": TS, "user": COLLEAGUE, "text": "help"})]);

  api.set_member_pages(&[&["U_OTHER"]]);
  let armed =
    backfill_followed_threads(&home.handles, Arc::clone(&api.client), &mut Default::default())
      .await
      .unwrap();
  assert_eq!(armed, 0, "an unread colleague message that is not admitted arms nothing");
  assert!(triggers.list_triggers(&session_id).await.unwrap().is_empty());

  api.set_member_pages(&[&["U_ALLOWED"]]);
  api.set_thread_messages(vec![
    json!({"ts": TS, "user": "U_ALLOWED", "text": "status?"}),
    json!({"ts": later, "user": COLLEAGUE, "text": "help"}),
  ]);
  let armed =
    backfill_followed_threads(&home.handles, Arc::clone(&api.client), &mut Default::default())
      .await
      .unwrap();
  assert_eq!(armed, 1, "an admitted colleague message arms the follow");
  assert_eq!(triggers.list_triggers(&session_id).await.unwrap().len(), 1);
}

#[tokio::test]
async fn unhandled_event_drops_with_no_side_effects() {
  for event in [
    json!({"type": "app_mention", "user": "U_OTHER", "channel": "C_TEST", "ts": TS}),
    json!({"type": "message", "user": "U_ALLOWED", "channel": "C_TEST", "ts": TS}),
  ] {
    let home = Home::new();
    let api = FakeApi::start(&[]).await;
    assert_eq!(
      handle_app_mention(&event, Some(TEAM), &home.handles, Arc::clone(&api.client)).await.unwrap(),
      None
    );
    // An other person's mention reads the channel's members before it is dropped; a plain message reads nothing.
    if event["type"] == "message" {
      assert!(api.calls().is_empty());
    }
    assert!(
      home
        .features
        .store
        .get_session(&summon_session_id("T_TEST", "C_TEST", TS))
        .await
        .unwrap()
        .is_none()
    );
  }
}

#[tokio::test]
async fn remove_reaction_treats_no_reaction_as_success() {
  let api = FakeApi::start(&[]).await;
  api.set_no_reaction();

  let response = api.client.remove_reaction("C_TEST", ACCEPTANCE_REACTION, TS).await.unwrap();

  assert_eq!(response, json!({"ok": false, "error": "no_reaction"}));
}

#[tokio::test]
async fn a_thread_message_arms_the_follow_trigger() {
  let home = Home::new();
  let api = FakeApi::start(&[]).await;
  let cases =
    [(TS, None, "1700000000.000200"), ("1700000000.000150", Some(TS), "1700000000.000250")];
  for (thread_ts, read_point, message_ts) in cases {
    api.set_thread_messages(vec![
      json!({"user": "U_ALLOWED", "ts": message_ts, "text": "follow up"}),
    ]);
    let session_id = summon_session_id("T_TEST", "C_TEST", thread_ts);
    home.thread_session(&session_id, thread_ts).await;
    if let Some(read_point) = read_point {
      home.listen_thread(&session_id, thread_ts, Some(read_point)).await;
    }
    let event = json!({
      "type": "message",
      "channel": "C_TEST",
      "user": "U_ALLOWED",
      "thread_ts": thread_ts,
      "ts": message_ts,
    });

    let armed =
      listener_intake::handle_message(&event, Some(TEAM), &home.handles, Arc::clone(&api.client))
        .await
        .unwrap();

    assert_eq!(armed.as_deref(), Some(session_id.as_str()));
    let triggers = home.handles.triggers.clone();
    let records = triggers.list_triggers(&session_id).await.unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].message, "slack-thread-follow");
  }
}

#[tokio::test]
async fn read_thread_over_the_real_client_returns_every_message_with_its_author() {
  let home = Home::new();
  let api = FakeApi::start(&[]).await;
  api.set_thread_messages(vec![
    json!({"type": "message", "user": "U_ALLOWED", "ts": "1700000000.000200", "text": "hi"}),
    json!({"type": "message", "subtype": "bot_message", "bot_id": "B_TEST", "ts": "1700000000.000300", "text": "bot"}),
    json!({"type": "message", "user": "U_OTHER", "ts": "1700000000.000400", "text": "lurker"}),
    json!({"type": "message", "user": "U_ALLOWED", "ts": "1700000000.000500", "text": "sent by an app",
      "app_id": "A_TEST", "app_attribution": {"type": "mcp"}}),
    json!({"type": "message", "user": "U_OTHER", "ts": "1700000000.000600", "text": "also by an app",
      "app_id": "A_TEST", "app_attribution": {"type": "mcp"}}),
  ]);
  let adapter =
    SlackThreadAdapter::with_client(Arc::clone(&home.features), Arc::clone(&api.client));
  let config = home.features.config.get().unwrap();
  let origin = json!({"team_id": "T_TEST", "channel_id": "C_TEST", "thread_ts": TS});
  let messages = adapter.read_thread(&origin, &config).await.unwrap();

  assert_eq!(
    messages,
    [
      ThreadMessage {
        author_name: None,
        id: "1700000000.000200".to_string(),
        user: Some("U_ALLOWED".to_string()),
        text: "hi".to_string(),
        created_at: None,
        metadata: None,
        bot_id: None,
      },
      ThreadMessage {
        author_name: None,
        id: "1700000000.000300".to_string(),
        user: None,
        text: "bot".to_string(),
        created_at: None,
        metadata: None,
        bot_id: Some("B_TEST".to_string()),
      },
      ThreadMessage {
        author_name: None,
        id: "1700000000.000400".to_string(),
        user: Some("U_OTHER".to_string()),
        text: "lurker".to_string(),
        created_at: None,
        metadata: None,
        bot_id: None,
      },
      ThreadMessage {
        author_name: None,
        id: "1700000000.000500".to_string(),
        user: Some("U_ALLOWED".to_string()),
        text: "sent by an app".to_string(),
        created_at: None,
        metadata: None,
        bot_id: Some("A_TEST".to_string()),
      },
      ThreadMessage {
        author_name: None,
        id: "1700000000.000600".to_string(),
        user: Some("U_OTHER".to_string()),
        text: "also by an app".to_string(),
        created_at: None,
        metadata: None,
        bot_id: None,
      },
    ]
  );
  let call = api.calls().into_iter().find(|call| call.1 == "/api/conversations.replies").unwrap();
  assert_eq!(call.0, "GET");
  assert_eq!(
    call.2,
    json!({"channel": "C_TEST", "ts": TS, "include_all_metadata": "true", "limit": "100"})
  );
}

#[tokio::test]
async fn read_point_persists_through_the_listener_file() {
  let home = Home::new();
  let session = home.thread_session("synthetic-fixture-session", TS).await;
  home.listen_thread(&session.id, TS, Some("1700000000.000050")).await;

  assert_eq!(home.read_point(TS).as_deref(), Some("1700000000.000050"));
}

#[tokio::test]
async fn thread_message_guard_chain_drops() {
  let home = Home::new();
  let api = FakeApi::start(&[]).await;
  let session_id = summon_session_id("T_TEST", "C_TEST", TS);
  home.thread_session(&session_id, TS).await;
  home.listen_thread(&session_id, TS, Some(TS)).await;
  for event in [
    json!({
      "type": "message", "subtype": "message_changed", "user": "U_ALLOWED",
      "channel": "C_TEST", "thread_ts": TS, "ts": "1700000000.000200",
    }),
    json!({
      "type": "message", "subtype": "message_deleted", "user": "U_ALLOWED",
      "channel": "C_TEST", "thread_ts": TS, "ts": "1700000000.000200",
    }),
    json!({"type": "message", "user": "U_ALLOWED", "channel": "C_TEST", "thread_ts": TS, "ts": TS}),
    json!({"type": "message", "user": "U_ALLOWED", "channel": "C_TEST", "thread_ts": TS,
      "ts": "1700000000.000040"}),
  ] {
    let landed =
      listener_intake::handle_message(&event, Some(TEAM), &home.handles, Arc::clone(&api.client))
        .await
        .unwrap();
    assert_eq!(landed, None);
  }
  let triggers = home.handles.triggers.clone();
  assert!(triggers.list_triggers(&session_id).await.unwrap().is_empty());
  // A drop posts and reads nothing; the only call is the bot's identity, which the own-post check reads once per client.
  assert!(api.calls().iter().all(|call| call.1 == "/api/auth.test"), "{:?}", api.calls());
}

#[tokio::test]
async fn reply_gate_refuses_the_stale_thread_and_records_only_the_refusal() {
  let home = Home::new();
  let api = FakeApi::start(&[]).await;
  let session = home.thread_session("synthetic-stale-session", TS).await;
  home.listen_thread(&session.id, TS, Some("1700000000.000050")).await;
  home.store_summon(&session.id, TS, "1700000000.000050", "U_ALLOWED").await;
  api.set_thread_messages(vec![
    json!({"user": "U_ALLOWED", "ts": "1700000000.000050", "text": "the summon itself"}),
    json!({"user": "U_ALLOWED", "ts": "1700000000.000110", "text": "new follow up"}),
  ]);
  let events_before = home.features.store.load_chat_events_sync(&session.id).unwrap();

  let adapter: Arc<dyn ThreadAdapter> =
    Arc::new(SlackThreadAdapter::with_client(Arc::clone(&home.features), Arc::clone(&api.client)));
  let error = thread_entry::post_reply_to_thread(
    &adapter,
    &home.handles,
    &session.id,
    "reply",
    None,
    None,
    None,
    &[],
    None,
    None,
  )
  .await
  .unwrap_err();

  assert_eq!(error.status, StatusCode::PRECONDITION_FAILED);
  let ThreadDetail::Structured(detail) = error.detail else {
    panic!("stale thread has a structured refusal")
  };
  assert_eq!(detail["error"], "stale_thread");
  assert_eq!(detail["read_point_ts"], "1700000000.000050");
  assert_eq!(detail["new_messages"][0]["ts"], "1700000000.000110");
  assert!(api.posts().is_empty());
  let events_after = home.features.store.load_chat_events_sync(&session.id).unwrap();
  assert_eq!(
    events_after.len(),
    events_before.len() + 1,
    "the refusal is the session's one new record"
  );
  assert_eq!(events_after.last().unwrap()["type"], charliebot_core::event_types::ASSISTANT_ERROR);
  assert_eq!(events_after.last().unwrap()["thread"], TS, "For you pairs the reply by this thread");
}

/// The reported failure end to end: another person started the thread, and the operator's `@` summoned the
/// session in it. A round claims the summon, and the reply to that summon posts through the Slack adapter.
#[tokio::test]
async fn operator_summons_in_an_outsiders_thread_and_the_reply_posts() {
  let home = Home::new();
  let api = FakeApi::start(&[]).await;
  let root = "1796837810.527979";
  let summon = "1796893379.121889";
  api.set_thread_messages(vec![
    json!({"user": "U_OUTSIDER", "ts": root, "text": "question from another person"}),
    json!({"user": "U_ALLOWED", "ts": summon, "text": "<@U_BOT> answer this"}),
  ]);
  let mention = json!({"type": "app_mention", "user": "U_ALLOWED", "channel": "C_TEST", "ts": summon, "thread_ts": root});

  let session_id = handle_app_mention(&mention, Some(TEAM), &home.handles, Arc::clone(&api.client))
    .await
    .unwrap()
    .expect("the operator's mention summons the session");
  wait_until(|| {
    home.launches().len() == 1 && api.calls().iter().any(|call| call.1 == "/api/reactions.add")
  })
  .await;
  let events = home
    .features
    .store
    .load_chat_events_sync(&session_id)
    .unwrap()
    .iter()
    .map(ChatEvent::to_value)
    .collect::<Vec<_>>();
  let summon_event =
    events.iter().find(|event| event.get("slack").is_some()).expect("the mention is persisted");
  let summon_id = summon_event["id"].as_str().expect("a stored event carries its id");
  let started = summon_event["timestamp"].as_str().expect("a stored event carries its timestamp");
  home.launch_run(&session_id, "summon-run", &[summon_id], started);

  let adapter: Arc<dyn ThreadAdapter> =
    Arc::new(SlackThreadAdapter::with_client(Arc::clone(&home.features), Arc::clone(&api.client)));
  crate::thread_entry::post_reply_to_thread(
    &adapter,
    &home.handles,
    &session_id,
    "the answer",
    None,
    None,
    None,
    &[],
    None,
    None,
  )
  .await
  .expect("the reply to the operator's summon posts");

  assert_eq!(api.posts().len(), 1);
  assert_eq!(api.posts()[0]["thread_ts"], root);
}

/// An app_mention whose inner event has no team field, as Slack sends it. The envelope's `team_id` names the
/// workspace, and the mention is summoned from the socket frame.
#[tokio::test]
async fn envelope_team_id_admits_a_mention_whose_inner_event_has_no_team() {
  let home = Home::new();
  let frame = concat!(
    r#"{"type":"events_api","envelope_id":"env-1","payload":{"team_id":"T_TEST","event":"#,
    r#"{"type":"app_mention","user":"U_ALLOWED","channel":"C_TEST","ts":"1700000000.000100","text":"hi"}}}"#,
  );
  let api = FakeApi::start(&[SocketPlan::Deliver(frame)]).await;
  let task = tokio::spawn(run_listener_loop_with_initial_backoff(
    Arc::clone(&home.handles),
    Arc::clone(&api.client),
    Settings::default(),
    Duration::ZERO,
  ));
  let expected_id = summon_session_id("T_TEST", "C_TEST", TS);
  wait_until(|| home.launches().len() == 1).await;

  let metadata = home.features.store.get_session(&expected_id).await.unwrap().unwrap();
  let origin = crate::platforms::slack::metadata::slack_origin(&metadata).unwrap().unwrap();
  assert_eq!(
    (origin.team_id.as_str(), origin.channel_id.as_str(), origin.thread_ts.as_str()),
    ("T_TEST", "C_TEST", TS)
  );
  assert!(home.owner_dms().is_empty());
  task.abort();
  assert!(task.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn a_listed_mention_without_an_envelope_team_sends_one_owner_dm_and_starts_no_summon() {
  let home = Home::new();
  let api = FakeApi::start(&[]).await;

  let error =
    handle_app_mention(&mention(), None, &home.handles, Arc::clone(&api.client)).await.unwrap_err();
  assert_eq!(error.to_string(), "Slack event envelope has no team_id");
  let dms = home.owner_dms();
  assert_eq!(dms.len(), 1, "{dms:?}");
  for expected in
    ["app_mention handler", "C_TEST", TS, "U_ALLOWED", "Slack event envelope has no team_id"]
  {
    assert!(dms[0].contains(expected), "{}", dms[0]);
  }
  assert!(home.launches().is_empty());
}

#[tokio::test]
async fn a_colleague_mention_without_an_envelope_team_sends_one_owner_dm() {
  let home = Home::new();
  let api = FakeApi::start(&[]).await;

  let result =
    handle_app_mention(&colleague_mention(), None, &home.handles, Arc::clone(&api.client)).await;
  assert!(result.is_err());
  let dms = home.owner_dms();
  assert_eq!(dms.len(), 1, "{dms:?}");
  assert!(dms[0].contains("app_mention handler") && dms[0].contains(COLLEAGUE), "{}", dms[0]);
}

#[tokio::test]
async fn an_unlisted_mention_without_an_envelope_team_is_refused_with_one_owner_dm() {
  // A stranger's mention may land in a listened place, so its team id is needed to find one; without it the mention
  // fails loudly like any other, and the owner hears of it.
  let home = Home::new();
  let api = FakeApi::start(&[]).await;
  let event = json!({"type": "app_mention", "user": "U_STRANGER", "channel": "C_TEST", "ts": TS});

  let error =
    handle_app_mention(&event, None, &home.handles, Arc::clone(&api.client)).await.unwrap_err();
  assert_eq!(error.to_string(), "Slack event envelope has no team_id");
  let dms = home.owner_dms();
  assert_eq!(dms.len(), 1, "{dms:?}");
  assert!(dms[0].contains("app_mention handler"), "{}", dms[0]);
}

#[tokio::test]
async fn listener_cancel_skips_the_close_wait() {
  let home = Home::new();
  let api = FakeApi::start(&[SocketPlan::Hold]).await;
  let task = tokio::spawn(run_listener_loop(
    Arc::clone(&home.handles),
    Arc::clone(&api.client),
    Settings::default(),
  ));
  api.wait_for_sockets(1).await;

  let started = Instant::now();
  task.abort();
  assert!(task.await.unwrap_err().is_cancelled());
  assert!(started.elapsed() < CLOSE_TIMEOUT, "cancel took {:?}", started.elapsed());
}

#[tokio::test]
async fn listener_reconnects_within_three_seconds_after_disconnect() {
  let home = Home::new();
  let api = FakeApi::start(&[SocketPlan::Disconnect, SocketPlan::Hold]).await;
  let task = tokio::spawn(run_listener_loop_with_initial_backoff(
    Arc::clone(&home.handles),
    Arc::clone(&api.client),
    Settings::default(),
    Duration::ZERO,
  ));
  api.wait_for_sockets(2).await;
  let times = api.socket_times();

  assert!(times[1].duration_since(times[0]) < Duration::from_secs(3));
  assert_eq!(api.open_calls(), 2);
  task.abort();
  assert!(task.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn listener_reconnects_after_a_dropped_connection() {
  let home = Home::new();
  let api = FakeApi::start(&[SocketPlan::Drop, SocketPlan::Hold]).await;
  let task = tokio::spawn(run_listener_loop_with_initial_backoff(
    Arc::clone(&home.handles),
    Arc::clone(&api.client),
    Settings::default(),
    Duration::ZERO,
  ));
  api.wait_for_sockets(2).await;
  assert_eq!(api.open_calls(), 2);
  task.abort();
  assert!(task.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn listener_retries_a_failed_apps_connections_open() {
  let home = Home::new();
  let api = FakeApi::start(&[SocketPlan::Hold]).await;
  api.set_open_failures(1);
  let started = Instant::now();
  let task = tokio::spawn(run_listener_loop_with_initial_backoff(
    Arc::clone(&home.handles),
    Arc::clone(&api.client),
    Settings::default(),
    Duration::ZERO,
  ));
  api.wait_for_sockets(1).await;

  assert_eq!(api.open_calls(), 2);
  assert!(started.elapsed() < Duration::from_secs(3));
  task.abort();
  assert!(task.await.unwrap_err().is_cancelled());
}

#[test]
fn the_slack_platform_name_is_a_thread_platform_key() {
  // The platform name is a thread-platform key.
  assert!(charliebot_core::event_types::THREAD_PLATFORM_KEYS.contains(&SLACK.name));
}

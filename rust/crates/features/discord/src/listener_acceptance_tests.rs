//! The acceptance cases of a Discord listened place: a whole text channel, a thread, the session's own posts, an `@` in a
//! channel, the backfill window at connect, the batch wake, a bot's post under the turn rule, and the attach of a link.
//! Each case feeds the listener the `MESSAGE_CREATE` payload the gateway sends (`handle_message_create`), and the REST
//! answers the fake serves. Snowflakes that the backfill window reads are the current time (`recent_snowflake`); the
//! places an old message sits in are fixed ids from 2021, which the window does not reach.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::http::StatusCode;
use charliebot_chat_threads::listener::arrival::home_of;
use charliebot_chat_threads::listener::attach::attach;
use charliebot_chat_threads::listener::own_post;
use charliebot_chat_threads::listener::reply::stored_message_id;
use charliebot_chat_threads::listener::turn;
use charliebot_compat::http_client::{self, Settings};
use charliebot_core::run_token::RunTokenClaims;
use charliebot_registry::caller::CallerIdentity;
use charliebot_registry::colleague_gate::refuse_colleague_work;
use charliebot_store::listener_files::{self, ListenerFile};
use charliebot_store::metadata::{TaskProfile, UtcDateTime};
use charliebot_store::trigger_files::TriggerStatus;
use charliebot_store::{CreateTask, TaskCaller};
use charliebot_triggers::triggers::TriggerManager;
use serde_json::{Map, Value, json};

use crate::discord_client::{DiscordClient, nonce_of};
use crate::discord_listener::{handle_message_create, listener_adapter};
use crate::listener_intake::backfill_on_connect;
use crate::test_support::{ALLOWED_USER, Home, OTHER_USER, TEST_TOKEN};
use crate::thread_contract::DISCORD;

const GUILD: &str = "900000000000000010";
/// The text channel a whole-channel listener holds.
const PARENT: &str = "900000000000000020";
/// A thread of `PARENT` that a session listens to.
const THREAD: &str = "900000000000000030";
/// A thread of `PARENT` that no listener holds.
const THREAD_OLD: &str = "900000000000000031";
/// A second listened thread of `PARENT`.
const THREAD_OTHER: &str = "900000000000000032";
/// The bot that answers in the places, and whose `@` the listener takes.
const BOT_USER: &str = "600000000000000001";
/// An alert bot that posts into the places.
const ALERT_BOT: &str = "800000000000000001";
/// The listener file key of the whole `PARENT` channel.
const CHANNEL_KEY: &str = "900000000000000010-900000000000000020";

/// A Snowflake id `offset` after the current time, which the backfill window reads as recent.
fn recent_snowflake(offset: u64) -> String {
  let now_millis =
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).expect("the clock is after 1970").as_millis()
      as u64;
  (((now_millis - 1_420_070_400_000) << 22) + offset).to_string()
}

fn settings() -> Settings {
  Settings { https_proxy: None, no_proxy: Some("127.0.0.1,localhost".to_string()), cert_file: None }
}

/// The REST client the listener reads and posts through, on the fake's base.
fn discord_client(home: &Home) -> Arc<DiscordClient> {
  let http = http_client::client(&settings()).expect("the HTTP client builds");
  Arc::new(DiscordClient::new(http, home.api.clone(), TEST_TOKEN.to_string()))
}

/// The channel and thread objects the places answer `GET /channels/{id}` with: a text channel and its threads.
fn describe_places(home: &Home) {
  let mut fake = home.fake();
  fake.channel_objects.insert(PARENT.to_string(), json!({"id": PARENT, "type": 0, "name": "general"}));
  for thread in [THREAD, THREAD_OLD, THREAD_OTHER] {
    fake
      .channel_objects
      .insert(thread.to_string(), json!({"id": thread, "type": 11, "name": "release-thread", "parent_id": PARENT}));
  }
}

/// A session that listens to no place yet.
async fn plain_session(home: &Home, session_id: &str) {
  let request = CreateTask {
    request_id: format!("plain-{session_id}"),
    task_parent_id: None,
    profile: TaskProfile::Manager,
    task: None,
    name: Some(format!("session {session_id}")),
    backend: None,
    group: None,
    session_id: Some(session_id.to_string()),
  };
  home.features.store.create_task(request, TaskCaller::System, Map::new()).await.expect("the session is created");
}

/// Writes the listener file of `thread` for `session_id`, with its read point when given, as an attach writes it. The
/// session opened no `@` in the thread, so its roster does not gate the thread's messages.
async fn listen_thread(home: &Home, session_id: &str, thread: &str, read_point: Option<&str>) {
  plain_session(home, session_id).await;
  let root = home_of(&home.features).expect("the home resolves");
  let read_points =
    read_point.map(|point| BTreeMap::from([(thread.to_string(), point.to_string())])).unwrap_or_default();
  let file = ListenerFile { session_id: session_id.to_string(), label: "Discord thread".to_string(), read_points };
  let guard = home.features.store.control_lock().await;
  listener_files::write_listener(&root, DISCORD.name, &format!("{CHANNEL_KEY}-{thread}"), &file, &guard)
    .expect("the thread listener writes");
}

/// Writes the listener file of the whole `PARENT` channel for `session_id`, with its top-level read point when given.
async fn listen_channel(home: &Home, session_id: &str, read_point: Option<&str>) {
  let root = home_of(&home.features).expect("the home resolves");
  let read_points = read_point.map(|point| BTreeMap::from([(String::new(), point.to_string())])).unwrap_or_default();
  let file = ListenerFile { session_id: session_id.to_string(), label: "Discord #general".to_string(), read_points };
  let guard = home.features.store.control_lock().await;
  listener_files::write_listener(&root, DISCORD.name, CHANNEL_KEY, &file, &guard).expect("the channel listener writes");
}

/// A `MESSAGE_CREATE` payload in a channel or thread: the author, whether it is a bot, and the text.
fn message(id: &str, channel: &str, author: &str, bot: bool, content: &str) -> Value {
  json!({
    "id": id,
    "guild_id": GUILD,
    "channel_id": channel,
    "author": {"id": author, "username": "synthetic", "bot": bot},
    "type": 0,
    "content": content,
    "timestamp": "2026-12-04T00:00:00Z",
    "mentions": [],
  })
}

/// The gateway's payload of a message that `@`s the bot.
fn mention(id: &str, channel: &str, content: &str) -> Value {
  let mut payload = message(id, channel, ALLOWED_USER, false, content);
  payload["mentions"] = json!([{"id": BOT_USER, "username": "bot", "bot": true}]);
  payload
}

/// Handles one gateway payload as the listener does, with the bot as the mention's target.
async fn handle(home: &Home, payload: &Value) -> Option<String> {
  handle_message_create(payload, &home.features, discord_client(home), BOT_USER).await.expect("the payload is handled")
}

/// The chat log of `session_id`, as one string.
fn stored(home: &Home, session_id: &str) -> String {
  home
    .features
    .store
    .load_chat_events_sync(session_id)
    .expect("the chat log reads")
    .iter()
    .map(|event| event.to_value().to_string())
    .collect()
}

/// The stored event whose content ends with `text`: an arrival's content is its author's id, then the text.
fn stored_event(home: &Home, session_id: &str, text: &str) -> Value {
  home
    .features
    .store
    .load_chat_events_sync(session_id)
    .expect("the chat log reads")
    .iter()
    .map(|event| event.to_value())
    .find(|value| value.get("content").and_then(Value::as_str).is_some_and(|content| content.ends_with(text)))
    .unwrap_or_else(|| panic!("{text:?} is stored for {session_id}: {}", stored(home, session_id)))
}

/// Writes the manager run record of a turn that received `input_id`: the input is claimed, as a round claims it.
fn receive_input(home: &Home, session_id: &str, run_id: &str, input_id: &str) {
  let path = home.features.store.run_metadata_path(session_id, run_id);
  std::fs::create_dir_all(path.parent().expect("the run record has a parent")).expect("the run directory");
  let run = json!({
    "id": run_id,
    "session_id": session_id,
    "kind": "manager_turn",
    "input_event_ids": [input_id],
    "started_at": UtcDateTime::now().to_str(),
  });
  std::fs::write(&path, run.to_string()).expect("the run record writes");
}

/// The pending follow wakes of `session_id`.
async fn pending_follow_wakes(home: &Home, session_id: &str) -> usize {
  let manager = home.features.startup.require::<Arc<TriggerManager>>().expect("the trigger manager is registered");
  manager
    .list_triggers(session_id)
    .await
    .expect("the triggers list")
    .iter()
    .filter(|trigger| trigger.status == TriggerStatus::Pending && trigger.message == "discord-thread-follow")
    .count()
}

#[tokio::test]
async fn a_channel_listener_takes_top_level_posts_bot_posts_and_replies_in_threads_no_listener_holds() {
  let home = Home::new(true).await;
  describe_places(&home);
  plain_session(&home, "s-channel").await;
  listen_channel(&home, "s-channel", None).await;
  let events = [
    message(&recent_snowflake(1), PARENT, ALLOWED_USER, false, "top-level post"),
    message(&recent_snowflake(2), PARENT, ALERT_BOT, true, "bot post"),
    message(&recent_snowflake(3), THREAD_OLD, OTHER_USER, false, "reply in an unlistened thread"),
  ];

  for event in &events {
    assert_eq!(handle(&home, event).await.as_deref(), Some("s-channel"), "{event}");
  }
  let stored = stored(&home, "s-channel");
  for text in ["top-level post", "bot post", "reply in an unlistened thread"] {
    assert!(stored.contains(text), "{text} lands in the channel listener: {stored}");
  }
}

#[tokio::test]
async fn a_listened_place_skips_its_sessions_own_posts_and_takes_another_sessions() {
  let home = Home::new(true).await;
  describe_places(&home);
  plain_session(&home, "s-channel").await;
  listen_channel(&home, "s-channel", None).await;
  own_post::record_post(&home.features, &DISCORD, &nonce_of("reply#1"), "s-channel")
    .await
    .expect("the own post records");
  own_post::record_post(&home.features, &DISCORD, &nonce_of("reply#2"), "s-other").await.expect("the post records");
  // The gateway echoes a post with the nonce it was sent with.
  let mut own = message(&recent_snowflake(1), PARENT, ALERT_BOT, true, "my own reply");
  own["nonce"] = json!(nonce_of("reply#1"));
  let mut other = message(&recent_snowflake(2), PARENT, ALERT_BOT, true, "another session's post");
  other["nonce"] = json!(nonce_of("reply#2"));

  assert_eq!(handle(&home, &own).await, None, "the session's own post never wakes it");
  assert_eq!(handle(&home, &other).await.as_deref(), Some("s-channel"));
  let stored = stored(&home, "s-channel");
  assert!(!stored.contains("my own reply"), "the session's own post is not taken: {stored}");
  assert!(stored.contains("another session's post"), "another session's post is taken: {stored}");
}

#[tokio::test]
async fn an_at_in_a_listened_channel_lands_in_the_listener_and_opens_no_session() {
  let home = Home::new(true).await;
  describe_places(&home);
  plain_session(&home, "s-channel").await;
  listen_channel(&home, "s-channel", None).await;
  let sessions_before = home.features.store.load_session_metas(None).unwrap().len();

  let answered = handle(&home, &mention(&recent_snowflake(10), PARENT, "<@600000000000000001> please answer")).await;

  assert_eq!(answered.as_deref(), Some("s-channel"), "the listening session answers the @");
  assert_eq!(home.features.store.load_session_metas(None).unwrap().len(), sessions_before, "no session opens");
  assert!(stored(&home, "s-channel").contains("please answer"), "the @ lands in the listener");
}

#[tokio::test]
async fn a_thread_listener_backfills_at_connect_only_when_its_newest_message_is_in_the_window() {
  let home = Home::new(true).await;
  describe_places(&home);
  listen_thread(&home, "s-recent", THREAD, Some("999")).await;
  listen_thread(&home, "s-old", THREAD_OLD, Some("999")).await;
  home
    .fake()
    .channels
    .insert(THREAD.to_string(), vec![message(&recent_snowflake(10), THREAD, OTHER_USER, false, "recent reply")]);
  home
    .fake()
    .channels
    .insert(THREAD_OLD.to_string(), vec![message("900000000000000100", THREAD_OLD, OTHER_USER, false, "old reply")]);

  let client = discord_client(&home);
  let adapter = listener_adapter(&home.features, client.as_ref().clone());
  let landed = backfill_on_connect(&adapter, &home.features, &client).await.unwrap();

  assert_eq!(landed, 1, "only the thread whose newest message is in the window lands");
  assert!(stored(&home, "s-recent").contains("recent reply"), "the recent thread is backfilled");
  assert!(!stored(&home, "s-old").contains("old reply"), "a thread older than the window is not backfilled");
}

#[tokio::test]
async fn a_batch_of_thread_messages_arms_one_wake_and_an_own_post_arms_none() {
  let home = Home::new(true).await;
  describe_places(&home);
  listen_thread(&home, "s-batch", THREAD, Some("999")).await;
  listen_thread(&home, "s-quiet", THREAD_OTHER, Some("999")).await;
  own_post::record_post(&home.features, &DISCORD, &nonce_of("reply#9"), "s-quiet").await.expect("the post records");

  for offset in [20, 21, 22] {
    let payload = message(&recent_snowflake(offset), THREAD, OTHER_USER, false, "a colleague's message");
    assert_eq!(handle(&home, &payload).await.as_deref(), Some("s-batch"));
  }
  let mut own = message(&recent_snowflake(30), THREAD_OTHER, ALERT_BOT, true, "the session's own reply");
  own["nonce"] = json!(nonce_of("reply#9"));
  assert_eq!(handle(&home, &own).await, None);

  assert_eq!(pending_follow_wakes(&home, "s-batch").await, 1, "a batch arms one wake");
  assert_eq!(pending_follow_wakes(&home, "s-quiet").await, 0, "an own post arms no wake");
}

#[tokio::test]
async fn a_bot_post_in_a_thread_no_person_wrote_in_stores_its_marker_and_is_a_full_turn() {
  let home = Home::new(true).await;
  describe_places(&home);
  listen_thread(&home, "s-alert", THREAD, Some("999")).await;
  let session = "s-alert".to_string();
  turn::gate_step(Arc::clone(&home.features)).await.expect("the listener turn gate registers");
  let post = message(&recent_snowflake(1), THREAD, ALERT_BOT, true, "alert fired");

  assert_eq!(handle(&home, &post).await.as_deref(), Some(session.as_str()));

  let stored_post = stored_event(&home, &session, "alert fired");
  assert_eq!(stored_post[DISCORD.name]["bot_id"], ALERT_BOT, "the arrival stores the bot marker: {stored_post}");
  let input_id = stored_post["id"].as_str().expect("the stored post has an id");
  receive_input(&home, &session, "run-alert", input_id);
  let caller = CallerIdentity::Agent {
    claims: RunTokenClaims {
      session_id: session.clone(),
      run_id: "run-alert".to_string(),
      agent: "synthetic".to_string(),
    },
  };
  assert!(refuse_colleague_work(&home.features, &caller).await.is_none(), "a bot-started full turn is admitted");
}

#[tokio::test]
async fn a_bot_post_in_a_thread_a_colleague_wrote_in_makes_the_run_read_only() {
  let home = Home::new(true).await;
  describe_places(&home);
  listen_thread(&home, "s-colleague", THREAD, Some("999")).await;
  let session = "s-colleague".to_string();
  turn::gate_step(Arc::clone(&home.features)).await.expect("the listener turn gate registers");
  let colleague = message(&recent_snowflake(1), THREAD, OTHER_USER, false, "a colleague's note");
  assert_eq!(handle(&home, &colleague).await.as_deref(), Some(session.as_str()));
  let post = message(&recent_snowflake(2), THREAD, ALERT_BOT, true, "alert fired");
  assert_eq!(handle(&home, &post).await.as_deref(), Some(session.as_str()));

  let stored_post = stored_event(&home, &session, "alert fired");
  let input_id = stored_post["id"].as_str().expect("the stored post has an id");
  receive_input(&home, &session, "run-colleague", input_id);
  let caller = CallerIdentity::Agent {
    claims: RunTokenClaims {
      session_id: session.clone(),
      run_id: "run-colleague".to_string(),
      agent: "synthetic".to_string(),
    },
  };
  assert!(
    refuse_colleague_work(&home.features, &caller).await.is_some(),
    "a colleague's message in the thread makes the bot-started run read-only"
  );
}

#[tokio::test]
async fn a_discord_link_attaches_its_thread_and_a_malformed_link_is_refused_by_name() {
  let home = Home::new(true).await;
  describe_places(&home);
  plain_session(&home, "s-attach").await;

  attach(&home.features, "s-attach", &format!("https://discord.com/channels/{GUILD}/{THREAD}"), None, false)
    .await
    .expect("the thread link attaches");
  let root = home_of(&home.features).expect("the home resolves");
  let key = format!("{GUILD}-{PARENT}-{THREAD}");
  let file = listener_files::read_listener(&root, DISCORD.name, &key).expect("the listener file reads");
  assert_eq!(file.expect("the thread's listener file exists").session_id, "s-attach");

  let refused = attach(&home.features, "s-attach", "https://discord.com/channels/not-a-place", None, false)
    .await
    .expect_err("a malformed link is refused");
  assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
  assert!(refused.to_string().contains("names no Slack, Discord or Feishu place"), "{refused}");
}

#[tokio::test]
async fn a_stored_thread_message_is_found_under_the_discord_thread_key() {
  let home = Home::new(true).await;
  describe_places(&home);
  listen_thread(&home, "s-key", THREAD, Some("999")).await;
  let id = recent_snowflake(10);
  let payload = message(&id, THREAD, ALLOWED_USER, false, "a stored thread reply");
  assert_eq!(
    handle_message_create(&payload, &home.features, discord_client(&home), BOT_USER).await.unwrap(),
    Some("s-key".to_string())
  );

  // The stored block names the thread by `thread_id`, the key the Discord listener reads the thread by.
  let event = stored_event(&home, "s-key", "a stored thread reply");
  assert_eq!(stored_message_id(&DISCORD, &event, THREAD).as_deref(), Some(id.as_str()));
}

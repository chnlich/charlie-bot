//! The acceptance cases of a Discord listened place: a whole text channel, a thread, the session's own posts, an `@` in a
//! channel, the backfill window at connect, the batch wake, a bot's post under the turn rule, and the attach of a link.
//! Each case feeds the listener the `MESSAGE_CREATE` payload the gateway sends (`handle_message_create`), and the REST
//! answers the fake serves. Snowflakes that the backfill window reads are the current time (`recent_snowflake`); the
//! places an old message sits in are fixed ids from 2021, which the window does not reach.

use std::path::Path;
use std::sync::Arc;

use crate::channel_harness::read_points;
use crate::listener::arrival::home_of;
use crate::listener::attach::attach;
use crate::listener::own_post;
use crate::listener::reply::stored_message_id;
use crate::listener::turn::is_read_only;
use axum::http::StatusCode;
use charliebot_compat::http_client::{self, Settings};
use charliebot_core::test_support::LogCapture;
use charliebot_store::listener_files;
use serde_json::{Value, json};

use crate::platforms::discord::discord_client::{DiscordClient, nonce_of};
use crate::platforms::discord::discord_listener::{handle_message_create, listener_adapter};
use crate::platforms::discord::driver::DiscordDriver;
use crate::platforms::discord::listener_intake::{
  backfill_on_connect, catch_up_session, session_places,
};
use crate::platforms::discord::test_support::{
  ALLOWED_USER, Home, OTHER_USER, TEST_TOKEN, recent_snowflake,
};
use crate::platforms::discord::thread_contract::DISCORD;
use crate::thread_entry::IdOrdering;
use crate::turn_contribution::ChannelTurn;
use charliebot_core::RepoRoot;
use charliebot_services::Late;
use charliebot_services::turn::TurnContribution;
use charliebot_store::metadata::{SessionMetadata, TaskProfile, UtcDateTime};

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
  fake
    .channel_objects
    .insert(PARENT.to_string(), json!({"id": PARENT, "type": 0, "name": "general"}));
  for thread in [THREAD, THREAD_OLD, THREAD_OTHER] {
    fake.channel_objects.insert(
      thread.to_string(),
      json!({"id": thread, "type": 11, "name": "release-thread", "parent_id": PARENT}),
    );
  }
}

/// Writes the listener file of `thread` for `session_id`, with its read point when given, as an attach writes it. The
/// session opened no `@` in the thread, so the thread's messages are taken as they arrive.
async fn listen_thread(home: &Home, session_id: &str, thread: &str, read_point: Option<&str>) {
  home.plain_session(session_id).await;
  let key = format!("{CHANNEL_KEY}-{thread}");
  home.listen(&DISCORD, &key, session_id, "Discord thread", read_points(thread, read_point)).await;
}

/// Writes the listener file of the whole `PARENT` channel for `session_id`, with its top-level read point when given.
async fn listen_channel(home: &Home, session_id: &str, read_point: Option<&str>) {
  home
    .listen(&DISCORD, CHANNEL_KEY, session_id, "Discord #general", read_points("", read_point))
    .await;
}

#[tokio::test]
async fn channel_and_manual_thread_listeners_get_the_full_reply_contract() {
  let home = Home::new(true).await;
  describe_places(&home);
  listen_channel(&home, "s-channel", None).await;
  listen_thread(&home, "s-thread", THREAD, None).await;
  let config = home.features.config.get().expect("the config loads");
  let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
    .ancestors()
    .nth(4)
    .expect("the crate is under the checkout");
  let repo = RepoRoot::new(Some(repo_root.to_path_buf().into_os_string()))
    .expect("the checkout root is valid");
  let turn = ChannelTurn::<DiscordDriver>::new(Late::default());

  let channel = SessionMetadata::new("s-channel", "Discord #general", TaskProfile::Manager);
  let channel_segments = turn
    .instruction_segments(&channel, "manager_turn", &config, &repo)
    .expect("the channel listener contract builds");
  assert_eq!(channel_segments.len(), 2);
  assert!(channel_segments[0].text.contains(&format!("channel `{PARENT}`")));
  assert!(channel_segments[0].text.contains("--thread <MESSAGE_ID>"));
  assert!(channel_segments[0].text.contains("回复里按名字称呼人，不写 `<@id>`。"));
  assert!(!channel_segments[0].text.contains("操作者的提及形式"));
  assert!(
    channel_segments[0]
      .sources
      .iter()
      .any(|source| source.source_ref == "prompts/discord_reply_scope.md")
  );
  assert!(
    channel_segments[1]
      .sources
      .iter()
      .any(|source| source.source_ref == "prompts/thread_reply_format.md")
  );

  let thread = SessionMetadata::new("s-thread", "Discord thread", TaskProfile::Manager);
  let thread_segments = turn
    .instruction_segments(&thread, "manager_turn", &config, &repo)
    .expect("the manual thread listener contract builds");
  assert_eq!(thread_segments.len(), 2);
  assert!(thread_segments[0].text.contains("回复里按名字称呼人，不写 `<@id>`。"));
  assert!(!thread_segments[0].text.contains("操作者的提及形式"));
  assert!(
    thread_segments[0]
      .sources
      .iter()
      .any(|source| source.source_ref == "prompts/discord_reply_scope.md")
  );
  assert!(
    thread_segments[1]
      .sources
      .iter()
      .any(|source| source.source_ref == "prompts/thread_reply_format.md")
  );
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
  handle_message_create(payload, &home.handles, discord_client(home), BOT_USER)
    .await
    .expect("the payload is handled")
}

#[tokio::test]
async fn a_channel_listener_takes_top_level_posts_bot_posts_and_replies_in_threads_no_listener_holds()
 {
  let home = Home::new(true).await;
  describe_places(&home);
  home.plain_session("s-channel").await;
  listen_channel(&home, "s-channel", None).await;
  let events = [
    message(&recent_snowflake(1), PARENT, ALLOWED_USER, false, "top-level post"),
    message(&recent_snowflake(2), PARENT, ALERT_BOT, true, "bot post"),
    message(&recent_snowflake(3), THREAD_OLD, OTHER_USER, false, "reply in an unlistened thread"),
  ];

  for event in &events {
    assert_eq!(handle(&home, event).await.as_deref(), Some("s-channel"), "{event}");
  }
  let stored = home.stored("s-channel");
  for text in ["top-level post", "bot post", "reply in an unlistened thread"] {
    assert!(stored.contains(text), "{text} lands in the channel listener: {stored}");
  }
}

#[tokio::test]
async fn a_listened_place_skips_its_sessions_own_posts_and_takes_another_sessions() {
  let home = Home::new(true).await;
  describe_places(&home);
  home.plain_session("s-channel").await;
  listen_channel(&home, "s-channel", None).await;
  own_post::record_post(&home.features, &DISCORD, &nonce_of("reply#1"), "s-channel")
    .await
    .expect("the own post records");
  own_post::record_post(&home.features, &DISCORD, &nonce_of("reply#2"), "s-other")
    .await
    .expect("the post records");
  // The gateway echoes a post with the nonce it was sent with.
  let mut own = message(&recent_snowflake(1), PARENT, ALERT_BOT, true, "my own reply");
  own["nonce"] = json!(nonce_of("reply#1"));
  let mut other = message(&recent_snowflake(2), PARENT, ALERT_BOT, true, "another session's post");
  other["nonce"] = json!(nonce_of("reply#2"));

  assert_eq!(handle(&home, &own).await, None, "the session's own post never wakes it");
  assert_eq!(handle(&home, &other).await.as_deref(), Some("s-channel"));
  let stored = home.stored("s-channel");
  assert!(!stored.contains("my own reply"), "the session's own post is not taken: {stored}");
  assert!(stored.contains("another session's post"), "another session's post is taken: {stored}");
}

#[tokio::test]
async fn an_at_in_a_listened_channel_lands_in_the_listener_and_opens_no_session() {
  let home = Home::new(true).await;
  describe_places(&home);
  home.plain_session("s-channel").await;
  listen_channel(&home, "s-channel", None).await;
  let sessions_before = home.features.store.load_session_metas(None).unwrap().len();

  let mention_id = recent_snowflake(10);
  let answered =
    handle(&home, &mention(&mention_id, PARENT, "<@600000000000000001> please answer")).await;

  assert_eq!(answered.as_deref(), Some("s-channel"), "the listening session answers the @");
  assert_eq!(
    home.features.store.load_session_metas(None).unwrap().len(),
    sessions_before,
    "no session opens"
  );
  assert!(home.stored("s-channel").contains("please answer"), "the @ lands in the listener");
  // The stored @ is a summons: its mention key and the allowed author's role travel with it.
  let stored = home.stored_event("s-channel", "please answer");
  assert_eq!(stored[DISCORD.name]["mention_id"], mention_id.as_str(), "{stored}");
  assert_eq!(stored[DISCORD.name]["sender_role"], "operator", "{stored}");
}

#[tokio::test]
async fn a_thread_listener_backfills_at_connect_only_when_its_newest_message_is_in_the_window() {
  let home = Home::new(true).await;
  describe_places(&home);
  listen_thread(&home, "s-recent", THREAD, Some("999")).await;
  listen_thread(&home, "s-old", THREAD_OLD, Some("999")).await;
  home.fake().channels.insert(
    THREAD.to_string(),
    vec![message(&recent_snowflake(10), THREAD, OTHER_USER, false, "recent reply")],
  );
  home.fake().channels.insert(
    THREAD_OLD.to_string(),
    vec![message("900000000000000100", THREAD_OLD, OTHER_USER, false, "old reply")],
  );

  let client = discord_client(&home);
  let adapter = listener_adapter(&home.handles, client.as_ref().clone());
  let landed =
    backfill_on_connect(&adapter, &home.handles, &client, &mut Default::default()).await.unwrap();

  assert_eq!(landed, 1, "only the thread whose newest message is in the window lands");
  assert!(home.stored("s-recent").contains("recent reply"), "the recent thread is backfilled");
  assert!(
    !home.stored("s-old").contains("old reply"),
    "a thread older than the window is not backfilled"
  );
}

#[tokio::test]
async fn a_batch_of_thread_messages_arms_one_wake_and_an_own_post_arms_none() {
  let home = Home::new(true).await;
  describe_places(&home);
  listen_thread(&home, "s-batch", THREAD, Some("999")).await;
  listen_thread(&home, "s-quiet", THREAD_OTHER, Some("999")).await;
  own_post::record_post(&home.features, &DISCORD, &nonce_of("reply#9"), "s-quiet")
    .await
    .expect("the post records");

  for offset in [20, 21, 22] {
    let payload =
      message(&recent_snowflake(offset), THREAD, OTHER_USER, false, "a colleague's message");
    assert_eq!(handle(&home, &payload).await.as_deref(), Some("s-batch"));
  }
  let mut own =
    message(&recent_snowflake(30), THREAD_OTHER, ALERT_BOT, true, "the session's own reply");
  own["nonce"] = json!(nonce_of("reply#9"));
  assert_eq!(handle(&home, &own).await, None);

  assert_eq!(home.pending_follow_wakes(&DISCORD, "s-batch").await, 1, "a batch arms one wake");
  assert_eq!(home.pending_follow_wakes(&DISCORD, "s-quiet").await, 0, "an own post arms no wake");
}

#[tokio::test]
async fn a_bot_post_in_a_thread_no_person_wrote_in_stores_its_marker_and_is_a_full_turn() {
  let home = Home::new(true).await;
  describe_places(&home);
  listen_thread(&home, "s-alert", THREAD, Some("999")).await;
  let session = "s-alert".to_string();
  let post = message(&recent_snowflake(1), THREAD, ALERT_BOT, true, "alert fired");

  assert_eq!(handle(&home, &post).await.as_deref(), Some(session.as_str()));

  let stored_post = home.stored_event(&session, "alert fired");
  assert_eq!(
    stored_post[DISCORD.name]["bot_id"], ALERT_BOT,
    "the arrival stores the bot marker: {stored_post}"
  );
  let input_id = stored_post["id"].as_str().expect("the stored post has an id");
  home.receive_input(&session, "run-alert", input_id);
  assert!(
    !is_read_only(&home.features, &session, "run-alert").await.unwrap(),
    "a bot-started full turn is not read-only"
  );
}

#[tokio::test]
async fn a_bot_post_in_a_thread_a_colleague_wrote_in_stays_a_full_turn() {
  let home = Home::new(true).await;
  describe_places(&home);
  listen_thread(&home, "s-colleague", THREAD, Some("999")).await;
  let session = "s-colleague".to_string();
  let colleague = message(&recent_snowflake(1), THREAD, OTHER_USER, false, "a colleague's note");
  assert_eq!(handle(&home, &colleague).await.as_deref(), Some(session.as_str()));
  let post = message(&recent_snowflake(2), THREAD, ALERT_BOT, true, "alert fired");
  assert_eq!(handle(&home, &post).await.as_deref(), Some(session.as_str()));

  let stored_post = home.stored_event(&session, "alert fired");
  let input_id = stored_post["id"].as_str().expect("the stored post has an id");
  home.receive_input(&session, "run-colleague", input_id);
  assert!(
    !is_read_only(&home.features, &session, "run-colleague").await.unwrap(),
    "a colleague's message the run does not take as input leaves the bot-started run a full turn"
  );
}

#[tokio::test]
async fn a_discord_link_attaches_its_thread_and_a_malformed_link_is_refused_by_name() {
  let home = Home::new(true).await;
  describe_places(&home);
  home.plain_session("s-attach").await;

  attach(
    &home.handles,
    "s-attach",
    &format!("https://discord.com/channels/{GUILD}/{THREAD}"),
    None,
    false,
    false,
  )
  .await
  .expect("the thread link attaches");
  let root = home_of(&home.features).expect("the home resolves");
  let key = format!("{GUILD}-{PARENT}-{THREAD}");
  let file =
    listener_files::read_listener(&root, DISCORD.name, &key).expect("the listener file reads");
  assert_eq!(file.expect("the thread's listener file exists").session_id, "s-attach");

  let refused = attach(
    &home.handles,
    "s-attach",
    "https://discord.com/channels/not-a-place",
    None,
    false,
    false,
  )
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
    handle_message_create(&payload, &home.handles, discord_client(&home), BOT_USER).await.unwrap(),
    Some("s-key".to_string())
  );

  // The stored block names the thread by `thread_id`, the key the Discord listener reads the thread by.
  let event = home.stored_event("s-key", "a stored thread reply");
  assert_eq!(stored_message_id(&DISCORD, &event, THREAD).as_deref(), Some(id.as_str()));
}

#[tokio::test]
async fn a_non_new_message_in_a_listened_channel_logs_its_refusal_line() {
  let home = Home::new(true).await;
  describe_places(&home);
  home.plain_session("s-channel").await;
  listen_channel(&home, "s-channel", None).await;
  let capture = LogCapture::default();
  let _guard = capture.install();
  // A pin notice is a system message of another kind, which the listener does not take.
  let pin_id = recent_snowflake(1);
  let mut pin = message(&pin_id, PARENT, ALLOWED_USER, false, "pinned a message");
  pin["type"] = json!(6);

  assert_eq!(handle(&home, &pin).await, None);

  let lines: Vec<String> = capture
    .text()
    .lines()
    .filter(|line| line.contains("discord_intake_decision"))
    .map(str::to_string)
    .collect();
  assert_eq!(lines.len(), 1, "one line per refused message: {lines:?}");
  let line = &lines[0];
  assert!(line.contains("INFO"), "{line}");
  assert!(line.contains("session=s-channel"), "{line}");
  assert!(line.contains(&format!("place={CHANNEL_KEY} ")), "{line}");
  assert!(line.contains(&format!("message_id={pin_id}")), "{line}");
  assert!(line.contains("result=not_new_message"), "{line}");
}

/// A bot post with no session record is the bot's own: the listener neither stores it nor refuses it.
#[tokio::test]
async fn a_bot_post_with_no_record_is_the_bots_own_post_and_is_not_stored() {
  let home = Home::new(true).await;
  describe_places(&home);
  home.plain_session("s-thread").await;
  listen_thread(&home, "s-thread", THREAD, None).await;
  let capture = LogCapture::default();
  let _guard = capture.install();
  let own = message(&recent_snowflake(1), THREAD, BOT_USER, true, "bot reply before the record");
  let other = message(&recent_snowflake(2), THREAD, OTHER_USER, false, "a person's reply");

  handle(&home, &own).await;
  handle(&home, &other).await;

  let stored = home.stored("s-thread");
  assert!(
    !stored.contains("bot reply before the record"),
    "the bot's own post is not stored: {stored}"
  );
  assert!(stored.contains("a person's reply"), "{stored}");
  assert!(!capture.text().contains("sender_not_on_roster"), "{}", capture.text());
}

/// A bot post with no session record in an archived session's thread is no refusal of the session either: the post is
/// the bot's own, so it neither counts as an inbound message nor logs `session_archived`.
#[tokio::test]
async fn a_bot_post_with_no_record_in_an_archived_thread_logs_no_session_archived_refusal() {
  let home = Home::new(true).await;
  describe_places(&home);
  home.plain_session("s-thread").await;
  listen_thread(&home, "s-thread", THREAD, None).await;
  home.features.store.archive_session("s-thread").await.unwrap();
  let capture = LogCapture::default();
  let _guard = capture.install();
  let own = message(&recent_snowflake(1), THREAD, BOT_USER, true, "bot reply before the record");

  handle(&home, &own).await;

  assert!(!capture.text().contains("session_archived"), "{}", capture.text());
}

#[tokio::test]
async fn an_at_outside_its_threads_opens_a_new_session_and_leaves_an_archived_channel_listener_archived()
 {
  let home = Home::new(true).await;
  describe_places(&home);
  home.archived_under_archived_parent("s-channel").await;
  let (earlier, mention_id) = (recent_snowflake(1), recent_snowflake(2));
  home
    .listen(
      &DISCORD,
      CHANNEL_KEY,
      "s-channel",
      "Discord #general",
      read_points(THREAD_OLD, Some(&earlier)),
    )
    .await;
  let payload = mention(&mention_id, THREAD_OLD, "please answer");
  home.fake().channels.insert(
    THREAD_OLD.to_string(),
    vec![
      message(&earlier, THREAD_OLD, OTHER_USER, false, "earlier human message"),
      payload.clone(),
    ],
  );

  let session = handle(&home, &payload).await.expect("the summon takes the @");

  assert_ne!(session, "s-channel");
  assert_eq!(home.archived_with_parent("s-channel"), (true, true));
  assert!(!home.stored("s-channel").contains("please answer"));
  let stored = home.stored(&session);
  assert!(stored.contains("earlier human message"), "{stored}");
}

/// A home whose archived channel listener posted in `THREAD_OLD`.
async fn archived_listener_with_its_thread() -> Home {
  let home = Home::new(true).await;
  describe_places(&home);
  home.archived_under_archived_parent("s-channel").await;
  listen_channel(&home, "s-channel", None).await;
  let post = recent_snowflake(1);
  own_post::record_post(&home.features, &DISCORD, &post, "s-channel")
    .await
    .expect("the own post records");
  home
    .fake()
    .channels
    .insert(THREAD_OLD.to_string(), vec![message(&post, THREAD_OLD, BOT_USER, true, "an answer")]);
  home
}

#[tokio::test]
async fn an_at_in_its_own_thread_reopens_an_archived_channel_listener() {
  let home = archived_listener_with_its_thread().await;

  let session = handle(&home, &mention(&recent_snowflake(2), THREAD_OLD, "please answer")).await;

  assert_eq!(session.as_deref(), Some("s-channel"));
  assert_eq!(home.archived_with_parent("s-channel"), (false, false));
  assert!(home.stored("s-channel").contains("please answer"));
}

#[tokio::test]
async fn only_the_operators_message_in_its_own_thread_reopens_an_archived_channel_listener() {
  let home = archived_listener_with_its_thread().await;
  let other = message(&recent_snowflake(2), THREAD_OLD, OTHER_USER, false, "from a colleague");
  assert_eq!(handle(&home, &other).await, None);
  assert_eq!(home.archived_with_parent("s-channel"), (true, true));

  let operator =
    message(&recent_snowflake(3), THREAD_OLD, ALLOWED_USER, false, "from the operator");
  assert_eq!(handle(&home, &operator).await.as_deref(), Some("s-channel"));
  assert_eq!(home.archived_with_parent("s-channel"), (false, false));
  assert!(home.stored("s-channel").contains("from the operator"));
}

#[tokio::test]
async fn a_channel_catch_up_lands_no_thread_reply_from_before_the_attach_and_every_later_one() {
  let home = Home::new(true).await;
  describe_places(&home);
  home.plain_session("s-late").await;
  let now = i64::try_from(UtcDateTime::now().into_inner().unix_timestamp_nanos() / 1_000_000)
    .expect("the time fits");
  let at = |offset_secs: i64| IdOrdering::snowflake_at(now + offset_secs * 1000);
  let (root, early, late, top) = (at(-2 * 86400), at(-3600), at(60), at(120));
  home.fake().channel_objects.insert(
    root.clone(),
    json!({"id": root, "type": 11, "name": "old-thread", "parent_id": PARENT}),
  );
  let mut root_post = message(&root, PARENT, OTHER_USER, false, "old root");
  root_post["thread"] = json!({"id": root, "last_message_id": early});
  let early_reply = message(&early, &root, OTHER_USER, false, "early reply");
  home.fake().channels.insert(PARENT.to_string(), vec![root_post]);
  home.fake().channels.insert(root.clone(), vec![early_reply]);
  let link = format!("https://discord.com/channels/{GUILD}/{PARENT}");
  attach(&home.handles, "s-late", &link, Some("discord"), false, false).await.unwrap();

  let client = discord_client(&home);
  let adapter = listener_adapter(&home.handles, client.as_ref().clone());
  backfill_on_connect(&adapter, &home.handles, &client, &mut Default::default()).await.unwrap();
  home.features.store.archive_session("s-late").await.unwrap();
  home.features.store.unarchive_session("s-late").await.unwrap();
  let places = session_places(&home.features, "s-late").unwrap();
  catch_up_session(&adapter, &client, &home.handles, "s-late", "unarchive", places).await.unwrap();
  let stored = home.stored("s-late");
  assert!(!stored.contains("early reply") && !stored.contains("old root"), "{stored}");

  // The newer top-level post lands first and moves the channel's read point past the reply.
  let late_reply = message(&late, &root, OTHER_USER, false, "late reply");
  home.fake().channels.get_mut(&root).unwrap().push(late_reply);
  let top_post = message(&top, PARENT, OTHER_USER, false, "newer top post");
  home.fake().channels.get_mut(PARENT).unwrap().push(top_post);
  backfill_on_connect(&adapter, &home.handles, &client, &mut Default::default()).await.unwrap();
  backfill_on_connect(&adapter, &home.handles, &client, &mut Default::default()).await.unwrap();
  let stored = home.stored("s-late");
  assert_eq!(stored.matches("late reply").count(), 1, "{stored}");
  assert!(stored.contains("newer top post") && !stored.contains("early reply"), "{stored}");
}

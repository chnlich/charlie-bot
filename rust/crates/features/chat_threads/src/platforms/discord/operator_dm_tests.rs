//! Discord's fixture for the shared operator-DM scenarios (`listener/operator_dm_scenarios.rs`), and the cases only a
//! reply chain has. A delivered message also joins the fake's DM history, which the chain is read from.

use std::sync::Arc;

use axum::http::StatusCode;
use charliebot_compat::http_client::Settings;
use serde_json::{Value, json};

use crate::channel_harness::ChannelHome;
use crate::listener::operator_dm::register;
use crate::listener::operator_dm_scenarios::{DmFixture, Posted, Sender, operator_dm_scenarios};
use crate::listener::operator_dm_unreceived::UNANSWERING;
use crate::platforms::discord::discord_client::DiscordClient;
use crate::platforms::discord::discord_listener::{Bot, handle_message_create, listener_adapter};
use crate::platforms::discord::operator_dm::chain;
use crate::platforms::discord::test_support::{
  ALLOWED_USER, Home, OPERATOR_DM_CHANNEL, OTHER_USER, TEST_TOKEN, recent_snowflake, snowflake,
};
use crate::platforms::discord::thread_contract::DISCORD;
use crate::thread_base::{ThreadAdapter, ThreadPlatform};
use crate::thread_entry::{self, ThreadReplyError};

const BOT_USER: &str = "600000000000000001";

struct DiscordDm {
  home: Home,
}

impl DiscordDm {
  fn client(&self) -> Arc<DiscordClient> {
    let settings = Settings {
      https_proxy: None,
      no_proxy: Some("127.0.0.1,localhost".to_string()),
      cert_file: None,
    };
    let http = charliebot_compat::http_client::client(&settings).expect("the HTTP client builds");
    Arc::new(DiscordClient::new(http, self.home.api.clone(), TEST_TOKEN.to_string()))
  }

  /// Adds `message` to the fake's history of `channel` unless it holds its id.
  fn keep(&self, channel: &str, message: &Value) {
    let mut fake = self.home.fake();
    let messages = fake.channels.entry(channel.to_string()).or_default();
    if !messages.iter().any(|held| held["id"] == message["id"]) {
      messages.push(message.clone());
    }
  }
}

/// A message a person wrote into a DM, replying to `reply_to` when given.
fn person_message(
  channel: &str,
  author: &str,
  id: &str,
  text: &str,
  reply_to: Option<&str>,
) -> Value {
  let mut message = json!({
    "id": id,
    "channel_id": channel,
    "author": {"id": author, "username": "synthetic"},
    "type": 0,
    "content": text,
    "timestamp": "2026-12-22T00:00:00Z",
    "mentions": [],
  });
  if let Some(reply_to) = reply_to {
    message["type"] = json!(19);
    message["message_reference"] = json!({"message_id": reply_to});
  }
  message
}

impl DmFixture for DiscordDm {
  async fn start() -> Self {
    Self { home: Home::new(true).await }
  }

  fn home(&self) -> &ChannelHome {
    &self.home
  }

  fn platform(&self) -> &'static ThreadPlatform {
    &DISCORD
  }

  fn adapter(&self) -> Arc<dyn ThreadAdapter> {
    listener_adapter(&self.home.handles, self.client().as_ref().clone())
  }

  fn dm_channel(&self) -> String {
    OPERATOR_DM_CHANNEL.to_string()
  }

  fn other_dm_channel(&self) -> String {
    "900000000000000061".to_string()
  }

  fn listener_key(&self, root: &str) -> String {
    format!("dm-{OPERATOR_DM_CHANNEL}-{root}")
  }

  fn origin_of(&self, root: &str) -> Value {
    crate::platforms::discord::operator_dm::origin(OPERATOR_DM_CHANNEL, root)
  }

  fn posted(&self) -> Vec<Posted> {
    let fake = self.home.fake();
    let mut posted: Vec<Posted> = fake
      .channels
      .iter()
      .flat_map(|(channel, messages)| {
        messages.iter().filter(|message| message["author"]["id"] == json!(BOT_USER)).map(
          move |message| Posted {
            channel: channel.clone(),
            text: message["content"].as_str().unwrap_or_default().to_string(),
            root: message["message_reference"]["message_id"].as_str().map(str::to_string),
            id: message["id"].as_str().unwrap_or_default().to_string(),
          },
        )
      })
      .collect();
    posted.sort_by(|a, b| a.id.cmp(&b.id));
    posted
  }

  fn message_id(&self, offset: u32) -> String {
    recent_snowflake(u64::from(offset))
  }

  async fn deliver(
    &self,
    channel: &str,
    sender: Sender,
    id: &str,
    text: &str,
    root: Option<&str>,
  ) -> Option<String> {
    let author = match sender {
      Sender::Operator => ALLOWED_USER,
      Sender::Person => OTHER_USER,
    };
    let message = person_message(channel, author, id, text, root);
    self.keep(channel, &message);
    handle_message_create(&message, &self.home.handles, self.client(), BOT_USER)
      .await
      .expect("the payload is handled")
  }

  fn hold_unread(&self, root: &str, id: &str, text: &str) {
    let message = person_message(OPERATOR_DM_CHANNEL, ALLOWED_USER, id, text, Some(root));
    self.keep(OPERATOR_DM_CHANNEL, &message);
  }
}

operator_dm_scenarios!(DiscordDm);

/// A home whose sessions `ids` have each started their operator DM, and the fixture's posts so far.
async fn started(ids: &[&str]) -> (DiscordDm, Vec<Posted>) {
  let fixture = DiscordDm::start().await;
  for id in ids {
    fixture.home().plain_session(id).await;
    send(&fixture, id, &format!("question of {id}"), "start").await.expect("the DM opens");
  }
  let posted = fixture.posted();
  (fixture, posted)
}

async fn send(
  fixture: &DiscordDm,
  session_id: &str,
  text: &str,
  request_id: &str,
) -> Result<Value, ThreadReplyError> {
  let request_id = format!("{session_id}-{request_id}");
  thread_entry::post_reply_to_thread(
    &fixture.adapter(),
    &fixture.home().handles,
    session_id,
    text,
    None,
    Some(&request_id),
    None,
    &[],
    None,
  )
  .await
}

#[tokio::test]
async fn a_reply_to_the_second_post_or_to_ones_own_message_reaches_the_chains_session() {
  let (fixture, posted) = started(&["s-dm"]).await;
  send(&fixture, "s-dm", "more", "second").await.expect("the second text posts");
  let second = fixture.posted()[1].id.clone();
  let channel = fixture.dm_channel();
  let first = fixture.message_id(1);

  let landed =
    fixture.deliver(&channel, Sender::Operator, &first, "to the second", Some(&second)).await;
  assert_eq!(landed.as_deref(), Some("s-dm"));

  let own = fixture.message_id(2);
  let landed = fixture.deliver(&channel, Sender::Operator, &own, "and also", Some(&first)).await;
  assert_eq!(landed.as_deref(), Some("s-dm"));
  assert!(fixture.home().stored("s-dm").contains("and also"));
  assert_eq!(fixture.posted().len(), posted.len() + 1, "neither gets the fixed answer");
}

#[tokio::test]
async fn a_reply_to_a_missing_message_starts_no_session() {
  let (fixture, _) = started(&["s-dm"]).await;
  let channel = fixture.dm_channel();
  let id = fixture.message_id(1);

  let landed =
    fixture.deliver(&channel, Sender::Operator, &id, "hm", Some("900000000000000999")).await;

  assert_eq!(landed, None);
  let answer = fixture.posted().pop().expect("the answer posted");
  assert_eq!(answer.text, UNANSWERING.text(false));
  assert_eq!(answer.root.as_deref(), Some(id.as_str()));
}

#[tokio::test]
async fn two_sessions_in_one_dm_receive_and_wait_on_only_their_own_answers() {
  let (fixture, posted) = started(&["s-a", "s-b"]).await;
  let channel = fixture.dm_channel();
  let id = fixture.message_id(1);

  let landed =
    fixture.deliver(&channel, Sender::Operator, &id, "for b only", Some(&posted[1].id)).await;

  assert_eq!(landed.as_deref(), Some("s-b"));
  assert!(!fixture.home().stored("s-a").contains("for b only"));
  send(&fixture, "s-a", "still free", "next").await.expect("s-a does not see s-b's answer");
  let refused = send(&fixture, "s-b", "too soon", "next").await.unwrap_err();
  assert_eq!(refused.status, StatusCode::PRECONDITION_FAILED, "{refused}");

  let read = Bot::new(Arc::clone(&fixture.home.handles), fixture.home.api.clone())
    .read_thread("s-b", None, None, None, 20)
    .await
    .expect("the chain reads");
  let texts: Vec<&str> =
    read["messages"].as_array().unwrap().iter().filter_map(|m| m["content"].as_str()).collect();
  assert_eq!(texts, ["for b only"], "the read holds only s-b's chain");
  send(&fixture, "s-b", "answering", "after-read").await.expect("the read releases the reply");
  assert_eq!(fixture.posted().pop().expect("a post").root.as_deref(), Some(id.as_str()));
}

#[tokio::test]
async fn two_chains_of_one_session_stay_apart_when_the_older_one_posts_after_the_newer_root() {
  let (fixture, posted) = started(&["s-dm"]).await;
  let older = posted[0].id.clone();
  let dm = fixture
    .adapter()
    .open_operator_dm("second question", "s-dm-second#1", "s-dm")
    .await
    .expect("the second chain opens")
    .expect("Discord has a direct message");
  register(&fixture.home().handles, &DISCORD, "s-dm", &dm).await.expect("the place registers");
  let newer = dm.root_id.clone();
  send_in(&fixture, "s-dm", &older, "late post", "late").await;
  let late = fixture.posted().into_iter().find(|post| post.text == "late post").unwrap().id;
  let channel = fixture.dm_channel();
  let answer = fixture.message_id(1);

  let landed =
    fixture.deliver(&channel, Sender::Operator, &answer, "about the late one", Some(&late)).await;

  assert_eq!(landed.as_deref(), Some("s-dm"));
  let stored = fixture.home().stored_event("s-dm", "about the late one");
  assert_eq!(stored["discord"]["thread_id"], json!(older));
  send_in(&fixture, "s-dm", &older, "answering", "after").await;
  assert_eq!(fixture.posted().pop().expect("a post").root.as_deref(), Some(answer.as_str()));
  let client = fixture.client();
  let features = &fixture.home().features;
  for (root, held, other) in
    [(&older, "about the late one", "second question"), (&newer, "second question", "late post")]
  {
    let texts: Vec<String> = chain(&client, features, &channel, root)
      .await
      .expect("the chain reads")
      .into_iter()
      .filter_map(|message| message.content)
      .collect();
    assert!(texts.iter().any(|text| text == held), "{root}: {texts:?}");
    assert!(texts.iter().all(|text| text != other), "{root}: {texts:?}");
  }
}

#[tokio::test]
async fn a_chain_keeps_the_post_that_answered_a_message_whose_parent_was_deleted() {
  let (fixture, posted) = started(&["s-dm"]).await;
  let root = posted[0].id.clone();
  let channel = fixture.dm_channel();
  let (gone, kept) = (snowflake(200), snowflake(201));
  fixture.deliver(&channel, Sender::Operator, &gone, "first thought", Some(&root)).await;
  fixture.deliver(&channel, Sender::Operator, &kept, "and more", Some(&gone)).await;
  // The fake numbers a post by the count before it; this puts the answer above the message it replies to.
  fixture.home.fake().posts.resize(200, Default::default());
  send_in(&fixture, "s-dm", &root, "the answer", "answer").await;
  fixture.home.fake().channels.get_mut(&channel).unwrap().retain(|held| held["id"] != json!(gone));

  let texts: Vec<String> = chain(&fixture.client(), &fixture.home().features, &channel, &root)
    .await
    .expect("the chain reads")
    .into_iter()
    .filter_map(|message| message.content)
    .collect();

  assert!(texts.iter().any(|text| text == "the answer"), "{texts:?}");
}

/// Posts `text` into the chain of `root`, reading the chain first so no unread message holds the reply.
async fn send_in(fixture: &DiscordDm, session_id: &str, root: &str, text: &str, request_id: &str) {
  Bot::new(Arc::clone(&fixture.home.handles), fixture.home.api.clone())
    .read_thread(session_id, None, None, Some(root), 20)
    .await
    .expect("the chain reads");
  thread_entry::post_reply_to_thread(
    &fixture.adapter(),
    &fixture.home().handles,
    session_id,
    text,
    Some(root),
    Some(request_id),
    None,
    &[],
    None,
  )
  .await
  .expect("the reply posts");
}

//! Discord's fixture for the shared operator-DM scenarios (`listener/operator_dm_scenarios.rs`), and the cases only a
//! reply chain has. A written message joins the fake's DM history, which the chain is read from.

use std::sync::Arc;

use charliebot_compat::http_client::Settings;
use serde_json::{Value, json};

use crate::channel_harness::ChannelHome;
use crate::listener::operator_dm::register;
use crate::listener::operator_dm_scenarios::{
  DmFixture, Posted, ReplyOptions, Sender, operator_dm_scenarios, send_with, started,
};
use crate::listener::operator_dm_unreceived::UNANSWERING;
use crate::platforms::discord::discord_client::DiscordClient;
use crate::platforms::discord::discord_listener::{Bot, handle_message_create, listener_adapter};
use crate::platforms::discord::operator_dm::chain;
use crate::platforms::discord::test_support::{
  ALLOWED_USER, Home, OPERATOR_DM_CHANNEL, OTHER_USER, TEST_TOKEN, recent_snowflake, snowflake,
};
use crate::platforms::discord::thread_contract::DISCORD;
use crate::thread_base::{ThreadAdapter, ThreadPlatform};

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

  /// Posts `text` into the chain of `root`, reading the chain first so no unread message holds the reply.
  async fn send_in(&self, root: &str, text: &str, request_id: &str) {
    Bot::new(Arc::clone(&self.home.handles), self.home.api.clone())
      .read_thread("s-dm", None, None, Some(root), 20)
      .await
      .expect("the chain reads");
    let options = ReplyOptions { thread: Some(root), ..Default::default() };
    send_with(self, "s-dm", text, request_id, options).await.expect("the reply posts");
  }

  /// The texts of the chain whose root is `root`.
  async fn chain_texts(&self, root: &str) -> Vec<String> {
    let features = &self.home.features;
    let read = chain(&self.client(), features, OPERATOR_DM_CHANNEL, root).await;
    read.expect("the chain reads").into_iter().filter_map(|message| message.content).collect()
  }
}

impl DmFixture for DiscordDm {
  const PLATFORM: &'static ThreadPlatform = &DISCORD;
  const DM_CHANNEL: &'static str = OPERATOR_DM_CHANNEL;
  const OTHER_DM_CHANNEL: &'static str = "900000000000000061";

  async fn start() -> Self {
    Self { home: Home::new(true).await }
  }

  fn home(&self) -> &ChannelHome {
    &self.home
  }

  fn adapter(&self) -> Arc<dyn ThreadAdapter> {
    listener_adapter(&self.home.handles, self.client().as_ref().clone())
  }

  fn listener_key(root: &str) -> String {
    format!("dm-{OPERATOR_DM_CHANNEL}-{root}")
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

  fn write(
    &self,
    channel: &str,
    sender: Sender,
    id: &str,
    text: &str,
    answered: Option<&str>,
  ) -> Value {
    let author = match sender {
      Sender::Operator => ALLOWED_USER,
      Sender::Person => OTHER_USER,
    };
    let mut message = json!({
      "id": id,
      "channel_id": channel,
      "author": {"id": author, "username": "synthetic"},
      "type": 0,
      "content": text,
      "timestamp": "2026-12-22T00:00:00Z",
      "mentions": [],
    });
    if let Some(answered) = answered {
      message["type"] = json!(19);
      message["message_reference"] = json!({"message_id": answered});
    }
    let mut fake = self.home.fake();
    let messages = fake.channels.entry(channel.to_string()).or_default();
    messages.retain(|held| held["id"] != message["id"]);
    messages.push(message.clone());
    message
  }

  async fn receive(&self, message: Value) -> Option<String> {
    handle_message_create(&message, &self.home.handles, self.client(), BOT_USER)
      .await
      .expect("the payload is handled")
  }
}

operator_dm_scenarios!(DiscordDm);
operator_dm_scenarios!(DiscordDm, two_sessions_in_one_dm_keep_their_answers_apart);

#[tokio::test]
async fn a_reply_to_a_missing_message_starts_no_session() {
  let (fixture, _) = started::<DiscordDm>().await;
  let id = fixture.message_id(1);

  assert_eq!(fixture.answer("900000000000000999", &id, "hm").await, None);

  let line = fixture.posted().pop().expect("the line posted");
  assert_eq!(line.text, UNANSWERING.text(false));
  assert_eq!(line.root.as_deref(), Some(id.as_str()));
}

#[tokio::test]
async fn two_chains_of_one_session_stay_apart_when_the_older_one_posts_after_the_newer_root() {
  let (fixture, older) = started::<DiscordDm>().await;
  let dm = fixture.open("second question", "s-dm").await;
  register(&fixture.home().handles, &DISCORD, "s-dm", &dm).await.expect("the place registers");
  fixture.send_in(&older, "late post", "late").await;
  let late = fixture.posted().into_iter().find(|post| post.text == "late post").unwrap().id;
  let id = fixture.message_id(1);

  let landed = fixture.answer(&late, &id, "about the late one").await;

  assert_eq!(landed.as_deref(), Some("s-dm"));
  let stored = fixture.home().stored_event("s-dm", "about the late one");
  assert_eq!(stored["discord"]["thread_id"], json!(older));
  fixture.send_in(&older, "answering", "after").await;
  assert_eq!(fixture.posted().pop().expect("a post").root, Some(id));
  for (root, held, other) in [
    (&older, "about the late one", "second question"),
    (&dm.root_id, "second question", "late post"),
  ] {
    let texts = fixture.chain_texts(root).await;
    assert!(texts.iter().any(|text| text == held), "{root}: {texts:?}");
    assert!(texts.iter().all(|text| text != other), "{root}: {texts:?}");
  }
}

#[tokio::test]
async fn a_chain_keeps_the_post_that_answered_a_message_whose_parent_was_deleted() {
  let (fixture, root) = started::<DiscordDm>().await;
  let (gone, kept) = (snowflake(200), snowflake(201));
  fixture.answer(&root, &gone, "first thought").await;
  fixture.answer(&gone, &kept, "and more").await;
  // The fake numbers a post by the count before it; this puts the answer above the message it replies to.
  fixture.home.fake().posts.resize(200, Default::default());
  fixture.send_in(&root, "the answer", "answer").await;
  let channel = OPERATOR_DM_CHANNEL;
  fixture.home.fake().channels.get_mut(channel).unwrap().retain(|held| held["id"] != json!(gone));

  let texts = fixture.chain_texts(&root).await;

  assert!(texts.iter().any(|text| text == "the answer"), "{texts:?}");
}

//! Slack's fixture for the shared operator-DM scenarios (`listener/operator_dm_scenarios.rs`), and the check that a
//! channel thread's reply is left as it was. The fake keeps every post in the one thread list
//! `conversations.replies` serves and answers `conversations.members` of a DM with `missing_scope`.

use std::sync::Arc;

use serde_json::{Value, json};

use crate::channel_harness::ChannelHome;
use crate::listener::operator_dm_scenarios::{DmFixture, Posted, Sender, operator_dm_scenarios};
use crate::platforms::slack::listener_intake::handle_message;
use crate::platforms::slack::test_support::{FakeApi, Home, recent_ts};
use crate::platforms::slack::thread_adapter::SlackThreadAdapter;
use crate::platforms::slack::thread_contract::SLACK;
use crate::thread_base::{ThreadAdapter, ThreadPlatform};
use crate::thread_entry;

struct SlackDm {
  home: Home,
  api: FakeApi,
}

impl DmFixture for SlackDm {
  async fn start() -> Self {
    let api = FakeApi::start(&[]).await;
    let home = Home::with_api(&api);
    Self { home, api }
  }

  fn home(&self) -> &ChannelHome {
    &self.home
  }

  fn platform(&self) -> &'static ThreadPlatform {
    &SLACK
  }

  fn adapter(&self) -> Arc<dyn ThreadAdapter> {
    Arc::new(SlackThreadAdapter::with_client(
      Arc::clone(&self.home.features),
      Arc::clone(&self.api.client),
    ))
  }

  fn dm_channel(&self) -> String {
    "D_TEST".to_string()
  }

  fn other_dm_channel(&self) -> String {
    "D_OTHER".to_string()
  }

  fn listener_key(&self, root: &str) -> String {
    format!("T_TEST-D_TEST-{root}")
  }

  fn posted(&self) -> Vec<Posted> {
    let thread = self.api.thread();
    self
      .api
      .posts()
      .iter()
      .map(|post| {
        let key = post.pointer("/metadata/event_payload/key");
        let id = thread
          .iter()
          .find(|message| message.pointer("/metadata/event_payload/key") == key)
          .and_then(|message| message["ts"].as_str())
          .unwrap_or_default();
        Posted {
          channel: post["channel"].as_str().unwrap_or_default().to_string(),
          text: post["text"].as_str().unwrap_or_default().to_string(),
          root: post["thread_ts"].as_str().map(str::to_string),
          id: id.to_string(),
        }
      })
      .collect()
  }

  fn message_id(&self, offset: u32) -> String {
    let later = recent_ts(0).split('.').next().unwrap().parse::<u64>().unwrap() + 5;
    format!("{later}.{offset:06}")
  }

  async fn deliver(
    &self,
    channel: &str,
    sender: Sender,
    id: &str,
    text: &str,
    root: Option<&str>,
  ) -> Option<String> {
    let user = match sender {
      Sender::Operator => "U_ALLOWED",
      Sender::Person => "U_OTHER",
    };
    let mut event =
      json!({"type": "message", "channel": channel, "user": user, "ts": id, "text": text});
    if let Some(root) = root {
      event["thread_ts"] = json!(root);
    }
    handle_message(&event, Some("T_TEST"), &self.home.handles, Arc::clone(&self.api.client))
      .await
      .expect("the event is handled")
  }

  fn hold_unread(&self, root: &str, id: &str, text: &str) {
    let root_post: Vec<Value> =
      self.api.thread().into_iter().filter(|message| message["ts"] == json!(root)).collect();
    let mut messages = root_post;
    messages.push(json!({"ts": id, "user": "U_ALLOWED", "text": text, "thread_ts": root}));
    self.api.set_thread_messages(messages);
  }
}

operator_dm_scenarios!(SlackDm);

#[tokio::test]
async fn a_channel_thread_reply_goes_to_its_thread_and_leaves_the_listener_files_as_they_were() {
  const THREAD_TS: &str = "1700000000.000050";
  let api = FakeApi::start(&[]).await;
  let home = Home::with_api(&api);
  let session = home.thread_session("s-channel", THREAD_TS).await;
  home.listen_thread(&session.id, THREAD_TS, Some(THREAD_TS)).await;
  home.store_summon(&session.id, THREAD_TS, THREAD_TS, "U_ALLOWED").await;
  api.set_thread_messages(vec![
    json!({"user": "U_ALLOWED", "ts": THREAD_TS, "text": "<@U_BOT> summon"}),
  ]);
  let dir =
    crate::listener::arrival::home_of(&home.features).unwrap().join("listeners").join("slack");
  let files = || {
    let mut files: Vec<_> = std::fs::read_dir(&dir)
      .unwrap()
      .map(|entry| entry.unwrap().path())
      .filter(|path| path.is_file())
      .map(|path| (std::fs::read(&path).unwrap(), path))
      .collect();
    files.sort();
    files
  };
  let before = files();
  assert!(!before.is_empty());

  let adapter: Arc<dyn ThreadAdapter> =
    Arc::new(SlackThreadAdapter::with_client(Arc::clone(&home.features), Arc::clone(&api.client)));
  thread_entry::post_reply_to_thread(
    &adapter,
    &home.handles,
    &session.id,
    "done",
    None,
    None,
    None,
    &[],
    None,
  )
  .await
  .expect("the thread reply posts");

  assert_eq!(api.posts()[0]["thread_ts"], json!(THREAD_TS));
  assert_eq!(files(), before);
}

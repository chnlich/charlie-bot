//! Slack's fixture for the shared operator-DM scenarios (`listener/operator_dm_scenarios.rs`), and the check that a
//! channel thread's reply is left as it was. The fake keeps every post in the one thread list
//! `conversations.replies` serves and answers `conversations.members` of a DM with `missing_scope`.

use std::cell::Cell;
use std::sync::Arc;
use std::time::Duration;

use charliebot_store::listener_files;
use serde_json::{Map, Value, json};

use crate::channel_harness::ChannelHome;
use crate::listener::arrival::home_of;
use crate::listener::operator_dm_scenarios::{
  DmFixture, Posted, ReplyOptions, Sender, operator_dm_scenarios, send, send_with, unplaced,
};
use crate::platforms::slack::listener_intake::handle_message;
use crate::platforms::slack::test_support::{FakeApi, Home, recent_ts};
use crate::platforms::slack::thread_adapter::SlackThreadAdapter;
use crate::platforms::slack::thread_contract::SLACK;
use crate::thread_base::{ThreadAdapter, ThreadPlatform, ThreadReplyError};
use crate::thread_entry::session_lock_for;

struct SlackDm {
  home: Home,
  api: FakeApi,
}

impl DmFixture for SlackDm {
  const PLATFORM: &'static ThreadPlatform = &SLACK;
  const DM_CHANNEL: &'static str = "D_TEST";
  const OTHER_DM_CHANNEL: &'static str = "D_OTHER";

  async fn start() -> Self {
    let api = FakeApi::start(&[]).await;
    let home = Home::with_api(&api);
    Self { home, api }
  }

  fn home(&self) -> &ChannelHome {
    &self.home
  }

  fn adapter(&self) -> Arc<dyn ThreadAdapter> {
    Arc::new(SlackThreadAdapter::with_client(
      Arc::clone(&self.home.features),
      Arc::clone(&self.api.client),
    ))
  }

  fn listener_key(root: &str) -> String {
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

  fn write(
    &self,
    channel: &str,
    sender: Sender,
    id: &str,
    text: &str,
    answered: Option<&str>,
  ) -> Value {
    let user = match sender {
      Sender::Operator => "U_ALLOWED",
      Sender::Person => "U_OTHER",
    };
    let mut event =
      json!({"type": "message", "channel": channel, "user": user, "ts": id, "text": text});
    let mut thread = self.api.thread();
    if let Some(answered) = answered {
      // Slack threads are flat: an answer to a message in a thread names the thread's first message.
      let held = thread.iter().find(|message| message["ts"] == answered);
      let root = held.and_then(|message| message["thread_ts"].as_str()).unwrap_or(answered);
      event["thread_ts"] = json!(root);
    }
    thread.retain(|message| message["ts"] != event["ts"]);
    thread.push(event.clone());
    self.api.set_thread_messages(thread);
    event
  }

  async fn receive(&self, message: Value) -> Option<String> {
    handle_message(&message, Some("T_TEST"), &self.home.handles, Arc::clone(&self.api.client))
      .await
      .expect("the event is handled")
  }
}

operator_dm_scenarios!(SlackDm);

const THREAD_TS: &str = "1700000000.000050";

/// The session `s-channel`, which listens to a channel's thread and received the summon in it.
async fn in_channel_thread() -> SlackDm {
  let dm = SlackDm::start().await;
  dm.home.thread_session("s-channel", THREAD_TS).await;
  dm.home.listen_thread("s-channel", THREAD_TS, Some(THREAD_TS)).await;
  dm.home.store_summon("s-channel", THREAD_TS, THREAD_TS, "U_ALLOWED").await;
  dm.api.set_thread_messages(vec![
    json!({"user": "U_ALLOWED", "ts": THREAD_TS, "text": "<@U_BOT> summon"}),
  ]);
  dm
}

#[tokio::test]
async fn a_channel_thread_reply_goes_to_its_thread_and_leaves_the_listener_files_as_they_were() {
  let dm = in_channel_thread().await;
  let home = home_of(&dm.home.features).unwrap();
  let files = || {
    let keys = listener_files::listener_keys(&home, SLACK.name).unwrap();
    keys.into_iter().map(|key| (format!("{:?}", dm.home.listener(&SLACK, &key)), key)).collect()
  };
  let before: Vec<(String, String)> = files();
  assert!(!before.is_empty());

  send(&dm, "s-channel", "done", "reply").await.expect("the thread reply posts");

  assert_eq!(dm.api.posts()[0]["thread_ts"], json!(THREAD_TS));
  assert_eq!(files(), before);
}

#[tokio::test]
async fn a_channel_thread_reply_writes_a_markdown_link_in_slack_form() {
  let dm = in_channel_thread().await;
  let text = "see [the docs](https://example.com/x?a=1&b=2) for more";

  send(&dm, "s-channel", text, "link-reply").await.expect("the thread reply posts");

  let posted = "see <https://example.com/x?a=1&amp;b=2|the docs> for more";
  assert_eq!(dm.api.posts()[0]["text"].as_str(), Some(posted));
  assert_eq!(dm.home.stored_event("s-channel", text)["content"].as_str(), Some(text));
}

/// The reply that starts the DM of `s-dm` with a picture.
async fn send_picture(dm: &SlackDm) -> Result<Value, ThreadReplyError> {
  let dir = tempfile::tempdir().expect("a scratch directory");
  let path = dir.path().join("shot.png");
  std::fs::write(&path, b"\x89PNG\r\n\x1a\nsynthetic picture").expect("the picture writes");
  let options = ReplyOptions { pictures: &[path], ..Default::default() };
  send_with(dm, "s-dm", "the shot", "first", options).await
}

#[tokio::test]
async fn a_withdrawn_first_message_leaves_no_place_and_the_next_reply_starts_anew() {
  let dm = unplaced::<SlackDm>().await;
  dm.api.set_share_refused(true);

  send_picture(&dm).await.expect_err("the share is refused");

  assert!(dm.api.thread().is_empty(), "the first message is deleted");
  let home = home_of(&dm.home.features).unwrap();
  let keys = listener_files::listener_keys(&home, SLACK.name).unwrap();
  assert!(keys.is_empty(), "{keys:?}");
  send(&dm, "s-dm", "again", "second").await.expect("a new DM starts");
  assert_eq!(dm.posted().last().unwrap().root, None);
}

/// A picture that is refused when its first message cannot be deleted, and a second post that is refused: the first
/// message stays with its place, and the error says where it is.
#[tokio::test]
async fn a_failure_after_the_post_names_the_message_and_keeps_its_place() {
  let _delays = crate::test_support::keyed_post_retry_delays_for_test([Duration::ZERO; 2]);
  for undeletable in [true, false] {
    let dm = unplaced::<SlackDm>().await;
    let refused = if undeletable {
      dm.api.set_share_refused(true);
      dm.api.set_delete_refused();
      send_picture(&dm).await
    } else {
      dm.api.reject_post_key("long#2");
      send(&dm, "s-dm", &"x".repeat(SLACK.max_post_chars + 1), "long").await
    };

    let error = refused.unwrap_err().to_string();
    let root = &dm.posted()[0].id;
    let place = dm.home.listener(&SLACK, &SlackDm::listener_key(root)).expect("the place stays");
    assert_eq!(place.session_id, "s-dm");
    for named in ["D_TEST", root, "stays registered"] {
      assert!(error.contains(named), "{named}: {error}");
    }
  }
}

#[tokio::test]
async fn a_failed_bot_identity_lookup_posts_nothing() {
  let dm = unplaced::<SlackDm>().await;
  dm.api.set_identity_refused();

  send(&dm, "s-dm", "hi", "first").await.expect_err("the identity lookup fails");

  assert!(dm.api.posts().is_empty());
}

#[tokio::test]
async fn an_answer_during_a_withdrawal_registers_no_place_for_the_deleted_message() {
  let dm = SlackDm::start().await;
  // The lock's holders are counted below, and `cargo test` runs every test in one process, so the session id is this
  // test's alone.
  let session_id = "s-withdrawing";
  dm.home.plain_session(session_id).await;
  let root = dm.open("the root", session_id).await.root_id;
  // The start holds the session lock while it takes its root back.
  let lock = session_lock_for(session_id);
  let start = Arc::clone(&lock).lock_owned().await;
  let holders = Arc::strong_count(&lock);
  let id = dm.message_id(1);

  let answered = Cell::new(false);
  let answer = async {
    dm.answer(&root, &id, "an early answer").await;
    answered.set(true);
  };
  let withdrawal = async {
    // Waiting for the lock, the answer holds one more clone of it. An answer that ended without it registered early.
    tokio::time::timeout(Duration::from_secs(5), async {
      while Arc::strong_count(&lock) == holders && !answered.get() {
        tokio::task::yield_now().await;
      }
    })
    .await
    .expect("the answer neither waited for the session lock nor finished within 5 s");
    dm.api.set_thread_messages(Vec::new());
    drop(start);
  };
  tokio::join!(answer, withdrawal);

  assert!(dm.home.listener(&SLACK, &SlackDm::listener_key(&root)).is_none());
}

#[tokio::test]
async fn a_session_name_cannot_break_the_slack_link() {
  let dm = SlackDm::start().await;
  dm.home.create_session("s-dm", "a & <b> | c", Map::new()).await;

  send(&dm, "s-dm", "hi", "first").await.expect("the DM opens");

  let link = "<https://charlie.synthetic.test/?session=s-dm|a &amp; &lt;b&gt; ¦ c>";
  assert_eq!(dm.posted()[0].text, format!("{link}\nhi"));
}

/// The text the DM's thread holds in `count` messages, without the session line above it.
fn text_in_thread(dm: &SlackDm, count: usize) -> String {
  let thread = dm.api.thread();
  assert_eq!(thread.len(), count);
  let joined: String = thread.iter().map(|message| message["text"].as_str().unwrap()).collect();
  joined.split_once('\n').unwrap().1.to_string()
}

#[tokio::test]
async fn a_reply_at_the_limit_splits_into_posts_that_each_fit() {
  let dm = unplaced::<SlackDm>().await;
  let text = "x".repeat(SLACK.max_post_chars);

  let receipt = send(&dm, "s-dm", &text, "long").await.expect("the DM opens");

  assert!(dm.posted().iter().all(|post| post.text.chars().count() <= SLACK.max_post_chars));
  assert_eq!(text_in_thread(&dm, 2), text);
  assert_eq!(receipt["chars"], json!(text.chars().count()));
  assert_eq!(receipt["text"], json!(text));
  let replayed = send(&dm, "s-dm", &text, "long").await.expect("the replay answers");
  assert_eq!(replayed["chars"], receipt["chars"]);
  assert_eq!(dm.posted().len(), 2, "the replay posts nothing");
}

#[tokio::test]
async fn a_retry_after_the_root_posted_adds_only_the_rest_of_the_text() {
  let _delays = crate::test_support::keyed_post_retry_delays_for_test([Duration::ZERO; 2]);
  let dm = unplaced::<SlackDm>().await;
  dm.api.reject_post_key("long#2");
  let text = "x".repeat(SLACK.max_post_chars);
  send(&dm, "s-dm", &text, "long").await.expect_err("the second post is refused");
  dm.api.clear_rejected_post_keys();

  send(&dm, "s-dm", &text, "long").await.expect("the retry posts the rest");

  assert_eq!(text_in_thread(&dm, 2), text);
}

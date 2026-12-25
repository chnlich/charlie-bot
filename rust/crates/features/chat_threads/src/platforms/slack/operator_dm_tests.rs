//! Slack's fixture for the shared operator-DM scenarios (`listener/operator_dm_scenarios.rs`), and the check that a
//! channel thread's reply is left as it was. The fake keeps every post in the one thread list
//! `conversations.replies` serves and answers `conversations.members` of a DM with `missing_scope`.

use std::cell::Cell;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;

use crate::channel_harness::ChannelHome;
use crate::listener::operator_dm_scenarios::{DmFixture, Posted, Sender, operator_dm_scenarios};
use crate::platforms::slack::listener_intake::handle_message;
use crate::platforms::slack::test_support::{FakeApi, Home, recent_ts};
use crate::platforms::slack::thread_adapter::SlackThreadAdapter;
use crate::platforms::slack::thread_contract::SLACK;
use crate::thread_base::{ThreadAdapter, ThreadPlatform, ThreadReplyError};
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

  fn origin_of(&self, root: &str) -> Value {
    json!({"team_id": "T_TEST", "channel_id": "D_TEST", "thread_ts": root})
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
    let mut thread = self.api.thread();
    if !thread.iter().any(|message| message["ts"] == event["ts"]) {
      thread.push(event.clone());
      self.api.set_thread_messages(thread);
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

#[tokio::test]
async fn a_channel_thread_reply_writes_a_markdown_link_in_slack_form() {
  const THREAD_TS: &str = "1700000000.000050";
  let api = FakeApi::start(&[]).await;
  let home = Home::with_api(&api);
  let session = home.thread_session("s-channel", THREAD_TS).await;
  home.listen_thread(&session.id, THREAD_TS, Some(THREAD_TS)).await;
  home.store_summon(&session.id, THREAD_TS, THREAD_TS, "U_ALLOWED").await;
  api.set_thread_messages(vec![
    json!({"user": "U_ALLOWED", "ts": THREAD_TS, "text": "<@U_BOT> summon"}),
  ]);
  let text = "see [the docs](https://example.com/x?a=1&b=2) for more";

  let adapter: Arc<dyn ThreadAdapter> =
    Arc::new(SlackThreadAdapter::with_client(Arc::clone(&home.features), Arc::clone(&api.client)));
  thread_entry::post_reply_to_thread(
    &adapter,
    &home.handles,
    &session.id,
    text,
    None,
    Some("link-reply"),
    None,
    &[],
    None,
  )
  .await
  .expect("the thread reply posts");

  assert_eq!(
    api.posts()[0]["text"].as_str(),
    Some("see <https://example.com/x?a=1&amp;b=2|the docs> for more")
  );
  assert_eq!(home.stored_event(&session.id, text)["content"].as_str(), Some(text));
}

/// A reply of session `s-dm` through the thread entry, as request `request_id`.
async fn reply(
  dm: &SlackDm,
  text: &str,
  request_id: &str,
  pictures: &[PathBuf],
) -> Result<Value, ThreadReplyError> {
  thread_entry::post_reply_to_thread(
    &dm.adapter(),
    &dm.home.handles,
    "s-dm",
    text,
    None,
    Some(request_id),
    None,
    pictures,
    None,
  )
  .await
}

async fn fresh_dm() -> SlackDm {
  let dm = SlackDm::start().await;
  dm.home.plain_session("s-dm").await;
  dm
}

/// The root id of the DM's first post, and whether its place is registered to `s-dm`.
fn root_and_place(dm: &SlackDm) -> (String, bool) {
  let root = dm.posted()[0].id.clone();
  let listener = dm.home.listener(&SLACK, &dm.listener_key(&root));
  (root, listener.is_some_and(|file| file.session_id == "s-dm"))
}

fn picture(dir: &TempDir) -> PathBuf {
  let path = dir.path().join("shot.png");
  std::fs::write(&path, b"\x89PNG\r\n\x1a\nsynthetic picture").expect("the picture writes");
  path
}

#[tokio::test]
async fn a_withdrawn_first_message_leaves_no_place_and_the_next_reply_starts_anew() {
  let dm = fresh_dm().await;
  let dir = tempfile::tempdir().expect("a scratch directory");
  dm.api.set_share_refused(true);

  reply(&dm, "the shot", "first", &[picture(&dir)]).await.expect_err("the share is refused");

  assert!(dm.api.thread().is_empty(), "the first message is deleted");
  let home = crate::listener::arrival::home_of(&dm.home.features).unwrap();
  let keys = charliebot_store::listener_files::listener_keys(&home, SLACK.name).unwrap();
  assert!(keys.is_empty(), "{keys:?}");
  reply(&dm, "again", "second", &[]).await.expect("a new DM starts");
  assert_eq!(dm.posted().last().unwrap().root, None);
}

#[tokio::test]
async fn a_first_message_that_cannot_be_deleted_keeps_its_place_and_says_so() {
  let dm = fresh_dm().await;
  let dir = tempfile::tempdir().expect("a scratch directory");
  dm.api.set_share_refused(true);
  dm.api.set_delete_refused();

  let error = reply(&dm, "the shot", "first", &[picture(&dir)]).await.unwrap_err().to_string();

  let (root, registered) = root_and_place(&dm);
  assert!(registered);
  assert!(error.contains("stays registered") && error.contains(&root), "{error}");
}

#[tokio::test]
async fn a_failure_after_the_post_names_the_message_and_keeps_its_place() {
  let _delays = crate::test_support::keyed_post_retry_delays_for_test([Duration::ZERO; 2]);
  let dm = fresh_dm().await;
  dm.api.reject_post_key("long#2");

  let text = "x".repeat(SLACK.max_post_chars + 1);
  let error = reply(&dm, &text, "long", &[]).await.unwrap_err().to_string();

  let (root, registered) = root_and_place(&dm);
  assert!(registered);
  assert!(error.contains("D_TEST") && error.contains(&root), "{error}");
}

#[tokio::test]
async fn a_failed_bot_identity_lookup_posts_nothing() {
  let dm = fresh_dm().await;
  dm.api.set_identity_refused();

  reply(&dm, "hi", "first", &[]).await.expect_err("the identity lookup fails");

  assert!(dm.api.posts().is_empty());
}

#[tokio::test]
async fn an_answer_during_a_withdrawal_registers_no_place_for_the_deleted_message() {
  let dm = fresh_dm().await;
  let opened = dm
    .adapter()
    .open_operator_dm("the root", "dm-root#1", "s-dm")
    .await
    .expect("the DM opens")
    .expect("Slack has an operator DM");
  // The start holds the session lock while it takes its root back.
  let lock = thread_entry::session_lock_for("s-dm");
  let start = Arc::clone(&lock).lock_owned().await;
  let holders = Arc::strong_count(&lock);
  let id = dm.message_id(1);

  let answered = Cell::new(false);
  let answer = async {
    dm.deliver("D_TEST", Sender::Operator, &id, "an early answer", Some(&opened.root_id)).await;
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

  assert!(dm.home.listener(&SLACK, &dm.listener_key(&opened.root_id)).is_none());
}

/// The session line above `body`, for the fixture session renamed to `name`.
fn lined(name: &str, body: &str) -> String {
  format!("<https://charlie.synthetic.test/?session=s-dm|{name}>\n{body}")
}

#[tokio::test]
async fn a_session_name_cannot_break_the_slack_link() {
  let dm = SlackDm::start().await;
  dm.home.create_session("s-dm", "a & <b> | c", serde_json::Map::new()).await;

  reply(&dm, "hi", "first", &[]).await.expect("the DM opens");

  assert_eq!(dm.posted()[0].text, lined("a &amp; &lt;b&gt; ¦ c", "hi"));
}

#[tokio::test]
async fn a_reply_at_the_limit_splits_into_posts_that_each_fit() {
  let dm = fresh_dm().await;
  let text = "x".repeat(SLACK.max_post_chars);

  let receipt = reply(&dm, &text, "long", &[]).await.expect("the DM opens");

  let posted = dm.posted();
  assert_eq!(posted.len(), 2);
  assert!(posted.iter().all(|post| post.text.chars().count() <= SLACK.max_post_chars));
  let first = posted[0].text.split_once('\n').unwrap().1;
  assert_eq!(format!("{first}{}", posted[1].text), text);
  assert_eq!(receipt["chars"], json!(text.chars().count()));
  assert_eq!(receipt["text"], json!(text));
  let replayed = reply(&dm, &text, "long", &[]).await.expect("the replay answers");
  assert_eq!(replayed["chars"], receipt["chars"]);
  assert_eq!(dm.posted().len(), 2, "the replay posts nothing");
}

#[tokio::test]
async fn a_retry_after_the_root_posted_adds_only_the_rest_of_the_text() {
  let _delays = crate::test_support::keyed_post_retry_delays_for_test([Duration::ZERO; 2]);
  let dm = fresh_dm().await;
  dm.api.reject_post_key("long#2");
  let text = "x".repeat(SLACK.max_post_chars);
  reply(&dm, &text, "long", &[]).await.expect_err("the second post is refused");
  dm.api.clear_rejected_post_keys();

  reply(&dm, &text, "long", &[]).await.expect("the retry posts the rest");

  let thread = dm.api.thread();
  assert_eq!(thread.len(), 2, "one root and one reply");
  let first = thread[0]["text"].as_str().unwrap().split_once('\n').unwrap().1;
  assert_eq!(format!("{first}{}", thread[1]["text"].as_str().unwrap()), text);
}

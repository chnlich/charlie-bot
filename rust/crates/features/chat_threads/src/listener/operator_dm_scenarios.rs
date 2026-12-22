//! The operator-DM behaviour, one body for every platform. A platform joins by implementing `DmFixture` over its
//! test home and fake server and invoking `operator_dm_scenarios!`.

use std::sync::Arc;

use axum::http::StatusCode;
use charliebot_tasks::session_archive::{self, ArchiveMode};
use serde_json::Value;

use crate::channel_harness::ChannelHome;
use crate::config::configured_mode;
use crate::listener::operator_dm::UNRECEIVED_ANSWER;
use crate::listener::{arrival, backfill};
use crate::thread_base::{ThreadAdapter, ThreadPlatform, ThreadReplyError};
use crate::thread_entry;

/// One message the platform's fake received from the bot.
pub(crate) struct Posted {
  pub channel: String,
  pub text: String,
  /// The thread root the post replies to; None for a top-level post.
  pub root: Option<String>,
  pub id: String,
}

/// Who sends a message the fake delivers.
#[derive(Clone, Copy)]
pub(crate) enum Sender {
  Operator,
  Person,
}

/// A platform's test home and fake server.
pub(crate) trait DmFixture: Sized {
  async fn start() -> Self;
  fn home(&self) -> &ChannelHome;
  fn platform(&self) -> &'static ThreadPlatform;
  fn adapter(&self) -> Arc<dyn ThreadAdapter>;
  /// The operator's direct-message channel.
  fn dm_channel(&self) -> String;
  /// Another person's direct-message channel with the bot.
  fn other_dm_channel(&self) -> String;
  fn listener_key(&self, root: &str) -> String;
  fn posted(&self) -> Vec<Posted>;
  /// A message id newer than every post the fake has made, distinct per `offset`.
  fn message_id(&self, offset: u32) -> String;
  /// Delivers a live message event; returns the session that took it.
  async fn deliver(
    &self,
    channel: &str,
    sender: Sender,
    id: &str,
    text: &str,
    root: Option<&str>,
  ) -> Option<String>;
  /// Makes the thread read of `root` hold the root post and one operator message.
  fn hold_unread(&self, root: &str, id: &str, text: &str);
}

async fn send<F: DmFixture>(
  fixture: &F,
  session_id: &str,
  text: &str,
  request_id: &str,
  agent_session: Option<&str>,
) -> Result<Value, ThreadReplyError> {
  thread_entry::post_reply_to_thread(
    &fixture.adapter(),
    &fixture.home().handles,
    session_id,
    text,
    None,
    Some(request_id),
    None,
    &[],
    agent_session,
  )
  .await
}

/// A home whose session `s-dm` has started its operator DM, and the root message's id.
async fn started<F: DmFixture>() -> (F, String) {
  let fixture = F::start().await;
  fixture.home().plain_session("s-dm").await;
  send(&fixture, "s-dm", "the question", "start", None).await.expect("the reply opens the DM");
  let root = fixture.posted()[0].id.clone();
  (fixture, root)
}

pub(crate) async fn a_reply_with_no_place_opens_the_dm_and_a_second_stays_in_its_thread<
  F: DmFixture,
>() {
  // The reply command's preflight passes a session with no place yet: the post is what opens it.
  let unplaced = F::start().await;
  unplaced.home().plain_session("s-dm").await;
  let preflight = thread_entry::check_reply_to_thread(
    &unplaced.adapter(),
    &unplaced.home().handles,
    "s-dm",
    "the question",
    None,
    None,
  )
  .await
  .expect("a reply with no place passes the preflight");
  assert_eq!(preflight["read_required"], false);

  let (fixture, root) = started::<F>().await;
  let posted = fixture.posted();
  assert_eq!(posted.len(), 1, "the first body is the root and posts once");
  assert_eq!(posted[0].channel, fixture.dm_channel());
  assert_eq!(posted[0].root, None, "the root is a top-level message");
  let file = fixture
    .home()
    .listener(fixture.platform(), &fixture.listener_key(&root))
    .expect("the DM place registers");
  assert_eq!(file.session_id, "s-dm");
  let thread = fixture.platform().id_key.bare(&root);
  assert_eq!(file.read_points.get(thread), Some(&root), "the read point starts at the root");

  send(&fixture, "s-dm", "more", "second", None).await.expect("the second text posts");
  let posted = fixture.posted();
  assert_eq!(posted.len(), 2);
  assert_eq!(posted[1].root.as_deref(), Some(root.as_str()), "it replies in the thread");

  send(&fixture, "s-dm", "the question", "start", None).await.expect("a replayed send answers");
  assert_eq!(fixture.posted().len(), 2, "the replay posts nothing");
}

/// The pending-wake check reads the place's kind from the key; `web_reply`'s tests cover the reminder it leads to.
pub(crate) async fn the_dm_place_is_recognised_from_its_stored_key<F: DmFixture>() {
  let (fixture, root) = started::<F>().await;
  let hook = fixture
    .home()
    .features
    .hooks
    .listener_platforms()
    .find(|(name, _)| *name == fixture.platform().name)
    .map(|(_, hook)| hook)
    .expect("the platform registers its listener hook");
  assert!(hook.operator_dm_place(&fixture.listener_key(&root)));
}

pub(crate) async fn an_answer_between_the_post_and_the_registration_wakes_the_session<
  F: DmFixture,
>() {
  let fixture = F::start().await;
  fixture.home().plain_session("s-dm").await;
  let dm = fixture
    .adapter()
    .open_operator_dm("the root", "dm-root#1", "s-dm")
    .await
    .expect("the DM opens")
    .expect("the platform has an operator DM");

  let id = fixture.message_id(1);
  let landed = fixture
    .deliver(&fixture.dm_channel(), Sender::Operator, &id, "an early answer", Some(&dm.root_id))
    .await;

  assert_eq!(landed.as_deref(), Some("s-dm"));
  assert!(
    fixture.home().listener(fixture.platform(), &fixture.listener_key(&dm.root_id)).is_some()
  );
  assert!(fixture.home().stored("s-dm").contains("an early answer"));
}

pub(crate) async fn an_answer_already_in_the_thread_does_not_fail_the_start<F: DmFixture>() {
  let fixture = F::start().await;
  fixture.home().plain_session("s-dm").await;
  fixture.hold_unread("unposted-root", &fixture.message_id(999_999), "already here");

  send(&fixture, "s-dm", "the question", "start", None).await.expect("the start succeeds");
}

pub(crate) async fn two_concurrent_starts_give_one_root<F: DmFixture>() {
  let fixture = F::start().await;
  fixture.home().plain_session("s-dm").await;
  let (first, second) = tokio::join!(
    send(&fixture, "s-dm", "first", "start-1", None),
    send(&fixture, "s-dm", "second", "start-2", None),
  );
  first.expect("the first start posts");
  second.expect("the second start posts");

  let posted = fixture.posted();
  assert_eq!(posted.len(), 2);
  assert_eq!(posted[0].root, None);
  assert_eq!(posted[1].root.as_deref(), Some(posted[0].id.as_str()));
}

pub(crate) async fn an_operator_answer_is_delivered_with_the_operators_role<F: DmFixture>() {
  let (fixture, root) = started::<F>().await;
  let id = fixture.message_id(1);
  let landed =
    fixture.deliver(&fixture.dm_channel(), Sender::Operator, &id, "可以", Some(&root)).await;

  assert_eq!(landed.as_deref(), Some("s-dm"));
  let stored = arrival::stored_arrival(&fixture.home().features, fixture.platform(), "s-dm", &id)
    .expect("the chat log reads")
    .expect("the answer is stored")
    .to_value();
  assert_eq!(stored[fixture.platform().name]["sender_role"].as_str(), Some("operator"));
}

async fn archive_with_other_mode<F: DmFixture>(fixture: &F) -> Value {
  let features = &fixture.home().features;
  let other = match configured_mode(&features.config.get().expect("the config loads")) {
    ArchiveMode::Ttl => ArchiveMode::SelfMode,
    ArchiveMode::SelfMode => ArchiveMode::Ttl,
  };
  session_archive::write_fields(&features.store, "s-dm", other.as_str(), None).await.unwrap();
  features.store.archive_session("s-dm").await.unwrap();
  mode_of(fixture).await
}

async fn mode_of<F: DmFixture>(fixture: &F) -> Value {
  let meta = fixture.home().features.store.get_session("s-dm").await.unwrap().unwrap();
  meta.extra(session_archive::MODE_FIELD).expect("the session stores a mode").clone()
}

async fn assert_reopened<F: DmFixture>(fixture: &F, mode: Value, text: &str) {
  assert_eq!(fixture.home().features.store.task_state("s-dm").unwrap(), "open");
  assert_eq!(mode_of(fixture).await, mode, "the session keeps its archive mode");
  assert!(fixture.home().stored("s-dm").contains(text));
}

pub(crate) async fn a_live_answer_reopens_an_archived_session<F: DmFixture>() {
  let (fixture, root) = started::<F>().await;
  let mode = archive_with_other_mode(&fixture).await;
  let id = fixture.message_id(1);
  fixture.hold_unread(&root, &id, "still there?");

  let landed = fixture
    .deliver(&fixture.dm_channel(), Sender::Operator, &id, "still there?", Some(&root))
    .await;

  assert_eq!(landed.as_deref(), Some("s-dm"));
  assert_reopened(&fixture, mode, "still there?").await;
}

pub(crate) async fn the_catch_up_reopens_an_archived_session<F: DmFixture>() {
  let (fixture, root) = started::<F>().await;
  let mode = archive_with_other_mode(&fixture).await;
  fixture.hold_unread(&root, &fixture.message_id(1), "while you were away");

  backfill::catch_up_listened_threads(&fixture.adapter(), &fixture.home().handles).await.unwrap();

  assert_reopened(&fixture, mode, "while you were away").await;
}

pub(crate) async fn an_operator_message_with_no_place_gets_one_fixed_answer<F: DmFixture>() {
  let fixture = F::start().await;
  let channel = fixture.dm_channel();
  let id = fixture.message_id(1);

  assert_eq!(fixture.deliver(&channel, Sender::Operator, &id, "anyone?", None).await, None);
  fixture.deliver(&channel, Sender::Operator, &id, "anyone?", None).await;

  let posted = fixture.posted();
  assert_eq!(posted.len(), 1, "a redelivery gets no second answer");
  assert_eq!(posted[0].text, UNRECEIVED_ANSWER);
  assert_eq!(posted[0].root.as_deref(), Some(id.as_str()));

  let other = fixture.other_dm_channel();
  let id = fixture.message_id(2);
  assert_eq!(fixture.deliver(&other, Sender::Person, &id, "hello", None).await, None);
  assert_eq!(fixture.posted().len(), 1, "another person's direct message gets no answer");
}

pub(crate) async fn a_charliebot_link_posts_in_the_dm_and_a_dead_one_posts_nothing<F: DmFixture>() {
  let fixture = F::start().await;
  fixture.home().plain_session("s-dm").await;

  let refused =
    send(&fixture, "s-dm", concat!("see [it](", "~", "/nonexistent/page.html)"), "dead", None)
      .await
      .unwrap_err();
  assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
  assert!(fixture.posted().is_empty(), "a refused reply leaves nothing in the DM");

  let text = "see https://charliebot.example/absolute_filepath/home/u/page.html";
  send(&fixture, "s-dm", text, "live", None).await.expect("the DM audience may open the link");
  assert_eq!(fixture.posted()[0].text, text);
}

pub(crate) async fn a_named_thread_with_no_place_is_refused_and_opens_nothing<F: DmFixture>() {
  let fixture = F::start().await;
  fixture.home().plain_session("s-dm").await;

  let refused = thread_entry::post_reply_to_thread(
    &fixture.adapter(),
    &fixture.home().handles,
    "s-dm",
    "hi",
    Some(&fixture.message_id(1)),
    Some("named"),
    None,
    &[],
    None,
  )
  .await
  .unwrap_err();

  assert_eq!(refused.status, StatusCode::CONFLICT, "{refused}");
  assert!(fixture.posted().is_empty());
  let home = arrival::home_of(&fixture.home().features).unwrap();
  let keys = charliebot_store::listener_files::listener_keys(&home, fixture.platform().name);
  assert!(keys.unwrap().is_empty(), "no place registers");
}

pub(crate) async fn an_agent_starts_a_dm_only_for_its_own_session<F: DmFixture>() {
  let fixture = F::start().await;
  fixture.home().plain_session("s-dm").await;

  let refused = send(&fixture, "s-dm", "hi", "other", Some("s-other")).await.unwrap_err();
  assert_eq!(refused.status, StatusCode::FORBIDDEN, "{refused}");
  assert!(fixture.posted().is_empty());

  send(&fixture, "s-dm", "hi", "own", Some("s-dm")).await.expect("its own agent may");
}

macro_rules! operator_dm_scenarios {
  ($fixture:ty, $($name:ident),* $(,)?) => {
    $(
      #[tokio::test]
      async fn $name() {
        crate::listener::operator_dm_scenarios::$name::<$fixture>().await;
      }
    )*
  };
  ($fixture:ty) => {
    operator_dm_scenarios!(
      $fixture,
      a_reply_with_no_place_opens_the_dm_and_a_second_stays_in_its_thread,
      the_dm_place_is_recognised_from_its_stored_key,
      an_answer_between_the_post_and_the_registration_wakes_the_session,
      an_answer_already_in_the_thread_does_not_fail_the_start,
      two_concurrent_starts_give_one_root,
      an_operator_answer_is_delivered_with_the_operators_role,
      a_live_answer_reopens_an_archived_session,
      the_catch_up_reopens_an_archived_session,
      an_operator_message_with_no_place_gets_one_fixed_answer,
      a_charliebot_link_posts_in_the_dm_and_a_dead_one_posts_nothing,
      an_agent_starts_a_dm_only_for_its_own_session,
      a_named_thread_with_no_place_is_refused_and_opens_nothing,
    );
  };
}
pub(crate) use operator_dm_scenarios;

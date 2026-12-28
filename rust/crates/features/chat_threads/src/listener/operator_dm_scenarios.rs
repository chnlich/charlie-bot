//! The operator-DM behaviour, one body for every platform. A platform joins by implementing `DmFixture` over its
//! test home and fake server and invoking `operator_dm_scenarios!`.

use std::sync::Arc;

use axum::http::StatusCode;
use charliebot_store::metadata::UtcDateTime;
use charliebot_tasks::session_archive::{self, ArchiveMode};
use serde_json::{Map, Value};

use crate::channel_harness::ChannelHome;
use crate::config::configured_mode;
use crate::listener::catch_up_retry::CatchUpRetry;
use crate::listener::operator_dm_unreceived::{FAILED, TAKEN, UNANSWERING, instruction};
use crate::listener::{arrival, backfill};
use crate::session_line::LinkForm;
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
  /// The stored origin of the DM thread `root` starts.
  fn origin_of(&self, root: &str) -> Value;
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
  let (line, body) = posted[0].text.split_once('\n').expect("the root holds a line above the text");
  assert!(line.contains("session s-dm"), "{line}");
  assert!(line.contains("https://charlie.synthetic.test/") && line.contains("s-dm"), "{line}");
  assert_eq!(body, "the question");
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
  assert_eq!(posted[1].text, "more");

  send(&fixture, "s-dm", "the question", "start", None).await.expect("a replayed send answers");
  assert_eq!(fixture.posted().len(), 2, "the replay posts nothing");

  send(&fixture, "s-dm", "the question", "again", None).await.expect("a new send posts");
  let posted = fixture.posted();
  assert_eq!(posted.len(), 3, "a new send of the first text is not a retry of the first send");
  assert_eq!(posted[2].text, "the question");
}

/// A name longer than a post still opens the DM: the line is cut to fit and every post stays within the limit.
pub(crate) async fn a_name_too_long_for_a_post_still_opens_the_dm<F: DmFixture>() {
  let fixture = F::start().await;
  let name = "n".repeat(fixture.platform().max_post_chars);
  fixture.home().create_session("s-dm", &name, Map::new()).await;

  send(&fixture, "s-dm", "hi", "start", None).await.expect("the DM opens");

  let posted = fixture.posted();
  let limit = fixture.platform().max_post_chars;
  assert!(posted.iter().all(|post| post.text.chars().count() <= limit), "every post fits");
  let (line, first) =
    posted[0].text.split_once('\n').expect("the root holds a line above the text");
  assert!(line.contains("https://charlie.synthetic.test/"), "{line}");
  assert_eq!(posted.len(), 1, "a long name does not split a short reply");
  assert_eq!(first, "hi");
}

/// The operator's answer to a post of an eloned session reaches the successor, and the source stays archived.
pub(crate) async fn an_answer_after_an_elone_reaches_the_successor<F: DmFixture>() {
  let (fixture, root) = started::<F>().await;
  let successor = fixture.home().elone_all("s-dm").await;
  let id = fixture.message_id(1);

  let landed =
    fixture.deliver(&fixture.dm_channel(), Sender::Operator, &id, "可以", Some(&root)).await;

  assert_eq!(landed.as_deref(), Some(successor.as_str()));
  let file = fixture.home().listener(fixture.platform(), &fixture.listener_key(&root)).unwrap();
  assert_eq!(file.session_id, successor);
  assert_eq!(fixture.home().replaced("s-dm").await, (Some(successor.clone()), true));
  fixture.home().receive_pending(&successor);
  send(&fixture, &successor, "noted", "after", None).await.expect("the successor answers");
  // Discord answers the newest message of the chain, the other platforms the thread's root.
  let answered = fixture.posted().pop().expect("the successor's post").root;
  assert!(answered == Some(root) || answered == Some(id), "{answered:?}");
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

  let handles = &fixture.home().handles;
  let places = backfill::thread_places(&fixture.adapter(), handles).unwrap();
  let platform = fixture.platform();
  CatchUpRetry::default().walk(&handles.features, platform, places).await.unwrap();

  assert_reopened(&fixture, mode, "while you were away").await;
}

pub(crate) async fn an_operator_message_that_answers_nothing_gets_one_line<F: DmFixture>() {
  let fixture = F::start().await;
  let channel = fixture.dm_channel();
  let id = fixture.message_id(1);

  assert_eq!(fixture.deliver(&channel, Sender::Operator, &id, "anyone?", None).await, None);
  fixture.deliver(&channel, Sender::Operator, &id, "anyone?", None).await;

  let posted = fixture.posted();
  assert_eq!(posted.len(), 1, "a redelivery gets no second answer");
  assert_eq!(posted[0].text, UNANSWERING.text(false));
  assert_eq!(posted[0].root.as_deref(), Some(id.as_str()));

  let other = fixture.other_dm_channel();
  let id = fixture.message_id(2);
  assert_eq!(fixture.deliver(&other, Sender::Person, &id, "hello", None).await, None);
  assert_eq!(fixture.posted().len(), 1, "another person's direct message gets no answer");
}

/// A home whose DM holds `text` as a bot message no session listens to, and that message's id.
async fn unlistened<F: DmFixture>(text: &str) -> (F, String) {
  let fixture = F::start().await;
  let dm = fixture
    .adapter()
    .open_operator_dm(text, "report#1", "s-gone")
    .await
    .expect("the DM opens")
    .expect("the platform has an operator DM");
  (fixture, dm.root_id)
}

/// The operator's answer to `root`, delivered as message `id`; returns the session that took it.
async fn answer<F: DmFixture>(fixture: &F, root: &str, id: &str, text: &str) -> Option<String> {
  fixture.deliver(&fixture.dm_channel(), Sender::Operator, id, text, Some(root)).await
}

/// The texts of the lines posted after the unlistened message.
fn lines<F: DmFixture>(fixture: &F) -> Vec<String> {
  fixture.posted().into_iter().skip(1).map(|post| post.text).collect()
}

pub(crate) async fn an_answer_to_an_unlistened_post_starts_one_session<F: DmFixture>() {
  let (fixture, root) = unlistened::<F>("部署完成了，可以合并吗？").await;

  let first = fixture.message_id(1);

  let session = answer(&fixture, &root, &first, "可以合并").await;
  assert!(session.is_some(), "a session starts: {:?}", lines(&fixture));
  let session = session.unwrap();

  let file = fixture
    .home()
    .listener(fixture.platform(), &fixture.listener_key(&root))
    .expect("the new session listens to the thread");
  assert_eq!(file.session_id, session);
  let input = fixture
    .home()
    .events(&session)
    .into_iter()
    .find(|event| event["type"] == "agent_message")
    .expect("the answer is an input");
  let content = input["content"].as_str().expect("the input has content");
  assert!(content.contains("部署完成了，可以合并吗？"), "{content}");
  assert!(content.contains(&instruction(Some("s-gone"))), "{content}");
  assert_eq!(input[fixture.platform().name]["sender_role"], "operator");
  assert_eq!(lines(&fixture), [TAKEN.text(true)]);

  let inputs_of = || {
    let events = fixture.home().events(&session);
    events.into_iter().filter(|event| event["type"] == "agent_message").collect::<Vec<_>>()
  };
  let stored = inputs_of().len();
  answer(&fixture, &root, &first, "可以合并").await;
  assert_eq!(inputs_of().len(), stored, "a redelivery stores no input");
  assert_eq!(
    answer(&fixture, &root, &fixture.message_id(2), "顺便打个标签").await,
    Some(session.clone())
  );
  assert!(fixture.home().stored(&session).contains("顺便打个标签"));
  assert_eq!(lines(&fixture), [TAKEN.text(true)]);

  // The new session's turn receives its inputs, as a round claims them, and its reply goes to the thread.
  let inputs: Vec<String> =
    inputs_of().iter().map(|event| event["id"].as_str().unwrap().to_string()).collect();
  let inputs: Vec<&str> = inputs.iter().map(String::as_str).collect();
  let started_at = UtcDateTime::now().to_str();
  fixture.home().launch_run(&session, "run-1", &inputs, &started_at);
  send(&fixture, &session, "好的", "reply", None).await.expect("the new session replies");
  let bare = |id: &str| fixture.platform().id_key.bare(id).to_string();
  let posted = fixture.posted().pop().expect("the reply posted");
  assert_eq!(posted.channel, fixture.dm_channel());
  // A Discord reply names the message it answers, which is in the thread.
  if fixture.platform().name != "discord" {
    assert_eq!(posted.root.as_deref().map(bare), Some(bare(&root)));
  }
}

pub(crate) async fn an_answer_in_an_english_thread_gets_an_english_line<F: DmFixture>() {
  let (fixture, root) = unlistened::<F>("Disk is 90% full.").await;

  answer(&fixture, &root, &fixture.message_id(1), "clean it up").await.expect("a session starts");

  assert_eq!(lines(&fixture), [TAKEN.text(false)]);
}

pub(crate) async fn a_failed_start_says_so_once<F: DmFixture>() {
  let (fixture, root) = unlistened::<F>("Disk is 90% full.").await;
  // A plain file where the new session's directory goes makes its creation fail.
  let channel = fixture.dm_channel();
  let origin = fixture.origin_of(&root);
  let summon = fixture.adapter().dm_summon(&origin, &root).await.expect("the platform names it");
  let sessions = fixture.home().features.config.get().unwrap().sessions_dir();
  std::fs::write(sessions.join(&summon.session_id), "").unwrap();
  let id = fixture.message_id(1);

  for _ in 0..2 {
    let landed = fixture.deliver(&channel, Sender::Operator, &id, "clean it up", Some(&root)).await;
    assert_eq!(landed, None);
  }

  assert_eq!(lines(&fixture), [FAILED.text(false)]);
}

pub(crate) async fn another_persons_answer_starts_nothing<F: DmFixture>() {
  let (fixture, root) = unlistened::<F>("Disk is 90% full.").await;
  let id = fixture.message_id(1);

  let landed =
    fixture.deliver(&fixture.dm_channel(), Sender::Person, &id, "mine", Some(&root)).await;

  assert_eq!(landed, None);
  assert!(lines(&fixture).is_empty());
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

  // A link to a page that no cold read has read is refused, both before the DM opens and in its thread.
  let store = &fixture.home().features.store;
  let artifacts = store.session_dir("s-dm").join("artifacts");
  std::fs::create_dir_all(&artifacts).unwrap();
  let sitrep = artifacts.join("sitrep_dm.html");
  std::fs::write(&sitrep, "Done.").unwrap();
  let unread = format!("see https://charlie.synthetic.test/absolute_filepath{}", sitrep.display());
  let held = send(&fixture, "s-dm", &unread, "unread", None).await.unwrap_err();
  assert_eq!(held.status, StatusCode::UNPROCESSABLE_ENTITY, "{held}");
  assert!(fixture.posted().is_empty(), "a held reply leaves nothing in the DM");

  let page = "https://charlie.synthetic.test/absolute_filepath/home/u/artifacts/page.html?diff=1";
  // The page lies in another folder than the posting session's; one link is plain, one already stamped by its maker.
  let original = format!("see {page}#old and {page}#cbsession=maker&section=fork-2。然后");
  let text = original.as_str();
  send(&fixture, "s-dm", text, "live", None).await.expect("the DM audience may open the link");
  let stamped =
    format!("see {page}#cbsession=s-dm&section=old and {page}#cbsession=s-dm&section=fork-2。然后");
  assert!(fixture.posted()[0].text.ends_with(&stamped));
  assert_eq!(reply_event(&fixture, "s-dm", text)["content"], text);
  send(&fixture, "s-dm", text, "again", None).await.expect("the thread accepts the link");
  assert_eq!(fixture.posted()[1].text, stamped);

  send(&fixture, "s-dm", &unread, "unread-thread", None)
    .await
    .expect_err("the thread holds it too");
  assert_eq!(fixture.posted().len(), 2);
  let read = serde_json::json!({
    "type": charliebot_core::event_types::COLD_READ_CHECK,
    "name": charliebot_tasks::cold_read::PAGE,
    (charliebot_tasks::page_read::PAGE_FIELD): sitrep,
    (charliebot_tasks::page_read::READ_ID_FIELD): "run-read",
    (charliebot_tasks::page_read::FINDINGS_FIELD): [],
  });
  fixture.home().features.store.persist_and_broadcast("s-dm", read).await.unwrap();
  send(&fixture, "s-dm", &unread, "read", None).await.expect("a read page goes out");
  assert_eq!(fixture.posted().len(), 3);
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

/// The session's stored reply event whose content is the session's own `text`.
fn reply_event<F: DmFixture>(fixture: &F, session_id: &str, text: &str) -> Value {
  fixture
    .home()
    .events(session_id)
    .into_iter()
    .find(|event| {
      event["type"].as_str() == Some(fixture.platform().reply_event_type)
        && event["content"].as_str() == Some(text)
    })
    .unwrap_or_else(|| {
      panic!("{text:?} is stored for {session_id}: {}", fixture.home().stored(session_id))
    })
}

/// A `[label](url)` in a reply posts in the platform's link form — Slack's `<url|label>`, the text as written on
/// a plain platform — the stored reply event keeps the session's own text, and a retried send posts nothing twice.
pub(crate) async fn a_markdown_link_posts_in_the_platforms_link_form<F: DmFixture>() {
  let fixture = F::start().await;
  fixture.home().plain_session("s-dm").await;
  let text = "see [a & <b> | c](https://example.com/x?a=1&b=2) for more";
  let posted_text = match fixture.platform().link_form {
    LinkForm::Slack => "see <https://example.com/x?a=1&amp;b=2|a &amp; &lt;b&gt; ¦ c> for more",
    LinkForm::Plain => text,
  };

  send(&fixture, "s-dm", text, "start", None).await.expect("the reply opens the DM");

  let posted = fixture.posted();
  assert_eq!(posted.len(), 1, "the first body is the root and posts once");
  let (_, body) = posted[0].text.split_once('\n').expect("the root holds a line above the text");
  assert_eq!(body, posted_text);
  assert_eq!(reply_event(&fixture, "s-dm", text)["content"].as_str(), Some(text));

  send(&fixture, "s-dm", text, "second", None).await.expect("the second text posts");
  assert_eq!(fixture.posted()[1].text, posted_text);

  send(&fixture, "s-dm", text, "start", None).await.expect("a replayed send answers");
  assert_eq!(fixture.posted().len(), 2, "the replay posts nothing");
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
      a_name_too_long_for_a_post_still_opens_the_dm,
      the_dm_place_is_recognised_from_its_stored_key,
      an_answer_between_the_post_and_the_registration_wakes_the_session,
      an_answer_already_in_the_thread_does_not_fail_the_start,
      two_concurrent_starts_give_one_root,
      an_operator_answer_is_delivered_with_the_operators_role,
      a_live_answer_reopens_an_archived_session,
      the_catch_up_reopens_an_archived_session,
      an_operator_message_that_answers_nothing_gets_one_line,
      an_answer_to_an_unlistened_post_starts_one_session,
      an_answer_in_an_english_thread_gets_an_english_line,
      a_failed_start_says_so_once,
      another_persons_answer_starts_nothing,
      a_charliebot_link_posts_in_the_dm_and_a_dead_one_posts_nothing,
      a_markdown_link_posts_in_the_platforms_link_form,
      an_agent_starts_a_dm_only_for_its_own_session,
      a_named_thread_with_no_place_is_refused_and_opens_nothing,
      an_answer_after_an_elone_reaches_the_successor,
    );
  };
}
pub(crate) use operator_dm_scenarios;

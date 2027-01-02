//! The operator-DM behaviour, one body for every platform. A platform joins by implementing `DmFixture` over its
//! test home and fake server and invoking `operator_dm_scenarios!`.

use std::path::PathBuf;
use std::sync::Arc;

use axum::http::StatusCode;
use charliebot_store::metadata::UtcDateTime;
use charliebot_tasks::session_archive::{self, ArchiveMode};
use serde_json::{Map, Value};

use crate::channel_harness::ChannelHome;
use crate::config::configured_mode;
use crate::listener::catch_up_retry::CatchUpRetry;
use crate::listener::operator_dm_unreceived::{FAILED, TAKEN, UNANSWERING, instruction};
use crate::listener::place::listener_hook;
use crate::listener::{arrival, backfill};
use crate::session_line::LinkForm;
use crate::thread_base::{OpenedPlace, ThreadAdapter, ThreadPlatform, ThreadReplyError};
use crate::thread_entry;

/// One message the platform's fake received from the bot.
pub(crate) struct Posted {
  pub channel: String,
  pub text: String,
  /// The message the post answers, as the platform's post names it: the thread's root, or on Discord the message it
  /// replies to. None for a top-level post.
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
  const PLATFORM: &'static ThreadPlatform;
  /// The operator's direct-message channel.
  const DM_CHANNEL: &'static str;
  /// Another person's direct-message channel with the bot.
  const OTHER_DM_CHANNEL: &'static str;

  async fn start() -> Self;
  fn home(&self) -> &ChannelHome;
  fn adapter(&self) -> Arc<dyn ThreadAdapter>;
  fn listener_key(root: &str) -> String;
  fn posted(&self) -> Vec<Posted>;
  /// A message id newer than every post the fake has made, distinct per `offset`.
  fn message_id(&self, offset: u32) -> String;
  /// A message of `sender` in `channel`, an answer to the message `answered` when given, as the platform's live event
  /// carries it. The fake's reads hold it from here on.
  fn write(
    &self,
    channel: &str,
    sender: Sender,
    id: &str,
    text: &str,
    answered: Option<&str>,
  ) -> Value;
  /// Delivers the live event of a written message; returns the session that took it.
  async fn receive(&self, message: Value) -> Option<String>;

  /// The operator writes and the platform delivers an answer to the message `answered` in their direct message.
  async fn answer(&self, answered: &str, id: &str, text: &str) -> Option<String> {
    self.receive(self.write(Self::DM_CHANNEL, Sender::Operator, id, text, Some(answered))).await
  }

  /// A direct message the bot posted and registered no place for, as the post of `session_id`.
  async fn open(&self, text: &str, session_id: &str) -> OpenedPlace {
    let opened = self.adapter().open_operator_dm(text, "opened#1", session_id).await;
    opened.expect("the DM opens").expect("the platform has an operator DM")
  }
}

/// What a reply call names beside its session, text and request id.
#[derive(Default)]
pub(crate) struct ReplyOptions<'a> {
  pub thread: Option<&'a str>,
  pub pictures: &'a [PathBuf],
  pub agent_session: Option<&'a str>,
}

pub(crate) async fn send_with<F: DmFixture>(
  fixture: &F,
  session_id: &str,
  text: &str,
  request_id: &str,
  options: ReplyOptions<'_>,
) -> Result<Value, ThreadReplyError> {
  thread_entry::post_reply_to_thread(
    &fixture.adapter(),
    &fixture.home().handles,
    session_id,
    text,
    options.thread,
    Some(request_id),
    None,
    options.pictures,
    options.agent_session,
    None,
  )
  .await
}

pub(crate) async fn send<F: DmFixture>(
  fixture: &F,
  session_id: &str,
  text: &str,
  request_id: &str,
) -> Result<Value, ThreadReplyError> {
  send_with(fixture, session_id, text, request_id, ReplyOptions::default()).await
}

/// A home with the session `s-dm`, which has no place yet.
pub(crate) async fn unplaced<F: DmFixture>() -> F {
  let fixture = F::start().await;
  fixture.home().plain_session("s-dm").await;
  fixture
}

/// A home whose session `s-dm` has started its operator DM, and the root message's id.
pub(crate) async fn started<F: DmFixture>() -> (F, String) {
  let fixture = unplaced::<F>().await;
  send(&fixture, "s-dm", "the question", "start").await.expect("the reply opens the DM");
  let root = fixture.posted()[0].id.clone();
  (fixture, root)
}

pub(crate) async fn a_reply_with_no_place_opens_the_dm_and_a_second_stays_in_its_thread<
  F: DmFixture,
>() {
  let fixture = unplaced::<F>().await;
  // The reply command's preflight passes a session with no place yet: the post is what opens it.
  let (adapter, handles) = (fixture.adapter(), &fixture.home().handles);
  let preflight =
    thread_entry::check_reply_to_thread(&adapter, handles, "s-dm", "hi", None, None, None);
  assert_eq!(preflight.await.expect("the preflight passes")["read_required"], false);

  send(&fixture, "s-dm", "the question", "start").await.expect("the reply opens the DM");

  let posted = fixture.posted();
  assert_eq!(posted.len(), 1, "the first body is the root and posts once");
  assert_eq!(posted[0].channel, F::DM_CHANNEL);
  assert_eq!(posted[0].root, None, "the root is a top-level message");
  let (line, body) = posted[0].text.split_once('\n').expect("the root holds a line above the text");
  assert!(line.contains("session s-dm"), "{line}");
  assert!(line.contains("https://charlie.synthetic.test/") && line.contains("s-dm"), "{line}");
  assert_eq!(body, "the question");
  let root = &posted[0].id;
  let key = F::listener_key(root);
  let file = fixture.home().listener(F::PLATFORM, &key).expect("the DM place registers");
  assert_eq!(file.session_id, "s-dm");
  let thread = F::PLATFORM.id_key.bare(root);
  assert_eq!(file.read_points.get(thread), Some(root), "the read point starts at the root");
  // The pending-wake check reads the place's kind from the key; `web_reply`'s tests cover the reminder it leads to.
  let hook = listener_hook(&fixture.home().features, F::PLATFORM.name).expect("a registered hook");
  assert!(hook.operator_dm_place(&key));

  // A replayed send posts nothing, and a new send of the first text is not a retry of the first send.
  for (text, request) in [("more", "second"), ("the question", "start"), ("the question", "again")]
  {
    send(&fixture, "s-dm", text, request).await.expect("the reply answers");
  }
  let posted = fixture.posted();
  let texts: Vec<&str> = posted[1..].iter().map(|post| post.text.as_str()).collect();
  assert_eq!(texts, ["more", "the question"]);
  assert!(posted[1..].iter().all(|post| post.root.as_ref() == Some(root)), "in the thread");
}

/// A name longer than a post still opens the DM: the line is cut to fit and every post stays within the limit.
pub(crate) async fn a_name_too_long_for_a_post_still_opens_the_dm<F: DmFixture>() {
  let fixture = F::start().await;
  let limit = F::PLATFORM.max_post_chars;
  fixture.home().create_session("s-dm", &"n".repeat(limit), Map::new()).await;

  send(&fixture, "s-dm", "hi", "start").await.expect("the DM opens");

  let posted = fixture.posted();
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

  assert_eq!(fixture.answer(&root, &id, "可以").await.as_ref(), Some(&successor));

  let file = fixture.home().listener(F::PLATFORM, &F::listener_key(&root)).unwrap();
  assert_eq!(file.session_id, successor);
  assert_eq!(fixture.home().replaced("s-dm").await, (Some(successor.clone()), true));
  fixture.home().receive_pending(&successor);
  send(&fixture, &successor, "noted", "after").await.expect("the successor answers");
  // Discord answers the newest message of the chain, the other platforms the thread's root.
  let answered = fixture.posted().pop().expect("the successor's post").root;
  assert!(answered == Some(root) || answered == Some(id), "{answered:?}");
}

pub(crate) async fn an_answer_between_the_post_and_the_registration_wakes_the_session<
  F: DmFixture,
>() {
  let fixture = unplaced::<F>().await;
  let root = fixture.open("the root", "s-dm").await.root_id;

  let landed = fixture.answer(&root, &fixture.message_id(1), "an early answer").await;

  assert_eq!(landed.as_deref(), Some("s-dm"));
  assert!(fixture.home().listener(F::PLATFORM, &F::listener_key(&root)).is_some());
  assert!(fixture.home().stored("s-dm").contains("an early answer"));
}

pub(crate) async fn an_answer_already_in_the_thread_does_not_fail_the_start<F: DmFixture>() {
  let fixture = unplaced::<F>().await;
  let id = fixture.message_id(999_999);
  fixture.write(F::DM_CHANNEL, Sender::Operator, &id, "already here", None);

  send(&fixture, "s-dm", "the question", "start").await.expect("the start succeeds");
}

pub(crate) async fn two_concurrent_starts_give_one_root<F: DmFixture>() {
  let fixture = unplaced::<F>().await;
  let (first, second) = tokio::join!(
    send(&fixture, "s-dm", "first", "start-1"),
    send(&fixture, "s-dm", "second", "start-2"),
  );
  first.expect("the first start posts");
  second.expect("the second start posts");

  let posted = fixture.posted();
  assert_eq!(posted.len(), 2);
  assert_eq!(posted[0].root, None);
  assert_eq!(posted[1].root.as_deref(), Some(posted[0].id.as_str()));
}

/// An answer to the first message, to a later post and to the operator's own message all belong to the one thread.
pub(crate) async fn an_answer_anywhere_in_the_thread_is_the_operators_message_to_the_session<
  F: DmFixture,
>() {
  let (fixture, root) = started::<F>().await;
  send(&fixture, "s-dm", "more", "second").await.expect("the second text posts");
  let second = fixture.posted()[1].id.clone();
  let own = fixture.message_id(1);

  for (answered, id) in
    [(&root, &own), (&second, &fixture.message_id(2)), (&own, &fixture.message_id(3))]
  {
    let landed = fixture.answer(answered, id, "可以").await;

    assert_eq!(landed.as_deref(), Some("s-dm"), "an answer to {answered}");
    let stored = arrival::stored_arrival(&fixture.home().features, F::PLATFORM, "s-dm", id)
      .expect("the chat log reads")
      .expect("the answer is stored")
      .to_value();
    assert_eq!(stored[F::PLATFORM.name]["sender_role"].as_str(), Some("operator"));
  }
  assert_eq!(fixture.posted().len(), 2, "none of them gets a line");
}

/// Two sessions' places in one direct message: each hears, waits on and reads only its own answers.
pub(crate) async fn two_sessions_in_one_dm_keep_their_answers_apart<F: DmFixture>() {
  let (fixture, _) = started::<F>().await;
  fixture.home().plain_session("s-other").await;
  send(&fixture, "s-other", "another question", "other").await.expect("the second DM opens");
  let root = fixture.posted()[1].id.clone();

  let landed = fixture.answer(&root, &fixture.message_id(1), "for the other").await;

  assert_eq!(landed.as_deref(), Some("s-other"));
  assert!(!fixture.home().stored("s-dm").contains("for the other"));
  send(&fixture, "s-dm", "still free", "next").await.expect("s-dm waits on no answer");
  let refused = send(&fixture, "s-other", "too soon", "next").await.unwrap_err();
  assert_eq!(refused.status, StatusCode::PRECONDITION_FAILED, "{refused}");
  let origin = (F::PLATFORM.listener.origin_of_key)(&F::listener_key(&root)).unwrap();
  let config = fixture.home().features.config.get().unwrap();
  let read = fixture.adapter().read_thread(&origin, &config).await.expect("the thread reads");
  let texts: Vec<&str> = read[1..].iter().map(|message| message.text.as_str()).collect();
  assert_eq!(texts, ["for the other"], "the read holds only its own thread");
}

/// A live answer and the catch-up of a missed one both reopen the session, in the archive mode it had.
pub(crate) async fn an_answer_reopens_an_archived_session<F: DmFixture>() {
  for live in [true, false] {
    let (fixture, root) = started::<F>().await;
    let (features, handles) = (&fixture.home().features, &fixture.home().handles);
    // The mode the config does not name, so a reopen that bound the configured one would show.
    let mode = match configured_mode(&features.config.get().expect("the config loads")) {
      ArchiveMode::Ttl => ArchiveMode::SelfMode,
      ArchiveMode::SelfMode => ArchiveMode::Ttl,
    };
    session_archive::write_fields(&features.store, "s-dm", mode.as_str(), None).await.unwrap();
    features.store.archive_session("s-dm").await.unwrap();
    let id = fixture.message_id(1);

    if live {
      let landed = fixture.answer(&root, &id, "still there?").await;
      assert_eq!(landed.as_deref(), Some("s-dm"));
    } else {
      fixture.write(F::DM_CHANNEL, Sender::Operator, &id, "still there?", Some(&root));
      let places = backfill::thread_places(&fixture.adapter(), handles).unwrap();
      CatchUpRetry::default().walk(features, F::PLATFORM, places).await.unwrap();
    }

    assert_eq!(features.store.task_state("s-dm").unwrap(), "open", "live: {live}");
    let meta = fixture.home().meta("s-dm").await;
    assert_eq!(meta.extra(session_archive::MODE_FIELD).unwrap(), mode.as_str(), "live: {live}");
    assert!(fixture.home().stored("s-dm").contains("still there?"), "live: {live}");
  }
}

/// Neither a top-level message nor an answer to the operator's own starts a session. Another person's gets no line.
pub(crate) async fn an_operator_message_that_answers_nothing_gets_one_line<F: DmFixture>() {
  let fixture = F::start().await;
  let (top, below) = (fixture.message_id(1), fixture.message_id(2));
  let message = fixture.write(F::DM_CHANNEL, Sender::Operator, &top, "anyone?", None);
  let id = fixture.message_id(3);
  let other = fixture.write(F::OTHER_DM_CHANNEL, Sender::Person, &id, "hello", None);

  for message in [message.clone(), message, other] {
    assert_eq!(fixture.receive(message).await, None);
  }
  let posted = fixture.posted();
  assert_eq!(posted.len(), 1, "a redelivery gets no second line");
  assert_eq!(posted[0].text, UNANSWERING.text(false));
  assert_eq!(posted[0].root.as_deref(), Some(top.as_str()));

  assert_eq!(fixture.answer(&top, &below, "still there?").await, None);
  assert_eq!(fixture.posted().pop().expect("a line").text, UNANSWERING.text(false));
}

/// A home whose DM holds `text` as a bot message no session listens to, and that message's id.
async fn unlistened<F: DmFixture>(text: &str) -> (F, String) {
  let fixture = F::start().await;
  let root = fixture.open(text, "s-gone").await.root_id;
  (fixture, root)
}

/// The texts of the lines posted after the unlistened message.
fn lines<F: DmFixture>(fixture: &F) -> Vec<String> {
  fixture.posted().into_iter().skip(1).map(|post| post.text).collect()
}

/// The inputs the session's log holds, in order.
fn inputs_of<F: DmFixture>(fixture: &F, session_id: &str) -> Vec<Value> {
  let events = fixture.home().events(session_id).into_iter();
  events.filter(|event| event["type"] == "agent_message").collect()
}

/// The session's turn receives every input its log holds, as a round claims them.
pub(crate) fn launch<F: DmFixture>(fixture: &F, session_id: &str) {
  let inputs = inputs_of(fixture, session_id);
  let ids: Vec<&str> = inputs.iter().map(|event| event["id"].as_str().unwrap()).collect();
  fixture.home().launch_run(session_id, "run-1", &ids, &UtcDateTime::now().to_str());
}

pub(crate) async fn an_answer_to_an_unlistened_post_starts_one_session<F: DmFixture>() {
  let (fixture, root) = unlistened::<F>("部署完成了，可以合并吗？").await;
  let first = fixture.message_id(1);

  let session = fixture.answer(&root, &first, "可以合并").await.expect("a session starts");

  let file = fixture.home().listener(F::PLATFORM, &F::listener_key(&root));
  assert_eq!(file.expect("the new session listens to the thread").session_id, session);
  let inputs = inputs_of(&fixture, &session);
  let content = inputs[0]["content"].as_str().expect("the input has content");
  assert!(content.contains("部署完成了，可以合并吗？"), "{content}");
  assert!(content.contains(&instruction(Some("s-gone"))), "{content}");
  assert_eq!(inputs[0][F::PLATFORM.name]["sender_role"], "operator");

  fixture.answer(&root, &first, "可以合并").await;
  assert_eq!(inputs_of(&fixture, &session).len(), inputs.len(), "a redelivery stores no input");
  let later = fixture.answer(&root, &fixture.message_id(2), "顺便打个标签").await;
  assert_eq!(later.as_ref(), Some(&session));
  assert!(fixture.home().stored(&session).contains("顺便打个标签"));
  assert_eq!(lines(&fixture), [TAKEN.text(true)]);

  launch(&fixture, &session);
  send(&fixture, &session, "好的", "reply").await.expect("the new session replies");
  let posted = fixture.posted().pop().expect("the reply posted");
  assert_eq!(posted.channel, F::DM_CHANNEL);
  // A Discord reply names the message it answers, which is in the thread.
  if F::PLATFORM.name != "discord" {
    let bare = |id: &str| F::PLATFORM.id_key.bare(id).to_string();
    assert_eq!(posted.root.as_deref().map(bare), Some(bare(&root)));
  }
}

/// The line is Chinese when the answer or the thread's first message is.
pub(crate) async fn the_line_to_an_unlistened_answer_speaks_its_threads_language<F: DmFixture>() {
  for (first, answer, chinese) in [
    ("Disk is 90% full.", "clean it up", false),
    ("Disk is 90% full.", "清理一下", true),
    ("磁盘满了。", "ok", true),
  ] {
    let (fixture, root) = unlistened::<F>(first).await;

    fixture.answer(&root, &fixture.message_id(1), answer).await.expect("a session starts");

    assert_eq!(lines(&fixture), [TAKEN.text(chinese)], "{first} {answer}");
  }
}

pub(crate) async fn a_failed_start_says_so_once<F: DmFixture>() {
  let (fixture, root) = unlistened::<F>("Disk is 90% full.").await;
  // A plain file where the new session's directory goes makes its creation fail.
  let origin = (F::PLATFORM.listener.origin_of_key)(&F::listener_key(&root)).unwrap();
  let session_id = fixture.adapter().dm_session_id(&origin).expect("the thread names a session");
  std::fs::write(fixture.home().features.store.session_dir(&session_id), "").unwrap();
  let id = fixture.message_id(1);

  for _ in 0..2 {
    assert_eq!(fixture.answer(&root, &id, "clean it up").await, None);
  }

  assert_eq!(lines(&fixture), [FAILED.text(false)]);
}

pub(crate) async fn another_persons_answer_starts_nothing<F: DmFixture>() {
  let (fixture, root) = unlistened::<F>("Disk is 90% full.").await;
  let id = fixture.message_id(1);
  let message = fixture.write(F::DM_CHANNEL, Sender::Person, &id, "mine", Some(&root));

  assert_eq!(fixture.receive(message).await, None);

  assert!(lines(&fixture).is_empty());
}

pub(crate) async fn a_charliebot_link_posts_in_the_dm_and_a_dead_one_posts_nothing<F: DmFixture>() {
  let fixture = unplaced::<F>().await;

  let dead = concat!("see [it](", "~", "/nonexistent/page.html)");
  let refused = send(&fixture, "s-dm", dead, "dead").await.unwrap_err();
  assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
  assert!(fixture.posted().is_empty(), "a refused reply leaves nothing in the DM");

  // A link to a page that no cold read has read is refused, both before the DM opens and in its thread.
  let store = &fixture.home().features.store;
  let artifacts = store.session_dir("s-dm").join("artifacts");
  std::fs::create_dir_all(&artifacts).unwrap();
  let sitrep = artifacts.join("sitrep_dm.html");
  std::fs::write(&sitrep, "Done.").unwrap();
  let unread = format!("see https://charlie.synthetic.test/absolute_filepath{}", sitrep.display());
  let held = send(&fixture, "s-dm", &unread, "unread").await.unwrap_err();
  assert_eq!(held.status, StatusCode::UNPROCESSABLE_ENTITY, "{held}");
  assert!(fixture.posted().is_empty(), "a held reply leaves nothing in the DM");

  let page = "https://charlie.synthetic.test/absolute_filepath/home/u/artifacts/page.html?diff=1";
  // The page lies in another folder than the posting session's; one link is plain, one already stamped by its maker.
  let original = format!("see {page}#old and {page}#cbsession=maker&section=fork-2。然后");
  let text = original.as_str();
  send(&fixture, "s-dm", text, "live").await.expect("the DM audience may open the link");
  let stamped =
    format!("see {page}#cbsession=s-dm&section=old and {page}#cbsession=s-dm&section=fork-2。然后");
  assert!(fixture.posted()[0].text.ends_with(&stamped));
  assert_eq!(fixture.home().stored_event("s-dm", text)["content"], text);
  send(&fixture, "s-dm", text, "again").await.expect("the thread accepts the link");
  assert_eq!(fixture.posted()[1].text, stamped);

  send(&fixture, "s-dm", &unread, "unread-thread").await.expect_err("the thread holds it too");
  assert_eq!(fixture.posted().len(), 2);
  let read = serde_json::json!({
    "type": charliebot_core::event_types::COLD_READ_CHECK,
    "name": charliebot_tasks::cold_read::PAGE,
    (charliebot_tasks::page_read::PAGE_FIELD): sitrep,
    (charliebot_tasks::page_read::READ_ID_FIELD): "run-read",
    (charliebot_tasks::page_read::FINDINGS_FIELD): [],
  });
  fixture.home().features.store.persist_and_broadcast("s-dm", read).await.unwrap();
  send(&fixture, "s-dm", &unread, "read").await.expect("a read page goes out");
  assert_eq!(fixture.posted().len(), 3);
}

pub(crate) async fn a_named_thread_with_no_place_is_refused_and_opens_nothing<F: DmFixture>() {
  let fixture = unplaced::<F>().await;

  let named = fixture.message_id(1);
  let options = ReplyOptions { thread: Some(&named), ..Default::default() };
  let refused = send_with(&fixture, "s-dm", "hi", "named", options).await.unwrap_err();

  assert_eq!(refused.status, StatusCode::CONFLICT, "{refused}");
  assert!(fixture.posted().is_empty());
  let home = arrival::home_of(&fixture.home().features).unwrap();
  let keys = charliebot_store::listener_files::listener_keys(&home, F::PLATFORM.name);
  assert!(keys.unwrap().is_empty(), "no place registers");
}

/// A `[label](url)` in a reply posts in the platform's link form — Slack's `<url|label>`, the text as written on
/// a plain platform — the stored reply event keeps the session's own text, and a retried send posts nothing twice.
pub(crate) async fn a_markdown_link_posts_in_the_platforms_link_form<F: DmFixture>() {
  let fixture = unplaced::<F>().await;
  let text = "see [a & <b> | c](https://example.com/x?a=1&b=2) for more";
  let posted_text = match F::PLATFORM.link_form {
    LinkForm::Slack => "see <https://example.com/x?a=1&amp;b=2|a &amp; &lt;b&gt; ¦ c> for more",
    LinkForm::Plain => text,
  };

  send(&fixture, "s-dm", text, "start").await.expect("the reply opens the DM");

  let posted = fixture.posted();
  assert_eq!(posted.len(), 1, "the first body is the root and posts once");
  let (_, body) = posted[0].text.split_once('\n').expect("the root holds a line above the text");
  assert_eq!(body, posted_text);
  assert_eq!(fixture.home().stored_event("s-dm", text)["content"].as_str(), Some(text));

  send(&fixture, "s-dm", text, "second").await.expect("the second text posts");
  assert_eq!(fixture.posted()[1].text, posted_text);

  send(&fixture, "s-dm", text, "start").await.expect("a replayed send answers");
  assert_eq!(fixture.posted().len(), 2, "the replay posts nothing");
}

pub(crate) async fn an_agent_starts_a_dm_only_for_its_own_session<F: DmFixture>() {
  let fixture = unplaced::<F>().await;

  let agent = |id| ReplyOptions { agent_session: Some(id), ..Default::default() };
  let refused = send_with(&fixture, "s-dm", "hi", "other", agent("s-other")).await.unwrap_err();
  assert_eq!(refused.status, StatusCode::FORBIDDEN, "{refused}");
  assert!(fixture.posted().is_empty());

  send_with(&fixture, "s-dm", "hi", "own", agent("s-dm")).await.expect("its own agent may");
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
      an_answer_between_the_post_and_the_registration_wakes_the_session,
      an_answer_already_in_the_thread_does_not_fail_the_start,
      two_concurrent_starts_give_one_root,
      an_answer_anywhere_in_the_thread_is_the_operators_message_to_the_session,
      an_answer_reopens_an_archived_session,
      an_operator_message_that_answers_nothing_gets_one_line,
      an_answer_to_an_unlistened_post_starts_one_session,
      the_line_to_an_unlistened_answer_speaks_its_threads_language,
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

//! The reach judgement of a web reply: a reply that answers no user message, while every stored Waiting on you item is
//! told, is read by one model, and a `digest` answer stores it without an unread mark. The read sees what the session
//! told the user at once in the last 24 hours, so a correction that changes nothing the user does, and another state of
//! a problem the user heard about, go to the digest. An item is told when it has been on the list, without a break,
//! since a reply without `digest` posted there. The server decides from its stored events whether a reply is judged and
//! renders the read's input (`input`, `applies`); the `web reply` verb runs the read (`read_digest`). Every failure
//! leaves the reply posting with its unread mark.

use charliebot_agents::cli_host::LazyHost;
use charliebot_core::config::CallClass;
use charliebot_core::event_types::{
  AGENT_MESSAGE, DISCORD_REPLY, FEISHU_REPLY, INPUT_DELIVERED, INPUT_EVENT_ID,
  OPERATOR_SENDER_ROLE, SENDER_ROLE, SLACK_REPLY, THREAD_PLATFORM_KEYS, USER, WEB_REPLY,
  WEB_STATUS, is_real_user_message, is_user_or_summon_message,
};
use charliebot_services::FeatureContext;
use charliebot_store::CompactValue;
use charliebot_store::metadata::{SessionMetadata, UtcDateTime};
use charliebot_tasks::cold_read;
use charliebot_tasks::cold_read_probe::block_on;
use charliebot_tasks::cold_read_reread::ReadBudget;
use charliebot_tasks::session_turn::{self, RECEIVED_AT_FIELD};
use serde_json::Value;
use std::collections::HashSet;
use std::time::Duration;

use crate::metadata::WaitingItem;
use crate::{status_record, waiting_id};

/// The key that marks a reply stored for the daily digest, in the reply's event payload and in its receipt.
pub(crate) const DIGEST_FIELD: &str = "digest";
/// The field of the unread answer that carries the read's input, present only when the reply is judged.
pub(crate) const REACH_INPUT_FIELD: &str = "reach_input";
/// The time limit of the one read, so a reply never waits long on it.
const READ_LIMIT: Duration = Duration::from_secs(60);
/// The characters of the waking input that the read sees.
const WOKEN_BY_MAX_CHARS: usize = 600;
/// The user messages that the read sees, and the characters of each.
const USER_MESSAGE_COUNT: usize = 3;
const USER_MESSAGE_MAX_CHARS: usize = 500;
/// The replies already told to the user that the read sees, their greatest age, and the characters of each.
const EARLIER_REPLY_COUNT: usize = 4;
const EARLIER_REPLY_MAX_AGE_SECONDS: i64 = 24 * 60 * 60;
const EARLIER_REPLY_MAX_CHARS: usize = 500;
/// The event types of a reply to the user.
const REPLY_TYPES: [&str; 4] = [WEB_REPLY, SLACK_REPLY, DISCORD_REPLY, FEISHU_REPLY];

/// What the stored events say about a reply that is about to post.
struct Facts {
  /// The newest user message has no reply after its receipt.
  pending_message: bool,
  /// The stored Waiting on you list holds an item that is not told.
  untold_item: bool,
  /// The user's messages, oldest first.
  user_messages: Vec<Value>,
  /// The session's events of the types `facts` reads, oldest first.
  events: Vec<Value>,
}

impl Facts {
  fn judged(&self) -> bool {
    !self.pending_message && !self.untold_item
  }
}

/// Whether the server's records allow this session's next reply to be judged.
pub(crate) fn applies(features: &FeatureContext, session_id: &str) -> anyhow::Result<bool> {
  Ok(facts(features, session_id)?.judged())
}

/// The read's input for the reply `text`, or `None` when the reply is not judged.
pub(crate) fn input(
  features: &FeatureContext,
  meta: &SessionMetadata,
  text: &str,
) -> anyhow::Result<Option<String>> {
  let facts = facts(features, &meta.id)?;
  if !facts.judged() {
    return Ok(None);
  }
  let turn = session_turn::current_turn(features, &meta.id)?;
  let woken_by = turn.iter().find(|event| event[RECEIVED_AT_FIELD].is_string()).map_or_else(
    || "none".to_string(),
    |event| {
      let kind = event["type"].as_str().unwrap_or_default();
      format!("{kind}: {}", head(&session_turn::input_body(event), WOKEN_BY_MAX_CHARS))
    },
  );
  let goal = status_record::stored_goal(meta)?.unwrap_or_else(|| meta.name.clone());
  let first = facts.user_messages.len().saturating_sub(USER_MESSAGE_COUNT);
  let user_messages: Vec<String> = facts.user_messages[first..]
    .iter()
    .map(|message| dated(message, USER_MESSAGE_MAX_CHARS))
    .collect();
  let now = UtcDateTime::now();
  let earlier_replies = earlier_replies(&facts.events, now)?;
  let user_messages = if user_messages.is_empty() {
    "none in this session".to_string()
  } else {
    user_messages.join("\n")
  };
  Ok(Some(format!(
    "MESSAGE\n{text}\n\nTIME OF THE MESSAGE\n{}\n\nWOKEN BY\n{woken_by}\n\nSESSION GOAL\n{goal}\n\n\
     NEW WAITING ITEMS\nnone\n\nEARLIER REPLIES\n{earlier_replies}\n\nUSER'S LAST MESSAGES\n{user_messages}",
    now.to_str()
  )))
}

/// The newest replies that reached the user at once, within the age limit, oldest first: one `- ` line each.
fn earlier_replies(events: &[Value], now: UtcDateTime) -> anyhow::Result<String> {
  let oldest = now.into_inner().unix_timestamp() - EARLIER_REPLY_MAX_AGE_SECONDS;
  let mut lines = Vec::new();
  for reply in events.iter().rev().filter(|event| is_reply(event)) {
    if reply["type"] == WEB_REPLY && reply[WEB_REPLY][DIGEST_FIELD] == true {
      continue;
    }
    let at = reply["timestamp"].as_str().unwrap_or_default();
    if lines.len() == EARLIER_REPLY_COUNT
      || UtcDateTime::parse(at)?.into_inner().unix_timestamp() < oldest
    {
      break;
    }
    lines.push(format!("- {}", dated(reply, EARLIER_REPLY_MAX_CHARS)));
  }
  if lines.is_empty() {
    return Ok("none".to_string());
  }
  lines.reverse();
  Ok(lines.join("\n"))
}

fn is_reply(event: &Value) -> bool {
  REPLY_TYPES.iter().any(|kind| event["type"] == *kind)
}

/// A stored message as `[<timestamp>] <first characters>`.
fn dated(event: &Value, chars: usize) -> String {
  let at = event["timestamp"].as_str().unwrap_or_default();
  format!("[{at}] {}", head(event["content"].as_str().unwrap_or_default(), chars))
}

fn head(text: &str, chars: usize) -> String {
  text.chars().take(chars).collect()
}

fn facts(features: &FeatureContext, session_id: &str) -> anyhow::Result<Facts> {
  let types = [
    USER,
    AGENT_MESSAGE,
    INPUT_DELIVERED,
    WEB_REPLY,
    SLACK_REPLY,
    DISCORD_REPLY,
    FEISHU_REPLY,
    WEB_STATUS,
  ];
  let events: Vec<Value> = features
    .store
    .chat_facts_matching_sync(session_id, &types, is_reach_fact)?
    .iter()
    .map(|event| event.to_value())
    .collect();
  let user_messages: Vec<Value> =
    events.iter().filter(|event| is_from_user(event)).cloned().collect();
  let pending_message = match user_messages.last() {
    Some(message) => !is_answered(features, session_id, message, &events)?,
    None => false,
  };
  let untold_item = has_untold_item(&events)?;
  Ok(Facts { pending_message, untold_item, user_messages, events })
}

/// Every event `facts` uses: of the message types, which also carry tool output, only the user's messages.
fn is_reach_fact(event: &CompactValue) -> bool {
  match event.get("type").and_then(CompactValue::as_str) {
    // Decided on the stored form: a session holds hundreds of megabytes of tool output under this type.
    Some(USER) => is_real_user_message(event),
    Some(AGENT_MESSAGE) => is_from_user(&event.to_value()),
    _ => true,
  }
}

/// Whether an item of the latest stored list has had no reply without `digest` since it came onto the list.
fn has_untold_item(events: &[Value]) -> anyhow::Result<bool> {
  let mut listed: HashSet<String> = HashSet::new();
  let mut told: HashSet<String> = HashSet::new();
  for event in events {
    if event["type"] == WEB_STATUS {
      let items: Option<Vec<WaitingItem>> =
        serde_json::from_value(event[WEB_STATUS]["waiting"].clone())?;
      listed = items.unwrap_or_default().iter().map(waiting_id::item_id).collect();
      told.retain(|id| listed.contains(id));
    } else if event["type"] == WEB_REPLY && event[WEB_REPLY][DIGEST_FIELD] != true {
      told.extend(listed.iter().cloned());
    }
  }
  Ok(!listed.is_subset(&told))
}

/// A message on the page, or a chat message of the operator.
fn is_from_user(event: &Value) -> bool {
  is_user_or_summon_message(event)
    && (event["type"] == USER
      || THREAD_PLATFORM_KEYS.iter().any(|key| event[*key][SENDER_ROLE] == OPERATOR_SENDER_ROLE))
}

/// Whether a reply follows the message's receipt. A message that no run received has no reply.
fn is_answered(
  features: &FeatureContext,
  session_id: &str,
  message: &Value,
  events: &[Value],
) -> anyhow::Result<bool> {
  let Some(id) = message["id"].as_str() else { return Ok(false) };
  let delivered = events
    .iter()
    .find(|event| event["type"] == INPUT_DELIVERED && event[INPUT_EVENT_ID] == id)
    .and_then(|event| event["timestamp"].as_str())
    .map(UtcDateTime::parse)
    .transpose()?;
  let received = match delivered {
    Some(at) => Some(at),
    None => features
      .store
      .list_run_records_sync(session_id)?
      .into_iter()
      .find(|run| run.input_event_ids.iter().any(|input| input == id))
      .and_then(|run| run.started_at.or(run.claimed_at)),
  };
  let Some(received) = received else { return Ok(false) };
  for reply in events.iter().filter(|event| is_reply(event)) {
    let at = reply["timestamp"].as_str().unwrap_or_default();
    if UtcDateTime::parse(at)? > received {
      return Ok(true);
    }
  }
  Ok(false)
}

/// The one model read of `input`: `true` when it answers `digest`. A read that fails, times out or gives an answer of
/// another form is `false`.
pub(crate) fn read_digest(lazy_host: &LazyHost, input: &str) -> bool {
  match read_answer(lazy_host, input) {
    Ok(answer) => digest_of(&answer).unwrap_or_else(|| {
      eprintln!(
        "The reach read gave an unreadable answer, so the reply posts with an unread mark."
      );
      false
    }),
    Err(error) => {
      eprintln!("The reach read failed, so the reply posts with an unread mark: {error:#}");
      false
    }
  }
}

fn read_answer(lazy_host: &LazyHost, input: &str) -> anyhow::Result<String> {
  let host = lazy_host.get()?;
  let question = cold_read::load_reach_question(&host.repo_root)?;
  let budget = ReadBudget::new(READ_LIMIT);
  let probe =
    block_on(cold_read::run_probe_within(host, CallClass::ColdRead, input, &question, &budget))?;
  probe.answer.ok_or_else(|| anyhow::anyhow!("no backend answered"))
}

/// `Some(true)` for a `digest` answer, `Some(false)` for a `now` answer, `None` for any other text.
pub(crate) fn digest_of(answer: &str) -> Option<bool> {
  let line = answer.trim();
  if line.contains('\n') {
    return None;
  }
  match line.strip_prefix("REACH:")?.split('|').next()?.trim() {
    "digest" => Some(true),
    "now" => Some(false),
    _ => None,
  }
}

#[cfg(test)]
mod tests {
  use charliebot_cli_common::exit::CliExit;
  use charliebot_store::SIDEBAR_CHANNEL;
  use charliebot_store::metadata::UtcDateTime;
  use serde_json::{Value, json};

  use super::digest_of;
  use crate::reply::for_you_entries;
  use crate::reply_post::post_web_reply_request;
  use crate::reply_probe::ReplyRead;
  use crate::reply_verb::test_calls::InProcess;
  use crate::reply_verb::{self, Outcome};
  use crate::test_support::{Home, user_event_with_id};

  const RUN: &str = "reach-run";

  /// A session whose running turn a child report woke.
  async fn woken_by_a_report(home: &Home) -> String {
    let sid = home.manager("session", None).await;
    let report = json!({"type": "child_report", "id": "c1", "summary": "one part is merged"});
    home.append(&sid, report).await;
    home.launch_run(&sid, RUN, &["c1"], "2026-01-01T00:00:00Z");
    sid
  }

  /// Submits `text` with a reach read that answers `digest`, and returns the receipt and the number of reads.
  fn submit(home: &Home, sid: &str, text: &str, digest: bool) -> (Value, usize) {
    let mut reads = 0;
    let mut read = |_: &Value| -> Result<ReplyRead, CliExit> {
      Ok(ReplyRead::Verdict {
        backend: "probe".into(),
        answer: "(1) none".into(),
        findings: vec![],
      })
    };
    let mut reach = |_: &str| {
      reads += 1;
      digest
    };
    let calls = InProcess { home, fail_on: None };
    let outcome =
      reply_verb::run(&calls, &mut read, &mut reach, sid, text, None).expect("the reply submits");
    let Outcome::Posted(receipt) = outcome else { panic!("the reply posts") };
    (receipt, reads)
  }

  fn stored(home: &Home, sid: &str) -> Vec<Value> {
    home.events(sid).into_iter().filter(|event| event["type"] == "web_reply").collect()
  }

  #[tokio::test(flavor = "multi_thread")]
  async fn a_digest_reply_is_stored_in_full_without_an_unread_mark_and_shows_for_you() {
    let home = Home::new();
    let sid = woken_by_a_report(&home).await;
    let mut sidebar = home.features.store.subscribe(SIDEBAR_CHANNEL);

    let (receipt, reads) = submit(&home, &sid, "A part is merged.", true);

    assert_eq!(reads, 1);
    assert_eq!(receipt["digest"], json!(true));
    let replies = stored(&home, &sid);
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0]["content"], "A part is merged.");
    assert_eq!(replies[0]["web_reply"]["digest"], json!(true));
    assert!(!home.meta(&sid).await.has_unread);
    let frame = tokio::time::timeout(std::time::Duration::from_millis(1), sidebar.recv()).await;
    assert!(frame.is_err(), "no sidebar frame");
    let rows = for_you_entries(&home.features.store, &home.events(&sid)).expect("rows");
    assert!(rows.iter().any(|row| row["content"] == "A part is merged."), "{rows:?}");

    // A session that is already unread stays unread.
    submit(&home, &sid, "An answer.", false);
    submit(&home, &sid, "Another part is merged.", true);
    assert!(home.meta(&sid).await.has_unread);
    assert!(stored(&home, &sid)[1]["web_reply"].get("digest").is_none());
  }

  #[tokio::test(flavor = "multi_thread")]
  async fn a_pending_message_or_an_untold_item_posts_without_a_read() {
    let operator = json!({"type": "agent_message", "id": "m1", "content": "status?", "slack": {"sender_role": "operator"}});
    for event in [user_event_with_id("u1", "status?"), operator, waiting(&["Log in"])] {
      let home = Home::new();
      let sid = woken_by_a_report(&home).await;
      home.append(&sid, event.clone()).await;

      let (receipt, reads) = submit(&home, &sid, "A part is merged.", true);

      assert_eq!(reads, 0, "{event}");
      assert!(receipt.get("digest").is_none());
      assert!(home.meta(&sid).await.has_unread);
    }
  }

  /// The status event of a list with these items, in the stored form.
  fn waiting(texts: &[&str]) -> Value {
    let items: Vec<Value> = texts.iter().map(|text| json!({"text": text, "link": null})).collect();
    json!({"type": "web_status", "web_status": {"waiting": items}})
  }

  #[tokio::test(flavor = "multi_thread")]
  async fn an_item_is_told_by_a_pushed_reply_while_it_stays_on_the_list() {
    let home = Home::new();
    let sid = woken_by_a_report(&home).await;

    // Stored in an earlier turn that posted no reply.
    home.append(&sid, waiting(&["Log in"])).await;
    home.append(&sid, json!({"type": "master_done"})).await;
    // The server's own check holds against a caller that asks for the digest.
    let direct = post_web_reply_request(&home.features, &sid, "Log in.", None, None, None, true)
      .await
      .expect("the reply posts");
    assert!(direct.get("digest").is_none(), "{direct}");
    // That pushed reply told the item.
    assert_eq!(submit(&home, &sid, "A part is merged.", true).1, 1);
    // A digest reply tells no item, and an item that left the list and came back is untold.
    home.append(&sid, waiting(&[])).await;
    assert_eq!(submit(&home, &sid, "Another part is merged.", true).1, 1);
    home.append(&sid, waiting(&["Log in"])).await;
    let (receipt, reads) = submit(&home, &sid, "A third part is merged.", true);
    assert_eq!(reads, 0);
    assert!(receipt.get("digest").is_none());
  }

  #[test]
  fn a_digest_reply_tells_no_item_and_a_changed_item_is_untold() {
    let reply = |digest: bool| json!({"type": "web_reply", "web_reply": {"digest": digest}});
    let untold = |events: &[Value]| super::has_untold_item(events).expect("the list reads");
    assert!(untold(&[waiting(&["Log in"]), reply(true)]));
    assert!(!untold(&[waiting(&["Log in"]), reply(false), waiting(&["Log in"])]));
    assert!(untold(&[waiting(&["Log in"]), reply(false), waiting(&["Log in by Friday"])]));
  }

  /// A message that a reply answered does not stop the judgement.
  #[tokio::test(flavor = "multi_thread")]
  async fn an_answered_message_leaves_the_next_reply_judged() {
    let home = Home::new();
    let sid = home.manager("session", None).await;
    home.append(&sid, user_event_with_id("u1", "status?")).await;
    home.launch_run(&sid, RUN, &["u1"], "2026-01-01T00:00:00Z");
    assert_eq!(submit(&home, &sid, "The answer.", true).1, 0);
    assert_eq!(submit(&home, &sid, "A part is merged.", true).1, 1);
  }

  #[tokio::test(flavor = "multi_thread")]
  async fn the_third_submission_of_a_held_reply_is_judged_too() {
    let home = Home::new();
    let sid = woken_by_a_report(&home).await;
    let mut read = |_: &Value| -> Result<ReplyRead, CliExit> {
      Ok(ReplyRead::Verdict {
        backend: "probe".into(),
        answer: "(1) CODES: F12".into(),
        findings: vec!["the words 'F12' have no gloss".into()],
      })
    };
    let calls = InProcess { home: &home, fail_on: None };
    let mut reach = |_: &str| true;
    for _ in 0..2 {
      let held = reply_verb::run(&calls, &mut read, &mut reach, &sid, "F12 is merged.", None);
      assert!(matches!(held, Ok(Outcome::Held(_))));
    }
    let third = reply_verb::run(&calls, &mut read, &mut reach, &sid, "F12 is merged.", None);
    let Ok(Outcome::Posted(receipt)) = third else { panic!("the third submission posts") };
    assert_eq!(receipt["digest"], json!(true));
  }

  #[tokio::test]
  async fn a_replayed_digest_reply_returns_the_same_receipt_and_appends_nothing() {
    let home = Home::new();
    let sid = woken_by_a_report(&home).await;
    let post = || {
      post_web_reply_request(
        &home.features,
        &sid,
        "A part is merged.",
        None,
        Some("r1"),
        None,
        true,
      )
    };

    let first = post().await.expect("the reply posts");
    let second = post().await.expect("the retry answers");

    assert_eq!(first["digest"], json!(true));
    assert_eq!(first, second);
    assert_eq!(stored(&home, &sid).len(), 1);
  }

  #[tokio::test]
  async fn the_read_sees_the_newest_replies_that_reached_the_user() {
    let home = Home::new();
    let sid = woken_by_a_report(&home).await;
    let meta = home.meta(&sid).await;
    let block = || {
      let input = super::input(&home.features, &meta, "New.").expect("reads").expect("judged");
      let (_, rest) = input.split_once("\n\nEARLIER REPLIES\n").expect("the block");
      rest.split_once("\n\nUSER'S LAST MESSAGES\n").expect("the next block").0.to_string()
    };
    assert_eq!(block(), "none");

    let now = UtcDateTime::now().into_inner().unix_timestamp();
    let at = |age: i64| {
      let time = time::OffsetDateTime::from_unix_timestamp(now - age).expect("a time");
      time.format(&time::format_description::well_known::Rfc3339).expect("formats")
    };
    let reply = |kind: &str, age: i64, content: &str| json!({"type": kind, "timestamp": at(age), "content": content});
    let long = "x".repeat(501);
    let mut digest = reply("web_reply", 30, "stored for the digest");
    digest["web_reply"] = json!({"digest": true});
    for event in [
      reply("web_reply", 25 * 3600, "older than a day"),
      reply("web_reply", 60, "fifth newest"),
      reply("slack_reply", 50, "slack"),
      reply("discord_reply", 40, &long),
      digest,
      reply("feishu_reply", 20, "feishu"),
      reply("web_reply", 10, "web"),
    ] {
      home.append(&sid, event).await;
    }

    let cut = "x".repeat(500);
    let expected = [(50, "slack"), (40, cut.as_str()), (20, "feishu"), (10, "web")]
      .map(|(age, content)| format!("- [{}] {content}", at(age)));
    assert_eq!(block(), expected.join("\n"));
  }

  #[test]
  fn only_a_one_line_reach_answer_is_read() {
    assert_eq!(digest_of("REACH: digest | a step\n"), Some(true));
    assert_eq!(digest_of("REACH: now | ASK | approve it"), Some(false));
    assert_eq!(digest_of("digest"), None);
    assert_eq!(digest_of("REACH: later | x"), None);
    assert_eq!(digest_of("The message is progress.\nREACH: digest | a step"), None);
  }
}

//! The answer check's tests over the shared Slack double. Each case reads the conversation the way a send check does, and
//! posts nothing.

use std::net::TcpListener;
use std::sync::Arc;

use charliebot_services::draft::AnswerVerdict;
use serde_json::Value;

use super::super::answer_check::check;
use super::reader::SlackReader;
use super::tests::{COLLEAGUE, OPERATOR, SlackWorld, message, serve_slack, thread_reply};
use super::ts::SlackTs;

const CHANNEL: &str = "C0ANSWERS";
const DM: &str = "D0ANSWERS";
const BOT: &str = "U_TEST_BOT";
const TOKEN: &str = "xoxp-answer-test-token";

/// The colleague's proposal of 12-11, which mentions the operator. The draft answers it.
const PROPOSAL: &str = "1765450000.000100";
/// The operator's replies to the proposal on 12-12 and 12-15, and a colleague's reply after them.
const ANSWER_1212: &str = "1765536400.000100";
const ANSWER_1215: &str = "1765795200.000100";
const LATER_COLLEAGUE: &str = "1765882800.000100";
/// A post of the operator before the proposal.
const EARLIER: &str = "1765440000.000100";
/// A timestamp that no message of the fixtures has.
const UNKNOWN: &str = "1765999999.000100";

fn ts(text: &str) -> SlackTs {
  text.parse().expect("the fixture timestamp parses")
}

fn proposal() -> Value {
  message(CHANNEL, PROPOSAL, COLLEAGUE, &format!("<@{OPERATOR}> the design proposal is ready"))
}

fn world(messages: Vec<Value>) -> SlackWorld {
  SlackWorld { messages, ..Default::default() }
}

async fn reader_over(world: SlackWorld) -> SlackReader {
  let base = format!("{}/api/", serve_slack(&Arc::new(world)).await);
  SlackReader::new(base, TOKEN.to_string()).expect("the reader builds")
}

fn held_texts(verdict: &AnswerVerdict) -> Vec<&str> {
  match verdict {
    AnswerVerdict::Held(held) => held.posts.iter().map(|post| post.text.as_str()).collect(),
    AnswerVerdict::Send => panic!("the verdict sends"),
  }
}

#[tokio::test]
async fn the_proposal_case_is_held_and_the_readback_lists_both_operator_posts() {
  let reader = reader_over(world(vec![
    proposal(),
    thread_reply(CHANNEL, ANSWER_1212, PROPOSAL, OPERATOR, "I will review it"),
    thread_reply(CHANNEL, ANSWER_1215, PROPOSAL, OPERATOR, "Approved with changes"),
    thread_reply(CHANNEL, LATER_COLLEAGUE, PROPOSAL, COLLEAGUE, "Thanks both"),
  ]))
  .await;
  let verdict =
    check(&reader, BOT, CHANNEL, Some(ts(PROPOSAL)), ts(PROPOSAL)).await.expect("the thread reads");
  assert_eq!(held_texts(&verdict), ["I will review it", "Approved with changes"]);
  let AnswerVerdict::Held(held) = verdict else {
    panic!("the verdict holds");
  };
  assert_eq!(
    held.posts[0].url,
    charliebot_core::slack_permalink::message_link(CHANNEL, ANSWER_1212)
  );
  assert_eq!(held.posts[0].at, ts(ANSWER_1212).rfc3339().expect("the time formats"));
}

#[tokio::test]
async fn no_operator_post_after_the_answered_message_sends() {
  let reader = reader_over(world(vec![
    proposal(),
    thread_reply(CHANNEL, LATER_COLLEAGUE, PROPOSAL, COLLEAGUE, "Thanks"),
  ]))
  .await;
  let verdict =
    check(&reader, BOT, CHANNEL, Some(ts(PROPOSAL)), ts(PROPOSAL)).await.expect("the thread reads");
  assert_eq!(verdict, AnswerVerdict::Send);
}

#[tokio::test]
async fn an_operator_post_before_the_answered_message_only_sends() {
  let reader = reader_over(world(vec![
    message(CHANNEL, EARLIER, OPERATOR, "a note before the proposal"),
    proposal(),
    thread_reply(CHANNEL, LATER_COLLEAGUE, PROPOSAL, COLLEAGUE, "Thanks"),
  ]))
  .await;
  let thread =
    check(&reader, BOT, CHANNEL, Some(ts(PROPOSAL)), ts(PROPOSAL)).await.expect("the thread reads");
  assert_eq!(thread, AnswerVerdict::Send);
  let top = check(&reader, BOT, CHANNEL, None, ts(PROPOSAL)).await.expect("the top level reads");
  assert_eq!(top, AnswerVerdict::Send);
}

#[tokio::test]
async fn a_later_operator_post_that_mentions_only_the_bot_sends() {
  let reader = reader_over(world(vec![
    proposal(),
    thread_reply(
      CHANNEL,
      ANSWER_1212,
      PROPOSAL,
      OPERATOR,
      &format!("<@{BOT}> please summarise the thread"),
    ),
  ]))
  .await;
  let verdict =
    check(&reader, BOT, CHANNEL, Some(ts(PROPOSAL)), ts(PROPOSAL)).await.expect("the thread reads");
  assert_eq!(verdict, AnswerVerdict::Send);
}

#[tokio::test]
async fn an_automatic_reply_in_the_operators_name_is_a_post_that_holds() {
  let reader = reader_over(world(vec![
    proposal(),
    thread_reply(
      CHANNEL,
      ANSWER_1212,
      PROPOSAL,
      OPERATOR,
      "[AI auto reply] Checking with the team.",
    ),
  ]))
  .await;
  let verdict =
    check(&reader, BOT, CHANNEL, Some(ts(PROPOSAL)), ts(PROPOSAL)).await.expect("the thread reads");
  assert_eq!(held_texts(&verdict), ["[AI auto reply] Checking with the team."]);
}

#[tokio::test]
async fn a_later_operator_post_that_also_mentions_another_person_is_held() {
  let reader = reader_over(world(vec![
    proposal(),
    thread_reply(
      CHANNEL,
      ANSWER_1212,
      PROPOSAL,
      OPERATOR,
      &format!("<@{BOT}> and <@{COLLEAGUE}>, please look"),
    ),
  ]))
  .await;
  let verdict =
    check(&reader, BOT, CHANNEL, Some(ts(PROPOSAL)), ts(PROPOSAL)).await.expect("the thread reads");
  assert_eq!(held_texts(&verdict).len(), 1);
}

#[tokio::test]
async fn a_top_level_channel_answer_is_held_by_the_operator_at_top_level_and_in_the_thread() {
  let reader = reader_over(world(vec![
    proposal(),
    message(CHANNEL, ANSWER_1212, OPERATOR, "a top-level reply"),
    thread_reply(CHANNEL, ANSWER_1215, PROPOSAL, OPERATOR, "a thread reply"),
  ]))
  .await;
  let verdict = check(&reader, BOT, CHANNEL, None, ts(PROPOSAL)).await.expect("the channel reads");
  assert_eq!(held_texts(&verdict), ["a top-level reply", "a thread reply"]);
}

#[tokio::test]
async fn a_dm_answer_is_held_by_the_operator_at_top_level_and_in_the_thread() {
  let reader = reader_over(world(vec![
    message(DM, PROPOSAL, COLLEAGUE, "is the proposal ready"),
    message(DM, ANSWER_1212, OPERATOR, "a top-level answer"),
    thread_reply(DM, ANSWER_1215, PROPOSAL, OPERATOR, "a thread answer"),
  ]))
  .await;
  let verdict = check(&reader, BOT, DM, None, ts(PROPOSAL)).await.expect("the DM reads");
  assert_eq!(held_texts(&verdict), ["a top-level answer", "a thread answer"]);
}

#[tokio::test]
async fn an_answered_message_that_is_not_in_the_conversation_is_held_with_no_post() {
  let reader = reader_over(world(vec![
    proposal(),
    thread_reply(CHANNEL, ANSWER_1212, PROPOSAL, OPERATOR, "I will review it"),
  ]))
  .await;
  let in_thread =
    check(&reader, BOT, CHANNEL, Some(ts(PROPOSAL)), ts(UNKNOWN)).await.expect("the thread reads");
  assert!(matches!(&in_thread, AnswerVerdict::Held(held) if held.posts.is_empty()));
  let top = check(&reader, BOT, CHANNEL, None, ts(UNKNOWN)).await.expect("the channel reads");
  assert!(matches!(&top, AnswerVerdict::Held(held) if held.posts.is_empty()));
}

#[tokio::test]
async fn an_unreadable_slack_is_an_error_for_the_caller_to_hold() {
  let closed = TcpListener::bind("127.0.0.1:0").expect("a local port binds");
  let port = closed.local_addr().expect("the port is known").port();
  drop(closed);
  let reader = SlackReader::new(format!("http://127.0.0.1:{port}/api/"), TOKEN.to_string())
    .expect("the reader builds");
  let outcome = check(&reader, BOT, CHANNEL, Some(ts(PROPOSAL)), ts(PROPOSAL)).await;
  assert!(outcome.is_err(), "a read that fails is an error: {outcome:?}");
}

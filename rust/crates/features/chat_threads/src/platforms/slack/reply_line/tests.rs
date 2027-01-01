//! The line after a sent draft, and the command each line names, run against the fake Slack.

use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use super::{line, line_within};
use crate::listener::arrival;
use crate::listener::attach;
use crate::platforms::slack::listener_intake::handle_message;
use crate::platforms::slack::test_support::{FakeApi, Home, recent_ts};
use crate::platforms::slack::thread_contract::SLACK;
use crate::platforms::slack::wait_answer::{Timing, wait};

const SESSION: &str = "s-writer";
const OTHER: &str = "s-other";
const FAST: Timing = Timing { poll: Duration::from_millis(5), limit: Duration::from_secs(5) };

async fn fake_home() -> (FakeApi, Home) {
  let api = FakeApi::start(&[]).await;
  let home = Home::with_api(&api);
  home.plain_session(SESSION).await;
  home.plain_session(OTHER).await;
  (api, home)
}

fn link(channel: &str, ts: &str) -> String {
  format!("https://ws.slack.com/archives/{channel}/p{}", ts.replace('.', ""))
}

async fn sent_line(api: &FakeApi, home: &Home, target: &Value, url: &str) -> Option<String> {
  let root = home.features.config.get().unwrap().charliebot_home.clone();
  let bot = Ok(Arc::clone(&api.client));
  line(bot, &root, &home.features.store, SESSION, target, url).await
}

async fn channel_line(
  api: &FakeApi,
  home: &Home,
  thread: Option<&str>,
  url: &str,
) -> Option<String> {
  let target = json!({"channel": "CROOM", "thread": thread});
  sent_line(api, home, &target, url).await
}

/// The words a shell makes of the command in `line`, as `charliebot` receives them.
fn shell_words(command: &str) -> Vec<String> {
  let script = format!("charliebot() {{ printf '%s\\n' \"$@\"; }}\n{command}");
  let output = Command::new("sh").arg("-c").arg(script).output().expect("sh runs");
  assert!(output.status.success(), "{command}");
  String::from_utf8(output.stdout).expect("utf-8").lines().map(str::to_string).collect()
}

fn command_of(line: &str) -> Vec<String> {
  shell_words(&line[line.find("charliebot ").expect("the line names a command")..])
}

/// The link that the line's `wait-answer` trigger runs with.
fn waited_link(line: &str) -> String {
  let words = command_of(line);
  assert_eq!(words[..2], ["session", "trigger"]);
  let cmd = words.iter().position(|word| word == "--cmd").expect("the trigger runs a command");
  let inner = shell_words(&words[cmd + 1]);
  assert_eq!(inner[..2], ["slack", "wait-answer"]);
  inner[2].clone()
}

fn message(ts: &str, user: &str) -> Value {
  json!({"ts": ts, "user": user, "text": "synthetic words"})
}

#[tokio::test]
async fn a_direct_message_gets_a_wait_that_ends_at_the_answer_and_not_at_the_operators_post() {
  let (api, home) = fake_home().await;
  let (sent, own, answer) = ("1700000000.000100", "1700000100.000100", "1700054000.000100");
  let target = json!({"users": ["UPEER"]});

  let line = sent_line(&api, &home, &target, &link("DPEER", sent)).await.unwrap();
  api.set_thread_messages(vec![message(sent, "U_ALLOWED")]);
  api.set_channel_history(vec![message(answer, "UPEER"), message(own, "U_ALLOWED")]);
  let found =
    wait(&api.endpoint, "synthetic-user".to_string(), &waited_link(&line), FAST).await.unwrap();

  assert!(found.ends_with(&link("DPEER", answer).replace("ws.", "")), "{found}");
  assert!(!found.contains("synthetic words"), "{found}");
}

#[tokio::test]
async fn a_thread_reply_gets_a_listen_on_its_thread_that_delivers_the_answer() {
  let (api, home) = fake_home().await;
  let (root, sent, answer) = (recent_ts(1), recent_ts(2), recent_ts(3));
  let mut reply = message(&sent, "U_ALLOWED");
  reply["thread_ts"] = json!(root);
  api.set_thread_messages(vec![message(&root, "U_OTHER"), reply]);

  // The permalink of a sent reply carries no `thread_ts`.
  let line = channel_line(&api, &home, Some(&root), &link("CROOM", &sent)).await.unwrap();
  let words = command_of(&line);
  assert_eq!(words[..2], ["slack", "listen"]);
  attach::attach(&home.handles, SESSION, &words[2], Some("slack"), false, true).await.unwrap();
  let event = json!({
    "type": "message", "channel": "CROOM", "user": "U_ALLOWED", "ts": answer, "thread_ts": root,
    "text": "the synthetic answer",
  });
  handle_message(&event, Some("T_TEST"), &home.handles, Arc::clone(&api.client)).await.unwrap();

  let stored = arrival::stored_arrival(&home.features, &SLACK, SESSION, &answer).unwrap();
  assert!(stored.is_some(), "the answer is an input of the session");
}

#[tokio::test]
async fn a_listener_elsewhere_is_named_and_the_writers_own_listener_gets_no_line() {
  let (api, home) = fake_home().await;
  let (root, sent) = ("1700000000.000100", "1700000001.000100");
  let url = link("CROOM", sent);
  for key in [format!("T_TEST-CROOM-{root}"), "T_TEST-CROOM".to_string()] {
    home.listen(&SLACK, &key, OTHER, "a place", Default::default()).await;
    let found = channel_line(&api, &home, Some(root), &url).await.unwrap();
    assert!(found.contains(OTHER) && !found.contains("charliebot "), "{found}");
    home.unlisten(&SLACK, &key).await;
    home.listen(&SLACK, &key, SESSION, "a place", Default::default()).await;
    assert_eq!(channel_line(&api, &home, Some(root), &url).await, None);
    home.unlisten(&SLACK, &key).await;
  }
}

#[tokio::test]
async fn a_channel_that_cannot_be_read_or_checked_in_time_gets_the_wait() {
  let url = link("CROOM", "1700000000.000100");
  let (api, home) = fake_home().await;
  api.set_info_error("channel_not_found");
  waited_link(&channel_line(&api, &home, None, &url).await.unwrap());

  let (api, home) = fake_home().await;
  api.hang_info();
  let root = home.features.config.get().unwrap().charliebot_home.clone();
  let target = json!({"channel": "CROOM", "thread": null});
  let timed_out = line_within(
    Ok(Arc::clone(&api.client)),
    &root,
    &home.features.store,
    SESSION,
    &target,
    &url,
    Duration::from_millis(20),
  )
  .await
  .unwrap();
  waited_link(&timed_out);
}

#[tokio::test]
async fn the_wait_counts_a_thread_answer_past_bot_posts_and_passing_failures() {
  let (api, _home) = fake_home().await;
  let sent = "1700000000.000100";
  let mut bot = message("1700000001.000100", "UBOT");
  bot["bot_id"] = json!("BBOT");
  let mut joined = message("1700000002.000100", "UPEER");
  joined["subtype"] = json!("channel_join");
  let mut answer = message("1700000003.000100", "UPEER");
  answer["thread_ts"] = json!(sent);
  api.set_thread_messages(vec![message(sent, "U_ALLOWED"), bot, joined, answer]);
  api.fail_replies_once(&[429, 503]);

  let found =
    wait(&api.endpoint, "synthetic-user".to_string(), &link("DPEER", sent), FAST).await.unwrap();

  assert!(found.contains("p1700000003000100?thread_ts=1700000000.000100"), "{found}");
}

#[tokio::test]
async fn the_wait_ends_at_a_lasting_refusal_and_at_its_limit() {
  let (api, _home) = fake_home().await;
  let url = link("DPEER", "1700000000.000100");
  let short = Timing { poll: Duration::from_millis(5), limit: Duration::from_millis(20) };
  let user = || "synthetic-user".to_string();
  assert!(wait(&api.endpoint, user(), &url, short).await.is_err());
  api.set_info_error("channel_not_found");
  let refused = wait(&api.endpoint, user(), &url, FAST).await.unwrap_err();
  assert!(refused.body.to_string().contains("channel_not_found"), "{}", refused.body);
}

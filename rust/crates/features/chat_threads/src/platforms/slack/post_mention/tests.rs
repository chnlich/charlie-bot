use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::mpsc::{Receiver, channel};
use std::thread;

use charliebot_cli_common::request::{Hosts, RequestArgs};
use charliebot_core::config::{CONFIG_FILENAME, CREDENTIALS_FILENAME};

use crate::platforms::slack::cli::{RequestCommand, run_request_at};

const OPERATOR_SECTION: &str = "slack:\n  allowed_user_ids: [U0EXAMPLE]\n";
const JSON: &str = "application/json";
const FORM: &str = "application/x-www-form-urlencoded";

/// A Slack API stub that answers every request with `ok` and records its request line.
fn stub() -> (String, Receiver<String>) {
  let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
  let api = format!("http://{}/api", listener.local_addr().unwrap());
  let (sender, receiver) = channel();
  thread::spawn(move || {
    for stream in listener.incoming() {
      let mut reader = BufReader::new(stream.unwrap());
      let mut request_line = String::new();
      reader.read_line(&mut request_line).unwrap();
      let mut line = String::new();
      let mut length = 0;
      while line != "\r\n" {
        line.clear();
        reader.read_line(&mut line).unwrap();
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
          length = value.trim().parse().unwrap();
        }
      }
      reader.read_exact(&mut vec![0; length]).unwrap();
      sender.send(request_line).unwrap();
      let body = r#"{"ok":true}"#;
      write!(
        reader.get_mut(),
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
      )
      .unwrap();
    }
  });
  (api, receiver)
}

/// One bot call of `method` under `section`, with `query` on the URL and `body` sent as its content type. The error is
/// the exit code and message of a refusal, which asserts that no request reached the server.
fn post_to_method(
  method: &str,
  section: &str,
  query: &str,
  body: Option<(&str, &str)>,
) -> Result<(), (i32, String)> {
  let home = tempfile::tempdir().unwrap();
  std::fs::write(home.path().join(CREDENTIALS_FILENAME), "slack:\n  bot_token: synthetic-bot\n")
    .unwrap();
  std::fs::write(home.path().join(CONFIG_FILENAME), section).unwrap();
  let (api, received) = stub();
  let command = RequestCommand {
    request: RequestArgs {
      method: "POST".to_string(),
      url: format!("{api}/{method}{query}"),
      data_file: None,
      json: body.map(|(_, body)| body.to_string()),
      header: body.map(|(kind, _)| format!("Content-Type: {kind}")).into_iter().collect(),
    },
    token: "bot".to_string(),
  };
  let result = run_request_at(home.path(), &command, false, Hosts::loopback())
    .map_err(|error| (error.code, serde_json::to_string(&error.body).unwrap()));
  assert_eq!(received.try_iter().count(), usize::from(result.is_ok()), "{method} {query} {body:?}");
  result
}

/// [`post_to_method`] for `chat.postMessage`.
fn post(section: &str, query: &str, body: Option<(&str, &str)>) -> Result<(), (i32, String)> {
  post_to_method("chat.postMessage", section, query, body)
}

#[test]
fn a_bot_post_that_starts_a_shared_conversation_without_the_mention_is_refused() {
  for (query, body) in [
    ("", Some((JSON, r#"{"channel":"C0SYNTHETIC","text":"news for U0EXAMPLE"}"#))),
    ("", Some((JSON, r#"{"channel":"C0SYNTHETIC","text":"x","metadata":"<@U0EXAMPLE>"}"#))),
    ("", Some((FORM, "channel=C0SYNTHETIC&text=news"))),
    ("?channel=C0SYNTHETIC&text=news", None),
  ] {
    let (code, message) = post(OPERATOR_SECTION, query, body).unwrap_err();
    assert_eq!(code, 2, "{query} {body:?}");
    assert!(message.contains("<@U0EXAMPLE>"), "{message}");
  }
}

#[test]
fn an_unparseable_post_body_is_refused() {
  for body in [(JSON, "{"), (FORM, "news"), ("text/plain", "channel=C0SYNTHETIC")] {
    let (code, message) = post(OPERATOR_SECTION, "", Some(body)).unwrap_err();
    assert_eq!(code, 2, "{body:?}");
    assert!(message.contains("could not parse"), "{message}");
  }
}

#[test]
fn a_bot_post_that_needs_no_mention_or_carries_it_is_sent() {
  for body in [
    (JSON, r#"{"channel":"C0SYNTHETIC","text":"<@U0EXAMPLE> news"}"#),
    (JSON, r#"{"channel":"C0SYNTHETIC","blocks":[{"text":{"text":"<@U0EXAMPLE|op>"}}]}"#),
    (FORM, "channel=C0SYNTHETIC&blocks=%5B%7B%22text%22%3A%22%5Cu003c%40U0EXAMPLE%3E%22%7D%5D"),
    (JSON, r#"{"channel":"C0SYNTHETIC","thread_ts":"1.2","text":"news"}"#),
    (JSON, r#"{"channel":"D0SYNTHETIC","text":"news"}"#),
    (JSON, r#"{"channel":"U0COLLEAGUE","text":"news"}"#),
  ] {
    post(OPERATOR_SECTION, "", Some(body)).unwrap();
  }
  let unmentioned = Some((JSON, r#"{"channel":"C0SYNTHETIC","text":"news"}"#));
  post("slack:\n  allowed_user_ids: []\n", "", unmentioned).unwrap();
  post_to_method("chat.update", OPERATOR_SECTION, "", unmentioned).unwrap();
}

#[test]
fn a_config_that_does_not_parse_blocks_only_a_post_that_could_need_the_mention() {
  let broken = "slack: [";
  assert_eq!(
    post(broken, "", Some(("application/json", r#"{"channel":"U1","text":"down"}"#))),
    Ok(())
  );
  let shared = post(broken, "", Some(("application/json", r#"{"channel":"C1","text":"down"}"#)));
  assert_eq!(shared.expect_err("a shared post still needs the config").0, 1);
}

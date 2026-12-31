use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::mpsc::{Receiver, channel};
use std::thread;

use charliebot_cli_common::request::{Hosts, RequestArgs};
use charliebot_core::config::{CONFIG_FILENAME, CREDENTIALS_FILENAME};

use crate::platforms::slack::cli::{RequestCommand, run_request_at};

const OPERATOR: &str = "U_OPERATOR";

/// A Slack API stub that records each request path. `conversations.open` answers `open_body`.
fn stub(open_body: &'static str) -> (String, Receiver<String>) {
  let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
  let api = format!("http://{}/api", listener.local_addr().unwrap());
  let (sender, receiver) = channel();
  thread::spawn(move || {
    for stream in listener.incoming() {
      let mut reader = BufReader::new(stream.unwrap());
      let mut line = String::new();
      reader.read_line(&mut line).unwrap();
      let path = line.split(' ').nth(1).unwrap().split('?').next().unwrap().to_string();
      let mut length = 0;
      loop {
        line.clear();
        reader.read_line(&mut line).unwrap();
        if line == "\r\n" {
          break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
          length = value.trim().parse().unwrap();
        }
      }
      reader.read_exact(&mut vec![0; length]).unwrap();
      let body = if path.ends_with("conversations.open") { open_body } else { r#"{"ok":true}"# };
      sender.send(path).unwrap();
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

const DM: &str = r#"{"ok":true,"channel":{"id":"D_OPERATOR"}}"#;

/// The command's result for one POST, and the paths the stub received.
fn post(
  open_body: &'static str,
  method: &str,
  query: &str,
  json: Option<&str>,
  data: Option<&str>,
  from_session: bool,
) -> (Result<(), String>, Vec<String>) {
  let home = tempfile::tempdir().unwrap();
  std::fs::write(home.path().join(CREDENTIALS_FILENAME), "slack:\n  bot_token: synthetic-bot\n")
    .unwrap();
  std::fs::write(
    home.path().join(CONFIG_FILENAME),
    format!("slack:\n  allowed_user_ids: [{OPERATOR}]\n"),
  )
  .unwrap();
  let data_file = data.map(|data| {
    let path = home.path().join("body");
    std::fs::write(&path, data).unwrap();
    path
  });
  let (api, received) = stub(open_body);
  let command = RequestCommand {
    request: RequestArgs {
      method: "POST".to_string(),
      url: format!("{api}/{method}{query}"),
      data_file,
      json: json.map(str::to_string),
      header: Vec::new(),
    },
    token: "bot".to_string(),
  };
  let result = run_request_at(home.path(), &command, from_session, Hosts::loopback())
    .map_err(|error| serde_json::to_string(&error.body).unwrap());
  (result, received.try_iter().collect())
}

fn assert_refused((result, paths): (Result<(), String>, Vec<String>)) {
  let error = result.unwrap_err();
  assert!(error.contains("charliebot slack reply --file"), "{error}");
  assert!(!error.contains("synthetic-bot"));
  assert!(paths.iter().all(|path| path == "/api/conversations.open"), "{paths:?}");
}

#[test]
fn a_session_post_into_the_operator_dm_is_refused_before_it_is_sent() {
  let by_dm = r#"{"channel":"D_OPERATOR","text":"hi","thread_ts":"1.2"}"#;
  assert_refused(post(DM, "chat.postMessage", "", Some(by_dm), None, true));
  let by_user = r#"{"channel":"U_OPERATOR","text":"hi"}"#;
  assert_refused(post(DM, "chat.postMessage", "", None, Some(by_user), true));
  assert_refused(post(DM, "chat.postMessage", "", None, Some("channel=U_OPERATOR&text=hi"), true));
  assert_refused(post(DM, "chat.postMessage", "?channel=D_OPERATOR&text=hi", None, None, true));
}

#[test]
fn every_other_post_is_sent_once() {
  let dm = r#"{"channel":"D_OPERATOR","text":"hi"}"#;
  let cases = [
    (DM, "chat.postMessage", dm, false),
    (DM, "chat.postMessage", r#"{"channel":"C_ROOM","text":"<@U_OPERATOR> hi"}"#, true),
    (DM, "chat.postMessage", r#"{"channel":"D_PERSON","text":"hi"}"#, true),
    (DM, "chat.update", dm, true),
    (r#"{"ok":false,"error":"missing_scope"}"#, "chat.postMessage", dm, true),
  ];
  for (open_body, method, body, from_session) in cases {
    let (result, paths) = post(open_body, method, "", Some(body), None, from_session);
    assert_eq!(result, Ok(()), "{method} {body}");
    let posts: Vec<&String> =
      paths.iter().filter(|path| !path.ends_with("conversations.open")).collect();
    assert_eq!(posts, [&format!("/api/{method}")], "{body}");
  }
}

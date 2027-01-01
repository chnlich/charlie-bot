//! The `slack listen` command that `slack request --token bot` names after a session's post opens a conversation. Such a
//! post attaches no listener by itself.

use charliebot_cli_common::request::{self, Request};
use charliebot_core::slack_permalink;
use reqwest::{Method, Url};
use serde_json::Value;

use crate::platforms::slack::post_mention::{in_thread, parameters};
use crate::platforms::slack::slack_client::{CHAT_POST_MESSAGE, CONVERSATIONS_INFO};
use crate::platforms::slack::token::slack_api_method;

/// Whether the request posts a new top-level message.
pub(super) fn opens_conversation(post: &Request) -> bool {
  slack_api_method(post.url()).as_deref() == Some(CHAT_POST_MESSAGE)
    && parameters(post).is_ok_and(|parameters| !in_thread(&parameters))
}

/// The hint for the post that Slack answered with `response`. A direct message and a group direct message are listened
/// to whole, because answers come at their top level; a channel post is listened to by its thread.
pub(super) fn hint(url: &str, response: &[u8], token: &str) -> Option<String> {
  let posted: Value = serde_json::from_slice(response).ok()?;
  let channel = posted.get("channel").and_then(Value::as_str)?;
  let ts = posted.get("ts").and_then(Value::as_str)?;
  let link = if channel.starts_with('D') || is_group_dm(url, channel, token) {
    slack_permalink::channel_link(channel)
  } else {
    slack_permalink::message_link(channel, ts)
  };
  Some(format!(
    "No session listens there for an answer. If you need the answer, run: charliebot slack listen '{link}'"
  ))
}

/// Whether `conversations.info` on the API that `url` addresses says `channel` is a group direct message.
fn is_group_dm(url: &str, channel: &str, token: &str) -> bool {
  let read = || {
    let mut info = Url::parse(url).ok()?.join(CONVERSATIONS_INFO).ok()?;
    info.query_pairs_mut().append_pair("channel", channel);
    let response = request::send(&Request::new(Method::GET, info).bearer(token), &[token]).ok()?;
    serde_json::from_slice::<Value>(&response.body).ok()
  };
  read().is_some_and(|info| info.pointer("/channel/is_mpim").and_then(Value::as_bool) == Some(true))
}

#[cfg(test)]
mod tests {
  use charliebot_cli_common::request::{Hosts, RequestArgs};

  use super::*;

  /// A post to an address that answers nothing, so the conversation read fails and reaches no host.
  const POST_URL: &str = "http://127.0.0.1:9/api/chat.postMessage";

  fn opens(query: &str) -> bool {
    let args = RequestArgs {
      method: "POST".to_string(),
      url: format!("{POST_URL}?{query}"),
      data_file: None,
      json: None,
      header: Vec::new(),
    };
    opens_conversation(&args.prepare(Hosts::loopback()).expect("a loopback URL is admitted"))
  }

  #[test]
  fn a_new_post_names_the_listen_command_for_its_conversation() {
    assert!(opens("channel=CROOM&text=x"));
    assert!(!opens("channel=CROOM&text=x&thread_ts=1700000000.000100"));
    for (channel, link) in [
      ("DPEER", "https://slack.com/archives/DPEER'"),
      ("CROOM", "https://slack.com/archives/CROOM/p1700000000000100'"),
    ] {
      let answer = format!(r#"{{"channel": "{channel}", "ts": "1700000000.000100"}}"#);
      let hint = hint(POST_URL, answer.as_bytes(), "synthetic-bot").expect("a post has a hint");
      assert!(hint.ends_with(&format!("charliebot slack listen '{link}")), "{hint}");
    }
  }
}

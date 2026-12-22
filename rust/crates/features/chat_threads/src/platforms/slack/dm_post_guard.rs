//! The refusal of a session's raw `chat.postMessage` into the operator's direct messages with the bot.
//!
//! Such a post attaches no listener, so the operator's answer in its thread reaches no session. `slack reply` posts
//! the same message and attaches the thread. A target this module cannot resolve is sent as written.

use std::path::Path;

use charliebot_cli_common::exit::CliExit;
use charliebot_cli_common::request::{self, Request};
use charliebot_compat::mimetypes_table::APPLICATION_JSON;
use charliebot_core::headers::CONTENT_TYPE;
use reqwest::{Method, Url};
use serde_json::{Value, json};

use crate::platforms::slack::config;
use crate::platforms::slack::slack_client::{CHAT_POST_MESSAGE, CONVERSATIONS_OPEN, USERS};
use crate::platforms::slack::token::slack_api_method;

/// The request parameter that names the conversation a post goes to.
const CHANNEL: &str = "channel";

/// Refuse `post` when it is a new message into the direct messages between an operator and the bot, addressed by the
/// DM's channel id or by the operator's user id. `token` is the bot token.
pub(super) fn admit(home: &Path, url: &str, post: &Request, token: &str) -> Result<(), CliExit> {
  if slack_api_method(url).as_deref() != Some(CHAT_POST_MESSAGE) {
    return Ok(());
  }
  let Ok(url) = Url::parse(url) else {
    return Ok(());
  };
  // A profile that cannot be read names no operator, so the target stays unresolved.
  let Ok(slack) = config::read_section(home) else {
    return Ok(());
  };
  let operators = slack.allowed_user_ids;
  for channel in channels(&url, post.body_bytes()) {
    if operators.contains(&channel)
      || (channel.starts_with('D')
        && operators
          .iter()
          .any(|operator| operator_dm(&url, operator, token).as_ref() == Some(&channel)))
    {
      return Err(CliExit::error(format!(
        "not sent: {channel} is the operator's direct message, and no session would receive the operator's answer to \
         a `slack request` post. Write the message to a file and run `charliebot slack reply --file <path>`."
      )));
    }
  }
  Ok(())
}

/// Every conversation the request names: in the URL query and in a JSON or form-encoded body.
fn channels(url: &Url, body: Option<&[u8]>) -> Vec<String> {
  let mut channels = query_channels(url);
  let Some(body) = body else {
    return channels;
  };
  match serde_json::from_slice::<Value>(body) {
    Ok(payload) => {
      channels.extend(payload.get(CHANNEL).and_then(Value::as_str).map(str::to_string));
    }
    Err(_) => {
      if let Ok(form) = std::str::from_utf8(body) {
        let mut encoded = url.clone();
        encoded.set_query(Some(form.trim()));
        channels.extend(query_channels(&encoded));
      }
    }
  }
  channels
}

fn query_channels(url: &Url) -> Vec<String> {
  url
    .query_pairs()
    .filter(|(name, _)| name == CHANNEL)
    .map(|(_, value)| value.into_owned())
    .collect()
}

/// The id of the DM channel the bot shares with `operator`, from `conversations.open` on the API that `url` addresses.
/// `None` when the call fails.
fn operator_dm(url: &Url, operator: &str, token: &str) -> Option<String> {
  let open = url.join(CONVERSATIONS_OPEN).ok()?;
  let call = Request::new(Method::POST, open)
    .header(CONTENT_TYPE, APPLICATION_JSON)
    .body(json!({(USERS): operator}).to_string().into_bytes())
    .bearer(token);
  let response = request::send(&call, &[token]).ok()?;
  let payload: Value = serde_json::from_slice(&response.body).ok()?;
  payload.pointer("/channel/id").and_then(Value::as_str).map(str::to_string)
}

#[cfg(test)]
mod tests;

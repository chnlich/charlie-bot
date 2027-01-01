//! The operator mention that a bot post carries when it starts a conversation other people read.
//!
//! `charliebot slack request --token bot` runs [`check`] on the prepared request, before anything is sent.

use std::path::Path;

use charliebot_cli_common::exit::CliExit;
use charliebot_cli_common::request::Request;
use charliebot_compat::mimetypes_table::APPLICATION_JSON;
use charliebot_core::headers::{CONTENT_TYPE, FORM_URLENCODED};
use reqwest::Url;
use serde_json::{Map, Value};

use crate::platforms::slack::config::read_section;
use crate::platforms::slack::slack_client::CHAT_POST_MESSAGE;
use crate::platforms::slack::thread_contract::slack_mention;
use crate::platforms::slack::token::slack_api_method;

/// The parameters whose content the channel's readers see.
const VISIBLE: [&str; 3] = ["text", "blocks", "attachments"];

/// Refuse, as a usage error, a `chat.postMessage` that starts a conversation other people read and mentions none of the
/// `slack.allowed_user_ids`. Every other request passes.
pub(crate) fn check(home: &Path, request: &Request) -> Result<(), CliExit> {
  if slack_api_method(request.url()).as_deref() != Some(CHAT_POST_MESSAGE) {
    return Ok(());
  }
  let operators = match read_section(home) {
    Ok(slack) => slack.allowed_user_ids,
    // A post that needs no mention needs no config: `scripts/server-down-alert.sh` reports a config that
    // does not parse through one.
    Err(_) if parameters(request).is_ok_and(|parameters| !starts_shared(&parameters)) => {
      return Ok(());
    }
    Err(error) => return Err(CliExit::error(error.to_string())),
  };
  let Some(first) = operators.first() else {
    return Ok(());
  };
  let parameters = parameters(request)?;
  if !starts_shared(&parameters) {
    return Ok(());
  }
  let mentioned = VISIBLE.iter().any(|name| {
    values(&parameters, name).any(|value| operators.iter().any(|id| mentions(value, id)))
  });
  if mentioned {
    return Ok(());
  }
  Err(CliExit::usage(format!(
    "add {} to the post: a post that starts a conversation other people read mentions the operator, so that Slack \
     notifies the operator",
    slack_mention(first)
  )))
}

pub(super) fn values<'a>(
  parameters: &'a [(String, Value)],
  name: &'static str,
) -> impl Iterator<Item = &'a Value> {
  parameters.iter().filter(move |(key, _)| key == name).map(|(_, value)| value)
}

/// Whether the post replies in a thread.
pub(super) fn in_thread(parameters: &[(String, Value)]) -> bool {
  values(parameters, "thread_ts")
    .any(|ts| ts.is_number() || ts.as_str().is_some_and(|ts| !ts.is_empty()))
}

/// Whether the post starts a conversation other people read.
fn starts_shared(parameters: &[(String, Value)]) -> bool {
  !in_thread(parameters)
    && values(parameters, "channel").any(|channel| !channel.as_str().is_some_and(is_one_person))
}

/// The parameters of the URL query and of the body, under the body's content type. A body with no content type is a JSON
/// object when it opens with `{`, else a form.
pub(super) fn parameters(request: &Request) -> Result<Vec<(String, Value)>, CliExit> {
  let url =
    Url::parse(request.url()).map_err(|error| CliExit::usage(format!("invalid URL: {error}")))?;
  let mut parameters: Vec<(String, Value)> = url
    .query_pairs()
    .map(|(key, value)| (key.into_owned(), Value::String(value.into_owned())))
    .collect();
  let Some(body) = request.body_bytes().filter(|body| !body.is_empty()) else {
    return Ok(parameters);
  };
  let unparsed = || {
    CliExit::usage(
      "could not parse the chat.postMessage body to check the operator mention: send a JSON object or a form-encoded \
       body, with the matching content type",
    )
  };
  let content_type = request
    .headers()
    .iter()
    .find(|(name, _)| name.eq_ignore_ascii_case(CONTENT_TYPE))
    .map(|(_, value)| value.split(';').next().unwrap_or_default().trim().to_ascii_lowercase());
  let json = match content_type.as_deref() {
    Some(APPLICATION_JSON) => true,
    Some(FORM_URLENCODED) => false,
    Some(_) => return Err(unparsed()),
    None => body.trim_ascii_start().starts_with(b"{"),
  };
  if json {
    let object: Map<String, Value> = serde_json::from_slice(body).map_err(|_| unparsed())?;
    parameters.extend(object);
  } else {
    let body = std::str::from_utf8(body).map_err(|_| unparsed())?;
    if body.split('&').any(|pair| !pair.is_empty() && !pair.contains('=')) {
      return Err(unparsed());
    }
    parameters.extend(
      form_urlencoded::parse(body.as_bytes())
        .map(|(key, value)| (key.into_owned(), Value::String(value.into_owned()))),
    );
  }
  Ok(parameters)
}

/// Whether `channel` is a one-person DM (`D…`) or a user id (`U…`, `W…`). A channel name is lowercase.
fn is_one_person(channel: &str) -> bool {
  channel.starts_with(['D', 'U', 'W'])
}

/// Whether a string in `value` holds `<@id>` or `<@id|label>`. A form or query carries `blocks` and `attachments` as
/// JSON text, whose escapes are decoded first.
fn mentions(value: &Value, id: &str) -> bool {
  match value {
    Value::String(text) => match serde_json::from_str::<Value>(text) {
      Ok(decoded @ (Value::Array(_) | Value::Object(_))) => mentions(&decoded, id),
      _ => text.contains(&slack_mention(id)) || text.contains(&format!("<@{id}|")),
    },
    Value::Array(items) => items.iter().any(|item| mentions(item, id)),
    Value::Object(fields) => fields.values().any(|field| mentions(field, id)),
    _ => false,
  }
}

#[cfg(test)]
mod tests;

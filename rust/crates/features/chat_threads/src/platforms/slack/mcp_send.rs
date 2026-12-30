//! One `slack_send_message` call at Slack's MCP server (JSON-RPC 2.0 over Streamable HTTP), which posts in the user's
//! name with the app's "via" mark.
//!
//! The outcome is `rejected` only when nothing can have been posted, and `unknown` otherwise.

use std::fmt::Display;
use std::time::Duration;

use charliebot_compat::compression::TEXT_EVENT_STREAM;
use charliebot_compat::mimetypes_table::APPLICATION_JSON;
use charliebot_services::draft::DraftSendFailure;
use http::header;
use reqwest::{Client, Url};
use serde_json::{Value, json};

use super::auto_reply::ts::SlackTs;

const TOOL: &str = "slack_send_message";
const REQUEST_ID: u64 = 1;

/// The longest message the tool takes: its description limits each text element to 5000 characters.
pub(crate) const MESSAGE_LIMIT: usize = 5000;

/// The JSON-RPC codes of a request the server refused before it ran the method: parse error, invalid request, method
/// not found and invalid params.
const UNRUN_RPC_ERRORS: [i64; 4] = [-32700, -32600, -32601, -32602];

/// The Slack error codes with which a send posts nothing. A tool error that names none of them may have posted.
const REFUSALS: [&str; 17] = [
  "account_inactive",
  "cannot_dm_bot",
  "channel_not_found",
  "invalid_arguments",
  "invalid_auth",
  "is_archived",
  "missing_scope",
  "msg_too_long",
  "no_permission",
  "no_text",
  "not_authed",
  "not_in_channel",
  "ratelimited",
  "restricted_action",
  "token_expired",
  "token_revoked",
  "user_not_found",
];

fn unknown(detail: impl Display) -> DraftSendFailure {
  DraftSendFailure::unknown(format!("{TOOL}: {detail}"))
}

fn rejected(detail: impl Display) -> DraftSendFailure {
  DraftSendFailure::rejected(format!("{TOOL}: {detail}"))
}

/// Send `arguments` to the tool once and return the posted message's permalink in `channel`.
pub(crate) async fn send_message(
  http: &Client,
  url: &str,
  token: &str,
  timeout: Duration,
  channel: &str,
  arguments: Value,
) -> Result<String, DraftSendFailure> {
  let call = json!({
    "jsonrpc": "2.0",
    "id": REQUEST_ID,
    "method": "tools/call",
    "params": {"name": TOOL, "arguments": arguments},
  });
  let response = http
    .post(url)
    .bearer_auth(token)
    .header(header::CONTENT_TYPE, APPLICATION_JSON)
    .header(header::ACCEPT, format!("{APPLICATION_JSON}, {TEXT_EVENT_STREAM}"))
    .timeout(timeout)
    .body(serde_json::to_vec(&call).expect("a JSON payload serializes"))
    .send()
    .await
    .map_err(unknown)?;
  let status = response.status();
  if status.is_server_error() || status.is_redirection() || status.as_u16() == 408 {
    return Err(unknown(format!("HTTP {status}")));
  }
  if !status.is_success() {
    return Err(rejected(format!("HTTP {status}")));
  }
  let streamed = response
    .headers()
    .get(header::CONTENT_TYPE)
    .and_then(|value| value.to_str().ok())
    .is_some_and(|value| value.starts_with(TEXT_EVENT_STREAM));
  let body = response.bytes().await.map_err(unknown)?;
  let body = String::from_utf8_lossy(&body);
  let answer = if streamed { event_answer(&body) } else { serde_json::from_str(&body).ok() };
  let answer = answer.ok_or_else(|| {
    unknown("the response holds no JSON answer, so the message may have gone out")
  })?;
  permalink(&answer, channel)
}

/// The JSON-RPC answer to this request among the server-sent events of `body`.
fn event_answer(body: &str) -> Option<Value> {
  body.replace("\r\n", "\n").split("\n\n").find_map(|event| {
    let data: Vec<&str> = event
      .lines()
      .filter_map(|line| line.strip_prefix("data:"))
      .map(|data| data.strip_prefix(' ').unwrap_or(data))
      .collect();
    serde_json::from_str::<Value>(&data.join("\n"))
      .ok()
      .filter(|message| message.get("id").and_then(Value::as_u64) == Some(REQUEST_ID))
  })
}

fn permalink(answer: &Value, channel: &str) -> Result<String, DraftSendFailure> {
  if let Some(error) = answer.get("error") {
    let code = error.get("code").and_then(Value::as_i64);
    let message = error.get("message").and_then(Value::as_str).unwrap_or_default();
    let detail = format!("JSON-RPC error {}: {message}", code.unwrap_or_default());
    return Err(if code.is_some_and(|code| UNRUN_RPC_ERRORS.contains(&code)) {
      rejected(detail)
    } else {
      unknown(detail)
    });
  }
  let result = answer
    .get("result")
    .ok_or_else(|| unknown("the answer holds no result, so the message may have gone out"))?;
  let texts: Vec<&str> = result
    .get("content")
    .and_then(Value::as_array)
    .into_iter()
    .flatten()
    .filter_map(|item| item.get("text").and_then(Value::as_str))
    .collect();
  if result.get("isError").and_then(Value::as_bool) == Some(true) {
    let text = texts.join(" ");
    let code = text.strip_prefix("An API error occurred: ").unwrap_or(&text).trim();
    let refused = REFUSALS.contains(&code);
    let detail = format!("the tool reports: {}", text.chars().take(300).collect::<String>());
    return Err(if refused { rejected(detail) } else { unknown(detail) });
  }
  let posted = result
    .get("structuredContent")
    .cloned()
    .or_else(|| texts.iter().find_map(|text| serde_json::from_str(text).ok()))
    .unwrap_or_default();
  let link = posted.get("message_link").and_then(Value::as_str).filter(|link| {
    let Ok(url) = Url::parse(link) else { return false };
    url.scheme() == "https"
      && url.host_str().is_some_and(|host| host == "slack.com" || host.ends_with(".slack.com"))
      && url
        .path()
        .strip_prefix(&format!("/archives/{channel}/p"))
        .is_some_and(|id| id.len() > 6 && id.bytes().all(|byte| byte.is_ascii_digit()))
  });
  if let Some(link) = link {
    return Ok(link.to_string());
  }
  let field = |name: &str| {
    posted
      .get("message_context")
      .and_then(|context| context.get(name))
      .and_then(Value::as_str)
      .filter(|value| !value.is_empty())
  };
  let Some(ts) = field("message_ts").filter(|ts| ts.parse::<SlackTs>().is_ok()) else {
    let fields: Vec<&str> =
      posted.as_object().into_iter().flatten().map(|(key, _)| key.as_str()).collect();
    return Err(unknown(format!(
      "the result names no message id, so the message may have gone out (result fields: {})",
      fields.join(", ")
    )));
  };
  Ok(charliebot_core::slack_permalink::message_link(field("channel_id").unwrap_or(channel), ts))
}

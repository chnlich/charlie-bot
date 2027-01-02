//! The channel verbs' shared bodies: `ReplyBody` is the reply request body the internal reply routes read, `post_read`
//! pages a thread, and `post_check` probes the bot's setup. Each verb resolves the session it needs, POSTs to the
//! channel's endpoint, and prints the readback as one JSON line.

use clap::Args;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::client;
use crate::exit::CliExit;
use crate::fields::{LIMIT, SESSION_ID};
use crate::json_out;
use crate::resolve;

/// The message id a reply to a whole-channel listener answers in its thread.
pub const THREAD: &str = "thread";
/// The group whose main chat a reply opens a new message in, on a channel whose replies take it.
pub const CHAT: &str = "chat";

/// The smallest page size a read accepts: the CLI flag's range and the internal read route's bound.
pub const READ_LIMIT_MIN: i64 = 1;
/// The largest page size a read accepts: the CLI flag's range and the internal read route's bound.
pub const READ_LIMIT_MAX: i64 = 100;
/// The page size a read takes when the caller names none: the CLI flag's default and the route's fallback.
pub const READ_LIMIT_DEFAULT: i64 = 50;

/// The reply request body that a chat channel's internal reply and reply-check routes read: the calling session's id,
/// the reply text, an optional channel-listener thread or an optional group to open a new message in, the optional
/// reason for posting the text past the reply-language check, and no other field. A channel whose replies open no
/// group message refuses `chat`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplyBody {
  pub session_id: String,
  pub text: String,
  #[serde(default, deserialize_with = "charliebot_compat::extract::non_null")]
  pub thread: Option<String>,
  #[serde(default, deserialize_with = "charliebot_compat::extract::non_null")]
  pub chat: Option<String>,
  #[serde(default, deserialize_with = "charliebot_compat::extract::non_null")]
  pub keep_language: Option<String>,
}

/// The reply verb's arguments: the file that holds the text, the session, and the reason for posting the text past
/// the reply-language check.
#[derive(Args)]
pub struct ReplyArgs {
  /// File holding the reply text. `-` reads stdin.
  #[arg(long)]
  pub file: String,
  /// Session ID (optional). Taken from the CHARLIEBOT_SESSION_ID the server writes into the master environment.
  #[arg(long)]
  pub session: Option<String>,
  /// Post the reply as written and record REASON; skips the reply-language check
  #[arg(long, value_name = "REASON")]
  pub keep_language: Option<String>,
}

/// The read of one thread: refuse a page size outside the bounds, then post the resolved `session_id`, the `limit`,
/// and `extra`'s keys, and print the readback. `pure_read` is true when the read marks nothing read and changes no
/// session state, so `--session` may name another session; when false, the read acks unread messages and keeps the
/// write session guard.
pub fn post_read(
  endpoint: &str,
  session: Option<&str>,
  limit: i64,
  pure_read: bool,
  extra: Option<Map<String, Value>>,
) -> Result<(), CliExit> {
  if !(READ_LIMIT_MIN..=READ_LIMIT_MAX).contains(&limit) {
    return Err(CliExit::usage(format!(
      "--limit must be between {READ_LIMIT_MIN} and {READ_LIMIT_MAX}, got: {limit}"
    )));
  }
  let session_id = if pure_read {
    resolve::resolve_read_from_env(session)?
  } else {
    resolve::resolve_from_env(session)?
  };
  let mut payload = Map::new();
  payload.insert(SESSION_ID.to_string(), json!(session_id));
  payload.insert(LIMIT.to_string(), json!(limit));
  if let Some(extra) = extra {
    payload.extend(extra);
  }
  let readback = client::post(endpoint, Value::Object(payload), None, &[])?;
  print!("{}", json_out::render(&readback, None));
  Ok(())
}

/// The check of one bot's setup: post an empty body, print the readback, and exit 1 when `ok` is false.
pub fn post_check(endpoint: &str) -> Result<(), CliExit> {
  let result = client::post(endpoint, json!({}), None, &[])?;
  print!("{}", json_out::render(&result, None));
  if result.get("ok").and_then(Value::as_bool) != Some(true) {
    std::process::exit(1);
  }
  Ok(())
}

//! One Slack message the pipeline reads: its reference and the fields the pipeline uses. A field that changes a decision
//! is read strictly: a missing one is an error, never a default.

use anyhow::{Context, Result, bail};
use reqwest::Url;
use serde_json::Value;

use super::ts::SlackTs;
use crate::platforms::slack::slack_client::bot_marker;

/// A message in one channel: its channel, its time and, for a thread reply, the time of its thread's parent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageRef {
  pub channel: String,
  pub ts: SlackTs,
  /// The parent's time for a thread reply; None for a top-level message and for a thread's parent.
  pub thread_ts: Option<SlackTs>,
}

/// The message's time.
pub fn ts(message: &Value) -> Result<SlackTs> {
  message.get("ts").and_then(Value::as_str).context("Slack message has no ts")?.parse()
}

/// The time of the parent of the thread the message replies in. Slack also sets `thread_ts` on a thread's parent, equal
/// to its own `ts`; that parent is top-level, so it gives None, as does a message with no `thread_ts`.
pub fn reply_root(message: &Value) -> Result<Option<SlackTs>> {
  let own = ts(message)?;
  let root: Option<SlackTs> =
    message.get("thread_ts").and_then(Value::as_str).map(str::parse).transpose()?;
  Ok(root.filter(|root| *root != own))
}

/// Whether a message of `conversations.history` has a thread to read: Slack sets `reply_count` on a message with
/// replies and leaves it out of one without.
pub fn has_replies(message: &Value) -> bool {
  message.get("reply_count").and_then(Value::as_u64).is_some_and(|count| count > 0)
}

/// The reference to a search match in `channel`. A search match carries no `thread_ts`, so the match needs its permalink:
/// a thread reply's permalink names its thread in a `thread_ts` query value. A match with no permalink is an error.
pub fn search_reference(channel: &str, hit: &Value) -> Result<MessageRef> {
  let own = ts(hit)?;
  hit.get("permalink").and_then(Value::as_str).context("Slack search match has no permalink")?;
  Ok(MessageRef { channel: channel.to_string(), ts: own, thread_ts: permalink_thread(hit)? })
}

/// The thread a search match replies in, read from its permalink. None for a top-level match, and also for a match
/// with no permalink: a caller that must place the match needs `search_reference`, which refuses it.
pub fn permalink_thread(hit: &Value) -> Result<Option<SlackTs>> {
  let own = ts(hit)?;
  let Some(permalink) = hit.get("permalink").and_then(Value::as_str) else {
    return Ok(None);
  };
  let url = Url::parse(permalink).context("Slack search match permalink is not a URL")?;
  let root = url
    .query_pairs()
    .find(|(name, _)| name == "thread_ts")
    .map(|(_, value)| value.parse::<SlackTs>())
    .transpose()?
    .filter(|root| *root != own);
  Ok(root)
}

/// The channel of a search match.
pub fn channel_id(hit: &Value) -> Option<&str> {
  hit.pointer("/channel/id").and_then(Value::as_str)
}

/// The user who sent the message.
pub fn user(message: &Value) -> Option<&str> {
  message.get("user").and_then(Value::as_str)
}

/// The text the message carries.
pub fn text(message: &Value) -> Result<&str> {
  message.get("text").and_then(Value::as_str).context("Slack message has no text")
}

/// Who a conversation line names: the user who sent the message, or `bot` for a bot's post. A message with neither fails.
pub fn speaker(message: &Value) -> Result<&str> {
  match user(message) {
    Some(user) => Ok(user),
    None if is_bot(message, &[]) => Ok("bot"),
    None => bail!("Slack message names no user and is not a bot's post"),
  }
}

/// Whether `user` has any emoji reaction on the message. Slack leaves `reactions` out of a message that has none. A
/// reaction whose `users` list Slack shortened past `user` does not count.
pub fn has_reaction_of(message: &Value, user: &str) -> Result<bool> {
  let Some(reactions) = message.get("reactions") else {
    return Ok(false);
  };
  for reaction in reactions.as_array().context("Slack message's reactions are not a list")? {
    let users =
      reaction.get("users").and_then(Value::as_array).context("Slack reaction has no users")?;
    if users.iter().any(|reacted| reacted.as_str() == Some(user)) {
      return Ok(true);
    }
  }
  Ok(false)
}

/// A boolean field of a Slack object. A missing or non-boolean field is an error.
pub fn flag(object: &Value, name: &str) -> Result<bool> {
  object
    .get(name)
    .and_then(Value::as_bool)
    .with_context(|| format!("Slack object has no boolean {name}"))
}

/// Whether the message counts as a bot's given the operator accounts.
pub fn is_bot(message: &Value, operators: &[&str]) -> bool {
  bot_marker(message, operators).is_some()
}

/// Whether a conversation object is a direct message or a group direct message. Slack's search matches carry the
/// same kind flags as `conversations.info`; a missing flag reads as a channel.
pub fn is_direct(object: &Value) -> bool {
  object.get("is_im").and_then(Value::as_bool) == Some(true)
    || object.get("is_mpim").and_then(Value::as_bool) == Some(true)
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::{flag, is_bot, reply_root, search_reference, speaker, text};
  use crate::platforms::slack::auto_reply::ts::SlackTs;

  #[test]
  fn a_search_match_names_its_thread_by_its_permalink_only() {
    let reply = json!({
      "ts": "1765800030.000200",
      "permalink": "https://example.slack.test/archives/C_TEST/p1765800030000200?thread_ts=1765800000.000100&cid=C_TEST",
    });
    let plain = json!({
      "ts": "1765800060.000300",
      "permalink": "https://example.slack.test/archives/C_TEST/p1765800060000300",
    });
    let root: SlackTs = "1765800000.000100".parse().unwrap();
    assert_eq!(search_reference("C_TEST", &reply).unwrap().thread_ts, Some(root));
    assert_eq!(search_reference("C_TEST", &plain).unwrap().thread_ts, None);
    assert!(search_reference("C_TEST", &json!({"ts": "1765800060.000300"})).is_err());
  }

  #[test]
  fn a_thread_parent_is_top_level_and_only_a_reply_names_its_root() {
    let parent = json!({"ts": "1765800000.000100", "thread_ts": "1765800000.000100"});
    let reply = json!({"ts": "1765800030.000200", "thread_ts": "1765800000.000100"});
    let plain = json!({"ts": "1765800060.000300"});
    assert_eq!(reply_root(&parent).unwrap(), None);
    assert_eq!(reply_root(&plain).unwrap(), None);
    let root: SlackTs = "1765800000.000100".parse().unwrap();
    assert_eq!(reply_root(&reply).unwrap(), Some(root));
  }

  #[test]
  fn a_bot_post_is_recognised_by_its_bot_id_or_subtype() {
    assert!(is_bot(&json!({"bot_id": "B_TEST", "text": "x"}), &[]));
    assert!(is_bot(&json!({"subtype": "bot_message"}), &[]));
    assert!(!is_bot(&json!({"user": "U_TEST", "text": "x"}), &[]));
  }

  #[test]
  fn an_apps_post_is_a_bots_only_in_the_operators_account() {
    let post = |user| json!({"user": user, "app_id": "A_TEST", "app_attribution": {"type": "mcp"}});
    assert!(is_bot(&post("U_OPERATOR"), &["U_OPERATOR"]));
    assert!(!is_bot(&post("U_COLLEAGUE"), &["U_OPERATOR"]));
  }

  #[test]
  fn a_missing_field_that_decides_is_an_error_not_a_default() {
    assert!(text(&json!({"user": "U_TEST"})).is_err());
    assert!(speaker(&json!({"text": "x"})).is_err());
    assert_eq!(speaker(&json!({"bot_id": "B_TEST"})).unwrap(), "bot");
    assert!(flag(&json!({"is_channel": true}), "is_private").is_err());
    assert!(flag(&json!({"is_private": "false"}), "is_private").is_err());
  }
}

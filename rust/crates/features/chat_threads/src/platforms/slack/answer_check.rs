//! The check an agent's Slack auto-reply passes before it posts: the operator has not posted in the reply's conversation
//! after the message the reply answers. An operator's post counts whether a person or an automatic reply wrote it. A
//! post that only @-mentions the CharlieBot bot is an instruction to the bot, so it does not count.
//!
//! The conversation of a thread reply is its thread, and in a direct message or group direct message the top level from
//! the answered message on too. The conversation of a top-level reply is the top level from the answered message on, the
//! thread of the answered message, and the threads of the later top-level messages of its writer.

use std::collections::BTreeMap;

use anyhow::Result;
use charliebot_services::draft::{AnswerVerdict, Held, OperatorPost};
use chrono::Utc;
use serde_json::Value;

use super::auto_reply::message;
use super::auto_reply::reader::SlackReader;
use super::auto_reply::ts::SlackTs;

const OPERATOR_POSTED: &str =
  "the operator posted in this conversation after the message it answers";

/// The verdict on a reply to `answered` in `channel`, posted in `thread` or at the top level, over the conversation the
/// module names. An error means Slack could not be read.
pub async fn check(
  reader: &SlackReader,
  bot_user: &str,
  channel: &str,
  thread: Option<SlackTs>,
  answered: SlackTs,
) -> Result<AnswerVerdict> {
  let operator = reader.operator().await?.user_id;
  let (in_conversation, messages) = match thread {
    Some(root) => {
      let mut messages = reader.thread(channel, root).await?;
      let found = find(&messages, answered)?.is_some();
      if found && is_direct(reader, channel).await? {
        messages.extend(reader.history(channel, answered, now()).await?);
      }
      (found, messages)
    }
    None => {
      let top = reader.history(channel, answered, now()).await?;
      let asked = find(&top, answered)?;
      let found = asked.is_some();
      let threads = match asked {
        Some(asked) => threads_to_read(&top, asked, answered)?,
        None => Vec::new(),
      };
      let mut messages = top;
      for root in threads {
        messages.extend(reader.thread(channel, root).await?);
      }
      (found, messages)
    }
  };
  if !in_conversation {
    let reason = format!("the answered message {answered} is not in that conversation");
    return Ok(AnswerVerdict::Held(Held { reason, posts: Vec::new() }));
  }
  // Keyed by time: oldest first, and a post that two reads return is listed once.
  let mut posts = BTreeMap::new();
  for message in &messages {
    let ts = message::ts(message)?;
    let text = message::text(message)?;
    if ts <= answered || message::user(message) != Some(operator.as_str()) {
      continue;
    }
    if addresses_only(text, bot_user) {
      continue;
    }
    let post = OperatorPost {
      at: ts.rfc3339()?,
      url: charliebot_core::slack_permalink::message_link(channel, &ts.to_string()),
      text: text.to_string(),
    };
    posts.insert(ts, post);
  }
  if posts.is_empty() {
    return Ok(AnswerVerdict::Send);
  }
  let posts = posts.into_values().collect();
  Ok(AnswerVerdict::Held(Held { reason: OPERATOR_POSTED.to_string(), posts }))
}

/// The message of `messages` with the timestamp `ts`.
fn find(messages: &[Value], ts: SlackTs) -> Result<Option<&Value>> {
  for message in messages {
    if message::ts(message)? == ts {
      return Ok(Some(message));
    }
  }
  Ok(None)
}

/// Whether `channel` is a direct message or a group direct message. A direct message's id starts with `D`. A group
/// direct message's id does not tell it from a channel's, so Slack is asked.
async fn is_direct(reader: &SlackReader, channel: &str) -> Result<bool> {
  Ok(channel.starts_with('D') || message::is_direct(&reader.channel(channel).await?))
}

/// The threads a top-level reply reads: the answered message's, and those of the later top-level messages in `top` of the
/// person who wrote `asked`, when Slack reports replies on them.
fn threads_to_read(top: &[Value], asked: &Value, answered: SlackTs) -> Result<Vec<SlackTs>> {
  let mut roots = vec![answered];
  let Some(asker) = message::user(asked) else {
    return Ok(roots);
  };
  for message in top {
    let ts = message::ts(message)?;
    if ts > answered
      && message::user(message) == Some(asker)
      && message::reply_root(message)?.is_none()
      && message::has_replies(message)
    {
      roots.push(ts);
    }
  }
  Ok(roots)
}

/// Whether `text` mentions the bot and no other user. Slack writes a mention as `<@U...>` or `<@U...|label>`.
fn addresses_only(text: &str, bot_user: &str) -> bool {
  let mentions: Vec<&str> =
    text.split("<@").skip(1).filter_map(|rest| rest.split(['>', '|']).next()).collect();
  !mentions.is_empty() && mentions.iter().all(|user| *user == bot_user)
}

/// The current time as a Slack timestamp, the upper end of a read of the top level.
fn now() -> SlackTs {
  SlackTs::from_secs(Utc::now().timestamp())
}

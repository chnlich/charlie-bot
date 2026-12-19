//! The check an agent's Slack auto-reply passes before it posts: the operator has not posted in the reply's conversation
//! after the message the reply answers. An operator's post counts whether a person or an automatic reply wrote it. A
//! post that only @-mentions the CharlieBot bot is an instruction to the bot, so it does not count.

use anyhow::Result;
use charliebot_services::draft::{AnswerVerdict, Held, OperatorPost};
use chrono::Utc;
use serde_json::Value;

use super::auto_reply::message;
use super::auto_reply::reader::SlackReader;
use super::auto_reply::ts::SlackTs;

const OPERATOR_POSTED: &str =
  "the operator posted in this conversation after the message it answers";

/// The verdict on a reply to `answered` in `channel`. A reply in `thread` reads that thread; a top-level reply or a DM
/// reads the top level from `answered` on and the thread of `answered`. An error means Slack could not be read.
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
      let replies = reader.thread(channel, root).await?;
      (contains(&replies, answered)?, replies)
    }
    None => {
      let top = reader.history(channel, answered, now()).await?;
      let found = contains(&top, answered)?;
      let mut messages = top;
      if found {
        messages.extend(reader.thread(channel, answered).await?);
      }
      (found, messages)
    }
  };
  if !in_conversation {
    let reason = format!("the answered message {answered} is not in that conversation");
    return Ok(AnswerVerdict::Held(Held { reason, posts: Vec::new() }));
  }
  let mut posts = Vec::new();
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
    posts.push((ts, post));
  }
  if posts.is_empty() {
    return Ok(AnswerVerdict::Send);
  }
  posts.sort_by_key(|(ts, _)| *ts);
  let posts = posts.into_iter().map(|(_, post)| post).collect();
  Ok(AnswerVerdict::Held(Held { reason: OPERATOR_POSTED.to_string(), posts }))
}

/// Whether one of `messages` has the timestamp `ts`.
fn contains(messages: &[Value], ts: SlackTs) -> Result<bool> {
  let mut found = false;
  for message in messages {
    found |= message::ts(message)? == ts;
  }
  Ok(found)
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

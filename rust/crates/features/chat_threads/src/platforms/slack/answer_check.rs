//! The check an agent's Slack auto-reply passes before it posts: the operator has not posted in the reply's conversation
//! after the message the reply answers. An operator's post counts whether a person or an automatic reply wrote it. A
//! post that only @-mentions the CharlieBot bot is an instruction to the bot, so it does not count.
//!
//! The conversation of a top-level reply is the top level from the answered message on, the thread of the answered
//! message, and the sibling threads: those of the writer's earlier top-level messages in the burst that holds the answered
//! message (`auto_reply::burst_read`), and of the writer's later top-level messages. The conversation of a thread reply
//! is its thread. In a direct message or group direct message it also holds the top level from the answered message on,
//! and the sibling threads.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use charliebot_services::draft::{AnswerVerdict, Held, OperatorPost};
use chrono::Utc;
use serde_json::Value;

use super::auto_reply::burst_read;
use super::auto_reply::message::{self, MessageRef};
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
      let asked = find(&messages, answered)?.cloned();
      if let Some(asked) = &asked
        && is_direct(reader, channel).await?
      {
        let top = reader.history(channel, answered, now()).await?;
        let reference = MessageRef {
          channel: channel.to_string(),
          ts: answered,
          thread_ts: (root != answered).then_some(root),
        };
        let mut others = sibling_threads(reader, &reference, asked, &top, true, &operator).await?;
        others.remove(&root);
        messages.extend(top);
        for other in others {
          messages.extend(reader.thread(channel, other).await?);
        }
      }
      (asked.is_some(), messages)
    }
    None => {
      let top = reader.history(channel, answered, now()).await?;
      let asked = find(&top, answered)?;
      let found = asked.is_some();
      let mut threads = BTreeSet::new();
      if let Some(asked) = asked {
        let reference = MessageRef { channel: channel.to_string(), ts: answered, thread_ts: None };
        // A top-level message's burst reads the same in a channel and in a direct message.
        threads = sibling_threads(reader, &reference, asked, &top, false, &operator).await?;
        threads.insert(answered);
      }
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

/// The sibling threads of the answered message `asked`, at `reference`, when Slack reports replies on their messages.
/// `top` is the top level from the answered message on. The burst is read as of the answered message, which is all that
/// its earlier messages depend on. `direct` is as `burst_read::read` takes it.
async fn sibling_threads(
  reader: &SlackReader,
  reference: &MessageRef,
  asked: &Value,
  top: &[Value],
  direct: bool,
  operator: &str,
) -> Result<BTreeSet<SlackTs>> {
  let mut roots = BTreeSet::new();
  let Some(asker) = message::user(asked) else {
    return Ok(roots);
  };
  for message in top {
    let ts = message::ts(message)?;
    if ts > reference.ts && message::user(message) == Some(asker) && has_thread(message)? {
      roots.insert(ts);
    }
  }
  if let Some(burst) = burst_read::read(reader, reference, reference.ts, direct, operator).await? {
    for (ts, message) in &burst.messages {
      if *ts < reference.ts && has_thread(message)? {
        roots.insert(*ts);
      }
    }
  }
  Ok(roots)
}

/// Whether a message is a top-level one with replies.
fn has_thread(message: &Value) -> Result<bool> {
  Ok(message::reply_root(message)?.is_none() && message::has_replies(message))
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

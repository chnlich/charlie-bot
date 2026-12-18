//! The operator's first answer to a burst: the earliest message from the operator after the burst's last message, within a
//! week, where the burst's place can hold one. A top-level burst's answer may stand at the top level or in the thread of
//! any of its top-level messages. A thread burst's answer stands in that thread. An AI reply is not an answer.

use anyhow::Result;
use serde_json::Value;

use super::burst_read::{Burst, BurstPlace};
use super::fixed_text;
use super::message;
use super::reader::SlackReader;
use super::ts::SlackTs;

/// How long after a burst's last message its operator's first answer is looked for, in seconds.
const ANSWER_WINDOW_SECS: i64 = 7 * 24 * 3600;

/// The operator's first answer to `burst`: its time and text. An automatic reply is not an answer.
pub async fn first_answer(
  slack: &SlackReader,
  operator: &str,
  burst: &Burst,
) -> Result<Option<(SlackTs, String)>> {
  let mut answers = Vec::new();
  for (ts, text) in operator_posts_after(slack, operator, burst).await? {
    if !fixed_text::is_ai_reply(&text) {
      answers.push((ts, text));
    }
  }
  Ok(answers.into_iter().min_by_key(|(ts, _)| *ts))
}

/// Every message of the operator that `burst` can hold an answer in, after its last message and within a week: its
/// time and text, automatic replies included. The order is the order of Slack's replies.
pub async fn operator_posts_after(
  slack: &SlackReader,
  operator: &str,
  burst: &Burst,
) -> Result<Vec<(SlackTs, String)>> {
  let after = burst.last.ts;
  let until = after.plus_secs(ANSWER_WINDOW_SECS);
  let mut replies: Vec<Value> = Vec::new();
  match burst.place {
    BurstPlace::TopLevel => {
      replies.extend(slack.history(&burst.channel, after, until).await?);
      for (root, message) in &burst.messages {
        if message::reply_root(message)?.is_none() {
          replies.extend(slack.thread(&burst.channel, *root).await?);
        }
      }
    }
    BurstPlace::Thread(root) => replies.extend(slack.thread(&burst.channel, root).await?),
  }
  let mut posts = Vec::new();
  for message in &replies {
    let ts = message::ts(message)?;
    if ts <= after || ts > until || message::user(message) != Some(operator) {
      continue;
    }
    posts.push((ts, message::text(message)?.to_string()));
  }
  Ok(posts)
}

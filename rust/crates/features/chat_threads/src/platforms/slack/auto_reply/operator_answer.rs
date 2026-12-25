//! The operator's answers to a burst, and the operator's posts in its place. An answer is the earliest message from the
//! operator after the burst's last message, within a week, where the burst's place can hold one: a top-level burst's
//! answer stands in the direct message or group direct message, at the top level of a channel only when it names the
//! asker, or in the thread of any of the burst's top-level messages; a thread burst's answer stands in that thread, and
//! in a direct message or group direct message at the top level too. An AI reply is not an answer. The automatic reply
//! also takes any emoji of the operator's on a message of the burst as an answer. The automatic reply finds its own
//! earlier post among every operator post in the place.

use anyhow::Result;
use serde_json::Value;

use super::burst_read::{Burst, BurstPlace};
use super::fixed_text;
use super::message;
use super::reader::SlackReader;
use super::ts::SlackTs;

/// How long after a burst's last message its operator's first answer is looked for, in seconds.
const ANSWER_WINDOW_SECS: i64 = 7 * 24 * 3600;

/// Whether the operator has put an emoji on any message of `burst`, as the burst was read.
pub fn reacted(operator: &str, burst: &Burst) -> Result<bool> {
  for (_, message) in &burst.messages {
    if message::has_reaction_of(message, operator)? {
      return Ok(true);
    }
  }
  Ok(false)
}

/// The operator's first answer to `burst`: its time and text. An automatic reply is not an answer. `read` is the newest
/// read of the burst, `burst` itself when there is no newer one: it shows the threads that began since `burst` was read.
/// `direct` says the burst's channel is a direct message or a group direct message.
pub async fn first_answer(
  slack: &SlackReader,
  operator: &str,
  burst: &Burst,
  read: &Burst,
  direct: bool,
) -> Result<Option<(SlackTs, String)>> {
  let mut answers = Vec::new();
  for (ts, text) in
    posts_after(slack, operator, burst, read, |post| names_asker(post, &burst.asker), direct)
      .await?
  {
    if !fixed_text::is_ai_reply(&text) {
      answers.push((ts, text));
    }
  }
  Ok(answers.into_iter().min_by_key(|(ts, _)| *ts))
}

/// The operator's posts that answer `burst`: its time and text, automatic replies included, in the order of Slack's
/// replies. `direct` says the burst's channel is a direct message or a group direct message.
pub async fn answers_after(
  slack: &SlackReader,
  operator: &str,
  burst: &Burst,
  direct: bool,
  is_own_interim: impl Fn(&Value) -> Result<bool>,
) -> Result<Vec<(SlackTs, String)>> {
  // The interim sentence at channel level has no mention to pair it with the asker.
  posts_after(
    slack,
    operator,
    burst,
    burst,
    |post| Ok(names_asker(post, &burst.asker)? || is_own_interim(post)?),
    direct,
  )
  .await
}

/// Every message of the operator in the place `burst` can hold an answer in, after its last message and within a week:
/// its time and text, automatic replies included, in the order of Slack's replies. A top-level post in a channel is
/// listed here whether or not it answers the burst; `answers_after` keeps only the ones that do. `direct` says the
/// burst's channel is a direct message or a group direct message.
pub async fn operator_posts_after(
  slack: &SlackReader,
  operator: &str,
  burst: &Burst,
  direct: bool,
) -> Result<Vec<(SlackTs, String)>> {
  posts_after(slack, operator, burst, burst, |_| Ok(true), direct).await
}

async fn posts_after(
  slack: &SlackReader,
  operator: &str,
  burst: &Burst,
  read: &Burst,
  include_channel_post: impl Fn(&Value) -> Result<bool>,
  direct: bool,
) -> Result<Vec<(SlackTs, String)>> {
  let after = burst.last.ts;
  let until = after.plus_secs(ANSWER_WINDOW_SECS);
  let mut replies: Vec<Value> = Vec::new();
  match burst.place {
    BurstPlace::TopLevel => {
      for reply in slack.history(&burst.channel, after, until).await? {
        if direct || include_channel_post(&reply)? {
          replies.push(reply);
        }
      }
      for (root, message) in &burst.messages {
        let threaded = message::has_replies(message)
          || read.messages.iter().any(|(ts, newer)| ts == root && message::has_replies(newer));
        if message::reply_root(message)?.is_none() && threaded {
          replies.extend(slack.thread(&burst.channel, *root).await?);
        }
      }
    }
    BurstPlace::Thread(root) => {
      replies.extend(slack.thread(&burst.channel, root).await?);
      // In a direct message the operator's top-level posts answer the thread's burst too.
      if direct {
        replies.extend(slack.history(&burst.channel, after, until).await?);
      }
    }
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

/// Whether a channel post names `asker` with a mention. A post to the channel at large answers no one burst.
fn names_asker(message: &Value, asker: &str) -> Result<bool> {
  Ok(message::text(message)?.contains(&format!("<@{asker}>")))
}

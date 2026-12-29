//! The answers to a burst in the operator's name, and the operator's posts in its place. An answer is the earliest such
//! message after the burst's last message, within a week, where the burst's place can hold one: a top-level burst's
//! answer stands in the direct message or group direct message, at the top level of a channel only when it names the
//! asker, or in the thread of any of the burst's top-level messages; a thread burst's answer stands in that thread, and
//! in a direct message or group direct message at the top level too. [`is_answer`] says which posts in those places
//! answer: the operator's own words, and an agent session's reply in the burst's own thread. The automatic reply also
//! takes any emoji of the operator's on a message of the burst as an answer. The automatic reply finds its own earlier
//! post among every operator post in the place.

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

/// Whether a post in the operator's name, standing where an answer can stand, answers a burst or its open row.
/// `in_own_thread` says the post stands in the burst's thread or, for a top-level burst, in the thread of one of its
/// messages. A post without an AI mark answers from any such place. An agent session's reply answers only from the
/// burst's own thread, since a top-level one may be about something else. The automatic reply's own post never answers.
pub fn is_answer(text: &str, in_own_thread: bool) -> bool {
  !fixed_text::is_ai_reply(text) || (in_own_thread && fixed_text::is_agent_reply(text))
}

/// The first answer to `burst`: its time and text. `count_agent_replies` false leaves agent sessions' replies out, so
/// the answer is the operator's own. `read` is the newest
/// read of the burst, `burst` itself when there is no newer one: it shows the threads that began since `burst` was read.
/// `direct` says the burst's channel is a direct message or a group direct message.
pub async fn first_answer(
  slack: &SlackReader,
  operator: &str,
  burst: &Burst,
  read: &Burst,
  direct: bool,
  count_agent_replies: bool,
) -> Result<Option<(SlackTs, String)>> {
  let mut answers = Vec::new();
  for post in
    posts_after(slack, operator, burst, read, |post| names_asker(post, &burst.asker), direct)
      .await?
  {
    if is_answer(&post.text, count_agent_replies && post.in_own_thread) {
      answers.push((post.ts, post.text));
    }
  }
  Ok(answers.into_iter().min_by_key(|(ts, _)| *ts))
}

/// Every message of the operator in the place `burst` can hold an answer in, after its last message and within a week:
/// its time and text, automatic replies included, in the order of Slack's replies. `include_channel_post` chooses among
/// the top-level posts of a channel, which are listed whether or not they answer the burst; every post of a thread or of
/// a direct message is listed. `direct` says the burst's channel is a direct message or a group direct message.
pub async fn operator_posts_after(
  slack: &SlackReader,
  operator: &str,
  burst: &Burst,
  direct: bool,
  include_channel_post: impl Fn(&Value) -> Result<bool>,
) -> Result<Vec<(SlackTs, String)>> {
  let posts = posts_after(slack, operator, burst, burst, include_channel_post, direct).await?;
  Ok(posts.into_iter().map(|post| (post.ts, post.text)).collect())
}

/// A message of the operator's in a place that can hold an answer to a burst.
struct OperatorPost {
  ts: SlackTs,
  text: String,
  /// It stands in the burst's thread or, for a top-level burst, in the thread of one of the burst's messages.
  in_own_thread: bool,
}

async fn posts_after(
  slack: &SlackReader,
  operator: &str,
  burst: &Burst,
  read: &Burst,
  include_channel_post: impl Fn(&Value) -> Result<bool>,
  direct: bool,
) -> Result<Vec<OperatorPost>> {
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
    let in_own_thread = match (message::reply_root(message)?, burst.place) {
      (None, _) => false,
      (Some(root), BurstPlace::Thread(thread)) => root == thread,
      (Some(root), BurstPlace::TopLevel) => burst.messages.iter().any(|(ts, _)| *ts == root),
    };
    posts.push(OperatorPost { ts, text: message::text(message)?.to_string(), in_own_thread });
  }
  Ok(posts)
}

/// Whether a channel post names `asker` with a mention. A post to the channel at large answers no one burst.
fn names_asker(message: &Value, asker: &str) -> Result<bool> {
  Ok(message::text(message)?.contains(&format!("<@{asker}>")))
}

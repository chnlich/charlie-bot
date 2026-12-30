//! The answers to a burst, and the operator's posts in its place. An answer is a message after the burst's last message,
//! within a week, where the burst's place can hold one: a top-level burst's answer stands in the direct message or group
//! direct message, at the top level of a channel only when it names the asker, or in the thread of any of the burst's
//! top-level messages; a thread burst's answer stands in that thread, and in a direct message or group direct message at
//! the top level too. Which posts in those places answer: the operator's own words and an agent session's reply in the
//! burst's own thread ([`is_answer`]), and the own bot's post in that thread. The automatic reply also takes any emoji
//! of the operator's on a message of the burst as an answer. The automatic reply finds its own earlier post among every
//! operator post in the place. The bot's posts are never the operator's.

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
  for message in burst.messages.values() {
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

/// The operator's own first answer to `burst`: agent sessions' replies and the bot's posts are left out. `read` and
/// `direct` are those of [`posts_after`].
pub async fn first_answer(
  slack: &SlackReader,
  operator: &str,
  burst: &Burst,
  read: &Burst,
  direct: bool,
) -> Result<Option<OperatorPost>> {
  let names_asker = |post: &Value| names_asker(post, &burst.asker);
  let posts = posts_after(slack, operator, None, burst, read, direct, names_asker).await?;
  let answers = posts.operator.into_iter().filter(|post| is_answer(&post.text, false));
  Ok(answers.min_by_key(|post| post.ts))
}

/// Whether a post after `burst` answers it: one of the operator's that [`is_answer`] takes, or one of `bot`'s in the
/// burst's own thread. `read` and `direct` are those of [`posts_after`].
pub async fn answered_by_post(
  slack: &SlackReader,
  operator: &str,
  bot: &str,
  burst: &Burst,
  read: &Burst,
  direct: bool,
) -> Result<bool> {
  let names_asker = |post: &Value| names_asker(post, &burst.asker);
  let posts = posts_after(slack, operator, Some(bot), burst, read, direct, names_asker).await?;
  Ok(
    posts.bot_answered
      || posts.operator.iter().any(|post| is_answer(&post.text, post.in_own_thread)),
  )
}

/// What the place of a burst holds after its last message.
pub struct PostsAfter {
  /// The operator's messages, in the order of Slack's replies.
  pub operator: Vec<OperatorPost>,
  /// The own bot posted in the burst's own thread.
  pub bot_answered: bool,
}

/// A message of the operator's in a place that can hold an answer to a burst.
pub struct OperatorPost {
  pub ts: SlackTs,
  pub text: String,
  /// It stands in the burst's thread or, for a top-level burst, in the thread of one of the burst's messages.
  in_own_thread: bool,
}

/// Every message of the operator in the place `burst` can hold an answer in, after its last message and within a week,
/// automatic replies included, and whether `bot`, when named, answered there. `read` is the newest read of the burst,
/// `burst` itself when there is no newer one: it shows the threads that began since `burst` was read.
/// `include_channel_post` chooses among the top-level posts of a channel, which are listed whether or not they answer
/// the burst; every post of a thread or of a direct message is listed. `direct` says the burst's channel is a direct
/// message or a group direct message.
pub async fn posts_after(
  slack: &SlackReader,
  operator: &str,
  bot: Option<&str>,
  burst: &Burst,
  read: &Burst,
  direct: bool,
  include_channel_post: impl Fn(&Value) -> Result<bool>,
) -> Result<PostsAfter> {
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
          || read.messages.get(root).is_some_and(message::has_replies);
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
  let mut posts = PostsAfter { operator: Vec::new(), bot_answered: false };
  for message in &replies {
    let ts = message::ts(message)?;
    if ts <= after || ts > until {
      continue;
    }
    let user = message::user(message);
    let from_operator = user == Some(operator);
    let from_bot = bot.is_some() && user == bot;
    if !from_operator && !from_bot {
      continue;
    }
    let in_own_thread = match (message::reply_root(message)?, burst.place) {
      (None, _) => false,
      (Some(root), BurstPlace::Thread(thread)) => root == thread,
      (Some(root), BurstPlace::TopLevel) => burst.messages.contains_key(&root),
    };
    if from_operator {
      let text = message::text(message)?.to_string();
      posts.operator.push(OperatorPost { ts, text, in_own_thread });
    } else {
      posts.bot_answered |= in_own_thread;
    }
  }
  Ok(posts)
}

/// Whether a channel post names `asker` with a mention. A post to the channel at large answers no one burst.
fn names_asker(message: &Value, asker: &str) -> Result<bool> {
  Ok(message::text(message)?.contains(&format!("<@{asker}>")))
}

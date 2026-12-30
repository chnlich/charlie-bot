//! The burst a message belongs to, read from Slack as it stood at an as-of time. The backfill finds the burst of each
//! trigger, and the pipeline reads the burst again from its last message. Both go through `read`, so the text a record
//! holds is the text the classifier and the writer got.

use std::collections::BTreeMap;
use std::ops::RangeInclusive;

use anyhow::{Context, Result, bail};
use serde_json::Value;

use super::burst::{MAX_TRACE_WINDOW_SECS, MessageGone, TRACE_WINDOW_SECS, WAIT_SECS, run_of};
use super::message::{self, MessageRef};
use super::reader::SlackReader;
use super::ts::SlackTs;

/// Messages of one channel by their time, in time order.
pub type Messages = BTreeMap<SlackTs, Value>;

/// Where a burst is: the channel's top level, or the thread of one parent message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BurstPlace {
  TopLevel,
  Thread(SlackTs),
}

/// One asker's burst, with the conversation it was read in.
pub struct Burst {
  pub channel: String,
  pub asker: String,
  pub place: BurstPlace,
  /// The asker's messages of the burst.
  pub messages: Messages,
  /// The conversation the burst was read in, no later than the as-of time: the place's messages and the threads of the
  /// burst's own top-level messages; a thread burst of a direct message adds the top level.
  pub context: Messages,
  /// The burst's last message. The pipeline reads a burst from this reference.
  pub last: MessageRef,
}

impl Burst {
  fn new(
    channel: &str,
    asker: &str,
    place: BurstPlace,
    messages: Messages,
    context: Messages,
  ) -> Result<Burst> {
    let (ts, message) = messages.last_key_value().context("a burst holds no message")?;
    let last = MessageRef {
      channel: channel.to_string(),
      ts: *ts,
      thread_ts: message::reply_root(message)?,
    };
    Ok(Burst {
      channel: channel.to_string(),
      asker: asker.to_string(),
      place,
      messages,
      context,
      last,
    })
  }

  /// The texts of the burst's messages, one per line.
  pub fn text(&self) -> Result<String> {
    let texts = self.messages.values().map(message::text).collect::<Result<Vec<_>>>()?;
    Ok(texts.join("\n"))
  }
}

/// The burst that holds `reference` as it stood at `as_of`, or None when the reference is a bot's post.
///
/// A top-level message's burst is the asker's top-level messages and their replies in the threads of the burst's own
/// top-level messages. A thread reply belongs to its root's burst when that burst holds it; otherwise its burst is the
/// asker's replies in that thread. Every read is bounded by `as_of` and by the trace span before the anchor: the
/// reference for a top-level message, and the thread's parent for a reply, since the parent's burst can reach back to it.
///
/// The span starts at `TRACE_WINDOW_SECS` and widens by that much while the burst reaches the start of its window: its
/// first message lies within the wait of the start, so a message before the window could still belong to it. A burst that
/// still reaches the start at `MAX_TRACE_WINDOW_SECS` is an error. `direct` says the channel is a direct message or a
/// group direct message: a thread burst there also reads the top level of the same window into its context.
pub async fn read(
  slack: &SlackReader,
  reference: &MessageRef,
  as_of: SlackTs,
  direct: bool,
  operator: &str,
) -> Result<Option<Burst>> {
  if reference.ts > as_of {
    bail!("message {} is after its as-of time {as_of}", reference.ts);
  }
  let mut span = TRACE_WINDOW_SECS;
  loop {
    let start = reference.thread_ts.unwrap_or(reference.ts).minus_secs(span);
    let burst = read_within(slack, reference, &(start..=as_of), direct, operator).await?;
    let first = burst.as_ref().and_then(|burst| burst.messages.keys().next().copied());
    match first.filter(|first| first.within_secs_after(start, WAIT_SECS)) {
      None => return Ok(burst),
      Some(first) if span == MAX_TRACE_WINDOW_SECS => {
        bail!("the burst at {first} starts at the edge of its read window")
      }
      Some(_) => span += TRACE_WINDOW_SECS,
    }
  }
}

async fn read_within(
  slack: &SlackReader,
  reference: &MessageRef,
  window: &RangeInclusive<SlackTs>,
  direct: bool,
  operator: &str,
) -> Result<Option<Burst>> {
  let channel = reference.channel.as_str();
  let Some(root) = reference.thread_ts else {
    let top = top_level(slack, channel, window).await?;
    let Some(asker) = asker_of(find(&top, reference.ts)?, operator)? else { return Ok(None) };
    return top_level_burst(slack, channel, asker, reference.ts, &top, window, operator)
      .await?
      .context("the top-level message is not in its own top-level burst")
      .map(Some);
  };
  let full = keyed(slack.thread(channel, root).await?)?;
  let Some(asker) = asker_of(find(&full, reference.ts)?, operator)? else { return Ok(None) };
  let root_is_askers = is_asker_post(find(&full, root)?, asker, operator);
  // A thread burst of a direct message reads the top level of the same window into its context; a channel's burst keeps
  // the thread alone.
  let mut context = Messages::new();
  if root_is_askers || direct {
    let top = top_level(slack, channel, window).await?;
    if root_is_askers
      && let Some(burst) =
        top_level_burst(slack, channel, asker, reference.ts, &top, window, operator).await?
    {
      return Ok(Some(burst));
    }
    if direct {
      context = top;
    }
  }
  let thread = within(&full, window);
  // The thread's parent is not a reply, so it is in the context and not in the burst.
  let replies = asker_posts(thread.iter().filter(|(ts, _)| **ts != root), asker, operator);
  let messages = run_around(replies, reference.ts)
    .context("the reference is not among its asker's replies in the thread")?;
  context.extend(thread);
  Burst::new(channel, asker, BurstPlace::Thread(root), messages, context).map(Some)
}

/// The burst of `reference` with its last message settled: no message of the burst can still arrive after the as-of time
/// used. The first read is at `first_as_of`; a burst that ends within the wait of that time is read again with the as-of
/// time moved to its last message plus the wait, until the last message is settled. A burst that moves on is read again
/// from the same reference, so its record holds the messages it has at the settled as-of time.
pub async fn read_settled(
  slack: &SlackReader,
  reference: &MessageRef,
  first_as_of: SlackTs,
  direct: bool,
  operator: &str,
) -> Result<Option<Burst>> {
  let mut as_of = first_as_of;
  loop {
    match read(slack, reference, as_of, direct, operator).await? {
      Some(burst) if as_of.within_secs_after(burst.last.ts, WAIT_SECS) => {
        as_of = burst.last.ts.plus_secs(WAIT_SECS);
      }
      settled => return Ok(settled),
    }
  }
}

/// The top-level burst that holds `anchor`, or None when `anchor` is not in it.
///
/// The burst is the largest set of the asker's top-level posts that holds `anchor` and is its own run: each post is in
/// the run through `anchor`, and a reply joins only through the thread of a post in the set. The search starts from
/// every post in the window and drops the posts that the run through `anchor` does not hold. The set it ends at is the
/// same for every message of the burst, so a burst read from any of its messages is one burst.
async fn top_level_burst(
  slack: &SlackReader,
  channel: &str,
  asker: &str,
  anchor: SlackTs,
  top: &Messages,
  window: &RangeInclusive<SlackTs>,
  operator: &str,
) -> Result<Option<Burst>> {
  // Each post in the set, with its thread.
  let mut threads: BTreeMap<SlackTs, Messages> = BTreeMap::new();
  for (root, post) in asker_posts(top, asker, operator) {
    let mut thread = Messages::new();
    if message::has_replies(&post) {
      thread = within(&keyed(slack.thread(channel, root).await?)?, window);
    }
    thread.insert(root, post);
    threads.insert(root, thread);
  }
  loop {
    let posts = asker_posts(threads.values().flatten(), asker, operator);
    let Some(messages) = run_around(posts, anchor) else { return Ok(None) };
    let before = threads.len();
    threads.retain(|root, _| messages.contains_key(root));
    if threads.len() == before {
      let mut context = top.clone();
      context.extend(threads.into_values().flatten());
      return Burst::new(channel, asker, BurstPlace::TopLevel, messages, context).map(Some);
    }
  }
}

/// The messages of `posts` in the burst that holds the one at `ts`, or None when `posts` does not hold it.
fn run_around(mut posts: Messages, ts: SlackTs) -> Option<Messages> {
  let times: Vec<SlackTs> = posts.keys().copied().collect();
  let run = run_of(&times, ts)?;
  posts.retain(|ts, _| run.contains(ts));
  Some(posts)
}

/// The channel's top-level messages in the window. A broadcast reply that Slack also lists at the top level is left out:
/// a reply belongs to its root's thread.
async fn top_level(
  slack: &SlackReader,
  channel: &str,
  window: &RangeInclusive<SlackTs>,
) -> Result<Messages> {
  let mut top = Messages::new();
  for (ts, message) in keyed(slack.history(channel, *window.start(), *window.end()).await?)? {
    if message::reply_root(&message)?.is_none() {
      top.insert(ts, message);
    }
  }
  Ok(top)
}

/// The messages inside the window. A thread's parent is included when it is inside the window.
fn within(messages: &Messages, window: &RangeInclusive<SlackTs>) -> Messages {
  let inside = messages.iter().filter(|(ts, _)| window.contains(ts));
  inside.map(|(ts, message)| (*ts, message.clone())).collect()
}

/// `messages` by their time. A message that two pages of a read repeat is one message.
fn keyed(messages: Vec<Value>) -> Result<Messages> {
  messages.into_iter().map(|message| Ok((message::ts(&message)?, message))).collect()
}

/// The message sent at `ts` among `messages`. A message the read does not hold is `MessageGone`, never a default.
fn find(messages: &Messages, ts: SlackTs) -> Result<&Value> {
  messages.get(&ts).ok_or_else(|| MessageGone { ts }.into())
}

/// Who sent `message`, or None for a bot's post.
fn asker_of<'a>(message: &'a Value, operator: &str) -> Result<Option<&'a str>> {
  if message::is_bot(message, &[operator]) {
    return Ok(None);
  }
  message::user(message).context("the message names no user").map(Some)
}

/// The messages that the asker sent: from the asker and not from a bot.
fn asker_posts<'a>(
  messages: impl IntoIterator<Item = (&'a SlackTs, &'a Value)>,
  asker: &str,
  operator: &str,
) -> Messages {
  let own = messages.into_iter().filter(|(_, message)| is_asker_post(message, asker, operator));
  own.map(|(ts, message)| (*ts, message.clone())).collect()
}

fn is_asker_post(message: &Value, asker: &str, operator: &str) -> bool {
  message::user(message) == Some(asker) && !message::is_bot(message, &[operator])
}

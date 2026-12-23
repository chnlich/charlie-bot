//! The burst a message belongs to, read from Slack as it stood at an as-of time. The backfill finds the burst of each
//! trigger, and the pipeline reads the burst again from its last message. Both go through `read`, so the text a record
//! holds is the text the classifier and the writer got.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, bail};
use serde_json::Value;

use super::burst::{
  MAX_TRACE_WINDOW_SECS, MessageGone, ReachesWindowStart, TRACE_WINDOW_SECS, WAIT_SECS, burst_end,
  burst_start, check_window_start,
};
use super::message::{self, MessageRef};
use super::reader::SlackReader;
use super::ts::SlackTs;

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
  /// The asker's messages of the burst, in time order.
  pub messages: Vec<(SlackTs, Value)>,
  /// The conversation the burst was read in, in time order and no later than the as-of time: the place's messages and
  /// the threads of the burst's own top-level messages; a thread burst of a direct message adds the top level.
  pub context: Vec<(SlackTs, Value)>,
  /// The burst's last message. The pipeline reads a burst from this reference.
  pub last: MessageRef,
}

impl Burst {
  fn new(
    channel: &str,
    asker: &str,
    place: BurstPlace,
    messages: Vec<(SlackTs, Value)>,
    context: Vec<(SlackTs, Value)>,
  ) -> Result<Burst> {
    let (ts, message) = messages.last().context("a burst holds no message")?;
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

  /// Whether the burst holds the asker's message at `ts`.
  pub fn holds(&self, ts: SlackTs) -> bool {
    self.messages.iter().any(|(held, _)| *held == ts)
  }

  /// The texts of the burst's messages, one per line.
  pub fn text(&self) -> Result<String> {
    let texts = self
      .messages
      .iter()
      .map(|(_, message)| message::text(message))
      .collect::<Result<Vec<_>>>()?;
    Ok(texts.join("\n"))
  }
}

/// The span a read covers: the trace span before its anchor, up to the as-of time.
#[derive(Clone, Copy)]
struct Window {
  start: SlackTs,
  end: SlackTs,
}

impl Window {
  fn trace(anchor: SlackTs, end: SlackTs, span: i64) -> Window {
    Window { start: anchor.minus_secs(span), end }
  }
}

/// The burst that holds `reference` as it stood at `as_of`, or None when the reference is a bot's post.
///
/// A top-level message's burst is the asker's top-level messages and their replies in the threads of the burst's own
/// top-level messages. A thread reply belongs to its root's burst when that burst holds it; otherwise its burst is the
/// asker's replies in that thread. Every read is bounded by `as_of` and by the trace span before the anchor: the
/// reference for a top-level message, and the thread's parent for a reply, since the parent's burst can reach back to it.
///
/// The span starts at `TRACE_WINDOW_SECS` and widens by that much while the burst reaches the start of its window, up to
/// `MAX_TRACE_WINDOW_SECS`. A burst that still reaches the start at the widest span is an error. `direct` says the
/// channel is a direct message or a group direct message: a thread burst there also reads the top level of the same
/// window into its context.
pub async fn read(
  slack: &SlackReader,
  reference: &MessageRef,
  as_of: SlackTs,
  direct: bool,
) -> Result<Option<Burst>> {
  if reference.ts > as_of {
    bail!("message {} is after its as-of time {as_of}", reference.ts);
  }
  let mut span = TRACE_WINDOW_SECS;
  loop {
    match read_within(slack, reference, as_of, span, direct).await {
      Err(error) if error.is::<ReachesWindowStart>() && span < MAX_TRACE_WINDOW_SECS => {
        span = (span + TRACE_WINDOW_SECS).min(MAX_TRACE_WINDOW_SECS);
      }
      result => return result,
    }
  }
}

async fn read_within(
  slack: &SlackReader,
  reference: &MessageRef,
  as_of: SlackTs,
  span: i64,
  direct: bool,
) -> Result<Option<Burst>> {
  let channel = reference.channel.as_str();
  match reference.thread_ts {
    None => {
      let window = Window::trace(reference.ts, as_of, span);
      let top = top_level(slack, channel, window).await?;
      let trigger = find(&top, reference.ts)?;
      if message::is_bot(trigger) {
        return Ok(None);
      }
      let asker = asker_of(trigger)?;
      top_level_burst(slack, channel, asker, reference.ts, &top, window)
        .await?
        .context("the top-level message is not in its own top-level burst")
        .map(Some)
    }
    Some(root) => {
      let window = Window::trace(root, as_of, span);
      let full = keyed(slack.thread(channel, root).await?)?;
      let thread = within(&full, window);
      let trigger = find(&thread, reference.ts)?;
      if message::is_bot(trigger) {
        return Ok(None);
      }
      let asker = asker_of(trigger)?;
      let mut top = None;
      if is_asker_post(find(&full, root)?, asker) {
        let fetched = top_level(slack, channel, window).await?;
        if let Some(burst) =
          top_level_burst(slack, channel, asker, reference.ts, &fetched, window).await?
        {
          return Ok(Some(burst));
        }
        top = Some(fetched);
      }
      // A thread burst of a direct message reads the top level of the same window into its context; a channel's
      // burst keeps the thread alone. A top level read for the burst check above is reused.
      if direct && top.is_none() {
        top = Some(top_level(slack, channel, window).await?);
      }
      let top = if direct { top } else { None };
      thread_burst(channel, asker, root, &thread, top.as_deref(), reference.ts, window).map(Some)
    }
  }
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
) -> Result<Option<Burst>> {
  let mut as_of = first_as_of;
  loop {
    let Some(burst) = read(slack, reference, as_of, direct).await? else {
      return Ok(None);
    };
    if !as_of.within_secs_after(burst.last.ts, WAIT_SECS) {
      return Ok(Some(burst));
    }
    as_of = burst.last.ts.plus_secs(WAIT_SECS);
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
  top: &[(SlackTs, Value)],
  window: Window,
) -> Result<Option<Burst>> {
  let posts: BTreeMap<SlackTs, Value> = top
    .iter()
    .filter(|(_, message)| is_asker_post(message, asker))
    .map(|(ts, message)| (*ts, message.clone()))
    .collect();
  let mut threads: BTreeMap<SlackTs, Vec<(SlackTs, Value)>> = BTreeMap::new();
  for (root, message) in &posts {
    let replies = if message::has_replies(message) {
      thread(slack, channel, *root, window).await?
    } else {
      Vec::new()
    };
    threads.insert(*root, replies);
  }
  let mut members: BTreeSet<SlackTs> = posts.keys().copied().collect();
  loop {
    let mut items: BTreeMap<SlackTs, Value> = BTreeMap::new();
    for root in &members {
      items.insert(*root, posts[root].clone());
      for (ts, message) in &threads[root] {
        if ts != root && is_asker_post(message, asker) {
          items.insert(*ts, message.clone());
        }
      }
    }
    let times: Vec<SlackTs> = items.keys().copied().collect();
    let Some(hit) = times.iter().position(|ts| *ts == anchor) else {
      return Ok(None);
    };
    let start = burst_start(&times, hit);
    let end = burst_end(&times, hit);
    let next: BTreeSet<SlackTs> =
      times[start..=end].iter().copied().filter(|ts| members.contains(ts)).collect();
    if next != members {
      members = next;
      continue;
    }
    check_window_start(&times, start, window.start)?;
    let (first, last) = (times[start], times[end]);
    let run: Vec<(SlackTs, Value)> =
      items.into_iter().filter(|(ts, _)| first <= *ts && *ts <= last).collect();
    let mut context: BTreeMap<SlackTs, Value> = top.iter().cloned().collect();
    for root in &members {
      for (ts, message) in &threads[root] {
        context.insert(*ts, message.clone());
      }
    }
    let burst =
      Burst::new(channel, asker, BurstPlace::TopLevel, run, context.into_iter().collect())?;
    return Ok(Some(burst));
  }
}

/// The burst of a thread reply whose root does not start a burst that holds it: the asker's replies in that thread, in
/// the run that holds `reference_ts`. The thread's parent is not a reply and is left out. `top` is the conversation's
/// top level, which a direct message's burst also reads as context, each message once in time order; a channel's
/// burst gets the thread alone.
fn thread_burst(
  channel: &str,
  asker: &str,
  root: SlackTs,
  thread: &[(SlackTs, Value)],
  top: Option<&[(SlackTs, Value)]>,
  reference_ts: SlackTs,
  window: Window,
) -> Result<Burst> {
  let replies: BTreeMap<SlackTs, Value> = thread
    .iter()
    .filter(|(ts, message)| *ts != root && is_asker_post(message, asker))
    .map(|(ts, message)| (*ts, message.clone()))
    .collect();
  let times: Vec<SlackTs> = replies.keys().copied().collect();
  let hit = times
    .iter()
    .position(|ts| *ts == reference_ts)
    .context("the reference is not among its asker's replies in the thread")?;
  let start = burst_start(&times, hit);
  let end = burst_end(&times, hit);
  check_window_start(&times, start, window.start)?;
  let (first, last) = (times[start], times[end]);
  let run: Vec<(SlackTs, Value)> =
    replies.into_iter().filter(|(ts, _)| first <= *ts && *ts <= last).collect();
  let context = match top {
    Some(top) => {
      let mut merged = BTreeMap::new();
      for (ts, message) in top.iter().chain(thread.iter()) {
        merged.insert(*ts, message.clone());
      }
      merged.into_iter().collect()
    }
    None => thread.to_vec(),
  };
  Burst::new(channel, asker, BurstPlace::Thread(root), run, context)
}

/// The channel's top-level messages in the window, in time order. A broadcast reply that Slack also lists at the top
/// level is left out: a reply belongs to its root's thread.
async fn top_level(
  slack: &SlackReader,
  channel: &str,
  window: Window,
) -> Result<Vec<(SlackTs, Value)>> {
  let mut top = Vec::new();
  for (ts, message) in keyed(slack.history(channel, window.start, window.end).await?)? {
    if message::reply_root(&message)?.is_none() {
      top.push((ts, message));
    }
  }
  Ok(top)
}

/// The messages of a thread inside the window, in time order. The parent is included when it is inside the window.
async fn thread(
  slack: &SlackReader,
  channel: &str,
  root: SlackTs,
  window: Window,
) -> Result<Vec<(SlackTs, Value)>> {
  Ok(within(&keyed(slack.thread(channel, root).await?)?, window))
}

/// The messages inside the window, in the order they came.
fn within(messages: &[(SlackTs, Value)], window: Window) -> Vec<(SlackTs, Value)> {
  messages.iter().filter(|(ts, _)| window.start <= *ts && *ts <= window.end).cloned().collect()
}

fn keyed(messages: Vec<Value>) -> Result<Vec<(SlackTs, Value)>> {
  let mut keyed = messages
    .into_iter()
    .map(|message| -> Result<(SlackTs, Value)> { Ok((message::ts(&message)?, message)) })
    .collect::<Result<Vec<_>>>()?;
  keyed.sort_by_key(|(ts, _)| *ts);
  Ok(keyed)
}

/// The message sent at `ts` among `messages`. A message the read does not hold is `MessageGone`, never a default.
fn find(messages: &[(SlackTs, Value)], ts: SlackTs) -> Result<&Value> {
  messages
    .iter()
    .find(|(held, _)| *held == ts)
    .map(|(_, message)| message)
    .ok_or_else(|| anyhow::Error::new(MessageGone { ts }))
}

fn asker_of(message: &Value) -> Result<&str> {
  message::user(message).context("the message names no user")
}

/// A message the asker sent: from the asker and not from a bot.
fn is_asker_post(message: &Value, asker: &str) -> bool {
  message::user(message) == Some(asker) && !message::is_bot(message)
}

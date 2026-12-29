//! Mark open rows whose last covered message is up to a week old when an answer is posted in the operator's name
//! (`operator_answer::is_answer`) or the operator reacts to a covered message.
//! After the search answers are marked, each run takes one turn from the session's in-memory queue.
//! A turn reads one paged history or thread. With no open rows there is no conversation read.
//! A restart begins a fresh round.

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};

use anyhow::Result;
use charliebot_core::auto_reply_row::RowReason;
use serde_json::Value;

use super::super::message;
use super::super::operator_answer;
use super::super::ts::SlackTs;
use super::context::Run;
use super::guard;
use super::log::{self, Key, Log, Outcome, Record};
use super::place;
use super::posts;

/// A row is looked at for this many seconds after its last covered message. A thread row's record time is its thread's
/// root, which can be older by any amount.
const SEEN_WITHIN_SECS: i64 = 7 * 24 * 3600;

/// Marks each open row that has an answer, and returns one news line per mark written.
pub async fn run(run: &Run<'_>) -> Result<Vec<String>> {
  let log = log::read(run.features, run.session)?;
  let open = open_records(&log, run.now);
  if open.is_empty() {
    return Ok(Vec::new());
  }
  let posts = posts::operator_posts(run).await?;
  let mut news = Vec::new();
  for record in open {
    if may_be_answered(posts, record)? {
      mark(run, record, &mut news).await?;
    }
  }
  // The rows the search did not close: one of them, in rotation, has its covered messages read for an emoji of the
  // operator's.
  let log = log::read(run.features, run.session)?;
  let open = open_records(&log, run.now);
  let Some((record, root)) = turn(run.session, &open) else {
    return Ok(news);
  };
  match reacted(run, record, root).await {
    Ok(true) => mark(run, record, &mut news).await?,
    Ok(false) => {}
    Err(error) => {
      tracing::warn!(
        event = "slack_auto_reply_reaction_read_failed",
        channel = %record.channel,
        error = %format!("{error:#}"),
        "the emoji check's read failed; the row stays open"
      );
    }
  }
  Ok(news)
}

/// The open rows the pass still looks at, in the log's order.
fn open_records(log: &Log, now: SlackTs) -> Vec<&Record> {
  log
    .records()
    .filter(|record| {
      is_open(log, record)
        && !log.is_seen(&record.key())
        && now.secs_since(record.last()) <= SEEN_WITHIN_SECS
    })
    .collect()
}

/// Writes a row's seen mark and its news line, unless another run marked the row first.
async fn mark(run: &Run<'_>, record: &Record, news: &mut Vec<String>) -> Result<()> {
  let key: Key = record.key();
  let Some(_claim) = guard::claim(run.session, &key.0, key.1) else {
    return Ok(());
  };
  // A run that held the claim before this one may have marked the row since the snapshot was read.
  if log::read(run.features, run.session)?.is_seen(&key) {
    return Ok(());
  }
  log::write_seen(run.features, run.session, &key).await?;
  news.push(format!("{} {}: seen", record.channel, record.ts));
  Ok(())
}

type Turns = VecDeque<(Key, Option<SlackTs>)>;

fn queues() -> &'static Mutex<HashMap<String, Turns>> {
  static QUEUES: OnceLock<Mutex<HashMap<String, Turns>>> = OnceLock::new();
  QUEUES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Each round takes a snapshot so new arrivals cannot displace a waiting row. Pop before
/// the read so a refused read or deleted message consumes its turn even on irregular runs.
fn turn<'r>(session: &str, open: &[&'r Record]) -> Option<(&'r Record, Option<SlackTs>)> {
  let mut queues = queues().lock().expect("the turn queue is not poisoned");
  let mut turns = queues.remove(session).unwrap_or_default();
  while let Some((key, root)) = turns.pop_front() {
    if let Some(record) = open.iter().find(|record| record.key() == key) {
      if !turns.is_empty() {
        queues.insert(session.to_owned(), turns);
      }
      return Some((record, root));
    }
  }
  let (first, rest) = open.split_first()?;
  let read = |record: &Record| is_thread_row(record).then_some(record.ts);
  if !rest.is_empty() {
    queues.insert(session.to_owned(), rest.iter().map(|r| (r.key(), read(r))).collect());
  }
  Some((first, read(first)))
}

async fn reacted(run: &Run<'_>, record: &Record, root: Option<SlackTs>) -> Result<bool> {
  let operator = run.pipeline.operator_id();
  let messages = if let Some(root) = root {
    run.pipeline.slack().thread(&record.channel, root).await?
  } else {
    let oldest = *record.covered.iter().min().expect("a record covers at least one message");
    run.pipeline.slack().history(&record.channel, oldest, record.last()).await?
  };
  let mut parents = Vec::new();
  let mut found = 0;
  for message in &messages {
    let ts = message::ts(message)?;
    if !record.covered.contains(&ts) {
      continue;
    }
    if message::has_reaction_of(message, operator)? {
      return Ok(true);
    }
    found += 1;
    if message::has_replies(message) {
      parents.push(ts);
    }
  }
  // History omits replies. A missing covered message may belong to any covered parent.
  // Give those threads their own turns at the end of this round.
  if root.is_none() && found < record.covered.len() && !parents.is_empty() {
    let mut queues = queues().lock().expect("the turn queue is not poisoned");
    let turns = queues.entry(run.session.to_owned()).or_default();
    turns.extend(parents.into_iter().map(|ts| (record.key(), Some(ts))));
  }
  Ok(false)
}

/// Whether a row waits for the operator: a row for the operator, a sensitive, external or undecided row, or a draft not
/// yet sent or withdrawn.
fn is_open(log: &Log, record: &Record) -> bool {
  match &record.outcome {
    Outcome::Draft { draft_id, needs_operator, .. } => {
      *needs_operator || !(log.is_sent(draft_id) || log.is_withdrawn(draft_id))
    }
    Outcome::Skipped { reason } => {
      matches!(
        RowReason::from_stored(reason),
        Some(RowReason::Sensitive | RowReason::External | RowReason::Undecided)
      )
    }
  }
}

/// Whether the record is a thread row's: its record time is the thread's root, which the burst's covered messages do
/// not hold.
fn is_thread_row(record: &Record) -> bool {
  !record.covered.contains(&record.ts)
}

/// Whether one of the operator's posts answers the row: a post in the row's channel, later than the row's last covered
/// message, that stands where the send check looks for an answer and that `operator_answer::is_answer` takes. A
/// top-level row is answered at the top level of the conversation or in a thread that one of the burst's own messages
/// began; a post in any other thread is no answer. A thread row's record `ts` is the thread's root, which the burst does
/// not cover; a post in that thread answers it, and so does a top-level post of a direct message or group direct
/// message. The later asker messages do not reopen a row.
fn may_be_answered(posts: &[Value], record: &Record) -> Result<bool> {
  let thread_row = is_thread_row(record);
  let direct = place::direct(record.place);
  for post in posts {
    if post.pointer("/channel/id").and_then(Value::as_str) != Some(record.channel.as_str())
      || message::ts(post)? <= record.last()
    {
      continue;
    }
    let root = message::search_reference(&record.channel, post)?.thread_ts;
    let (in_place, in_own_thread) = match root {
      None => (!thread_row || direct, false),
      Some(root) => {
        let own = if thread_row { root == record.ts } else { record.covered.contains(&root) };
        (own, own)
      }
    };
    if in_place && operator_answer::is_answer(message::text(post)?, in_own_thread) {
      return Ok(true);
    }
  }
  Ok(false)
}

//! Each run marks the open rows the operator has answered in Slack: a row that waits for the operator, a sensitive or
//! external row, or a draft that was not sent. A row older than a week is no longer looked at. The operator's posts of
//! the run's search (`posts`) mark a row, so a row costs no read of its conversation.

use anyhow::Result;
use charliebot_core::auto_reply_row::RowReason;
use serde_json::Value;

use super::super::message;
use super::context::Run;
use super::guard;
use super::log::{self, Key, Log, Outcome, Record};
use super::place;
use super::posts;

/// A row is looked at for this many seconds after its record time.
const SEEN_WITHIN_SECS: i64 = 7 * 24 * 3600;

/// Marks each open row the operator has answered, and returns one news line per mark written.
pub async fn run(run: &Run<'_>) -> Result<Vec<String>> {
  let log = log::read(run.features, run.session)?;
  let open: Vec<&Record> = log
    .records()
    .filter(|record| {
      is_open(&log, record)
        && !log.is_seen(&record.key())
        && run.now.secs_since(record.ts) <= SEEN_WITHIN_SECS
    })
    .collect();
  if open.is_empty() {
    return Ok(Vec::new());
  }
  let posts = posts::operator_posts(run).await?;
  let mut news = Vec::new();
  for record in open {
    if !may_be_answered(posts, record)? {
      continue;
    }
    let key: Key = record.key();
    let Some(_claim) = guard::claim(run.session, &key.0, key.1) else {
      continue;
    };
    // A run that held the claim before this one may have marked the row since the snapshot was read.
    if log::read(run.features, run.session)?.is_seen(&key) {
      continue;
    }
    log::write_seen(run.features, run.session, &key).await?;
    news.push(format!("{} {}: seen", record.channel, record.ts));
  }
  Ok(news)
}

/// Whether a row waits for the operator: a row for the operator, a sensitive, external or undecided row, or a draft not
/// yet sent.
fn is_open(log: &Log, record: &Record) -> bool {
  match &record.outcome {
    Outcome::Draft { draft_id, needs_operator, .. } => *needs_operator || !log.is_sent(draft_id),
    Outcome::Skipped { reason } => {
      matches!(
        RowReason::from_stored(reason),
        Some(RowReason::Sensitive | RowReason::External | RowReason::Undecided)
      )
    }
  }
}

/// Whether one of the operator's posts answers the row: a post in the row's channel, later than the row's last covered
/// message, that is not an AI reply, and that stands where the send check looks for an answer. A top-level row is
/// answered at the top level of the conversation or in a thread that one of the burst's own messages began; a post in
/// any other thread is no answer. A thread row's record `ts` is the thread's root, which the burst does not cover; a
/// post in that thread answers it, and so does a top-level post of a direct message or group direct message. The later
/// asker messages do not reopen a row.
fn may_be_answered(posts: &[Value], record: &Record) -> Result<bool> {
  let thread_row = !record.covered.contains(&record.ts);
  let direct = place::direct(record.place);
  for post in posts {
    if post.pointer("/channel/id").and_then(Value::as_str) != Some(record.channel.as_str())
      || message::ts(post)? <= record.last()
      || is_ai(post)?
    {
      continue;
    }
    let root = message::search_reference(&record.channel, post)?.thread_ts;
    let answers = match root {
      None => !thread_row || direct,
      Some(root) if thread_row => root == record.ts,
      Some(root) => record.covered.contains(&root),
    };
    if answers {
      return Ok(true);
    }
  }
  Ok(false)
}

fn is_ai(message: &Value) -> Result<bool> {
  Ok(super::super::fixed_text::is_ai_reply(message::text(message)?))
}

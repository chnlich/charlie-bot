//! The leaf helpers that the send of a reply (`reply_send`) and the rest of the entry layer both use: the text split
//! into posts, the summon lookups in a session's log, the ack removal and the logged background task it runs as.

use std::fmt::Display;
use std::future::Future;
use std::sync::{Arc, LazyLock};

use charliebot_core::event_types;
use charliebot_core::str_methods;
use regex::Regex;
use serde_json::Value;
use tokio::task::JoinHandle;

use crate::posted_text;
use crate::thread_base::{ThreadAdapter, ThreadPlatform};
use crate::thread_event::ThreadEventData;

static PARAGRAPH_SEPARATOR_RE: LazyLock<Regex> =
  LazyLock::new(|| Regex::new(r"\n{2,}").expect("valid pattern"));

/// Split `text` into chunks of at most `limit` characters for sequential posting.
///
/// Greedy packing over paragraph units (a paragraph plus its trailing blank-line separator). A unit longer than
/// `limit` falls to line units, and a line longer than `limit` is hard-cut. Lengths count characters, as code
/// points. A whitespace-only chunk is dropped at return unless every chunk is whitespace.
pub fn chunk_text(text: &str, limit: usize) -> Vec<String> {
  chunk(text, limit, false)
}

/// `chunk_text` for a platform whose posts take Slack's `<...>` links: a hard cut of an over-limit line keeps each
/// token whole, so no post ends or starts inside a link.
pub fn chunk_posted(text: &str, limit: usize) -> Vec<String> {
  chunk(&posted_text::slack_form(text, limit), limit, true)
}

fn chunk(text: &str, limit: usize, keep_tokens: bool) -> Vec<String> {
  if text.chars().count() <= limit {
    return vec![text.to_string()];
  }
  let mut pieces: Vec<String> = Vec::new();
  for unit in paragraph_units(text) {
    if unit.chars().count() <= limit {
      pieces.push(unit.to_string());
      continue;
    }
    for line in unit.split_inclusive('\n') {
      if line.chars().count() <= limit {
        pieces.push(line.to_string());
      } else {
        pieces.extend(posted_text::hard_cuts(line, limit, keep_tokens));
      }
    }
  }
  let mut chunks: Vec<String> = Vec::new();
  let mut current = String::new();
  let mut current_len = 0;
  for piece in pieces {
    let piece_len = piece.chars().count();
    if piece_len > 0 && current_len + piece_len > limit {
      chunks.push(std::mem::take(&mut current));
      current_len = 0;
    }
    current.push_str(&piece);
    current_len += piece_len;
  }
  if !current.is_empty() {
    chunks.push(current);
  }
  let nonblank: Vec<String> =
    chunks.iter().filter(|chunk| !str_methods::strip(chunk).is_empty()).cloned().collect();
  if nonblank.is_empty() { chunks } else { nonblank }
}

/// The paragraph units of `text` (`re.split(r"(\n{2,})")` joined pairwise): each unit is the text before one run of two
/// or more newlines, followed by that run. The last unit has no run after it.
pub(super) fn paragraph_units(text: &str) -> Vec<&str> {
  let mut units = Vec::new();
  let mut unit_start = 0;
  for separator in PARAGRAPH_SEPARATOR_RE.find_iter(text) {
    units.push(&text[unit_start..separator.end()]);
    unit_start = separator.end();
  }
  units.push(&text[unit_start..]);
  units
}

/// The event with this id, or None (`event_by_id`).
pub fn event_by_id<E: ThreadEventData>(events: &[E], event_id: &str) -> Option<Value> {
  events
    .iter()
    .find(|event| event.text_field("id") == Some(event_id))
    .map(ThreadEventData::event_value)
}

/// The summon a round with this summon block answers: the block's `nudge_of` for a nudge, else the event itself
/// (`summon_of`).
pub fn summon_of(block: &Value, event_id: &str) -> String {
  block
    .get(event_types::NUDGE_OF)
    .and_then(Value::as_str)
    .filter(|nudge| !nudge.is_empty())
    .unwrap_or(event_id)
    .to_string()
}

/// `(event id, summon block)` of the newest summon-bearing input among `event_ids`, or None (`newest_thread_input`).
/// An input binds only when it carries a block under the platform's key. The newest in log order wins.
pub fn newest_thread_input<E: ThreadEventData>(
  platform: &ThreadPlatform,
  events: &[E],
  event_ids: &[String],
) -> Option<(String, Value)> {
  let mut bound = None;
  for event in events {
    if let Some(id) = event.text_field("id")
      && event_ids.iter().any(|wanted| wanted.as_str() == id)
      && let Some(block) = event.field_value(platform.name).filter(Value::is_object)
    {
      bound = Some((id.to_string(), block));
    }
  }
  bound
}

/// Clear the summon ack once its question is closed (`ack_clear`). The remove runs as its own logged task, and a block
/// without the platform's mention key has no ack to clear.
pub fn ack_clear(adapter: &Arc<dyn ThreadAdapter>, block: &Value, session_id: &str) {
  let platform = adapter.platform();
  if block.get(platform.mention_key).is_none_or(Value::is_null) {
    return;
  }
  let adapter = Arc::clone(adapter);
  let block = block.clone();
  spawn_logged(format!("{}-ack-clear-{session_id}", platform.name), async move {
    adapter.remove_ack(&block).await
  });
}

/// Run `future` as its own task. A failure logs `background_task_failed`.
pub(crate) fn spawn_logged<E, F>(name: String, future: F) -> JoinHandle<()>
where
  E: Display,
  F: Future<Output = Result<(), E>> + Send + 'static,
{
  tokio::spawn(async move {
    if let Err(error) = future.await {
      tracing::error!(task_name = %name, error = %error, "{}", event_types::BACKGROUND_TASK_FAILED_EVENT);
    }
  })
}

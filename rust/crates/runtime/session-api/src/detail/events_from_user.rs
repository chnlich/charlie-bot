//! The `from=user` answer of the events route. The answer walks the pages that a full read of the history walks, from
//! the same cursor and with the same page size, and keeps only the messages the dialog shows. A reader that follows
//! `next_before` through its answers therefore sees the messages that a reader of every page sees, in the same order.

use std::sync::Arc;

use axum::body::Bytes;
use axum::http::StatusCode;
use axum::response::Response;
use charliebot_compat::{extract, responses};
use charliebot_core::event_types::is_user_or_summon_message;
use charliebot_services::FeatureContext;
use charliebot_store::{PICKED_UP_AT, Store, StoreResult};
use serde_json::{Value, json};

use crate::api;
use crate::route_support::{Query, blocking_store, store_error};
use crate::worker_transcript;

/// The bound on the kept messages of one answer, in JSON bytes. The walk stops at the first page that takes the kept
/// messages to the bound, so an answer can exceed it by the messages of that one page. A longer dialog pages on from the
/// answer's `next_before`.
const FROM_USER_ANSWER_MAX_BYTES: usize = 1024 * 1024;

/// Whether the request asks for the `from=user` answer. An absent parameter keeps the page of every message; a value
/// other than `EVENTS_FROM_USER` is refused.
pub(super) fn requested(query: &Query<'_>) -> Result<bool, Box<Response>> {
  match query.get(api::EVENTS_FROM_QUERY) {
    None => Ok(false),
    Some(api::EVENTS_FROM_USER) => Ok(true),
    Some(other) => Err(extract::literal_error(
      vec![json!("query"), json!(api::EVENTS_FROM_QUERY)],
      format!("Input should be '{}', got '{other}'", api::EVENTS_FROM_USER),
    )),
  }
}

/// The answer at `before`: the kept messages, the cursor the walk stopped at, and whether older history remains.
pub(super) async fn answer(
  features: Arc<FeatureContext>,
  session_id: String,
  worker: bool,
  archive_offset: usize,
  before: i64,
  limit: usize,
) -> Response {
  let before = usize::try_from(before.max(0)).unwrap_or(usize::MAX);
  let body = match blocking_store(move || {
    selected_answer(&features.store, &session_id, worker, archive_offset, before, limit)
  })
  .await
  {
    Ok(body) => body,
    Err(error) => return store_error(error),
  };
  responses::fast_json_shared(StatusCode::OK, body)
}

fn selected_answer(
  store: &Store,
  session_id: &str,
  worker: bool,
  archive_offset: usize,
  before: usize,
  limit: usize,
) -> StoreResult<Bytes> {
  let mut answer = if worker {
    let transcript = worker_transcript::load_worker_transcript(store, session_id)?;
    walk_selected(before, FROM_USER_ANSWER_MAX_BYTES, |cursor| {
      let (messages, next_before, has_more) = transcript.projection.slice_before(cursor, limit);
      let kept: Vec<Value> = messages.into_iter().filter(is_user_or_summon_message).collect();
      Ok((kept, next_before, has_more))
    })?
  } else {
    let live_events = store.dialog_live_event_count(session_id)?;
    walk_selected(before, FROM_USER_ANSWER_MAX_BYTES, |cursor| {
      let (messages, next_before, has_more) =
        dialog_page(store, session_id, archive_offset, live_events, cursor, limit)?;
      Ok((messages, next_before, has_more))
    })?
  };
  mark_pickups(store, session_id, &mut answer.messages)?;
  Ok(answer.into_body())
}

/// Add the pick-up times ([`Store::insert_pickups`]) to the walked messages, all at once, so the log's turn ends are
/// read once however many pages the walk took. Only a message that gains a time is serialized again.
fn mark_pickups(store: &Store, session_id: &str, messages: &mut [Vec<u8>]) -> StoreResult<()> {
  let parsed: Vec<Value> = messages
    .iter()
    .map(|bytes| serde_json::from_slice(bytes).expect("a kept message is the JSON the walk wrote"))
    .collect();
  let mut page = json!({"messages": parsed});
  store.insert_pickups(session_id, &mut page, &["messages"])?;
  for (bytes, message) in messages.iter_mut().zip(page["messages"].as_array().into_iter().flatten())
  {
    if message.get(PICKED_UP_AT).is_some() {
      *bytes = charliebot_compat::json::fast_json_bytes(message);
    }
  }
  Ok(())
}

/// The dialog's messages of the page that ends at or before `before`, with the page's first index and whether older
/// history remains. The page reads the cached events without copying them, and renders only the events a dialog shows.
fn dialog_page(
  store: &Store,
  session_id: &str,
  archive_offset: usize,
  live_events: usize,
  before: usize,
  limit: usize,
) -> StoreResult<(Vec<Value>, usize, bool)> {
  let end = before.min(archive_offset + live_events);
  let start = end.saturating_sub(limit);
  let range = store.load_chat_events_shared_range_sync(session_id, start, end)?;
  // The window's events feed the dialog projection in the global index space; a cached range's stored-form
  // events get their stamps back from the parallel index vec, a fresh range's already carry them.
  let window = store.stamped_shared_window(&range);
  let messages = store.dialog_messages_at(&window, start, is_user_or_summon_message)?;
  Ok((messages, start, start > 0))
}

/// The kept messages of an answer, oldest first, each as the JSON bytes the walk measured, with the cursor the walk
/// stopped at and whether older history remains.
struct Answer {
  messages: Vec<Vec<u8>>,
  next_before: usize,
  has_more: bool,
}

impl Answer {
  /// The answer's JSON body. Each message's bytes are the ones the walk measured, so no message is serialized twice.
  fn into_body(self) -> Bytes {
    let mut body = Vec::with_capacity(self.messages.iter().map(Vec::len).sum::<usize>() + 64);
    body.extend_from_slice(b"{\"messages\":[");
    for (index, message) in self.messages.iter().enumerate() {
      if index > 0 {
        body.push(b',');
      }
      body.extend_from_slice(message);
    }
    body.extend_from_slice(
      format!(
        "],\"{}\":{},\"{}\":{}}}",
        api::HAS_MORE_FIELD,
        self.has_more,
        api::NEXT_BEFORE_FIELD,
        self.next_before
      )
      .as_bytes(),
    );
    Bytes::from(body)
  }
}

/// Walks back from `before` one page at a time, keeps the dialog's messages of each page, and stops at the first page
/// after which the kept messages reach the bound or no older page remains. Each kept message is serialized once here.
fn walk_selected(
  before: usize,
  max_bytes: usize,
  mut page: impl FnMut(usize) -> StoreResult<(Vec<Value>, usize, bool)>,
) -> StoreResult<Answer> {
  let mut cursor = before;
  let mut has_more = true;
  let mut kept_bytes = 0usize;
  let mut newest_first: Vec<Vec<Vec<u8>>> = Vec::new();
  while has_more && kept_bytes < max_bytes {
    let (messages, next_before, more) = page(cursor)?;
    let kept: Vec<Vec<u8>> =
      messages.iter().map(charliebot_compat::json::fast_json_bytes).collect();
    kept_bytes += kept.iter().map(Vec::len).sum::<usize>();
    newest_first.push(kept);
    cursor = next_before;
    has_more = more;
  }
  let messages = newest_first.into_iter().rev().flatten().collect();
  Ok(Answer { messages, next_before: cursor, has_more })
}

#[cfg(test)]
mod tests {
  use charliebot_store::ChatEvent;
  use serde_json::json;

  use super::*;

  /// Pages of one event, with a message of about 400 bytes each. A bound of 500 bytes stops the walk after the second
  /// kept message; the answer then ends at that page's cursor, and the next answer starts there.
  fn page_of_two(cursor: usize) -> StoreResult<(Vec<Value>, usize, bool)> {
    let start = cursor.saturating_sub(10);
    let message = json!({"type": "user", "content": format!("p{start}{}", "x".repeat(400))});
    Ok((vec![message], start, start > 0))
  }

  /// The answer's messages, parsed back from the bytes the walk kept.
  fn parsed(answer: &Answer) -> Vec<Value> {
    answer.messages.iter().map(|message| serde_json::from_slice(message).unwrap()).collect()
  }

  #[test]
  fn the_walk_stops_at_the_page_that_reaches_the_bound_and_the_next_answer_resumes_there() {
    let first = walk_selected(30, 500, page_of_two).unwrap();
    let labels = |messages: &[Value]| -> Vec<String> {
      messages
        .iter()
        .map(|message| message["content"].as_str().unwrap().trim_end_matches('x').to_string())
        .collect()
    };
    assert_eq!(
      labels(&parsed(&first)),
      ["p10", "p20"],
      "the answer holds its kept messages oldest first"
    );
    assert_eq!(
      (first.next_before, first.has_more),
      (10, true),
      "the answer ends at the cursor of its last walked page"
    );

    let second = walk_selected(first.next_before, 500, page_of_two).unwrap();
    assert_eq!(labels(&parsed(&second)), ["p0"]);
    assert_eq!(
      (second.next_before, second.has_more),
      (0, false),
      "the history's first page ends the walk"
    );
  }

  #[test]
  fn the_walk_keeps_every_page_when_the_bound_is_not_reached() {
    let answer = walk_selected(30, FROM_USER_ANSWER_MAX_BYTES, page_of_two).unwrap();
    assert_eq!(answer.messages.len(), 3);
    assert_eq!((answer.next_before, answer.has_more), (0, false));
  }

  /// The events of every kind the dialog's walk meets: user messages inside and outside a run that a master_done or an
  /// untyped session marker opens, a command, a summon, a nudge, a plain agent message, a direct message, and session
  /// attaches with and without a session id.
  fn mixed_log() -> Vec<ChatEvent> {
    [
      json!({"type": "session_attached", "session_id": "s1", "id": "e0"}),
      json!({"type": "user", "content": "first ask", "id": "e1", "timestamp": "2026-07-10T08:00:00Z"}),
      json!({"type": "assistant", "content": "reply", "id": "e2"}),
      json!({"type": "user", "content": "asked inside the run", "id": "e3"}),
      json!({"type": "agent_message", "content": "summon", "id": "e4", "slack": {"event_id": "Ev4"}}),
      json!({"type": "agent_message", "content": "nudge", "id": "e5", "slack": {"event_id": "Ev5", "nudge_of": "Ev4"}}),
      json!({"type": "agent_message", "content": "plain", "id": "e6"}),
      json!({"type": "master_done", "id": "e7"}),
      json!({"type": "user", "content": "/status", "id": "e8"}),
      json!({"type": "direct", "content": "direct", "id": "e9"}),
      json!({"session_id": "s1", "content": "untyped marker", "id": "e10"}),
      json!({"type": "user", "content": "inside the untyped run", "id": "e11"}),
      json!({"type": "assistant", "content": "reply two", "id": "e12"}),
      json!({"type": "master_done", "id": "e13"}),
      json!({"type": "session_attached", "session_id": "", "id": "e14"}),
      json!({"type": "user", "content": "last ask", "id": "e15"}),
    ]
    .into_iter()
    .map(ChatEvent::from)
    .collect()
  }

  /// A page of any window of the log keeps the dialog messages that a full read of the same page keeps, in the same
  /// order. The windows cover every page boundary, so a run that a window cuts is checked too.
  #[test]
  fn every_window_of_the_log_keeps_the_dialog_messages_a_full_read_keeps() {
    let (_home, handles) = crate::test_support::feature_context();
    let store = &handles.features.store;
    let log = mixed_log();
    // The whole log keeps the messages in the projected order: a message inside a run comes after the run's master_done.
    let whole =
      store.dialog_messages_at(&log, 0, is_user_or_summon_message).expect("the whole log renders");
    let contents: Vec<&str> =
      whole.iter().map(|message| message["content"].as_str().unwrap()).collect();
    assert_eq!(
      contents,
      [
        "summon",
        "first ask",
        "asked inside the run",
        "/status",
        "inside the untyped run",
        "last ask"
      ],
      "the test log covers the deferral of a run's user messages"
    );
    for start in 0..log.len() {
      for end in start + 1..=log.len() {
        let page = &log[start..end];
        let full: Vec<Value> = store
          .events_to_messages_at(page, start)
          .expect("a full read of the page renders")
          .into_iter()
          .filter(is_user_or_summon_message)
          .collect();
        let kept = store
          .dialog_messages_at(page, start, is_user_or_summon_message)
          .expect("the dialog page renders");
        assert_eq!(kept, full, "the window {start}..{end} keeps the messages of a full read");
      }
    }
  }

  #[test]
  fn the_body_is_the_messages_then_the_cursor_fields_as_one_json_object() {
    let answer = walk_selected(30, FROM_USER_ANSWER_MAX_BYTES, page_of_two).unwrap();
    let body: Value = serde_json::from_slice(&answer.into_body()).unwrap();
    assert_eq!(body["messages"].as_array().unwrap().len(), 3);
    assert_eq!(body["has_more"], json!(false));
    assert_eq!(body["next_before"], json!(0));
  }
}

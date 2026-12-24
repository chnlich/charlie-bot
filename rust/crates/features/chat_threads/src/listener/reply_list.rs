//! The judgment of a thread reply's 412 and of the ack that releases it. A reply to a thread is refused while the thread
//! holds a message the session takes and has not read. This module decides those messages, and which of them an ack
//! has released, so the 412 list, the ack's accepted ids and a read's unread flags all follow one rule.
//!
//! The rule has three parts: the intake judgment (`takes`) picks the messages; the read bound drops those at or below
//! the session's read point, and a channel listener's thread with no read point also drops those posted before the
//! session began to listen (`listening_start`); the acked ids drop the messages an ack has released. A stored input
//! that no round has claimed waits in the list until an ack names its id.

use std::collections::HashSet;
use std::sync::Arc;

use charliebot_core::event_types;
use charliebot_services::FeatureContext;
use charliebot_session_api::Handles;
use charliebot_store::listener_files;
use charliebot_store::metadata::SessionMetadata;
use charliebot_store::reply_order;
use serde_json::{Value, json};

use crate::listener::arrival::{self, SENDER_USER_ID, Target, id_after};
use crate::listener::backfill::takes;
use crate::listener::listening_start;
use crate::thread_base::{
  MESSAGE_IDS, ThreadAdapter, ThreadPlatform, ThreadReplyError, load_chat_events,
};
use crate::thread_event::ThreadEventData;
use crate::thread_message::ThreadMessage;

/// The most characters of a message a 412 names (`TEXT_PREVIEW_CHARS`).
const TEXT_PREVIEW_CHARS: usize = 200;

/// The field of an ack event's platform block that names the thread the ack read.
pub const ACK_THREAD: &str = "thread";

/// What a reply to one thread is judged against.
pub struct Judgment {
  /// The thread's read bound: the messages at or below it are read. None when the thread has no read point yet.
  pub bound: Option<String>,
  /// The ids an ack may name: every message the intake judgment takes, and every stored input of the thread that the
  /// thread's listing shows.
  pub known: HashSet<String>,
  /// The messages a reply is refused for, each as its id and its 412 entry: the messages above the bound that no ack has
  /// released, in thread order, then the stored inputs that no ack has released and the listing shows.
  pub listed: Vec<(String, Value)>,
}

/// Judge one thread for `session_id`. `origin` names the thread, `listener` is the session's listener file of it (None
/// when the session holds none), and `messages` is the thread as the platform reads it.
pub async fn judge(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  meta: &SessionMetadata,
  origin: &Value,
  listener: Option<&Target>,
  messages: &[ThreadMessage],
) -> Result<Judgment, ThreadReplyError> {
  let features = &handles.features;
  let platform = adapter.platform();
  let session_id = meta.id.as_str();
  let thread_id = (platform.listener.thread_of)(origin).ok_or_else(|| {
    ThreadReplyError::failure(format!("the {} origin carries no thread id", platform.name))
  })?;
  let acked = acked_ids(features, platform, session_id)?;
  let acked_point = acked_read_point(features, platform, session_id, &thread_id)?;
  let (recorded, channel_floor) = match listener {
    Some(listener) => {
      let home = arrival::home_of(features)?;
      let read_points = listener_files::read_listener(&home, platform.name, &listener.key)?
        .map(|file| file.read_points);
      let recorded = read_points.as_ref().and_then(|points| points.get(&thread_id)).cloned();
      let channel_floor = if listener.thread {
        None
      } else {
        read_points.as_ref().and_then(|points| points.get("")).cloned()
      };
      (recorded, channel_floor)
    }
    None => (None, None),
  };
  let channel_listener = listener.is_some_and(|listener| !listener.thread);
  // The catch-up's rule for a channel listener's thread with no recorded read point.
  let start = if channel_listener && recorded.is_none() {
    listening_start::listening_start_millis(features, session_id)?
  } else {
    None
  };
  // A thread with no recorded read point reads through the newest message the session stored from it, or the point an
  // ack set for a thread the session holds no listener of, whichever is newer.
  let bound = match recorded {
    Some(point) => Some(point),
    None => {
      later(platform, newest_stored_in_thread(features, platform, meta, &thread_id)?, acked_point)
    }
  };
  let mut known = HashSet::new();
  let mut listed: Vec<(String, Value)> = Vec::new();
  for message in messages {
    if !takes(adapter.as_ref(), features, session_id, message).await? {
      continue;
    }
    known.insert(message.id.clone());
    // A whole-channel listener's top-level post that the thread holds no bound for is checked against the channel's
    // floor: the listener passed it when it stored a later top-level post.
    if channel_listener
      && platform.id_key.bare(&message.id) == thread_id
      && bound
        .as_deref()
        .or(channel_floor.as_deref())
        .is_some_and(|point| !id_after(platform, &message.id, point))
    {
      continue;
    }
    if bound.as_deref().is_some_and(|point| !id_after(platform, &message.id, point)) {
      continue;
    }
    if acked.contains(&message.id) || listening_start::posted_before(platform, &message.id, start) {
      continue;
    }
    listed.push((
      message.id.clone(),
      message_view(platform, &message.id, message.user.as_deref(), &message.text),
    ));
  }
  let listing: HashSet<&str> = messages.iter().map(|message| message.id.as_str()).collect();
  for (id, view) in waiting_inputs(handles, platform, session_id, &thread_id).await? {
    // A stored input the thread's listing does not show (a deleted message, or a Discord starter the listing leaves out)
    // is neither listed nor known, so no 412 waits on an id the thread no longer lists.
    if !listing.contains(id.as_str()) {
      continue;
    }
    known.insert(id.clone());
    if !acked.contains(&id) && !listed.iter().any(|(listed_id, _)| *listed_id == id) {
      listed.push((id, view));
    }
  }
  Ok(Judgment { bound, known, listed })
}

/// The listener file of `session_id` that holds the thread `origin` names, as its target: the thread's own file, or the
/// channel's. None when the session holds no listener of that thread.
pub fn held_target(
  features: &FeatureContext,
  platform: &ThreadPlatform,
  session_id: &str,
  origin: &Value,
) -> Result<Option<Target>, ThreadReplyError> {
  Ok(
    arrival::holding_file(features, platform, origin)?
      .filter(|(_, file)| file.session_id == session_id)
      .map(|(target, _)| target),
  )
}

/// The ids a thread read marks unread: the ids the 412 judgment lists that the thread's listing holds. A read acks them,
/// so it releases a reply the same way an ack does.
pub async fn read_unread_ids(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  meta: &SessionMetadata,
  origin: &Value,
  messages: &[ThreadMessage],
) -> Result<HashSet<String>, ThreadReplyError> {
  let features = &handles.features;
  let platform = adapter.platform();
  let listener = held_target(features, platform, &meta.id, origin)?;
  let judgment = judge(adapter, handles, meta, origin, listener.as_ref(), messages).await?;
  Ok(
    judgment
      .listed
      .into_iter()
      .map(|(id, _)| id)
      .filter(|id| messages.iter().any(|message| message.id == *id))
      .collect(),
  )
}

/// The 412 entry of one message: its id under the platform's id label, its author and a preview of its text.
fn message_view(platform: &ThreadPlatform, id: &str, user: Option<&str>, text: &str) -> Value {
  json!({
    (platform.id_label): id,
    "user": user,
    "text_preview": text.chars().take(TEXT_PREVIEW_CHARS).collect::<String>(),
  })
}

/// The later of two read points under the platform's id order.
fn later(platform: &ThreadPlatform, a: Option<String>, b: Option<String>) -> Option<String> {
  match (a, b) {
    (Some(a), Some(b)) => {
      Some(if platform.id_key.key(&a) >= platform.id_key.key(&b) { a } else { b })
    }
    (a, b) => a.or(b),
  }
}

/// Every event of the session, as its `Value` form.
fn session_events(
  features: &FeatureContext,
  session_id: &str,
) -> Result<Vec<Value>, ThreadReplyError> {
  let events = features.store.load_all_facts_view_sync(session_id)?;
  Ok(events.iter().map(|event| event.event_value()).collect())
}

/// The ack events of the session that name this platform's ack type, each as its platform block.
fn ack_blocks(platform: &ThreadPlatform, events: &[Value]) -> Vec<Value> {
  events
    .iter()
    .filter(|event| event.get("type").and_then(Value::as_str) == Some(platform.ack_event_type))
    .filter_map(|event| event.get(platform.ack_event_type).cloned())
    .collect()
}

/// The message ids the session's acks have released. Ids are unique within their place, so one set serves every thread.
pub fn acked_ids(
  features: &FeatureContext,
  platform: &ThreadPlatform,
  session_id: &str,
) -> Result<HashSet<String>, ThreadReplyError> {
  let events = session_events(features, session_id)?;
  Ok(
    ack_blocks(platform, &events)
      .iter()
      .filter_map(|block| block.get(MESSAGE_IDS).and_then(Value::as_array))
      .flatten()
      .filter_map(|id| id.as_str().map(str::to_string))
      .collect(),
  )
}

/// The newest read point that the session's acks set for one thread: the read point an ack moved when the session holds
/// no listener file of that thread.
fn acked_read_point(
  features: &FeatureContext,
  platform: &ThreadPlatform,
  session_id: &str,
  thread_id: &str,
) -> Result<Option<String>, ThreadReplyError> {
  let events = session_events(features, session_id)?;
  let mut point: Option<String> = None;
  for block in ack_blocks(platform, &events) {
    if block.get(ACK_THREAD).and_then(Value::as_str) != Some(thread_id) {
      continue;
    }
    let read =
      block.get(platform.read_point_key().as_str()).and_then(Value::as_str).map(str::to_string);
    point = later(platform, point, read);
  }
  Ok(point)
}

/// The message id a stored event carries for the thread `thread_id`, from its platform block: an arrival names it by
/// `message_id`, a summon by its mention key. The block names its thread under the key the platform's listener reads
/// the thread by (`ListenerPlace::thread_of`), so the lookup holds for every platform.
pub fn stored_message_id<E: ThreadEventData>(
  platform: &ThreadPlatform,
  event: &E,
  thread_id: &str,
) -> Option<String> {
  let event = event.event_value();
  let block = event.get(platform.name)?;
  if (platform.listener.thread_of)(block).as_deref() != Some(thread_id) {
    return None;
  }
  block
    .get("message_id")
    .or_else(|| block.get(platform.mention_key))
    .and_then(Value::as_str)
    .map(str::to_string)
}

/// The newest message id the session has stored from the thread, a bot's post included.
pub fn newest_stored_in_thread(
  features: &FeatureContext,
  platform: &ThreadPlatform,
  meta: &SessionMetadata,
  thread_id: &str,
) -> Result<Option<String>, ThreadReplyError> {
  let events = features.store.load_all_facts_view_sync(&meta.id)?;
  let ids = events.iter().filter_map(|event| stored_message_id(platform, event, thread_id));
  Ok(ids.max_by(|a, b| platform.id_key.key(a).cmp(&platform.id_key.key(b))))
}

/// The stored inputs of the thread that no round has claimed yet, as their ids and 412 entries. An input a finished turn
/// received, a nudge, and a summon the boot backfill marked lost are retired, as the summon path retires them
/// (`pending_summon_mention_ids`), so they wait for no ack.
async fn waiting_inputs(
  handles: &Handles,
  platform: &ThreadPlatform,
  session_id: &str,
  thread_id: &str,
) -> Result<Vec<(String, Value)>, ThreadReplyError> {
  let features = &handles.features;
  let dispatcher = &handles.tasks.dispatch;
  let pending = dispatcher.pending_inputs(session_id)?;
  let events = load_chat_events(features, session_id).await?;
  let received = reply_order::received_by_finished_turns(&features.store, session_id, &events)?;
  let backfill_key = platform.backfill_key();
  let marked: HashSet<String> = events
    .iter()
    .filter_map(|event| {
      let value = event.event_value();
      value.get(&backfill_key)?.get(event_types::INPUT_EVENT_ID)?.as_str().map(str::to_string)
    })
    .collect();
  Ok(
    pending
      .iter()
      .filter_map(|event| {
        let id = stored_message_id(platform, event, thread_id)?;
        let value = event.event_value();
        let event_id = value["id"].as_str().expect("a chat event carries a string id");
        let block = value.get(platform.name);
        let retired = block.is_some_and(|block| block.get(event_types::NUDGE_OF).is_some())
          || received.contains(event_id)
          || marked.contains(event_id);
        if retired {
          return None;
        }
        let user = block.and_then(|block| block.get(SENDER_USER_ID)).and_then(Value::as_str);
        let text = value.get("content").and_then(Value::as_str).unwrap_or_default();
        let view = message_view(platform, &id, user, text);
        Some((id, view))
      })
      .collect(),
  )
}

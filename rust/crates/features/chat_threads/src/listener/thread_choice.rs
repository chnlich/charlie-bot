//! The thread a session's reply, reply check, ack or read goes to. A call never falls back to a place the session did
//! not choose: a named thread resolves to the held place it belongs to, and a call with no thread named answers only a
//! session with one thread and nothing else on the platform: a summons thread that no other session listens to counts.
//!
//! A named message of a thread the session knows, under a held whole channel, names that message's thread.
//! A named thread resolves in this order: a held thread; the thread of the session's stored summons origin; the held
//! whole channel whose file has a read point for it; the one held whole channel, when the session holds exactly one.

use axum::http::StatusCode;
use charliebot_services::FeatureContext;
use charliebot_store::message_utils::SESSION_NOT_FOUND_DETAIL;
use serde_json::Value;

use crate::listener::arrival::{self, Target};
use crate::listener::session_place::{HeldPlace, held_by_another, open_summons, places_of};
use crate::thread_base::{ThreadPlatform, ThreadReplyError};
use crate::thread_event::ThreadEventData;

/// The thread a reply goes to, and the listener file of the session that names it (None when the session listens to no
/// place of that thread). A null `origin` means the session holds no place and no origin thread: the caller opens the
/// operator's direct-message place or keeps its 409.
#[derive(Clone, Debug)]
pub struct ReplyTarget {
  /// The thread origin the reply posts into.
  pub origin: Value,
  /// The listener file the reply is read through, when the session holds one for the place.
  pub listener: Option<Target>,
}

/// Whether a session with no place of its own is refused the thread it was summoned from when another session listens to
/// that thread now. A reply is; a read is not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Holder {
  Refuse,
  Read,
}

/// The stored session and the thread the call goes to. A null origin means the session holds no place and no origin
/// thread: the caller opens the operator's direct-message place or keeps its 409.
pub async fn choose_thread(
  features: &FeatureContext,
  platform: &ThreadPlatform,
  session_id: &str,
  thread: Option<&str>,
  holder: Holder,
) -> Result<ReplyTarget, ThreadReplyError> {
  let meta = features
    .store
    .get_session(session_id)
    .await?
    .ok_or_else(|| ThreadReplyError::refused(StatusCode::NOT_FOUND, SESSION_NOT_FOUND_DETAIL))?;
  let stored = meta.extra(platform.origin_field).filter(|origin| !origin.is_null()).cloned();
  let home = arrival::home_of(features)?;
  let places = places_of(&home, platform, session_id)?;
  let held_thread = |place: &HeldPlace| -> Option<ReplyTarget> {
    let listened = place.origin.clone()?;
    let thread_id = place.thread_id(platform)?;
    // A stored origin that names the place keeps its fields.
    let origin = stored
      .clone()
      .filter(|stored| (platform.listener.key_of)(stored).as_deref() == Some(place.key.as_str()))
      .unwrap_or(listened);
    let listener = Target {
      session_id: session_id.to_string(),
      key: place.key.clone(),
      read_key: thread_id,
      thread: true,
    };
    Some(ReplyTarget { origin, listener: Some(listener) })
  };
  let channel_thread =
    |place: &HeldPlace, thread_id: &str| -> Result<ReplyTarget, ThreadReplyError> {
      let origin =
        (platform.listener.thread_origin_in_channel)(&place.key, thread_id).ok_or_else(|| {
          ThreadReplyError::failure(format!("the {} listener key names no channel", platform.name))
        })?;
      let listener = Target {
        session_id: session_id.to_string(),
        key: place.key.clone(),
        read_key: thread_id.to_string(),
        thread: false,
      };
      Ok(ReplyTarget { origin, listener: Some(listener) })
    };
  // The stored summons thread, when another session listens to it, is no longer this session's.
  let summons_target = |origin: &Value| -> Result<ReplyTarget, ThreadReplyError> {
    if (platform.listener.key_of)(origin).is_none() {
      return Err(ThreadReplyError::failure(format!(
        "the {} origin carries no thread key",
        platform.name
      )));
    }
    if holder == Holder::Refuse && held_by_another(&home, platform, session_id, origin)? {
      return Err(ThreadReplyError::refused(
        StatusCode::CONFLICT,
        format!("Session no longer listens to this {} thread", platform.display_name),
      ));
    }
    Ok(ReplyTarget { origin: origin.clone(), listener: None })
  };
  let channels: Vec<&HeldPlace> = places.iter().filter(|place| place.origin.is_none()).collect();
  // Read only for a session that holds places: with none, the summons thread is the one default.
  let summons = if places.is_empty() {
    None
  } else {
    open_summons(&home, platform, session_id, stored.as_ref(), &places)?
  };

  let Some(named) = thread else {
    if places.is_empty() {
      return match &stored {
        Some(origin) => summons_target(origin),
        None => Ok(ReplyTarget { origin: Value::Null, listener: None }),
      };
    }
    if let [only] = places.as_slice() {
      if let Some(target) = held_thread(only) {
        return match &summons {
          Some(_) => Err(several_places(platform, &places, summons.as_deref())?),
          None => Ok(target),
        };
      }
      return Err(ThreadReplyError::refused(
        StatusCode::UNPROCESSABLE_ENTITY,
        format!(
          "this session listens to a whole {} channel: name the message with --thread",
          platform.display_name
        ),
      ));
    }
    return Err(several_places(platform, &places, summons.as_deref())?);
  };

  let message_thread = if channels.is_empty() {
    None
  } else {
    thread_of_message(features, platform, session_id, named)?.filter(|thread| {
      places.iter().any(|place| {
        place.thread_id(platform).as_ref() == Some(thread)
          || place.file.read_points.contains_key(thread)
      }) || summons.as_ref() == Some(thread)
    })
  };
  let named = message_thread.as_deref().unwrap_or(named);
  let threads: Vec<&HeldPlace> =
    places.iter().filter(|place| place.thread_id(platform).as_deref() == Some(named)).collect();
  match threads.as_slice() {
    [] => {}
    [only] => return Ok(held_thread(only).expect("a place with a thread id is a thread")),
    _ => return Err(several_places(platform, &places, summons.as_deref())?),
  }
  let summoned = stored
    .as_ref()
    .filter(|origin| (platform.listener.thread_of)(origin).as_deref() == Some(named));
  if let Some(origin) = summoned {
    let channel_key = (platform.listener.channel_key_of)(origin);
    if let Some(channel) =
      channels.iter().find(|place| channel_key.as_deref() == Some(place.key.as_str()))
    {
      return channel_thread(channel, named);
    }
    return summons_target(origin);
  }
  let readers: Vec<&&HeldPlace> =
    channels.iter().filter(|place| place.file.read_points.contains_key(named)).collect();
  match (readers.as_slice(), channels.as_slice()) {
    ([only], _) => return channel_thread(only, named),
    ([], [only]) => return channel_thread(only, named),
    _ => {}
  }
  if places.is_empty() {
    // A named thread is never replaced by the direct message.
    let Some(origin) = &stored else {
      return Err(ThreadReplyError::refused(
        StatusCode::CONFLICT,
        format!(
          "this session listens to no {} place, so it has no thread for --thread to name; run `{}` without --thread \
           to start a direct message",
          platform.display_name, platform.reply_command
        ),
      ));
    };
    let answered = (platform.listener.thread_of)(origin).unwrap_or_default();
    return Err(ThreadReplyError::refused(
      StatusCode::UNPROCESSABLE_ENTITY,
      format!(
        "this session answers the {} thread {answered}; --thread names {named}",
        platform.display_name
      ),
    ));
  }
  Err(several_places(platform, &places, summons.as_deref())?)
}

/// Whether a reply with no `--thread` posts into the thread `thread` (`choose_thread`). A refusal of that call answers
/// no; only an unplanned failure is an error.
pub async fn answers_by_default(
  platform: &ThreadPlatform,
  features: &FeatureContext,
  session_id: &str,
  thread: &str,
) -> Result<bool, ThreadReplyError> {
  match choose_thread(features, platform, session_id, None, Holder::Refuse).await {
    Ok(target) => Ok((platform.listener.thread_of)(&target.origin).as_deref() == Some(thread)),
    Err(error) if error.status.is_client_error() => Ok(false),
    Err(error) => Err(error),
  }
}

/// The thread of the stored message `id` of this platform, from the session's log.
fn thread_of_message(
  features: &FeatureContext,
  platform: &ThreadPlatform,
  session_id: &str,
  id: &str,
) -> Result<Option<String>, ThreadReplyError> {
  let events = features.store.load_all_facts_view_sync(session_id)?;
  Ok(events.iter().rev().find_map(|event| {
    let event = event.event_value();
    let block = event.get(platform.name)?;
    let stored = block.get("message_id").or_else(|| block.get(platform.mention_key))?.as_str()?;
    (platform.id_key.bare(stored) == platform.id_key.bare(id))
      .then(|| (platform.listener.thread_of)(block))
      .flatten()
  }))
}

/// The 422 of a call that no one held place answers: every held place, with its label and the `--thread` value that
/// names it, and the open summons thread (`open_summons`).
fn several_places(
  platform: &ThreadPlatform,
  places: &[HeldPlace],
  summons: Option<&str>,
) -> Result<ThreadReplyError, ThreadReplyError> {
  let mut lines = vec![format!(
    "name the {} thread with --thread; this session holds these places:",
    platform.display_name
  )];
  for place in places {
    let label = place.label_line();
    lines.push(match place.thread_id(platform) {
      Some(thread) => format!("- {label}: --thread {thread}"),
      None => format!(
        "- {label} (whole channel): name the message, --thread <{} of the message>",
        platform.id_label
      ),
    });
  }
  if let Some(thread) = summons {
    lines.push(format!("- the thread this session was summoned from: --thread {thread}"));
  }
  Ok(ThreadReplyError::refused(StatusCode::UNPROCESSABLE_ENTITY, lines.join("\n")))
}

//! The catch-up of a listened thread from its read point: the connect-time places of the thread listener files, the
//! walk of one reopened session, and the catch-up one thread gets. A catch-up reads the thread, lands the messages
//! above the read point that the listener takes, and arms the session's wake once per batch.

use std::fmt::Display;
use std::sync::Arc;

use charliebot_services::FeatureContext;
use charliebot_session_api::Handles;
use charliebot_store::ChatEvent;
use charliebot_store::listener_files;
use serde_json::Value;

use crate::archive_policy;
use crate::listener::arrival::{self, Target, id_after};
use crate::listener::catch_up_retry::Place;
use crate::listener::clock;
use crate::listener::listening_start;
use crate::listener::reopen;
use crate::listener::sender_role::SenderRole;
use crate::listener::session_place::HeldPlace;
use crate::listener::skip_log::{self, Refusal};
use crate::thread_base::{
  ThreadAdapter, ThreadPlatform, ThreadReplyError, archived_for_follow, arm_follow_trigger,
};
use crate::thread_message::ThreadMessage;

/// A thread is caught up when its newest message is no older than this many milliseconds (7 days).
pub const BACKFILL_WINDOW_MILLIS: i64 = 7 * 24 * 60 * 60 * 1000;

/// Whether a thread's newest message sits in the backfill window: its `latest_reply` is within the last 7 days. A
/// thread whose newest message is older is not caught up at all, whatever its read point. The newest message is the
/// thread's `latest_reply`, so the window needs no field of its own.
pub fn in_window(platform: &ThreadPlatform, messages: &[ThreadMessage], now_millis: i64) -> bool {
  messages
    .iter()
    .filter_map(|message| platform.id_key.epoch_millis(&message.id))
    .max()
    .is_some_and(|newest| newest >= now_millis - BACKFILL_WINDOW_MILLIS)
}

/// Whether the listener takes `message` for its session: every new message, except the session's own posts, which the
/// bot's identity also marks when they predate the session record.
pub async fn takes(
  adapter: &dyn ThreadAdapter,
  features: &FeatureContext,
  session_id: &str,
  message: &ThreadMessage,
) -> Result<bool, ThreadReplyError> {
  Ok(!arrival::is_own_post(adapter, features, session_id, message).await?)
}

/// Land one message into its target when the listener takes it, and the session takes inbound (an archived session takes
/// nothing). `mention_id` names the message the reopen's mention request carries, which lands as a mention; every other
/// message lands as a plain arrival. Returns the appended event, or None when nothing was stored.
pub async fn land_taken(
  adapter: &Arc<dyn ThreadAdapter>,
  features: &Arc<FeatureContext>,
  target: &Target,
  origin: &Value,
  message: &ThreadMessage,
  mention_id: Option<&str>,
) -> Result<Option<ChatEvent>, ThreadReplyError> {
  if !takes(adapter.as_ref(), features, &target.session_id, message).await? {
    return Ok(None);
  }
  if !archive_policy::record_inbound(features, &target.session_id).await? {
    skip_log::log(
      adapter.platform(),
      &target.session_id,
      &target.key,
      &message.id,
      Refusal::SessionArchived,
    );
    return Ok(None);
  }
  arrival::land(adapter, features, target, origin, message, mention_id == Some(message.id.as_str()))
    .await
}

/// `land_taken` for a place that can move while the message is on its way, as an elone moves it: a message `target` no
/// longer takes lands in the session that holds the place then, and `target` follows it there.
async fn land_following(
  adapter: &Arc<dyn ThreadAdapter>,
  features: &Arc<FeatureContext>,
  target: &mut Target,
  origin: &Value,
  message: &ThreadMessage,
  mention_id: Option<&str>,
) -> Result<Option<ChatEvent>, ThreadReplyError> {
  loop {
    let landed = land_taken(adapter, features, target, origin, message, mention_id).await?;
    if landed.is_some() || !arrival::has_moved(features, adapter.platform(), origin, target)? {
      return Ok(landed);
    }
    let Some(now) = arrival::resolve(features, adapter.platform(), origin)? else {
      return Ok(None);
    };
    *target = now;
  }
}

/// Land one chat message that reached a listened place: the listener `resolve` finds for `origin` (the thread's, else
/// the channel's) takes it, and the session's wake is armed once it is stored. `mention_id` is the id of the message a
/// reopen's mention request names, which lands as a mention. Returns the session that took it, or None when no listened
/// place names it or the listener takes nothing. The platform's own event shape is read by its intake; the decision and
/// the store are the same on every platform.
pub async fn accept_arrival(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  origin: &Value,
  message: &ThreadMessage,
  mention_id: Option<&str>,
) -> Result<Option<String>, ThreadReplyError> {
  let features = &handles.features;
  let platform = adapter.platform();
  let Some(mut target) = arrival::resolve(features, platform, origin)? else {
    return Ok(None);
  };
  if land_following(adapter, features, &mut target, origin, message, mention_id).await?.is_none() {
    return Ok(None);
  }
  let log_fields = adapter.log_fields(&adapter.address_of(origin));
  arm_follow_trigger(platform, handles, &target.session_id, &log_fields).await?;
  Ok(Some(target.session_id))
}

/// Catch the thread `origin` names up into `session_id` through the session's own thread listener file. A session that
/// no longer listens to that thread lands nothing (`catch_up_target`). `mention_id` is the id of the message a reopen's
/// mention request names.
pub async fn catch_up_thread(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  session_id: &str,
  origin: &Value,
  mention_id: Option<&str>,
) -> Result<usize, ThreadReplyError> {
  let features = &handles.features;
  let Some(target) = arrival::thread_target(features, adapter.platform(), origin, session_id)?
  else {
    return Ok(0);
  };
  catch_up_target(adapter, handles, &target, origin, mention_id).await
}

/// Catch the thread `origin` names up into the listener `target` names: read the thread, land the messages above its
/// read point that the listener takes, and arm the session's wake at the batch they form. A place that moves during the
/// catch-up takes the rest of the batch and the wake in the session that holds it then. A channel listener's thread
/// with no read point is bounded by the listening start (`listening_start`). Returns the count of messages landed. An
/// archived session and a thread outside the window land nothing. `mention_id` is the id of the message a reopen's
/// mention request names: the read stores it as a mention, and every other message as a plain arrival.
pub async fn catch_up_target(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  target: &Target,
  origin: &Value,
  mention_id: Option<&str>,
) -> Result<usize, ThreadReplyError> {
  let features = &handles.features;
  let platform = adapter.platform();
  let session_id = target.session_id.as_str();
  let Some(meta) = features.store.get_session(session_id).await? else {
    return Ok(0);
  };
  // A session that an elone archived no longer holds the place, and the batch follows the place.
  let archived = archived_for_follow(features, &meta).await?
    && !arrival::has_moved(features, platform, origin, target)?;
  // An archived session's operator-DM place still reads its thread: the operator's unread messages reopen it below.
  // Every other place keeps the archived skip.
  if archived && !adapter.is_operator_dm(&adapter.address_of(origin)).await? {
    return Ok(0);
  }
  let config = features.config.get().map_err(ThreadReplyError::failure)?;
  let messages = adapter.read_thread(origin, &config).await.map_err(ThreadReplyError::failure)?;
  let now_millis = clock::now_millis();
  if !in_window(platform, &messages, now_millis) {
    return Ok(0);
  }
  let log_fields = adapter.log_fields(&adapter.address_of(origin));
  let read_point = arrival::read_point_of(features, platform, target)?;
  // A channel listener's thread with no read point counts only what was posted since the session began to listen.
  let start = if target.thread || read_point.is_some() {
    None
  } else {
    listening_start::listening_start_millis(features, session_id)?
  };
  let mut unread = Vec::new();
  for message in messages {
    let above = match read_point.as_deref() {
      Some(point) => id_after(platform, &message.id, point),
      None => !listening_start::posted_before(platform, &message.id, start),
    };
    if !above {
      continue;
    }
    if takes(adapter.as_ref(), features, session_id, &message).await? {
      unread.push(message);
    }
  }
  if unread.is_empty() {
    return Ok(0);
  }
  if archived {
    // Only the operator's own messages reopen an archived session's DM place; anyone else's leaves it archived.
    let roles = unread.iter().map(|message| arrival::sender_role(features, platform, message));
    if !roles.collect::<Result<Vec<_>, _>>()?.contains(&SenderRole::Operator) {
      return Ok(0);
    }
    let request_id = format!("{}-dm-catch-up:{session_id}", platform.name);
    reopen::reopen_if_archived(handles, session_id, &request_id, false, || {
      arrival::has_moved(features, platform, origin, target)
    })
    .await?;
  }
  if !archive_policy::record_inbound(features, session_id).await?
    && !arrival::has_moved(features, platform, origin, target)?
  {
    for message in &unread {
      skip_log::log(platform, session_id, &target.key, &message.id, Refusal::SessionArchived);
    }
    let event = format!("{}_follow_skipped_archived", platform.name);
    tracing::info!(%event, session = session_id, thread = %log_fields);
    return Ok(0);
  }
  let mut target = target.clone();
  let landed = land_all(adapter, features, &mut target, origin, &unread, mention_id).await?;
  if landed > 0 {
    arm_follow_trigger(platform, handles, &target.session_id, &log_fields).await?;
  }
  Ok(landed)
}

/// Land each message into the target, in order, and count the ones stored. `mention_id` names the one message the
/// reopen's mention request carries, which lands as a mention; every other lands as a plain arrival. `target` follows
/// the place when it moves (`land_following`).
async fn land_all(
  adapter: &Arc<dyn ThreadAdapter>,
  features: &Arc<FeatureContext>,
  target: &mut Target,
  origin: &Value,
  messages: &[ThreadMessage],
  mention_id: Option<&str>,
) -> Result<usize, ThreadReplyError> {
  let mut landed = 0;
  for message in messages {
    if land_following(adapter, features, target, origin, message, mention_id).await?.is_some() {
      landed += 1;
    }
  }
  Ok(landed)
}

/// The places of every listened thread of the platform, for the connect-time walk (`catch_up_retry`). Each thread
/// listener file names its session and its thread; an archived session takes nothing. A channel's file is the channel's
/// own catch-up (`listener_intake` in the platform crate).
pub fn thread_places(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
) -> Result<Vec<Place>, ThreadReplyError> {
  let platform = adapter.platform();
  let home = arrival::home_of(&handles.features)?;
  let mut places = Vec::new();
  for (key, file) in listener_files::list_listeners(&home, platform.name)? {
    let Some(origin) = (platform.listener.origin_of_key)(&key) else {
      continue;
    };
    let (adapter, handles) = (Arc::clone(adapter), Arc::clone(handles));
    let session_id = file.session_id.clone();
    places.push(Place::new(key, file.session_id, move || {
      let (adapter, handles) = (Arc::clone(&adapter), Arc::clone(&handles));
      let (session_id, origin) = (session_id.clone(), origin.clone());
      Box::pin(async move { catch_up_thread(&adapter, &handles, &session_id, &origin, None).await })
    }));
  }
  Ok(places)
}

/// Catch one reopened thread place up. `mention_id` is the id of the message the reopen's mention request names. Returns
/// the count of messages landed.
pub async fn catch_up_reopened_place(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  session_id: &str,
  place: &HeldPlace,
  mention_id: Option<&str>,
) -> Result<usize, ThreadReplyError> {
  let Some(origin) = &place.origin else {
    return Ok(0);
  };
  catch_up_thread(adapter, handles, session_id, origin, mention_id).await
}

/// Log a place whose reopen catch-up failed, so the session's other places still catch up.
pub fn log_reopen_failure(
  platform: &ThreadPlatform,
  session_id: &str,
  place: &str,
  error: &dyn Display,
) {
  let event = format!("{}_reopen_catch_up_failed", platform.name);
  tracing::warn!(%event, session = session_id, place, error = %error);
}

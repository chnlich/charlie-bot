//! The catch-up of a listened thread from its read point: the connect-time walk over the thread listener files, the
//! walk of one reopened session, and the catch-up one thread gets. A catch-up reads the thread, lands the messages
//! above the read point that the listener takes, and arms the session's wake once per batch.

use std::sync::Arc;

use charliebot_services::FeatureContext;
use charliebot_session_api::Handles;
use charliebot_store::ChatEvent;
use charliebot_store::listener_files;
use charliebot_store::metadata::UtcDateTime;
use serde_json::Value;

use crate::archive_policy;
use crate::listener::arrival::{self, Target, id_after};
use crate::listener::policy::USE_SUMMON_ROSTER_GATE;
use crate::listener::skip_log::{self, Refusal};
use crate::thread_base::{
  ThreadAdapter, ThreadPlatform, ThreadReplyError, archived_for_follow, arm_follow_trigger, follow_wake_label,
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

/// Whether the listener takes `message` for its session. In a thread that an `@` opened, the roster decides (fork 1,
/// one switch point). Every other new message the listener takes, except the session's own posts, which the bot's
/// identity also marks when they predate the session record.
pub async fn takes(
  adapter: &dyn ThreadAdapter,
  roster_gated: bool,
  session_id: &str,
  message: &ThreadMessage,
) -> Result<bool, ThreadReplyError> {
  if roster_gated {
    return Ok(message.eligible);
  }
  Ok(!arrival::is_own_post(adapter, session_id, message).await?)
}

/// Whether the session's listener of this thread is gated by the roster: the thread is the one the session's `@`
/// opened, and fork 1 keeps the roster for it (`USE_SUMMON_ROSTER_GATE`).
pub fn roster_gated(platform: &ThreadPlatform, origin_of_session: Option<&Value>, origin: &Value) -> bool {
  USE_SUMMON_ROSTER_GATE
    && origin_of_session.is_some_and(|stored| (platform.listener.key_of)(stored) == (platform.listener.key_of)(origin))
}

/// Whether the listener `target` names gates its messages by the roster for `origin`: only a thread listener whose
/// session took that thread from its `@` (`roster_gated`).
pub async fn gated_target(
  features: &FeatureContext,
  platform: &ThreadPlatform,
  target: &Target,
  origin: &Value,
) -> Result<bool, ThreadReplyError> {
  if !target.thread {
    return Ok(false);
  }
  let meta = features.store.get_session(&target.session_id).await?.ok_or_else(|| {
    ThreadReplyError::failure(format!("the listener names session {} which is missing", target.session_id))
  })?;
  Ok(roster_gated(platform, meta.extra(platform.origin_field), origin))
}

/// Log why the listener of `target` refuses `message` for its sender: a roster-gated thread admits the roster's messages
/// only. A post the bot wrote is no refusal of a sender, so it is not logged: a session's own post, another session's
/// post, and a post by the bot's identity that predates the session record.
pub async fn log_roster_refusal(
  adapter: &dyn ThreadAdapter,
  target: &Target,
  message: &ThreadMessage,
) -> Result<(), ThreadReplyError> {
  if adapter.own_post_session(message)?.is_some() || adapter.is_bot_post(message).await? {
    return Ok(());
  }
  skip_log::log(adapter.platform(), &target.session_id, &target.key, &message.id, Refusal::SenderNotOnRoster);
  Ok(())
}

/// Land one message into its target when the listener takes it: the take rule passes, and the session takes inbound (an
/// archived session takes nothing). Returns the appended event, or None when nothing was stored.
pub async fn land_taken(
  adapter: &Arc<dyn ThreadAdapter>,
  features: &Arc<FeatureContext>,
  target: &Target,
  origin: &Value,
  message: &ThreadMessage,
  gated: bool,
) -> Result<Option<ChatEvent>, ThreadReplyError> {
  if !takes(adapter.as_ref(), gated, &target.session_id, message).await? {
    log_roster_refusal(adapter.as_ref(), target, message).await?;
    return Ok(None);
  }
  if !archive_policy::record_inbound(features, &target.session_id).await? {
    skip_log::log(adapter.platform(), &target.session_id, &target.key, &message.id, Refusal::SessionArchived);
    return Ok(None);
  }
  arrival::land(adapter, features, target, origin, message, None).await
}

/// Land one chat message that reached a listened place: the listener `resolve` finds for `origin` (the thread's, else
/// the channel's) takes it, and the session's wake is armed once it is stored. Returns the session that took it, or None
/// when no listened place names it or the listener takes nothing. The platform's own event shape is read by its intake;
/// the decision and the store are the same on every platform.
pub async fn accept_arrival(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  origin: &Value,
  message: &ThreadMessage,
) -> Result<Option<String>, ThreadReplyError> {
  let features = &handles.features;
  let platform = adapter.platform();
  let Some(target) = arrival::resolve(features, platform, origin)? else {
    return Ok(None);
  };
  let gated = gated_target(features, platform, &target, origin).await?;
  if land_taken(adapter, features, &target, origin, message, gated).await?.is_none() {
    return Ok(None);
  }
  let log_fields = adapter.log_fields(&adapter.address_of(origin));
  arm_follow_trigger(platform, handles, &target.session_id, &log_fields).await?;
  Ok(Some(target.session_id))
}

/// Catch the thread `origin` names up into `session_id` through the session's own thread listener file. A session that
/// no longer listens to that thread lands nothing (`catch_up_target`).
pub async fn catch_up_thread(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  session_id: &str,
  origin: &Value,
) -> Result<usize, ThreadReplyError> {
  let features = &handles.features;
  let Some(target) = arrival::thread_target(features, adapter.platform(), origin, session_id)? else {
    return Ok(0);
  };
  catch_up_target(adapter, handles, &target, origin).await
}

/// Catch the thread `origin` names up into the listener `target` names: read the thread, land the messages above its
/// read point that the listener takes, and arm the session's wake at the batch they form. Returns the count of messages
/// landed. An archived session, a thread outside the window, and a gated thread whose wake the colleague gate refuses
/// land nothing.
pub async fn catch_up_target(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  target: &Target,
  origin: &Value,
) -> Result<usize, ThreadReplyError> {
  let features = &handles.features;
  let platform = adapter.platform();
  let session_id = target.session_id.as_str();
  let Some(meta) = features.store.get_session(session_id).await? else {
    return Ok(0);
  };
  if archived_for_follow(features, &meta).await? {
    return Ok(0);
  }
  let config = features.config.get().map_err(ThreadReplyError::failure)?;
  let messages = adapter.read_thread(origin, &config).await.map_err(ThreadReplyError::failure)?;
  let now_millis = (UtcDateTime::now().into_inner().unix_timestamp_nanos() / 1_000_000) as i64;
  if !in_window(platform, &messages, now_millis) {
    return Ok(0);
  }
  let log_fields = adapter.log_fields(&adapter.address_of(origin));
  let gated = target.thread && roster_gated(platform, meta.extra(platform.origin_field), origin);
  let read_point = arrival::read_point_of(features, platform, target)?;
  let mut unread = Vec::new();
  for message in messages {
    let above = read_point.as_deref().is_none_or(|point| id_after(platform, &message.id, point));
    if !above {
      continue;
    }
    if takes(adapter.as_ref(), gated, session_id, &message).await? {
      unread.push(message);
    } else {
      log_roster_refusal(adapter.as_ref(), target, &message).await?;
    }
  }
  if unread.is_empty() {
    return Ok(0);
  }
  if gated
    && !charliebot_services::colleague_gate::admits_wake(features, session_id, &follow_wake_label(platform)).await
  {
    let event = format!("{}_follow_backfill_not_admitted", platform.name);
    tracing::info!(%event, session = session_id, thread = %log_fields);
    return Ok(0);
  }
  if !archive_policy::record_inbound(features, session_id).await? {
    for message in &unread {
      skip_log::log(platform, session_id, &target.key, &message.id, Refusal::SessionArchived);
    }
    let event = format!("{}_follow_skipped_archived", platform.name);
    tracing::info!(%event, session = session_id, thread = %log_fields);
    return Ok(0);
  }
  let landed = land_all(adapter, features, target, origin, &unread).await?;
  if landed > 0 {
    arm_follow_trigger(platform, handles, session_id, &log_fields).await?;
  }
  Ok(landed)
}

/// Land each message into the target, in order, and count the ones stored.
pub async fn land_all(
  adapter: &Arc<dyn ThreadAdapter>,
  features: &Arc<FeatureContext>,
  target: &Target,
  origin: &Value,
  messages: &[ThreadMessage],
) -> Result<usize, ThreadReplyError> {
  let mut landed = 0;
  for message in messages {
    if arrival::land(adapter, features, target, origin, message, None).await?.is_some() {
      landed += 1;
    }
  }
  Ok(landed)
}

/// Catch every listened thread of the platform up on a socket connection. Each thread listener file names its session
/// and its thread; an archived session is skipped, and a failing thread is logged and skipped. Returns the count of
/// threads that landed messages. A channel's file is the channel's own catch-up (`listener_intake` in the platform
/// crate).
pub async fn catch_up_listened_threads(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
) -> Result<usize, ThreadReplyError> {
  let features = &handles.features;
  let platform = adapter.platform();
  let home = arrival::home_of(features)?;
  let mut landed_threads = 0;
  for (key, file) in listener_files::list_listeners(&home, platform.name)? {
    let Some(origin) = (platform.listener.origin_of_key)(&key) else {
      continue;
    };
    match catch_up_thread(adapter, handles, &file.session_id, &origin).await {
      Ok(0) => {}
      Ok(_) => landed_threads += 1,
      Err(error) => {
        let event = format!("{}_follow_backfill_thread_failed", platform.name);
        tracing::warn!(%event, session = %file.session_id, error = %error);
      }
    }
  }
  Ok(landed_threads)
}

/// Catch the reopened session's listened thread up, when it listens to one thread of the platform. Its origin comes
/// from its listener file. Returns the count of messages landed.
pub async fn catch_up_reopened_thread(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  session_id: &str,
) -> Result<usize, ThreadReplyError> {
  let features = &handles.features;
  let platform = adapter.platform();
  let home = arrival::home_of(features)?;
  let Some(origin) = arrival::listened_origin(platform, &home, session_id)? else {
    return Ok(0);
  };
  catch_up_thread(adapter, handles, session_id, &origin).await
}

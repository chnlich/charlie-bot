//! A session's own thread, and what it decides for an archived listening session. A thread is a session's own when the
//! listener file that resolves for it is the thread's own, or when the thread holds a post of the session. An archived
//! session that listens to a whole channel is reopened only from its own threads: an `@` anywhere else in the channel
//! takes the summon path, as in a channel nobody listens to (`takes_mention`), and the operator's message without an `@`
//! reopens it in its own thread (`operator_dm::reopen_for_operator`). A live session takes both as any listened message, with no thread read.

use std::sync::Arc;

use charliebot_services::FeatureContext;
use charliebot_session_api::Handles;
use serde_json::Value;

use crate::listener::arrival::{self, Target};
use crate::listener::place::listener_hook;
use crate::listener::{backfill, post_heirs, reopen};
use crate::thread_base::{ThreadAdapter, ThreadReplyError, archived_for_follow};
use crate::thread_message::ThreadMessage;

/// Whether the thread of `message`, which lands in `target`, is the target session's own.
pub(crate) async fn is_own_thread(
  adapter: &Arc<dyn ThreadAdapter>,
  features: &FeatureContext,
  target: &Target,
  origin: &Value,
  message: &ThreadMessage,
) -> Result<bool, ThreadReplyError> {
  if target.thread {
    return Ok(true);
  }
  // A top-level message starts its thread, so the thread holds no earlier post, and a platform that creates a thread
  // later has none to read yet.
  if adapter.platform().id_key.bare(&message.id) == target.read_key {
    return Ok(false);
  }
  let config = features.config.get().map_err(ThreadReplyError::failure)?;
  for post in adapter.read_thread(origin, &config).await.map_err(ThreadReplyError::failure)? {
    if let Some(poster) = adapter.own_post_session(&post)?
      && post_heirs::is_own(features, &poster, &target.session_id)?
    {
      return Ok(true);
    }
  }
  Ok(false)
}

/// Whether the listener of `target` takes this `@`. It does not when its session is archived and the thread is not the
/// session's own: the `@` then takes the summon path. A repeat of a mention the session already holds stays with it, so
/// it opens no second session.
pub(crate) async fn takes_mention(
  adapter: &Arc<dyn ThreadAdapter>,
  features: &FeatureContext,
  target: &Target,
  origin: &Value,
  mention: &ThreadMessage,
) -> Result<bool, ThreadReplyError> {
  let Some(meta) = features.store.get_session(&target.session_id).await? else {
    return Ok(true);
  };
  if !archived_for_follow(features, &meta).await?
    || arrival::stored_arrival(features, adapter.platform(), &target.session_id, &mention.id)?
      .is_some()
  {
    return Ok(true);
  }
  is_own_thread(adapter, features, target, origin, mention).await
}

/// The listener that takes the `@`, or None when the summon path takes it.
pub(crate) async fn resolve_mention(
  adapter: &Arc<dyn ThreadAdapter>,
  features: &FeatureContext,
  origin: &Value,
  mention: &ThreadMessage,
) -> Result<Option<Target>, ThreadReplyError> {
  loop {
    let Some(target) = arrival::resolve(features, adapter.platform(), origin)? else {
      return Ok(None);
    };
    let takes = takes_mention(adapter, features, &target, origin, mention).await?;
    // The place can move while the thread is read: the session that holds it now judges the `@`.
    if !arrival::has_moved(features, adapter.platform(), origin, &target)? {
      return Ok(takes.then_some(target));
    }
  }
}

/// The reopened session's catch-up before a message moves a read point: its listened places through the platform's
/// reopen hook (`ListenerPlatform::session_reopened`), then the message's thread. A channel's catch-up reads only the threads its history
/// window shows, so it can pass over an older thread of the session. `request_id` is the request the reopen ran under:
/// a mention's names the message that mentioned the bot, which the catch-up then stores as the mention it is.
pub(crate) async fn catch_up_reopened(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  target: &Target,
  origin: &Value,
  request_id: &str,
) -> Result<(), ThreadReplyError> {
  let platform = adapter.platform();
  let hook = listener_hook(&handles.features, platform.name)?;
  hook.session_reopened(&target.session_id, request_id).await.map_err(ThreadReplyError::failure)?;
  if !target.thread {
    let mention_id = reopen::mention_request_message(platform.name, request_id);
    backfill::catch_up_target(adapter, handles, target, origin, mention_id).await?;
  }
  Ok(())
}

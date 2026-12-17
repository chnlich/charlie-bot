//! An `@` in a listened place: the mention lands in the listening session like any message, and a person's mention
//! starts the session's round at once. No new session opens, and the reply goes to the mention's own thread.

use std::sync::Arc;

use charliebot_session_api::Handles;
use charliebot_store::ChatEvent;
use charliebot_store::metadata::SessionStatus;
use serde_json::{Value, json};

use crate::archive_policy;
use crate::listener::arrival::{self, Target};
use crate::thread_base::{
  ThreadAdapter, ThreadPlatform, ThreadReplyError, archived_for_follow, arm_follow_trigger,
  cancel_armed_follow_triggers,
};
use crate::thread_entry::{self, spawn_logged};
use crate::thread_message::ThreadMessage;

/// Take one `@` into the listening session of `target`. An archived session reopens first, as an `@` reopens a session
/// that a summon opened. A person's mention cancels the batch that is armed and starts a round now, after the mention's
/// `eyes` reaction; a bot's mention joins the batch like the messages around it. The stored mention names the sender's
/// role. Returns the mention's stored event, or None when the session took nothing: a repeat of a mention it already
/// holds, or a mention that another event of the same `@` landed first.
pub async fn take_mention(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  target: &Target,
  origin: &Value,
  mention: &ThreadMessage,
) -> Result<Option<ChatEvent>, ThreadReplyError> {
  let features = &handles.features;
  let platform = adapter.platform();
  let session_id = target.session_id.as_str();
  // A repeat of a mention the session already holds takes nothing, so an archived session that has since closed is not
  // reopened for it.
  let held = arrival::stored_arrival(features, platform, session_id, &mention.id)?;
  if held.is_some_and(|event| {
    event.to_value()[platform.name][arrival::LISTENER_ARRIVAL].as_str()
      == Some(arrival::ARRIVAL_MENTION)
  }) {
    return Ok(None);
  }
  let request_id = format!("{}-mention:{}", platform.name, mention.id);
  let stored = if reopen_if_archived(handles, session_id, &request_id).await? {
    // The reopened session takes the unread messages above its read points first. The mention moves a read point, so a
    // message left below it would never be read. The catch-up lands the mention too when the place holds it, so the
    // mention is then read from the log, whichever of the two stored it.
    catch_up_reopened(handles, platform, session_id).await?;
    arrival::stored_arrival(features, platform, session_id, &mention.id)?
  } else {
    if !archive_policy::record_inbound(features, session_id).await? {
      return Ok(None);
    }
    arrival::land(adapter, features, target, origin, mention, true).await?
  };
  let Some(stored) = stored else {
    return Ok(None);
  };
  let log_fields = adapter.log_fields(&adapter.address_of(origin));
  if mention.bot_id.is_some() {
    arm_follow_trigger(platform, handles, session_id, &log_fields).await?;
    return Ok(Some(stored));
  }
  let cancelled = cancel_armed_follow_triggers(platform, handles, session_id).await?;
  if cancelled > 0 {
    let event = format!("{}_follow_trigger_cancelled_for_mention", platform.name);
    tracing::info!(%event, session = session_id, cancelled);
  }
  let event_id = stored.get("id").and_then(|id| id.as_str()).unwrap_or_default().to_string();
  let content =
    stored.get("content").and_then(|content| content.as_str()).unwrap_or_default().to_string();
  thread_entry::spawn_master_wake(
    handles,
    format!("{}-mention-round-{session_id}", platform.name),
    session_id,
    &content,
    &event_id,
    platform.display_name,
  );
  let mut block = adapter.address_of(origin);
  block[platform.mention_key] = json!(mention.id);
  let adapter_for_ack = Arc::clone(adapter);
  spawn_logged(format!("{}-ack-{session_id}", platform.name), async move {
    adapter_for_ack.add_ack(&block).await
  });
  Ok(Some(stored))
}

/// The reopened session's catch-up of its listened places, run before the mention moves a read point: the platform's
/// reopen hook (`ListenerPlatform::session_reopened`), the same catch-up the reopen starts in the background.
async fn catch_up_reopened(
  handles: &Arc<Handles>,
  platform: &ThreadPlatform,
  session_id: &str,
) -> Result<(), ThreadReplyError> {
  let features = &handles.features;
  let hook = features
    .hooks
    .listener_platforms()
    .find(|(name, _)| *name == platform.name)
    .map(|(_, hook)| hook)
    .ok_or_else(|| {
      ThreadReplyError::failure(format!("no {} listener hook is registered", platform.name))
    })?;
  hook.session_reopened(session_id).await.map_err(ThreadReplyError::failure)
}

/// Reopen an archived session for an `@` in its listened place, the steps a summon takes (`accept_summon`): a session
/// archived itself is unarchived, and the chain of the input reopens, an archived ancestor's included. Returns whether
/// the session was archived. A session whose chain is open is left as it is.
async fn reopen_if_archived(
  handles: &Arc<Handles>,
  session_id: &str,
  request_id: &str,
) -> Result<bool, ThreadReplyError> {
  let features = &handles.features;
  let Some(meta) = features.store.get_session(session_id).await? else {
    return Ok(false);
  };
  if !archived_for_follow(features, &meta).await? {
    return Ok(false);
  }
  if meta.status == SessionStatus::Archived {
    features.store.unarchive_session(session_id).await?;
    features.store.broadcast_task_tree_changed(session_id).await?;
  }
  archive_policy::write_binding_policy(features, session_id).await?;
  let dispatcher = &handles.tasks.dispatch;
  dispatcher.reopen_chain_for_input(session_id, request_id, "listened place mention").await?;
  Ok(true)
}

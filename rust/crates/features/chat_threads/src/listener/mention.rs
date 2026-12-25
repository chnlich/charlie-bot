//! An `@` in a listened place: the mention lands in the listening session like any message, and a person's mention
//! starts the session's round at once. No new session opens, and the reply goes to the mention's own thread.

use std::sync::Arc;

use charliebot_session_api::Handles;
use charliebot_store::ChatEvent;
use charliebot_store::CompactValue;
use serde_json::{Value, json};

use crate::archive_policy;
use crate::listener::arrival::{self, Target};
use crate::listener::own_thread;
use crate::listener::reopen::{mention_request_id, reopen_if_archived};
use crate::thread_base::{
  ThreadAdapter, ThreadReplyError, arm_follow_trigger, cancel_armed_follow_triggers,
};
use crate::thread_entry::{self, spawn_logged};
use crate::thread_message::ThreadMessage;

/// Take one `@` into the listening session of `target`. An archived session reopens first, as an `@` reopens a session
/// that a summon opened. A person's mention cancels the batch that is armed and starts a round now, after the mention's
/// `eyes` reaction; a bot's mention joins the batch like the messages around it. The stored mention names the sender's
/// role. A place that moves while the mention is on its way takes it in the session that holds it then. Returns the
/// session and the mention's stored event, or None when the session took nothing: a repeat of a mention it already
/// holds, or a mention that another event of the same `@` landed first.
pub async fn take_mention(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  target: &Target,
  origin: &Value,
  mention: &ThreadMessage,
) -> Result<Option<(String, ChatEvent)>, ThreadReplyError> {
  let features = &handles.features;
  let platform = adapter.platform();
  let mut target = target.clone();
  loop {
    if let Some(stored) = take_into(adapter, handles, &target, origin, mention).await? {
      return Ok(Some((target.session_id, stored)));
    }
    if !arrival::has_moved(features, platform, origin, &target)? {
      return Ok(None);
    }
    let Some(now) = arrival::resolve(features, platform, origin)? else {
      return Ok(None);
    };
    target = now;
  }
}

async fn take_into(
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
    let block = event.get(platform.name);
    block.and_then(|block| block.get(arrival::LISTENER_ARRIVAL)).and_then(CompactValue::as_str)
      == Some(arrival::ARRIVAL_MENTION)
  }) {
    return Ok(None);
  }
  let request_id = mention_request_id(platform.name, &mention.id);
  let stored = if reopen_if_archived(handles, session_id, &request_id, true, || {
    arrival::has_moved(features, platform, origin, target)
  })
  .await?
  {
    // The reopened session takes the unread messages above its read points first. The mention moves a read point, so a
    // message left below it would never be read. The catch-up lands the mention too when the place holds it — as the
    // mention it is, since the reopen's request id names it — so the mention is then read from the log, whichever of the
    // two stored it.
    own_thread::catch_up_reopened(adapter, handles, target, origin, &request_id).await?;
    match arrival::stored_arrival(features, platform, session_id, &mention.id)? {
      stored @ Some(_) => stored,
      None => arrival::land(adapter, features, target, origin, mention, true).await?,
    }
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

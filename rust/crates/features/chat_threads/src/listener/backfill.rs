//! The catch-up of listened threads: the connect-time backfill over the listener files, and the catch-up one thread gets
//! when a message reaches it. A catch-up reads the thread above its read point, stores what is new in the listening
//! session, and arms that session's wake once per batch.

use std::sync::Arc;

use charliebot_registry::FeatureContext;
use charliebot_store::listener_files;
use serde_json::Value;

use crate::archive_policy;
use crate::listener::arrival::{self, id_after};
use crate::thread_base::{ThreadAdapter, ThreadReplyError, archived_for_follow, arm_follow_trigger, follow_wake_label};
use crate::thread_message::ThreadMessage;

/// Catch up every listened thread of the platform on a socket connection (`backfill_followed_threads`). Each listener file
/// names its session and its thread; an archived session is skipped, and a failing thread is logged and skipped. Returns
/// the count of sessions whose wake was armed.
pub async fn backfill_threads(
  adapter: &Arc<dyn ThreadAdapter>,
  features: &Arc<FeatureContext>,
) -> Result<usize, ThreadReplyError> {
  let platform = adapter.platform();
  let home = arrival::home_of(features)?;
  let mut armed = 0;
  for (key, file) in listener_files::list_listeners(&home, platform.name)? {
    // A channel's place has no thread origin; its catch-up is the channel listener's own path.
    let Some(origin) = (platform.listener.origin_of_key)(&key) else {
      continue;
    };
    let Some(meta) = features.store.get_session(&file.session_id).await? else {
      continue;
    };
    if archived_for_follow(features, &meta).await? {
      let event = format!("{}_follow_skipped_archived", platform.name);
      tracing::info!(%event, session = %meta.id);
      continue;
    }
    match catch_up(adapter, features, &file.session_id, &origin).await {
      Ok(true) => armed += 1,
      Ok(false) => {}
      Err(error) => {
        let event = format!("{}_follow_backfill_thread_failed", platform.name);
        tracing::warn!(%event, session = %file.session_id, error = %error);
      }
    }
  }
  if armed > 0 {
    let event = format!("{}_follow_backfill_armed", platform.name);
    tracing::info!(%event, sessions = armed);
  }
  Ok(armed)
}

/// Catch one listened thread up into its session: read the thread above its read point, store the eligible messages, and
/// arm the session's wake at the first of them. Returns whether a wake was armed. A session the thread's wake rules
/// refuse stores nothing.
pub async fn catch_up(
  adapter: &Arc<dyn ThreadAdapter>,
  features: &Arc<FeatureContext>,
  session_id: &str,
  origin: &Value,
) -> Result<bool, ThreadReplyError> {
  let platform = adapter.platform();
  let config = features.config.get().map_err(ThreadReplyError::failure)?;
  let read_point = arrival::read_point(features, platform, origin)?;
  let unread: Vec<ThreadMessage> = adapter
    .read_eligible(origin, &config)
    .await?
    .into_iter()
    .filter(|message| read_point.as_deref().is_none_or(|point| id_after(platform, &message.id, point)))
    .collect();
  let Some(first) = unread.first() else {
    return Ok(false);
  };
  let first_id = first.id.clone();
  let log_fields = adapter.log_fields(&adapter.address_of(origin));
  if !charliebot_registry::colleague_gate::admits_wake(features, session_id, &follow_wake_label(platform, &first_id))
    .await
  {
    let event = format!("{}_follow_backfill_not_admitted", platform.name);
    tracing::info!(%event, session = session_id, thread = %log_fields);
    return Ok(false);
  }
  if !archive_policy::record_inbound(features, session_id).await? {
    let event = format!("{}_follow_skipped_archived", platform.name);
    tracing::info!(%event, session = session_id, thread = %log_fields);
    return Ok(false);
  }
  let stored = arrival::store_messages(adapter, features, session_id, origin, &unread).await?;
  if stored.is_empty() {
    return Ok(false);
  }
  Ok(arm_follow_trigger(platform, features, session_id, &first_id, &log_fields).await?.is_some())
}

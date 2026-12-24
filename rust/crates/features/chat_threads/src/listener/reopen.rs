//! Reopening an archived session for a message in its listened place: the `@` path's steps — unarchive the session
//! and reopen its archived ancestors, keep its archive mode, catch its listened places up — shared by the mention
//! take (`mention`), the operator-DM reopen (`operator_dm`) and the reconnect catch-up (`backfill`).

use std::sync::Arc;

use charliebot_session_api::Handles;
use charliebot_store::metadata::SessionStatus;

use crate::archive_policy;
use crate::thread_base::{ThreadPlatform, ThreadReplyError, archived_for_follow};

/// The request id a mention's reopen runs under: `"{platform}-mention:{message_id}"`. The reopen catch-up reads the
/// message id back out of it (`mention_request_message`), so a catch-up that stores the message first stores it as the
/// mention it is.
pub(crate) fn mention_request_id(platform_name: &str, message_id: &str) -> String {
  format!("{platform_name}-mention:{message_id}")
}

/// The message id `request_id` names when it is `platform_name`'s mention request, else None.
pub(crate) fn mention_request_message<'a>(
  platform_name: &str,
  request_id: &'a str,
) -> Option<&'a str> {
  request_id.strip_prefix(platform_name)?.strip_prefix("-mention:").filter(|id| !id.is_empty())
}

/// The reopened session's catch-up of its listened places, run before the message moves a read point: the platform's
/// reopen hook (`ListenerPlatform::session_reopened`), the same catch-up the reopen starts in the background.
/// `request_id` is the request the reopen ran under.
pub(crate) async fn catch_up_reopened(
  handles: &Arc<Handles>,
  platform: &ThreadPlatform,
  session_id: &str,
  request_id: &str,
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
  hook.session_reopened(session_id, request_id).await.map_err(ThreadReplyError::failure)
}

/// Reopen an archived session for a message in its listened place, the steps a summon takes (`accept_summon`): a
/// session archived itself is unarchived, and the chain of the input reopens, an archived ancestor's included.
/// `bind_archive_policy` rewrites the session's archive mode to the configured one, as an `@` binds it; the operator-DM
/// reopen keeps the mode. Returns whether the session was archived. A session whose chain is open is left as it is, and
/// so is one whose place `lost` reports moved away: it is asked after the session is seen archived, so an elone's source
/// never reopens.
pub(crate) async fn reopen_if_archived(
  handles: &Arc<Handles>,
  session_id: &str,
  request_id: &str,
  bind_archive_policy: bool,
  lost: impl Fn() -> Result<bool, ThreadReplyError>,
) -> Result<bool, ThreadReplyError> {
  let features = &handles.features;
  let Some(meta) = features.store.get_session(session_id).await? else {
    return Ok(false);
  };
  if !archived_for_follow(features, &meta).await? || lost()? {
    return Ok(false);
  }
  if meta.status == SessionStatus::Archived {
    features.store.unarchive_session(session_id).await?;
    features.store.broadcast_task_tree_changed(session_id).await?;
  }
  if bind_archive_policy {
    archive_policy::write_binding_policy(features, session_id).await?;
  }
  let dispatcher = &handles.tasks.dispatch;
  dispatcher.reopen_chain_for_input(session_id, request_id, "listened place message").await?;
  Ok(true)
}

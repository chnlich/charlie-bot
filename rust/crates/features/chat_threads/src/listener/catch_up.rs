//! The catch-up rules every platform's channel listener shares: the backfill window and its read-point floor, the archive
//! gate, the listeners a connect walks, and the threads a channel's window covers. A platform's catch-up reads its own
//! history and lands its own posts; the rules here decide what that history is read from and which listener owns each
//! thread.

use std::collections::BTreeSet;
use std::sync::Arc;

use charliebot_services::FeatureContext;
use charliebot_session_api::Handles;
use charliebot_store::listener_files::{self, ListenerFile};
use charliebot_store::metadata::UtcDateTime;
use serde_json::Value;

use crate::listener::arrival;
use crate::listener::backfill::{self, BACKFILL_WINDOW_MILLIS};
use crate::thread_base::{ThreadAdapter, ThreadReplyError, archived_for_follow};
use crate::thread_entry::ThreadPlatform;

/// The current time in milliseconds, the unit the window and the read points share.
pub fn now_millis() -> i64 {
  (UtcDateTime::now().into_inner().unix_timestamp_nanos() / 1_000_000) as i64
}

/// The oldest time a backfill counts: the last 7 days.
pub fn window_start(now_millis: i64) -> i64 {
  now_millis - BACKFILL_WINDOW_MILLIS
}

/// The oldest time a channel's history is read from: the window's start, or the top-level read point when it is older.
pub fn floor_millis(platform: &ThreadPlatform, file: &ListenerFile, window_start: i64) -> i64 {
  file
    .read_points
    .get("")
    .and_then(|point| platform.id_key.epoch_millis(point))
    .map_or(window_start, |point| point.min(window_start))
}

/// The channel listeners of a platform: every listener whose file key names a channel rather than a thread.
pub fn channel_listeners(
  features: &FeatureContext,
  platform: &ThreadPlatform,
) -> Result<Vec<(String, ListenerFile)>, ThreadReplyError> {
  let home = arrival::home_of(features)?;
  Ok(
    listener_files::list_listeners(&home, platform.name)?
      .into_iter()
      .filter(|(key, _)| (platform.listener.origin_of_key)(key).is_none())
      .collect(),
  )
}

/// Whether a channel listener's session takes catch-up: the session exists and is not archived. An archived session is
/// logged and skipped, and so is a session that no longer exists.
pub async fn takes_catch_up(
  features: &FeatureContext,
  platform: &ThreadPlatform,
  key: &str,
  file: &ListenerFile,
) -> Result<bool, ThreadReplyError> {
  let Some(meta) = features.store.get_session(&file.session_id).await? else {
    return Ok(false);
  };
  if archived_for_follow(features, &meta).await? {
    let event = format!("{}_follow_skipped_archived", platform.name);
    tracing::info!(%event, session = %file.session_id, place = key);
    return Ok(false);
  }
  Ok(true)
}

/// The catch-up of the threads a channel's window covers. `threads` holds the thread ids the window found, and the
/// listener file's taken replies add theirs. Each thread catches up from its own read point, but only when its own
/// listener is this channel's: a thread with a listener of its own is that listener's to catch up. `origin_of` builds
/// the thread's origin in the platform's stored shape. Returns the count of messages landed.
pub async fn catch_up_threads(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  platform: &ThreadPlatform,
  key: &str,
  file: &ListenerFile,
  mut threads: BTreeSet<String>,
  origin_of: impl Fn(&str) -> Value,
) -> Result<usize, ThreadReplyError> {
  let features = &handles.features;
  threads.extend(arrival::threads_with_taken_replies(file));
  let mut landed = 0;
  for thread in threads {
    let origin = origin_of(&thread);
    let Some(target) = arrival::resolve(features, platform, &origin)? else {
      continue;
    };
    if target.key != key {
      continue;
    }
    landed += backfill::catch_up_target(adapter, handles, &target, &origin).await?;
  }
  Ok(landed)
}

//! What a saved self-archive request still waits for from the user. A user-approved session waits until its activity is
//! read. One that archives by `self` and handed the user a page or document also stays open until [`READING_HOLD`] has
//! passed since the later of the deciding run's end and the user's last opening.

use charliebot_core::event_types;
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_services::caller_identity::CallerIdentity;
use charliebot_store::compact::CompactValue;
use charliebot_store::metadata::{SessionMetadata, TaskApprover};
use charliebot_store::{Store, StoreError, StoreResult};
use serde_json::{Value, json};
use time::Duration;

use crate::session_archive::{self, ArchiveMode, inbound_at_of, mode_of};

/// The archive body and close-request event field of an own-task archive the user asked for; absent when false.
pub const USER_FINISHED_FIELD: &str = "user_finished";

/// The archive answer's `pending` text for a session that waits for the user's view.
pub const PENDING_UNTIL_USER_VIEW: &str = "closes when the user opens this session";

/// The archive answer's `pending` text for a session under the reading hold.
pub const PENDING_UNDER_READING_HOLD: &str = "closes when the user archives this session, or once the activity is \
  read and 48 hours have passed since the later of this run's end and the user's last opening";

/// How long a held session stays open after the user last opened it.
pub const READING_HOLD: Duration = Duration::hours(48);

/// Whether the user approves the session's close.
pub fn user_approves(meta: &SessionMetadata) -> bool {
  meta.task.as_ref().map_or(TaskApprover::User, |task| task.approver) == TaskApprover::User
}

/// Whether the reading hold covers a close request of the session. `user_finished` is the request's statement that the
/// user is done reading.
pub fn covers(
  meta: &SessionMetadata,
  page_handed_over: bool,
  user_finished: bool,
) -> StoreResult<bool> {
  Ok(
    page_handed_over
      && !user_finished
      && user_approves(meta)
      && mode_of(meta)? == ArchiveMode::SelfMode,
  )
}

/// Whether a close request still waits for the user. `held` is [`covers`], and `run_ended_at` is the end of the run
/// that made the request. A turn that left only external thread replies marks nothing unread, so without the hold its
/// close does not wait.
pub fn waits(
  meta: &SessionMetadata,
  held: bool,
  run_ended_at: Option<UtcDateTime>,
) -> StoreResult<bool> {
  if !user_approves(meta) {
    return Ok(false);
  }
  if meta.has_unread || !held {
    return Ok(meta.has_unread);
  }
  let Some(ended_at) = run_ended_at else { return Ok(true) };
  let since = inbound_at_of(meta)?.map_or(ended_at, |opened_at| opened_at.max(ended_at));
  Ok(UtcDateTime::now().into_inner() < since.into_inner() + READING_HOLD)
}

/// Record that the user opens the session now, which restarts the hold. Only a session the hold can cover stores it.
pub async fn record_opening(store: &Store, session_id: &str) -> StoreResult<()> {
  let guard = store.control_lock().await;
  let Some(meta) = store.read_metadata_fresh(session_id)? else { return Ok(()) };
  let facts = store.node_facts(session_id)?;
  let task = facts.task()?;
  if task.task_state != "open" || !covers(&meta, task.page_handed_over, false)? {
    return Ok(());
  }
  session_archive::write_inbound_locked(store, &guard, session_id, UtcDateTime::now()).await?;
  Ok(())
}

/// Refuse the user-finished statement unless the session archives itself.
pub(crate) fn require_own_task(
  session_id: &str,
  user_finished: bool,
  caller: &CallerIdentity,
) -> StoreResult<()> {
  let own_task =
    matches!(caller, CallerIdentity::Agent { claims } if claims.session_id == session_id);
  if user_finished && !own_task {
    return Err(StoreError::invalid(
      "--user-finished is valid only when a session archives itself",
    ));
  }
  Ok(())
}

/// Refuse the user-finished statement of a session that holds no user message after a handed-over page.
pub(crate) fn require_user_message(
  store: &Store,
  session_id: &str,
  user_finished: bool,
) -> StoreResult<()> {
  if user_finished && !store.node_facts(session_id)?.task()?.user_spoke_after_page {
    return Err(StoreError::conflict(vec![
      "--user-finished needs a message from the user after the first page or document this session handed over, \
       and this session holds none; request the archive without the flag"
        .to_string(),
    ]));
  }
  Ok(())
}

/// Store the user-finished statement on a close-request event.
pub(crate) fn stamp(event: &mut Value, user_finished: bool) {
  if user_finished {
    event[USER_FINISHED_FIELD] = json!(true);
  }
}

/// The user-finished statement a saved close request holds.
pub(crate) fn saved_user_finished(request: &Value) -> StoreResult<bool> {
  match request.get(USER_FINISHED_FIELD) {
    None => Ok(false),
    Some(value) => value.as_bool().ok_or_else(|| {
      StoreError::new(format!("saved close request {USER_FINISHED_FIELD} must be a boolean"))
    }),
  }
}

/// Whether a saved close request of `owner_run_id` still waits for the user. A held request also waits once a newer
/// run exists: that run voids it.
pub(crate) fn request_waits(
  store: &Store,
  session_id: &str,
  owner_run_id: &str,
  user_finished: bool,
) -> StoreResult<bool> {
  let meta = store
    .read_metadata_fresh(session_id)?
    .ok_or_else(|| StoreError::not_found(format!("session {session_id} not found")))?;
  let page_handed_over = store.node_facts(session_id)?.task()?.page_handed_over;
  let held = covers(&meta, page_handed_over, user_finished)?;
  if held && store.newest_run_record_sync(session_id)?.is_none_or(|run| run.id != owner_run_id) {
    return Ok(true);
  }
  let ended_at = store.read_run_sync(session_id, owner_run_id)?.and_then(|run| run.ended_at);
  waits(&meta, held, ended_at)
}

/// The archive answer while a close request waits, read from the session's metadata as it is on disk now.
pub(crate) fn pending_close_answer(
  store: &Store,
  session_id: &str,
  request_id: &str,
) -> StoreResult<Value> {
  let meta = store.read_metadata_fresh(session_id)?;
  let facts = store.node_facts(session_id)?;
  let task = facts.task()?;
  let user_finished = task.close_requests.iter().any(|request| {
    request.get(event_types::REQUEST_ID).and_then(CompactValue::as_str) == Some(request_id)
      && request.get(USER_FINISHED_FIELD).and_then(CompactValue::as_bool) == Some(true)
  });
  pending_archive_answer(
    meta.as_ref(),
    task.page_handed_over,
    user_finished,
    session_id,
    request_id,
  )
}

/// The archive answer while a close request waits. `meta` is `None` when the session has no metadata file. The CLI's
/// lost-response readback answers through this function too, so each text and its condition have one owner.
pub fn pending_archive_answer(
  meta: Option<&SessionMetadata>,
  page_handed_over: bool,
  user_finished: bool,
  session_id: &str,
  request_id: &str,
) -> StoreResult<Value> {
  if let Some(meta) = meta {
    if covers(meta, page_handed_over, user_finished)? {
      return Ok(json!({"archived": [], "pending": PENDING_UNDER_READING_HOLD}));
    }
    if user_approves(meta) && meta.has_unread {
      return Ok(json!({"archived": [], "pending": PENDING_UNTIL_USER_VIEW}));
    }
  }
  Ok(
    json!({"session_id": session_id, (event_types::REQUEST_ID): request_id, "status": "pending_run_finish"}),
  )
}

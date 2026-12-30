//! What a saved self-archive request still waits for from the user. A user-approved session waits until its activity is
//! read. One that archives by `self` and handed the user a page or document also stays open until the user finishes it:
//! the archive call refuses a request without the user-finished statement, and a saved request without it never closes
//! by itself — it stays pending until the user archives the session or a later run voids it.

use charliebot_core::event_types;
use charliebot_services::caller_identity::CallerIdentity;
use charliebot_services::thread_origin::platform_of;
use charliebot_store::compact::CompactValue;
use charliebot_store::metadata::{SessionMetadata, TaskApprover};
use charliebot_store::{Store, StoreError, StoreResult};
use serde_json::{Value, json};

use crate::session_archive::{ArchiveMode, mode_of};

/// The archive body and close-request event field of an own-task archive the user asked for; absent when false.
pub const USER_FINISHED_FIELD: &str = "user_finished";

/// The archive answer's `pending` text for a session that waits for the user's view.
pub const PENDING_UNTIL_USER_VIEW: &str = "closes when the user opens this session";

/// The archive answer's `pending` text for a session that waits for the user to finish a handed-over page.
pub const PENDING_UNTIL_USER_ARCHIVES: &str =
  "stays open until the user archives this session or a later run requests its archive";

/// The archive refusal of a session that handed the user a page or document without the user-finished statement.
const PAGE_STAYS_OPEN: &str = "this session handed the user a page or document, so it stays open until the user \
  finishes it; store one `read` Waiting on you item that links the page with `charliebot web status set`, end the \
  turn, and request the archive again with --user-finished once the user says they finished reading";

/// [`PAGE_STAYS_OPEN`] as the session's kind reads it: a session a chat thread opened posts the page link in its
/// thread where a web session stores a `read` Waiting on you item.
fn page_stays_open(platform: Option<&'static str>) -> String {
  match platform {
    Some(platform) => format!(
      "this session handed the user a page or document, so it stays open until the user finishes it; post the \
       page link in the session's {platform} thread with `charliebot {platform} reply`, end the turn, and request \
       the archive again with --user-finished once the user says they finished reading"
    ),
    None => PAGE_STAYS_OPEN.to_string(),
  }
}

/// Whether the user approves the session's close.
pub fn user_approves(meta: &SessionMetadata) -> bool {
  meta.task.as_ref().map_or(TaskApprover::User, |task| task.approver) == TaskApprover::User
}

/// Whether the user-finished wait covers a close request of the session: the session handed the user a page or
/// document, the request does not state the user finished, the user approves the session's close, and the session
/// archives by `self`. `user_finished` is the request's statement that the user is done reading.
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

/// Refuse the user-finished statement unless the session archives itself.
pub(crate) fn require_own_task(
  session_id: &str,
  user_finished: bool,
  caller: &CallerIdentity,
) -> StoreResult<()> {
  if user_finished && caller.session_id() != Some(session_id) {
    return Err(StoreError::invalid(
      "--user-finished is valid only when a session archives itself",
    ));
  }
  Ok(())
}

/// Refuse an own-task archive the user-finished wait covers unless the request states the user finished, and refuse
/// that statement until a user message follows the first handed-over page.
pub(crate) fn require_user_done(
  store: &Store,
  session_id: &str,
  meta: &SessionMetadata,
  user_finished: bool,
) -> StoreResult<()> {
  let facts = store.node_facts(session_id)?;
  let task = facts.task()?;
  if user_finished && !task.user_spoke_after_page {
    // The advice must name a request the server accepts.
    let advice = if covers(meta, task.page_handed_over, false)? {
      page_stays_open(platform_of(meta))
    } else {
      "request the archive without the flag".to_string()
    };
    return Err(StoreError::conflict(vec![format!(
      "--user-finished needs a message from the user after the first page or document this session handed over, \
       and this session holds none; {advice}"
    )]));
  }
  if !user_finished && covers(meta, task.page_handed_over, false)? {
    return Err(StoreError::conflict(vec![page_stays_open(platform_of(meta))]));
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

/// Whether a saved close request still waits for the user. A turn that left only external thread replies marks nothing
/// unread, so without the page wait its close does not wait.
pub(crate) fn request_waits(
  store: &Store,
  session_id: &str,
  user_finished: bool,
) -> StoreResult<bool> {
  let meta = store
    .read_metadata_fresh(session_id)?
    .ok_or_else(|| StoreError::not_found(format!("session {session_id} not found")))?;
  let page_handed_over = store.node_facts(session_id)?.task()?.page_handed_over;
  Ok(covers(&meta, page_handed_over, user_finished)? || (user_approves(&meta) && meta.has_unread))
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
      return Ok(json!({"archived": [], "pending": PENDING_UNTIL_USER_ARCHIVES}));
    }
    if user_approves(meta) && meta.has_unread {
      return Ok(json!({"archived": [], "pending": PENDING_UNTIL_USER_VIEW}));
    }
  }
  Ok(
    json!({"session_id": session_id, (event_types::REQUEST_ID): request_id, "status": "pending_run_finish"}),
  )
}

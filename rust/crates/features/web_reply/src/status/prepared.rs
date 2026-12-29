//! A status set's checks run before the control lock. This holds what they read and what they produced.

use std::sync::Arc;
#[cfg(test)]
use std::sync::Mutex;

use axum::http::StatusCode;

use charliebot_services::FeatureContext;
use charliebot_store::ControlGuard;
use charliebot_store::history_lookup::{ChatHistoryVersion, HistoryChangeCheck};
use charliebot_store::metadata::SessionMetadata;
use serde_json::Value;

use super::WebStatus;
use crate::history_relevance;
use crate::reply_shared::WebReplyError;

/// The rounds [`check_then_lock`] makes before it refuses a set whose session keeps changing.
const STATUS_CHECK_ROUNDS: usize = 3;

/// Run `check` before the control lock, then take the lock. The checks stand when nothing they rest on changed since
/// they began ([`StatusSources::still_holds`]); otherwise the lock is released and they run again. A session that
/// changes in every round gets a refusal, and nothing is stored.
pub(super) async fn check_then_lock<F>(
  features: &FeatureContext,
  session_id: &str,
  check: impl Fn() -> F,
) -> Result<(ControlGuard, PreparedStatus), WebReplyError>
where
  F: Future<Output = Result<PreparedStatus, WebReplyError>>,
{
  for _ in 0..STATUS_CHECK_ROUNDS {
    let seen = StatusSources::read(features, session_id)?;
    let checked = check().await;
    let guard = features.store.control_lock_after_tree_index()?.await?;
    if seen.still_holds(features, session_id)? {
      return Ok((guard, checked?));
    }
    guard.release().await?;
  }
  Err(WebReplyError::refused(
    StatusCode::CONFLICT,
    "Session changed while checking the status; nothing was stored: retry the set",
  ))
}

/// Each run of the checks: its session, and whether the control lock was held by [`check_then_lock`] then.
#[cfg(test)]
pub(super) static CHECKS: Mutex<Vec<(String, bool)>> = Mutex::new(Vec::new());

#[cfg(test)]
pub(super) fn note_check(features: &FeatureContext, session_id: &str) {
  let locked =
    features.store.control_lock_holder().is_some_and(|at| at.contains("status/prepared.rs"));
  CHECKS.lock().unwrap().push((session_id.to_string(), locked));
}

/// What a status set's checks rest on, as it stood when they began.
struct StatusSources {
  history: ChatHistoryVersion,
  metadata: Option<Arc<SessionMetadata>>,
  /// The turn includes inputs from the running manager record, even before a history event names them.
  records: u64,
}

impl StatusSources {
  fn read(features: &FeatureContext, session_id: &str) -> Result<Self, WebReplyError> {
    Ok(Self {
      history: features.store.chat_history_version_sync(session_id)?,
      metadata: features.store.get_session_cached_or_read_sync(session_id)?,
      records: features.store.session_records_generation(session_id),
    })
  }

  /// Whether the checks still stand under the control lock: the same stored metadata and run records, and no appended
  /// event that can change a check ([`history_relevance`], which leaves out the running turn's own output). A linked
  /// plan or a pending request can change in this window, as it can right after the store.
  fn still_holds(
    &self,
    features: &FeatureContext,
    session_id: &str,
  ) -> Result<bool, WebReplyError> {
    if features.store.get_session_cached_or_read_sync(session_id)? != self.metadata
      || features.store.session_records_generation(session_id) != self.records
    {
      return Ok(false);
    }
    let relevant = history_relevance::relevance(session_id, None);
    let check =
      features.store.check_history_change_since_sync(session_id, &self.history, relevant)?;
    Ok(matches!(check, HistoryChangeCheck::Unchanged(_)))
  }
}

/// A checked status that is ready to store.
pub(super) struct PreparedStatus {
  pub(super) status: WebStatus,
  pub(super) payload: Value,
  pub(super) changed: Vec<&'static str>,
  pub(super) goal_in_patch: bool,
  pub(super) goal_changed: bool,
  pub(super) missing: bool,
}

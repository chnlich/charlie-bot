//! The fake runtime hooks that the runtime crates' tests and `features/web_reply` share. A test whose hook records
//! or changes something writes its own.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde_json::{Map, Value};

use crate::metadata::{SessionMetadata, UtcDateTime};
use crate::run_records::{RunKind, RunRecord};
use crate::session_fork::{CloseReportRedelivery, ElonePlaces};
use crate::{
  AccountLabelKeeper, AnchorFieldReconciler, ControlGuard, SequenceArchiveHook,
  SequenceBindingMover, SequenceListingFields, StoreHookFuture, StoreResult, StructuralBlockers,
};

/// Every hook does nothing: no labels, no sequence sessions, no bindings, blockers, places or reports.
pub struct InertHooks;

impl AccountLabelKeeper for InertHooks {
  fn record_account_label(
    &self,
    _meta: &mut SessionMetadata,
    _label: Option<&str>,
  ) -> StoreResult<bool> {
    Ok(false)
  }

  fn account_label(&self, _meta: &SessionMetadata) -> Option<String> {
    None
  }
}

impl AnchorFieldReconciler for InertHooks {
  fn reconcile(
    &self,
    _disk: &SessionMetadata,
    _attempted: &mut SessionMetadata,
  ) -> StoreResult<()> {
    Ok(())
  }
}

impl SequenceListingFields for InertHooks {
  fn owns_session(&self, _meta: &SessionMetadata) -> bool {
    false
  }

  fn listing_fields(
    &self,
    _session_ids: &[String],
    _now: UtcDateTime,
  ) -> StoreResult<HashMap<String, Map<String, Value>>> {
    Ok(HashMap::new())
  }

  fn sequence_subtree_roots(
    &self,
    _metas: &[Arc<SessionMetadata>],
  ) -> StoreResult<HashMap<String, String>> {
    Ok(HashMap::new())
  }

  fn view_subtree_roots(
    &self,
    _metas: &[Arc<SessionMetadata>],
  ) -> StoreResult<HashMap<String, HashMap<String, String>>> {
    Ok(HashMap::new())
  }
}

impl SequenceArchiveHook for InertHooks {
  fn on_archive<'a>(&'a self, _session_id: &'a str) -> StoreHookFuture<'a, ()> {
    Box::pin(async { Ok(()) })
  }
}

impl SequenceBindingMover for InertHooks {
  fn move_bindings<'a>(
    &'a self,
    _source_session_id: &'a str,
    _new_session_id: &'a str,
  ) -> StoreHookFuture<'a, bool> {
    Box::pin(async { Ok(false) })
  }
}

impl StructuralBlockers for InertHooks {
  fn pending_input_blockers(&self, _session_id: &str) -> StoreResult<Vec<String>> {
    Ok(Vec::new())
  }

  fn undelivered_report_blockers(&self, _session_id: &str) -> StoreResult<Vec<String>> {
    Ok(Vec::new())
  }
}

impl CloseReportRedelivery for InertHooks {
  fn redeliver_close_reports_locked<'a>(
    &'a self,
    _guard: &'a ControlGuard,
    _session_id: &'a str,
  ) -> StoreHookFuture<'a, ()> {
    Box::pin(async { Ok(()) })
  }
}

impl ElonePlaces for InertHooks {
  fn waiting_place_inputs(&self, _source_id: &str) -> StoreResult<HashSet<String>> {
    Ok(HashSet::new())
  }

  fn move_places_locked<'a>(
    &'a self,
    _guard: &'a ControlGuard,
    _source_id: &'a str,
    _successor_id: &'a str,
  ) -> StoreHookFuture<'a, ()> {
    Box::pin(async { Ok(()) })
  }
}

/// A binding mover that reports it moved a binding.
pub struct MovedBindings;

impl SequenceBindingMover for MovedBindings {
  fn move_bindings<'a>(
    &'a self,
    _source_session_id: &'a str,
    _new_session_id: &'a str,
  ) -> StoreHookFuture<'a, bool> {
    Box::pin(async { Ok(true) })
  }
}

/// A reconciler that keeps the disk's session anchor: its id, its start time and its native backend.
pub struct CopySessionAnchor;

impl AnchorFieldReconciler for CopySessionAnchor {
  fn reconcile(&self, disk: &SessionMetadata, attempted: &mut SessionMetadata) -> StoreResult<()> {
    attempted.cc_session_id.clone_from(&disk.cc_session_id);
    attempted.cc_session_started_at = disk.cc_session_started_at;
    attempted.native_backend.clone_from(&disk.native_backend);
    Ok(())
  }
}

/// A work run of `session_id` with every optional field unset.
pub fn blank_run_record(session_id: &str, run_id: &str) -> RunRecord {
  RunRecord {
    charliebot_home: None,
    id: run_id.to_string(),
    session_id: session_id.to_string(),
    kind: RunKind::Work,
    input_event_ids: Vec::new(),
    task_spec_hash: None,
    task_spec_ref: None,
    prompt_snapshot_ref: None,
    retry_of_run_id: None,
    review_of_run_id: None,
    backend: None,
    model: None,
    native_session_id: None,
    pid: None,
    pid_start: None,
    started_at: None,
    ended_at: None,
    exit_code: None,
    error: None,
    repo_path: None,
    base_branch: None,
    branch_name: None,
    worktree_path: None,
    work_commits: None,
    review_start_sha: None,
    force_push_start_sha: None,
    sequence_ref: None,
    raw_log_ref: None,
    events_ref: None,
    result_ref: None,
    claimed_at: None,
    held_since: None,
    output_keys: Vec::new(),
    extra: Map::new(),
  }
}

/// The draft text after one append frame, the way the page accumulates it. The fixture's texts are ASCII, so
/// a UTF-16 length is its byte length.
pub fn extend_streamed(held: &str, append: &str, end: Option<u64>) -> String {
  let Some(end) = end.map(|end| end as usize) else { return format!("{held}{append}") };
  let start = end.saturating_sub(append.len());
  if end <= held.len() {
    return if &held[start..end] == append { held.to_string() } else { append.to_string() };
  }
  if start >= held.len() {
    return format!("{held}{append}");
  }
  if held[start..] != append[..held.len() - start] {
    return append.to_string();
  }
  format!("{held}{}", &append[held.len() - start..])
}

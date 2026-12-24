//! Whether a worker's parent received a blocked report from it since one of the worker's runs started.
//!
//! The answer needs only the parent's reports from that start on. The read walks the parent's `child_report` facts
//! newest first and ends at a report older than the start. A reservation reads once before it takes the control lock,
//! and under the lock reads only the reports appended since that first read.
//!
//! The end of the walk rests on one property of the log: the report builder stamps a report as it appends it, under the
//! control lock, so reports are in time order. Other facts are not, since an input can carry its sender's timestamp.

use charliebot_core::event_types;
use charliebot_store::compact::CompactValue;
use charliebot_store::metadata::{SessionMetadata, UtcDateTime};
use charliebot_store::run_records::{RunKind, RunRecord};
use charliebot_store::{StoreError, StoreResult};
use time::Duration;

use super::model::TaskExecutionAdapter;

/// Off, a reservation reads nothing before the control lock, and its read under the lock goes back to the run's start.
const USE_PRE_LOCK_REPORT_READ: bool = true;

/// How far before the run's start a report's stamp must lie to end the walk: room for a clock that stepped back between
/// two appends.
const CLOCK_STEP_ALLOWANCE: Duration = Duration::minutes(10);

/// What one read of the parent's reports found for one run of a worker.
pub(super) struct ParentReportRead {
  run_id: String,
  /// Whether a blocked report from the worker is stamped at or after the run's start.
  pub(super) blocked: bool,
  /// The newest report of any child that the read saw. A later read for the same run ends here.
  newest_report_id: Option<String>,
}

impl TaskExecutionAdapter {
  /// The read a reservation makes before it takes the control lock, for the latest run when that run is a review.
  pub(super) async fn read_parent_reports_before_lock(
    &self,
    session_id: &str,
  ) -> StoreResult<Option<ParentReportRead>> {
    if !USE_PRE_LOCK_REPORT_READ {
      return Ok(None);
    }
    let meta = self.features.store.load_task_meta(session_id).await?;
    match self.features.store.list_run_records_sync(session_id)?.last() {
      Some(latest) if latest.kind == RunKind::Review => {
        Ok(Some(self.read_parent_reports(&meta, latest, None)?))
      }
      _ => Ok(None),
    }
  }

  /// Read whether the parent received a blocked report from this worker at or after `run` started. A report that an
  /// earlier run delivered describes that run, so it does not keep `run` from continuing the review that came before it.
  /// A record without its time is not later than the run: a run without a start time has no start that a report can be
  /// at or after, and a report without a timestamp is not counted. Each such record is logged when a read reaches it.
  ///
  /// `earlier` is a previous read for this worker. When it read the same run, this read covers only what follows it.
  pub(super) fn read_parent_reports(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
    earlier: Option<&ParentReportRead>,
  ) -> StoreResult<ParentReportRead> {
    let earlier = earlier.filter(|read| read.run_id == run.id);
    let mut read = ParentReportRead {
      run_id: run.id.clone(),
      blocked: earlier.is_some_and(|read| read.blocked),
      newest_report_id: None,
    };
    let Some(parent_id) = meta.task_parent_id.as_deref() else { return Ok(read) };
    if read.blocked {
      return Ok(read);
    }
    let session_id = meta.id.as_str();
    let Some(started_at) = run.started_at else {
      tracing::warn!(target: "charliebot_tasks", session_id, run_id = %run.id, "blocked_report_check_run_without_start");
      return Ok(read);
    };
    let oldest_needed = started_at.into_inner() - CLOCK_STEP_ALLOWANCE;
    let seen = earlier.and_then(|read| read.newest_report_id.as_deref());
    let found = self.features.store.newest_chat_fact_sync(
      parent_id,
      &[event_types::CHILD_REPORT],
      |event| {
        let event_id = event.get("id").and_then(CompactValue::as_str).unwrap_or_default();
        if read.newest_report_id.is_none() {
          read.newest_report_id = Some(event_id.to_string());
        }
        if seen == Some(event_id) {
          return Some(Ok(false));
        }
        let from_this_worker =
          event.get(event_types::CHILD_SESSION_ID).and_then(CompactValue::as_str)
            == Some(session_id)
            && event.get("outcome").and_then(CompactValue::as_str) == Some("blocked");
        let Some(timestamp) = event.get("timestamp").and_then(CompactValue::as_str) else {
          if from_this_worker {
            tracing::warn!(
              target: "charliebot_tasks",
              parent = parent_id,
              session_id,
              event_id,
              "blocked_report_without_timestamp_not_counted"
            );
          }
          return None;
        };
        match UtcDateTime::parse(timestamp) {
          Ok(at) if from_this_worker && at >= started_at => Some(Ok(true)),
          Ok(at) => (at.into_inner() < oldest_needed).then_some(Ok(false)),
          Err(error) if from_this_worker => {
            Some(Err(StoreError::invalid(format!("child report timestamp {timestamp:?}: {error}"))))
          }
          // Another child's unreadable stamp cannot end the walk and does not change this worker's answer.
          Err(_) => None,
        }
      },
    )?;
    read.blocked = found.transpose()?.unwrap_or(false);
    Ok(read)
  }

  /// The answer of one whole read for `run`.
  #[cfg(test)]
  pub(super) fn blocked_report_since_run(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
  ) -> StoreResult<bool> {
    Ok(self.read_parent_reports(meta, run, None)?.blocked)
  }
}

#[cfg(test)]
mod tests;

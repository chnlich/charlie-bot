//! What a worker's report to its lead says about its runs beyond the run it cites: the model lines of every run since
//! the last report ([`crate::model_share`]), each earlier review of the same work that the report does not quote, and
//! an earlier review's notice of an unreviewed landing when the report holds none.
//!
//! Nothing here fails a report: what cannot be read is logged, and the report goes out without it.

use std::collections::HashSet;
use std::path::PathBuf;

use charliebot_core::event_types;
use charliebot_store::compact::CompactValue;
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::run_records::{RUN_EVENTS_NAME, RunKind, RunOutcomeKind, RunRecord};
use charliebot_store::{Store, StoreResult, run_conclusion, run_logs};
use time::Duration;

use crate::completion_evidence::{CompletionEvidence, REVIEW_REF_PREFIX, RUN_REF_PREFIX};
use crate::model_share::{self, RunLog};
use crate::report_excerpt;

/// The start of the summary of a report about a launch that the server withheld.
pub(crate) const LAUNCH_WITHHELD_PREFIX: &str = "launch withheld: ";

/// How far before a run's end a report's stamp must lie to end the walk: room for a clock that stepped back.
const CLOCK_STEP_ALLOWANCE: Duration = Duration::minutes(10);

/// The summary of a close: `evidence`'s own, with its run notes when the close `reports` them.
pub(crate) async fn close_summary(
  store: &Store,
  session_id: &str,
  evidence: &CompletionEvidence,
  reports: bool,
) -> String {
  if !reports {
    return evidence.summary.clone();
  }
  with_run_notes(store, session_id, &evidence.summary, &evidence.result_refs, None).await
}

/// `summary` with its run notes. `result_refs` and `deciding_run` name the runs the report is about. A report with
/// nothing to note comes back byte for byte.
///
/// This reads whole run logs: call it once per report and outside the control lock.
pub(crate) async fn with_run_notes(
  store: &Store,
  session_id: &str,
  summary: &str,
  result_refs: &[String],
  deciding_run: Option<&RunRecord>,
) -> String {
  let runs = match ReportRuns::read(store, session_id, result_refs, deciding_run) {
    Ok(runs) => runs,
    Err(error) => {
      tracing::warn!(target: "charliebot_tasks", session_id, error = %error, "report_runs_unread");
      return summary.to_string();
    }
  };
  // With no log to read this returns without yielding, so a report without one is delivered as promptly as before.
  if runs.logs.is_empty() && runs.earlier_reviews.is_empty() {
    return summary.to_string();
  }
  let session = session_id.to_string();
  let report = summary.to_string();
  match tokio::task::spawn_blocking(move || runs.annotate(&session, &report)).await {
    Ok(annotated) => annotated,
    Err(error) => {
      tracing::warn!(target: "charliebot_tasks", session_id, error = %error, "report_runs_read_failed");
      summary.to_string()
    }
  }
}

#[derive(Default)]
struct ReportRuns {
  /// The logs of the runs that no earlier report covered.
  logs: Vec<RunLog>,
  /// The review the report is about, when it is about one.
  cited_review: Option<String>,
  /// The run ids and saved conclusions of the successful reviews of the same work that ended before the cited one,
  /// in the order they ended.
  earlier_reviews: Vec<(String, PathBuf)>,
}

impl ReportRuns {
  fn read(
    store: &Store,
    session_id: &str,
    result_refs: &[String],
    deciding_run: Option<&RunRecord>,
  ) -> StoreResult<Self> {
    let mut named: HashSet<&str> = result_refs
      .iter()
      .filter_map(|reference| {
        reference.strip_prefix(RUN_REF_PREFIX).or_else(|| reference.strip_prefix(REVIEW_REF_PREFIX))
      })
      .collect();
    named.extend(deciding_run.map(|run| run.id.as_str()));
    let runs = store.list_run_records_sync(session_id)?;

    // A named run counts also without an end time; any other run counts once it has ended.
    let mut covered: Vec<(&RunRecord, RunLog)> = runs
      .iter()
      .filter(|run| run.ended_at.is_some() || named.contains(run.id.as_str()))
      .filter_map(|run| {
        let label = match run.kind {
          RunKind::Work => "work run",
          RunKind::Review => "review run",
          RunKind::ConditionsCheck => "conditions check run",
          // Reports of improve loops, scheduled handlers and manager turns carry no model line.
          _ => return None,
        };
        let path = store.run_dir(session_id, &run.id).join(RUN_EVENTS_NAME);
        run_logs::resolve(&path)?;
        Some((run, RunLog { label, run_id: run.id.clone(), path }))
      })
      .collect();
    if let Some(oldest) = covered.iter().filter_map(|(run, _)| run.ended_at).min()
      && let Some(reported_at) = last_report_at(store, session_id, oldest)?
    {
      covered.retain(|(run, _)| run.ended_at.is_none_or(|ended| ended > reported_at));
    }
    let mut report =
      Self { logs: covered.into_iter().map(|(_, log)| log).collect(), ..Self::default() };

    let cited = deciding_run.or_else(|| {
      runs.iter().find(|run| run.kind == RunKind::Review && named.contains(run.id.as_str()))
    });
    let Some(cited) = cited.filter(|run| run.kind == RunKind::Review) else { return Ok(report) };
    report.cited_review = Some(cited.id.clone());
    let facts = store.node_facts(session_id)?;
    let task = facts.task()?;
    let mut reviews: Vec<&RunRecord> = runs.iter().collect();
    reviews.sort_by_key(|run| run.ended_at);
    for review in reviews {
      let earlier = review.kind == RunKind::Review
        && review.id != cited.id
        && review.review_of_run_id == cited.review_of_run_id
        && review.ended_at.is_some_and(|ended| cited.ended_at.is_none_or(|end| ended < end));
      if earlier && task.terminal_run_outcome(&review.id)? == Some(RunOutcomeKind::Success) {
        let path = store.run_dir(session_id, &review.id).join(run_conclusion::CONCLUSION_FILE_NAME);
        report.earlier_reviews.push((review.id.clone(), path));
      }
    }
    Ok(report)
  }

  fn annotate(&self, session_id: &str, summary: &str) -> String {
    let command =
      |run_id: &str| format!("charliebot session conclusion --session {session_id} --run {run_id}");
    let mut notice = None;
    let mut unquoted = Vec::new();
    for (run_id, path) in &self.earlier_reviews {
      match std::fs::read_to_string(path) {
        Ok(words) => {
          if let Some(line) = report_excerpt::unreviewed_line(&words) {
            notice = Some(line.to_string());
          }
          if summary.contains(words.trim()) {
            continue;
          }
        }
        Err(error) => {
          tracing::warn!(target: "charliebot_tasks", session_id, run_id, error = %error, "earlier_review_unread");
        }
      }
      unquoted.push(format!("Earlier review of this work: {}", command(run_id)));
    }
    let mut annotated = summary.to_string();
    if !unquoted.is_empty() {
      // Beside the cited review's command when the report holds it, else at the end.
      let cited = self.cited_review.as_deref().map(command);
      let mut lines: Vec<&str> = summary.split('\n').collect();
      match lines.iter().position(|line| Some(*line) == cited.as_deref()) {
        Some(at) => {
          lines.splice(at + 1..at + 1, unquoted.iter().map(String::as_str));
          annotated = lines.join("\n");
        }
        None => annotated = format!("{summary}\n\n{}", unquoted.join("\n")),
      }
    }
    // The excerpt of the cited review holds its own notice, so a report without one takes an earlier review's.
    if let Some(notice) = notice.filter(|_| report_excerpt::unreviewed_line(summary).is_none()) {
      annotated = format!("{annotated}\n\n{notice}");
    }
    model_share::place(&annotated, &model_share::model_lines(&self.logs))
  }
}

/// When the parent last received a report from this task that carried run notes, or `None` when it holds none that
/// could cover a run that ended at `oldest_end` or later. Notices of a wait or a withheld launch, and the reports of a
/// cancel or an archive, carry none.
fn last_report_at(
  store: &Store,
  session_id: &str,
  oldest_end: UtcDateTime,
) -> StoreResult<Option<UtcDateTime>> {
  let Some(parent_id) =
    store.get_session_cached_or_read_sync(session_id)?.and_then(|meta| meta.task_parent_id.clone())
  else {
    return Ok(None);
  };
  let oldest_needed = oldest_end.into_inner() - CLOCK_STEP_ALLOWANCE;
  // The report builder stamps a report as it appends it, so a parent's reports are in time order.
  let found = store.newest_chat_fact_sync(&parent_id, &[event_types::CHILD_REPORT], |event| {
    let text = |key: &str| event.get(key).and_then(CompactValue::as_str).unwrap_or_default();
    let at = UtcDateTime::parse(text("timestamp")).ok()?;
    if at.into_inner() < oldest_needed {
      return Some(None);
    }
    let carries_notes = text(event_types::CHILD_SESSION_ID) == session_id
      && !matches!(text("outcome"), "waiting" | "cancelled" | "archived")
      && !text("summary").starts_with(LAUNCH_WITHHELD_PREFIX);
    carries_notes.then_some(Some(at))
  })?;
  Ok(found.flatten())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn an_earlier_review_is_named_only_when_the_report_does_not_quote_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(run_conclusion::CONCLUSION_FILE_NAME);
    std::fs::write(&path, "Decide finding 1.").unwrap();
    // The events log is still present, but checking the quote must not open it again.
    let events = dir.path().join(RUN_EVENTS_NAME);
    std::fs::write(events, r#"{"type":"result","result":"Other"}"#).unwrap();
    let runs = ReportRuns {
      cited_review: Some("r2".to_string()),
      earlier_reviews: vec![("r1".to_string(), path)],
      ..ReportRuns::default()
    };
    let quoted = "BLOCKED: x\n\nReview run r1:\nDecide finding 1.";
    assert_eq!(runs.annotate("s", quoted), quoted);
    assert_eq!(
      runs.annotate("s", "BLOCKED: not landed"),
      "BLOCKED: not landed\n\nEarlier review of this work: charliebot session conclusion --session s --run r1"
    );

    let notice = "`landed without a review: a.rs (+1 -0)`";
    std::fs::write(&runs.earlier_reviews[0].1, format!("Landed.\n\n{notice}")).unwrap();
    assert!(runs.annotate("s", "Landed.").ends_with(&format!("--run r1\n\n{notice}")));
    let held = format!("Landed.\n\n{notice}");
    assert_eq!(runs.annotate("s", &held), held);
  }
}

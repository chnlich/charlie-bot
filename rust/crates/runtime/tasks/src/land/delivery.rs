//! The delivery's CI check of a work run's landing: whether the landing may be reported delivered, and the note of the
//! CI reds that the landing does not count against its commit.
//!
//! The caller has settled the landing against main (`standing::settle`) and names the commit main holds for the work.
//! A gated landing whose record needs a judgment (`main_verdict::needs_reread`) is judged again now, against the newest
//! main commit. A failure that main fixed after the observation, or that the newest main does not hold, does not refuse
//! the delivery; the note names it and its reason. A failure that the newest main still holds, and the parent does not,
//! refuses it. A newest main whose checks are still running refuses it too, and names the pending run.

use std::path::Path;

use super::applicability::{GateApplicability, gate_applicability};
use super::main_verdict::{self, Ignored};
use super::post_merge;
use super::rate_reread;
use super::record::{LandingRecord, NewFailure, STATE_LANDED};
use super::shared::{LandRemote, TaskLanding};
use super::standing;
use super::watch_clock::RateLimited;
use crate::review_text;

/// The delivery's outcome for a work run's landing.
pub(crate) enum Delivery {
  /// The landing is delivered. `note` names the CI reds that it does not count, and is empty when there are none.
  Clear { note: String },
  /// The landing is not delivered, for the reason named.
  Refused { reason: String },
}

/// The delivery's CI check of the commit `commit` that main holds for `work`, on `base_branch` in the repository at
/// `repo`. `record` is the session's landing record, whatever commit it names.
pub(crate) async fn check<R: LandRemote>(
  remote: &R,
  ctx: Option<&TaskLanding>,
  repo: &Path,
  base_branch: &str,
  record: Option<&LandingRecord>,
  commit: &str,
) -> anyhow::Result<Delivery> {
  let published = review_text::review_published_branch(base_branch);
  if !matches!(gate_applicability(repo, published).await?, GateApplicability::Applies) {
    return Ok(Delivery::Clear { note: String::new() });
  }
  let Some(record) = record.filter(|record| record.sha == commit) else {
    let fact = match record {
      Some(record) => format!("the landing record names {}, not {commit}", record.sha),
      None => "the task holds no landing record".to_string(),
    };
    return Ok(refused(format!("landed without the CI gate: {fact}")));
  };
  if !main_verdict::needs_reread(record) {
    if record.state == STATE_LANDED {
      return Ok(Delivery::Clear { note: String::new() });
    }
    let error = record.error.as_deref().map(|error| format!(": {error}")).unwrap_or_default();
    return Ok(refused(format!(
      "the CI verdict is not settled: the landing record holds state {}{error}",
      record.state
    )));
  }
  let ctx = ctx.ok_or_else(|| anyhow::anyhow!("the landing context of {} was not loaded", record.sha))?;
  let verdict = match post_merge::record_verdict(remote, ctx, record).await {
    Ok(verdict) => verdict,
    Err(error) => match error.downcast_ref::<RateLimited>() {
      Some(limited) => {
        let held = rate_reread::hold(ctx, record.clone(), limited).await?;
        standing::store(ctx, &held.record)?;
        return Ok(refused(held.note));
      }
      None => return Ok(refused(format!("the CI verdict of {} cannot be read: {error:#}", record.sha))),
    },
  };
  let note = ignored_note(&record.sha, &verdict.ignored);
  if verdict.new.is_empty() {
    return Ok(Delivery::Clear { note });
  }
  let reason = format!(
    "its CI reports new failures still red on {}: {}",
    verdict.main.as_deref().unwrap_or("main"),
    failure_names(&verdict.new)
  );
  Ok(refused(if note.is_empty() { reason } else { format!("{reason}; {note}") }))
}

fn refused(reason: String) -> Delivery {
  Delivery::Refused { reason }
}

/// The failures that count, each named by its check and test or step.
fn failure_names(failures: &[NewFailure]) -> String {
  failures
    .iter()
    .map(|failure| match (&failure.test, &failure.step, &failure.cut_off) {
      (Some(test), _, _) => format!("{} {test}", failure.check),
      (None, Some(step), Some(note)) => format!("{} (step: {step}; {note})", failure.check),
      (None, Some(step), None) => format!("{} (step: {step})", failure.check),
      (None, None, Some(note)) => format!("{} ({note})", failure.check),
      (None, None, None) => format!("{} (no test named)", failure.check),
    })
    .collect::<Vec<_>>()
    .join(", ")
}

/// The note that names each CI red that `sha` does not count, with its reason; empty when there is none.
pub(super) fn ignored_note(sha: &str, ignored: &[Ignored]) -> String {
  if ignored.is_empty() {
    return String::new();
  }
  let items: Vec<String> = ignored
    .iter()
    .map(|item| match (&item.test, &item.step, &item.cut_off) {
      (Some(test), _, _) => format!("{} {test}: {}", item.check, item.reason),
      (None, Some(step), Some(note)) => format!("{} (step: {step}; {note}): {}", item.check, item.reason),
      (None, Some(step), None) => format!("{} (step: {step}): {}", item.check, item.reason),
      (None, None, Some(note)) => format!("{} ({note}): {}", item.check, item.reason),
      (None, None, None) => format!("{} (no test named): {}", item.check, item.reason),
    })
    .collect();
  format!("CI reds not counted against {sha}: {}", items.join("; "))
}

//! The rerun that a head's gate makes of a required check's job which GitHub cancelled from outside.
//!
//! A job cancelled from outside holds no verdict. The gate judges the head's failures first, so a counting failure ends
//! the landing without a rerun; only a head that clears the judgment has its cancelled jobs rerun. Each check is rerun at
//! most once by one wait: the wait records the check name, and holds the head while GitHub has not yet listed the new
//! run. A job whose rerun is cancelled too is not rerun again: its newest run is marked `rerun`, and the head ends
//! unsettled. A run that GitHub cancelled as a whole (a newer head or a merge cancelled its workflow run) is not rerun.

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::Context as _;
use serde_json::Value;

use super::ci_gate::{self, Expectation, ObservedRun, PagedRead};
use super::shared::{LandRemote, TaskLanding, gh_stdout};
use super::watch_clock::RateLimited;
use crate::github_api::EtagCache;

/// The check names whose cancelled job one wait has rerun.
pub(crate) type Reruns = BTreeSet<String>;

/// The cancelled required jobs of `runs` that the wait reruns now: a pull_request run that GitHub cancelled on its own,
/// that is not itself a rerun, and whose check this wait has not rerun yet.
pub(crate) fn rerun_candidates(expectation: &Expectation, runs: &[ObservedRun], reruns: &Reruns) -> Vec<ObservedRun> {
  runs
    .iter()
    .filter(|run| run.event.as_deref() == Some("pull_request") && expectation.requires(run))
    .filter(|run| run.conclusion.as_deref() == Some("cancelled") && run.run_conclusion.as_deref() != Some("cancelled"))
    .filter(|run| !run.rerun && !reruns.contains(&run.name))
    .cloned()
    .collect()
}

/// The `name (pull_request)` of each cancelled job that this wait has rerun while GitHub has not listed the new run: the
/// head waits for that run.
pub(crate) fn rerun_pending(runs: &[ObservedRun], reruns: &Reruns) -> Vec<String> {
  runs
    .iter()
    .filter(|run| run.event.as_deref() == Some("pull_request") && run.conclusion.as_deref() == Some("cancelled"))
    .filter(|run| !run.rerun && reruns.contains(&run.name))
    .map(|run| format!("{} (pull_request)", run.name))
    .collect()
}

/// Reruns the job of each candidate through `remote`, and records each check name as rerun by this wait. A rerun that
/// fails ends the call with its error; the names rerun before it stay recorded.
pub(crate) async fn rerun_jobs<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  candidates: &[ObservedRun],
  reruns: &mut Reruns,
) -> anyhow::Result<()> {
  for run in candidates {
    remote.rerun_job(ctx, run).await?;
    reruns.insert(run.name.clone());
  }
  Ok(())
}

/// Reruns the job of `run` on GitHub. The job is the one that the run's workflow run lists under the check's name.
pub(super) async fn github_rerun(
  workdir: &Path,
  repo: &str,
  reads: &EtagCache,
  run: &ObservedRun,
) -> anyhow::Result<()> {
  let jobs_url = run.jobs_url.as_deref().with_context(|| format!("the run of {} joins no workflow run", run.name))?;
  let jobs = match ci_gate::run_jobs(workdir, reads, jobs_url).await? {
    PagedRead::Items(jobs) => jobs,
    PagedRead::RateLimited { reset } => {
      return Err(RateLimited::new(format!("the jobs of {}", run.name), reset)?.into());
    }
  };
  let job = jobs
    .iter()
    .find(|job| job.get("name").and_then(Value::as_str) == Some(run.name.as_str()))
    .with_context(|| format!("the workflow run at {jobs_url} lists no job named {}", run.name))?;
  let id = job.get("id").and_then(Value::as_i64).with_context(|| format!("the job {} has no id", run.name))?;
  gh_stdout(workdir, &["api", &format!("repos/{repo}/actions/jobs/{id}/rerun"), "-X", "POST"]).await?;
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::land::ci_gate::WorkflowJobs;

  /// The `rust-test` job of a pull_request run with `conclusion`, on a commit no run has been rerun on.
  fn job(event: &str, conclusion: &str) -> ObservedRun {
    ObservedRun {
      id: 1,
      name: "rust-test".to_string(),
      conclusion: Some(conclusion.to_string()),
      url: None,
      completed_at: None,
      event: Some(event.to_string()),
      run_conclusion: None,
      run_id: None,
      jobs_url: None,
      queued: false,
      started_at: None,
      rerun: false,
    }
  }

  #[test]
  fn only_a_cancelled_required_pull_request_job_that_no_wait_has_rerun_is_rerun() {
    let workflows = [WorkflowJobs {
      path: ".github/workflows/ci.yml".to_string(),
      events: vec!["pull_request".to_string(), "push".to_string()],
      jobs: vec!["rust-test".to_string()],
    }];
    let expectation = Expectation::of(&["rust-test".to_string()], &workflows).expect("rust-test runs on pull_request");
    let cancelled = job("pull_request", "cancelled");
    let none = Reruns::new();
    assert_eq!(rerun_candidates(&expectation, std::slice::from_ref(&cancelled), &none).len(), 1);
    // A workflow run that GitHub cancelled as a whole was cancelled on purpose, so none of its jobs is rerun.
    let whole = ObservedRun { run_conclusion: Some("cancelled".to_string()), ..cancelled.clone() };
    assert!(rerun_candidates(&expectation, std::slice::from_ref(&whole), &none).is_empty());
    // A run that is itself a rerun, a push job, and a check that this wait has rerun already are not rerun again.
    let rerun = ObservedRun { rerun: true, ..cancelled.clone() };
    assert!(rerun_candidates(&expectation, std::slice::from_ref(&rerun), &none).is_empty());
    assert!(rerun_candidates(&expectation, &[job("push", "cancelled")], &none).is_empty());
    let mut rerun_once = Reruns::new();
    rerun_once.insert("rust-test".to_string());
    assert!(rerun_candidates(&expectation, std::slice::from_ref(&cancelled), &rerun_once).is_empty());
    // While GitHub has not listed the rerun, the wait holds the head for the cancelled job's name, and a listed rerun
    // holds it no longer.
    assert_eq!(rerun_pending(std::slice::from_ref(&cancelled), &rerun_once), ["rust-test (pull_request)"]);
    assert!(rerun_pending(std::slice::from_ref(&rerun), &rerun_once).is_empty());
    assert!(rerun_pending(std::slice::from_ref(&cancelled), &none).is_empty());
  }
}

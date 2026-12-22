//! The rerun that a head's gate makes of a job GitHub cancelled from outside: a required check's own job, or a job in
//! the dependency closure of one (`needs` in its workflow).
//!
//! A job cancelled from outside holds no verdict. The gate judges the head's failures first, so a counting failure ends
//! the landing without a rerun; only a head that clears the judgment has its cancelled jobs rerun. Each check is rerun at
//! most once by one wait: the wait records the check name, and holds the head while GitHub has not yet listed the new
//! run. A job whose rerun is cancelled too is not rerun again: its newest run is marked `rerun`, and the head ends
//! unsettled. A run that GitHub cancelled as a whole (a newer head, a merge or a person cancelled it) is not rerun.
//!
//! A workflow run concluded `cancelled` is not always one cancelled as a whole: GitHub concludes it so too when a job
//! reaches its time limit and no job fails. The job's annotations tell the two apart (`clear_lone_cancellations`). A
//! job at its limit carries `TIME_LIMIT_ANNOTATION`. A job of a whole-run cancel names the higher priority request or
//! the person who canceled the run, or has no annotation.
//!
//! A cancelled job that a required check `needs` makes the check's own result provisional: GitHub reruns the check's
//! job with the dependency's, so a clear head reruns the dependency once and waits for the replacement runs. While
//! such a job reruns, the check that needs it keeps no verdict either, so the head waits for the dependency's new run
//! as it waits for the check's (`dependencies_running`). A dependency job that ended with no verdict after its rerun
//! makes the checks that need it provisional too (`dependencies_ended_without_verdict`).

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::Context as _;
use serde_json::Value;

use super::ci_gate::{self, Expectation, ObservedRun, PagedRead};
use super::shared::{LandRemote, TaskLanding, gh_stdout};
use super::watch_clock::{RateLimited, WatchClock};
use crate::github_api::EtagCache;

/// The check names whose cancelled job one wait has rerun.
pub(crate) type Reruns = BTreeSet<String>;

/// How GitHub starts the failure annotation of a job that reached its `timeout-minutes`.
const TIME_LIMIT_ANNOTATION: &str = "The job has exceeded the maximum execution time";

/// A cancelled pull_request job that is not itself a rerun and that this wait has not rerun.
fn not_yet_rerun(run: &ObservedRun, reruns: &Reruns) -> bool {
  run.event.as_deref() == Some("pull_request")
    && run.conclusion.as_deref() == Some("cancelled")
    && !run.rerun
    && !reruns.contains(&run.name)
}

/// Clears `run_conclusion` on every row of each workflow run that concluded `cancelled` only because jobs reached their
/// time limit, so the gate reads those rows as it reads the rows of any run that was not cancelled. A run is read only
/// when it holds a job that would otherwise be rerun, and it is cleared only when every one of its cancelled jobs
/// carries `TIME_LIMIT_ANNOTATION`: a run cancelled after one of its jobs reached the limit keeps its conclusion. A run
/// whose annotations cannot be read keeps its conclusion too.
pub(crate) async fn clear_lone_cancellations<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  expectation: &Expectation,
  reruns: &Reruns,
  clock: &mut WatchClock,
  runs: &mut [ObservedRun],
) {
  let cancelled_runs: BTreeSet<i64> = runs
    .iter()
    .filter(|run| run.run_conclusion.as_deref() == Some("cancelled") && not_yet_rerun(run, reruns))
    .filter(|run| expectation.requires(run) || expectation.is_dependency(&run.name))
    .filter_map(|run| run.run_id)
    .collect();
  for run_id in cancelled_runs {
    let mut alone = true;
    for run in runs
      .iter()
      .filter(|run| run.run_id == Some(run_id) && run.conclusion.as_deref() == Some("cancelled"))
    {
      if !reached_time_limit(remote, ctx, run, clock).await {
        alone = false;
        break;
      }
    }
    if alone {
      for run in runs.iter_mut().filter(|run| run.run_id == Some(run_id)) {
        run.run_conclusion = None;
      }
    }
  }
}

/// Whether the annotations of `run`'s job show that it reached its time limit. A rate limit is waited out on `clock`.
/// A read that fails, or that the rate limit holds past the allowance, shows nothing.
async fn reached_time_limit<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  run: &ObservedRun,
  clock: &mut WatchClock,
) -> bool {
  loop {
    match remote.job_annotations(ctx, run).await {
      Ok(PagedRead::Items(annotations)) => {
        return annotations
          .iter()
          .filter_map(|annotation| annotation.get("message").and_then(Value::as_str))
          .any(|message| message.starts_with(TIME_LIMIT_ANNOTATION));
      }
      Ok(PagedRead::RateLimited { reset }) => {
        if !clock.wait_out(reset).await {
          return false;
        }
      }
      Err(error) => {
        eprintln!(
          "the annotations of {} could not be read, so it is not rerun: {error:#}",
          run.name
        );
        return false;
      }
    }
  }
}

/// The cancelled required jobs of `runs` that the wait reruns now: a pull_request run that GitHub cancelled on its own,
/// that is not itself a rerun, and whose check this wait has not rerun yet.
pub(crate) fn rerun_candidates(
  expectation: &Expectation,
  runs: &[ObservedRun],
  reruns: &Reruns,
) -> Vec<ObservedRun> {
  runs
    .iter()
    .filter(|run| not_yet_rerun(run, reruns) && expectation.requires(run))
    .filter(|run| run.run_conclusion.as_deref() != Some("cancelled"))
    .cloned()
    .collect()
}

/// The `name (pull_request)` of each cancelled job that this wait has rerun while GitHub has not listed the new run: the
/// head waits for that run.
pub(crate) fn rerun_pending(runs: &[ObservedRun], reruns: &Reruns) -> Vec<String> {
  runs
    .iter()
    .filter(|run| {
      run.event.as_deref() == Some("pull_request") && run.conclusion.as_deref() == Some("cancelled")
    })
    .filter(|run| !run.rerun && reruns.contains(&run.name))
    .map(|run| format!("{} (pull_request)", run.name))
    .collect()
}

/// The cancelled jobs in the dependency closure of a required check that a clear head reruns: a pull_request run that
/// GitHub cancelled on its own, that is not itself a rerun, and whose job this wait has not rerun yet. The rules are
/// `rerun_candidates`', for the jobs a required check `needs` rather than the check itself; GitHub reruns the check's
/// job with the dependency's.
pub(crate) fn dependency_candidates(
  expectation: &Expectation,
  runs: &[ObservedRun],
  reruns: &Reruns,
) -> Vec<ObservedRun> {
  runs
    .iter()
    .filter(|run| not_yet_rerun(run, reruns) && expectation.is_dependency(&run.name))
    .filter(|run| run.run_conclusion.as_deref() != Some("cancelled"))
    .cloned()
    .collect()
}

/// The `name (pull_request)` of each dependency job of `runs` that has not concluded. A required check that needs one
/// cannot have a verdict while it reruns, so the head keeps waiting for it.
pub(crate) fn dependencies_running(expectation: &Expectation, runs: &[ObservedRun]) -> Vec<String> {
  runs
    .iter()
    .filter(|run| {
      run.event.as_deref() == Some("pull_request") && expectation.is_dependency(&run.name)
    })
    .filter(|run| run.conclusion.is_none())
    .map(|run| format!("{} (pull_request)", run.name))
    .collect()
}

/// The dependency jobs of `runs` whose newest pull_request run ended with no verdict: cancelled or skipped, as the job
/// or as its whole workflow run. A required check that needs one shows a provisional result, so the head gate neither
/// judges that result nor reruns the job again; it ends unsettled and names the job (`ended_without_verdict`).
pub(crate) fn dependencies_ended_without_verdict(
  expectation: &Expectation,
  runs: &[ObservedRun],
) -> Vec<ObservedRun> {
  runs
    .iter()
    .filter(|run| {
      run.event.as_deref() == Some("pull_request") && expectation.is_dependency(&run.name)
    })
    .filter(|run| ci_gate::ended_without_verdict(run).is_some())
    .cloned()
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
  let jobs_url = run
    .jobs_url
    .as_deref()
    .with_context(|| format!("the run of {} joins no workflow run", run.name))?;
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
  let id = job
    .get("id")
    .and_then(Value::as_i64)
    .with_context(|| format!("the job {} has no id", run.name))?;
  gh_stdout(workdir, &["api", &format!("repos/{repo}/actions/jobs/{id}/rerun"), "-X", "POST"])
    .await?;
  Ok(())
}

#[cfg(test)]
mod tests {
  use std::collections::BTreeMap;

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

  /// A run of `name` on `event` with `conclusion`, for the dependency tests.
  fn named(name: &str, event: &str, conclusion: Option<&str>) -> ObservedRun {
    ObservedRun {
      name: name.to_string(),
      conclusion: conclusion.map(str::to_string),
      ..job(event, "success")
    }
  }

  /// The expectation of `rust-integration` and `node-integration`, each of which `needs` the jobs of its split.
  fn split_expectation() -> Expectation {
    let workflows = [WorkflowJobs {
      path: ".github/workflows/integration.yml".to_string(),
      events: vec!["pull_request".to_string(), "push".to_string()],
      jobs: vec![
        "rust-integration".to_string(),
        "rust-integration-shard".to_string(),
        "node-integration".to_string(),
        "node-integration-selected".to_string(),
        "node-integration-support".to_string(),
      ],
      needs: BTreeMap::from([
        ("rust-integration".to_string(), vec!["rust-integration-shard".to_string()]),
        (
          "node-integration".to_string(),
          vec!["node-integration-selected".to_string(), "node-integration-support".to_string()],
        ),
      ]),
    }];
    Expectation::of(&["rust-integration".to_string(), "node-integration".to_string()], &workflows)
      .expect("the integration jobs run on pull_request")
  }

  #[test]
  fn only_a_cancelled_required_pull_request_job_that_no_wait_has_rerun_is_rerun() {
    let workflows = [WorkflowJobs {
      path: ".github/workflows/ci.yml".to_string(),
      events: vec!["pull_request".to_string(), "push".to_string()],
      jobs: vec!["rust-test".to_string()],
      needs: BTreeMap::new(),
    }];
    let expectation = Expectation::of(&["rust-test".to_string()], &workflows)
      .expect("rust-test runs on pull_request");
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
    assert!(
      rerun_candidates(&expectation, std::slice::from_ref(&cancelled), &rerun_once).is_empty()
    );
    // While GitHub has not listed the rerun, the wait holds the head for the cancelled job's name, and a listed rerun
    // holds it no longer.
    assert_eq!(
      rerun_pending(std::slice::from_ref(&cancelled), &rerun_once),
      ["rust-test (pull_request)"]
    );
    assert!(rerun_pending(std::slice::from_ref(&rerun), &rerun_once).is_empty());
    assert!(rerun_pending(std::slice::from_ref(&cancelled), &none).is_empty());
  }

  #[test]
  fn a_cancelled_job_in_a_required_checks_needs_is_a_dependency_candidate() {
    let expectation = split_expectation();
    let none = Reruns::new();
    // A cancelled shard or split job of a pull_request run, matrix-expanded names included, is a candidate once.
    for name in [
      "rust-integration-shard",
      "rust-integration-shard (1)",
      "rust-integration-shard (2)",
      "node-integration-selected",
      "node-integration-support",
    ] {
      let cancelled = named(name, "pull_request", Some("cancelled"));
      assert_eq!(
        dependency_candidates(&expectation, std::slice::from_ref(&cancelled), &none).len(),
        1,
        "{name}"
      );
    }
    // A dependency that failed keeps the failure judgment; one that succeeded or still runs is no candidate.
    for conclusion in [Some("failure"), Some("success"), None] {
      let run = named("rust-integration-shard (2)", "pull_request", conclusion);
      assert!(
        dependency_candidates(&expectation, std::slice::from_ref(&run), &none).is_empty(),
        "{conclusion:?}"
      );
    }
    // A workflow run that GitHub cancelled as a whole was cancelled on purpose, so its jobs are not rerun.
    let whole = ObservedRun {
      run_conclusion: Some("cancelled".to_string()),
      ..named("node-integration-support", "pull_request", Some("cancelled"))
    };
    assert!(dependency_candidates(&expectation, std::slice::from_ref(&whole), &none).is_empty());
    // A run that is itself a rerun, a push job, a check outside the closure, and a rerun this wait made are not.
    let rerun = ObservedRun {
      rerun: true,
      ..named("node-integration-selected", "pull_request", Some("cancelled"))
    };
    assert!(dependency_candidates(&expectation, std::slice::from_ref(&rerun), &none).is_empty());
    assert!(
      dependency_candidates(
        &expectation,
        &[named("node-integration-selected", "push", Some("cancelled"))],
        &none
      )
      .is_empty()
    );
    assert!(
      dependency_candidates(
        &expectation,
        &[named("contract-check", "pull_request", Some("cancelled"))],
        &none
      )
      .is_empty()
    );
    let mut rerun_once = Reruns::new();
    rerun_once.insert("node-integration-selected".to_string());
    assert!(
      dependency_candidates(
        &expectation,
        &[named("node-integration-selected", "pull_request", Some("cancelled"))],
        &rerun_once
      )
      .is_empty()
    );
    // The required checks' own cancelled jobs are not dependency candidates: `rerun_candidates` owns them.
    for name in ["rust-integration", "node-integration"] {
      assert!(
        dependency_candidates(
          &expectation,
          &[named(name, "pull_request", Some("cancelled"))],
          &none
        )
        .is_empty(),
        "{name}"
      );
    }
  }

  #[test]
  fn an_unconcluded_or_verdictless_dependency_holds_the_checks_that_need_it() {
    let expectation = split_expectation();
    // A dependency job that has not concluded keeps the wait, matrix-expanded names included; concluded or unrelated
    // jobs do not.
    let running = named("rust-integration-shard (2)", "pull_request", None);
    assert_eq!(
      dependencies_running(&expectation, std::slice::from_ref(&running)),
      ["rust-integration-shard (2) (pull_request)"]
    );
    let concluded = named("rust-integration-shard (2)", "pull_request", Some("success"));
    assert!(dependencies_running(&expectation, std::slice::from_ref(&concluded)).is_empty());
    assert!(
      dependencies_running(&expectation, &[named("rust-integration-shard (2)", "push", None)])
        .is_empty()
    );
    assert!(
      dependencies_running(&expectation, &[named("contract-check", "pull_request", None)])
        .is_empty()
    );
    // A dependency whose newest run ended with no verdict names itself for the unsettled wait.
    let cancelled = named("node-integration-support", "pull_request", Some("cancelled"));
    assert_eq!(
      dependencies_ended_without_verdict(&expectation, std::slice::from_ref(&cancelled)).len(),
      1
    );
    let skipped = named("node-integration-selected", "pull_request", Some("skipped"));
    assert_eq!(
      dependencies_ended_without_verdict(&expectation, std::slice::from_ref(&skipped)).len(),
      1
    );
    for conclusion in [Some("success"), Some("failure"), None] {
      let run = named("node-integration-support", "pull_request", conclusion);
      assert!(
        dependencies_ended_without_verdict(&expectation, std::slice::from_ref(&run)).is_empty(),
        "{conclusion:?}"
      );
    }
    assert!(
      dependencies_ended_without_verdict(
        &expectation,
        &[named("contract-check", "pull_request", Some("cancelled"))]
      )
      .is_empty()
    );
  }
}

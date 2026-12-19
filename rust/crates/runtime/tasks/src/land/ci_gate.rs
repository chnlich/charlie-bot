//! The GitHub reads of a landing's CI: the jobs of one commit, each joined to the workflow run that holds it, and the
//! workflow files that declare the jobs and their triggers.
//!
//! A check run is one job of one workflow run. The check-runs list names each job and its check suite; the Actions
//! runs list of the same commit names each workflow run's event (`push` or `pull_request`) and its check suite. The
//! join is by check suite, so no URL is parsed. `post_merge` judges a commit by these rows.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::path::Path;
use std::time::Duration;

use anyhow::Context as _;
use charliebot_core::github_rest;
use charliebot_core::text_repr::string_field;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::github_api::{CachedRead, EtagCache, GhOutput, cached_get, run_gh};

/// A required check with no run this many counted seconds after its commit was written is `ci-not-started`. A
/// pull_request job of an in-progress run that has registered another job is not missing: `unstarted_pull_request_jobs`
/// lists it as running, and `TIMEOUT_SECS` bounds it. Counted seconds are the watch clock's (`watch_clock`): the time
/// that a rate limit holds the reads and the time that a required check waits for a runner are left out. The
/// completion's re-read (`completion_reread`) counts them the same way.
pub const NOT_STARTED_SECS: i64 = 600;
/// Required checks still unfinished this many counted seconds after their commit was written are `ci-timeout`. The
/// time that a required check waits for a runner is not counted: that wait has its own bound, `QUEUE_WAIT`.
pub const TIMEOUT_SECS: i64 = 5400;
/// The longest total time that rate limits may hold one watch: one primary quota window.
pub(crate) const RATE_LIMIT_WAIT: Duration = Duration::from_secs(3600);
/// The longest total time during which some required check of one watch waits for a runner. Past it, while a check
/// still waits, the watch ends as `ci-timeout`, and the reason names the checks that never got a runner.
pub(crate) const QUEUE_WAIT: Duration = Duration::from_secs(6 * 60 * 60);

/// One check run of the landed commit as a landing record stores it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckRow {
  pub name: String,
  pub conclusion: Option<String>,
  pub url: Option<String>,
  pub completed_at: Option<String>,
}

/// One check run of a commit, joined to the workflow run that holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ObservedRun {
  pub(crate) name: String,
  pub(crate) conclusion: Option<String>,
  pub(crate) url: Option<String>,
  pub(crate) completed_at: Option<String>,
  /// The event of the workflow run that holds the job, such as `push` or `pull_request`; `None` when no workflow run
  /// joins the check run.
  pub(crate) event: Option<String>,
  /// The conclusion of the workflow run that holds the job: `cancelled` when a newer head or a merge cancelled the run,
  /// `skipped` when a closed pull request started it, since its jobs all skip.
  pub(crate) run_conclusion: Option<String>,
  /// The workflow run's id, which names its artifacts.
  pub(crate) run_id: Option<i64>,
  /// The workflow run's `jobs_url` as GitHub gives it, which the queue clock reads for the jobs' `created_at`.
  pub(crate) jobs_url: Option<String>,
  /// Whether the check run waits for a runner: its `status` is `queued`. A `queued` run has no conclusion, and so does a
  /// running one, so `status` is the field that tells the two apart.
  pub(crate) queued: bool,
  /// The check run's `started_at`. While the check is queued GitHub sets it to the queue time; once a runner takes the
  /// job it holds the runner start.
  pub(crate) started_at: Option<String>,
  /// The check run's id. GitHub assigns it in creation order, so a rerun of a job holds a higher id than the run it
  /// replaces.
  pub(crate) id: i64,
  /// Whether an older pull_request run of the same check ran on the commit, so this newest run is a rerun of its job.
  /// `newest_pull_request_runs` sets it; a job is rerun by the landing only while this is false (`job_rerun`).
  pub(crate) rerun: bool,
}

impl ObservedRun {
  pub(crate) fn row(&self) -> CheckRow {
    CheckRow {
      name: self.name.clone(),
      conclusion: self.conclusion.clone(),
      url: self.url.clone(),
      completed_at: self.completed_at.clone(),
    }
  }
}

/// The items per page of a GitHub list request.
const PER_PAGE: usize = 100;

/// The conclusions that pass a check.
const GREEN: [&str; 3] = ["success", "skipped", "neutral"];

/// The conclusion of a required check that runs only on pull requests and has no live run on a commit that a merge
/// wrote: the check did not run there. It passes nothing and fails nothing, and the record names it.
pub(crate) const NOT_RUN: &str = "not-run";

/// The id of a row that stands for a job with no check run, since GitHub has created none for it: a row with the
/// `NOT_RUN` conclusion and each row of `unstarted_push_jobs` and `unstarted_pull_request_jobs`. No check run has this
/// id.
pub(crate) const NO_CHECK_RUN: i64 = 0;

/// Whether a conclusion passes a check.
pub(crate) fn is_green(conclusion: &str) -> bool {
  GREEN.contains(&conclusion)
}

/// Whether a conclusion fails a check: it neither passes nor says the check did not run.
pub(crate) fn is_failure(conclusion: &str) -> bool {
  conclusion != NOT_RUN && !is_green(conclusion)
}

/// Whether a run holds no verdict because GitHub cancelled it: a pull request run that concluded `cancelled`, as a newer
/// head of its pull request or its merge cancels it, either as a whole (`run_conclusion`) or in the job itself. The gate
/// neither reads it as red nor reads its artifacts, and it is no run of its check. `newest_pull_request_runs` drops a
/// cancelled run that a newer run of its check replaces, and the head gate reports a newest cancelled run that no newer
/// run replaces as unsettled. A cancelled push run is not superseded here: `replaced` gives it its own reading.
pub(crate) fn superseded(run: &ObservedRun) -> bool {
  run.event.as_deref() == Some("pull_request")
    && (run.conclusion.as_deref() == Some("cancelled") || run.run_conclusion.as_deref() == Some("cancelled"))
}

/// Whether a push run holds no verdict of its commit because GitHub replaced it before it started,
/// or a person cancelled it: its workflow run concluded `cancelled` and its check never concluded
/// or concluded `cancelled`. A job of such a run that never started has no check run;
/// `unstarted_push_jobs` adds its row. Such a commit has no verdict on the check; the verdict comes
/// from the first later commit of main whose run of the check was not replaced, once that run concludes
/// (`replaced::verdict_run`).
/// That commit contains this one, so its run verifies this commit too.
pub(crate) fn replaced(run: &ObservedRun) -> bool {
  run.event.as_deref() == Some("push")
    && run.run_conclusion.as_deref() == Some("cancelled")
    && matches!(run.conclusion.as_deref(), None | Some("cancelled"))
}

/// The newest push run of `name` in `runs`, which holds the highest check run id.
pub(crate) fn newest_push<'a>(runs: &'a [ObservedRun], name: &str) -> Option<&'a ObservedRun> {
  runs.iter().filter(|run| run.name == name && run.event.as_deref() == Some("push")).max_by_key(|run| run.id)
}

/// The names among `names` whose newest push run in `runs` was replaced, so that the commit holds no verdict of them.
pub(crate) fn replaced_among<'a>(runs: &[ObservedRun], names: impl Iterator<Item = &'a str>) -> Vec<String> {
  names.filter(|name| newest_push(runs, name).is_some_and(replaced)).map(str::to_string).collect()
}

/// What reading a paged GitHub list came back as.
pub(crate) enum PagedRead {
  /// Every item of the list, in the order GitHub lists them.
  Items(Vec<Value>),
  /// GitHub's rate limit holds the list until `reset`, an epoch second.
  RateLimited { reset: i64 },
}

/// What reading the check runs of one commit came back as.
pub(crate) enum RunsRead {
  /// Every check run of the commit, each joined to its workflow run.
  Runs(Vec<ObservedRun>),
  /// GitHub's rate limit holds the read until `reset`, an epoch second; the caller waits for it instead of judging the
  /// commit's checks, which it did not read.
  RateLimited { reset: i64 },
}

/// The check runs of `sha`, page by page through `run`, as the `check-runs` list answers them.
pub(crate) async fn read_check_runs<Run, Fut>(
  run: &Run,
  cache: &EtagCache,
  repo: &str,
  sha: &str,
) -> anyhow::Result<PagedRead>
where
  Run: Fn(Vec<String>) -> Fut,
  Fut: Future<Output = anyhow::Result<GhOutput>>,
{
  read_paged(run, cache, &format!("repos/{repo}/commits/{sha}/check-runs"), Some("check_runs")).await
}

/// Every item of a GitHub list, page by page through `run`, each page read through `cache`. `base` is the endpoint
/// without its paging query, and `key` names the list in the body; `None` when the body is the list itself. A page
/// holding fewer than `PER_PAGE` items is the last one.
pub(crate) async fn read_paged<Run, Fut>(
  run: &Run,
  cache: &EtagCache,
  base: &str,
  key: Option<&str>,
) -> anyhow::Result<PagedRead>
where
  Run: Fn(Vec<String>) -> Fut,
  Fut: Future<Output = anyhow::Result<GhOutput>>,
{
  let separator = if base.contains('?') { '&' } else { '?' };
  let mut items = Vec::new();
  let mut page = 1;
  loop {
    let endpoint = format!("{base}{separator}per_page={PER_PAGE}&page={page}");
    match cached_get(run, cache, &endpoint).await? {
      CachedRead::Body(value) => {
        let listed = match key {
          Some(key) => value.get(key).and_then(Value::as_array),
          None => value.as_array(),
        }
        .with_context(|| format!("gh api {endpoint} printed no list in {}", key.unwrap_or("its body")))?;
        items.extend(listed.iter().cloned());
        if listed.len() < PER_PAGE {
          return Ok(PagedRead::Items(items));
        }
      }
      CachedRead::RateLimited { reset } => return Ok(PagedRead::RateLimited { reset }),
    }
    page += 1;
  }
}

/// Every check run of `sha`, joined to its workflow run; `RateLimited` when GitHub's rate limit
/// holds the read. `cache` is the poller's own, so a repeated poll of an unchanged list costs no
/// counted call. `workflows` are the workflow files at `sha` (`shared::workflow_files_at`), which
/// name the jobs of a push run that has no check run yet (`unstarted_push_jobs`).
pub(crate) async fn observed_runs(
  workdir: &Path,
  cache: &EtagCache,
  repo: &str,
  sha: &str,
  workflows: &[(String, String)],
) -> anyhow::Result<RunsRead> {
  let run = |args: Vec<String>| async move { run_gh(workdir, &args).await };
  join_runs(&run, cache, repo, sha, workflows).await
}

/// The runs with each pull_request check's newest run only, by check run id. A rerun of a job leaves its older run beside
/// the newer one, and only the newest run gives the commit its verdict; that run is marked `rerun` when an older run of
/// its check exists. The runs of other events are kept as they are, and runs that tie on the newest id all count.
pub(crate) fn newest_pull_request_runs(runs: Vec<ObservedRun>) -> Vec<ObservedRun> {
  let mut newest: BTreeMap<String, i64> = BTreeMap::new();
  for run in runs.iter().filter(|run| run.event.as_deref() == Some("pull_request")) {
    newest.entry(run.name.clone()).and_modify(|id| *id = (*id).max(run.id)).or_insert(run.id);
  }
  let reran: BTreeSet<String> = runs
    .iter()
    .filter(|run| run.event.as_deref() == Some("pull_request") && newest.get(&run.name).is_some_and(|id| run.id < *id))
    .map(|run| run.name.clone())
    .collect();
  runs
    .into_iter()
    .filter(|run| run.event.as_deref() != Some("pull_request") || newest.get(&run.name) == Some(&run.id))
    .map(|mut run| {
      if run.event.as_deref() == Some("pull_request") {
        run.rerun = reran.contains(&run.name);
      }
      run
    })
    .collect()
}

/// One workflow run of a commit, as the join reads it: the check suite it holds is its key.
struct SuiteRun {
  id: i64,
  /// The workflow file the run ran, such as `.github/workflows/ci.yml`; GitHub names it on every
  /// run.
  path: Option<String>,
  event: String,
  jobs_url: String,
  run_conclusion: Option<String>,
}

/// `observed_runs` over any `gh api` runner: the check runs of `sha`, each joined to the workflow
/// run of its suite, with each pull_request check's newest run only
/// (`newest_pull_request_runs`), and a row for each pull_request job that an in-progress run has
/// not started (`unstarted_pull_request_jobs`). `workflows` are the workflow files at `sha`.
pub(crate) async fn join_runs<Run, Fut>(
  run: &Run,
  cache: &EtagCache,
  repo: &str,
  sha: &str,
  workflows: &[(String, String)],
) -> anyhow::Result<RunsRead>
where
  Run: Fn(Vec<String>) -> Fut,
  Fut: Future<Output = anyhow::Result<GhOutput>>,
{
  let checks = match read_check_runs(run, cache, repo, sha).await? {
    PagedRead::Items(items) => items,
    PagedRead::RateLimited { reset } => return Ok(RunsRead::RateLimited { reset }),
  };
  // A push run that GitHub cancelled, or that still waits for its turn, before any job started has
  // no check run, so the workflow runs are read even when the check list is empty: they are the
  // only record of such a run.
  let runs_url = format!("repos/{repo}/actions/runs?head_sha={sha}");
  let workflow_runs = match read_paged(run, cache, &runs_url, Some("workflow_runs")).await? {
    PagedRead::Items(items) => items,
    PagedRead::RateLimited { reset } => return Ok(RunsRead::RateLimited { reset }),
  };
  let mut by_suite: HashMap<i64, SuiteRun> = HashMap::new();
  for workflow_run in &workflow_runs {
    let suite =
      workflow_run.get("check_suite_id").and_then(Value::as_i64).context("a workflow run has no check suite")?;
    let id = workflow_run.get("id").and_then(Value::as_i64).context("a workflow run has no id")?;
    let event = string_field(workflow_run, "event").context("a workflow run has no event")?;
    let jobs_url = string_field(workflow_run, "jobs_url").context("a workflow run has no jobs_url")?;
    let run_conclusion = string_field(workflow_run, "conclusion");
    let path = string_field(workflow_run, "path");
    let joined = SuiteRun { id, path, event, jobs_url, run_conclusion };
    if by_suite.insert(suite, joined).is_some() {
      anyhow::bail!("check suite {suite} of {sha} holds two workflow runs");
    }
  }
  // The check names each suite holds, so that a job without a check run can be found.
  let mut checked: HashMap<i64, BTreeSet<String>> = HashMap::new();
  let mut observed = Vec::with_capacity(checks.len());
  for check in &checks {
    let suite = check.pointer("/check_suite/id").and_then(Value::as_i64);
    let joined = suite.and_then(|suite| by_suite.get(&suite));
    let event = joined.map(|joined| joined.event.clone());
    let run_conclusion = joined.and_then(|joined| joined.run_conclusion.clone());
    let conclusion = string_field(check, "conclusion");
    // A skipped job of a pull request run that has not concluded may be the closed event's skip, which the run's
    // conclusion decides, so it has no conclusion until then.
    let conclusion = if event.as_deref() == Some("pull_request")
      && run_conclusion.is_none()
      && conclusion.as_deref() == Some("skipped")
    {
      None
    } else {
      conclusion
    };
    let name = string_field(check, "name").context("a check run has no name")?;
    if let Some(suite) = suite {
      checked.entry(suite).or_default().insert(name.clone());
    }
    observed.push(ObservedRun {
      id: check.get("id").and_then(Value::as_i64).context("a check run has no id")?,
      name,
      conclusion,
      url: string_field(check, "html_url"),
      completed_at: string_field(check, "completed_at").filter(|completed_at| !completed_at.is_empty()),
      event,
      run_conclusion,
      run_id: joined.map(|joined| joined.id),
      jobs_url: joined.map(|joined| joined.jobs_url.clone()),
      queued: string_field(check, "status").as_deref() == Some("queued"),
      started_at: string_field(check, "started_at").filter(|started_at| !started_at.is_empty()),
      rerun: false,
    });
  }
  observed.extend(unstarted_push_jobs(&by_suite, &checked, workflows, sha)?);
  let mut runs = newest_pull_request_runs(observed);
  let unstarted = unstarted_pull_request_jobs(&by_suite, &checked, workflows, &runs)?;
  runs.extend(unstarted);
  Ok(RunsRead::Runs(runs))
}

/// The push jobs that have no check run because their run has not started them: a push run that
/// waits for its turn in main's concurrency group, or that a newer push cancelled, before any of its
/// jobs started. Only its workflow run shows such a job, so each job that the run's workflow file
/// declares and that its check suite holds no check run of is a row with the run's own conclusion,
/// `None` while it waits and `cancelled` once cancelled, and with the run's id and jobs URL. `replaced`
/// reads a cancelled row as replaced. A waiting row has no conclusion, so the watch counts it as
/// running until its run concludes.
fn unstarted_push_jobs(
  by_suite: &HashMap<i64, SuiteRun>,
  checked: &HashMap<i64, BTreeSet<String>>,
  workflows: &[(String, String)],
  sha: &str,
) -> anyhow::Result<Vec<ObservedRun>> {
  let mut unstarted: Vec<(&i64, &SuiteRun)> = by_suite
    .iter()
    .filter(|(_, run)| run.event == "push" && matches!(run.run_conclusion.as_deref(), None | Some("cancelled")))
    .collect();
  if unstarted.is_empty() {
    return Ok(Vec::new());
  }
  unstarted.sort_by_key(|(suite, _)| **suite);
  let declared = workflow_jobs(workflows)?;
  let mut rows = Vec::new();
  for (suite, run) in unstarted {
    let path =
      run.path.as_deref().with_context(|| format!("workflow run {} of {sha} names no workflow file", run.id))?;
    let workflow = declared
      .iter()
      .find(|workflow| workflow.path == path)
      .with_context(|| format!("workflow run {} of {sha} ran {path}, which the commit does not hold", run.id))?;
    let held = checked.get(suite);
    for job in &workflow.jobs {
      if held.is_some_and(|names| names.contains(job)) {
        continue;
      }
      rows.push(ObservedRun {
        id: NO_CHECK_RUN,
        name: job.clone(),
        conclusion: None,
        url: None,
        completed_at: None,
        event: Some("push".to_string()),
        run_conclusion: run.run_conclusion.clone(),
        run_id: Some(run.id),
        jobs_url: Some(run.jobs_url.clone()),
        queued: false,
        started_at: None,
        rerun: false,
      });
    }
  }
  Ok(rows)
}

/// The pull_request jobs that an in-progress workflow run has not started yet. A job that `needs` an upstream job
/// gets no check run until its upstream jobs finish, while the run's other jobs are registered. Each job that the
/// run's workflow file declares, and that no pull_request row of `newest` names, is a row with the run's id and jobs
/// URL and no conclusion, so the gate counts it as running until its run concludes (`TIMEOUT_SECS` bounds it). A run
/// that registered no job gets no row, so its jobs stay missing and `NOT_STARTED_SECS` bounds them. A concluded run
/// gets no row either: a job it never registered will not be registered, so the missing check ends at
/// `NOT_STARTED_SECS`. A run whose workflow file the commit does not hold is a dynamic workflow, which declares no job,
/// so it gets no row.
fn unstarted_pull_request_jobs(
  by_suite: &HashMap<i64, SuiteRun>,
  checked: &HashMap<i64, BTreeSet<String>>,
  workflows: &[(String, String)],
  newest: &[ObservedRun],
) -> anyhow::Result<Vec<ObservedRun>> {
  let mut running: Vec<(&i64, &SuiteRun)> = by_suite
    .iter()
    .filter(|(suite, run)| {
      run.event == "pull_request"
        && run.run_conclusion.is_none()
        && checked.get(*suite).is_some_and(|names| !names.is_empty())
    })
    .collect();
  if running.is_empty() {
    return Ok(Vec::new());
  }
  running.sort_by_key(|(suite, _)| **suite);
  let declared = workflow_jobs(workflows)?;
  let mut named: BTreeSet<String> =
    newest.iter().filter(|run| run.event.as_deref() == Some("pull_request")).map(|run| run.name.clone()).collect();
  let mut rows = Vec::new();
  for (_, run) in running {
    let Some(workflow) = declared.iter().find(|workflow| Some(workflow.path.as_str()) == run.path.as_deref()) else {
      continue;
    };
    for job in &workflow.jobs {
      if !named.insert(job.clone()) {
        continue;
      }
      rows.push(ObservedRun {
        id: NO_CHECK_RUN,
        name: job.clone(),
        conclusion: None,
        url: None,
        completed_at: None,
        event: Some("pull_request".to_string()),
        run_conclusion: None,
        run_id: Some(run.id),
        jobs_url: Some(run.jobs_url.clone()),
        queued: false,
        started_at: None,
        rerun: false,
      });
    }
  }
  Ok(rows)
}

/// The jobs of the workflow run at `jobs_url`, page by page; `RateLimited` when GitHub's rate limit holds the list. A
/// job's `created_at` is the time it was queued, which the watch's queue clock reads.
pub(crate) async fn run_jobs(workdir: &Path, cache: &EtagCache, jobs_url: &str) -> anyhow::Result<PagedRead> {
  let path = jobs_url
    .strip_prefix(github_rest::API_BASE)
    .with_context(|| format!("the jobs URL {jobs_url} is not under {}", github_rest::API_BASE))?;
  let run = |args: Vec<String>| async move { run_gh(workdir, &args).await };
  read_paged(&run, cache, path, Some("jobs")).await
}

/// The events a required check must have run on the commit: the two that land a commit's CI.
const LANDING_EVENTS: [&str; 2] = ["push", "pull_request"];

/// The events each required check must have run on: the push and pull_request events of the workflows that declare its
/// job.
pub(crate) struct Expectation {
  events: BTreeMap<String, BTreeSet<String>>,
  /// The dependency closure of each required check: the check names of the jobs it `needs`, directly or through other
  /// jobs of the same workflows, leaving out the names of the required checks themselves. A job in the closure that is
  /// cancelled from outside is rerun for the check (`job_rerun`).
  dependencies: BTreeMap<String, BTreeSet<String>>,
}

/// Whether `run_name` is the check `dep` or a matrix instance of it, which GitHub names `dep (values)`.
fn dependency_name(dep: &str, run_name: &str) -> bool {
  run_name == dep || run_name.strip_prefix(dep).is_some_and(|rest| rest.starts_with(" ("))
}

/// The check names in the dependency closure of `name`: the `needs` entries of the workflows that declare it, followed
/// transitively. `required` names are left out: a required check's own cancelled run is the subject of `job_rerun`'s
/// required-job rule, not of the dependency rule.
fn dependency_closure(name: &str, required: &BTreeSet<String>, workflows: &[WorkflowJobs]) -> BTreeSet<String> {
  let mut closure = BTreeSet::new();
  let mut pending: Vec<String> = workflows
    .iter()
    .filter(|workflow| workflow.jobs.iter().any(|job| job == name))
    .filter_map(|workflow| workflow.needs.get(name))
    .flatten()
    .cloned()
    .collect();
  while let Some(dep) = pending.pop() {
    if required.contains(&dep) || !closure.insert(dep.clone()) {
      continue;
    }
    for workflow in workflows.iter().filter(|workflow| workflow.jobs.iter().any(|job| job == &dep)) {
      if let Some(deeper) = workflow.needs.get(&dep) {
        pending.extend(deeper.iter().cloned());
      }
    }
  }
  closure
}

impl Expectation {
  pub(crate) fn of(required: &[String], workflows: &[WorkflowJobs]) -> anyhow::Result<Self> {
    let mut events = BTreeMap::new();
    for name in required {
      let set: BTreeSet<String> = workflows
        .iter()
        .filter(|workflow| workflow.jobs.contains(name))
        .flat_map(|workflow| workflow.events.iter())
        .filter(|event| LANDING_EVENTS.contains(&event.as_str()))
        .cloned()
        .collect();
      if set.is_empty() {
        anyhow::bail!("required check {name} is the job of no push or pull_request workflow");
      }
      events.insert(name.clone(), set);
    }
    let required: BTreeSet<String> = required.iter().cloned().collect();
    let dependencies =
      required.iter().map(|name| (name.clone(), dependency_closure(name, &required, workflows))).collect();
    Ok(Self { events, dependencies })
  }

  /// Whether `name` is a job in the dependency closure of a required check, allowing GitHub's matrix suffix.
  pub(crate) fn is_dependency(&self, name: &str) -> bool {
    self.dependencies.values().flatten().any(|dep| dependency_name(dep, name))
  }

  /// Whether the dependency closure of the required check `name` holds the job `dep_name`, matrix suffix allowed.
  pub(crate) fn depends_on(&self, name: &str, dep_name: &str) -> bool {
    self.dependencies.get(name).is_some_and(|deps| deps.iter().any(|dep| dependency_name(dep, dep_name)))
  }

  /// Whether a required check runs on the event of `run`, cancelled or not.
  pub(crate) fn requires(&self, run: &ObservedRun) -> bool {
    run.event.as_ref().is_some_and(|event| self.events.get(&run.name).is_some_and(|set| set.contains(event)))
  }

  /// Whether a run is one that the required checks expect: a required check's name on an expected event, and neither a
  /// superseded nor a replaced run.
  pub(crate) fn expects(&self, run: &ObservedRun) -> bool {
    !superseded(run) && !replaced(run) && self.requires(run)
  }

  /// The required checks that run on push.
  pub(crate) fn push_checks(&self) -> impl Iterator<Item = &str> {
    self.events.iter().filter(|(_, set)| set.contains("push")).map(|(name, _)| name.as_str())
  }

  /// The required push checks whose newest push run in `runs` was replaced, so the commit holds no verdict of its own
  /// for them.
  pub(crate) fn replaced_on_main(&self, runs: &[ObservedRun]) -> Vec<String> {
    replaced_among(runs, self.push_checks())
  }

  /// The `name (push)` pairs that no run of `runs` holds yet. After a merge no pull request run of the commit can still
  /// arrive, so a pull_request pair is never waited for: `with_not_run` names the checks that run only on pull requests.
  pub(crate) fn missing(&self, runs: &[ObservedRun]) -> Vec<String> {
    let mut missing = Vec::new();
    for (name, set) in &self.events {
      if set.contains("push") && !runs.iter().any(|run| &run.name == name && run.event.as_deref() == Some("push")) {
        missing.push(format!("{name} (push)"));
      }
    }
    missing
  }

  /// `runs` with a `not-run` row added for each required check that runs only on pull requests and has no live run of
  /// its own: a merge cancelled it, or its closed event skipped it. After a merge that check can produce no run, so the
  /// record names it as not run.
  pub(crate) fn with_not_run(&self, runs: &[ObservedRun]) -> Vec<ObservedRun> {
    let mut filled = runs.to_vec();
    for (name, set) in &self.events {
      if set.contains("push") {
        continue;
      }
      let live = runs.iter().any(|run| {
        &run.name == name
          && run.event.as_deref() == Some("pull_request")
          && !superseded(run)
          && run.run_conclusion.as_deref() != Some("skipped")
      });
      if !live {
        filled.push(ObservedRun {
          id: NO_CHECK_RUN,
          name: name.clone(),
          conclusion: Some(NOT_RUN.to_string()),
          url: None,
          completed_at: None,
          event: Some("pull_request".to_string()),
          run_conclusion: None,
          run_id: None,
          jobs_url: None,
          queued: false,
          started_at: None,
          rerun: false,
        });
      }
    }
    filled
  }

  /// Whether the required check runs only on pull requests: no workflow that declares its job triggers on push, so a
  /// commit on main never runs it.
  pub(crate) fn runs_only_on_pull_requests(&self, check: &str) -> bool {
    self.events.get(check).is_some_and(|set| !set.contains("push"))
  }

  /// Whether an expected run has not concluded.
  pub(super) fn running(&self, runs: &[ObservedRun]) -> bool {
    runs.iter().any(|run| self.expects(run) && run.conclusion.is_none())
  }

  /// The `name (event)` of each expected run in `runs` that has not concluded: the runs that `running` waits for.
  pub(crate) fn unconcluded(&self, runs: &[ObservedRun]) -> Vec<String> {
    runs
      .iter()
      .filter(|run| self.expects(run) && run.conclusion.is_none())
      .filter_map(|run| run.event.as_deref().map(|event| format!("{} ({event})", run.name)))
      .collect()
  }

  /// What a watch waits for on `runs`, and names when its bound passes: each required push check with no push run
  /// (`missing`) and each expected run that has not concluded (`unconcluded`). Empty exactly when the watch is done.
  pub(crate) fn awaited(&self, runs: &[ObservedRun]) -> Vec<String> {
    let mut awaited = self.missing(runs);
    awaited.extend(self.unconcluded(runs));
    awaited
  }

  /// The `name (push)` of each required check that runs on push and that `runs` has no concluded push run of. A check
  /// that runs only on pull requests is not expected on main.
  pub(crate) fn unfinished_on_main(&self, runs: &[ObservedRun]) -> Vec<String> {
    let pushes = || runs.iter().filter(|run| run.event.as_deref() == Some("push"));
    let mut unfinished: Vec<String> = self
      .push_checks()
      .filter(|name| !pushes().any(|run| run.name == *name))
      .map(|name| format!("{name} (push)"))
      .collect();
    unfinished.extend(
      pushes().filter(|run| self.expects(run) && run.conclusion.is_none()).map(|run| format!("{} (push)", run.name)),
    );
    unfinished
  }

  /// The `unfinished_on_main` of `runs` and the `name (push) replaced` of each check whose push run was replaced. A
  /// commit on main has concluded when this is empty; a replaced check's verdict is read from a later commit
  /// (`replaced::settle`), so the commit's own runs do not settle it.
  pub(crate) fn pending_on_main(&self, runs: &[ObservedRun]) -> Vec<String> {
    let mut pending = self.unfinished_on_main(runs);
    pending.extend(self.replaced_on_main(runs).into_iter().map(|name| format!("{name} (push) replaced")));
    pending
  }

  /// The `name (pull_request)` of each required check that runs on pull requests and that `runs` has no pull_request run
  /// of yet. A head waits for these before it is judged.
  pub(crate) fn head_missing(&self, runs: &[ObservedRun]) -> Vec<String> {
    self
      .events
      .iter()
      .filter(|(_, set)| set.contains("pull_request"))
      .filter(|(name, _)| !runs.iter().any(|run| &run.name == *name && run.event.as_deref() == Some("pull_request")))
      .map(|(name, _)| format!("{name} (pull_request)"))
      .collect()
  }

  /// The `name (pull_request)` of each pull_request run in `runs` that has not concluded.
  pub(crate) fn head_running(&self, runs: &[ObservedRun]) -> Vec<String> {
    runs
      .iter()
      .filter(|run| run.event.as_deref() == Some("pull_request") && self.expects(run) && run.conclusion.is_none())
      .map(|run| format!("{} (pull_request)", run.name))
      .collect()
  }

  /// The `name (pull_request) conclusion` of each expected pull_request run that concluded `cancelled` or `skipped`, with
  /// `after its rerun` when the run is a rerun. Such a run holds no verdict on its head, so a head whose newest run of a
  /// check is one of these is unsettled.
  pub(crate) fn head_ended_without_verdict(&self, runs: &[ObservedRun]) -> Vec<String> {
    runs
      .iter()
      .filter(|run| run.event.as_deref() == Some("pull_request") && self.requires(run))
      .filter_map(ended_without_verdict)
      .collect()
  }

  /// The expected runs that concluded with a failure.
  pub(super) fn red<'a>(&self, runs: &'a [ObservedRun]) -> Vec<&'a ObservedRun> {
    runs.iter().filter(|run| self.expects(run) && run.conclusion.as_deref().is_some_and(is_failure)).collect()
  }

  /// The expected red push runs of main; a check that runs only on pull requests has no main verdict.
  pub(super) fn red_on_main<'a>(&self, runs: &'a [ObservedRun]) -> Vec<&'a ObservedRun> {
    runs
      .iter()
      .filter(|run| {
        run.event.as_deref() == Some("push") && self.expects(run) && run.conclusion.as_deref().is_some_and(is_failure)
      })
      .collect()
  }
}

/// The `name (pull_request) conclusion` of a pull_request run that ended with no verdict — its job or its whole
/// workflow run concluded `cancelled` or `skipped`, with `after its rerun` when the run is a rerun — or `None` for a
/// run that concluded otherwise. The head gate names such runs when a head ends unsettled.
pub(crate) fn ended_without_verdict(run: &ObservedRun) -> Option<String> {
  let conclusion = run
    .conclusion
    .as_deref()
    .filter(|conclusion| matches!(*conclusion, "cancelled" | "skipped"))
    .or_else(|| run.run_conclusion.as_deref().filter(|conclusion| matches!(*conclusion, "cancelled" | "skipped")))?;
  let after = if run.rerun { " after its rerun" } else { "" };
  Some(format!("{} (pull_request) {conclusion}{after}", run.name))
}

/// A workflow file with the events that trigger it and the job names it runs.
pub(crate) struct WorkflowJobs {
  pub(crate) path: String,
  pub(crate) events: Vec<String>,
  /// The check names the jobs register: each job's `name`, or its key when it sets none.
  pub(crate) jobs: Vec<String>,
  /// The check names each job `needs`, by the check name of the job that declares them: a job's own check name maps
  /// to the check names of the jobs it waits for, with a needed job's key resolved to its check name. A job that
  /// needs nothing has no entry.
  pub(crate) needs: BTreeMap<String, Vec<String>>,
}

/// The workflow files at a commit as their triggers and job names, sorted by path. A file that does not parse is an
/// error: a broken workflow must not drop out of the gate as if it declared no CI.
pub(crate) fn workflow_jobs(workflows: &[(String, String)]) -> anyhow::Result<Vec<WorkflowJobs>> {
  let mut found = Vec::new();
  for (path, content) in workflows {
    let doc = parse_workflow(path, content)?;
    let (jobs, needs) = job_entries(path, &doc)?;
    found.push(WorkflowJobs { path: path.clone(), events: trigger_events(&doc), jobs, needs });
  }
  found.sort_by(|a, b| a.path.cmp(&b.path));
  Ok(found)
}

/// Whether some workflow file at the commit declares a `pull_request` trigger.
pub(crate) fn declares_pull_request(workflows: &[(String, String)]) -> anyhow::Result<bool> {
  Ok(workflow_jobs(workflows)?.iter().any(|workflow| workflow.events.iter().any(|event| event == "pull_request")))
}

/// The time of the last completed check run in a check-runs list: the pass time of the commit's CI.
pub(crate) fn ci_passed_at(check_runs: &[Value]) -> Option<String> {
  check_runs.iter().filter_map(|check| string_field(check, "completed_at")).filter(|at| !at.is_empty()).max()
}

pub(crate) fn parse_workflow(path: &str, content: &str) -> anyhow::Result<serde_yaml::Value> {
  serde_yaml::from_str(content).map_err(|error| anyhow::anyhow!("{path} is not valid YAML: {error}"))
}

/// A workflow's job check names and the `needs` edges between them, keyed by the declaring job's check name.
type JobEntries = (Vec<String>, BTreeMap<String, Vec<String>>);

/// The check names a workflow's jobs register and the check names each job `needs`: each job's `name` when it sets
/// one, else its key, and its `needs` entries — a job key or a list of them — resolved to the check names of the jobs
/// they name. A `needs` entry that names no job of the workflow keeps its key, which no check run carries.
fn job_entries(path: &str, doc: &serde_yaml::Value) -> anyhow::Result<JobEntries> {
  let Some(jobs) = doc.get("jobs").and_then(serde_yaml::Value::as_mapping) else {
    return Ok((Vec::new(), BTreeMap::new()));
  };
  let mut names = BTreeMap::new();
  for (key, job) in jobs {
    let key = key.as_str().with_context(|| format!("{path} has a job key that is not a string"))?;
    let name = job.get("name").and_then(serde_yaml::Value::as_str).unwrap_or(key);
    names.insert(key.to_string(), name.to_string());
  }
  let mut check_names = Vec::with_capacity(jobs.len());
  let mut needs = BTreeMap::new();
  for (key, job) in jobs {
    let name = names.get(key.as_str().expect("a job key is text")).expect("every job key has a check name").clone();
    check_names.push(name.clone());
    let entries = match job.get("needs") {
      None => Vec::new(),
      Some(serde_yaml::Value::String(dep)) => vec![dep.clone()],
      Some(serde_yaml::Value::Sequence(deps)) => deps
        .iter()
        .map(|dep| {
          dep
            .as_str()
            .map(str::to_string)
            .with_context(|| format!("{path} job {} has a needs entry that is not a string", name))
        })
        .collect::<anyhow::Result<Vec<_>>>()?,
      Some(_) => anyhow::bail!("{path} job {name} has a needs that is not a job name or a list of them"),
    };
    if entries.is_empty() {
      continue;
    }
    let resolved = entries.iter().map(|dep| names.get(dep).cloned().unwrap_or_else(|| dep.clone())).collect::<Vec<_>>();
    needs.insert(name, resolved);
  }
  Ok((check_names, needs))
}

/// The `on` section as YAML 1.1 and 1.2 both spell it: the boolean `true` key when the parser resolved the bare word
/// `on`, the string key otherwise.
fn trigger_section(workflow: &serde_yaml::Value) -> Option<&serde_yaml::Value> {
  let mapping = workflow.as_mapping()?;
  mapping.get("on").or_else(|| mapping.get(serde_yaml::Value::Bool(true)))
}

/// The events a workflow is triggered by: one event name, a list of them, or the keys of a mapping that filters each.
fn trigger_events(workflow: &serde_yaml::Value) -> Vec<String> {
  match trigger_section(workflow) {
    Some(serde_yaml::Value::String(event)) => vec![event.clone()],
    Some(serde_yaml::Value::Sequence(events)) => {
      events.iter().filter_map(|event| event.as_str().map(str::to_string)).collect()
    }
    Some(serde_yaml::Value::Mapping(events)) => {
      events.keys().filter_map(|event| event.as_str().map(str::to_string)).collect()
    }
    _ => Vec::new(),
  }
}

//! The CI gate of a landing: one read of a head sha's check runs, judged against the workflow files that declare them.
//!
//! The check runs of the sha are the one source. A check run names its job, and a workflow file names the jobs it
//! runs, so the job names of the workflow files at the sha stand for the checks the gate waits for. The runs list and
//! the commit statuses are not read: a lagging runs list once stopped a green landing.

use std::future::Future;
use std::path::Path;

use anyhow::Context as _;
use charliebot_core::text_repr::string_field;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::github_api::{GhOutput, RestOutcome, rest_get, run_gh};

/// An expected workflow still unregistered this many seconds after its head sha was pushed is `ci-not-started`.
pub const NOT_STARTED_SECS: i64 = 600;
/// Checks still unfinished this many seconds after their head sha was pushed are `ci-timeout`.
pub const TIMEOUT_SECS: i64 = 5400;

/// One landed commit's check row: a check run on the head sha.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckRow {
  pub name: String,
  pub conclusion: Option<String>,
  pub url: Option<String>,
  pub completed_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CiVerdict {
  Pass,
  Waiting,
  NotStarted { workflow: String },
  Timeout,
  Failed { failing: Vec<CheckRow> },
}

/// One CI read of a head sha: the verdict, the check rows and the latest completed check time.
#[derive(Clone, Debug)]
pub(crate) struct CiSnapshot {
  pub verdict: CiVerdict,
  pub checks: Vec<CheckRow>,
  pub ci_passed_at: Option<String>,
}

impl CiSnapshot {
  /// The read of a landing that has no CI read, such as an ungated head or a conflicted rebase.
  pub(crate) fn unread() -> Self {
    Self { verdict: CiVerdict::Waiting, checks: Vec::new(), ci_passed_at: None }
  }
}

/// The check runs one page of the check-runs list holds at most.
const PER_PAGE: usize = 100;

/// The conclusions that pass a check.
const GREEN: [&str; 3] = ["success", "skipped", "neutral"];

/// What reading the check runs of a sha came back as.
pub(crate) enum CheckRead {
  /// Every check run of the sha, as a JSON array.
  Runs(Value),
  /// The primary rate limit is spent until `reset`, an epoch second.
  RateLimited { reset: i64 },
}

/// A workflow file with a `pull_request` trigger.
pub(super) struct PullRequestWorkflow {
  pub path: String,
  /// The trigger names a path or branch filter. Such a workflow is not expected on every head sha; its jobs count
  /// once they register.
  pub filtered: bool,
  /// The check names its jobs register: each job's `name`, or its key when it sets none.
  pub jobs: Vec<String>,
}

/// One CI read of a head sha: its check runs, judged against the workflow files at the sha. The caller passes the
/// workflow files it read at the sha. A rate-limited read holds no verdict: the landing waits for the quota instead of
/// judging a state it did not read, and the queued command reads the head sha again once the quota resets.
pub(crate) async fn read_snapshot(
  workdir: &Path,
  repo: &str,
  branch: &str,
  sha: &str,
  workflows: &[(String, String)],
  head_pushed_at: Option<&str>,
) -> anyhow::Result<CiSnapshot> {
  let workflows = pull_request_workflows(workflows)?;
  let run = |args: Vec<String>| async move { run_gh(workdir, &args).await };
  let check_runs = match read_check_runs(&run, repo, sha).await? {
    CheckRead::Runs(runs) => runs,
    CheckRead::RateLimited { reset } => {
      tracing::info!(target: "charliebot_tasks", branch = %branch, reset, "land_ci_read_rate_limited");
      return Ok(CiSnapshot::unread());
    }
  };
  let elapsed = match head_pushed_at {
    Some(pushed_at) => elapsed_secs(pushed_at)?,
    None => 0,
  };
  Ok(CiSnapshot {
    verdict: judge_ci(&workflows, &check_runs, elapsed),
    checks: check_rows(&check_runs),
    ci_passed_at: ci_passed_at(&check_runs),
  })
}

/// Every check run of `sha`, page by page through `run`. A page holding fewer than `PER_PAGE` runs is the last one.
pub(crate) async fn read_check_runs<Run, Fut>(run: &Run, repo: &str, sha: &str) -> anyhow::Result<CheckRead>
where
  Run: Fn(Vec<String>) -> Fut,
  Fut: Future<Output = anyhow::Result<GhOutput>>,
{
  let mut runs = Vec::new();
  let mut page = 1;
  loop {
    let endpoint = format!("repos/{repo}/commits/{sha}/check-runs?per_page={PER_PAGE}&page={page}");
    match rest_get(run, &endpoint, None).await? {
      RestOutcome::Body { value, .. } => {
        let listed = value
          .get("check_runs")
          .and_then(Value::as_array)
          .with_context(|| format!("gh api {endpoint} printed no check_runs list"))?;
        runs.extend(listed.iter().cloned());
        if listed.len() < PER_PAGE {
          return Ok(CheckRead::Runs(Value::Array(runs)));
        }
      }
      RestOutcome::RateLimited { reset } => return Ok(CheckRead::RateLimited { reset }),
      RestOutcome::NotModified => anyhow::bail!("gh api {endpoint} answered 304 to a GET without an ETag"),
    }
    page += 1;
  }
}

/// The one CI verdict over a head sha's check runs.
///
/// A check counts when its name is a job of a workflow with a `pull_request` trigger, so a failing check of any other
/// workflow or app does not decide. Each unfiltered workflow must register on the sha, and each of its jobs must
/// complete green; a workflow that has not registered within `NOT_STARTED_SECS` is `NotStarted`.
pub(super) fn judge_ci(workflows: &[PullRequestWorkflow], check_runs: &Value, elapsed_secs: i64) -> CiVerdict {
  let checks = check_runs.as_array().map(Vec::as_slice).unwrap_or_default();
  let mut failing = Vec::new();
  let mut incomplete = false;
  let counted_checks = checks.iter().filter(|check| is_counted(check, workflows));
  for check in counted_checks {
    match string_field(check, "conclusion") {
      Some(conclusion) if !GREEN.contains(&conclusion.as_str()) => failing.push(check_row(check)),
      Some(_) => {}
      None => incomplete = true,
    }
  }
  if !failing.is_empty() {
    return CiVerdict::Failed { failing };
  }

  let mut expected_missing = Vec::new();
  let mut expected_pending = false;
  let unfiltered_workflows = workflows.iter().filter(|workflow| !workflow.filtered);
  for workflow in unfiltered_workflows {
    if !checks.iter().any(|check| workflow.jobs.contains(&check_name(check))) {
      expected_missing.push(workflow.path.clone());
    } else if !workflow.jobs.iter().all(|job| checks.iter().any(|check| check_name(check) == *job && is_green(check))) {
      expected_pending = true;
    }
  }
  if !expected_missing.is_empty() {
    return if elapsed_secs > NOT_STARTED_SECS {
      CiVerdict::NotStarted { workflow: expected_missing[0].clone() }
    } else {
      CiVerdict::Waiting
    };
  }
  if incomplete || expected_pending {
    return if elapsed_secs > TIMEOUT_SECS { CiVerdict::Timeout } else { CiVerdict::Waiting };
  }
  CiVerdict::Pass
}

/// The seconds since the head sha was pushed.
fn elapsed_secs(pushed_at: &str) -> anyhow::Result<i64> {
  let pushed = OffsetDateTime::parse(pushed_at, &Rfc3339)
    .map_err(|error| anyhow::anyhow!("landing record's head_pushed_at is not RFC 3339 ({pushed_at}): {error}"))?;
  Ok((OffsetDateTime::now_utc() - pushed).whole_seconds())
}

/// The check rows of a sha's check runs, in the order GitHub lists them.
fn check_rows(check_runs: &Value) -> Vec<CheckRow> {
  check_runs.as_array().into_iter().flatten().map(check_row).collect()
}

/// The time of the last completed check, the pass evidence the acceptance flow reads back.
pub(crate) fn ci_passed_at(check_runs: &Value) -> Option<String> {
  check_rows(check_runs)
    .into_iter()
    .filter_map(|row| row.completed_at)
    .filter(|completed_at| !completed_at.is_empty())
    .max()
}

/// The workflow files that declare a `pull_request` trigger, sorted by path. A file that does not parse is an error:
/// a broken workflow must not drop out of the gate as if it declared no CI.
pub(super) fn pull_request_workflows(workflows: &[(String, String)]) -> anyhow::Result<Vec<PullRequestWorkflow>> {
  let mut found = Vec::new();
  for (path, content) in workflows {
    let doc = parse_workflow(path, content)?;
    if let Some(filtered) = pull_request_trigger(&doc) {
      found.push(PullRequestWorkflow { path: path.clone(), filtered, jobs: job_check_names(path, &doc)? });
    }
  }
  found.sort_by(|a, b| a.path.cmp(&b.path));
  Ok(found)
}

fn parse_workflow(path: &str, content: &str) -> anyhow::Result<serde_yaml::Value> {
  serde_yaml::from_str(content).map_err(|error| anyhow::anyhow!("{path} is not valid YAML: {error}"))
}

/// The check names a workflow's jobs register: each job's `name` when it sets one, else its key.
fn job_check_names(path: &str, doc: &serde_yaml::Value) -> anyhow::Result<Vec<String>> {
  let Some(jobs) = doc.get("jobs").and_then(serde_yaml::Value::as_mapping) else {
    return Ok(Vec::new());
  };
  jobs
    .iter()
    .map(|(key, job)| {
      let key = key.as_str().with_context(|| format!("{path} has a job key that is not a string"))?;
      Ok(job.get("name").and_then(serde_yaml::Value::as_str).unwrap_or(key).to_string())
    })
    .collect()
}

/// The `pull_request` trigger's key as YAML 1.1 and 1.2 both spell it: the boolean `true` key when
/// the parser resolved the bare word `on`, the string key otherwise.
fn trigger_section(workflow: &serde_yaml::Value) -> Option<&serde_yaml::Value> {
  let mapping = workflow.as_mapping()?;
  mapping.get("on").or_else(|| mapping.get(serde_yaml::Value::Bool(true)))
}

/// Whether the workflow declares a `pull_request` trigger, and whether that trigger carries a path
/// or branch filter (`Some(true)` means filtered).
pub(super) fn pull_request_trigger(workflow: &serde_yaml::Value) -> Option<bool> {
  let trigger = trigger_section(workflow)?;
  match trigger {
    serde_yaml::Value::String(event) if event == "pull_request" => Some(false),
    serde_yaml::Value::Sequence(events) => {
      events.iter().any(|event| event.as_str() == Some("pull_request")).then_some(false)
    }
    serde_yaml::Value::Mapping(events) => {
      let pr = events.get("pull_request")?;
      match pr {
        serde_yaml::Value::Null => Some(false),
        serde_yaml::Value::Mapping(filters) => {
          Some(["paths", "paths-ignore", "branches", "branches-ignore"].iter().any(|key| filters.get(*key).is_some()))
        }
        _ => Some(false),
      }
    }
    _ => None,
  }
}

/// Whether a check counts toward the verdict: its name is a job of some `pull_request` workflow.
fn is_counted(check: &Value, workflows: &[PullRequestWorkflow]) -> bool {
  workflows.iter().any(|workflow| workflow.jobs.contains(&check_name(check)))
}

fn is_green(check: &Value) -> bool {
  string_field(check, "conclusion").is_some_and(|conclusion| GREEN.contains(&conclusion.as_str()))
}

fn check_name(check: &Value) -> String {
  string_field(check, "name").unwrap_or_default()
}

fn check_row(check: &Value) -> CheckRow {
  CheckRow {
    name: check_name(check),
    conclusion: string_field(check, "conclusion"),
    url: string_field(check, "html_url"),
    completed_at: string_field(check, "completed_at"),
  }
}

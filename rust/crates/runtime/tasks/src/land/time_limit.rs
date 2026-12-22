//! The time limit that cut a CI step's JUnit report off, read from the run's data and the workflow file at its commit.
//!
//! A step under `timeout SECONDS` exits 124 when the limit stops it, and then its report can be left unfinished. Three
//! facts name that case, and each must hold: the job has one failed step (the job's steps), the job's check run carries
//! the failure annotation of exit 124, and the step's script at the job's commit runs one `timeout` command. A job that
//! lacks one of them names no limit, so its report keeps its parse error.

use std::collections::BTreeSet;
use std::future::Future;
use std::path::Path;
use std::sync::LazyLock;

use anyhow::Context as _;
use charliebot_core::github_rest;
use regex::Regex;
use serde_json::Value;

use super::ci_gate::{PagedRead, parse_workflow, read_paged};
use super::shared::workflow_files_at;
use super::watch_clock::RateLimited;
use crate::github_api::{EtagCache, GhOutput, RestOutcome, rest_get};

/// The failure annotation that GitHub writes on a job whose step exited 124, the status that `timeout` returns when its
/// limit stops the command.
const EXIT_124_MESSAGE: &str = "Process completed with exit code 124.";
/// A `timeout SECONDS` command in a step's script, with the limit that it names.
static TIMEOUT_COMMAND: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"(?:^|[\s;&|(])timeout\s+(\d+)\s").expect("the timeout pattern compiles")
});

/// A step that a time limit stopped: its name and the limit in seconds.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct TimedOutStep {
  step: String,
  limit_secs: u64,
}

impl TimedOutStep {
  /// The verdict's note on the step: its name, its limit and the report that the limit left cut off.
  pub(crate) fn note(&self) -> String {
    format!(
      "step \"{}\" hit its {} s time limit; its JUnit report is cut off",
      self.step, self.limit_secs
    )
  }
}

/// The step of the job whose page is `job_url` that a time limit stopped, when the run's data and the workflow file at
/// the job's commit show one. `None` when no step of the job exited 124 under a `timeout` command.
pub(crate) async fn timed_out_step<Run, Fut>(
  gh: &Run,
  workdir: &Path,
  repo: &str,
  job_url: &str,
) -> anyhow::Result<Option<TimedOutStep>>
where
  Run: Fn(Vec<String>) -> Fut,
  Fut: Future<Output = anyhow::Result<GhOutput>>,
{
  let (job_id, job_json) = read_job(gh, repo, job_url).await?;
  let job = field(&job_json, "name", &job_id)?;
  let Some(step) = failed_step(&job_json, &job)? else {
    return Ok(None);
  };
  if !exited_124(gh, &job_json, &job).await? {
    return Ok(None);
  }
  let head = field(&job_json, "head_sha", &job)?;
  let scripts: Vec<String> =
    step_scripts(&workflow_files_at(workdir, &head).await?, &job, &step)?.into_iter().collect();
  let [script] = scripts.as_slice() else {
    anyhow::bail!("step {step} of job {job} has {} run scripts at {head}, not one", scripts.len());
  };
  Ok(timeout_limit(script, &step)?.map(|limit_secs| TimedOutStep { step, limit_secs }))
}

/// The items of a list that `read_paged` read. A rate limit is the `RateLimited` error: the lookup cannot answer without
/// the list, and the watch waits for the reset before it reads again.
fn listed(read: PagedRead, endpoint: &str) -> anyhow::Result<Vec<Value>> {
  match read {
    PagedRead::Items(items) => Ok(items),
    PagedRead::RateLimited { reset } => {
      Err(RateLimited::new(format!("the read of {endpoint}"), reset)?.into())
    }
  }
}

/// The JSON object of a REST read of one resource. A rate limit is the `RateLimited` error: the lookup cannot answer
/// without the object.
fn single(read: RestOutcome, endpoint: &str) -> anyhow::Result<Value> {
  match read {
    RestOutcome::Body { value, .. } => Ok(value),
    RestOutcome::RateLimited { reset } => {
      Err(RateLimited::new(format!("the read of {endpoint}"), reset)?.into())
    }
    RestOutcome::NotModified => {
      anyhow::bail!("gh api {endpoint} answered 304 to a GET without an ETag")
    }
  }
}

/// The steps of the job whose page is `job_url` that failed. A job that names no failed test is judged by each of these,
/// so the same step failing on main is the same failure even when another step also fails.
pub(crate) async fn failed_steps<Run, Fut>(
  gh: &Run,
  repo: &str,
  job_url: &str,
) -> anyhow::Result<Vec<String>>
where
  Run: Fn(Vec<String>) -> Fut,
  Fut: Future<Output = anyhow::Result<GhOutput>>,
{
  let (job_id, job_json) = read_job(gh, repo, job_url).await?;
  let failed = failed_names(&job_json, &job_id)?;
  Ok(failed)
}

/// The job whose page is `job_url`: its id and its JSON object.
async fn read_job<Run, Fut>(gh: &Run, repo: &str, job_url: &str) -> anyhow::Result<(String, Value)>
where
  Run: Fn(Vec<String>) -> Fut,
  Fut: Future<Output = anyhow::Result<GhOutput>>,
{
  let job_id = job_url
    .rsplit_once("/job/")
    .map(|(_, id)| id)
    .with_context(|| format!("{job_url} is not a job page URL"))?;
  let endpoint = format!("repos/{repo}/actions/jobs/{job_id}");
  let job_json = single(rest_get(gh, &endpoint, None).await?, &endpoint)?;
  Ok((job_id.to_string(), job_json))
}

/// The names of the job's steps whose conclusion is `failure`, in job order.
fn failed_names(job_json: &Value, job: &str) -> anyhow::Result<Vec<String>> {
  let steps = job_json
    .get("steps")
    .and_then(Value::as_array)
    .with_context(|| format!("job {job} lists no steps"))?;
  steps
    .iter()
    .filter(|step| step.get("conclusion").and_then(Value::as_str) == Some("failure"))
    .map(|step| field(step, "name", job))
    .collect()
}

/// The name of the job's one failed step; `None` when no step failed.
fn failed_step(job_json: &Value, job: &str) -> anyhow::Result<Option<String>> {
  let failed = failed_names(job_json, job)?;
  match failed.as_slice() {
    [] => Ok(None),
    [step] => Ok(Some(step.clone())),
    _ => anyhow::bail!(
      "job {job} failed {} steps; a time limit cannot be attributed to one of them",
      failed.len()
    ),
  }
}

/// Whether the job's check run carries the failure annotation that exit status 124 leaves.
async fn exited_124<Run, Fut>(gh: &Run, job_json: &Value, job: &str) -> anyhow::Result<bool>
where
  Run: Fn(Vec<String>) -> Fut,
  Fut: Future<Output = anyhow::Result<GhOutput>>,
{
  let check_run = field(job_json, "check_run_url", job)?;
  let path = check_run
    .strip_prefix(github_rest::API_BASE)
    .with_context(|| format!("{check_run} of job {job} is not an API URL"))?;
  let endpoint = format!("{path}/annotations");
  let annotations =
    listed(read_paged(gh, &EtagCache::default(), &endpoint, None).await?, &endpoint)?;
  Ok(annotations.iter().any(|annotation| {
    annotation.get("annotation_level").and_then(Value::as_str) == Some("failure")
      && annotation.get("message").and_then(Value::as_str) == Some(EXIT_124_MESSAGE)
  }))
}

/// The distinct `run` scripts of the steps named `step` in the jobs that `job` names, across the workflow files.
fn step_scripts(
  workflows: &[(String, String)],
  job: &str,
  step: &str,
) -> anyhow::Result<BTreeSet<String>> {
  let mut scripts = BTreeSet::new();
  for (path, content) in workflows {
    let doc = parse_workflow(path, content)?;
    let Some(jobs) = doc.get("jobs").and_then(serde_yaml::Value::as_mapping) else {
      continue;
    };
    for (key, body) in jobs {
      let key =
        key.as_str().with_context(|| format!("{path} has a job key that is not a string"))?;
      if body.get("name").and_then(serde_yaml::Value::as_str).unwrap_or(key) != job {
        continue;
      }
      let steps = body.get("steps").and_then(serde_yaml::Value::as_sequence).into_iter().flatten();
      scripts.extend(
        steps
          .filter(|listed_step| {
            listed_step.get("name").and_then(serde_yaml::Value::as_str) == Some(step)
          })
          .filter_map(|listed_step| listed_step.get("run").and_then(serde_yaml::Value::as_str))
          .map(str::to_string),
      );
    }
  }
  Ok(scripts)
}

/// The limit of the one `timeout` command in a step's script; `None` when the script runs none.
fn timeout_limit(script: &str, step: &str) -> anyhow::Result<Option<u64>> {
  let limits = TIMEOUT_COMMAND
    .captures_iter(script)
    .map(|captures| captures[1].parse::<u64>())
    .collect::<Result<Vec<u64>, _>>()
    .with_context(|| format!("the timeout limit of step {step} is not a number of seconds"))?;
  match limits.as_slice() {
    [] => Ok(None),
    [limit] => Ok(Some(*limit)),
    _ => anyhow::bail!(
      "step {step} runs {} timeout commands; its limit is not one number",
      limits.len()
    ),
  }
}

/// The string under `key` of a job or step, which GitHub always sets; `owner` names the job or step in the error.
fn field(value: &Value, key: &str, owner: &str) -> anyhow::Result<String> {
  value
    .get(key)
    .and_then(Value::as_str)
    .map(str::to_string)
    .with_context(|| format!("{owner} has no {key}"))
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::failed_names;

  #[test]
  fn a_job_lists_each_failed_step_separately() {
    let job = json!({
      "steps": [
        { "name": "shared failure", "conclusion": "failure" },
        { "name": "passed", "conclusion": "success" },
        { "name": "head-only failure", "conclusion": "failure" }
      ]
    });

    assert_eq!(
      failed_names(&job, "check job").expect("the job lists its steps"),
      ["shared failure", "head-only failure"]
    );
  }
}

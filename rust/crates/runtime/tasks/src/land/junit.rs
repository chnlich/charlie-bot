//! The failing tests of one JUnit report, as the CI jobs upload them in their `<check>-junit` artifacts, and the
//! GitHub reads that fetch those reports.
//!
//! A test is identified the way `dev/check-unit-test-time.mjs` identifies it: by its binary id and its name. nextest
//! writes the binary id in `classname`; a node testcase has no classname and names its test file in `file`. A failure
//! also carries its detail (`failure_key`), so one testcase can name several failures.

use std::collections::BTreeSet;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::Context as _;
use charliebot_core::text_repr::string_field;
use roxmltree::{Document, Node};
use serde_json::Value;

use super::ci_gate::{ObservedRun, PagedRead, read_paged};
use super::failure_key::{JobFailures, TestId, failure_details};
use super::time_limit;
use super::watch_clock::RateLimited;
use crate::github_api::{EtagCache, GhOutput, RestOutcome, rest_get, run_gh};

/// The artifact that a job uploads its JUnit report as: the job's name and this suffix.
const JUNIT_SUFFIX: &str = "-junit";

/// The failures of the testcases of one JUnit report that carry a `failure` or `error` child, in document order.
pub(crate) fn failing_tests(xml: &str) -> anyhow::Result<Vec<TestId>> {
  let document = Document::parse(xml).context("a JUnit report is not XML")?;
  let mut failing = Vec::new();
  for testcase in document.descendants().filter(|node| node.has_tag_name("testcase")) {
    let failures: Vec<Node> = testcase
      .children()
      .filter(|child| child.has_tag_name("failure") || child.has_tag_name("error"))
      .collect();
    if failures.is_empty() {
      continue;
    }
    let name = testcase.attribute("name").context("a failing testcase has no name")?;
    let binary = testcase
      .attribute("classname")
      .or_else(|| testcase.attribute("file"))
      .with_context(|| format!("failing testcase {name} names neither a classname nor a file"))?;
    // A set keeps one failure per key: two messages of one testcase that differ only in their numbers are one failure.
    let mut details = BTreeSet::new();
    for failure in failures {
      let text: String =
        failure.descendants().filter(Node::is_text).filter_map(|node| node.text()).collect();
      for detail in failure_details(&text, failure.attribute("message").unwrap_or_default()) {
        details.insert(TestId { binary: binary.to_string(), name: name.to_string(), detail });
      }
    }
    failing.extend(details);
  }
  Ok(failing)
}

/// The failures of one run's job, read from its `<job>-junit` artifact. `None` when the run has no workflow run to hold
/// an artifact, or the job uploaded no report. A report that is present must parse.
pub(crate) async fn github_failing_tests(
  workdir: &Path,
  repo: &str,
  run: &ObservedRun,
) -> anyhow::Result<Option<JobFailures>> {
  let gh = |args: Vec<String>| async move { run_gh(workdir, &args).await };
  github_failing_tests_with(&gh, workdir, repo, run).await
}

/// The failed steps of one run's job, read from its job page; empty when no step failed.
pub(crate) async fn github_failed_steps(
  workdir: &Path,
  repo: &str,
  run: &ObservedRun,
) -> anyhow::Result<Vec<String>> {
  let job_url = run.url.as_deref().with_context(|| format!("{} has no job page URL", run.name))?;
  let gh = |args: Vec<String>| async move { run_gh(workdir, &args).await };
  time_limit::failed_steps(&gh, repo, job_url).await
}

/// The plain-text log of one run's job.
pub(crate) async fn github_job_log(
  workdir: &Path,
  repo: &str,
  run: &ObservedRun,
) -> anyhow::Result<String> {
  let gh = |args: Vec<String>| async move { run_gh(workdir, &args).await };
  github_job_log_with(&gh, repo, run).await
}

/// `github_job_log` over any `gh` runner.
pub(crate) async fn github_job_log_with<Run, Fut>(
  gh: &Run,
  repo: &str,
  run: &ObservedRun,
) -> anyhow::Result<String>
where
  Run: Fn(Vec<String>) -> Fut,
  Fut: Future<Output = anyhow::Result<GhOutput>>,
{
  let job_url = run.url.as_deref().with_context(|| format!("{} has no job page URL", run.name))?;
  let (_, job_id) =
    job_url.rsplit_once("/job/").with_context(|| format!("{job_url} is not a job page URL"))?;
  let endpoint = format!("repos/{repo}/actions/jobs/{job_id}/logs");
  // A job log holds color codes, and `gh` refuses to print them without the flag.
  let output =
    gh(vec!["api".to_string(), "--allow-escape-sequences".to_string(), endpoint.clone()]).await?;
  anyhow::ensure!(output.success, "gh api {endpoint} failed: {}", output.stderr.trim());
  Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// `github_failing_tests` over any `gh` runner, so a test answers each call that the read makes.
pub(crate) async fn github_failing_tests_with<Run, Fut>(
  gh: &Run,
  workdir: &Path,
  repo: &str,
  run: &ObservedRun,
) -> anyhow::Result<Option<JobFailures>>
where
  Run: Fn(Vec<String>) -> Fut,
  Fut: Future<Output = anyhow::Result<GhOutput>>,
{
  let Some(run_id) = run.run_id else {
    return Ok(None);
  };
  let artifact = format!("{}{JUNIT_SUFFIX}", run.name);
  let report = format!("the report {artifact} of run {run_id}");
  // The artifacts this run uploaded under that name: the report is the one row, and none means the job uploaded no
  // report.
  let endpoint = format!("repos/{repo}/actions/runs/{run_id}/artifacts?name={artifact}");
  let listed = match read_paged(gh, &EtagCache::default(), &endpoint, Some("artifacts")).await? {
    PagedRead::Items(items) => items,
    PagedRead::RateLimited { reset } => return Err(RateLimited::new(report, reset)?.into()),
  };
  let uploaded =
    listed.iter().any(|item| string_field(item, "name").as_deref() == Some(artifact.as_str()));
  if !uploaded {
    return Ok(None);
  }
  let scratch = ScratchDir::create()?;
  let download = gh(vec![
    "run".to_string(),
    "download".to_string(),
    run_id.to_string(),
    "--repo".to_string(),
    repo.to_string(),
    "--name".to_string(),
    artifact.clone(),
    "--dir".to_string(),
    scratch.path().display().to_string(),
  ])
  .await?;
  if !download.success {
    // gh's message names GitHub's rate limit when the limit refused the download.
    if download.stderr.contains("rate limit") {
      let reset = rate_limit_reset(gh).await?;
      return Err(RateLimited::new(report, reset)?.into());
    }
    anyhow::bail!("gh run download {run_id} --name {artifact} failed: {}", download.stderr.trim());
  }
  let mut reports = xml_files(scratch.path())?;
  reports.sort();
  let mut tests = Vec::new();
  for report in reports {
    let xml =
      fs::read_to_string(&report).with_context(|| format!("cannot read {}", report.display()))?;
    match failing_tests(&xml).with_context(|| format!("{} of {artifact}", report.display())) {
      Ok(found) => tests.extend(found),
      Err(error) => return unparseable_report(gh, workdir, repo, run, error).await,
    }
  }
  Ok(Some(JobFailures::Tests(tests)))
}

/// The epoch second at which GitHub's core rate limit lifts. GitHub does not count `/rate_limit` against that limit, so
/// the read answers while the limit holds.
async fn rate_limit_reset<Run, Fut>(gh: &Run) -> anyhow::Result<i64>
where
  Run: Fn(Vec<String>) -> Fut,
  Fut: Future<Output = anyhow::Result<GhOutput>>,
{
  match rest_get(gh, "rate_limit", None).await? {
    RestOutcome::Body { value, .. } => value
      .pointer("/resources/core/reset")
      .and_then(Value::as_i64)
      .context("gh api rate_limit names no core reset"),
    RestOutcome::RateLimited { reset } => Ok(reset),
    RestOutcome::NotModified => {
      anyhow::bail!("gh api rate_limit answered 304 to a GET without an ETag")
    }
  }
}

/// The failures of a job whose report does not parse: the time limit that cut the report off, when the run data names
/// one. Otherwise the parse error stands; a lookup that fails joins it, so the report's cause is never lost. A lookup
/// that a rate limit refuses is the `RateLimited` error, which the watch waits out before it reads the report again.
async fn unparseable_report<Run, Fut>(
  gh: &Run,
  workdir: &Path,
  repo: &str,
  run: &ObservedRun,
  error: anyhow::Error,
) -> anyhow::Result<Option<JobFailures>>
where
  Run: Fn(Vec<String>) -> Fut,
  Fut: Future<Output = anyhow::Result<GhOutput>>,
{
  let lookup = match run.url.as_deref() {
    Some(job_url) => time_limit::timed_out_step(gh, workdir, repo, job_url).await,
    None => Err(anyhow::anyhow!("{} has no job page URL", run.name)),
  };
  match lookup {
    Ok(Some(step)) => Ok(Some(JobFailures::CutOff(step.note()))),
    Ok(None) => Err(error),
    Err(lookup) if lookup.is::<RateLimited>() => Err(lookup),
    Err(lookup) => Err(error.context(format!("its step's time limit cannot be read: {lookup:#}"))),
  }
}

/// The `.xml` files that directly hold a downloaded artifact.
fn xml_files(dir: &Path) -> anyhow::Result<Vec<PathBuf>> {
  let mut files = Vec::new();
  for entry in fs::read_dir(dir).with_context(|| format!("cannot list {}", dir.display()))? {
    let path = entry.with_context(|| format!("cannot list {}", dir.display()))?.path();
    if path.extension().is_some_and(|extension| extension == "xml") {
      files.push(path);
    }
  }
  Ok(files)
}

/// A directory under the system temporary directory that is removed when it drops.
struct ScratchDir(PathBuf);

impl ScratchDir {
  fn create() -> anyhow::Result<Self> {
    let nanos = SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos();
    let path =
      std::env::temp_dir().join(format!("charliebot-junit-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&path).with_context(|| format!("cannot create {}", path.display()))?;
    Ok(Self(path))
  }

  fn path(&self) -> &Path {
    &self.0
  }
}

impl Drop for ScratchDir {
  fn drop(&mut self) {
    if let Err(error) = fs::remove_dir_all(&self.0) {
      tracing::warn!(
        target: "charliebot_tasks",
        path = %self.0.display(),
        error = %error,
        "land_junit_scratch_remove_failed"
      );
    }
  }
}

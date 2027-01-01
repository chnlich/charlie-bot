//! The tests of one commit, for a wait on them: every check run, every commit status and every workflow run.
//!
//! The landing judges its own required jobs (`land::ci_gate`); a wait on any repository has no required list, so it
//! only counts. It reads through the landing's `read_check_runs` and `read_paged`, so the paging, the ETag cache and
//! the rate-limit outcome are the landing's.

use std::future::Future;

use anyhow::Context as _;
use charliebot_core::github_rest::{self, pull_path};
use charliebot_core::text_repr::string_field;
use serde_json::Value;

use crate::github_api::{CachedRead, EtagCache, GhOutput, cached_get};
use crate::land::ci_gate::{PagedRead, read_check_runs, read_paged};

/// What a read came back as: the answer, or GitHub's rate limit holding it until `reset`, an epoch second.
pub enum Read<T> {
  Value(T),
  RateLimited { reset: i64 },
}

/// A pull request's newest head and state.
pub struct PullState {
  pub head: String,
  pub merged: bool,
  pub open: bool,
}

/// One failed test: its check name or status context, and its page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FailedTest {
  pub name: String,
  pub url: Option<String>,
}

/// The tests of one commit, counted.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommitTests {
  pub passed: usize,
  pub failed: Vec<FailedTest>,
  /// Results that neither pass nor fail: skipped, neutral, cancelled and stale.
  pub other: usize,
  /// Check runs and statuses with no result yet.
  pub unfinished: usize,
  /// Workflow runs that are queued or in progress; a run may not have registered all its jobs yet.
  pub open_runs: usize,
}

impl CommitTests {
  /// Whether the commit has at least one test and none is waiting or running.
  pub fn finished(&self) -> bool {
    let results = self.passed + self.failed.len() + self.other;
    results > 0 && self.unfinished == 0 && self.open_runs == 0
  }

  fn count(&mut self, result: Option<&str>, name: String, url: Option<String>) {
    match result {
      None | Some("pending") => self.unfinished += 1,
      Some("success") => self.passed += 1,
      Some("failure" | "error" | "timed_out" | "startup_failure" | "action_required") => {
        self.failed.push(FailedTest { name, url });
      }
      Some(_) => self.other += 1,
    }
  }
}

/// The newest head and state of pull request `number`.
pub async fn read_pull<Run, Fut>(
  run: &Run,
  cache: &EtagCache,
  repo: &str,
  number: u64,
) -> anyhow::Result<Read<PullState>>
where
  Run: Fn(Vec<String>) -> Fut,
  Fut: Future<Output = anyhow::Result<GhOutput>>,
{
  let endpoint = pull_path(repo, number);
  let pull = match cached_get(run, cache, &endpoint).await? {
    CachedRead::Body(pull) => pull,
    CachedRead::RateLimited { reset } => return Ok(Read::RateLimited { reset }),
  };
  let head = pull
    .pointer(github_rest::PULL_HEAD_SHA_POINTER)
    .and_then(Value::as_str)
    .with_context(|| format!("gh api {endpoint} names no head commit"))?;
  let state = string_field(&pull, "state").with_context(|| format!("{endpoint} has no state"))?;
  Ok(Read::Value(PullState {
    head: head.to_string(),
    merged: pull.get("merged").and_then(Value::as_bool).unwrap_or(false),
    open: state == "open",
  }))
}

/// The check runs, commit statuses and workflow runs of `sha`.
pub async fn read_commit_tests<Run, Fut>(
  run: &Run,
  cache: &EtagCache,
  repo: &str,
  sha: &str,
) -> anyhow::Result<Read<CommitTests>>
where
  Run: Fn(Vec<String>) -> Fut,
  Fut: Future<Output = anyhow::Result<GhOutput>>,
{
  let mut tests = CommitTests::default();
  let checks = match read_check_runs(run, cache, repo, sha).await? {
    PagedRead::Items(items) => items,
    PagedRead::RateLimited { reset } => return Ok(Read::RateLimited { reset }),
  };
  for check in &checks {
    let done = string_field(check, "status").as_deref() == Some("completed");
    let conclusion = string_field(check, "conclusion").filter(|_| done);
    let name = string_field(check, "name").context("a check run has no name")?;
    tests.count(conclusion.as_deref(), name, string_field(check, "html_url"));
  }
  let status_url = format!("repos/{repo}/commits/{sha}/status");
  let statuses = match read_paged(run, cache, &status_url, Some("statuses")).await? {
    PagedRead::Items(items) => items,
    PagedRead::RateLimited { reset } => return Ok(Read::RateLimited { reset }),
  };
  for status in &statuses {
    let state = string_field(status, "state").context("a commit status has no state")?;
    let name = string_field(status, "context").context("a commit status has no context")?;
    tests.count(Some(&state), name, string_field(status, "target_url"));
  }
  // Read last: a run that starts after the two lists were read is still open here.
  let runs_url = format!("repos/{repo}/actions/runs?head_sha={sha}");
  let runs = match read_paged(run, cache, &runs_url, Some("workflow_runs")).await? {
    PagedRead::Items(items) => items,
    PagedRead::RateLimited { reset } => return Ok(Read::RateLimited { reset }),
  };
  for workflow_run in &runs {
    if string_field(workflow_run, "status").as_deref() != Some("completed") {
      tests.open_runs += 1;
    } else if string_field(workflow_run, "conclusion").as_deref() == Some("startup_failure") {
      // A workflow that never started a job has no check run to show its failure.
      let name = string_field(workflow_run, "name").context("a workflow run has no name")?;
      tests.count(Some("startup_failure"), name, string_field(workflow_run, "html_url"));
    }
  }
  Ok(Read::Value(tests))
}

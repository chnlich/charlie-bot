//! The reads of one pull request's fields from GitHub's REST API.

use std::path::Path;

use charliebot_core::github_rest::{self, pull_path};
use serde_json::Value;

use crate::github_api::{GhOutput, RestOutcome, rest_get, run_gh};
use crate::land::watch_clock::{RateLimited, ReadWait};

/// The field at JSON `pointer` of PR `pr` on `repo`, as GitHub's REST API reports it. A rate limit is waited out to its
/// reset, and the read is made again.
async fn pr_field(worktree: &Path, repo: &str, pr: u64, pointer: &str) -> anyhow::Result<Value> {
  let run = |args: Vec<String>| async move { run_gh(worktree, &args).await };
  pr_field_with(&run, repo, pr, pointer).await
}

/// `pr_field` over any `gh` runner.
async fn pr_field_with<Run, Fut>(
  run: &Run,
  repo: &str,
  pr: u64,
  pointer: &str,
) -> anyhow::Result<Value>
where
  Run: Fn(Vec<String>) -> Fut,
  Fut: Future<Output = anyhow::Result<GhOutput>>,
{
  let mut waits = ReadWait::default();
  loop {
    match pr_field_once(run, repo, pr, pointer).await {
      Ok(value) => return Ok(value),
      Err(error) => {
        let reset = error.downcast::<RateLimited>()?.reset;
        waits.wait_out(&pr_read(repo, pr), reset).await?
      }
    }
  }
}

/// One read of the field at JSON `pointer` of PR `pr`, which never waits: a rate limit is the `RateLimited` error.
async fn pr_field_once<Run, Fut>(
  run: &Run,
  repo: &str,
  pr: u64,
  pointer: &str,
) -> anyhow::Result<Value>
where
  Run: Fn(Vec<String>) -> Fut,
  Fut: Future<Output = anyhow::Result<GhOutput>>,
{
  let endpoint = pull_path(repo, pr);
  match rest_get(run, &endpoint, None).await? {
    RestOutcome::Body { mut value, .. } => {
      Ok(value.pointer_mut(pointer).map(Value::take).unwrap_or_default())
    }
    RestOutcome::RateLimited { reset } => Err(RateLimited::new(pr_read(repo, pr), reset)?.into()),
    RestOutcome::NotModified => {
      anyhow::bail!("gh api {endpoint} answered 304 to a GET that sent no ETag")
    }
  }
}

fn pr_read(repo: &str, pr: u64) -> String {
  format!("the read of PR {pr} of {repo}")
}

/// The head sha of PR `pr` on `repo`, as GitHub reports it.
pub async fn pr_head(worktree: &Path, repo: &str, pr: u64) -> anyhow::Result<String> {
  match pr_field(worktree, repo, pr, github_rest::PULL_HEAD_SHA_POINTER).await? {
    Value::String(head) if !head.is_empty() => Ok(head),
    _ => anyhow::bail!("GitHub reported no head sha for PR {pr} of {repo}"),
  }
}

/// The base branch that PR `pr` on `repo` merges into, as GitHub reports it.
pub async fn pr_base(worktree: &Path, repo: &str, pr: u64) -> anyhow::Result<String> {
  match pr_field(worktree, repo, pr, "/base/ref").await? {
    Value::String(base) if !base.is_empty() => Ok(base),
    _ => anyhow::bail!("GitHub reported no base branch for PR {pr} of {repo}"),
  }
}

/// Whether PR `pr` on `repo` is a draft, as GitHub reports it. A reply that is neither `true` nor `false` is an error.
pub async fn pr_is_draft(worktree: &Path, repo: &str, pr: u64) -> anyhow::Result<bool> {
  draft_of(pr_field(worktree, repo, pr, "/draft").await?, repo, pr)
}

/// `pr_is_draft` over any `gh` runner, in one read that never waits: a rate limit is the `RateLimited` error. A caller
/// that holds the landing turn reads this way, since a wait there would leave the turn without a heartbeat.
pub(crate) async fn pr_is_draft_once<Run, Fut>(
  run: &Run,
  repo: &str,
  pr: u64,
) -> anyhow::Result<bool>
where
  Run: Fn(Vec<String>) -> Fut,
  Fut: Future<Output = anyhow::Result<GhOutput>>,
{
  draft_of(pr_field_once(run, repo, pr, "/draft").await?, repo, pr)
}

fn draft_of(value: Value, repo: &str, pr: u64) -> anyhow::Result<bool> {
  match value {
    Value::Bool(draft) => Ok(draft),
    other => {
      anyhow::bail!("GitHub reported an unreadable draft state for PR {pr} of {repo}: {other}")
    }
  }
}

#[cfg(test)]
mod tests {
  use std::time::Duration;

  use super::*;
  use crate::land::watch_clock::pause_clock_at;

  /// The epoch second at which the paused clock of a rate-limit test starts.
  const PAUSED_EPOCH: i64 = 1_800_000_000;

  #[tokio::test(start_paused = true)]
  async fn a_rate_limit_on_a_pr_read_is_waited_out_to_its_reset() {
    let _clock = pause_clock_at(PAUSED_EPOCH);
    let reset = PAUSED_EPOCH + 30;
    let calls = std::cell::Cell::new(0);
    let run = |args: Vec<String>| {
      assert_eq!(args, ["api", "-i", "repos/acme/widgets/pulls/7"]);
      calls.set(calls.get() + 1);
      let stdout = if calls.get() == 1 {
        format!(
          "HTTP/2.0 403 Forbidden\r\nx-ratelimit-remaining: 0\r\nx-ratelimit-reset: {reset}\r\n\r\n{{}}"
        )
      } else {
        let body = r#"{"head":{"sha":"abc123"},"base":{"ref":"main"},"draft":true}"#;
        format!("HTTP/2.0 200 OK\r\n\r\n{body}")
      };
      let output =
        GhOutput { success: calls.get() > 1, stdout: stdout.into_bytes(), stderr: String::new() };
      std::future::ready(Ok(output))
    };
    let started = tokio::time::Instant::now();
    let head = pr_field_with(&run, "acme/widgets", 7, "/head/sha").await.expect("the read waits");
    assert_eq!(head, "abc123");
    assert!(started.elapsed() >= Duration::from_secs(30), "the second read came before the reset");
    let base = pr_field_with(&run, "acme/widgets", 7, "/base/ref").await.expect("the base reads");
    let draft = pr_field_with(&run, "acme/widgets", 7, "/draft").await.expect("the draft reads");
    assert_eq!((base, draft), (Value::from("main"), Value::from(true)));
  }
}

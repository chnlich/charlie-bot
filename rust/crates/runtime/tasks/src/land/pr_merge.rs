//! The write to a base that a GitHub rule closes to direct pushes: the squash merge of the task's pull request over REST.
//!
//! GitHub merges the queued head, the one its pull request checks ran on, and never the head that a queued round rebased
//! locally. The call passes no bypass flag, so GitHub's refusal of an unmet rule is the landing's answer.

use std::future::Future;
use std::time::Duration;

use anyhow::Context as _;
use charliebot_core::github_rest::{self, pull_path};
use serde_json::Value;

use super::github_retry;
use super::history;
use super::queue_round::{Lane, Round, keep_turn_alive, stopped_record};
use super::record::{LandingRecord, QueueEnd, STATE_PR_MERGE_REQUIRED, write_queued_record};
use super::shared::{
  CommitText, LandRemote, PrMerge, TaskLanding, commits_ahead, fetch_base, parse_pr_url,
};
use super::watch_clock::RateLimited;
use crate::git;
use crate::github_api::{self, GhOutput, RestOutcome, WriteOutcome, run_host_gh};
use crate::land_queue::Claim;
use crate::review_text;

/// How many merge requests one landing sends while GitHub answers that it cannot merge yet.
const MERGE_TRIES: u32 = 3;
const BUSY_PAUSE: Duration = Duration::from_secs(2);

/// `merge_once` through the host `gh`: the agent `gh` wrapper refuses a REST merge in the CharlieBot repository to keep
/// it for `charliebot land`.
pub(super) async fn merge_on_github(
  ctx: &TaskLanding,
  pr_url: &str,
  sha: &str,
  text: &CommitText,
) -> anyhow::Result<PrMerge> {
  let pr = parse_pr_url(pr_url)?.1;
  let run = |args: Vec<String>| async move { run_host_gh(&ctx.worktree, &args).await };
  let base = review_text::review_published_branch(&ctx.base_branch);
  merge_once(&run, &ctx.repo, pr, base, sha, text).await
}

/// One merge request for PR `pr` at head `sha`. It reads the pull request first, so a try after a lost answer finds the
/// merge that took effect and sends nothing.
pub(crate) async fn merge_once<Run, Fut>(
  run: &Run,
  repo: &str,
  pr: u64,
  base: &str,
  sha: &str,
  text: &CommitText,
) -> anyhow::Result<PrMerge>
where
  Run: Fn(Vec<String>) -> Fut,
  Fut: Future<Output = anyhow::Result<GhOutput>>,
{
  let pull = pull_path(repo, pr);
  let read = match github_api::rest_get(run, &pull, None).await? {
    RestOutcome::Body { value, .. } => value,
    RestOutcome::RateLimited { reset } => return rate_limited(&pull, reset),
    RestOutcome::NotModified => {
      anyhow::bail!("gh api {pull} answered 304 to an unconditional read")
    }
  };
  if read["base"]["ref"] != base {
    return Ok(PrMerge::Refused(format!(
      "PR {pr} of {repo} targets {} instead of {base}",
      read["base"]["ref"]
    )));
  }
  if read["merged"] == Value::Bool(true) {
    anyhow::ensure!(
      read.pointer(github_rest::PULL_HEAD_SHA_POINTER).and_then(Value::as_str) == Some(sha),
      "PR {pr} of {repo} was merged at another head than {sha}"
    );
    let merged = read["merge_commit_sha"].as_str();
    let merged =
      merged.with_context(|| format!("merged PR {pr} of {repo} names no merge commit"))?;
    return Ok(PrMerge::Merged(merged.to_string()));
  }
  let endpoint = format!("{pull}/merge");
  let mut fields = vec![("sha", sha), ("merge_method", "squash")];
  if let Some((title, message)) = text {
    fields.extend([("commit_title", title.as_str()), ("commit_message", message.as_str())]);
  }
  let (status, body) = match github_api::rest_put(run, &endpoint, &fields).await? {
    WriteOutcome::Answer { status, body } => (status, body),
    WriteOutcome::RateLimited { reset } => return rate_limited(&endpoint, reset),
  };
  if status == 200 && body["merged"] == Value::Bool(true) {
    let merged = body["sha"].as_str().with_context(|| format!("{endpoint} answered no sha"))?;
    return Ok(PrMerge::Merged(merged.to_string()));
  }
  let message = body["message"].as_str().unwrap_or("no message");
  let answer = format!("gh api {endpoint} answered HTTP {status}: {message}");
  // A server error is an error here, so the caller's retry reads the pull request again.
  anyhow::ensure!(status < 500, "{answer}");
  let computing = read["mergeable"].is_null() && message.contains("not mergeable");
  if status == 405 && (message.contains("Base branch was modified") || computing) {
    return Ok(PrMerge::Busy(answer));
  }
  Ok(PrMerge::Refused(answer))
}

fn rate_limited(endpoint: &str, reset: i64) -> anyhow::Result<PrMerge> {
  Ok(PrMerge::Refused(RateLimited::new(endpoint.to_string(), reset)?.to_string()))
}

/// Merges the pull request of a gated landing whose push to the base a GitHub rule refused. A merge moves `round` to the
/// merge commit and returns its first parent, for the caller to record as written. A refusal ends the landing: it records
/// `pr-merge-required` with GitHub's answer. Either way the turn and the entry are released.
#[allow(
  clippy::too_many_arguments,
  reason = "each argument is one part of the queued landing state"
)]
pub(super) async fn finish<R: LandRemote>(
  lane: &Lane<'_>,
  remote: &R,
  claim: &mut Claim,
  round: &mut Round,
  pr_url: &str,
  tested_base: &str,
) -> anyhow::Result<Result<String, QueueEnd>> {
  let ctx = lane.ctx;
  let published = review_text::review_published_branch(&ctx.base_branch).to_string();
  // A round that rewrote the head skipped the ready mark before its push.
  if round.sha != lane.queued
    && let Some(end) = github_retry::ready_pr(lane, claim, remote, round, pr_url).await?
  {
    return Ok(Err(end));
  }
  // A one-commit head's message is what the push would have landed, with its trailers.
  let text = match commits_ahead(&ctx.worktree, tested_base).await?.as_slice() {
    [only] if !history::has_merge(&ctx.worktree, tested_base).await? => {
      Some((only.subject.clone(), only.body.clone()))
    }
    _ => None,
  };
  let mut tries = 1;
  let answer = loop {
    let merged = github_retry::retry_in_turn(
      "merging the pull request",
      async || remote.merge_pr(ctx, pr_url, lane.queued, &text).await,
      async || keep_turn_alive(lane, claim, &round.sha).await,
    )
    .await?;
    match merged {
      Err(end) => return Ok(Err(end)),
      Ok(PrMerge::Busy(_)) if tries < MERGE_TRIES => {
        if let Some(end) = keep_turn_alive(lane, claim, &round.sha).await? {
          return Ok(Err(end));
        }
        tokio::time::sleep(BUSY_PAUSE * tries).await;
        tries += 1;
      }
      Ok(PrMerge::Merged(sha)) => break Ok(sha),
      Ok(PrMerge::Busy(error) | PrMerge::Refused(error)) => break Err(error),
    }
  };
  let merge_sha = match answer {
    Ok(sha) => sha,
    Err(error) => {
      claim.release().await?;
      let record = LandingRecord {
        error: Some(error),
        ..stopped_record(lane, round, STATE_PR_MERGE_REQUIRED)
      };
      if !write_queued_record(&ctx.session_dir, lane.queued, &record)? {
        return Ok(Err(QueueEnd::Superseded));
      }
      return Ok(Err(QueueEnd::Record(Box::new(record))));
    }
  };
  // The base holds the merge, so a failed release must not keep the record from saying so; the command's end releases
  // again and reports a second failure.
  if let Err(error) = claim.release().await {
    eprintln!("the landing queue refs were not released after the merge: {error:#}");
  }
  let merged = format!("PR {pr_url} was merged into {published} as {merge_sha}");
  fetch_base(&ctx.worktree, &published).await.context(merged.clone())?;
  let target = review_text::review_landing_target(&ctx.base_branch);
  anyhow::ensure!(
    history::is_ancestor(&ctx.worktree, &merge_sha, &target).await?,
    "{target} does not contain merge commit {merge_sha} of {pr_url}"
  );
  let base_before =
    git::git_rev_parse(&ctx.worktree, &format!("{merge_sha}^1")).await.context(merged)?;
  round.sha = merge_sha;
  Ok(Ok(base_before))
}

#[tokio::test]
async fn a_retargeted_pr_is_refused_before_the_write() {
  let run = |args: Vec<String>| async move {
    assert!(!args.iter().any(|arg| arg == "PUT"));
    Ok(GhOutput {
      success: true,
      stdout: b"HTTP/2.0 200 OK\r\n\r\n{\"base\":{\"ref\":\"other\"}}".to_vec(),
      stderr: String::new(),
    })
  };
  let result = merge_once(&run, "owner/repo", 1, "main", "head", &None).await.unwrap();
  assert!(matches!(result, PrMerge::Refused(reason) if reason.contains("other")));
}

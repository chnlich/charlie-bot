//! The verdict of a commit's check that GitHub replaced before the check started.
//!
//! A push run is cancelled before any check starts when a newer push replaces it while it waits: by the run's own `place`
//! job in ci.yml, or by GitHub where a concurrency group that keeps one pending run takes a newer push, or a `queue: max`
//! group already holds 100 pending runs. A person may cancel a run as well. Such a run holds no verdict of its commit, so
//! the verdict of its check comes from the later commits of main (`settle`). The walk reads them oldest first and stops
//! at the first one that holds a push run of the check which no replacement cancelled: that run is the verdict, and the
//! walk waits on it while it has not concluded. A later commit with no push run of the check, such as one whose
//! workflow did not run for its paths, is passed over, so the walk never waits on it. The verdict run's commit contains
//! the replaced commit's changes, so its run tests them too. A failure in that run counts against that later commit,
//! whose own landing judges it.

use super::ci_gate::{self, Expectation, ObservedRun};
use super::history;
use super::shared::{LandRemote, TaskLanding, fetch_base, remote_main_tip};
use super::watch_clock::{self, WatchClock};
use crate::review_text;

/// The verdict of a commit's replaced checks, read now.
pub(super) enum Settle {
  /// Each replaced check's verdict run concluded.
  Settled(Vec<ObservedRun>),
  /// A replaced check has no concluded verdict run yet. `pending` names each such check and the commit whose run is
  /// still going.
  Waiting { pending: Vec<String> },
}

/// The verdict of `commit`'s replaced required checks, read from the commits of main after it. A commit with no
/// replaced check settles at once and reads nothing from main.
pub(super) async fn settle<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  commit: &str,
  expectation: &Expectation,
  runs: &[ObservedRun],
  clock: &mut WatchClock,
) -> anyhow::Result<Settle> {
  settle_checks(remote, ctx, commit, expectation, &expectation.replaced_on_main(runs), clock).await
}

/// The verdict of each of `checks`, the checks whose push run `commit` replaced, read from the commits of main after
/// it. A list of no checks settles at once and reads nothing from main.
async fn settle_checks<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  commit: &str,
  expectation: &Expectation,
  checks: &[String],
  clock: &mut WatchClock,
) -> anyhow::Result<Settle> {
  if checks.is_empty() {
    return Ok(Settle::Settled(Vec::new()));
  }
  let published = review_text::review_published_branch(&ctx.base_branch);
  fetch_base(&ctx.worktree, published).await?;
  let tip = remote_main_tip(&ctx.worktree, published).await?;
  let later =
    history::first_parent_commits_oldest(&ctx.worktree, &format!("{commit}..{tip}")).await?;
  let mut verdicts = Vec::new();
  let mut pending = Vec::new();
  for check in checks {
    match verdict_run(remote, ctx, &later, check, expectation, clock).await? {
      Verdict::Found(run) => verdicts.push(run),
      Verdict::Waiting { commit } => {
        pending.push(format!("{check} (push) replaced, and its run on {commit} is still going"));
      }
      Verdict::NoLater => {
        pending.push(format!("{check} (push) replaced, and no later commit of main has run it"))
      }
    }
  }
  if pending.is_empty() { Ok(Settle::Settled(verdicts)) } else { Ok(Settle::Waiting { pending }) }
}

/// One replaced check's verdict in the commits after its replaced commit.
enum Verdict {
  Found(ObservedRun),
  /// The first commit whose push run of the check was not replaced has no concluded run yet.
  Waiting {
    commit: String,
  },
  /// No commit after the replaced commit holds a push run of the check that was not replaced.
  NoLater,
}

/// The verdict of `check` in `later`, the commits after the replaced commit, oldest first: the newest push run of the
/// check on the first commit that holds a push run of it which was not replaced. A commit with no push run of the check
/// is passed over.
async fn verdict_run<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  later: &[String],
  check: &str,
  expectation: &Expectation,
  clock: &mut WatchClock,
) -> anyhow::Result<Verdict> {
  for commit in later {
    let runs = watch_clock::runs_of(remote.observed_runs(ctx, commit).await?, commit)?;
    clock
      .note(|url| async move { remote.run_jobs(ctx, &url).await }, expectation, commit, &runs)
      .await?;
    let Some(run) = ci_gate::newest_push(&runs, check) else {
      continue;
    };
    if ci_gate::replaced(run) {
      continue;
    }
    return Ok(if run.conclusion.is_some() {
      Verdict::Found(run.clone())
    } else {
      Verdict::Waiting { commit: commit.clone() }
    });
  }
  Ok(Verdict::NoLater)
}

/// The runs of a landing's commit with the verdict run of each replaced check added, so the record names the run that
/// verified each check. The replaced runs stay in the list; `Expectation::expects` and `with_checks` leave them out,
/// since they hold no verdict.
pub(super) fn with_verdict_runs(
  runs: &[ObservedRun],
  verdicts: &[ObservedRun],
) -> Vec<ObservedRun> {
  runs.iter().cloned().chain(verdicts.iter().cloned()).collect()
}

#[cfg(test)]
mod tests {
  use std::collections::HashMap;
  use std::path::Path;

  use super::*;
  use crate::land::failure_key::JobFailures;
  use crate::land::shared::ResolvedPrText;

  const CHECK: &str = "rust-test";

  /// A run of `name` on `event`, with the conclusion of its check and of its workflow run.
  fn run(
    name: &str,
    event: &str,
    id: i64,
    conclusion: Option<&str>,
    run_conclusion: Option<&str>,
  ) -> ObservedRun {
    ObservedRun {
      name: name.to_string(),
      conclusion: conclusion.map(str::to_string),
      url: None,
      completed_at: None,
      event: Some(event.to_string()),
      run_conclusion: run_conclusion.map(str::to_string),
      run_id: Some(id),
      jobs_url: None,
      queued: false,
      started_at: Some("2000-01-01T00:00:00Z".to_string()),
      id,
      rerun: false,
    }
  }

  /// A remote whose check runs are fixed per commit. A commit it lacks holds no run.
  struct Runs(HashMap<String, Vec<ObservedRun>>);

  impl LandRemote for Runs {
    async fn observed_runs(
      &self,
      _ctx: &TaskLanding,
      sha: &str,
    ) -> anyhow::Result<ci_gate::RunsRead> {
      Ok(ci_gate::RunsRead::Runs(self.0.get(sha).cloned().unwrap_or_default()))
    }

    async fn run_jobs(
      &self,
      _ctx: &TaskLanding,
      _jobs_url: &str,
    ) -> anyhow::Result<ci_gate::PagedRead> {
      unreachable!("the verdict walk reads no jobs")
    }

    async fn job_annotations(
      &self,
      _ctx: &TaskLanding,
      _run: &ObservedRun,
    ) -> anyhow::Result<ci_gate::PagedRead> {
      unreachable!("the verdict walk reads no annotation")
    }

    async fn rerun_job(&self, _ctx: &TaskLanding, _run: &ObservedRun) -> anyhow::Result<()> {
      unreachable!("the verdict walk reruns no job")
    }

    async fn failing_tests(
      &self,
      _ctx: &TaskLanding,
      _run: &ObservedRun,
    ) -> anyhow::Result<Option<JobFailures>> {
      unreachable!("the verdict walk reads no report")
    }

    async fn job_log(&self, _ctx: &TaskLanding, _run: &ObservedRun) -> anyhow::Result<String> {
      unreachable!("this wait reads no job log")
    }

    async fn failed_steps(
      &self,
      _ctx: &TaskLanding,
      _run: &ObservedRun,
    ) -> anyhow::Result<Vec<String>> {
      unreachable!("the verdict walk reads no step")
    }

    async fn close_task_prs(
      &self,
      _ctx: &TaskLanding,
      _published: &str,
      _sha: &str,
    ) -> anyhow::Result<()> {
      unreachable!("the verdict walk closes no PR")
    }

    async fn merge_pr(
      &self,
      _ctx: &TaskLanding,
      _pr_url: &str,
      _sha: &str,
      _text: &crate::land::shared::CommitText,
    ) -> anyhow::Result<crate::land::shared::PrMerge> {
      anyhow::bail!("this remote merges no pull request")
    }

    async fn ready_pr(&self, _ctx: &TaskLanding, _pr_url: &str) -> anyhow::Result<()> {
      unreachable!("the verdict walk marks no PR ready")
    }

    async fn pr_text(&self, _ctx: &TaskLanding, _pr_url: &str) -> anyhow::Result<ResolvedPrText> {
      unreachable!("the verdict walk reads no PR text")
    }
  }

  fn landing() -> TaskLanding {
    TaskLanding::for_pull_request(Path::new("."), "acme/widgets", "main")
  }

  fn expectation() -> Expectation {
    let workflow = ci_gate::WorkflowJobs {
      path: ".github/workflows/ci.yml".to_string(),
      events: vec!["push".to_string()],
      jobs: vec![CHECK.to_string()],
      needs: std::collections::BTreeMap::new(),
    };
    Expectation::of(&[CHECK.to_string()], &[workflow]).expect("the expectation")
  }

  /// A clock that started now, so the runs, which started before it, cost no jobs read.
  fn clock() -> WatchClock {
    let pushed_at = crate::land::shared::now_rfc3339();
    WatchClock::start(&pushed_at, std::time::Duration::from_millis(5), ci_gate::TIMEOUT_SECS)
      .expect("the clock")
  }

  fn later(commits: &[&str]) -> Vec<String> {
    commits.iter().map(|commit| commit.to_string()).collect()
  }

  #[tokio::test]
  async fn a_later_commit_with_no_run_of_the_check_is_passed_over() {
    // c1's workflow did not run for its paths, and c2's run was replaced by c3's push.
    let remote = Runs(HashMap::from([
      ("c1".to_string(), vec![run("lint", "push", 1, Some("success"), Some("success"))]),
      ("c2".to_string(), vec![run(CHECK, "push", 2, Some("cancelled"), Some("cancelled"))]),
      ("c3".to_string(), vec![run(CHECK, "push", 3, Some("success"), Some("success"))]),
    ]));
    let Verdict::Found(run) = verdict_run(
      &remote,
      &landing(),
      &later(&["c1", "c2", "c3"]),
      CHECK,
      &expectation(),
      &mut clock(),
    )
    .await
    .expect("the walk reads the runs") else {
      panic!("the verdict is the run of c3");
    };
    assert_eq!(run.run_id, Some(3));
  }

  #[tokio::test]
  async fn a_walk_waits_on_the_first_run_not_replaced_and_never_on_a_commit_without_one() {
    let remote = Runs(HashMap::from([
      ("c1".to_string(), vec![run("lint", "push", 1, Some("success"), Some("success"))]),
      ("c2".to_string(), vec![run(CHECK, "push", 2, None, None)]),
    ]));
    let Verdict::Waiting { commit, .. } =
      verdict_run(&remote, &landing(), &later(&["c1", "c2"]), CHECK, &expectation(), &mut clock())
        .await
        .expect("the walk reads the runs")
    else {
      panic!("the verdict waits on the run of c2");
    };
    assert_eq!(commit, "c2");
  }

  /// A replaced push run is no red of its commit, and it leaves the commit unconcluded, so the walk for main's newest
  /// concluded commit passes over it.
  #[test]
  fn a_replaced_push_run_is_not_red_and_leaves_its_commit_unconcluded() {
    let replaced = [run(CHECK, "push", 1, Some("cancelled"), Some("cancelled"))];
    assert!(expectation().red_on_main(&replaced).is_empty());
    assert!(!expectation().pending_on_main(&replaced).is_empty());
  }

  /// GitHub may end a job that still waited for its `needs` as `skipped` when its run is cancelled. That skip is no
  /// pass of the commit: the check reads as replaced.
  #[test]
  fn a_skipped_job_of_a_cancelled_push_run_is_replaced_and_not_green() {
    let skipped = [run(CHECK, "push", 1, Some("skipped"), Some("cancelled"))];
    assert_eq!(expectation().replaced_on_main(&skipped), [CHECK]);
    assert!(!expectation().pending_on_main(&skipped).is_empty());
  }

  /// A push run that waits for its turn in a concurrency group has no conclusion: it is pending, not replaced.
  #[test]
  fn a_queued_push_run_is_pending_and_not_replaced() {
    let waiting = [run(CHECK, "push", 1, None, None)];
    assert!(expectation().replaced_on_main(&waiting).is_empty());
    assert!(!expectation().pending_on_main(&waiting).is_empty());
  }
}

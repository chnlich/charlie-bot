//! The verdict of a commit's check that GitHub replaced before the check started.
//!
//! A push that arrives while an older push of the same workflow still waits for a runner replaces that older run: GitHub
//! cancels it before any job starts. A person may cancel a run as well. Such a run holds no verdict of its commit, so
//! the verdict of its check comes from the later commits of main (`settle`). The walk reads them oldest first and stops
//! at the first one that holds a push run of the check which no replacement cancelled: that run is the verdict, and the
//! walk waits on it while it has not concluded. A later commit with no push run of the check, such as one whose
//! workflow did not run for its paths, is passed over, so the walk never waits on it. The verdict run's commit contains
//! the replaced commit's changes, so its run tests them too. A failure in that run counts against that later commit,
//! whose own landing judges it; the replaced commit records `landed` with a note that names the run.
//!
//! A landing's reference is the newest commit before its group that no check replaced (`reference`). The walk over the
//! base's commits stops at the first commit whose checks still run, which the landing waits for, and at the first
//! commit that no check replaced. It passes over a replaced commit whose checks have settled, rather than reading that
//! commit's verdict run: the landing's own commit can be that run, and the landing's findings already judge it.

use super::ci_gate::{self, Expectation, ObservedRun};
use super::expectation::has_required_checks;
use super::history;
use super::record::LandingRecord;
use super::shared::{LandRemote, TaskLanding, fetch_base, remote_main_tip};
use super::watch_clock;
use crate::review_text;

/// How many first-parent commits before a landing's base `reference` reads for a commit that settled. A walk that finds
/// no such commit within this many fails the landing.
const REFERENCE_WALK: usize = 100;

/// The run that holds the verdict of a replaced check: the run of a later commit of main.
#[derive(Clone)]
pub(crate) struct Tester {
  pub(super) check: String,
  pub(super) commit: String,
  pub(super) run: ObservedRun,
}

/// The verdict of a commit's replaced checks, read now.
pub(super) enum Settle {
  /// Each replaced check's verdict run concluded.
  Settled(Vec<Tester>),
  /// A replaced check has no concluded verdict run yet. `pending` names each such check; `waiting_on` is the commit whose
  /// run is still going, with its runs, for the watch to note on its clock.
  Waiting { pending: Vec<String>, waiting_on: Option<(String, Vec<ObservedRun>)> },
}

/// The reference of a landing, read now.
pub(super) enum Reference {
  /// The newest commit before the group, whose runs are still going.
  Running { commit: String, runs: Vec<ObservedRun> },
  /// The newest commit before the group whose checks settled and that no check replaced, with its runs. `commit` is
  /// `None` when the walk reached a commit that holds no required list.
  Settled { commit: Option<String>, runs: Vec<ObservedRun> },
}

/// The verdict of `commit`'s replaced required checks, read from the commits of main after it. A commit with no
/// replaced check settles at once and reads nothing from main.
pub(super) async fn settle<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  commit: &str,
  expectation: &Expectation,
  runs: &[ObservedRun],
) -> anyhow::Result<Settle> {
  settle_checks(remote, ctx, commit, &expectation.replaced_on_main(runs)).await
}

/// The verdict of each of `checks`, the checks whose push run `commit` replaced, read from the commits of main after
/// it. A list of no checks settles at once and reads nothing from main.
pub(super) async fn settle_checks<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  commit: &str,
  checks: &[String],
) -> anyhow::Result<Settle> {
  if checks.is_empty() {
    return Ok(Settle::Settled(Vec::new()));
  }
  let published = review_text::review_published_branch(&ctx.base_branch);
  fetch_base(&ctx.worktree, published).await?;
  let tip = remote_main_tip(&ctx.worktree, published).await?;
  let later = history::first_parent_commits_oldest(&ctx.worktree, &format!("{commit}..{tip}")).await?;
  let mut testers = Vec::new();
  let mut pending = Vec::new();
  let mut waiting_on = None;
  for check in checks {
    match verdict_run(remote, ctx, &later, check).await? {
      Verdict::Found(tester) => testers.push(*tester),
      Verdict::Waiting { commit, runs } => {
        pending.push(format!("{check} (push) replaced, and its run on {commit} is still going"));
        waiting_on.get_or_insert((commit, runs));
      }
      Verdict::NoLater => pending.push(format!("{check} (push) replaced, and no later commit of main has run it")),
    }
  }
  if pending.is_empty() { Ok(Settle::Settled(testers)) } else { Ok(Settle::Waiting { pending, waiting_on }) }
}

/// One replaced check's verdict in the commits after its replaced commit.
enum Verdict {
  Found(Box<Tester>),
  /// The first commit whose push run of the check was not replaced has no concluded run yet.
  Waiting {
    commit: String,
    runs: Vec<ObservedRun>,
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
) -> anyhow::Result<Verdict> {
  for commit in later {
    let runs = watch_clock::runs_of(remote.observed_runs(ctx, commit).await?, commit)?;
    let Some(run) = ci_gate::newest_push(&runs, check) else {
      continue;
    };
    if ci_gate::replaced(run) {
      continue;
    }
    return Ok(if run.conclusion.is_some() {
      Verdict::Found(Box::new(Tester { check: check.to_string(), commit: commit.clone(), run: run.clone() }))
    } else {
      Verdict::Waiting { commit: commit.clone(), runs }
    });
  }
  Ok(Verdict::NoLater)
}

/// The reference of a landing whose base is `base`: the newest first-parent commit of `base` that no check replaced.
/// The walk returns `Running` at the first commit whose checks still run, replaced or not, and passes over a replaced
/// commit whose checks have settled. It returns `Settled` at the first commit that no check replaced, and `Settled`
/// with no commit when the walk reaches a commit that holds no required list.
pub(super) async fn reference<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  base: &str,
  expectation: &Expectation,
) -> anyhow::Result<Reference> {
  let commits = history::first_parent_commits(&ctx.worktree, base, REFERENCE_WALK).await?;
  for commit in &commits {
    if !has_required_checks(&ctx.worktree, commit).await? {
      return Ok(Reference::Settled { commit: None, runs: Vec::new() });
    }
    let runs = watch_clock::runs_of(remote.observed_runs(ctx, commit).await?, commit)?;
    if expectation.running(&runs) {
      return Ok(Reference::Running { commit: commit.clone(), runs });
    }
    if expectation.replaced_on_main(&runs).is_empty() {
      return Ok(Reference::Settled { commit: Some(commit.clone()), runs });
    }
  }
  anyhow::bail!(
    "none of the {REFERENCE_WALK} first-parent commits of {base} holds a settled check that no check replaced"
  )
}

/// The runs of a landing's commit with the verdict run of each replaced check added, so the record names the run that
/// verified each check. The replaced runs stay in the list; `Expectation::expects` and `with_checks` leave them out,
/// since they hold no verdict.
pub(super) fn with_testers_runs(runs: &[ObservedRun], testers: &[Tester]) -> Vec<ObservedRun> {
  runs.iter().cloned().chain(testers.iter().map(|tester| tester.run.clone())).collect()
}

/// The record `template` becomes with a note for each replaced check, which names the run that holds its verdict.
pub(super) fn with_notes(template: LandingRecord, testers: &[Tester]) -> LandingRecord {
  if testers.is_empty() {
    return template;
  }
  let notes: Vec<String> = testers
    .iter()
    .map(|tester| format!("{} was replaced on main; its verdict is the run of {}", tester.check, tester.commit))
    .collect();
  let error = match template.error {
    Some(error) => format!("{error}; {}", notes.join("; ")),
    None => notes.join("; "),
  };
  LandingRecord { error: Some(error), ..template }
}

#[cfg(test)]
mod tests {
  use std::collections::HashMap;
  use std::path::Path;

  use super::*;
  use crate::land::junit::JobFailures;
  use crate::land::shared::ResolvedPrText;

  const CHECK: &str = "rust-test";

  /// A run of `name` on `event`, with the conclusion of its check and of its workflow run.
  fn run(name: &str, event: &str, id: i64, conclusion: Option<&str>, run_conclusion: Option<&str>) -> ObservedRun {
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
      started_at: None,
      id,
      rerun: false,
    }
  }

  /// A remote whose check runs are fixed per commit. A commit it lacks holds no run.
  struct Runs(HashMap<String, Vec<ObservedRun>>);

  impl LandRemote for Runs {
    async fn observed_runs(&self, _ctx: &TaskLanding, sha: &str) -> anyhow::Result<ci_gate::RunsRead> {
      Ok(ci_gate::RunsRead::Runs(self.0.get(sha).cloned().unwrap_or_default()))
    }

    async fn run_jobs(&self, _ctx: &TaskLanding, _jobs_url: &str) -> anyhow::Result<ci_gate::PagedRead> {
      unreachable!("the verdict walk reads no jobs")
    }

    async fn rerun_job(&self, _ctx: &TaskLanding, _run: &ObservedRun) -> anyhow::Result<()> {
      unreachable!("the verdict walk reruns no job")
    }

    async fn failing_tests(&self, _ctx: &TaskLanding, _run: &ObservedRun) -> anyhow::Result<Option<JobFailures>> {
      unreachable!("the verdict walk reads no report")
    }

    async fn failed_steps(&self, _ctx: &TaskLanding, _run: &ObservedRun) -> anyhow::Result<Vec<String>> {
      unreachable!("the verdict walk reads no step")
    }

    async fn close_task_prs(&self, _ctx: &TaskLanding, _published: &str, _sha: &str) -> anyhow::Result<()> {
      unreachable!("the verdict walk closes no PR")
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
    let Verdict::Found(tester) =
      verdict_run(&remote, &landing(), &later(&["c1", "c2", "c3"]), CHECK).await.expect("the walk reads the runs")
    else {
      panic!("the verdict is the run of c3");
    };
    assert_eq!(tester.commit, "c3");
  }

  #[tokio::test]
  async fn a_walk_waits_on_the_first_run_not_replaced_and_never_on_a_commit_without_one() {
    let remote = Runs(HashMap::from([
      ("c1".to_string(), vec![run("lint", "push", 1, Some("success"), Some("success"))]),
      ("c2".to_string(), vec![run(CHECK, "push", 2, None, None)]),
    ]));
    let Verdict::Waiting { commit, .. } =
      verdict_run(&remote, &landing(), &later(&["c1", "c2"]), CHECK).await.expect("the walk reads the runs")
    else {
      panic!("the verdict waits on the run of c2");
    };
    assert_eq!(commit, "c2");
  }
}

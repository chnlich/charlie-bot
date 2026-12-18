//! A head in a repository that holds no required-checks list: the checks that GitHub reports for the head decide its
//! pull request's merge and its landing, each by its newest run, and main is not read before the write.

use super::newest_main::WATCH_LEFT_SECS;
use super::replaced_runs::replaced_push;
use super::*;
use crate::land::ci_gate::NO_CHECK_RUN;
use crate::land::reported_head::ReportedGate;

/// A task on a repository that holds no required-checks list: its landing context, its clone, the head sha and main's
/// tip.
fn unlisted_task(root: &Path) -> (TaskLanding, PathBuf, String, String) {
  let repo = gated_repo_listing(root, "main", None);
  let work = task_clone(root, "task");
  let ctx = venue(&work, "task", SESSION_A);
  let sha = head(&work);
  let base = head(&repo);
  (ctx, work, sha, base)
}

/// A check run of a pull_request workflow run that concluded `conclusion`, or is still going when it is `None`. Its id
/// orders it among the runs of its name.
fn workflow_run(name: &str, conclusion: Option<&str>, id: i64) -> ObservedRun {
  ObservedRun { run_conclusion: conclusion.map(str::to_string), id, ..synthetic_run(name, "pull_request", conclusion) }
}

/// A check run that no workflow run holds, as an app reports one. Its id orders it among the runs of its name.
fn app_run(name: &str, conclusion: Option<&str>, id: i64) -> ObservedRun {
  ObservedRun { event: None, run_id: None, jobs_url: None, id, ..synthetic_run(name, "push", conclusion) }
}

/// The watch of a head judged from now, with the synthetic cadence and a bound of ten minutes.
fn fresh_watch(since: &str) -> main_verdict::Watch<'_> {
  main_verdict::Watch { since, cadence: CADENCE, limit_secs: 600 }
}

/// A head whose every reported check passes merges; a skipped check and an app's check do not block it.
#[tokio::test]
#[ignore = "integration"]
async fn a_head_whose_reported_checks_all_pass_merges_in_a_repo_without_the_list() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (ctx, work, sha, _) = unlisted_task(root.path());
  let remote = QueueRemote::new(&work);
  remote.script(
    &sha,
    vec![vec![
      workflow_run("rust-test", Some("success"), 1),
      workflow_run("Lint", Some("skipped"), 1),
      app_run("Cursor Bugbot", Some("success"), 1),
    ]],
  );
  let since = now_rfc3339();
  let gate = head_gate::judge_pr_head(&remote, &ctx, &sha, fresh_watch(&since)).await.expect("the gate reads the head");
  assert!(matches!(gate, head_gate::PrHeadGate::Clear { repairs: false }), "every reported check passes");
}

/// An older failure of a check does not block its newer pass, for a workflow run's check and for an app's check alike.
#[tokio::test]
#[ignore = "integration"]
async fn an_older_failure_and_a_newer_pass_of_one_check_merge_in_a_repo_without_the_list() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (ctx, work, sha, _) = unlisted_task(root.path());
  let remote = QueueRemote::new(&work);
  remote.script(
    &sha,
    vec![vec![
      workflow_run("rust-test", Some("failure"), 1),
      workflow_run("rust-test", Some("success"), 2),
      app_run("Cursor Bugbot", Some("failure"), 1),
      app_run("Cursor Bugbot", Some("success"), 2),
    ]],
  );
  let since = now_rfc3339();
  let gate = head_gate::judge_pr_head(&remote, &ctx, &sha, fresh_watch(&since)).await.expect("the gate reads the head");
  assert!(matches!(gate, head_gate::PrHeadGate::Clear { repairs: false }), "the newest run of each check passed");
}

/// A newest run that failed refuses the head, names its check and run link, and never reads main: a failing main would
/// not clear it either.
#[tokio::test]
#[ignore = "integration"]
async fn a_newest_failure_refuses_the_head_and_names_its_check_without_reading_main() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (ctx, work, sha, base) = unlisted_task(root.path());
  let remote = QueueRemote::new(&work);
  let failing = workflow_run("rust-test", Some("failure"), 2);
  remote.script(&sha, vec![vec![workflow_run("rust-test", Some("success"), 1), failing.clone()]]);
  remote.script(&base, vec![vec![workflow_run("rust-test", Some("failure"), 1)]]);
  let since = now_rfc3339();
  let gate = head_gate::judge_pr_head(&remote, &ctx, &sha, fresh_watch(&since)).await.expect("the gate reads the head");
  let head_gate::PrHeadGate::Failed { named } = gate else { panic!("a newest failure refuses the head") };
  assert!(named.contains("rust-test"), "the result names the check: {named}");
  assert!(named.contains(&scoped_url(&sha, &failing)), "the result names the run link: {named}");
  assert_eq!(remote.reads_of(&base), 0, "main is not read");
}

/// A pending check waits until it finishes, and then its pass merges the head.
#[tokio::test]
#[ignore = "integration"]
async fn a_pending_check_waits_for_its_pass_in_a_repo_without_the_list() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (ctx, work, sha, _) = unlisted_task(root.path());
  let remote = QueueRemote::new(&work);
  remote.script(
    &sha,
    vec![
      vec![workflow_run("rust-test", None, 1), workflow_run("Lint", Some("success"), 1)],
      vec![workflow_run("rust-test", Some("success"), 1), workflow_run("Lint", Some("success"), 1)],
    ],
  );
  let since = now_rfc3339();
  let gate = head_gate::judge_pr_head(&remote, &ctx, &sha, fresh_watch(&since)).await.expect("the gate reads the head");
  assert!(matches!(gate, head_gate::PrHeadGate::Clear { repairs: false }), "the finished check passes");
  assert_eq!(remote.reads_of(&sha), 2, "the gate read the head again while its check was pending");
}

/// A head that GitHub reports no check for, past the start bound, is refused as unsettled and never counts as green.
#[tokio::test]
#[ignore = "integration"]
async fn a_head_with_no_reported_check_is_refused_in_a_repo_without_the_list() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (ctx, work, sha, _) = unlisted_task(root.path());
  let remote = QueueRemote::new(&work);
  remote.script(&sha, vec![Vec::new()]);
  // A push time long past the start bound: the head has had its time to start, and no check reported.
  let gate = head_gate::judge_pr_head(&remote, &ctx, &sha, fresh_watch(SYNTHETIC_STARTED))
    .await
    .expect("the gate reads the head");
  assert!(matches!(gate, head_gate::PrHeadGate::Unsettled { .. }), "a head with no reported check does not merge");
}

/// A failed read of the head's tree refuses the merge with an error that names the head, not as a missing list.
#[tokio::test]
#[ignore = "integration"]
async fn a_failed_git_read_of_the_head_refuses_the_merge_in_a_repo_without_the_list() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (ctx, work, _, _) = unlisted_task(root.path());
  let remote = QueueRemote::new(&work);
  let missing = "0".repeat(40);
  let since = now_rfc3339();
  match head_gate::judge_pr_head(&remote, &ctx, &missing, fresh_watch(&since)).await {
    Err(error) => assert!(format!("{error:#}").contains(&missing), "the error names the head: {error:#}"),
    Ok(_) => panic!("a head that cannot be read is not merged"),
  }
  assert_eq!(remote.reads_of(&missing), 0, "no check of an unread head is read");
}

/// A queued task on a repository that holds no required-checks list: the queue judges its head by the checks that GitHub
/// reports for it, as a pull request's merge does.
async fn queued_unlisted_task(root: &Path, session_id: &str) -> (PathBuf, PathBuf, String) {
  queued_task_in(gated_repo_listing(root, "main", None), root, session_id, |_| {}).await
}

/// A head whose reported checks all passed clears the land gate and the check before the write, and the observation
/// after the write lands it. Main is not read.
#[tokio::test]
#[ignore = "integration"]
async fn a_head_whose_reported_checks_pass_clears_the_land_gate_and_the_post_merge_check() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (ctx, work, sha, base) = unlisted_task(root.path());
  let remote = QueueRemote::new(&work);
  remote.script(
    &sha,
    vec![vec![workflow_run("rust-test", Some("success"), 1), app_run("Cursor Bugbot", Some("success"), 1)]],
  );
  let since = now_rfc3339();
  let gate = head_gate::await_gate(&remote, &ctx, &sha, fresh_watch(&since)).await.expect("the gate reads the head");
  assert!(matches!(gate, head_gate::Gate::Reported(ReportedGate::Clear { .. })), "every reported check passes");
  post_merge::check_before_write(&ctx, &sha, true).await.expect("no list is read before the write");
  let observed = post_merge::observe(&remote, &ctx, unobserved_write(&sha, &base), CADENCE)
    .await
    .expect("the observation reads the head");
  assert_eq!(observed.state, STATE_LANDED, "the observation after the write finds every reported check passed");
  assert_eq!(remote.reads_of(&base), 0, "main is not read");
}

/// A failed reported check refuses the land gate with its check and run link named, and the observation after a write
/// records `ci-failed` with that check as its failure.
#[tokio::test]
#[ignore = "integration"]
async fn a_failed_reported_check_refuses_the_land_gate_and_the_observation_names_it() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (ctx, work, sha, base) = unlisted_task(root.path());
  let remote = QueueRemote::new(&work);
  let failing = workflow_run("rust-test", Some("failure"), 2);
  remote.script(&sha, vec![vec![workflow_run("rust-test", Some("success"), 1), failing.clone()]]);
  let since = now_rfc3339();
  let gate = head_gate::await_gate(&remote, &ctx, &sha, fresh_watch(&since)).await.expect("the gate reads the head");
  let head_gate::Gate::Reported(ReportedGate::Failed { named, .. }) = gate else {
    panic!("a failed reported check refuses the head")
  };
  assert!(named.contains("rust-test"), "the refusal names the check: {named}");
  assert!(named.contains(&scoped_url(&sha, &failing)), "the refusal names the run link: {named}");
  let observed = post_merge::observe(&remote, &ctx, unobserved_write(&sha, &base), CADENCE)
    .await
    .expect("the observation reads the head");
  assert_eq!(observed.state, STATE_CI_FAILED, "the reported check failed after the write");
  let checks: Vec<String> =
    observed.new_failures.unwrap_or_default().into_iter().map(|failure| failure.check).collect();
  assert_eq!(checks, ["rust-test"], "the observation names the failed check");
}

/// A queued head in a repository without the list lands when every reported check passed.
#[tokio::test]
#[ignore = "integration"]
async fn a_queued_head_without_the_required_list_lands_on_its_reported_checks() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, _work, sha) = queued_unlisted_task(root.path(), SESSION_NO_LIST).await;
  let ctx = TaskLanding::load(&home, SESSION_NO_LIST, &test_config(&home)).await.expect("the task session loads");
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  remote.script(&sha, vec![vec![workflow_run("rust-test", Some("success"), 1)]]);
  let record = land_scripted(&home, &ctx, &sha, &remote).await;
  assert_eq!(record.state, STATE_LANDED, "every reported check passed, so the head lands");
}

/// A queued head in a repository without the list whose reported check failed is refused before it reaches main, and
/// the record names that check and its run link.
#[tokio::test]
#[ignore = "integration"]
async fn a_queued_head_without_the_required_list_is_refused_naming_its_failed_reported_check() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, _work, sha) = queued_unlisted_task(root.path(), SESSION_NO_LIST).await;
  let ctx = TaskLanding::load(&home, SESSION_NO_LIST, &test_config(&home)).await.expect("the task session loads");
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let failing = workflow_run("rust-test", Some("failure"), 2);
  remote.script(&sha, vec![vec![workflow_run("rust-test", Some("success"), 1), failing.clone()]]);
  let record = land_scripted(&home, &ctx, &sha, &remote).await;
  assert_eq!(record.state, STATE_CI_FAILED, "the newest run of the reported check failed");
  assert_eq!(record.pushed_at, None, "nothing reached main");
  let cause = record.error.unwrap_or_default();
  assert!(cause.contains("rust-test"), "the record names the check: {cause}");
  assert!(cause.contains(&scoped_url(&sha, &failing)), "the record names the run link: {cause}");
}

/// A push check run of `name` that concluded `conclusion`, or is still going when it is `None`, with its workflow run.
fn push_run(name: &str, conclusion: Option<&str>, id: i64) -> ObservedRun {
  ObservedRun { run_conclusion: conclusion.map(str::to_string), id, ..synthetic_run(name, "push", conclusion) }
}

/// The push run of `name` that GitHub replaced before any job started: no check run was created for it, so its row
/// takes the no-run id, and its workflow run was cancelled.
fn never_started_push(name: &str) -> ObservedRun {
  ObservedRun { id: NO_CHECK_RUN, ..replaced_push(name) }
}

/// A main commit whose push run of `rust-test` was replaced before it started takes its verdict from the first later
/// commit of main that ran the check green, in a repository without the list: the commit lands, and the record names
/// that commit and reads back as landed.
#[tokio::test]
#[ignore = "integration"]
async fn a_replaced_push_run_takes_the_verdict_of_a_later_green_commit_in_a_repo_without_the_list() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (ctx, _, sha, base) = unlisted_task(root.path());
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  remote.script(&sha, vec![vec![never_started_push("rust-test"), push_run("Lint", Some("success"), 1)]]);
  let later = advance_main(&outside).await;
  remote.script(&later, vec![vec![push_run("rust-test", Some("success"), 1)]]);
  let record = post_merge::observe(&remote, &ctx, unobserved_write(&sha, &base), CADENCE)
    .await
    .expect("the observation reads the head");
  assert_eq!(record.state, STATE_LANDED, "{:?}", record.error);
  assert!(record.error.as_deref().unwrap_or_default().contains(&later), "the record names the verdict run: {record:?}");
  let read = post_merge::record_verdict(&remote, &ctx, &record).await.expect("the landed record reads back");
  assert!(read.new.is_empty(), "the read back holds no failure");
}

/// A main commit whose push run of `rust-test` was replaced takes the verdict of the first later commit that ran the
/// check red. The commit still lands, with a note that names that later commit; the failure counts against that commit
/// alone.
#[tokio::test]
#[ignore = "integration"]
async fn a_replaced_push_run_whose_later_run_fails_fails_only_that_later_commit_without_the_list() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (ctx, _, sha, base) = unlisted_task(root.path());
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  remote.script(&sha, vec![vec![never_started_push("rust-test"), push_run("Lint", Some("success"), 1)]]);
  let red_commit = advance_main(&outside).await;
  let failing = ObservedRun { run_conclusion: Some("failure".to_string()), ..red("rust-test", "push") };
  remote.script(&red_commit, vec![vec![failing.clone()]]);
  let head_record = post_merge::observe(&remote, &ctx, unobserved_write(&sha, &base), CADENCE)
    .await
    .expect("the observation reads the head");
  assert_eq!(head_record.state, STATE_LANDED, "{:?}", head_record.error);
  assert!(head_record.new_failures.is_none(), "the replaced commit holds no failure: {head_record:?}");
  assert!(head_record.error.as_deref().unwrap_or_default().contains(&red_commit), "{head_record:?}");
  let red_record = post_merge::observe(&remote, &ctx, unobserved_write(&red_commit, &sha), CADENCE)
    .await
    .expect("the red commit observes");
  assert_eq!(red_record.state, STATE_CI_FAILED, "{red_record:?}");
  let checks: Vec<&str> =
    red_record.new_failures.as_deref().unwrap_or_default().iter().map(|f| f.check.as_str()).collect();
  assert_eq!(checks, ["rust-test"], "the red commit names its failed check");
  let read = post_merge::record_verdict(&remote, &ctx, &red_record).await.expect("the failed record reads back");
  assert_eq!(read.new.iter().map(|failure| failure.check.as_str()).collect::<Vec<_>>(), ["rust-test"]);
}

/// A replaced push run whose later commits never run its check waits within the watch's bound, and then ends as
/// `ci-timeout` naming the check.
#[tokio::test]
#[ignore = "integration"]
async fn a_replaced_push_run_with_no_later_run_inside_the_bound_times_out_in_a_repo_without_the_list() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (ctx, _, sha, base) = unlisted_task(root.path());
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  remote.script(&sha, vec![vec![never_started_push("rust-test"), push_run("Lint", Some("success"), 1)]]);
  let pushed_at = seconds_ago(TIMEOUT_SECS - WATCH_LEFT_SECS);
  let written = LandingRecord { pushed_at: Some(pushed_at), base_before: Some(base), ..queue_record(701, &sha) };
  let record = post_merge::observe(&remote, &ctx, written, CADENCE).await.expect("the observation reads the head");
  assert_eq!(record.state, STATE_CI_TIMEOUT, "{:?}", record.error);
  assert!(record.error.as_deref().unwrap_or_default().contains("rust-test"), "the timeout names the check: {record:?}");
}

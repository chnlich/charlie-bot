//! A pull request head in a repository that holds no required-checks list: the checks that GitHub reports for the head
//! decide its merge, each by its newest run, and main is not read.

use super::*;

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

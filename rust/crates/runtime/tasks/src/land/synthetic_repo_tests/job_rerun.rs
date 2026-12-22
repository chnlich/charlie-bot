//! The rerun that a head's gate makes of a job GitHub cancelled from outside, on the synthetic repository. A
//! cancelled job is rerun once when no failure of the head counts; a rerun cancelled again ends the head unsettled; a
//! counting failure ends the head with no rerun; and a rerun GitHub has not listed holds the head only to the bound.
//! A cancelled job that a required check `needs` — a shard or a split job — is rerun for its aggregate the same way:
//! GitHub reruns the aggregate's job with it, so the aggregate's cancelled or failed result is provisional until the
//! dependency's replacement run concludes. In a workflow run that concluded `cancelled`, a job is rerun only when its
//! annotations and those of every other cancelled job of the run show the time limit.

use super::*;

/// The session of the landing whose cancelled integration job is rerun and passes.
const SESSION_RERUN_LANDS: &str = "00000000-0000-4000-8000-000000000067";
/// The session of the gate whose cancelled integration job sits beside a counting failure.
const SESSION_RERUN_COUNTED: &str = "00000000-0000-4000-8000-000000000068";
/// The session of the landing whose cancelled split job is rerun and lands on the green replacement.
const SESSION_DEP_RERUN_LANDS: &str = "00000000-0000-4000-8000-000000000080";
/// The session of the gate whose cancelled matrix shard is rerun for `rust-integration`.
const SESSION_DEP_RERUN_SHARD: &str = "00000000-0000-4000-8000-000000000081";
/// The session of the gate whose cancelled split job sits beside its aggregate's failure.
const SESSION_DEP_RERUN_FAILED_AGGREGATE: &str = "00000000-0000-4000-8000-000000000082";
/// The session of the gate whose whole cancelled workflow run starts no recovery.
const SESSION_DEP_RUN_CANCELLED: &str = "00000000-0000-4000-8000-000000000083";
/// The session of the gate whose cancelled-again dependency rerun ends the head unsettled.
const SESSION_DEP_RERUN_AGAIN: &str = "00000000-0000-4000-8000-000000000084";
/// The session of the gate whose failed aggregate beside a verdict-less dependency is provisional, not a refusal.
const SESSION_DEP_PROVISIONAL_FAILURE: &str = "00000000-0000-4000-8000-000000000085";
/// The session of the gate whose failed dependency keeps the failure judgment and is not rerun.
const SESSION_DEP_FAILED: &str = "00000000-0000-4000-8000-000000000086";
/// The session of the landing whose cancelled job outside every dependency closure changes nothing.
const SESSION_DEP_OUTSIDE: &str = "00000000-0000-4000-8000-000000000087";
/// The session of the landing whose lone timed-out job, in a run concluded `cancelled`, is rerun.
const SESSION_TIME_LIMIT_LANDS: &str = "00000000-0000-4000-8000-000000000088";
/// The session of the gates whose cancelled workflow run holds no lone time limit.
const SESSION_WHOLE_CANCEL_SHAPES: &str = "00000000-0000-4000-8000-000000000089";

/// The annotation GitHub gives a job at its time limit.
const TIMED_OUT: &str = "The job has exceeded the maximum execution time of 1h0m0s";

/// A job of a pull_request workflow run that concluded `cancelled`.
fn in_cancelled_run(name: &str, conclusion: &str) -> ObservedRun {
  ObservedRun {
    run_conclusion: Some("cancelled".to_string()),
    ..synthetic_run(name, "pull_request", Some(conclusion))
  }
}

/// One job reaches its time limit beside a job that succeeds, and GitHub concludes the run `cancelled`: the timed-out
/// job is rerun once, the green sibling keeps its verdict, and the head lands on the green rerun.
#[tokio::test]
#[ignore = "integration"]
async fn a_job_at_its_time_limit_in_a_cancelled_run_is_rerun_once_and_the_head_lands() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, sha) = integration_task(root.path(), SESSION_TIME_LIMIT_LANDS).await;
  let ctx = TaskLanding::load(&home, SESSION_TIME_LIMIT_LANDS, &test_config(&home))
    .await
    .expect("the task session loads");
  let outside = task_clone(root.path(), "outside");
  let mut remote = QueueRemote::new(&outside);
  remote.annotations.insert("rust-integration".to_string(), vec![TIMED_OUT.to_string()]);
  let cancelled = in_cancelled_run("rust-integration", "cancelled");
  let sibling = in_cancelled_run("node-integration", "success");
  let mut listed =
    integration_runs(&[synthetic_run("node-integration", "pull_request", Some("success"))]);
  listed.retain(|run| {
    !(run.name == "rust-integration" && run.event.as_deref() == Some("pull_request"))
  });
  listed.extend([
    cancelled.clone(),
    ObservedRun { id: 2, ..synthetic_run("rust-integration", "pull_request", Some("success")) },
  ]);
  remote.script(&sha, vec![integration_runs(&[cancelled, sibling]), listed]);

  let record = land_scripted(&home, &ctx, &sha, &remote).await;

  assert_eq!(record.state, STATE_LANDED, "the rerun passes, so the head lands: {:?}", record.error);
  assert_eq!(
    *remote.reruns.lock().expect("the reruns lock"),
    ["rust-integration"],
    "the timed-out job is rerun once"
  );
  assert_eq!(main_tip(&outside).await, sha, "the head reached main");
}

/// A cancelled job as a check name and its annotation messages.
type Job = (&'static str, &'static [&'static str]);

/// The cancellations that rerun nothing, each with GitHub's annotations of its cancelled jobs: a newer request of the
/// concurrency group, a person's cancel (whose `needs` aggregate has no annotation), a run cancelled after one job
/// reached its limit, and annotations that are empty or cannot be read.
#[tokio::test]
#[ignore = "integration"]
async fn a_cancelled_run_without_a_lone_time_limit_reruns_nothing() {
  const NEWER: &str =
    "Canceling since a higher priority waiting request for Integration-pr-1 exists";
  const PERSON: &str = "The run was canceled by @someone.";
  let cases: [(&str, &[Job]); 5] = [
    ("concurrency", &[("rust-integration-shard (3)", &[NEWER, "The operation was canceled."])]),
    ("person", &[("rust-integration-shard (3)", &[PERSON]), ("rust-integration", &[])]),
    (
      "limit then cancel",
      &[("rust-integration-shard (1)", &[TIMED_OUT]), ("node-integration-support", &[PERSON])],
    ),
    ("no annotation", &[("rust-integration", &[])]),
    // This case registers no annotations below, so the read of its job fails.
    ("unreadable", &[("rust-integration", &[])]),
  ];
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, sha) = integration_task(root.path(), SESSION_WHOLE_CANCEL_SHAPES).await;
  let ctx = TaskLanding::load(&home, SESSION_WHOLE_CANCEL_SHAPES, &test_config(&home))
    .await
    .expect("the task session loads");
  let outside = task_clone(root.path(), "outside");

  for (case, jobs) in cases {
    let mut remote = QueueRemote::new(&outside);
    let mut required = Vec::new();
    let mut dependencies = Vec::new();
    for (name, messages) in jobs {
      if case != "unreadable" {
        remote
          .annotations
          .insert(name.to_string(), messages.iter().map(|message| message.to_string()).collect());
      }
      let run = in_cancelled_run(name, "cancelled");
      if ["rust-integration", "node-integration"].contains(name) {
        required.push(run)
      } else {
        dependencies.push(run)
      }
    }
    remote.script(&sha, vec![integration_with(&required, &dependencies)]);
    let since = now_rfc3339();
    let watch = main_verdict::Watch { since: &since, cadence: CADENCE, limit_secs: TIMEOUT_SECS };

    let gate =
      head_gate::await_head(&remote, &ctx, &sha, watch).await.expect("the gate reads the head");

    assert!(
      matches!(gate, head_gate::HeadGate::Unsettled { .. }),
      "{case}: the head holds no verdict"
    );
    assert!(remote.reruns.lock().expect("the reruns lock").is_empty(), "{case}: nothing is rerun");
    assert!(
      !remote.annotation_reads.lock().expect("the annotation reads lock").is_empty(),
      "{case}: read"
    );
  }
}

/// A job that reaches its limit again after its rerun is not rerun a second time.
#[tokio::test]
#[ignore = "integration"]
async fn a_job_at_its_time_limit_again_after_its_rerun_is_unsettled_without_a_second_rerun() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_home, ctx, sha, _base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let mut remote = QueueRemote::new(&outside);
  remote.annotations.insert("rust-test".to_string(), vec![TIMED_OUT.to_string()]);
  let first = in_cancelled_run("rust-test", "cancelled");
  let again = ObservedRun { id: 2, ..first.clone() };
  let mut listed = synthetic_runs(&[]);
  listed.retain(|run| !(run.name == "rust-test" && run.event.as_deref() == Some("pull_request")));
  listed.extend([first.clone(), again]);
  remote.script(&sha, vec![synthetic_runs(std::slice::from_ref(&first)), listed]);
  let since = now_rfc3339();
  let watch = main_verdict::Watch { since: &since, cadence: CADENCE, limit_secs: TIMEOUT_SECS };

  let gate =
    head_gate::await_head(&remote, &ctx, &sha, watch).await.expect("the gate reads the head");

  let head_gate::HeadGate::Unsettled { named, .. } = gate else {
    panic!("a job cancelled again holds no verdict");
  };
  assert!(
    named.contains("rust-test (pull_request) cancelled after its rerun"),
    "the result names the job: {named}"
  );
  assert_eq!(
    *remote.reruns.lock().expect("the reruns lock"),
    ["rust-test"],
    "rerun once, never twice"
  );
}

/// A cancelled integration job is rerun once, and the landing lands on the green rerun: the cancelled run holds no verdict,
/// so the gate reruns it, and the run that GitHub lists after the rerun is what the landing judges.
#[tokio::test]
#[ignore = "integration"]
async fn a_cancelled_integration_job_is_rerun_once_and_the_landing_lands_on_its_green_rerun() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, sha) = integration_task(root.path(), SESSION_RERUN_LANDS).await;
  let ctx = TaskLanding::load(&home, SESSION_RERUN_LANDS, &test_config(&home))
    .await
    .expect("the task session loads");
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let cancelled = synthetic_run("rust-integration", "pull_request", Some("cancelled"));
  // GitHub lists the cancelled run beside its rerun, which is the newest run of the check.
  let rerun =
    ObservedRun { id: 2, ..synthetic_run("rust-integration", "pull_request", Some("success")) };
  let mut listed = integration_runs(&[]);
  listed.retain(|run| {
    !(run.name == "rust-integration" && run.event.as_deref() == Some("pull_request"))
  });
  listed.extend([cancelled.clone(), rerun]);
  remote.script(&sha, vec![integration_runs(std::slice::from_ref(&cancelled)), listed]);

  let record = land_scripted(&home, &ctx, &sha, &remote).await;

  assert_eq!(record.state, STATE_LANDED, "the rerun passes, so the head lands");
  assert_eq!(
    *remote.reruns.lock().expect("the reruns lock"),
    ["rust-integration"],
    "the cancelled job is rerun once"
  );
  assert_eq!(main_tip(&outside).await, sha, "the head reached main");
}

/// A required job cancelled again after its rerun holds no verdict: the head is unsettled with no queue entry, nothing reaches
/// main, and the job is not rerun a second time.
#[tokio::test]
#[ignore = "integration"]
async fn a_required_job_cancelled_again_after_its_rerun_is_unsettled_with_no_queue_entry() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let first = synthetic_run("rust-test", "pull_request", Some("cancelled"));
  let again =
    ObservedRun { id: 2, ..synthetic_run("rust-test", "pull_request", Some("cancelled")) };
  let mut listed = synthetic_runs(&[]);
  listed.retain(|run| !(run.name == "rust-test" && run.event.as_deref() == Some("pull_request")));
  listed.extend([first.clone(), again]);
  remote.script(&sha, vec![synthetic_runs(std::slice::from_ref(&first)), listed]);

  let record = land_scripted(&home, &ctx, &sha, &remote).await;

  assert_eq!(record.state, STATE_CI_TIMEOUT, "the job cancelled again holds no verdict");
  let error = record.error.as_deref().unwrap_or_default();
  assert!(
    error.contains("rust-test (pull_request) cancelled after its rerun"),
    "the result names the job: {error}"
  );
  assert_eq!(
    *remote.reruns.lock().expect("the reruns lock"),
    ["rust-test"],
    "the job is rerun once"
  );
  assert_eq!(record.pushed_at, None, "nothing reached main");
  assert_eq!(main_tip(&outside).await, base, "main is unchanged");
  assert!(
    ctx.queue_site().read().await.expect("the queue reads").entries.is_empty(),
    "no queue entry is made"
  );
}

/// A cancelled integration job beside a failure that counts ends the head before any rerun: the result names the failure,
/// and no job is rerun. The cancelled job is not what the result names.
#[tokio::test]
#[ignore = "integration"]
async fn a_counting_failure_ends_the_head_without_rerunning_a_cancelled_job() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, sha) = integration_task(root.path(), SESSION_RERUN_COUNTED).await;
  let ctx = TaskLanding::load(&home, SESSION_RERUN_COUNTED, &test_config(&home))
    .await
    .expect("the task session loads");
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let cancelled = synthetic_run("rust-integration", "pull_request", Some("cancelled"));
  let failing = red("node-integration", "pull_request");
  remote.fails(&sha, &failing, &["x"]);
  remote.script(&sha, vec![integration_runs(&[cancelled, failing])]);
  let since = now_rfc3339();
  let watch = main_verdict::Watch { since: &since, cadence: CADENCE, limit_secs: TIMEOUT_SECS };

  let gate =
    head_gate::await_head(&remote, &ctx, &sha, watch).await.expect("the gate reads the head");

  let head_gate::HeadGate::Refused { new, .. } = gate else {
    panic!("a failure that counts refuses the head before any cancelled job is rerun");
  };
  let names: Vec<(String, Option<String>)> =
    new.into_iter().map(|failure| (failure.check, failure.test)).collect();
  assert_eq!(names, [named("node-integration", Some("x"))], "the counting failure is named");
  assert!(
    remote.reruns.lock().expect("the reruns lock").is_empty(),
    "no job is rerun past a counting failure"
  );
}

/// A rerun that GitHub has not listed holds the head while the bound lasts, and no longer: the result names the rerun's job,
/// and the wait ends at the bound with that job still pending.
#[tokio::test]
#[ignore = "integration"]
async fn a_rerun_github_has_not_listed_holds_the_head_only_to_the_bound() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_home, ctx, sha, _base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let cancelled = synthetic_run("rust-test", "pull_request", Some("cancelled"));
  remote.script(&sha, vec![synthetic_runs(std::slice::from_ref(&cancelled))]);
  let watch = main_verdict::Watch { since: LONG_AGO, cadence: CADENCE, limit_secs: 60 };

  let gate =
    head_gate::await_head(&remote, &ctx, &sha, watch).await.expect("the gate reads the head");

  let head_gate::HeadGate::Unsettled { named, .. } = gate else {
    panic!("a rerun that GitHub has not listed ends the wait at the bound");
  };
  assert!(
    named.contains("have not finished within 60 s: rust-test (pull_request)"),
    "the result names the rerun: {named}"
  );
  assert_eq!(
    *remote.reruns.lock().expect("the reruns lock"),
    ["rust-test"],
    "the job is rerun once"
  );
}

/// A cancelled split job is rerun once for its aggregate: the aggregate's cancelled result is provisional while the
/// dependency's rerun runs, and the head lands on the green replacement runs GitHub lists.
#[tokio::test]
#[ignore = "integration"]
async fn a_cancelled_split_job_is_rerun_once_and_the_head_lands_on_the_green_replacement() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, sha) = integration_task(root.path(), SESSION_DEP_RERUN_LANDS).await;
  let ctx = TaskLanding::load(&home, SESSION_DEP_RERUN_LANDS, &test_config(&home))
    .await
    .expect("the task session loads");
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  // The dependency and its aggregate are cancelled while the workflow run itself goes on. The first read reruns the
  // dependency; the next shows its rerun and the aggregate's replacement still running; the last shows both green.
  let dep_cancelled = synthetic_run("node-integration-support", "pull_request", Some("cancelled"));
  let agg_cancelled = synthetic_run("node-integration", "pull_request", Some("cancelled"));
  let first = integration_with(&[agg_cancelled], std::slice::from_ref(&dep_cancelled));
  let running = integration_with(
    &[ObservedRun { id: 2, ..synthetic_run("node-integration", "pull_request", None) }],
    &[
      dep_cancelled.clone(),
      ObservedRun { id: 2, ..synthetic_run("node-integration-support", "pull_request", None) },
    ],
  );
  let green = integration_with(
    &[ObservedRun { id: 2, ..synthetic_run("node-integration", "pull_request", Some("success")) }],
    &[
      dep_cancelled,
      ObservedRun {
        id: 2,
        ..synthetic_run("node-integration-support", "pull_request", Some("success"))
      },
    ],
  );
  remote.script(&sha, vec![first, running, green]);

  let record = land_scripted(&home, &ctx, &sha, &remote).await;

  assert_eq!(record.state, STATE_LANDED, "the replacement runs pass, so the head lands");
  assert_eq!(
    *remote.reruns.lock().expect("the reruns lock"),
    ["node-integration-support"],
    "the dependency is rerun once, not the aggregate"
  );
  assert_eq!(main_tip(&outside).await, sha, "the head reached main");
}

/// A cancelled matrix shard is rerun by its expanded name for `rust-integration`: the gate waits for the replacement
/// runs and clears the head on them.
#[tokio::test]
#[ignore = "integration"]
async fn a_cancelled_matrix_shard_is_rerun_by_name_and_the_gate_clears_on_the_replacement() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, sha) = integration_task(root.path(), SESSION_DEP_RERUN_SHARD).await;
  let ctx = TaskLanding::load(&home, SESSION_DEP_RERUN_SHARD, &test_config(&home))
    .await
    .expect("the task session loads");
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let shard = "rust-integration-shard (2)";
  let dep_cancelled = synthetic_run(shard, "pull_request", Some("cancelled"));
  let agg_cancelled = synthetic_run("rust-integration", "pull_request", Some("cancelled"));
  let first = integration_with(&[agg_cancelled], std::slice::from_ref(&dep_cancelled));
  let green = integration_with(
    &[ObservedRun { id: 2, ..synthetic_run("rust-integration", "pull_request", Some("success")) }],
    &[
      dep_cancelled,
      ObservedRun { id: 2, ..synthetic_run(shard, "pull_request", Some("success")) },
    ],
  );
  remote.script(&sha, vec![first, green]);
  let since = now_rfc3339();
  let watch = main_verdict::Watch { since: &since, cadence: CADENCE, limit_secs: TIMEOUT_SECS };

  let gate =
    head_gate::await_head(&remote, &ctx, &sha, watch).await.expect("the gate reads the head");

  assert!(matches!(gate, head_gate::HeadGate::Clear { .. }), "the replacement runs clear the head");
  assert_eq!(
    *remote.reruns.lock().expect("the reruns lock"),
    [shard],
    "the matrix shard is rerun once by name"
  );
}

/// The aggregate's failure beside a cancelled dependency is provisional: the gate reruns the dependency and clears
/// the head on the green replacement, never judging the pre-rerun failure.
#[tokio::test]
#[ignore = "integration"]
async fn a_failed_aggregate_beside_a_cancelled_dependency_is_provisional() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, sha) = integration_task(root.path(), SESSION_DEP_RERUN_FAILED_AGGREGATE).await;
  let ctx = TaskLanding::load(&home, SESSION_DEP_RERUN_FAILED_AGGREGATE, &test_config(&home))
    .await
    .expect("the task session loads");
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let dep_cancelled = synthetic_run("node-integration-selected", "pull_request", Some("cancelled"));
  let agg_failed = synthetic_run("node-integration", "pull_request", Some("failure"));
  let first = integration_with(&[agg_failed], std::slice::from_ref(&dep_cancelled));
  let green = integration_with(
    &[ObservedRun { id: 2, ..synthetic_run("node-integration", "pull_request", Some("success")) }],
    &[
      dep_cancelled,
      ObservedRun {
        id: 2,
        ..synthetic_run("node-integration-selected", "pull_request", Some("success"))
      },
    ],
  );
  remote.script(&sha, vec![first, green]);
  let since = now_rfc3339();
  let watch = main_verdict::Watch { since: &since, cadence: CADENCE, limit_secs: TIMEOUT_SECS };

  let gate =
    head_gate::await_head(&remote, &ctx, &sha, watch).await.expect("the gate reads the head");

  assert!(
    matches!(gate, head_gate::HeadGate::Clear { .. }),
    "the pre-rerun failure is never judged"
  );
  assert_eq!(*remote.reruns.lock().expect("the reruns lock"), ["node-integration-selected"]);
}

/// A workflow run GitHub cancelled as a whole starts no recovery: the gate reruns nothing and ends unsettled naming
/// the jobs that hold no verdict.
#[tokio::test]
#[ignore = "integration"]
async fn a_workflow_run_cancelled_as_a_whole_reruns_no_dependency() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, sha) = integration_task(root.path(), SESSION_DEP_RUN_CANCELLED).await;
  let ctx = TaskLanding::load(&home, SESSION_DEP_RUN_CANCELLED, &test_config(&home))
    .await
    .expect("the task session loads");
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let dep = ObservedRun {
    run_conclusion: Some("cancelled".to_string()),
    ..synthetic_run("node-integration-support", "pull_request", Some("cancelled"))
  };
  let agg = ObservedRun {
    run_conclusion: Some("cancelled".to_string()),
    ..synthetic_run("node-integration", "pull_request", Some("cancelled"))
  };
  remote.script(&sha, vec![integration_with(&[agg], &[dep])]);
  // Neither job's annotations can be read, so the run keeps its `cancelled` conclusion.
  let since = now_rfc3339();
  let watch = main_verdict::Watch { since: &since, cadence: CADENCE, limit_secs: TIMEOUT_SECS };

  let gate =
    head_gate::await_head(&remote, &ctx, &sha, watch).await.expect("the gate reads the head");

  let head_gate::HeadGate::Unsettled { named, .. } = gate else {
    panic!("a whole-run cancellation holds no verdict");
  };
  assert!(
    named.contains("ended with no verdict"),
    "the result names the verdict-less jobs: {named}"
  );
  assert!(named.contains("node-integration-support"), "the dependency is named: {named}");
  assert!(
    remote.reruns.lock().expect("the reruns lock").is_empty(),
    "no job of a cancelled run is rerun"
  );
}

/// A dependency whose rerun is cancelled again is not rerun a second time: the head ends unsettled with no verdict,
/// as the required-job rule does.
#[tokio::test]
#[ignore = "integration"]
async fn a_dependency_rerun_cancelled_again_ends_the_head_unsettled_without_a_second_rerun() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, sha) = integration_task(root.path(), SESSION_DEP_RERUN_AGAIN).await;
  let ctx = TaskLanding::load(&home, SESSION_DEP_RERUN_AGAIN, &test_config(&home))
    .await
    .expect("the task session loads");
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let dep_first = synthetic_run("node-integration-support", "pull_request", Some("cancelled"));
  let agg_first = synthetic_run("node-integration", "pull_request", Some("cancelled"));
  let first = integration_with(std::slice::from_ref(&agg_first), std::slice::from_ref(&dep_first));
  // The rerun is cancelled too: each job's newest run is its second cancelled run, marked as a rerun, and the
  // aggregate's cancelled result is provisional beside the dependency's verdict-less one.
  let dep_again = ObservedRun {
    id: 2,
    ..synthetic_run("node-integration-support", "pull_request", Some("cancelled"))
  };
  let agg_again =
    ObservedRun { id: 2, ..synthetic_run("node-integration", "pull_request", Some("cancelled")) };
  let again = integration_with(&[agg_again], &[dep_first, dep_again, agg_first]);
  remote.script(&sha, vec![first, again]);
  let since = now_rfc3339();
  let watch = main_verdict::Watch { since: &since, cadence: CADENCE, limit_secs: TIMEOUT_SECS };

  let gate =
    head_gate::await_head(&remote, &ctx, &sha, watch).await.expect("the gate reads the head");

  let head_gate::HeadGate::Unsettled { named, .. } = gate else {
    panic!("a dependency cancelled again holds no verdict");
  };
  assert!(
    named.contains("node-integration-support (pull_request) cancelled after its rerun"),
    "the result names the dependency's rerun: {named}"
  );
  assert_eq!(
    *remote.reruns.lock().expect("the reruns lock"),
    ["node-integration-support"],
    "rerun once, never twice"
  );
}

/// A failed aggregate beside a dependency whose rerun was cancelled again is provisional, not a refusal: the
/// dependency's verdict-less run makes the aggregate's result wait, so the head ends unsettled rather than refused.
#[tokio::test]
#[ignore = "integration"]
async fn a_failed_aggregate_beside_a_verdictless_dependency_is_provisional_not_a_refusal() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, sha) = integration_task(root.path(), SESSION_DEP_PROVISIONAL_FAILURE).await;
  let ctx = TaskLanding::load(&home, SESSION_DEP_PROVISIONAL_FAILURE, &test_config(&home))
    .await
    .expect("the task session loads");
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let dep_first = synthetic_run("rust-integration-shard (1)", "pull_request", Some("cancelled"));
  let agg_first = synthetic_run("rust-integration", "pull_request", Some("cancelled"));
  let first = integration_with(std::slice::from_ref(&agg_first), std::slice::from_ref(&dep_first));
  let dep_again = ObservedRun {
    id: 2,
    ..synthetic_run("rust-integration-shard (1)", "pull_request", Some("cancelled"))
  };
  let agg_failed =
    ObservedRun { id: 2, ..synthetic_run("rust-integration", "pull_request", Some("failure")) };
  let again = integration_with(&[agg_failed], &[dep_first, dep_again, agg_first]);
  remote.script(&sha, vec![first, again]);
  let since = now_rfc3339();
  let watch = main_verdict::Watch { since: &since, cadence: CADENCE, limit_secs: TIMEOUT_SECS };

  let gate =
    head_gate::await_head(&remote, &ctx, &sha, watch).await.expect("the gate reads the head");

  let head_gate::HeadGate::Unsettled { named, .. } = gate else {
    panic!(
      "a verdict-less dependency makes the aggregate's failure provisional, so the head is unsettled, not refused"
    );
  };
  assert!(named.contains("rust-integration-shard (1)"), "the dependency is named: {named}");
  assert_eq!(*remote.reruns.lock().expect("the reruns lock"), ["rust-integration-shard (1)"]);
}

/// A dependency that failed keeps the failure judgment: it is not a cancellation, so nothing is rerun and the
/// aggregate's failure refuses the head as before.
#[tokio::test]
#[ignore = "integration"]
async fn a_failed_dependency_is_not_rerun_and_its_aggregate_failure_refuses_the_head() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, sha) = integration_task(root.path(), SESSION_DEP_FAILED).await;
  let ctx = TaskLanding::load(&home, SESSION_DEP_FAILED, &test_config(&home))
    .await
    .expect("the task session loads");
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let dep_failed = synthetic_run("node-integration-support", "pull_request", Some("failure"));
  let agg_failed = synthetic_run("node-integration", "pull_request", Some("failure"));
  remote.fails(&sha, &agg_failed, &["node suite fails"]);
  remote.script(&sha, vec![integration_with(&[agg_failed], &[dep_failed])]);
  let since = now_rfc3339();
  let watch = main_verdict::Watch { since: &since, cadence: CADENCE, limit_secs: TIMEOUT_SECS };

  let gate =
    head_gate::await_head(&remote, &ctx, &sha, watch).await.expect("the gate reads the head");

  let head_gate::HeadGate::Refused { new, .. } = gate else {
    panic!("a failed dependency's aggregate failure is judged, not rerun");
  };
  let names: Vec<(String, Option<String>)> =
    new.into_iter().map(|failure| (failure.check, failure.test)).collect();
  assert_eq!(names, [named("node-integration", Some("node suite fails"))]);
  assert!(
    remote.reruns.lock().expect("the reruns lock").is_empty(),
    "a failed dependency is not rerun"
  );
}

/// A cancelled job outside every required check's dependency closure is invisible to the recovery: the head lands on
/// the green checks and nothing is rerun.
#[tokio::test]
#[ignore = "integration"]
async fn a_cancelled_job_outside_the_dependency_closure_is_not_rerun() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, sha) = integration_task(root.path(), SESSION_DEP_OUTSIDE).await;
  let ctx = TaskLanding::load(&home, SESSION_DEP_OUTSIDE, &test_config(&home))
    .await
    .expect("the task session loads");
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let outside_closure = synthetic_run("nightly-report", "pull_request", Some("cancelled"));
  remote.script(&sha, vec![integration_with(&[], &[outside_closure])]);

  let record = land_scripted(&home, &ctx, &sha, &remote).await;

  assert_eq!(record.state, STATE_LANDED, "a job no required check needs does not hold the head");
  assert!(
    remote.reruns.lock().expect("the reruns lock").is_empty(),
    "nothing outside the closure is rerun"
  );
  assert_eq!(main_tip(&outside).await, sha, "the head reached main");
}

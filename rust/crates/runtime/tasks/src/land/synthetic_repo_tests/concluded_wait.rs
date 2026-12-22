//! The wait for main's newest concluded commit, on the synthetic repository: a head with a failure waits while no commit of
//! main's walk has concluded, and is judged against the first one that has.

use super::*;

/// A head's failure waits while main's tip still runs, and is judged against the tip once its runs conclude: a failure the
/// tip lacks refuses the head, and the refusal names the commit that it was judged against.
#[tokio::test]
#[ignore = "integration"]
async fn a_failure_waits_while_main_runs_and_is_refused_once_its_tip_concludes() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_home, ctx, sha, _base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let tip = advance_main(&outside).await;
  let mut remote = QueueRemote::new(&outside);
  remote.ci_pending = true;
  let failing_head = red("rust-test", "pull_request");
  remote.fails(&sha, &failing_head, &["x"]);
  remote.script(&sha, vec![synthetic_runs(std::slice::from_ref(&failing_head))]);
  remote.script(&tip, vec![pending_runs(), pending_runs(), pending_runs(), synthetic_runs(&[])]);
  let since = now_rfc3339();
  let watch = main_verdict::Watch { since: &since, cadence: CADENCE, limit_secs: TIMEOUT_SECS };

  let gate =
    head_gate::await_head(&remote, &ctx, &sha, watch).await.expect("the gate reads the head");

  let head_gate::HeadGate::Refused { new, base, .. } = gate else {
    panic!("a failure the concluded tip lacks refuses the head once the tip concludes");
  };
  let names: Vec<(String, Option<String>)> =
    new.into_iter().map(|failure| (failure.check, failure.test)).collect();
  assert_eq!(names, [named("rust-test", Some("x"))], "the failure is judged new");
  assert_eq!(base, tip, "the failure is judged against the tip that concluded");
}

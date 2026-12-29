//! The improve round's OOM priority of dev/improve/remote-runner.sh: the scope's leader raises its own
//! oom_score_adj to 500 as the round starts, and every process the round runs inherits it — the agent and the
//! processes of a nested scope a round starts included — so a host-wide OOM kill ends the round before the
//! account's service managers.

use std::fs;

use super::*;

/// A raise that fails: the scope exits before it takes the round, and the message names the step.
#[test]
#[ignore = "integration"]
fn a_failed_oom_score_raise_keeps_the_round_from_starting() {
  let world = World::new();
  let launch_id = "20261221T090000Z-1-401";
  let run = run_in_scope_with(&world, launch_id, "claude", &[("FAKE_CHOOM", "fail".to_string())]);

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stderr.contains("cannot raise the round's oom_score_adj"), "{}", run.describe());
  let started = world.remote_home.join("improve/launch").join(launch_id).join("started");
  assert!(!started.exists(), "the round started: {}", run.describe());
}

/// The tests that an improve round's write boundary refuses (`rust/.config/nextest.toml`).
mod boundary_refused {
  use super::*;

  /// A process that the round's scope runs and a process in a nested `systemd-run --user --scope` that it starts
  /// both read oom_score_adj 500.
  #[test]
  #[ignore = "integration"]
  fn a_round_scope_runs_its_processes_at_oom_score_adj_500() {
    let world = World::new();
    let launch_id = "20261221T090000Z-1-400";
    let scores = world.sandbox.root().join("oom-scores.txt");
    let run = run_in_scope_with(
      &world,
      launch_id,
      "claude",
      &[("FAKE_OOM_SCORE_LOG", scores.display().to_string()), ("FAKE_CHOOM", "real".to_string())],
    );

    assert_eq!(run.code, 0, "{}", run.describe());
    let text =
      fs::read_to_string(&scores).expect("the stub improve-sandbox recorded no oom_score_adj");
    assert!(text.contains("self 500\n"), "the round's process is not at 500:\n{text}");
    assert!(text.contains("nested 500\n"), "the nested scope's process is not at 500:\n{text}");
  }
}

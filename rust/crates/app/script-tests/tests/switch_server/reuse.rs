//! The lasting check sessions of a release switch (scripts/switch/check-session.sh): a later switch reopens them, and
//! a check never passes on what an earlier switch left in one.

use std::fs;

use charliebot_shell_harness::Run;
use serde_json::{Value, json};

use super::actions::{BOUNDS, NODE_PASSES, real_actions};
use super::world::{EXPIRING_WAIT_S, PROBE_WAIT, World};

/// One switch's checks that open a session: the probe turn, the delegation check and the ready actions.
const ALL_CHECKS: &str = r#"probe_turn && delegation_check && prepare_actions_key \
  && VOICE_BACKEND=gemini && ready_actions"#;

/// The session creates the stand-in served, the delegated task's own session not among them.
fn creates(world: &World) -> usize {
  world.fake_server_bodies().iter().filter(|line| line.starts_with("create ")).count()
}

fn passing() -> Vec<(&'static str, Value)> {
  vec![
    ("run_state", json!("success")),
    ("voice_backend", json!("gemini")),
    ("cron_fire", json!("fires")),
    ("wake_fire", json!("fires")),
  ]
}

/// `checks` run with the real ready actions, short action bounds and a node stub that passes both page actions.
fn switch_checks(world: &World, checks: &str) -> Run {
  world.sandbox.stub("node", NODE_PASSES);
  let actions = real_actions();
  let mut env = BOUNDS.to_vec();
  env.push(("CHARLIEBOT_SWITCH_READY_ACTIONS", actions.as_str()));
  world.run_checks(checks, &env)
}

#[test]
#[ignore = "integration"]
fn test_a_second_switch_reopens_every_check_session_and_creates_none() {
  let world = World::new();
  let _server = world.start_fake_server(&passing());

  let first = switch_checks(&world, ALL_CHECKS);
  assert_eq!(first.code, 0, "{}", first.describe());
  let created = creates(&world);
  let second = switch_checks(&world, ALL_CHECKS);

  assert_eq!(second.code, 0, "{}", second.describe());
  assert_eq!(created, 6, "{:?}", world.fake_server_bodies());
  assert_eq!(creates(&world), created, "{}", second.describe());
}

#[test]
#[ignore = "integration"]
fn test_an_earlier_run_or_answer_does_not_pass_a_check_and_the_failed_session_is_left() {
  // The session holds the first switch's successful run and its answer. The second message gets no run of its own,
  // or a run that says nothing, and the check must fail on either.
  for later_input in ["starts_no_run", "ends_without_answer"] {
    let mut world = World::new();
    world.expire_wait(PROBE_WAIT);
    let mut behavior = passing();
    behavior.push(("later_input", json!(later_input)));
    let server = world.start_fake_server(&behavior);

    let first = world.run_checks("probe_turn", &[]);
    assert_eq!(first.code, 0, "{}", first.describe());
    let second = world.run_checks("probe_turn", &[]);
    assert_eq!(second.code, 1, "{later_input}: {}", second.describe());
    assert!(second.stdout.contains("probe: reopened"), "{}", second.describe());
    let third = world.run_checks("probe_turn", &[]);

    assert_eq!(third.code, 0, "{later_input} after {EXPIRING_WAIT_S}s: {}", third.describe());
    assert_eq!(creates(&world), 2, "{later_input}: {:?}", server.calls());
  }
}

#[test]
#[ignore = "integration"]
fn test_an_action_that_sees_only_an_earlier_run_fails_and_retries_in_a_new_session() {
  let world = World::new();
  let mut behavior = passing();
  behavior.push(("later_input", json!("starts_no_run")));
  let _server = world.start_fake_server(&behavior);
  for action in ["wake", "cron"] {
    let checks =
      format!("prepare_actions_key && CHECK_BACKEND=claude-opus && ready_actions --only {action}");
    let first = switch_checks(&world, &checks);
    assert_eq!(first.code, 0, "{}", first.describe());
    let before = creates(&world);

    let second = switch_checks(&world, &checks);

    assert_eq!(second.code, 0, "{}", second.describe());
    assert!(second.stdout.contains("failed on attempt 1"), "{action}: {}", second.describe());
    assert_eq!(creates(&world), before + 1, "{action}: {}", second.describe());
  }
}

#[test]
#[ignore = "integration"]
fn test_a_kept_session_that_is_missing_or_refused_is_replaced() {
  // A pointer to a session the server does not hold, then a server that refuses every reopen.
  let world = World::new();
  let dir = world.home.join("switch-check-sessions");
  fs::create_dir_all(&dir).expect("the pointer directory");
  fs::write(dir.join("probe"), "gone-session 1 claude-opus\n").expect("the pointer");
  let mut behavior = passing();
  behavior.push(("reopen", json!("refused")));
  let _server = world.start_fake_server(&behavior);

  for expected in 1..=2 {
    let run = world.run_checks("probe_turn", &[]);

    assert_eq!(run.code, 0, "{}", run.describe());
    assert!(run.stdout.contains("did not reopen"), "{}", run.describe());
    assert_eq!(creates(&world), expected, "{}", run.describe());
  }
}

#[test]
#[ignore = "integration"]
fn test_a_session_is_replaced_after_its_last_use() {
  // A kept session has 19 uses behind it, so this use is its last and it is not kept again.
  let world = World::new();
  let _server = world.start_fake_server(&passing());
  let first = world.run_checks("probe_turn", &[]);
  assert_eq!(first.code, 0, "{}", first.describe());
  let pointer = world.home.join("switch-check-sessions/probe");
  fs::write(&pointer, "probe-session 19 claude-opus\n").expect("the pointer");

  let last = world.run_checks("probe_turn", &[]);

  assert_eq!(last.code, 0, "{}", last.describe());
  assert!(last.stdout.contains("probe: reopened"), "{}", last.describe());
  assert!(!pointer.exists(), "{}", last.describe());
}

#[test]
#[ignore = "integration"]
fn test_a_check_that_fails_in_its_kept_session_is_judged_in_a_new_one() {
  for (check, label, session) in [
    ("probe_turn", "probe", "probe-session"),
    ("delegation_check", "delegation", "delegation-session"),
  ] {
    // The first use passes and keeps its session. The second fails in it, and the third is the new session's.
    for (refused, code) in [(json!([2]), 0), (json!([2, 3]), 1)] {
      let world = World::new();
      let mut behavior = passing();
      behavior.push(("refused_uses", refused));
      let _server = world.start_fake_server(&behavior);
      let checks = format!("run_check {check}");
      let first = world.run_checks(&checks, &[]);
      assert_eq!(first.code, 0, "{}", first.describe());

      let second = world.run_checks(&checks, &[]);

      // Exit 1 is what makes the switch switch back.
      assert_eq!(second.code, code, "{check}: {}", second.describe());
      let line = format!("{label}: failed in the kept session {session}; trying once in a new one");
      assert_eq!(second.stdout.matches(&line).count(), 1, "{}", second.describe());
      assert_eq!(creates(&world), 2, "{check}: {}", second.describe());
    }
  }
}

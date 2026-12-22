//! The improve host's load gate of dev/improve/remote-launch.sh: the round preflight reads the host's
//! five-minute load average after the host answers ssh, and at the fixed threshold of 10 the launch exits 10
//! before any round input is sent.

use super::*;

/// The assertion that the launch stopped at the preflight: the host saw its ssh answer and the capacity read, and
/// nothing after them — no payload, no runner, no agent, no scope.
pub(crate) fn assert_stopped_at_preflight(world: &World) {
  let calls = world.ssh_arguments();
  assert!(calls.contains("\ntrue\n"), "the preflight did not reach ssh:\n{calls}");
  assert!(calls.contains("/proc/loadavg"), "the load read did not reach the host:\n{calls}");
  assert!(calls.contains("/proc/meminfo"), "the memory read did not reach the host:\n{calls}");
  assert!(!calls.contains("improve/launch"), "a launch input reached the host:\n{calls}");
  assert!(!calls.contains("remote-runner.sh"), "the runner started:\n{calls}");
  assert!(world.launch_directory().is_none(), "the host holds a launch directory");
  assert!(!world.claude_ran(), "the refused round started claude");
  assert!(!world.scope_started(), "the refused round started a scope");
}

/// A host whose five-minute load average meets the gate: the launch exits 10, and its stderr names the host,
/// the measured load5, the fixed threshold and that the round was not started — a capacity skip a line session
/// can classify without reading the code.
#[test]
#[ignore = "integration"]
fn a_host_at_the_load_threshold_exits_10_and_sends_no_round_input() {
  let world = World::new();
  let mut env = world.env();
  env.insert("FAKE_REMOTE_LOADAVG".to_string(), "1.00 10.00 8.00 3/512 9876".to_string());
  let run = world.run(&env);
  assert_eq!(run.code, 10, "{}", run.describe());
  let text = stderr(&run);
  for needle in [REMOTE_HOST, "load5 10.00", "threshold 10", "not started", "capacity-skip"] {
    assert!(text.contains(needle), "the refusal does not name {needle}: {text}");
  }
  assert_stopped_at_preflight(&world);
}

/// A load average the launcher cannot parse fails the preflight with exit 3, as an unanswered ssh call does,
/// and no round input is sent.
#[test]
#[ignore = "integration"]
fn an_unparseable_load_average_exits_3_and_sends_no_round_input() {
  let world = World::new();
  let mut env = world.env();
  env.insert("FAKE_REMOTE_LOADAVG".to_string(), "the host is busy".to_string());
  let run = world.run(&env);
  assert_eq!(run.code, 3, "{}", run.describe());
  let text = stderr(&run);
  assert!(text.contains("failed at the preflight"), "the failure names no preflight: {text}");
  assert!(text.contains("the host is busy"), "the failure quotes no evidence: {text}");
  assert_stopped_at_preflight(&world);
}

/// The capacity read whose ssh call fails reports through the same preflight failure form and starts no round.
#[test]
#[ignore = "integration"]
fn a_failed_load_read_exits_3_and_sends_no_round_input() {
  let world = World::new();
  let mut env = world.env();
  env.insert("FAKE_REMOTE_CAPACITY_FAIL".to_string(), "1".to_string());
  let run = world.run(&env);
  assert_eq!(run.code, 3, "{}", run.describe());
  let text = stderr(&run);
  assert!(text.contains("failed at the preflight"), "the failure names no preflight: {text}");
  assert!(text.contains("Connection timed out"), "the failure quotes no ssh error: {text}");
  assert_stopped_at_preflight(&world);
}

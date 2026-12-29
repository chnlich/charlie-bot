//! The improve host's memory gate of dev/improve/remote-launch.sh: the round preflight reads the host's
//! MemAvailable from /proc/meminfo in the same ssh call as the load average, and below the fixed floor of
//! 25000 MiB the launch exits 10 before any round input is sent.

use super::*;

/// A host whose MemAvailable is below the floor: the launch exits 10, and its stderr names the host, the
/// measured MiB, the fixed floor and that the round was not started — the same capacity skip a line session
/// can classify without reading the code.
#[test]
#[ignore = "integration"]
fn a_host_below_the_memory_floor_exits_10_and_sends_no_round_input() {
  let world = World::new();
  let mut env = world.env();
  // 24999 MiB, one MiB under the 25000 MiB floor.
  env.insert("FAKE_REMOTE_MEMAVAILABLE".to_string(), "25598976".to_string());
  let run = world.run(&env);
  assert_eq!(run.code, 10, "{}", run.describe());
  let text = stderr(&run);
  for needle in
    [REMOTE_HOST, "MemAvailable 24999 MiB", "floor of 25000 MiB", "not started", "capacity-skip"]
  {
    assert!(text.contains(needle), "the refusal does not name {needle}: {text}");
  }
  load_gate::assert_stopped_at_preflight(&world);
}

/// A MemAvailable the launcher cannot parse fails the preflight with exit 3, as the load read does, and no
/// round input is sent.
#[test]
#[ignore = "integration"]
fn an_unparseable_mem_available_exits_3_and_sends_no_round_input() {
  let world = World::new();
  let mut env = world.env();
  env.insert("FAKE_REMOTE_MEMAVAILABLE".to_string(), "plenty".to_string());
  let run = world.run(&env);
  assert_eq!(run.code, 3, "{}", run.describe());
  let text = stderr(&run);
  assert!(text.contains("failed at the preflight"), "the failure names no preflight: {text}");
  assert!(text.contains("MemAvailable"), "the failure names no missing reading: {text}");
  load_gate::assert_stopped_at_preflight(&world);
}

/// Both gates refusing: one exit 10 names both measured values, and no round input is sent.
#[test]
#[ignore = "integration"]
fn both_gates_refusing_exits_10_naming_both_values() {
  let world = World::new();
  let mut env = world.env();
  env.insert("FAKE_REMOTE_LOADAVG".to_string(), "1.00 10.00 8.00 3/512 9876".to_string());
  env.insert("FAKE_REMOTE_MEMAVAILABLE".to_string(), "25598976".to_string());
  let run = world.run(&env);
  assert_eq!(run.code, 10, "{}", run.describe());
  let text = stderr(&run);
  for needle in ["load5 10.00", "MemAvailable 24999 MiB", "capacity-skip", "not started"] {
    assert!(text.contains(needle), "the refusal does not name {needle}: {text}");
  }
  load_gate::assert_stopped_at_preflight(&world);
}

/// The tests that an improve round's write boundary refuses (`rust/.config/nextest.toml`).
mod boundary_refused {
  use super::*;

  /// A host whose MemAvailable is exactly the floor: the gate refuses only below it, so the round starts.
  #[test]
  #[ignore = "integration"]
  fn a_host_at_the_memory_floor_starts_the_round() {
    let world = World::new();
    let mut env = world.env();
    env.insert("FAKE_REMOTE_MEMAVAILABLE".to_string(), "25600000".to_string());
    let run = world.run(&env);
    assert_eq!(run.code, 0, "{}", run.describe());
    assert!(world.claude_ran(), "the round at the floor started no agent:\n{}", run.describe());
    assert!(world.scope_started(), "the round at the floor started no scope");
  }

  /// A host whose MemAvailable is above the floor: the round starts.
  #[test]
  #[ignore = "integration"]
  fn a_host_above_the_memory_floor_starts_the_round() {
    let world = World::new();
    let mut env = world.env();
    env.insert("FAKE_REMOTE_MEMAVAILABLE".to_string(), "52428800".to_string());
    let run = world.run(&env);
    assert_eq!(run.code, 0, "{}", run.describe());
    assert!(world.claude_ran(), "the round above the floor started no agent:\n{}", run.describe());
  }
}

//! The switch's fact-checkpoint prewarm (`prewarm_checkpoints` in scripts/switch-server.sh): the target's
//! `switch-helper prewarm-checkpoints` runs before the old server stops, its counts are logged, and a failure or the
//! bound changes only the time the switch takes. Exit 3 reports a cut read group, which the switch reads again before
//! it stops anything. A target that lacks the verb is refused at preflight.

use std::path::Path;

use super::disk::follower_reads;
use super::world::{World, fake_charliebot, quote, replace_charliebot};
use super::{drain_line, logging_charliebot};

/// The bound of the prewarm, in seconds.
const PREWARM_WAIT: &str = "CHARLIEBOT_SWITCH_PREWARM_WAIT_S";

/// The target's `charliebot`: a real `switch-helper prewarm-checkpoints` call runs `body`, and every other call reaches
/// the stand-in. The preflight's probe passes a `*probe-home` path, which it answers at once with exit 0, so `body` runs
/// only for the switch's own call. `body` ends the call with its own exit code.
fn prewarm_band(release: &Path, body: &str) {
  let band = format!(
    "if [ \"$1\" = switch-helper ] && [ \"$2\" = prewarm-checkpoints ]; then\n  \
     case \"$3\" in *probe-home) exit 0 ;; esac\n{body}\nfi\nexec {} \"$@\"\n",
    fake_charliebot().display()
  );
  replace_charliebot(release, &band);
}

/// A prewarm whose pass number is `$pass`, with every pass counted, and `body` as its outcome.
fn counted_prewarm(world: &World, body: &str) {
  let passes = quote(&world.root().join("prewarm-passes"));
  prewarm_band(
    &world.releases.join(&world.rust_sha),
    &format!("  echo pass >> {passes}\n  pass=$(grep -c . {passes})\n{body}"),
  );
}

fn passes(world: &World) -> usize {
  std::fs::read_to_string(world.root().join("prewarm-passes")).expect("a pass ran").lines().count()
}

#[test]
#[ignore = "integration"]
fn test_preflight_refuses_a_target_helper_without_the_prewarm_verb() {
  let world = World::new();
  // The probe answers the refusal too: the target's helper lacks the verb for every call.
  replace_charliebot(
    &world.releases.join(&world.new_sha),
    &format!(
      "if [ \"$1\" = switch-helper ] && [ \"$2\" = prewarm-checkpoints ]; then\n  \
       echo 'unknown switch helper' >&2\n  exit 2\nfi\nexec {} \"$@\"\n",
      fake_charliebot().display()
    ),
  );
  let marker = world.root().join("helper-calls.log");
  replace_charliebot(&world.releases.join(&world.old_sha), &logging_charliebot(&marker));

  let run = world.stubbed_preflight(&format!("rust {}", world.rust_sha), "rust", &world.new_sha);

  assert_eq!(run.code, 2, "{}", world.report(&run));
  assert!(world.report(&run).contains("lacks the switch-helper reads"), "{}", world.report(&run));
  assert!(!marker.exists(), "the current release must not supply the helper");
}

#[test]
#[ignore = "integration"]
fn test_switch_logs_the_prewarm_counts_before_the_old_server_stops() {
  let mut world = World::new();
  world.seed_live_run("run-prewarm", Some("claude-opus"));
  world.record_outcome("run-prewarm", "success");
  let pid = world.live[0].id();
  counted_prewarm(&world, "  echo 'built 1 already built 0 skipped 0 failed 0'\n  exit 0");

  let run = world.switch_forward(pid, &drain_line("run-prewarm"), ":");

  assert_eq!(run.code, 0, "{}", world.report(&run));
  let log = world.report(&run);
  let prewarm = log
    .find("prewarm checkpoints: built 1 already built 0 skipped 0 failed 0")
    .unwrap_or_else(|| panic!("the prewarm's counts are not logged\n{log}"));
  let stop = log.find("stopping the old server, pid").expect("the old server stops");
  assert!(prewarm < stop, "the prewarm must run before the old server stops\n{log}");
  assert_eq!(passes(&world), 1, "{log}");
}

#[test]
#[ignore = "integration"]
fn test_switch_goes_on_when_the_prewarm_runs_past_its_bound() {
  let mut world = World::new();
  world.seed_live_run("run-bound", Some("claude-opus"));
  world.record_outcome("run-bound", "success");
  let pid = world.live[0].id();
  world.env.insert(PREWARM_WAIT.to_string(), "1".to_string());
  // `exec` makes the sleep the process `timeout` signals, so no orphan keeps the command's output open.
  prewarm_band(&world.releases.join(&world.rust_sha), "  exec sleep 60");

  let run = world.switch_forward(pid, &drain_line("run-bound"), ":");

  assert_eq!(run.code, 0, "{}", world.report(&run));
  let log = world.report(&run);
  assert!(log.contains("prewarm checkpoints: no finish within 1s; the switch goes on"), "{log}");
}

#[test]
#[ignore = "integration"]
fn test_switch_goes_on_when_the_prewarm_fails() {
  let mut world = World::new();
  world.seed_live_run("run-failed", Some("claude-opus"));
  world.record_outcome("run-failed", "success");
  let pid = world.live[0].id();
  counted_prewarm(&world, "  echo 'built 0 already built 0 skipped 0 failed 1' >&2\n  exit 1");

  let run = world.switch_forward(pid, &drain_line("run-failed"), ":");

  assert_eq!(run.code, 0, "{}", world.report(&run));
  let log = world.report(&run);
  assert!(
    log.contains(
      "prewarm checkpoints: exit 1, the switch goes on: built 0 already built 0 skipped 0 failed 1"
    ),
    "{log}"
  );
  assert_eq!(passes(&world), 1, "{log}");
}

#[test]
#[ignore = "integration"]
fn test_a_cut_prewarm_is_read_again_before_the_stop() {
  let mut world = World::new();
  world.seed_live_run("run-cut", Some("claude-opus"));
  world.record_outcome("run-cut", "success");
  let pid = world.live[0].id();
  counted_prewarm(
    &world,
    "  echo \"figures of pass $pass\"\n  [ \"$pass\" != 1 ] || exit 3\n  exit 0",
  );

  let run = world.switch_forward(pid, &drain_line("run-cut"), ":");

  assert_eq!(run.code, 0, "{}", world.report(&run));
  let log = world.report(&run);
  assert_eq!(passes(&world), 2, "{log}");
  let first = log.find("figures of pass 1").expect("the first pass's figures");
  let second = log.find("figures of pass 2").expect("the second pass's figures");
  let stop = log.find("old server stopped").expect("the old server stops");
  assert!(first < second && second < stop, "{log}");
}

/// A group that stays cut, and a repeated pass that runs into the bound, both refuse the switch.
#[test]
#[ignore = "integration"]
fn test_a_prewarm_still_cut_at_the_bound_refuses_the_stop() {
  let cases = [("600", "sleep 1\n  exit 3"), ("600", "exec sleep 50"), ("0", "sleep 4\n  exit 0")];
  for (limit, repeated) in cases {
    let mut world = World::new();
    world.env.insert(PREWARM_WAIT.to_string(), limit.to_string());
    world.seed_live_run("run-cold", Some("claude-opus"));
    let pid = world.live[0].id();
    counted_prewarm(&world, &format!("  [ \"$pass\" != 1 ] || exit 3\n  {repeated}"));
    world.disk_stub = "PREWARM_REPEAT_S=2\n".to_string();

    let run = world.switch_forward(pid, &drain_line("run-cold"), ":");

    assert_eq!(run.code, 1, "{}", world.report(&run));
    let log = world.report(&run);
    assert!(passes(&world) >= 2, "{log}");
    assert!(world.live[0].try_wait().unwrap().is_none(), "{log}");
    assert!(!log.contains("old server stopped"), "{log}");
    let switch_log = world.root().join("refused.log");
    std::fs::write(&switch_log, &run.stdout).expect("the refused switch's log");
    assert_eq!(follower_reads(&world, &switch_log), "the root disk stayed busy", "{log}");
  }
}

#[test]
#[ignore = "integration"]
fn test_a_repeat_that_hits_only_the_pass_timeout_goes_on() {
  let mut world = World::new();
  world.seed_live_run("run-short", Some("claude-opus"));
  world.record_outcome("run-short", "success");
  let pid = world.live[0].id();
  world.env.insert(PREWARM_WAIT.to_string(), "1".to_string());
  world.disk_stub = "PREWARM_REPEAT_S=5\n".to_string();
  counted_prewarm(&world, "  [ \"$pass\" != 1 ] || exit 3\n  exec sleep 10");

  let run = world.switch_forward(pid, &drain_line("run-short"), ":");

  assert_eq!(run.code, 0, "{}", world.report(&run));
  assert_eq!(passes(&world), 2);
}

#[test]
#[ignore = "integration"]
fn test_a_back_run_does_not_repeat_the_prewarm() {
  let mut world = World::new();
  world.seed_live_run("run-back", Some("claude-opus"));
  world.record_outcome("run-back", "success");
  let pid = world.live[0].id();
  world.env.insert("CHARLIEBOT_SWITCH_BACK_RUN".to_string(), "1".to_string());
  counted_prewarm(&world, "  exit 3");
  world.disk_stub = "disk_read_rate_mb() { echo 100; }\n".to_string();

  let run = world.switch_forward(pid, &drain_line("run-back"), ":");

  assert_eq!(run.code, 0, "{}", world.report(&run));
  assert_eq!(passes(&world), 1, "{}", world.report(&run));
}

/// A sampler whose every odd sample is busy, up to the sample `busy_until`: each busy sample makes one disk wait.
fn alternating_sampler(world: &World, busy_until: u32) -> String {
  let samples = quote(&world.root().join("disk-samples"));
  format!(
    "disk_read_rate_mb() {{\n  echo >> {samples}\n  local n=$(wc -l < {samples})\n  \
     if (( n % 2 && n <= {busy_until} )); then echo 100; else echo 3; fi\n}}\n"
  )
}

/// The wait is the last sample's, or the preflight gate's, which ends after the first pass as well.
#[test]
#[ignore = "integration"]
fn test_a_disk_wait_is_followed_by_one_more_pass_before_the_stop() {
  let cases = [(0, "", 1), (1, "", 2), (1, "start_background_checks\nwait_for_disk_gate\n", 2)];
  for (busy_until, gate, expected) in cases {
    let mut world = World::new();
    world.allow_slow_disk_waits();
    world.seed_live_run("run-wait", Some("claude-opus"));
    world.record_outcome("run-wait", "success");
    let pid = world.live[0].id();
    counted_prewarm(&world, "  echo \"figures of pass $pass\"\n  exit 0");
    world.disk_stub = alternating_sampler(&world, busy_until) + gate;

    let run = world.switch_forward(pid, &drain_line("run-wait"), ":");

    assert_eq!(run.code, 0, "{}", world.report(&run));
    let log = world.report(&run);
    assert_eq!(passes(&world), expected, "{log}");
    let last = log.find(&format!("figures of pass {expected}")).expect("the last pass's figures");
    assert!(last < log.find("old server stopped").expect("the old server stops"), "{log}");
  }
}

/// A disk that turns busy again after each extra pass ends at the waits' shared bound.
#[test]
#[ignore = "integration"]
fn test_busy_periods_after_every_extra_pass_refuse_at_the_bound() {
  let mut world = World::new();
  world.env.insert("CHARLIEBOT_SWITCH_DISK_WAIT_S".to_string(), "3".to_string());
  world.seed_live_run("run-busy", Some("claude-opus"));
  let pid = world.live[0].id();
  counted_prewarm(&world, "  exit 0");
  world.disk_stub = alternating_sampler(&world, u32::MAX);

  let run = world.switch_forward(pid, &drain_line("run-busy"), ":");

  assert_eq!(run.code, 1, "{}", world.report(&run));
  let log = world.report(&run);
  assert!(passes(&world) >= 3, "{log}");
  assert!(!log.contains("old server stopped"), "{log}");
  let switch_log = world.root().join("refused.log");
  std::fs::write(&switch_log, &run.stdout).expect("the refused switch's log");
  assert_eq!(follower_reads(&world, &switch_log), "the root disk stayed busy", "{log}");
}

//! The switch's fact-checkpoint prewarm (`prewarm_checkpoints` in scripts/switch-server.sh): the target's
//! `switch-helper prewarm-checkpoints` runs before the old server stops, its counts are logged, and a failure or the
//! bound changes only the time the switch takes. A target that lacks the verb is refused at preflight.

use super::world::{World, fake_charliebot, replace_charliebot};
use super::{drain_line, logging_charliebot};

/// The bound of the prewarm, in seconds.
const PREWARM_WAIT: &str = "CHARLIEBOT_SWITCH_PREWARM_WAIT_S";

/// The target's `charliebot`: a real `switch-helper prewarm-checkpoints` call runs `body`, and every other call reaches
/// the stand-in. The preflight's probe passes a `*probe-home` path, which it answers at once with exit 0, so `body` runs
/// only for the switch's own call. `body` ends the call with its own exit code.
fn prewarm_band(release: &std::path::Path, body: &str) {
  let band = format!(
    "if [ \"$1\" = switch-helper ] && [ \"$2\" = prewarm-checkpoints ]; then\n  \
     case \"$3\" in *probe-home) exit 0 ;; esac\n{body}\nfi\nexec {} \"$@\"\n",
    fake_charliebot().display()
  );
  replace_charliebot(release, &band);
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
  prewarm_band(
    &world.releases.join(&world.rust_sha),
    "  echo 'built 1 already built 0 skipped 0 failed 0'\n  exit 0",
  );

  let run = world.switch_forward(pid, &drain_line("run-prewarm"), ":");

  assert_eq!(run.code, 0, "{}", world.report(&run));
  let log = world.report(&run);
  let prewarm = log
    .find("prewarm checkpoints: built 1 already built 0 skipped 0 failed 0")
    .unwrap_or_else(|| panic!("the prewarm's counts are not logged\n{log}"));
  let stop = log.find("stopping the old server, pid").expect("the old server stops");
  assert!(prewarm < stop, "the prewarm must run before the old server stops\n{log}");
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
  prewarm_band(
    &world.releases.join(&world.rust_sha),
    "  echo 'built 0 already built 0 skipped 0 failed 1' >&2\n  exit 1",
  );

  let run = world.switch_forward(pid, &drain_line("run-failed"), ":");

  assert_eq!(run.code, 0, "{}", world.report(&run));
  let log = world.report(&run);
  assert!(
    log.contains(
      "prewarm checkpoints: exit 1, the switch goes on: built 0 already built 0 skipped 0 failed 1"
    ),
    "{log}"
  );
}

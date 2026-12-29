//! The tests that an improve round's write boundary refuses. The `improve-round` profile drops this module
//! (`rust/.config/nextest.toml`). A new test that the boundary refuses goes here.

use super::*;

#[test]
#[ignore = "integration"]
fn test_switch_back_restarts_the_old_release_when_the_new_server_exits_before_ready() {
  // The new server exits before it takes the port, so the switch back starts from an empty port: the previous
  // release's own switch runs that start.
  let world = World::new();
  let pane = world.start_pane();
  world.start_server(&pane);
  let new_sha = world.new_sha.clone();
  write_behavior(&world.releases.join(&new_sha), &[("reaches_ready", json!(false))]);

  let run = world.switch(&["rust", &new_sha]);

  let report = world.report(&run);
  assert_eq!(run.code, 2, "{report}");
  assert!(report.contains("switch back: the new server did not reach server_ready"), "{report}");
  assert!(
    report.contains(&format!("switched back: rust {} serves port {}", world.old_sha, world.port)),
    "{report}"
  );
  // The holder's socket ends with the failed switch.
  assert!(report.contains("a holder keeps port"), "{report}");
  assert!(!world.home.join("state/listener_handoff.sock").exists(), "{report}");
  world.assert_untouched();
}

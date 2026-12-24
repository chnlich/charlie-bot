//! The release follower (scripts/release-follow.sh), for real, against stub release and switch scripts, a stub gh and
//! stub server answers.

#[path = "../common/world.rs"]
#[allow(dead_code)] // The follower needs the git helpers, not the hash.
mod shared_world;
mod world;

use std::fs;
use std::thread;
use std::time::Duration;

use world::{World, until};

const PASSED: &str = "post-switch checks passed";
const BUDGET: (&str, &str) = ("CHARLIEBOT_RELEASE_FOLLOW_WAIT_S", "1");

#[ignore = "integration"]
#[test]
fn a_range_without_a_shipped_fix_starts_nothing() {
  let mut world = World::new();
  world.land_green("refactor(x): tidy", "rust/a.rs");
  world.land_green("fix(x): test only", "docs/a.md");
  let follower = world.start("f", &[]);
  follower.says("brings no fix, feat or perf");
  follower.terminate();
  assert_eq!(follower.end().0, 0);
  assert!(world.calls("release").is_empty());
}

#[ignore = "integration"]
#[test]
fn a_newer_red_commit_does_not_hide_an_older_green_one() {
  let mut world = World::new();
  let green = world.land_green("fix(x): one", "rust/a.rs");
  let red = world.land("fix(x): two", "rust/b.rs");
  world.checks(&red, "failure");
  let follower = world.start("f", &[]);
  follower.says(PASSED);
  follower.says("no commit newer than");
  follower.terminate();
  assert_eq!(follower.end().0, 0);
  // The target's own scripts take the commit and no override flag.
  assert_eq!(world.calls("release"), std::slice::from_ref(&green));
  assert_eq!(world.switches(), [format!("rust {green}")]);
  assert_eq!(world.calls("page"), ["/", "/?session=s1"]);
}

#[ignore = "integration"]
#[test]
fn a_landing_during_a_switch_is_taken_by_the_next_pass() {
  let mut world = World::new();
  let first = world.land_green("feat(x): one", "web/a.js");
  world.set("hold", "");
  let follower = world.start("f", &[]);
  until("the first switch", || world.switches().len() == 1);
  let second = world.land_green("perf(x): two", "prompts/a.md");
  fs::remove_file(world.state.join("hold")).expect("release the switch");
  until("the second switch", || world.switches().len() == 2);
  follower.terminate();
  assert_eq!(follower.end().0, 0);
  assert_eq!(world.switches(), [format!("rust {first}"), format!("rust {second}")]);
}

#[ignore = "integration"]
#[test]
fn two_fixes_inside_the_gap_give_one_switch() {
  let mut world = World::new();
  world.land_green("fix(x): one", "rust/a.rs");
  let follower = world.start("f", &["--min-gap", "60"]);
  follower.says(PASSED);
  world.land_green("fix(x): two", "rust/b.rs");
  follower.says("waiting: the min-gap");
  follower.terminate();
  assert_eq!(follower.end().0, 0);
  assert_eq!(world.switches().len(), 1);
}

#[ignore = "integration"]
#[test]
fn a_sigterm_during_a_switch_waits_for_it_and_starts_no_other() {
  let mut world = World::new();
  world.land_green("fix(x): one", "rust/a.rs");
  world.set("hold", "");
  let follower = world.start("f", &[]);
  until("the switch", || world.switches().len() == 1);
  world.land_green("fix(x): two", "rust/b.rs");
  follower.terminate();
  fs::remove_file(world.state.join("hold")).expect("release the switch");
  let (code, last) = follower.end();
  assert_eq!(code, 0, "{last}");
  assert!(last.contains("stopped by SIGTERM"), "{last}");
  assert_eq!(world.switches().len(), 1);
}

#[ignore = "integration"]
#[test]
fn a_second_follower_waits_for_the_first_and_switches_nothing_twice() {
  let mut world = World::new();
  world.land_green("fix(x): one", "rust/a.rs");
  world.set("hold", "");
  let first = world.start("first", &[]);
  until("the switch", || world.switches().len() == 1);
  let second = world.start("second", &[]);
  fs::remove_file(world.state.join("hold")).expect("release the switch");
  first.says(PASSED);
  assert!(second.output().is_empty(), "{}", second.output());
  first.terminate();
  assert_eq!(first.end().0, 0);
  second.says("no commit newer than");
  second.terminate();
  assert_eq!(second.end().0, 0);
  assert_eq!(world.switches().len(), 1);
}

/// One green fix with the stubs' control files and variables set: the follower's exit code, last line and switch count.
fn stops(controls: &[(&str, &str)], env: &[(&str, &str)]) -> (i32, String, usize) {
  let mut world = World::new();
  let target = world.land_green("fix(x): one", "rust/a.rs");
  for (name, text) in controls {
    world.set(name, text);
  }
  for (key, value) in env {
    world.env.insert((*key).to_string(), (*value).to_string());
  }
  let (code, last) = world.start("f", &[]).end();
  // The last line names the commit and the log, for a manager who has read nothing else.
  assert!(last.contains(&target) && last.contains("release-follow-"), "{last}");
  (code, last, world.switches().len())
}

#[ignore = "integration"]
#[test]
fn a_refused_release_or_switch_exits_3() {
  let (code, last, switches) = stops(&[("release_rc", "2")], &[]);
  assert_eq!((code, switches), (3, 0), "{last}");
  for rc in ["1", "2", "3"] {
    let (code, last, _) = stops(&[("switch_rc", rc)], &[]);
    assert_eq!(code, 3, "{last}");
  }
}

#[ignore = "integration"]
#[test]
fn a_failed_condition_on_the_new_version_exits_4() {
  let remote_error = "[info] diag phase=render_error forwarded_for=10.0.0.9\n";
  for control in [
    ("switch_rc", "4"),
    ("away", "20"),
    ("list_ms", "11000"),
    ("node_rc", "1"),
    ("server_lines", remote_error),
  ] {
    let (code, last, _) = stops(&[control], &[]);
    assert_eq!(code, 4, "{control:?}: {last}");
  }
}

#[ignore = "integration"]
#[test]
fn no_server_before_a_switch_exits_4_and_starts_none() {
  let (code, last, switches) = stops(&[("down", "")], &[]);
  assert_eq!((code, switches), (4, 0), "{last}");
}

#[ignore = "integration"]
#[test]
fn a_local_render_error_and_a_pending_judge_complete_the_switch() {
  let mut world = World::new();
  world.land_green("fix(x): one", "rust/a.rs");
  world.set("switch_rc", "8");
  world.set("server_lines", "[info] diag phase=render_error forwarded_for=-\n");
  let follower = world.start("f", &[]);
  follower.says("pending-judge.txt");
  follower.says(PASSED);
  follower.terminate();
  assert_eq!(follower.end().0, 0);
}

#[ignore = "integration"]
#[test]
fn a_wait_past_its_budget_exits_5() {
  // A refusal of the installed target's own scan, such as an improve loop it cannot take over.
  let (code, last, switches) = stops(&[("scan", "block\timprove loop runs\n")], &[BUDGET]);
  assert_eq!((code, switches), (5, 0), "{last}");
  let (code, last, _) = stops(&[], &[BUDGET, ("CHARLIEBOT_RELEASE_FOLLOW_LOAD_MAX", "0")]);
  assert_eq!(code, 5, "{last}");
}

#[ignore = "integration"]
#[test]
fn the_daily_window_holds_a_switch_without_counting() {
  let mut world = World::new();
  world.land_green("fix(x): one", "rust/a.rs");
  world.env.insert(BUDGET.0.to_string(), BUDGET.1.to_string());
  world.env.insert("CHARLIEBOT_RELEASE_FOLLOW_QUIET_END".to_string(), "2400".to_string());
  fs::write(world.logs.join("server-latest.log"), "x talk_relay_opened\n").expect("the log");
  let follower = world.start("f", &[]);
  follower.says("waits for the daily window");
  thread::sleep(Duration::from_secs(3));
  follower.terminate();
  assert_eq!(follower.end().0, 0);
  assert!(world.switches().is_empty());
}

#[ignore = "integration"]
#[test]
fn an_open_voice_conversation_holds_the_switch() {
  let mut world = World::new();
  world.land_green("fix(x): one", "rust/a.rs");
  let log = world.logs.join("server-latest.log");
  fs::write(&log, "x talk_relay_opened\n").expect("the log");
  let follower = world.start("f", &[]);
  follower.says("a live voice conversation is open");
  assert!(world.switches().is_empty());
  fs::write(&log, "x talk_relay_opened\nx talk_relay_closed\n").expect("the log");
  follower.says(PASSED);
  follower.terminate();
  assert_eq!(follower.end().0, 0);
}

#[ignore = "integration"]
#[test]
fn a_dry_run_names_the_target_and_installs_nothing() {
  let mut world = World::new();
  let target = world.land_green("fix(x): one", "rust/a.rs");
  let follower = world.start("f", &["--dry-run"]);
  follower.says(&target);
  assert_eq!(follower.end().0, 0);
  assert!(world.calls("release").is_empty());
  assert!(!world.releases.join(&target).exists());
}

#[ignore = "integration"]
#[test]
fn only_a_manager_turn_starts_it_and_its_releases_run_without_the_token() {
  // The payload is {"session_id":"s1","run_id":"r1"}.
  let token = "eyJzZXNzaW9uX2lkIjoiczEiLCJydW5faWQiOiJyMSJ9.signature";
  let mut world = World::new();
  world.land_green("fix(x): one", "rust/a.rs");
  world.env.insert("CHARLIEBOT_RUN_TOKEN".to_string(), token.to_string());
  world.set("run_kind", "work");
  let (code, last) = world.start("worker", &[]).end();
  assert_eq!(code, 2, "{last}");
  assert!(world.calls("release").is_empty());

  world.set("run_kind", "manager_turn");
  let follower = world.start("manager", &[]);
  follower.says(PASSED);
  follower.terminate();
  assert_eq!(follower.end().0, 0);
  assert_eq!(world.calls("token"), ["none"]);
}

#[ignore = "integration"]
#[test]
fn a_bad_argument_is_a_usage_error() {
  let world = World::new();
  let (code, last) = world.start("f", &["--min-gap", "soon"]).end();
  assert_eq!(code, 2, "{last}");
}

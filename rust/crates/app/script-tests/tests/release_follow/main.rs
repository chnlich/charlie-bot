//! The release follower (scripts/release-follow.sh), for real, against stub release and switch scripts, a stub gh and
//! stub server answers.

mod embedded;
#[path = "../common/world.rs"]
#[allow(dead_code)] // The follower needs the git helpers, not the hash.
mod shared_world;
mod world;

use std::fs;
use std::os::unix::fs::symlink;
use std::thread;
use std::time::{Duration, Instant};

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
  let next = world.land_green("fix(x): two", "rust/b.rs");
  follower.says("the min-gap");
  assert!(world.calls("release").contains(&next));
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
    ("switch_rc", "7"),
    ("away", "20"),
    ("list_ms", "11000"),
    ("list_failed", ""),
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
  let mut world = World::new();
  let target = world.land_green("fix(x): one", "rust/a.rs");
  let follower = world.start("f", &[]);
  // The server answers the start check and goes down while the target installs.
  follower.says(&format!("installing release {target}"));
  world.set("down", "");
  let (code, last) = follower.end();
  assert_eq!(code, 4, "{last}");
  assert!(last.contains(&target) && last.contains("release-follow-"), "{last}");
  assert!(world.switches().is_empty());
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
  let (code, last, switches) = stops(&[("locked", "")], &[BUDGET]);
  assert_eq!((code, switches), (5, 0), "{last}");
  assert!(last.contains("host release lock"), "{last}");
  let (code, last, _) = stops(&[], &[BUDGET, ("CHARLIEBOT_RELEASE_FOLLOW_LOAD_MAX", "0")]);
  assert_eq!(code, 5, "{last}");
}

#[ignore = "integration"]
#[test]
fn the_daily_window_counts_toward_the_wait() {
  let mut world = World::new();
  world.land_green("fix(x): one", "rust/a.rs");
  world.env.insert(BUDGET.0.to_string(), BUDGET.1.to_string());
  world.env.insert("CHARLIEBOT_RELEASE_FOLLOW_QUIET_END".to_string(), "2400".to_string());
  fs::write(world.logs.join("server-latest.log"), "x talk_relay_opened\n").expect("the log");
  let follower = world.start("f", &[]);
  let (code, last) = follower.end();
  assert_eq!(code, 5, "{last}");
  assert!(last.contains("daily window"), "{last}");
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
  let runtime = world.sandbox.root().join("runtime");
  let main = || shared_world::git(&world.env, &runtime, &["rev-parse", "origin/main"]);
  let before = main();
  let follower = world.start("f", &["--dry-run"]);
  follower.says(&target);
  assert_eq!(follower.end().0, 0);
  assert!(world.calls("release").is_empty());
  assert!(!world.releases.join(&target).exists());
  assert_eq!(main(), before);
}

#[ignore = "integration"]
#[test]
fn the_run_token_reaches_every_release_and_switch_for_the_programs_life() {
  // The payload is {"session_id":"s1","run_id":"r1"}.
  let token = "eyJzZXNzaW9uX2lkIjoiczEiLCJydW5faWQiOiJyMSJ9.signature";
  let mut world = World::new();
  world.land_green("fix(x): one", "rust/a.rs");
  world.env.insert("CHARLIEBOT_RUN_TOKEN".to_string(), token.to_string());
  world.set("run_kind", "work");
  let (code, last) = world.start("worker", &[]).end();
  assert_eq!(code, 3, "{last}");
  assert!(last.contains("refused"), "{last}");
  assert!(world.calls("release").is_empty());
  assert!(world.switches().is_empty());

  world.set("run_kind", "manager_turn");
  let follower = world.start("manager", &[]);
  until("the first switch", || world.switches().len() == 1);
  world.land_green("fix(x): two", "rust/b.rs");
  until("the second switch", || world.switches().len() == 2);
  follower.terminate();
  assert_eq!(follower.end().0, 0);
  // First and later passes alike: every release.sh and switch-server.sh the follower started saw the token it was
  // started with, and no switch followed the refusal.
  let tokens = world.calls("token");
  assert_eq!(tokens.len(), 4, "{tokens:?}");
  assert!(tokens.iter().all(|seen| seen == token), "{tokens:?}");
}

#[ignore = "integration"]
#[test]
fn a_read_failure_past_its_budget_exits_5_naming_the_read() {
  // git fetch origin keeps failing: the bare origin is gone.
  let mut world = World::new();
  world.land_green("fix(x): one", "rust/a.rs");
  world.env.insert(BUDGET.0.to_string(), BUDGET.1.to_string());
  fs::rename(&world.origin, world.origin.with_extension("gone")).expect("hide the origin");
  let (code, last) = world.start("fetch", &[]).end();
  assert_eq!(code, 5, "{last}");
  assert!(last.contains("git fetch"), "{last}");

  // gh keeps failing after the start reads.
  let mut world = World::new();
  world.land_green("fix(x): one", "rust/a.rs");
  world.env.insert(BUDGET.0.to_string(), BUDGET.1.to_string());
  world.set("gh_down", "");
  let (code, last) = world.start("gh", &[]).end();
  assert_eq!(code, 5, "{last}");
  assert!(last.contains("gh"), "{last}");
}

#[ignore = "integration"]
#[test]
fn a_live_release_off_main_exits_5_at_once() {
  let world = World::new();
  // A release whose commit is not on main: a sha no commit of the runtime clone has.
  let stray = "d".repeat(40);
  fs::create_dir(world.releases.join(&stray)).expect("the stray release");
  // The stray release still answers the start's helper reads; only its commit is off main.
  charliebot_shell_harness::copy_file(
    &world.state.join("helper"),
    &world.releases.join(&stray).join("charliebot"),
  );
  fs::remove_file(world.releases.join("current")).expect("the old link");
  symlink(world.releases.join(&stray), world.releases.join("current")).expect("the stray link");
  // The default wait budget is half an hour; an exit inside the test's own bound proves it did not wait.
  let (code, last) = world.start("f", &[]).end();
  assert_eq!(code, 5, "{last}");
  assert!(last.contains("not on main"), "{last}");
}

#[ignore = "integration"]
#[test]
fn a_short_read_failure_keeps_the_target_wait_count() {
  let mut world = World::new();
  world.land_green("fix(x): one", "rust/a.rs");
  fs::write(world.logs.join("server-latest.log"), "x talk_relay_opened\n").expect("the log");
  world.env.insert(BUDGET.0.to_string(), "5".to_string());
  let began = Instant::now();
  let follower = world.start("f", &[]);
  follower.says("a live voice conversation is open");
  // gh fails for a stretch shorter than the budget, then recovers: the target's wait count must not restart.
  world.set("gh_down", "");
  thread::sleep(Duration::from_millis(2500));
  let newer = world.land_green("fix(x): newer", "rust/b.rs");
  fs::remove_file(world.state.join("gh_down")).expect("restore gh");
  let (code, last) = follower.end();
  let elapsed = began.elapsed();
  assert!(last.contains(&newer), "{last}");
  assert_eq!(code, 5, "{last}");
  assert!(
    elapsed < Duration::from_millis(7200),
    "the wait restarted after the read failure: {elapsed:?}"
  );
}

#[ignore = "integration"]
#[test]
fn the_next_target_installs_during_the_render_window_but_waits_to_switch() {
  let mut world = World::new();
  world.env.insert("CHARLIEBOT_RELEASE_FOLLOW_RENDER_S".to_string(), "5".to_string());
  let first = world.land_green("fix(x): one", "rust/a.rs");
  let follower = world.start("f", &[]);
  until("the first switch", || world.switches().len() == 1);
  let second = world.land_green("feat(x): two", "rust/b.rs");
  // Inside the window the next target's release installs; only its switch waits for the window's end.
  until("the second install", || world.calls("release").contains(&second));
  assert_eq!(world.switches(), [format!("rust {first}")]);
  assert!(!follower.output().contains(PASSED), "{}", follower.output());
  follower.says(PASSED);
  until("the second switch", || world.switches().len() == 2);
  follower.terminate();
  assert_eq!(follower.end().0, 0);
  assert_eq!(world.switches(), [format!("rust {first}"), format!("rust {second}")]);
}

#[ignore = "integration"]
#[test]
fn a_commit_the_release_gate_would_refuse_is_passed_over() {
  let mut world = World::new();
  let older = world.land_green("fix(x): one", "rust/a.rs");
  let newer = world.land("fix(x): two", "rust/b.rs");
  world.checks(&newer, "success");
  // The newer commit's workflow runs are green, but a required check run on it is red: release.sh would refuse it.
  world.set_check_runs(&newer, Some("rust-test"));
  let follower = world.start("f", &[]);
  follower.says(PASSED);
  follower.says("no commit newer than");
  follower.terminate();
  assert_eq!(follower.end().0, 0);
  assert_eq!(world.calls("release"), [older.as_str()]);
  assert_eq!(world.switches(), [format!("rust {older}")]);
}

#[ignore = "integration"]
#[test]
fn a_commit_that_only_embeds_a_shipped_file_still_ships() {
  let mut world = World::new();
  let target = world.land_green("fix(x): sizes", "dev/window-sizes.json");
  let follower = world.start("f", &[]);
  follower.says(PASSED);
  follower.terminate();
  assert_eq!(follower.end().0, 0);
  assert_eq!(world.switches(), [format!("rust {target}")]);
}

/// The words of a `NAME=(...)` array literal in a shell script.
fn list_arg(script: &str, name: &str) -> Vec<String> {
  let open = script.find(&format!("{name}=(")).expect("the array") + name.len() + 2;
  let close = script[open..].find(')').expect("the array's end") + open;
  script[open..close].split_whitespace().map(String::from).collect()
}

#[ignore = "integration"]
#[test]
fn every_embedded_file_is_shipped() {
  let repo = charliebot_shell_harness::repo_root();
  let embedded = embedded::embedded_outside_rust(&repo);
  assert!(!embedded.is_empty(), "the embed scan found no file outside rust/");
  let follower_script =
    fs::read_to_string(repo.join("scripts/release-follow.sh")).expect("scripts/release-follow.sh");
  let release_script =
    fs::read_to_string(repo.join("scripts/release.sh")).expect("scripts/release.sh");
  let listed = list_arg(&follower_script, "EMBEDDED");
  let trees = list_arg(&release_script, "SERVED_TREES");
  let prompt_dirs = list_arg(&release_script, "SERVED_PROMPT_DIRS");
  let covered = |path: &str| {
    path.starts_with("scripts/systemd/")
      || trees.iter().any(|tree| path.starts_with(&format!("{tree}/")))
      || (prompt_dirs.iter().any(|dir| path.starts_with(&format!("{dir}/")))
        && path.ends_with(".md"))
      || listed.iter().any(|entry| entry == path)
  };
  let missing: Vec<&String> = embedded.iter().filter(|path| !covered(path)).collect();
  assert!(
    missing.is_empty(),
    "the release build embeds these files from outside rust/ and no shipped pathspec names them: {missing:?}"
  );
}

#[ignore = "integration"]
#[test]
fn a_server_down_at_start_exits_4_with_or_without_the_repo_root() {
  for with_root in [true, false] {
    let mut world = World::new();
    world.land_green("fix(x): one", "rust/a.rs");
    world.set("down", "");
    if !with_root {
      world.env.remove("CHARLIEBOT_REPO_ROOT");
    }
    let (code, last) = world.start("f", &[]).end();
    assert_eq!(code, 4, "with_root={with_root}: {last}");
    assert!(last.contains("at start"), "{last}");
    assert!(world.calls("release").is_empty());
    assert!(world.switches().is_empty());
  }
}

#[ignore = "integration"]
#[test]
fn an_uncaught_script_error_on_the_new_page_exits_4() {
  let mut world = World::new();
  let target = world.land_green("fix(x): one", "rust/a.rs");
  world.set("page_error", "");
  let (code, last) = world.start("f", &[]).end();
  assert_eq!(code, 4, "{last}");
  assert!(last.contains(&target), "{last}");
  assert_eq!(world.switches().len(), 1);
}

#[ignore = "integration"]
#[test]
fn a_bad_argument_is_a_usage_error() {
  let world = World::new();
  let (code, last) = world.start("f", &["--min-gap", "soon"]).end();
  assert_eq!(code, 2, "{last}");
}

#[ignore = "integration"]
#[test]
fn a_reduced_release_needs_an_install() {
  let mut world = World::new();
  let target = world.land_green("fix(x): one", "rust/a.rs");
  let dir = world.releases.join(&target);
  fs::create_dir(&dir).unwrap();
  fs::write(dir.join("sha256sums.txt"), "old").unwrap();
  let follower = world.start("f", &[]);
  follower.says(PASSED);
  follower.terminate();
  assert_eq!(follower.end().0, 0);
  assert_eq!(world.calls("release"), [target]);
}

#[ignore = "integration"]
#[test]
fn rollback_step_on_an_intermediate_commit_refuses_the_switch() {
  let mut world = World::new();
  let step = world.land("fix(x): records\n\nRollback-step: restore records", "rust/a.rs");
  world.land_green("fix(x): two", "rust/b.rs");
  let (code, last) = world.start("f", &[]).end();
  assert_eq!(code, 3, "{last}");
  assert!(last.contains(&step) && last.contains("restore records"), "{last}");
  assert!(world.switches().is_empty());
}

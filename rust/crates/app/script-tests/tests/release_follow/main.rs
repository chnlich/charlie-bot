//! The release follower (scripts/release-follow.sh), for real, against stub release and switch scripts, a stub gh and
//! stub server answers.

#[path = "../common/backup.rs"]
mod backup;
mod embedded;
#[path = "../common/world.rs"]
#[allow(dead_code)] // The follower needs the git helpers, not the hash.
mod shared_world;
#[path = "../common/sweep.rs"]
mod sweep;
mod world;

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use backup::FakeBackup;
use nix::errno::Errno;
use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify};
use sweep::FakeSweep;
use world::{World, until};

const PASSED: &str = "post-switch checks passed";
const BUDGET: (&str, &str) = ("CHARLIEBOT_RELEASE_FOLLOW_WAIT_S", "1");

/// The switch log of a switch that stopped a server, as far as the min-gap reads it.
const STOPPED: &str = "2026-01-01 00:00:00.000 switch: stopping the old server, pid 1\n";

/// The switch log of the open-call refusal.
const CALL_REFUSAL: &str = "\
2026-01-01 00:00:00.000 switch: preflight failed: a voice call is open
";

/// The switch log of the busy-disk refusal, with the line a caller's wrapper appends after the switch's last one.
const DISK_REFUSAL: &str = "\
2026-01-01 00:00:00.000 switch: preflight passed: rust a -> rust b
2026-01-01 00:15:00.000 switch: the root disk stayed busy for 900s; one more sample window names the heaviest readers
2026-01-01 00:15:10.000 switch: preflight failed: disk check failed before the stop
initiator: session s1 switch_rc=1
";

/// The switch log of the same refusal at the preflight's disk gate: it ends before `preflight passed`, with no stop.
const GATE_REFUSAL: &str = "\
2026-01-01 00:00:00.000 switch: waiting for the root disk: 100 MB/s read over 10s, above 40 MB/s; up to 900s
2026-01-01 00:15:00.000 switch: the root disk stayed busy for 900s; one more sample window names the heaviest readers
2026-01-01 00:15:10.000 switch: preflight failed: the root disk read stayed above 40 MB/s within 900s; the heaviest readers are the lines above
initiator: session s1 switch_rc=1
";

/// The `switch_*.log` name timestamp `secs_ago` back, as gap_remaining parses it.
fn switch_stamp(secs_ago: i64) -> String {
  let epoch =
    SystemTime::now().duration_since(UNIX_EPOCH).expect("the clock").as_secs() as i64 - secs_ago;
  let out = Command::new("date")
    .args(["-d", &format!("@{epoch}"), "+%Y%m%d_%H%M%S"])
    .output()
    .expect("date");
  String::from_utf8(out.stdout).expect("date").trim().to_string()
}

/// An improve loop's state and active lock under the world's CHARLIEBOT_HOME.
fn loop_state(world: &World, sid: &str, lid: &str, status: &str, pid: i64) {
  let home = PathBuf::from(world.env.get("CHARLIEBOT_HOME").expect("the home"));
  let loops = home.join("sessions").join(sid).join("loops");
  fs::create_dir_all(loops.join(lid)).expect("the loop directory");
  fs::write(
    loops.join(lid).join("state.json"),
    format!("{{\"loop_id\":1,\"status\":\"{status}\",\"server_pid\":{pid}}}"),
  )
  .expect("the loop state");
  fs::write(loops.join("active.lock"), format!("{lid}\n")).expect("the active lock");
}

#[ignore = "integration"]
#[test]
fn only_a_change_of_a_shipped_file_starts_a_switch() {
  let cases = [
    ("revert(x): back", "rust/a.rs", true),
    ("Revert \"fix(x): one\"", "rust/a.rs", true),
    ("docs(prompts): rule", "prompts/a.md", true),
    ("refactor(x): tidy", "rust/a.rs", true),
    ("style(x): tidy", "rust/a.rs", true),
    ("chore(x): tidy", "rust/a.rs", true),
    ("fix(x): production", "rust/src/commit_tests.rs", true),
    ("test(x): cover", "rust/crates/a/tests/support/mod.rs", false),
    ("test(x): cover", "rust/crates/a/src/b/tests.rs", false),
    ("test(x): stub", "rust/crates/app/script-tests/src/bin/fake.rs", false),
    ("test(x): cover", "dev/a.test.mjs", false),
    ("docs(x): notes", "docs/a.md", false),
    ("ci(x): jobs", ".github/workflows/ci.yml", false),
    ("fix(x): not shipped", "docs/a.md", false),
  ];
  let mut wrong = Vec::new();
  for (subject, path, starts) in cases {
    let mut world = World::new();
    let commit = world.land_green(subject, path);
    let follower = world.start("f", &["--dry-run"]);
    let said =
      if starts { format!("target: {commit}") } else { "changes no shipped file".to_string() };
    let output = follower.output_at_end();
    if !output.contains(&said) {
      wrong.push(format!("{subject} ({path}):\n{output}"));
    }
  }
  assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[ignore = "integration"]
#[test]
fn a_green_commit_survives_more_than_a_page_of_newer_runs() {
  let mut world = World::new();
  let green = world.land_green("fix(x): one", "rust/a.rs");
  // Newer successful runs of an excluded commit push the target onto the second page; red ones fill no page.
  let excluded = world.land("fix(x): two", "rust/b.rs");
  for conclusion in ["success", "failure"] {
    for _ in 0..101 {
      world.checks(&excluded, conclusion);
    }
  }
  let follower = world.start("f", &["--exclude-from", &excluded]);
  follower.says(PASSED);
  follower.terminate();
  assert_eq!(follower.end().0, 0);
  assert_eq!(world.calls("release"), [green]);
}

#[ignore = "integration"]
#[test]
fn a_cancelled_run_preserves_a_build_on_the_second_jobs_page() {
  let mut world = World::new();
  world.env.remove("CHARLIEBOT_RELEASE_FOLLOW_POLL_S");
  let green = world.land_green("fix(x): one", "rust/a.rs");
  world.checks(&green, "cancelled");
  let newer = world.land_green("fix(x): two", "rust/b.rs");
  world.checks(&newer, "failure");
  world.set("jobs_first", &"test\tsuccess\n".repeat(100));
  let follower = world.start("f", &[]);
  follower.says(PASSED);
  follower.terminate();
  assert_eq!(follower.end().0, 0);
  assert_eq!(world.calls("release"), [green]);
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
  assert!(!world.calls("release").contains(&next));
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
fn a_sigterm_to_both_follower_processes_waits_for_the_switch() {
  let mut world = World::new();
  world.land_green("fix(x): one", "rust/a.rs");
  world.set("hold", "");
  let follower = world.start("f", &[]);
  until("the switch", || world.switches().len() == 1);
  // As `pkill -f release-follow.sh` does: the worker gets the signal too.
  follower.terminate_both();
  thread::sleep(Duration::from_secs(1));
  fs::remove_file(world.state.join("hold")).expect("release the switch");
  let (code, last) = follower.end();
  assert_eq!(code, 0, "{last}");
  assert!(last.contains("stopped by SIGTERM"), "{last}");
}

#[ignore = "integration"]
#[test]
fn a_killed_follower_starts_no_release_or_switch() {
  let mut world = World::new();
  world.land_green("fix(x): one", "rust/a.rs");
  // Holds the pass in its server check, past the loop's own stop check.
  world.set("version_delay_active", "3");
  let mut follower = world.start("f", &[]);
  until("the server check", || world.state.join("version_reading").exists());
  // As a cancelled trigger does to the first process.
  follower.kill();
  follower.says("stopped by SIGTERM");
  assert!(world.calls("release").is_empty());
  assert!(world.switches().is_empty());
}

#[ignore = "integration"]
#[test]
fn a_second_follower_waits_for_the_first_and_switches_nothing_twice() {
  let mut world = World::new();
  world.land_green("fix(x): one", "rust/a.rs");
  world.set("hold", "");
  let first = world.start("first", &[]);
  until("the switch", || world.switches().len() == 1);
  world.env.insert("CHARLIEBOT_RELEASE_FOLLOW_POLL_S".into(), "0".into());
  let second = world.start("second", &[]);
  fs::remove_file(world.state.join("hold")).expect("release the switch");
  first.says(PASSED);
  second.says("release-follow.lock");
  assert!(!second.output().contains("installing"), "{}", second.output());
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
  if controls.contains(&("switch_rc", "2")) {
    let previous = std::fs::read_link(world.releases.join("current")).expect("restored release");
    assert!(last.contains(previous.file_name().unwrap().to_str().unwrap()), "{last}");
  }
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
  for control in
    [("switch_rc", "4"), ("away", "40"), ("list_ms", "21000"), ("server_lines", remote_error)]
  {
    let (code, last, _) = stops(&[control], &[]);
    assert_eq!(code, 4, "{control:?}: {last}");
  }
}

#[ignore = "integration"]
#[test]
fn a_first_list_line_of_304_passes_and_of_500_stops() {
  let mut world = World::new();
  world.land_green("fix(x): one", "rust/a.rs");
  world.set("first_list_status", "304");
  let follower = world.start("f", &[]);
  follower.says(PASSED);
  follower.terminate();
  assert_eq!(follower.end().0, 0);

  let (code, last, _) = stops(&[("first_list_status", "500")], &[]);
  assert_eq!(code, 4, "{last}");
  assert!(last.contains("status 500"), "{last}");

  let (code, last, _) = stops(&[("first_list_status", "")], &[]);
  assert_eq!(code, 4, "{last}");
}

/// A `slow_request` line as the server writes it for `path`.
fn slow_line(path: &str, total_ms: u32) -> String {
  format!(
    "2026-01-01 00:00:00.000Z [warning] session-api/src/slow_request.rs:77 slow_request                   \
     path={path} query='compact=1' total_ms={total_ms} blocking_queue_ms=0\n"
  )
}

#[ignore = "integration"]
#[test]
fn a_slow_list_whose_caller_hung_up_is_timed_from_its_slow_request_line() {
  // The stub's own list line says 5 ms.
  let (code, last, _) = stops(&[("server_lines", &slow_line("/api/sessions/", 34205))], &[]);
  assert_eq!(code, 4, "{last}");
  assert!(last.contains("34205 ms, over 20 s"), "{last}");
  // A fast list line and another route's slow line leave the check passing.
  let mut world = World::new();
  world.land_green("fix(x): one", "rust/a.rs");
  let lines = slow_line("/api/sessions/", 1200) + &slow_line("/api/sessions/tree", 34205);
  world.set("server_lines", &lines);
  let follower = world.start("f", &[]);
  follower.says("session list 1200 ms");
  follower.says(PASSED);
  follower.terminate();
  assert_eq!(follower.end().0, 0);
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
fn a_local_render_error_allows_the_switch_to_complete() {
  let mut world = World::new();
  world.land_green("fix(x): one", "rust/a.rs");
  world.set("server_lines", "[info] diag phase=render_error forwarded_for=-\n");
  let follower = world.start("f", &[]);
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
  // The busy host is its own class: the everything-else budget does not end it, its own does.
  let (code, last, _) = stops(
    &[],
    &[
      BUDGET,
      ("CHARLIEBOT_RELEASE_FOLLOW_LOAD_MAX", "0"),
      ("CHARLIEBOT_RELEASE_FOLLOW_BUSY_S", "1"),
    ],
  );
  assert_eq!(code, 5, "{last}");
  assert!(last.contains("busy host"), "{last}");
}

#[ignore = "integration"]
#[test]
fn a_target_early_in_the_min_gap_switches_when_the_gap_ends() {
  let mut world = World::new();
  world.land_green("fix(x): one", "rust/a.rs");
  // The newest switch log says the last switch began 3594 s ago: the 60-minute gap ends in about 6 s.
  fs::write(world.logs.join(format!("switch_{}.log", switch_stamp(3594))), STOPPED)
    .expect("the old switch log");
  world.env.insert(BUDGET.0.to_string(), BUDGET.1.to_string());
  let follower = world.start("f", &["--min-gap", "60"]);
  follower.says("the min-gap");
  follower.says_within(PASSED, 15);
  follower.terminate();
  assert_eq!(follower.end().0, 0);
  assert_eq!(world.switches().len(), 1);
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
  follower.says(&format!("would install {target}"));
  assert!(!follower.output().contains("command not found"), "{}", follower.output());
  assert_eq!(follower.end().0, 0);
  assert_eq!(main(), before);
  world.env.insert("CHARLIEBOT_RELEASE_FOLLOW_DISK_MIN_GIB".to_string(), "999999".to_string());
  let follower = world.start("low-disk", &["--dry-run"]);
  follower.says("would wait: free disk");
  assert!(!follower.output().contains("command not found"), "{}", follower.output());
  assert_eq!(follower.end().0, 0);
  assert!(world.calls("release").is_empty());
  assert!(!world.releases.join(&target).exists());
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
  // The switch logs the settings the host lacks twice; the follower repeats each line once.
  let listed = "2026-01-01 00:00:00.000 switch: missing settings: a.b: new\n";
  world.set("settings_lines", &listed.repeat(2));
  let follower = world.start("manager", &[]);
  until("the first switch", || world.switches().len() == 1);
  follower.says("release-follow: missing settings: a.b: new");
  world.land_green("fix(x): two", "rust/b.rs");
  until("the second switch", || world.switches().len() == 2);
  follower.terminate();
  let said = follower.output_at_end();
  // One line for each of the two switches.
  assert_eq!(said.matches("missing settings: a.b: new").count(), 2, "{said}");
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
fn intermittent_read_failures_across_the_min_gap_do_not_exit_5() {
  let mut world = World::new();
  let target = world.land_green("fix(x): one", "rust/a.rs");
  // The 60-second gap ends in about 12 s, long enough for two read-failure stretches whose total passes the budget.
  fs::write(world.logs.join(format!("switch_{}.log", switch_stamp(48))), STOPPED)
    .expect("the old switch log");
  world.env.insert(BUDGET.0.to_string(), "3".to_string());
  let follower = world.start("f", &["--min-gap", "1"]);
  follower.says("the min-gap");
  let mut gaps = follower.output().matches("waits: the min-gap").count();
  // A short gh outage, then a short git fetch outage, each followed by a pass whose reads succeed.
  world.set("gh_down", "");
  until("a failing gh read", || follower.output().matches("gh api ci.yml runs failed").count() > 0);
  thread::sleep(Duration::from_millis(1900));
  fs::remove_file(world.state.join("gh_down")).expect("restore gh");
  until("the next min-gap pass", || follower.output().matches("waits: the min-gap").count() > gaps);
  gaps = follower.output().matches("waits: the min-gap").count();
  fs::rename(&world.origin, world.origin.with_extension("gone")).expect("hide the origin");
  until("a failing fetch", || follower.output().matches("git fetch origin failed").count() > 0);
  thread::sleep(Duration::from_millis(1900));
  fs::rename(world.origin.with_extension("gone"), &world.origin).expect("restore the origin");
  until("the next min-gap pass", || follower.output().matches("waits: the min-gap").count() > gaps);
  // Each stretch is shorter than the budget, and their total is longer: only a count that a successful read resets
  // lets the follower reach the end of the gap.
  follower.says(PASSED);
  follower.terminate();
  assert_eq!(follower.end().0, 0);
  assert_eq!(world.switches(), [format!("rust {target}")]);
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
  world.set("locked", "");
  world.env.insert(BUDGET.0.to_string(), "8".to_string());
  let follower = world.start("f", &[]);
  follower.says("host release lock");
  // About 3 s of the 8 s budget go before the read failure starts.
  thread::sleep(Duration::from_secs(3));
  world.set("gh_down", "");
  follower.says("gh api ci.yml runs failed");
  thread::sleep(Duration::from_secs(2));
  let newer = world.land_green("fix(x): newer", "rust/b.rs");
  fs::remove_file(world.state.join("gh_down")).expect("restore gh");
  let recovered = Instant::now();
  let (code, last) = follower.end();
  assert!(last.contains(&newer), "{last}");
  assert_eq!(code, 5, "{last}");
  // The 3 s before the read failure stay counted: about 5 s of the 8 s budget remain, not the whole 8.
  let left = recovered.elapsed();
  assert!(left < Duration::from_secs(7), "the wait restarted after the read failure: {left:?}");
}

#[ignore = "integration"]
#[test]
fn a_short_read_failure_keeps_the_busy_stretch() {
  let mut world = World::new();
  world.land_green("fix(x): one", "rust/a.rs");
  world.env.insert("CHARLIEBOT_RELEASE_FOLLOW_LOAD_MAX".to_string(), "0".to_string());
  world.env.insert("CHARLIEBOT_RELEASE_FOLLOW_BUSY_S".to_string(), "8".to_string());
  world.env.insert(BUDGET.0.to_string(), "8".to_string());
  let follower = world.start("f", &[]);
  follower.says("host busy");
  // About 3 s of the 8 s busy budget go before the read failure starts.
  thread::sleep(Duration::from_secs(3));
  world.set("gh_down", "");
  follower.says("gh api ci.yml runs failed");
  thread::sleep(Duration::from_secs(2));
  fs::remove_file(world.state.join("gh_down")).expect("restore gh");
  let recovered = Instant::now();
  let (code, last) = follower.end();
  assert_eq!(code, 5, "{last}");
  assert!(last.contains("busy host"), "{last}");
  // The 3 s before the read failure stay counted: about 5 s of the 8 s busy budget remain, not the whole 8.
  let left = recovered.elapsed();
  assert!(
    left < Duration::from_secs(7),
    "the busy stretch restarted after the read failure: {left:?}"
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
  // The newer commit's ci.yml run is green, but a required check run on it is red: release.sh would refuse it. A
  // commit from before the workflows merged has its integration verdict in such a row alone.
  world.set_check_runs(&newer, Some("rust-integration"));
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
  // The form a squash merge leaves: more paragraphs follow the step, so git reads no trailer.
  let step = world.land(
    "fix(x): records\n\nRollback-step: restore records\n\n\u{1f916} Generated with a tool\n\n* fix(x): records",
    "rust/a.rs",
  );
  world.land_green("fix(x): two", "rust/b.rs");
  let (code, last) = world.start("f", &[]).end();
  assert_eq!(code, 3, "{last}");
  assert!(last.contains(&step) && last.contains("restore records"), "{last}");
  assert!(world.switches().is_empty());

  let mut world = World::new();
  world.land_green("fix(x): one\n\nThe follower reads the `Rollback-step: ` line.", "rust/a.rs");
  let follower = world.start("f", &[]);
  follower.says(PASSED);
  follower.terminate();
  assert_eq!(follower.end().0, 0);
}

#[ignore = "integration"]
#[test]
fn a_rollback_step_of_none_does_not_stop_the_switch() {
  // The recorded message of e4716da8e7, on one line and wrapped, and `none` in another letter case.
  for step in [
    "none beyond a server start, which recomputes the stored page snapshot.",
    "none beyond a server start, which\n  recomputes the stored page snapshot.",
    "None.",
  ] {
    let mut world = World::new();
    let commit =
      world.land_green(&format!("feat(x): curves\n\nRollback-step: {step}"), "rust/a.rs");
    let follower = world.start("f", &[]);
    follower.says(PASSED);
    follower.terminate();
    let output = follower.output_at_end();
    assert_eq!(world.switches(), [format!("rust {commit}")], "{step}: {output}");
    let named = format!("passed over the Rollback-step `none` of {commit}");
    assert_eq!(output.matches(&named).count(), 1, "{step}: {output}");
  }
}

#[ignore = "integration"]
#[test]
fn a_real_step_beside_a_none_step_still_refuses_the_switch() {
  const NONE: &str = "fix(x): a\n\nRollback-step: none";
  const REAL: &str = "fix(x): b\n\nRollback-step: restore records";
  // Older then newer, and both lines in one message.
  let both = "fix(x): c\n\nRollback-step: none\nRollback-step: restore records";
  let nonempty = "fix(x): d\n\nRollback-step: nonempty table: run X";
  for (messages, real, step) in [
    (vec![NONE, REAL], 1, "restore records"),
    (vec![REAL, NONE], 0, "restore records"),
    (vec![both], 0, "restore records"),
    (vec![nonempty], 0, "nonempty table: run X"),
  ] {
    let mut world = World::new();
    let commits: Vec<String> = messages
      .iter()
      .enumerate()
      .map(|(i, message)| world.land_green(message, &format!("rust/{i}.rs")))
      .collect();
    let (code, last) = world.start("f", &[]).end();
    assert_eq!(code, 3, "{messages:?}: {last}");
    assert!(last.contains(&format!("Rollback-step {} {step}", commits[real])), "{last}");
    assert!(world.switches().is_empty());
  }
}

#[ignore = "integration"]
#[test]
fn exclude_from_skips_the_commit_and_every_commit_that_holds_it() {
  let mut world = World::new();
  let oldest = world.land_green("fix(x): one", "rust/a.rs");
  let middle = world.land_green("fix(x): two", "rust/b.rs");
  world.land_green("fix(x): three", "rust/c.rs");
  let follower = world.start("f", &["--exclude-from", middle.as_str()]);
  follower.says(PASSED);
  follower.says("no commit newer than");
  follower.terminate();
  assert_eq!(follower.end().0, 0);
  // The newest commit holds the excluded one, so it is skipped too: the target is the oldest.
  assert_eq!(world.calls("release"), [oldest.as_str()]);
  assert_eq!(world.switches(), [format!("rust {oldest}")]);
}

#[ignore = "integration"]
#[test]
fn exclude_from_errors() {
  let world = World::new();
  // An unknown commit is a usage error.
  let stray = "d".repeat(40);
  let (code, _) = world.start("f", &["--exclude-from", stray.as_str()]).end();
  assert_eq!(code, 2);
  // The flag is given once.
  let (code, _) = world.start("f", &["--exclude-from", "abc123", "--exclude-from", "def456"]).end();
  assert_eq!(code, 2);
  // And the value is a commit-ish.
  let (code, _) = world.start("f", &["--exclude-from", "not-a-sha"]).end();
  assert_eq!(code, 2);
}

#[ignore = "integration"]
#[test]
fn free_disk_under_the_hold_exits_5_and_installs_nothing() {
  // Under 12 GiB the everything-else wait holds before the install; past its budget it exits 5.
  let mut world = World::new();
  world.land_green("fix(x): one", "rust/a.rs");
  world.env.insert("CHARLIEBOT_RELEASE_FOLLOW_DISK_MIN_GIB".to_string(), "999999".to_string());
  world.env.insert(BUDGET.0.to_string(), BUDGET.1.to_string());
  let (code, last) = world.start("f", &[]).end();
  assert_eq!(code, 5, "{last}");
  assert!(last.contains("free disk"), "{last}");
  assert!(world.calls("release").is_empty());
  assert!(world.switches().is_empty());
  // Over it the same world switches.
  let mut world = World::new();
  world.land_green("fix(x): one", "rust/a.rs");
  let follower = world.start("f", &[]);
  follower.says(PASSED);
  follower.terminate();
  assert_eq!(follower.end().0, 0);
  assert_eq!(world.switches().len(), 1);
}

#[ignore = "integration"]
#[test]
fn post_switch_values_over_the_soft_limits_are_printed_and_the_program_goes_on() {
  // Over 15 s away or 10 s for the session list is printed; only past 30 s or 20 s does it stop.
  for (control, value, needle) in [("away", "16", "over 15 s"), ("list_ms", "11000", "over 10 s")] {
    let mut world = World::new();
    world.land_green("fix(x): one", "rust/a.rs");
    world.set(control, value);
    let follower = world.start("f", &[]);
    follower.says(PASSED);
    follower.says(needle);
    follower.terminate();
    assert_eq!(follower.end().0, 0, "{needle}");
  }
}

#[ignore = "integration"]
#[test]
fn a_busy_host_hold_prints_once_past_30_minutes_and_keeps_its_own_budget() {
  // A two-hour load does not end it: the everything-else budget of 1 s does not apply, and the hold's own line
  // prints once it passes the note threshold.
  let mut world = World::new();
  world.land_green("fix(x): one", "rust/a.rs");
  world.env.insert("CHARLIEBOT_RELEASE_FOLLOW_LOAD_MAX".to_string(), "0".to_string());
  world.env.insert("CHARLIEBOT_RELEASE_FOLLOW_BUSY_S".to_string(), "7200".to_string());
  world.env.insert("CHARLIEBOT_RELEASE_FOLLOW_BUSY_NOTE_S".to_string(), "1".to_string());
  world.env.insert(BUDGET.0.to_string(), BUDGET.1.to_string());
  let follower = world.start("f", &[]);
  follower.says("host busy");
  follower.says("still waiting");
  thread::sleep(Duration::from_millis(1500));
  assert!(world.switches().is_empty());
  follower.terminate();
  assert_eq!(follower.end().0, 0);
}

#[ignore = "integration"]
#[test]
fn other_holds_add_up_across_a_planned_wait() {
  // A held lock, the min-gap, then the held lock again. The second hold gets what the first left of the budget, and
  // the planned wait between them takes none of it.
  let mut world = World::new();
  world.land_green("fix(x): one", "rust/a.rs");
  world.set("locked", "");
  world.env.insert(BUDGET.0.to_string(), "6".to_string());
  let follower = world.start("f", &["--min-gap", "60"]);
  follower.says("host release lock");
  thread::sleep(Duration::from_secs(3));
  // A switch log that says the last switch began 3592 s ago: the 60-minute gap ends in about 8 s.
  fs::write(world.logs.join(format!("switch_{}.log", switch_stamp(3592))), STOPPED)
    .expect("the old switch log");
  follower.says("the min-gap");
  let before = world.calls("release").len();
  until("the install meets the lock again", || world.calls("release").len() > before);
  let held = Instant::now();
  let (code, last) = follower.end();
  assert_eq!(code, 5, "{last}");
  assert!(last.contains("host release lock"), "{last}");
  // About 3 s of the 6 remain: a fresh count would take 6 s, and a counted gap would leave nothing.
  let took = held.elapsed();
  assert!(took > Duration::from_millis(1500) && took < Duration::from_millis(5000), "{took:?}");
}

#[ignore = "integration"]
#[test]
fn installs_overtaken_by_newer_targets_exit_5() {
  let mut world = World::new();
  world.land_green("fix(x): one", "rust/a.rs");
  world.set("release_sleep", "2");
  world.env.insert(BUDGET.0.to_string(), BUDGET.1.to_string());
  let follower = world.start("f", &[]);
  until("the first install", || !world.calls("release").is_empty());
  world.land_green("fix(x): two", "rust/b.rs");
  let (code, last) = follower.end();
  assert_eq!(code, 5, "{last}");
  assert!(last.contains("overtaken"), "{last}");
  assert!(world.switches().is_empty());
}

#[ignore = "integration"]
#[test]
fn improve_loops_after_a_switch() {
  // A loop the restart took over runs under the new server's pid: no fault.
  let mut world = World::new();
  loop_state(&world, "sess1", "loop1", "running", 111);
  world.land_green("fix(x): one", "rust/a.rs");
  world.set("loop_status", "running");
  world.set("loop_pid", "222");
  let follower = world.start("f", &[]);
  follower.says(PASSED);
  follower.terminate();
  assert_eq!(follower.end().0, 0);

  // A loop the restart interrupted ends the program with exit 4 naming it.
  let mut world = World::new();
  loop_state(&world, "sess1", "loop1", "running", 111);
  world.land_green("fix(x): one", "rust/a.rs");
  world.set("loop_status", "interrupted");
  // The snapshot reads the loops alone: nothing under a session's `data` is opened.
  let sessions = PathBuf::from(&world.env["CHARLIEBOT_HOME"]).join("sessions");
  let opens = Inotify::init(InitFlags::IN_NONBLOCK).expect("inotify");
  for sid in ["sess1", "sess2"] {
    let data = sessions.join(sid).join("data");
    fs::create_dir_all(data.join("runs/run1")).expect("the run directory");
    for dir in [data.clone(), data.join("runs")] {
      opens.add_watch(&dir, AddWatchFlags::IN_OPEN).expect("the watch");
    }
  }
  let (code, last) = world.start("f", &[]).end();
  assert_eq!(code, 4, "{last}");
  assert!(last.contains("loop1") && last.contains("sess1"), "{last}");
  assert_eq!(
    opens.read_events().map(|events| events.len()),
    Err(Errno::EAGAIN),
    "a `data` directory was opened"
  );

  // A loop still running under the old server's pid is another process: exit 4.
  let mut world = World::new();
  loop_state(&world, "sess1", "loop1", "running", 111);
  world.land_green("fix(x): one", "rust/a.rs");
  let (code, last) = world.start("f", &[]).end();
  assert_eq!(code, 4, "{last}");
  assert!(last.contains("loop1"), "{last}");

  // A loop that ended meanwhile is no fault.
  let mut world = World::new();
  loop_state(&world, "sess1", "loop1", "running", 111);
  world.land_green("fix(x): one", "rust/a.rs");
  world.set("loop_status", "completed");
  let follower = world.start("f", &[]);
  follower.says(PASSED);
  follower.terminate();
  assert_eq!(follower.end().0, 0);
}

#[ignore = "integration"]
#[test]
fn a_busy_disk_refusal_waits_and_takes_the_newest_commit() {
  let mut world = World::new();
  world.land_green("fix(x): one", "rust/a.rs");
  world.set("refusal_log", DISK_REFUSAL);
  // The refused switch's log is the only one: it must not start the 60-minute gap.
  let follower = world.start("f", &["--min-gap", "60"]);
  follower.says("nothing was stopped; switch log ");
  let newer = world.land_green("fix(x): two", "rust/b.rs");
  until("the newer install", || world.calls("release").contains(&newer));
  fs::remove_file(world.state.join("refusal_log")).expect("quiet the disk");
  follower.says(PASSED);
  follower.terminate();
  assert_eq!(follower.end().0, 0);
  assert_eq!(world.switches().last(), Some(&format!("rust {newer}")));
}

#[ignore = "integration"]
#[test]
fn a_voice_call_refusal_waits_for_the_call_to_close() {
  let mut world = World::new();
  world.land_green("fix(x): one", "rust/a.rs");
  world.set("refusal_log", CALL_REFUSAL);
  // The call opens while the switch runs.
  world.set("hold", "");
  let follower = world.start("f", &[]);
  until("the switch", || !world.switches().is_empty());
  let log = world.logs.join("server-latest.log");
  fs::write(&log, "x talk_relay_opened\n").expect("the log");
  fs::remove_file(world.state.join("hold")).expect("release the switch");
  follower.says("a voice call is open and nothing was stopped");
  follower.says("a live voice conversation is open");
  assert_eq!(world.switches().len(), 1);
  fs::remove_file(world.state.join("refusal_log")).expect("no more refusals");
  fs::write(&log, "x talk_relay_opened\nx talk_relay_closed\n").expect("the log");
  follower.says(PASSED);
  follower.terminate();
  assert_eq!(follower.end().0, 0);
  assert_eq!(world.switches().len(), 2);
}

#[ignore = "integration"]
#[test]
fn busy_disk_refusals_past_the_busy_budget_exit_5() {
  // The host reads quiet between the refusals, and the everything-else budget of 1 s does not apply.
  let (code, last, switches) = stops(
    &[("refusal_log", DISK_REFUSAL), ("refusal_sleep", "1")],
    &[
      BUDGET,
      ("CHARLIEBOT_RELEASE_FOLLOW_BUSY_S", "3"),
      ("CHARLIEBOT_RELEASE_FOLLOW_BUSY_NOTE_S", "1"),
    ],
  );
  assert_eq!(code, 5, "{last}");
  assert!(last.contains("root disk stayed busy"), "{last}");
  // The switches' own run time fills the budget: waits of one poll each would take many more of them.
  assert!((2..=3).contains(&switches), "{switches}: {last}");
}

#[ignore = "integration"]
#[test]
fn an_earlier_disk_gate_refusal_waits_and_takes_the_newest_commit() {
  let mut world = World::new();
  world.land_green("fix(x): one", "rust/a.rs");
  world.set("refusal_log", GATE_REFUSAL);
  // The refused switch's log is the only one: it must not start the 60-minute gap.
  let follower = world.start("f", &["--min-gap", "60"]);
  follower.says("nothing was stopped; switch log ");
  let newer = world.land_green("fix(x): two", "rust/b.rs");
  until("the newer install", || world.calls("release").contains(&newer));
  fs::remove_file(world.state.join("refusal_log")).expect("quiet the disk");
  follower.says(PASSED);
  follower.terminate();
  assert_eq!(follower.end().0, 0);
  assert_eq!(world.switches().last(), Some(&format!("rust {newer}")));
}

#[ignore = "integration"]
#[test]
fn a_slow_version_answer_after_a_refusal_still_counts() {
  let mut world = World::new();
  world.land_green("fix(x): one", "rust/a.rs");
  world.set("refusal_log", DISK_REFUSAL);
  // The old release's version answer takes 20 s: the 5 s read fails, the retried one gets it.
  world.set("version_delay", "20");
  let follower = world.start("f", &[]);
  follower.says_within("nothing was stopped; switch log ", 60);
  fs::remove_file(world.state.join("refusal_log")).expect("quiet the disk");
  follower.says(PASSED);
  follower.terminate();
  assert_eq!(follower.end().0, 0);
}

#[ignore = "integration"]
#[test]
fn a_sigterm_ends_the_wait_for_a_slow_old_server() {
  let mut world = World::new();
  world.land_green("fix(x): one", "rust/a.rs");
  world.set("refusal_log", DISK_REFUSAL);
  world.set("version_delay", "40");
  let follower = world.start("f", &[]);
  until("the slow read", || world.state.join("version_delay_active").exists());
  // The 5 s read fails at once on this delay, so the follower now waits in the long one.
  thread::sleep(Duration::from_secs(2));
  follower.terminate();
  let start = Instant::now();
  let (code, last) = follower.end();
  assert_eq!(code, 0, "{last}");
  assert!(last.contains("stopped by SIGTERM"), "{last}");
  assert!(start.elapsed() < Duration::from_secs(10), "{last}");
}

#[ignore = "integration"]
#[test]
fn a_version_answer_past_the_budget_ends_the_follower_as_today() {
  let mut world = World::new();
  world.land_green("fix(x): one", "rust/a.rs");
  world.set("refusal_log", DISK_REFUSAL);
  world.set("version_delay", "600");
  let start = Instant::now();
  let follower = world.start("f", &[]);
  follower.says_within("did not go live", 90);
  assert!(start.elapsed() >= Duration::from_secs(59));
  assert_eq!(follower.end().0, 3);
  assert_eq!(world.switches().len(), 1);
}

#[ignore = "integration"]
#[test]
fn a_refusal_other_than_a_busy_disk_exits_3_at_once() {
  let stopped = format!("{STOPPED}{DISK_REFUSAL}");
  let unread = DISK_REFUSAL.replace("the root disk stayed busy for", "cannot read the disk for");
  let foreign = DISK_REFUSAL.replace(" switch: ", " tool: ");
  let other = format!("{DISK_REFUSAL}2026-01-01 00:16:00.000 switch: preflight failed: no pane\n");
  let gate_other =
    format!("{GATE_REFUSAL}2026-01-01 00:16:00.000 switch: preflight failed: no pane\n");
  for log in [stopped, unread, foreign, other, gate_other] {
    let (code, last, switches) = stops(&[("refusal_log", &log)], &[]);
    assert_eq!((code, switches), (3, 1), "{log}: {last}");
  }
}

#[ignore = "integration"]
#[test]
fn commits_landing_during_the_min_gap_give_one_install_of_the_newest() {
  let mut world = World::new();
  // The last switch began 3588 s ago: the 60-minute gap ends in about 12 s.
  fs::write(world.logs.join(format!("switch_{}.log", switch_stamp(3588))), STOPPED)
    .expect("the old switch log");
  world.env.insert(BUDGET.0.to_string(), BUDGET.1.to_string());
  world.land_green("fix(x): one", "rust/a.rs");
  let follower = world.start("f", &["--min-gap", "60"]);
  follower.says("the min-gap");
  world.land_green("fix(x): two", "rust/b.rs");
  let newest = world.land_green("fix(x): three", "rust/c.rs");
  follower.says(&format!("target {newest} waits: the min-gap"));
  assert!(world.calls("release").is_empty());
  follower.says(PASSED);
  follower.terminate();
  assert_eq!(follower.end().0, 0);
  assert_eq!(world.calls("release"), std::slice::from_ref(&newest));
  assert_eq!(world.switches(), [format!("rust {newest}")]);
}

/// A preflight refusal that reports a failed gh read.
const GH_READ_REFUSAL: &str = "release: preflight refused: gh failed while reading repository info; gh's error is printed above\n";

#[ignore = "integration"]
#[test]
fn a_failed_checkout_fetch_is_retried_until_it_clears() {
  let mut world = World::new();
  let target = world.land_green("fix(x): one", "rust/a.rs");
  // Only the fetch of the follower's clean checkout fails; every other git call reaches the real git.
  world.sandbox.stub(
    "git",
    r#"if [[ "$1 $2 $3" == "-C "*/checkout-*" fetch" && -e "$STATE/fetch_down" ]]; then
  echo "fatal: unable to access origin: Network is unreachable" >&2
  exit 128
fi
PATH=${PATH#*:} exec git "$@"
"#,
  );
  world.set("fetch_down", "");
  let follower = world.start("f", &[]);
  follower.says("cannot build a clean checkout");
  assert!(world.calls("release").is_empty());
  fs::remove_file(world.state.join("fetch_down")).expect("restore the network");
  follower.says(PASSED);
  follower.terminate();
  assert_eq!(follower.end().0, 0);
  assert_eq!(world.switches(), [format!("rust {target}")]);
}

#[ignore = "integration"]
#[test]
fn a_transient_release_failure_is_retried_until_it_clears() {
  let download_log = "download.log";
  for (rc, said) in [("2", GH_READ_REFUSAL), ("1", "release: stage download failed: ")] {
    let mut world = World::new();
    let target = world.land_green("fix(x): one", "rust/a.rs");
    world.set(download_log, "HTTP 502: Bad Gateway\n");
    let said = if rc == "1" {
      format!("{said}{}\n", world.state.join(download_log).display())
    } else {
      said.to_string()
    };
    world.set("release_rc", rc);
    world.set("release_said", &said);
    let follower = world.start("f", &[]);
    follower.says(&format!("waits: release.sh exited {rc}"));
    fs::remove_file(world.state.join("release_rc")).expect("the failure clears");
    follower.says(PASSED);
    follower.terminate();
    assert_eq!(follower.end().0, 0);
    assert_eq!(world.switches(), [format!("rust {target}")]);
  }
}

#[ignore = "integration"]
#[test]
fn a_persistent_release_failure_exits_5_and_a_permanent_refusal_exits_3() {
  let (code, last, _) = stops(&[("release_rc", "2"), ("release_said", GH_READ_REFUSAL)], &[BUDGET]);
  assert_eq!(code, 5, "{last}");
  for refusal in [
    "release: preflight refused: required check rust-test concluded failure\n",
    "release.sh: refused: the server did not answer the /runs request (curl exit 28)\n",
  ] {
    let (code, last, _) = stops(&[("release_rc", "2"), ("release_said", refusal)], &[]);
    assert_eq!(code, 3, "{refusal}: {last}");
  }
}

#[ignore = "integration"]
#[test]
fn a_live_backup_holds_the_switch_and_not_the_install() {
  holds_the_switch_until_it_ends(FakeBackup::start);
}

#[ignore = "integration"]
#[test]
fn a_live_forget_holds_the_switch_and_not_the_install() {
  holds_the_switch_until_it_ends(|home| FakeBackup::forget(home, Some(home)));
}

fn holds_the_switch_until_it_ends(start: impl Fn(&Path) -> FakeBackup) {
  let mut world = World::new();
  let home = PathBuf::from(&world.env["CHARLIEBOT_HOME"]);
  // These stay alive for the whole test and hold nothing: both steps of another home, and a restore of this one.
  let other = world.sandbox.dir("other-home");
  let _others = [
    FakeBackup::start(&other),
    FakeBackup::forget(&home, Some(&other)),
    FakeBackup::restore(&home),
  ];
  let backup = start(&home);
  world.land_green("fix(x): one", "rust/a.rs");
  let follower = world.start("f", &[]);
  follower.says("the backup of this home is running");
  let newer = world.land_green("fix(x): two", "rust/b.rs");
  until("the newer install", || world.calls("release").contains(&newer));
  assert!(world.switches().is_empty());
  drop(backup);
  follower.says(PASSED);
  follower.terminate();
  assert_eq!(follower.end().0, 0);
  assert_eq!(world.switches(), [format!("rust {newer}")]);
}

#[ignore = "integration"]
#[test]
fn a_running_disk_sweep_holds_the_switch_and_not_the_install() {
  let mut world = World::new();
  let home = PathBuf::from(&world.env["CHARLIEBOT_HOME"]);
  // Another home's held sign holds nothing for this one.
  let _other = FakeSweep::start(&world.sandbox.dir("other-home"));
  let sweep = FakeSweep::start(&home);
  world.land_green("fix(x): one", "rust/a.rs");
  let follower = world.start("f", &[]);
  follower.says("the disk sweep or session-file move of this home is running");
  let newer = world.land_green("fix(x): two", "rust/b.rs");
  until("the newer install", || world.calls("release").contains(&newer));
  assert!(world.switches().is_empty());
  // The sweep's holder dies, as a killed server's does: the kernel drops the sign and the switch goes through.
  drop(sweep);
  follower.says(PASSED);
  follower.terminate();
  assert_eq!(follower.end().0, 0);
  assert_eq!(world.switches(), [format!("rust {newer}")]);
}

#[ignore = "integration"]
#[test]
fn an_unlocked_sweep_sign_file_holds_nothing() {
  let mut world = World::new();
  let home = PathBuf::from(&world.env["CHARLIEBOT_HOME"]);
  // A sign file whose lock nobody holds, as a finished sweep leaves it, is no sign of a running sweep.
  fs::create_dir_all(home.join("run")).expect("the run directory");
  fs::write(home.join("run/disk-sweep.lock"), "").expect("the sign file");
  world.land_green("fix(x): one", "rust/a.rs");
  let follower = world.start("f", &[]);
  follower.says(PASSED);
  follower.terminate();
  assert_eq!(follower.end().0, 0);
  assert_eq!(world.switches().len(), 1);
}

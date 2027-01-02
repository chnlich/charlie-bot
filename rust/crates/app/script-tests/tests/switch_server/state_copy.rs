//! The state-copy step of a switch (scripts/switch/state-copy.sh): `state copy` of the release `current` names runs
//! after the serving server stops and before the clone and `current` move, on a switch to another release — the
//! forward switch and the switch back in the previous release's own tree alike. A failed copy restarts the release
//! that served and ends the switch as a switch back does. The entry refuses, before anything stops, a target whose
//! own switch-server.sh lacks the step while the home's state database decides.
//!
//! A release's `charliebot` under test is the stand-in CLI with a `state copy` of its own (STATE_COPY_CLI): it
//! records each call, fails on request and answers the command probe. `state copy` itself is task 1's; the tests
//! stub it, as they stub the switch's other commands.

use std::fs;
use std::path::PathBuf;

use rusqlite::Connection;
use serde_json::json;

use super::delegation::SPAWN_ERROR;
use super::world::{World, install_release, replace_charliebot, write_behavior};

/// The release `charliebot` of a test that needs `state copy`: the command itself is the stub. It appends
/// `state-copy release=R head=H current=C` — the release its own path resolves to, the clone's HEAD and `current`'s
/// target at that moment — to $FAKE_STATE_COPY_CALLS, prints the lines of the release's `.state-copy-fail` file and
/// exits 1 when it holds one, and prints the empty copy's last line and exits 0 otherwise. `state copy --help`
/// exits 0 so the switch's probe finds the command; every other call is the stand-in CLI's.
const STATE_COPY_CLI: &str = r#"real="$(dirname "$0")/charliebot-real"
if [ "$1" = state ] && [ "$2" = copy ]; then
  if [ "${3:-}" = --help ]; then exit 0; fi
  dir="$(dirname "$(readlink -f "$0")")"
  release="$(basename "$dir")"
  head="$(git -C "$CHARLIEBOT_REPO_ROOT" rev-parse HEAD 2>/dev/null || echo none)"
  current="$(basename "$(readlink "$CHARLIEBOT_RELEASES_DIR/current" 2>/dev/null)")"
  printf 'state-copy release=%s head=%s current=%s\n' "$release" "$head" "$current" >> "$FAKE_STATE_COPY_CALLS"
  if [ -f "$dir/.state-copy-fail" ]; then
    cat "$dir/.state-copy-fail"
    exit 1
  fi
  echo "copied=0 lines_restored=0 lines_removed=0"
  exit 0
fi
exec "$real" "$@"
"#;

/// The release `sha`'s `charliebot` becomes [`STATE_COPY_CLI`] over the stand-in CLI it already holds.
fn state_copy_cli(world: &World, sha: &str) {
  let release = world.releases.join(sha);
  charliebot_shell_harness::copy_file(
    &release.join("charliebot"),
    &release.join("charliebot-real"),
  );
  replace_charliebot(&release, STATE_COPY_CLI);
}

/// The file the stub's call records land in, set on the world's environment so every switch run inherits it.
fn call_record(world: &mut World) -> PathBuf {
  let calls = world.root().join("state-copy-calls.log");
  world.env.insert("FAKE_STATE_COPY_CALLS".to_string(), calls.display().to_string());
  calls
}

/// The home's state database at `user_version` `version`, as a release that writes it leaves it. The gate reads
/// only the version, so the file keeps the default journal mode.
fn state_database_at(world: &World, version: u32) {
  let conn = Connection::open(world.home.join("state.sqlite3")).expect("the state database");
  conn.execute_batch("CREATE TABLE t (id INTEGER PRIMARY KEY)").expect("a table");
  conn.pragma_update(None, "user_version", version).expect("the version");
}

/// A commit whose switch-server.sh is the clone's minus the state-copy call — the shape of a release that predates
/// the step. Its release is installed and the clone returns to `old_sha`.
fn install_release_without_state_copy(world: &World) -> String {
  let script = world.clone.join("scripts/switch-server.sh");
  let text = fs::read_to_string(&script).expect("the switch script");
  let call = "  owed_state_copies || state_copy_failed\n";
  assert!(text.contains(call), "the switch script holds the state-copy call");
  fs::write(&script, text.replace(call, "")).expect("the older switch script");
  world.git(&world.clone, &["add", "scripts/switch-server.sh"]);
  world.git(&world.clone, &["commit", "-qm", "a release before the state-copy step"]);
  let sha = world.git(&world.clone, &["rev-parse", "HEAD"]);
  install_release(&world.releases, &sha);
  world.git(&world.clone, &["checkout", "-q", world.old_sha.as_str()]);
  sha
}

/// The last line of the newest switch log in `report`.
fn last_log_line(report: &str) -> &str {
  report.lines().last().expect("a last line")
}

#[test]
#[ignore = "integration"]
fn forward_switch_copies_state_after_the_stop_and_before_the_move() {
  let mut world = World::new();
  let pane = world.start_pane();
  world.start_server(&pane);
  let calls = call_record(&mut world);
  state_copy_cli(&world, &world.old_sha);
  let new_sha = world.new_sha.clone();

  let run = world.switch(&["rust", &new_sha]);

  assert_eq!(run.code, 0, "{}", world.report(&run));
  let report = world.report(&run);
  // The log's order: the old server stopped, the copy ran, the switch completed on the new release.
  let stop = report.find("old server stopped").expect("the stop line");
  let copy = report.find("state copy:").expect("the copy line");
  let complete = report.find("SWITCH COMPLETE").expect("the completion line");
  assert!(stop < copy && copy < complete, "{report}");
  // The stub's record: the serving release's own binary ran the copy while the clone and `current` still named it,
  // so the copy precedes the move.
  let record = fs::read_to_string(&calls).expect("the call record");
  assert_eq!(
    record,
    format!(
      "state-copy release={} head={} current={}\n",
      world.old_sha, world.old_sha, world.old_sha
    )
  );
  assert!(world.serves_release(&new_sha), "{report}");
}

#[test]
#[ignore = "integration"]
fn switch_back_copies_state_of_the_new_release_before_the_previous_one_starts() {
  let mut world = World::new();
  world.env.insert("CHARLIEBOT_SWITCH_DELEGATION_WAIT_S".to_string(), "2".to_string());
  let pane = world.start_pane();
  world.start_server(&pane);
  let calls = call_record(&mut world);
  state_copy_cli(&world, &world.old_sha);
  let new_sha = world.new_sha.clone();
  state_copy_cli(&world, &new_sha);
  // The new release's delegation check fails on the server side, so the switch switches back.
  write_behavior(
    &world.releases.join(&new_sha),
    &[
      ("task_state", json!("failed")),
      ("worktree", json!("missing")),
      ("task_error", json!(SPAWN_ERROR)),
    ],
  );

  let run = world.switch(&["rust", &new_sha]);

  assert_eq!(run.code, 2, "{}", world.report(&run));
  // Two copies, in order: the serving release's on the way out, the new release's on the way back — each while the
  // clone and `current` still named the release that served.
  let record = fs::read_to_string(&calls).expect("the call record");
  assert_eq!(
    record,
    format!(
      "state-copy release={} head={} current={}\n\
       state-copy release={} head={} current={}\n",
      world.old_sha, world.old_sha, world.old_sha, new_sha, new_sha, new_sha
    )
  );
  let report = world.report(&run);
  assert!(report.contains("switch back: the delegation check failed"), "{report}");
  assert!(world.serves_release(&world.old_sha), "{report}");
}

#[test]
#[ignore = "integration"]
fn state_copy_failure_in_a_forward_switch_restarts_the_release_that_served() {
  let mut world = World::new();
  let pane = world.start_pane();
  world.start_server(&pane);
  let calls = call_record(&mut world);
  state_copy_cli(&world, &world.old_sha);
  fs::write(
    world.releases.join(&world.old_sha).join(".state-copy-fail"),
    "session s1: the copy of runs/r1 stayed unwritten\n",
  )
  .expect("the copy failure");
  let new_sha = world.new_sha.clone();

  let run = world.switch(&["rust", &new_sha]);

  // Nothing switched: the release that served runs again, the clone and `current` never moved, and the last line
  // names the copy that could not be written.
  assert_eq!(run.code, 2, "{}", world.report(&run));
  world.assert_untouched();
  let report = world.report(&run);
  assert!(
    last_log_line(&report)
      .contains("state copy failed: session s1: the copy of runs/r1 stayed unwritten"),
    "{report}"
  );
  // The back run's own move names the same release on both sides, so it owes no copy and never calls the stub again.
  assert_eq!(fs::read_to_string(&calls).expect("the call record").lines().count(), 1);
}

#[test]
#[ignore = "integration"]
fn state_copy_failure_in_a_switch_back_keeps_the_new_release_serving() {
  let mut world = World::new();
  world.env.insert("CHARLIEBOT_SWITCH_DELEGATION_WAIT_S".to_string(), "2".to_string());
  let pane = world.start_pane();
  world.start_server(&pane);
  let calls = call_record(&mut world);
  state_copy_cli(&world, &world.old_sha);
  let new_sha = world.new_sha.clone();
  state_copy_cli(&world, &new_sha);
  write_behavior(
    &world.releases.join(&new_sha),
    &[
      ("task_state", json!("failed")),
      ("worktree", json!("missing")),
      ("task_error", json!(SPAWN_ERROR)),
    ],
  );
  // The copy the switch back runs is the new release's: it fails there, and the new release starts again.
  fs::write(
    world.releases.join(&new_sha).join(".state-copy-fail"),
    "session s2: the copy of runs/r2 stayed unwritten\n",
  )
  .expect("the copy failure");

  let run = world.switch(&["rust", &new_sha]);

  assert_eq!(run.code, 5, "{}", world.report(&run));
  let report = world.report(&run);
  assert!(world.serves_release(&new_sha), "{report}");
  assert_eq!(
    fs::read_link(world.releases.join("current")).expect("current"),
    PathBuf::from(&new_sha)
  );
  assert!(
    last_log_line(&report)
      .contains("state copy failed: session s2: the copy of runs/r2 stayed unwritten"),
    "{report}"
  );
  // The forward move's copy of the old release ran, then the back run's copy of the new release failed.
  let record = fs::read_to_string(&calls).expect("the call record");
  assert_eq!(record.lines().count(), 2, "{record}");
  assert!(record.contains(&format!("state-copy release={new_sha} ")), "{record}");
}

#[test]
#[ignore = "integration"]
fn state_copy_failure_in_a_switch_back_restarts_the_new_release_on_its_own_config() {
  let mut world = World::new();
  world.env.insert("CHARLIEBOT_SWITCH_DELEGATION_WAIT_S".to_string(), "2".to_string());
  let config = world.home.join("config.yaml");
  let old = format!("{}legacy:\n  enabled: true\n", fs::read_to_string(&config).expect("config"));
  let target = old.replace("legacy:", "github:");
  fs::write(&config, &old).expect("old config");
  let input = world.root().join("target.yaml");
  fs::write(&input, &target).expect("target config");
  let new_sha = world.new_sha.clone();
  write_behavior(&world.releases.join(&world.old_sha), &[("refuses_config_key", json!("github"))]);
  write_behavior(&world.releases.join(&new_sha), &[("refuses_config_key", json!("legacy"))]);
  let pane = world.start_pane();
  world.start_server(&pane);
  call_record(&mut world);
  state_copy_cli(&world, &world.old_sha);
  state_copy_cli(&world, &new_sha);
  // The new release refuses the old release's config, at its start too.
  write_behavior(
    &world.releases.join(&new_sha),
    &[
      ("refuses_config_key", json!("legacy")),
      ("start_requires_config_key", json!("github")),
      ("task_state", json!("failed")),
      ("worktree", json!("missing")),
      ("task_error", json!(SPAWN_ERROR)),
    ],
  );
  fs::write(world.releases.join(&new_sha).join(".state-copy-fail"), "session s3: unwritten\n")
    .expect("the copy failure");

  let run = world.switch(&["rust", &new_sha, "--config", input.to_str().expect("input path")]);

  assert_eq!(run.code, 5, "{}", world.report(&run));
  assert!(world.serves_release(&new_sha), "{}", world.report(&run));
  assert_eq!(fs::read_to_string(&config).expect("the new config"), target);
}

#[test]
#[ignore = "integration"]
fn a_release_without_state_copy_skips_the_step_and_the_switch_completes() {
  let world = World::new();
  let pane = world.start_pane();
  world.start_server(&pane);
  let new_sha = world.new_sha.clone();

  // The serving release's `charliebot` is the stand-in, which has no `state` group: the probe reads it as a
  // release that lacks the command, and with it the files decide.
  let run = world.switch(&["rust", &new_sha]);

  assert_eq!(run.code, 0, "{}", world.report(&run));
  let report = world.report(&run);
  assert!(report.contains("state copy: skipped"), "{report}");
  assert!(world.serves_release(&new_sha), "{report}");
}

#[test]
#[ignore = "integration"]
fn a_target_without_the_step_is_refused_when_the_database_decides() {
  let world = World::new();
  let pane = world.start_pane();
  world.start_server(&pane);
  state_database_at(&world, 2);
  let target = install_release_without_state_copy(&world);

  let run = world.switch(&["rust", &target]);

  // The refusal comes before anything stops: the serving release still serves and nothing moved.
  assert_eq!(run.code, 1, "{}", world.report(&run));
  let report = world.report(&run);
  assert!(report.contains("has no state-copy step"), "{report}");
  assert!(
    report.contains("switch first to a release that has the step and in which the files decide"),
    "{report}"
  );
  world.assert_untouched();
}

#[test]
#[ignore = "integration"]
fn a_target_without_the_step_is_allowed_when_the_files_decide() {
  let world = World::new();
  let pane = world.start_pane();
  world.start_server(&pane);
  let target = install_release_without_state_copy(&world);

  let run = world.switch(&["rust", &target]);

  assert_eq!(run.code, 0, "{}", world.report(&run));
  assert!(world.serves_release(&target), "{}", world.report(&run));
}

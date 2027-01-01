//! The switch's delegation check (delegation_check of scripts/switch-server.sh) runs for real against a stand-in
//! server. That server answers the delegate, task and archive routes with the behavior each test gives. The check
//! runs on the test's runtime clone, so the worktree the server makes is a real worktree of it. Each test can then
//! hold the check to leaving no worktree and no branch behind. A test whose check ends on an event keeps the production
//! waits; a test that lets a wait run out shortens that wait to [`EXPIRING_WAIT_S`].

use std::fs;

use charliebot_shell_harness::{self as harness, Run, Sandbox};
use serde_json::{Value, json};

use super::world::{
  DELEGATION_WAIT, EXPIRING_WAIT_S, PROBE_CANCEL_WAIT, PROBE_WAIT, UNANSWERED_ALWAYS, World,
  fake_charliebot, leftover_warning, replace_charliebot, repo_switch, step_target_sha,
  write_behavior,
};

const DELEGATE: &str = "POST /api/internal/delegate";
const DELEGATION_CANCEL: &str = "POST /api/sessions/delegation-child/runs/task-run/cancel";
const DELEGATION_ARCHIVE: &str = "POST /api/sessions/delegation-session/archive";
/// Stand-in worktree entries after the clone's listing: about 250 KB, more than a 64 KiB pipe buffer and the bytes one
/// grep read takes, so a grep that quits at its first match leaves the listing's writer with more to write.
const LONG_LISTING_ENTRIES: usize = 2000;

/// The switch to the new release: the old release started on a pane, the new release's stand-in `behavior`,
/// and the switch run to the new release.
fn switch_to_new_release(world: &mut World, behavior: &[(&str, Value)]) -> Run {
  let pane = world.start_pane();
  world.start_server(&pane);
  let new_sha = world.new_sha.clone();
  write_behavior(&world.releases.join(&new_sha), behavior);
  world.switch(&["rust", &new_sha])
}

/// What the check left in the clone: a worktree beyond the clone or a branch beyond main. A switch leaves the clone on
/// a detached HEAD, which `git branch` lists as a pseudo-branch, so that line is not a leftover.
fn task_left_behind(world: &World) -> Vec<String> {
  world.left_behind().into_iter().filter(|item| !item.starts_with("(HEAD detached")).collect()
}

/// The requests the stand-in of the `sha` release served past its version probe, as its calls.log lists them.
fn release_calls(world: &World, sha: &str) -> Vec<String> {
  fs::read_to_string(world.releases.join(sha).join("calls.log"))
    .expect("the release's calls.log")
    .lines()
    .map(String::from)
    .collect()
}

/// The exact task spec in the switch's delegate body, through the validator the server's delegate route applies. The
/// check runs in the default test lane, so a change to the validator or to the probe fails there, not at a switch.
#[test]
fn test_delegation_task_spec_passes_the_delegate_validator() {
  let sandbox = Sandbox::new();
  let env = sandbox.env();
  let repo = harness::repo_root();
  let snippet = r#"source "$1" rust "$2" &&
HELPER_BIN="$3" &&
CHECK_SESSION=spec-session &&
CHECK_BACKEND=spec-backend &&
REPO_ROOT="$4" &&
delegation_body"#;
  let mut command = harness::command("bash", &env);
  command
    .args(["-c", snippet, "bash"])
    .arg(repo_switch())
    .arg(step_target_sha())
    .arg(fake_charliebot())
    .arg(&repo);
  let run = harness::run(&mut command);

  assert_eq!(run.code, 0, "{}", run.describe());
  let body: Value = serde_json::from_str(&run.stdout).expect("the delegation body is JSON");
  let spec = body
    .get(charliebot_tasks::routes::DELEGATE_DESCRIPTION_FIELD)
    .and_then(Value::as_str)
    .expect("the delegation body carries its task spec");
  charliebot_tasks::expected_outputs::validate(spec, repo.to_str()).unwrap();
}

#[test]
fn test_listing_read_past_the_wait_end_reports_the_wait_not_an_answer() {
  // A poll's top check passes just before the wait's end, and the listing's own clock read falls past it. The request
  // is then never sent, so the read reports the wait's end (2), not a bad answer.
  let sandbox = Sandbox::new();
  let env = sandbox.env();
  let snippet = r#"source "$1" rust "$2" &&
CHECK_LABEL=delegation &&
CHECK_SESSION=delegation-child &&
CHECK_START=0 &&
CHECK_END=1000000 &&
check_clock() { echo 1000001; } &&
check_read_run
echo "read returned $?""#;
  let mut command = harness::command("bash", &env);
  command.args(["-c", snippet, "bash"]).arg(repo_switch()).arg(step_target_sha());
  let run = harness::run(&mut command);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stdout.contains("the wait ended, no request sent"), "{}", run.describe());
  assert_eq!(run.stdout.lines().last(), Some("read returned 2"), "{}", run.describe());
}

#[test]
fn test_probe_reads_the_bootstrap_after_a_success_that_ends_at_the_wait_end() {
  // The run's listing answers success before the wait's end, and the clock passes the end at
  // that answer, so the bootstrap read starts after the end. The read has its own short limit:
  // its answer counts and the probe passes. The parsing of the run's fields and of the message
  // count is stubbed. The clock and the answers are the test's.
  let sandbox = Sandbox::new();
  let env = sandbox.env();
  let snippet = r#"source "$1" rust "$2" &&
CHECK_LABEL=probe && CHECK_SESSION=probe-session && CHECK_START=0 && CHECK_END=1000000 &&
CHECK_OUTPUTS=0 && late=0 &&
check_clock() { if [ "$late" = 1 ]; then echo 1000001; else echo 999999; fi; } &&
api() { case "$2" in */runs*) late=1 ;; esac; API_STATUS=200; } &&
newest_run_fields() { printf 'run-1\x1fsuccess'; } &&
assistant_messages() { echo 1; } &&
probe_wait_output
echo "probe returned $?""#;
  let mut command = harness::command("bash", &env);
  command.args(["-c", snippet, "bash"]).arg(repo_switch()).arg(step_target_sha());
  let run = harness::run(&mut command);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(run.stdout.lines().last(), Some("probe returned 0"), "{}", run.describe());
}

#[test]
fn test_success_read_keeps_the_wait_while_the_wait_has_time_left() {
  // The run ended in success with the wait far from its end, and the bootstrap answers only six
  // seconds after the success. The wait's end still stops nothing here, so the read keeps the
  // wait and its answer counts. The short limit only extends a read the wait's end would stop.
  // The clock is the test's, so the retry's real poll sleep is skipped; `api` moves the clock.
  let sandbox = Sandbox::new();
  let env = sandbox.env();
  let snippet = r#"source "$1" rust "$2" &&
CHECK_LABEL=probe && CHECK_SESSION=probe-session && CHECK_START=0 && CHECK_END=150000000 &&
CHECK_STATE=success && CHECK_OUTPUTS=0 && now=10000000 &&
API_CURL_EXIT=28 && API_CURL_ERROR=timeout &&
check_clock() { echo "$now"; } && check_sleep() { :; } &&
api() { now=$((now + 1000000)); if [ "$now" -ge 16000000 ]; then
  API_STATUS=200; else API_STATUS=000; fi; } &&
assistant_messages() { echo 1; } &&
check_read_outputs
echo "read returned $?""#;
  let mut command = harness::command("bash", &env);
  command.args(["-c", snippet, "bash"]).arg(repo_switch()).arg(step_target_sha());
  let run = harness::run(&mut command);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(run.stdout.lines().last(), Some("read returned 0"), "{}", run.describe());
}

#[test]
fn test_check_api_logs_the_wait_end_for_a_request_that_is_not_sent() {
  // The wait ended before the request. No request is sent, the status is 000, and the log names
  // the wait's end, not a request that got no answer.
  let sandbox = Sandbox::new();
  let env = sandbox.env();
  let snippet = r#"source "$1" rust "$2" &&
CHECK_LABEL=probe && CHECK_SESSION=probe-session && CHECK_RUN=run-1 && CHECK_START=0 &&
check_clock() { echo 1000001; } &&
api() { echo "a request was sent to $2"; API_STATUS=200; } &&
check_api 1000000 GET /api/sessions/probe-session/bootstrap ""
echo "status $API_STATUS""#;
  let mut command = harness::command("bash", &env);
  command.args(["-c", snippet, "bash"]).arg(repo_switch()).arg(step_target_sha());
  let run = harness::run(&mut command);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stdout.contains(concat!(
      "probe: GET /api/sessions/probe-session/bootstrap: the wait ended, no request sent ",
      "session=probe-session run=run-1 elapsed=1s\n",
    )),
    "{}",
    run.describe()
  );
  assert!(!run.stdout.contains("got no answer"), "{}", run.describe());
  assert!(!run.stdout.contains("a request was sent"), "{}", run.describe());
  assert_eq!(run.stdout.lines().last(), Some("status 000"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_delegation_names_curls_exit_and_error_for_a_listing_with_no_answer() {
  // The delegated session's first listing gets no answer: the stand-in closes the connection, so curl exits 52. The log
  // names that exit and its error text, and the retry answers, so the check passes.
  let world = World::new();
  let (run, _calls) = world.delegation_check(&[
    ("task_state", json!("success")),
    ("worktree", json!("created")),
    ("first_command", json!("ok")),
    ("unanswered_route", json!("delegated_runs")),
    ("unanswered_count", json!(1)),
  ]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stdout.contains("got no answer (curl exit 52: Empty reply from server)"),
    "{}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn test_delegation_listing_that_never_answers_reports_the_wait_end() {
  // The delegated session's listing gets no answer for the whole wait. The check reports that its run did not end
  // within the wait, not a bad answer to the listing, and the check fails. The cleanup's run listing on the same
  // route gets no answer either, so its retry wait is shortened as well.
  let mut world = World::new();
  world.expire_wait(DELEGATION_WAIT);
  world.expire_wait(PROBE_CANCEL_WAIT);
  let (run, calls) = world.delegation_check(&[
    ("task_state", json!("running")),
    ("unanswered_route", json!("delegated_runs")),
    ("unanswered_count", json!(UNANSWERED_ALWAYS)),
  ]);
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    run.stdout.contains(&format!("run task-run did not end within {EXPIRING_WAIT_S}s")),
    "{}",
    run.describe()
  );
  assert!(!run.stdout.contains("answered 000"), "{}", run.describe());
  assert_eq!(calls.last(), Some(&DELEGATION_ARCHIVE.to_string()), "{calls:?}");
}

#[test]
#[ignore = "integration"]
fn test_delegation_passes_when_the_run_succeeds_and_its_worktree_exists() {
  let world = World::new();

  let (run, calls) = world.delegation_check(&[
    ("task_state", json!("success")),
    ("worktree", json!("created")),
    ("first_command", json!("ok")),
  ]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stdout.contains("delegation: passed: run task-run ended success; worktree "),
    "{}",
    run.describe()
  );
  // Both sessions the check creates name the backend `backends.calls.probe` of the home's config: the parent session's
  // create, and the delegate request the child session's run takes.
  assert_eq!(
    world.fake_server_bodies(),
    vec!["create claude-opus", "delegate claude-opus"],
    "{}",
    run.describe()
  );
  assert_eq!(calls.iter().filter(|call| **call == DELEGATE).count(), 1, "{calls:?}");
  // A run that ended needs no stop.
  assert!(!calls.iter().any(|call| call.ends_with("/cancel")), "{calls:?}");
  assert_eq!(calls.last(), Some(&DELEGATION_ARCHIVE.to_string()), "{calls:?}");
  // No live run uses the worktree, so the removal reads the session's runs, then removes the worktree and its branch.
  assert!(
    run
      .stdout
      .contains("delegation: removed the worktree and branch of the task session=delegation-child run=task-run"),
    "{}",
    run.describe()
  );
  assert_eq!(world.left_behind(), Vec::<String>::new(), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_delegation_passes_on_a_devin_print_export_event_log() {
  // The 12-19 incident's log shape: a devin run's flat tool rows carry the exec call's workdir, which the check
  // reads as the first command's cwd.
  let world = World::new();

  let (run, calls) = world.delegation_check(&[
    ("task_state", json!("success")),
    ("worktree", json!("created")),
    ("first_command", json!("ok")),
    ("first_command_shape", json!("devin-export")),
  ]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stdout.contains("delegation: passed: run task-run ended success; worktree "),
    "{}",
    run.describe()
  );
  assert_eq!(calls.last(), Some(&DELEGATION_ARCHIVE.to_string()), "{calls:?}");
  assert_eq!(world.left_behind(), Vec::<String>::new(), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_delegation_passes_on_a_devin_acp_event_log() {
  // The ACP rows carry no workdir, so the check falls back to the run's worktree for the first command's cwd.
  let world = World::new();

  let (run, calls) = world.delegation_check(&[
    ("task_state", json!("success")),
    ("worktree", json!("created")),
    ("first_command", json!("ok")),
    ("first_command_shape", json!("devin-acp")),
  ]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stdout.contains("delegation: passed: run task-run ended success; worktree "),
    "{}",
    run.describe()
  );
  assert_eq!(calls.last(), Some(&DELEGATION_ARCHIVE.to_string()), "{calls:?}");
  assert_eq!(world.left_behind(), Vec::<String>::new(), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_delegation_keeps_the_worktree_and_branch_when_a_failover_run_starts_before_the_removal() {
  // The 11-23 case: the task's run failed, the check's clear pass found no live run, and then the server started a
  // failover run for the same task in the task's worktree. The removal reads the session's runs again, finds that run
  // live, and keeps the worktree and the branch it names. The check neither stops that run nor removes its worktree.
  let world = World::new();

  let (run, calls) = world.delegation_check(&[
    ("task_state", json!("success")),
    ("worktree", json!("created")),
    ("first_command", json!("ok")),
    ("failover_after_clear", json!("running")),
  ]);

  let worktree =
    world.home.join("worktrees/task-switch-check").canonicalize().expect("the kept worktree");
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stdout.contains(&format!(
      "delegation: kept the worktree {} and its branch charliebot/task-switch-check: run failover-run is live \
       session=delegation-child run=failover-run",
      worktree.display()
    )),
    "{}",
    run.describe()
  );
  assert!(
    !run.stdout.contains("removed the worktree and branch of the task"),
    "{}",
    run.describe()
  );
  assert_eq!(
    world.left_behind(),
    vec![format!("worktree {}", worktree.display()), "charliebot/task-switch-check".to_string()],
    "{}",
    run.describe()
  );
  assert!(!calls.iter().any(|call| call.ends_with("/cancel")), "{calls:?}");
  assert_eq!(calls.last(), Some(&DELEGATION_ARCHIVE.to_string()), "{calls:?}");
}

#[test]
#[ignore = "integration"]
fn test_delegation_removes_nothing_when_the_live_run_state_cannot_be_read() {
  // The removal's read of the session's runs fails after the clear pass. The removal is retried within the cleanup's
  // wait, then left over and named: the check keeps its verdict. The worktree and its branch stay in place, because no
  // removal may follow a read that did not answer.
  let mut world = World::new();
  world.expire_wait(PROBE_CANCEL_WAIT);

  let (run, calls) = world.delegation_check(&[
    ("task_state", json!("success")),
    ("worktree", json!("created")),
    ("first_command", json!("ok")),
    ("failover_after_clear", json!("unreadable")),
  ]);

  let worktree = world
    .home
    .join("worktrees/task-switch-check")
    .canonicalize()
    .expect("the worktree left in place");
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stdout.contains(
      "delegation: listing the runs answered 500 before the removal; removed nothing session=delegation-child"
    ),
    "{}",
    run.describe()
  );
  assert!(
    run.stdout.contains(&leftover_warning("stop and worktree removal", "delegation-child")),
    "{}",
    run.describe()
  );
  assert!(
    !run.stdout.contains("removed the worktree and branch of the task"),
    "{}",
    run.describe()
  );
  assert_eq!(
    world.left_behind(),
    vec![format!("worktree {}", worktree.display()), "charliebot/task-switch-check".to_string()],
    "{}",
    run.describe()
  );
  assert_eq!(calls.last(), Some(&DELEGATION_ARCHIVE.to_string()), "{calls:?}");
}

#[test]
#[ignore = "integration"]
fn test_delegation_removes_nothing_when_the_live_run_state_is_not_a_runs_page() {
  // The removal's read answers 200 with a body that is not a runs page. The check cannot tell whether a run is live,
  // so the removal is retried within the cleanup's wait, then left over and named, and the worktree and its branch stay
  // in place.
  let mut world = World::new();
  world.expire_wait(PROBE_CANCEL_WAIT);

  let (run, calls) = world.delegation_check(&[
    ("task_state", json!("success")),
    ("worktree", json!("created")),
    ("first_command", json!("ok")),
    ("failover_after_clear", json!("garbled")),
  ]);

  let worktree = world
    .home
    .join("worktrees/task-switch-check")
    .canonicalize()
    .expect("the worktree left in place");
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run
      .stdout
      .contains("delegation: could not read the runs' states before the removal; removed nothing"),
    "{}",
    run.describe()
  );
  assert!(
    run.stdout.contains(&leftover_warning("stop and worktree removal", "delegation-child")),
    "{}",
    run.describe()
  );
  assert!(
    !run.stdout.contains("removed the worktree and branch of the task"),
    "{}",
    run.describe()
  );
  assert_eq!(
    world.left_behind(),
    vec![format!("worktree {}", worktree.display()), "charliebot/task-switch-check".to_string()],
    "{}",
    run.describe()
  );
  assert_eq!(calls.last(), Some(&DELEGATION_ARCHIVE.to_string()), "{calls:?}");
}

#[test]
#[ignore = "integration"]
fn test_delegation_passes_when_its_worktree_is_early_in_a_listing_past_a_pipe_buffer() {
  // The run ended success with a command-ok first result in its worker worktree. That worktree is the clone's second
  // listed entry, followed by a tail longer than a pipe buffer, so the check's grep finds its match early in the
  // listing and the process that writes the listing still has output left when grep quits.
  let world = World::new();

  let (run, _calls) = world.delegation_check_with_listing(
    &[
      ("task_state", json!("success")),
      ("worktree", json!("created")),
      ("first_command", json!("ok")),
    ],
    LONG_LISTING_ENTRIES,
    true,
  );

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stdout.contains("delegation: passed: run task-run ended success; worktree "),
    "{}",
    run.describe()
  );
  assert_eq!(world.left_behind(), Vec::<String>::new(), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_delegation_fails_when_its_worktree_is_not_listed_in_a_listing_past_a_pipe_buffer() {
  // The same long listing without the clone's own entries: the first command's worktree is not in the listing, so a
  // command that ran in it does not pass the check.
  let world = World::new();

  let (run, calls) = world.delegation_check_with_listing(
    &[
      ("task_state", json!("success")),
      ("worktree", json!("created")),
      ("first_command", json!("ok")),
    ],
    LONG_LISTING_ENTRIES,
    false,
  );

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    run
      .stdout
      .contains("delegation: step run failed: run task-run ended success; its first tool result was command-ok in "),
    "{}",
    run.describe()
  );
  assert_eq!(calls.last(), Some(&DELEGATION_ARCHIVE.to_string()), "{calls:?}");
  assert_eq!(world.left_behind(), Vec::<String>::new(), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_delegation_fails_when_the_run_succeeds_after_its_first_command_failed() {
  // Every shell call of a run can error while the run itself ends success. The check passes on a command that ran, so
  // a run that ends success needs its first command to have passed too.
  let world = World::new();

  let (run, calls) = world.delegation_check(&[
    ("task_state", json!("success")),
    ("worktree", json!("created")),
    ("first_command", json!("failed")),
  ]);

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    run.stdout.contains(
      "delegation: step run failed: run task-run ended success; its first tool result was command-failed in "
    ),
    "{}",
    run.describe()
  );
  assert_eq!(calls.last(), Some(&DELEGATION_ARCHIVE.to_string()), "{calls:?}");
  assert_eq!(world.left_behind(), Vec::<String>::new(), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_delegation_fails_when_the_run_succeeds_and_its_command_prints_nothing() {
  // A command that runs and prints nothing does not show that the shell returns output, so the check does not pass.
  let world = World::new();

  let (run, calls) = world.delegation_check(&[
    ("task_state", json!("success")),
    ("worktree", json!("created")),
    ("first_command", json!("ok-no-output")),
  ]);

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    run.stdout.contains(
      "delegation: step run failed: run task-run ended success; its first tool result was command-no-output in "
    ),
    "{}",
    run.describe()
  );
  assert_eq!(calls.last(), Some(&DELEGATION_ARCHIVE.to_string()), "{calls:?}");
  assert_eq!(world.left_behind(), Vec::<String>::new(), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_delegation_fails_when_the_running_task_first_command_prints_nothing() {
  // The run is still going, so the check waits for a command that passes. One that printed nothing never passes.
  let mut world = World::new();
  world.expire_wait(DELEGATION_WAIT);
  let run = switch_to_new_release(
    &mut world,
    &[("task_state", json!("running")), ("first_command", json!("ok-no-output"))],
  );

  assert_eq!(run.code, 2, "{}", world.report(&run));
  assert!(
    world.report(&run).contains(&format!(
      "delegation: step run failed: run task-run did not end within {EXPIRING_WAIT_S}s; its first tool result was command-no-output in "
    )),
    "{}",
    world.report(&run)
  );
  world.assert_untouched();
  assert_eq!(task_left_behind(&world), Vec::<String>::new(), "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_delegation_fails_when_the_run_succeeds_without_a_tool_call() {
  // A run that ends success without calling a tool shows nothing about the shell, so the check does not pass on it.
  let world = World::new();

  let (run, calls) = world.delegation_check(&[
    ("task_state", json!("success")),
    ("worktree", json!("created")),
    ("first_command", json!("none")),
  ]);

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    run.stdout.contains(
      "delegation: step run failed: run task-run ended success; backend fake-backend's event log holds no first-command \
       cwd or no tool result"
    ),
    "{}",
    run.describe()
  );
  assert_eq!(calls.last(), Some(&DELEGATION_ARCHIVE.to_string()), "{calls:?}");
  assert_eq!(world.left_behind(), Vec::<String>::new(), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_delegation_fails_with_the_run_error_and_leaves_nothing_behind() {
  let world = World::new();
  let error =
    "RuntimeError: git worktree add timed out after 0.3s for charliebot/task-switch-check";

  let (run, calls) = world.delegation_check(&[
    ("task_state", json!("failed")),
    ("worktree", json!("missing")),
    ("task_error", json!(error)),
  ]);

  assert_eq!(run.code, 1, "{}", run.describe());
  let failed =
    format!("delegation: step run failed: run task-run ended failed; the server's error: {error}");
  assert!(run.stdout.contains(&failed), "{}", run.describe());
  assert_eq!(calls.last(), Some(&DELEGATION_ARCHIVE.to_string()), "{calls:?}");
  assert_eq!(world.left_behind(), Vec::<String>::new(), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_delegation_refused_by_the_server_names_the_server_answer() {
  let world = World::new();

  let (run, calls) = world.delegation_check(&[("delegate", json!("refused"))]);

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    run.stdout.contains("delegation: step delegate failed: the server answered 400:"),
    "{}",
    run.describe()
  );
  assert!(run.stdout.contains("backend router failed"), "{}", run.describe());
  assert_eq!(calls.last(), Some(&DELEGATION_ARCHIVE.to_string()), "{calls:?}");
  assert_eq!(world.left_behind(), Vec::<String>::new(), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_delegation_times_out_then_stops_the_run_and_removes_its_worktree() {
  let mut world = World::new();
  world.expire_wait(DELEGATION_WAIT);

  let (run, calls) = world.delegation_check(&[
    ("task_state", json!("running")),
    ("worktree", json!("created")),
    ("first_command", json!("none")),
    ("cancel", json!("settles")),
  ]);

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    run.stdout.contains(&format!(
      "delegation: step run failed: run task-run did not end within {EXPIRING_WAIT_S}s"
    )),
    "{}",
    run.describe()
  );
  assert!(calls.contains(&DELEGATION_CANCEL.to_string()), "{calls:?}");
  assert_eq!(calls.last(), Some(&DELEGATION_ARCHIVE.to_string()), "{calls:?}");
  assert_eq!(world.left_behind(), Vec::<String>::new(), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_switch_switches_back_and_exits_2_when_the_delegation_check_fails_on_the_server_side() {
  // A failed delegation check takes the path of a failed probe turn, so the switch switches back.
  let mut world = World::new();
  let pid = world.spawn_live();

  let run = world.switch_forward(pid, "", "return 1");

  assert_eq!(run.code, 2, "{}", world.report(&run));
  assert!(world.root().join("restored").exists(), "{}", world.report(&run));
  assert!(
    run.stdout.contains("switch back: the delegation check failed"),
    "{}",
    world.report(&run)
  );
  assert!(!run.stdout.contains("SWITCH COMPLETE"), "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_switch_passes_the_delegation_when_the_answered_run_ends_success_without_a_stop() {
  // The shape of the interrupted delegation runs of 2026-12-04 to 12-11 (INC-010, INC-016, INC-040): the worker's first
  // command succeeds in its worktree, and the run then ends success on its own. The check used to pass on that command
  // and stop the run, which the server archived as interrupted and reported to the check's parent.
  let mut world = World::new();
  let run = switch_to_new_release(
    &mut world,
    &[("task_state", json!("running")), ("first_command", json!("ok"))],
  );

  assert_eq!(run.code, 0, "{}", world.report(&run));
  let new_sha = world.new_sha.clone();
  assert!(
    !release_calls(&world, &new_sha).contains(&DELEGATION_CANCEL.to_string()),
    "{}",
    world.report(&run)
  );
  assert!(
    world.report(&run).contains("delegation: passed: run task-run ended success; worktree "),
    "{}",
    world.report(&run)
  );
  assert!(world.serves_release(&new_sha), "{}", world.report(&run));
  assert_eq!(task_left_behind(&world), Vec::<String>::new(), "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_delegation_fails_and_stops_the_run_when_its_answered_run_does_not_end_within_the_wait() {
  // The worker's first command succeeds, then the run stays open. The check does not pass on the command: it fails at
  // its wait's bound, and the cleanup stops the run and removes its worktree.
  let mut world = World::new();
  world.expire_wait(DELEGATION_WAIT);

  let (run, calls) = world.delegation_check(&[
    ("task_state", json!("running")),
    ("worktree", json!("created")),
    ("first_command", json!("ok")),
    ("task_settles", json!(false)),
    ("cancel", json!("settles")),
  ]);

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    run.stdout.contains(&format!(
      "delegation: step run failed: run task-run did not end within {EXPIRING_WAIT_S}s; its first tool result was command-ok in "
    )),
    "{}",
    run.describe()
  );
  assert!(!run.stdout.contains("passed:"), "{}", run.describe());
  assert!(calls.contains(&DELEGATION_CANCEL.to_string()), "{calls:?}");
  assert_eq!(calls.last(), Some(&DELEGATION_ARCHIVE.to_string()), "{calls:?}");
  assert_eq!(world.left_behind(), Vec::<String>::new(), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_delegation_fails_when_the_run_ends_success_with_no_assistant_message() {
  // The run ends success and its first command passed, but its session holds no assistant message. The check fails on
  // the missing message, and the cleanup removes the worktree and archives the session.
  let world = World::new();
  let (run, calls) = world.delegation_check(&[
    ("task_state", json!("success")),
    ("first_command", json!("ok")),
    ("task_assistant_messages", json!(0)),
  ]);

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    run.stdout.contains(
      "delegation: step run failed: run task-run ended success with no assistant message"
    ),
    "{}",
    run.describe()
  );
  assert!(!run.stdout.contains("passed:"), "{}", run.describe());
  assert_eq!(calls.last(), Some(&DELEGATION_ARCHIVE.to_string()), "{calls:?}");
  assert_eq!(world.left_behind(), Vec::<String>::new(), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_switch_switches_back_when_the_first_tool_result_is_a_failed_command() {
  // A command that errored is not a pass, even though the run goes on. The check fails at its wait's end.
  let mut world = World::new();
  world.expire_wait(DELEGATION_WAIT);
  let run = switch_to_new_release(
    &mut world,
    &[("task_state", json!("running")), ("first_command", json!("failed"))],
  );

  assert_eq!(run.code, 2, "{}", world.report(&run));
  assert!(
    world.report(&run).contains(&format!(
      "delegation: step run failed: run task-run did not end within {EXPIRING_WAIT_S}s; its first tool result was command-failed in "
    )),
    "{}",
    world.report(&run)
  );
  world.assert_untouched();
  assert_eq!(task_left_behind(&world), Vec::<String>::new(), "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_switch_switches_back_when_the_first_tool_result_is_not_a_command() {
  // A first tool result from another tool is not a command, so the check does not pass on it either.
  let mut world = World::new();
  world.expire_wait(DELEGATION_WAIT);
  let run = switch_to_new_release(
    &mut world,
    &[("task_state", json!("running")), ("first_command", json!("not-command"))],
  );

  assert_eq!(run.code, 2, "{}", world.report(&run));
  assert!(
    world.report(&run).contains(&format!(
      "delegation: step run failed: run task-run did not end within {EXPIRING_WAIT_S}s; its first tool result was not-command in "
    )),
    "{}",
    world.report(&run)
  );
  world.assert_untouched();
}

#[test]
#[ignore = "integration"]
fn test_switch_switches_back_when_the_run_makes_no_tool_call_and_names_its_backend() {
  // A worker that never calls a tool leaves its log without a result, so the check names the backend whose log that is.
  let mut world = World::new();
  world.expire_wait(DELEGATION_WAIT);
  let run = switch_to_new_release(
    &mut world,
    &[("task_state", json!("running")), ("first_command", json!("none"))],
  );

  assert_eq!(run.code, 2, "{}", world.report(&run));
  assert!(
    world.report(&run).contains(&format!(
      "delegation: step run failed: run task-run did not end within {EXPIRING_WAIT_S}s; backend fake-backend's event \
       log holds no first-command cwd or no tool result"
    )),
    "{}",
    world.report(&run)
  );
  world.assert_untouched();
}

/// One gateway failure as a run's error event names it: the class the release decision keeps without a switch back.
const GATEWAY_ERROR: &str = "litellm.BadGatewayError: Bad Gateway while calling the model endpoint";

/// One agent failure before its model call, as the slice's refusal names it: the server's own class.
pub(super) const SPAWN_ERROR: &str = "master_cc_crashed: session cgroup slice charliebot-agents.slice cannot enable cpu for its children";

/// One usage-quota refusal, as the model service's own error message names it: the model side's class.
const USAGE_QUOTA_ERROR: &str = concat!(
  "Error: Agent error: Your weekly usage quota has been exhausted. ",
  "Visit https://app.devin.ai/settings/usage to purchase on-demand usage or turn on auto-reload.: ",
  "{ \"cognition.ai/errorKind\": \"resource_exhausted\", \"cognition.ai/retryable\": true }"
);

#[test]
fn test_model_side_error_distinguishes_usage_quota_from_host_failures() {
  check_model_errors(true);
}

#[test]
#[ignore = "integration"]
fn delegation_follows_worker_quota_but_stops_at_a_host_error() {
  let sandbox = Sandbox::new();
  let mut command = harness::command("bash", &sandbox.env());
  command
    .args([
      "-c",
      r#"source "$1" rust "$2" || exit
HELPER_BIN=$3 HOME_DIR=$4 WORK=$4 CHECK_SESSION=child CHECK_LABEL=delegation
CHECK_START=0 CHECK_END=5 CHECK_MODEL_ERROR=0 poll=0
check_clock() { echo "$poll"; }
check_sleep() { :; }
check_read_run() {
  poll=$((poll + 1))
  CHECK_RUN=r$poll CHECK_STATE=failed
}
run_error() {
  if [[ $CHECK_RUN == r1 ]]; then
    echo "Your AI credits balance is too low to continue."
  else
    echo "Disk quota exceeded"
  fi
}
check_read_attempt || exit 1
check_note_model_error "$CHECK_STATE" || exit 1
[[ $CHECK_RUN == r2 && $CHECK_MODEL_ERROR == 0 ]]"#,
      "bash",
    ])
    .arg(repo_switch())
    .arg(step_target_sha())
    .arg(fake_charliebot())
    .arg(sandbox.dir("home"));
  let run = harness::run(&mut command);
  assert_eq!(run.code, 0, "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn delegation_reads_the_quota_refusal_that_only_the_run_record_holds() {
  // A rejected rate_limit_event ends a worker with no error event: the server records its text on the run alone.
  let sandbox = Sandbox::new();
  let home = sandbox.dir("home");
  let run_dir = home.join("sessions/child/data/runs/r1");
  fs::create_dir_all(&run_dir).unwrap();
  fs::write(run_dir.join("events.jsonl"), "{\"type\":\"rate_limit_event\"}\n").unwrap();
  let record = json!({
    "id":"r1", "ended_at":"2000-01-01T00:00:00Z", "error":"Rate limited (five_hour), resets at 946684800",
  });
  fs::write(run_dir.join("metadata.json"), record.to_string()).unwrap();
  let mut command = harness::command("bash", &sandbox.env());
  command
    .args([
      "-c",
      r#"source "$1" rust "$2" || exit
HELPER_BIN=$3 HOME_DIR=$4 WORK=$4 CHECK_SESSION=child CHECK_LABEL=delegation
CHECK_START=0 CHECK_END=5 CHECK_MODEL_ERROR=0 poll=0
check_clock() { echo "$poll"; }
check_sleep() { :; }
check_read_run() {
  poll=$((poll + 1))
  CHECK_RUN=r$poll CHECK_STATE=failed
  (( poll == 1 )) || CHECK_STATE=success
}
check_read_attempt || exit 1
[[ $CHECK_RUN == r2 && $CHECK_STATE == success ]]"#,
      "bash",
    ])
    .arg(repo_switch())
    .arg(step_target_sha())
    .arg(fake_charliebot())
    .arg(&home);
  let run = harness::run(&mut command);
  assert_eq!(run.code, 0, "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_check_read_attempt_gives_the_model_verdict_when_the_wait_ends_in_the_run_read() {
  // The wait can end while the run list is read: the listing's request is unanswered at the deadline,
  // so check_read_run reports 2. With a spent run already known that end is the same model verdict as
  // the wait's end between reads; with none, or on a read that failed another way, the read's own
  // result stands. The clock and the answers are the test's.
  let sandbox = Sandbox::new();
  let mut command = harness::command("bash", &sandbox.env());
  command
    .args([
      "-c",
      r#"source "$1" rust "$2" || exit
HELPER_BIN=$3 HOME_DIR=$4 WORK=$4 CHECK_SESSION=child CHECK_LABEL=delegation
CHECK_START=0 CHECK_END=100 CHECK_PRIOR_RUN=""
now=0 served=0 good=0 bad=000 page=""
check_clock() { echo "$now"; }
check_sleep() { now=$((now + 60)); }
run_error() { echo "Your AI credits balance is too low to continue."; }
api() {
  served=$((served + 1))
  if [ "$served" -le "$good" ]; then
    API_STATUS=200
    printf '%s' "$page" > "$WORK/body"
  else
    API_STATUS=$bad API_CURL_EXIT=28 API_CURL_ERROR=timeout
    [ "$bad" = 000 ] || printf '%s' '{"detail":"boom"}' > "$WORK/body"
  fi
}
attempt() {
  local label=$1
  served=0 now=0
  CHECK_RUN="" CHECK_STATE="" CHECK_MODEL_ERROR=0 CHECK_ERROR=""
  check_read_attempt
  echo "$label: status=$? model=$CHECK_MODEL_ERROR error=$CHECK_ERROR"
}
page='{"items":[{"id":"r1","state":"failed"}]}'
good=1 bad=000; attempt quota-read
good=0 bad=000; attempt hang-no-spent
good=1 bad=500; attempt error-after-spent"#,
      "bash",
    ])
    .arg(repo_switch())
    .arg(step_target_sha())
    .arg(fake_charliebot())
    .arg(sandbox.dir("work"));
  let run = harness::run(&mut command);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stdout.contains(
      "quota-read: status=1 model=1 error=model quota exhausted, no replacement run within the wait"
    ),
    "{}",
    run.describe()
  );
  assert!(run.stdout.contains("hang-no-spent: status=2 model=0"), "{}", run.describe());
  assert!(run.stdout.contains("error-after-spent: status=1 model=0"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_delegate_request_refused_for_spent_quota_keeps_the_back_run() {
  let sandbox = Sandbox::new();
  let mut command = harness::command("bash", &sandbox.env());
  command
    .args([
      "-c",
      r#"source "$1" rust "$2" || exit
HELPER_BIN=$3 WORK=$4 CHECK_SESSION=parent CHECK_LABEL=delegation CHECK_START=0 CHECK_END=5
check_clock() { echo 0; }
delegation_body() { echo '{}'; }
check_api() { API_STATUS=400; echo "$refusal" > "$WORK/body"; }
refusal='{"detail":"pool probe has no selectable member: - a: quota exhausted"}'
CHARLIEBOT_SWITCH_BACK_RUN=1
run_check delegation_run || exit 1
CHARLIEBOT_SWITCH_BACK_RUN=0
run_check delegation_run && exit 1
refusal='{"detail":"Disk quota exceeded"}' CHARLIEBOT_SWITCH_BACK_RUN=1
run_check delegation_run && exit 1
exit 0"#,
      "bash",
    ])
    .arg(repo_switch())
    .arg(step_target_sha())
    .arg(fake_charliebot())
    .arg(sandbox.dir("work"));
  let run = harness::run(&mut command);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stdout.contains("model quota exhausted"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn model_errors_with_the_pool_classifier() {
  check_model_errors(false);
}

fn check_model_errors(legacy: bool) {
  let sandbox = Sandbox::new();
  let script = harness::repo_root().join("scripts/switch-server.sh");
  let cases = [
    (USAGE_QUOTA_ERROR, true),
    ("errorKind: RESOURCE_EXHAUSTED", true),
    ("Your weekly USAGE QUOTA has been EXHAUSTED", true),
    ("Usage quota exceeded", true),
    ("usage-quota exhausted", true),
    ("Digital service usage quota exceeded", true),
    // The backend pool's own exhaustion text, plain "quota exhausted" and its "quota_error" spelling.
    (
      "pool 'claude-opus-5' has no selectable member:\n- claude-opus-5: quota exhausted, resets at 2026-11-27T08:09+00:00",
      true,
    ),
    (
      "pool 'fast' has no selectable member:\n- claude-code-deepseek-flash: quota_error, recovers at 2026-11-27T03:10+00:00",
      true,
    ),
    ("Disk quota exceeded", false),
    ("Disk usage quota exceeded", false),
    ("EDQUOT: usage quota exceeded", false),
    ("cgroup resource_exhausted", false),
    ("spawn failed: resource_exhausted", false),
    ("git failed: resource_exhausted", false),
    ("git failed: quota exhausted", false),
  ];
  let mut command = harness::command("bash", &sandbox.env());
  command
    .args([
      "-c",
      r#"source "$1" rust "$2" || exit
HELPER_BIN=$3
if [[ $4 == true ]]; then helper() { return 2; }; fi
shift 4
for error; do
  model_side_error "$error"
  printf '%s\n' "$?"
done"#,
      "bash",
    ])
    .arg(&script)
    .arg("a".repeat(40))
    .arg(fake_charliebot())
    .arg(legacy.to_string());
  for &(error, _) in &cases {
    command.arg(error);
  }
  let run = harness::run(&mut command);
  assert_eq!(run.code, 0, "{}", run.describe());
  let statuses: Vec<&str> = run.stdout.lines().collect();
  assert_eq!(statuses.len(), cases.len(), "{}", run.describe());
  let case_statuses = cases.iter().zip(statuses);
  for ((error, model_side), status) in case_statuses {
    assert_eq!(status.parse::<i32>().unwrap() == 0, *model_side, "{error}: {}", run.describe());
  }
}

/// The check's read waits for a dispatch error that lands after its run finished: the first read finds no error,
/// the stub writes one, and the next read, after the script's real poll sleep, finds it. The wait is a real sleep,
/// and each read starts its log readers as processes, so the test runs in Integration.
#[test]
#[ignore = "integration"]
fn test_check_note_model_error_waits_for_dispatch_error_after_run_finishes() {
  let sandbox = Sandbox::new();
  let home = sandbox.dir("home");
  let work = sandbox.dir("work");
  let data = home.join("sessions/session/data");
  fs::create_dir_all(&data).expect("the session data directory");
  let events = data.join("chat_events.jsonl");
  fs::write(&events, "").expect("the initially empty session event log");
  sandbox.stub(
    "tac",
    r#"
/usr/bin/tac "$@"
if [ ! -e "$WORK/chat-event-appended" ]; then
  touch "$WORK/chat-event-appended"
  printf '%s\n' '{"type":"assistant_error","content":"quota exhausted"}' >> "$1"
fi
"#,
  );

  let mut env = sandbox.env();
  env.insert("CHARLIEBOT_HOME".to_string(), home.display().to_string());
  env.insert("WORK".to_string(), work.display().to_string());
  let script = harness::repo_root().join("scripts/switch-server.sh");
  let mut command = harness::command("bash", &env);
  command
    .args([
      "-c",
      r#"source "$1" rust "$2" || exit
helper() {
  case "$1" in
    run-error) return 0 ;;
    spent-quota) return 2 ;;
    json-field)
      case "$3" in
        type) cut -d '"' -f4 "$2" ;;
        content) cut -d '"' -f8 "$2" ;;
        *) return 1 ;;
      esac
      ;;
    *) return 1 ;;
  esac
}
CHECK_LABEL=probe_turn
CHECK_SESSION=session
CHECK_RUN=run
CHECK_MODEL_ERROR=0
check_note_model_error failed || exit
printf '%s\n%s\n' "$CHECK_MODEL_ERROR" "$CHECK_ERROR""#,
      "bash",
    ])
    .arg(&script)
    .arg("a".repeat(40));

  let run = harness::run(&mut command);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(run.stdout, "1\nquota exhausted\n", "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_switch_switches_back_when_the_model_fails_the_delegation_twice() {
  // The delegation run ends failed with a gateway error: a model-side failure. The check is retried once, the retry
  // fails the same way, and the switch switches back, because a release goes live only when every check passes.
  let mut world = World::new();
  let run = switch_to_new_release(
    &mut world,
    &[
      ("task_state", json!("failed")),
      ("worktree", json!("missing")),
      ("task_error", json!(GATEWAY_ERROR)),
    ],
  );

  assert_eq!(run.code, 2, "{}", world.report(&run));
  let report = world.report(&run);
  assert!(report.contains("delegation_check: model-side error on attempt 1"), "{report}");
  assert!(
    report.contains(&format!(
      "delegation_check: model-side error on both attempts ({GATEWAY_ERROR}); the switch switches back"
    )),
    "{report}"
  );
  assert!(report.contains("switch back: the delegation check failed"), "{report}");
  assert!(
    report.contains(&format!("switched back: rust {} serves port {}", world.old_sha, world.port)),
    "{report}"
  );
  assert_eq!(
    release_calls(&world, &world.new_sha).iter().filter(|call| **call == DELEGATE).count(),
    2,
    "{report}"
  );
  world.assert_untouched();
  assert_eq!(task_left_behind(&world), Vec::<String>::new(), "{report}");
}

#[test]
#[ignore = "integration"]
fn test_switch_switches_back_when_the_model_service_reports_usage_quota_exhaustion_twice() {
  // The model service's usage-quota refusal is a model-side failure. The check is retried once, and the same refusal
  // on the retry switches back.
  let mut world = World::new();
  world.expire_wait(DELEGATION_WAIT);
  let run = switch_to_new_release(
    &mut world,
    &[
      ("task_state", json!("failed")),
      ("worktree", json!("missing")),
      ("task_error", json!(USAGE_QUOTA_ERROR)),
    ],
  );

  assert_eq!(run.code, 2, "{}", world.report(&run));
  let report = world.report(&run);
  assert!(report.contains("delegation_check: model-side error on attempt 1"), "{report}");
  assert!(report.contains("delegation_check: model-side error on both attempts"), "{report}");
  assert_eq!(
    release_calls(&world, &world.new_sha).iter().filter(|call| **call == DELEGATE).count(),
    2,
    "{report}"
  );
  world.assert_untouched();
  assert_eq!(task_left_behind(&world), Vec::<String>::new(), "{report}");
}

#[test]
#[ignore = "integration"]
fn test_switch_switches_back_when_the_delegation_run_fails_before_its_model_call() {
  // The same shape of failure with the agent's own error text: the server's class, so the switch switches back.
  let mut world = World::new();
  let run = switch_to_new_release(
    &mut world,
    &[
      ("task_state", json!("failed")),
      ("worktree", json!("missing")),
      ("task_error", json!(SPAWN_ERROR)),
    ],
  );

  assert_eq!(run.code, 2, "{}", world.report(&run));
  let report = world.report(&run);
  assert!(report.contains("switch back: the delegation check failed"), "{report}");
  assert!(
    report.contains(&format!("switched back: rust {} serves port {}", world.old_sha, world.port)),
    "{report}"
  );
  world.assert_untouched();
  assert_eq!(
    release_calls(&world, &world.new_sha).iter().filter(|call| **call == DELEGATE).count(),
    1,
    "{report}"
  );
}

#[test]
#[ignore = "integration"]
fn test_switch_switches_back_when_a_disk_quota_error_fails_the_delegation_run() {
  // A filesystem quota failure belongs to the host, so the check is not retried and the switch switches back.
  let mut world = World::new();
  let run = switch_to_new_release(
    &mut world,
    &[
      ("task_state", json!("failed")),
      ("worktree", json!("missing")),
      ("task_error", json!("Disk quota exceeded")),
    ],
  );

  assert_eq!(run.code, 2, "{}", world.report(&run));
  let report = world.report(&run);
  assert!(report.contains("switch back: the delegation check failed"), "{report}");
  assert!(!report.contains("delegation_check: model-side error on attempt 1"), "{report}");
  assert!(
    report.contains(&format!("switched back: rust {} serves port {}", world.old_sha, world.port)),
    "{report}"
  );
  world.assert_untouched();
  assert_eq!(
    release_calls(&world, &world.new_sha).iter().filter(|call| **call == DELEGATE).count(),
    1,
    "{report}"
  );
}

/// One dispatch-layer refusal: the fallback backend's pool has no selectable member, and the only record of the
/// failure is the session's chat event, for the run never launched to write an event log of its own.
const POOL_EXHAUSTED_ERROR: &str = "pool 'claude-opus-5' has no selectable member:\n- claude-opus-5: quota exhausted, resets at 2026-11-27T08:09+00:00";

#[test]
#[ignore = "integration"]
fn test_switch_retries_the_probe_when_only_the_session_record_holds_the_pool_exhaustion() {
  // The probe run never launched, so its event log holds no error and the failure text sits in the session's chat
  // events alone. That text is the model side's class: the check is retried once, and the same refusal on the retry
  // switches back.
  let mut world = World::new();
  let run = switch_to_new_release(
    &mut world,
    &[
      ("run_state", json!("failed")),
      ("output", json!("none")),
      ("probe_chat_error", json!(POOL_EXHAUSTED_ERROR)),
    ],
  );

  assert_eq!(run.code, 2, "{}", world.report(&run));
  let report = world.report(&run);
  assert!(report.contains("probe_turn: model-side error on attempt 1"), "{report}");
  assert!(
    report.contains("probe_turn: model-side error on both attempts (pool 'claude-opus-5'"),
    "{report}"
  );
  assert!(report.contains("switch back: the probe turn failed"), "{report}");
  world.assert_untouched();
}

#[test]
#[ignore = "integration"]
fn test_a_back_run_with_the_model_down_still_ends_with_the_release_it_restores_serving() {
  // A back run restores the previous release while the model service is down. The probe's model-side failure is
  // logged and does not fail the back run: the release it restores already serves, so there is nothing to switch
  // away from.
  let mut world = World::new();
  world.env.insert("CHARLIEBOT_SWITCH_BACK_RUN".to_string(), "1".to_string());
  let run = switch_to_new_release(
    &mut world,
    &[
      ("run_state", json!("failed")),
      ("output", json!("none")),
      ("probe_error", json!("Error code: 429: rate limited")),
    ],
  );

  assert_eq!(run.code, 0, "{}", world.report(&run));
  let report = world.report(&run);
  assert!(report.contains("probe_turn: model-side error on attempt 1"), "{report}");
  assert!(report.contains("the back run keeps the old release serving"), "{report}");
  assert!(world.serves_release(&world.new_sha), "{report}");
}

#[test]
#[ignore = "integration"]
fn test_switch_switches_back_when_the_probe_fails_on_the_model_side_twice() {
  // The probe run ends failed with a rate limit: a model-side failure, retried once and then switched back.
  let mut world = World::new();
  let run = switch_to_new_release(
    &mut world,
    &[
      ("run_state", json!("failed")),
      ("output", json!("none")),
      ("probe_error", json!("Error code: 429: rate limited")),
    ],
  );

  assert_eq!(run.code, 2, "{}", world.report(&run));
  let report = world.report(&run);
  assert!(report.contains("probe_turn: model-side error on both attempts"), "{report}");
  assert!(report.contains("switch back: the probe turn failed"), "{report}");
  assert_eq!(
    release_calls(&world, &world.new_sha)
      .iter()
      .filter(|call| **call == "POST /api/sessions/")
      .count(),
    2,
    "{report}"
  );
  world.assert_untouched();
}

#[test]
#[ignore = "integration"]
fn test_switch_switches_back_when_the_probe_run_fails_on_the_server_side() {
  // The probe run ends failed with no error text, and then with a spawn error. No model service is named, so the
  // switch treats the failure as the server's and switches back on the first attempt.
  let mut world = World::new();
  let run = switch_to_new_release(
    &mut world,
    &[
      ("run_state", json!("failed")),
      ("output", json!("none")),
      ("probe_error", json!(SPAWN_ERROR)),
    ],
  );

  assert_eq!(run.code, 2, "{}", world.report(&run));
  assert!(
    world.report(&run).contains("switch back: the probe turn failed"),
    "{}",
    world.report(&run)
  );
  world.assert_untouched();
  assert_eq!(
    release_calls(&world, &world.new_sha)
      .iter()
      .filter(|call| **call == "POST /api/sessions/")
      .count(),
    1,
    "{}",
    world.report(&run)
  );
}

#[test]
#[ignore = "integration"]
fn test_delegation_retries_an_archive_that_gets_no_answer_once_and_passes() {
  // A server busy after boot leaves the archive's first request unanswered. The retry answers, so the check passes
  // and leaves no worktree or branch.
  let world = World::new();
  let (run, calls) = world.delegation_check(&[
    ("task_state", json!("success")),
    ("worktree", json!("created")),
    ("first_command", json!("ok")),
    ("unanswered_route", json!("archive")),
    ("unanswered_count", json!(1)),
  ]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(calls.iter().filter(|call| **call == DELEGATION_ARCHIVE).count(), 2, "{calls:?}");
  assert!(
    run.stdout.contains("delegation: archived session=delegation-session"),
    "{}",
    run.describe()
  );
  assert!(!run.stdout.contains("WARNING"), "{}", run.describe());
  assert!(task_left_behind(&world).is_empty(), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_delegation_passes_with_a_warning_when_the_archive_never_gets_an_answer() {
  // The archive gets no answer for the whole cleanup wait. The run passed, so the check passes. The worktree and branch
  // are removed before the archive, and the warning names the archive command for the session left over.
  let mut world = World::new();
  world.expire_wait(PROBE_CANCEL_WAIT);
  let (run, calls) = world.delegation_check(&[
    ("task_state", json!("success")),
    ("worktree", json!("created")),
    ("first_command", json!("ok")),
    ("unanswered_route", json!("archive")),
    ("unanswered_count", json!(UNANSWERED_ALWAYS)),
  ]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(calls.iter().filter(|call| **call == DELEGATION_ARCHIVE).count() >= 2, "{calls:?}");
  assert!(
    run.stdout.contains(&leftover_warning("archive", "delegation-session")),
    "{}",
    run.describe()
  );
  assert!(task_left_behind(&world).is_empty(), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_delegation_retries_the_delegate_request_that_gets_no_answer_once_and_passes() {
  // A server busy after boot leaves the delegate's first request unanswered. The retry starts the run, so the check
  // passes.
  let world = World::new();
  let (run, calls) = world.delegation_check(&[
    ("task_state", json!("success")),
    ("worktree", json!("created")),
    ("first_command", json!("ok")),
    ("unanswered_route", json!("delegate")),
    ("unanswered_count", json!(1)),
  ]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(calls.iter().filter(|call| **call == DELEGATE).count(), 2, "{calls:?}");
  assert!(run.stdout.contains("POST /api/internal/delegate got no answer"), "{}", run.describe());
  assert_eq!(calls.last(), Some(&DELEGATION_ARCHIVE.to_string()), "{calls:?}");
}

#[test]
#[ignore = "integration"]
fn test_delegation_fails_when_the_delegate_never_gets_an_answer() {
  // The delegate gets no answer for the whole check wait, so the run never starts. The check fails, and its session is
  // still archived.
  let mut world = World::new();
  world.expire_wait(DELEGATION_WAIT);
  let (run, calls) = world.delegation_check(&[
    ("unanswered_route", json!("delegate")),
    ("unanswered_count", json!(UNANSWERED_ALWAYS)),
  ]);
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    run.stdout.contains("step delegate failed: the run did not start within 5s"),
    "{}",
    run.describe()
  );
  assert!(calls.iter().filter(|call| **call == DELEGATE).count() >= 2, "{calls:?}");
  assert_eq!(calls.last(), Some(&DELEGATION_ARCHIVE.to_string()), "{calls:?}");
}

#[test]
#[ignore = "integration"]
fn test_switch_completes_and_names_the_archives_left_over_when_they_never_answer() {
  // Both checks pass, and both archives get no answer for the whole cleanup wait. The switch keeps the new release, and
  // its final line names both sessions left over.
  let mut world = World::new();
  world.expire_wait(PROBE_CANCEL_WAIT);
  let run = switch_to_new_release(
    &mut world,
    &[("unanswered_route", json!("archive")), ("unanswered_count", json!(UNANSWERED_ALWAYS))],
  );
  assert_eq!(run.code, 0, "{}", world.report(&run));
  assert!(run.stdout.contains("SWITCH COMPLETE"), "{}", world.report(&run));
  assert!(
    run
      .stdout
      .contains("check cleanup left over: probe-session (archive); delegation-session (archive)"),
    "{}",
    world.report(&run)
  );
  assert!(
    run.stdout.contains(&leftover_warning("archive", "probe-session")),
    "{}",
    world.report(&run)
  );
  assert!(
    run.stdout.contains(&leftover_warning("archive", "delegation-session")),
    "{}",
    world.report(&run)
  );
}

#[test]
#[ignore = "integration"]
fn test_switch_completes_with_no_leftover_when_an_archive_is_retried_once() {
  // One unanswered archive is retried, so the switch keeps the new release and names no leftover.
  let mut world = World::new();
  let run = switch_to_new_release(
    &mut world,
    &[("unanswered_route", json!("archive")), ("unanswered_count", json!(1))],
  );
  assert_eq!(run.code, 0, "{}", world.report(&run));
  assert!(run.stdout.contains("SWITCH COMPLETE"), "{}", world.report(&run));
  assert!(run.stdout.contains("check cleanup left over: none"), "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_switch_switches_back_when_a_probe_request_never_gets_an_answer() {
  // The probe's create, or each run listing after its message, gets no answer for the whole probe wait. Both are real
  // failures, and the switch switches back.
  for route in ["create", "runs"] {
    let mut world = World::new();
    world.expire_wait(PROBE_WAIT);
    world.expire_wait(PROBE_CANCEL_WAIT);
    let run = switch_to_new_release(
      &mut world,
      &[("unanswered_route", json!(route)), ("unanswered_count", json!(UNANSWERED_ALWAYS))],
    );
    assert_eq!(run.code, 2, "{route}: {}", world.report(&run));
    assert!(
      world.report(&run).contains("switch back: the probe turn failed"),
      "{route}: {}",
      world.report(&run)
    );
    world.assert_untouched();
  }
}

#[test]
#[ignore = "integration"]
fn test_switch_switches_back_when_the_delegate_never_gets_an_answer() {
  // The delegate gets no answer for the whole delegation wait, so the run never starts. That is a real failure, and
  // the switch switches back.
  let mut world = World::new();
  world.expire_wait(DELEGATION_WAIT);
  let run = switch_to_new_release(
    &mut world,
    &[("unanswered_route", json!("delegate")), ("unanswered_count", json!(UNANSWERED_ALWAYS))],
  );
  assert_eq!(run.code, 2, "{}", world.report(&run));
  assert!(
    world.report(&run).contains("switch back: the delegation check failed"),
    "{}",
    world.report(&run)
  );
  world.assert_untouched();
}

#[test]
#[ignore = "integration"]
fn test_switch_refuses_when_the_target_lacks_a_read() {
  let mut world = World::new();
  let band = format!(
    "if [ \"$1\" = switch-helper ] && [ \"$2\" = run-first-command ]; then\n  \
     echo 'unknown switch helper' >&2\n  exit 2\nfi\nexec {} \"$@\"\n",
    fake_charliebot().display()
  );
  replace_charliebot(&world.releases.join(&world.new_sha), &band);

  let run = switch_to_new_release(&mut world, &[]);

  assert_eq!(run.code, 2, "{}", world.report(&run));
  assert!(world.serves_release(&world.old_sha), "{}", world.report(&run));
  assert_eq!(task_left_behind(&world), Vec::<String>::new(), "{}", world.report(&run));
}

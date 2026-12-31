//! The switch's probe turn (probe_turn of scripts/switch-server.sh), run for real against a stand-in server that
//! answers with the behavior each test gives. A test starts its own server, because the turn runs once per server:
//! a second turn would find the session of the first. A test whose turn ends on an event keeps the production waits; a
//! test that lets a wait run out shortens that wait to [`EXPIRING_WAIT_S`].

use std::fs;
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::json;

use super::world::{
  EXPIRING_WAIT_S, PROBE_CANCEL_WAIT, PROBE_WAIT, UNANSWERED_ALWAYS, World, leftover_warning,
  repo_switch, step_target_sha,
};
use charliebot_shell_harness::{self as harness, Run, Sandbox};

const PROBE_BOOTSTRAP: &str = "GET /api/sessions/probe-session/bootstrap";
const PROBE_CANCEL: &str = "POST /api/sessions/probe-session/runs/probe-run/cancel";
const PROBE_ARCHIVE: &str = "POST /api/sessions/probe-session/archive";
const NUDGE_CANCEL: &str = "POST /api/sessions/probe-session/runs/nudge-run/cancel";
const SLOW_LISTING: &str = "GET /api/sessions/probe-session/runs?limit=500";

#[test]
#[ignore = "integration"]
fn test_probe_passes_on_its_answer_when_the_run_ends_success_without_a_stop() {
  // The run answers HELLO, then ends success on its own. The probe used to stop the run at its first output, which
  // archived the answered run as interrupted; it must not stop it.
  let world = World::new();
  let (run, calls) = world.probe_turn(&[
    ("run_state", json!("running")),
    ("output", json!("message")),
    ("output_after_polls", json!(1)),
  ]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(!calls.iter().any(|call| call.ends_with("/cancel")), "{calls:?}");
  assert_eq!(calls.last(), Some(&PROBE_ARCHIVE.to_string()), "{calls:?}");
  assert_stage_lines(&run);
}

#[test]
#[ignore = "integration"]
fn test_probe_passes_the_measured_turn_end_under_the_default_wait() {
  // The measured full turn answered within a second of its message and ended 30.4 s after it, with its web reply and
  // its status work. The probe takes the production wait, which must cover that end.
  let world = World::new();
  let start = Instant::now();
  let (run, calls) = world.probe_turn(&[
    ("run_state", json!("running")),
    ("output", json!("message")),
    ("probe_run_ends_after_s", json!(30.4)),
  ]);
  let elapsed = start.elapsed();
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(elapsed >= Duration::from_secs_f64(30.4), "the replay ended before its run: {elapsed:?}");
  assert!(!calls.iter().any(|call| call.ends_with("/cancel")), "{calls:?}");
  assert_eq!(calls.last(), Some(&PROBE_ARCHIVE.to_string()), "{calls:?}");
  assert!(
    stage_line(&run, r"probe: run ended success, with 1 assistant message\(s\)"),
    "{}",
    run.describe()
  );
  assert_stage_lines(&run);
}

#[test]
#[ignore = "integration"]
fn test_probe_fails_at_once_when_the_run_errors_after_its_answer() {
  // A run that answered and then ended in error fails the probe on its first read, long before the production wait.
  let world = World::new();
  let start = Instant::now();
  let (run, calls) =
    world.probe_turn(&[("run_state", json!("failed")), ("output", json!("message"))]);
  let elapsed = start.elapsed();
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    elapsed < Duration::from_secs(30),
    "the probe waited on a run that had ended: {elapsed:?}"
  );
  assert_eq!(calls.iter().filter(|call| **call == PROBE_BOOTSTRAP).count(), 1, "{calls:?}");
  assert!(!calls.iter().any(|call| call.ends_with("/cancel")), "{calls:?}");
  assert!(
    stage_line(&run, r"probe: run ended failed before success, with 1 assistant message\(s\)"),
    "{}",
    run.describe()
  );
  assert_stage_lines(&run);
}

#[test]
#[ignore = "integration"]
fn test_probe_fails_and_stops_the_run_when_its_answer_does_not_end_within_the_wait() {
  // The run answers, then stays open. The probe fails at its wait's bound and the archive stops the run.
  let mut world = World::new();
  world.expire_wait(PROBE_WAIT);
  let (run, calls) = world.probe_turn(&[
    ("run_state", json!("running")),
    ("output", json!("message")),
    ("probe_run_settles", json!(false)),
    ("cancel", json!("settles")),
  ]);
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    stage_line(
      &run,
      &format!(
        r"probe: run did not end success within {EXPIRING_WAIT_S}s, with 1 assistant message\(s\)"
      )
    ),
    "{}",
    run.describe()
  );
  assert!(calls.contains(&PROBE_CANCEL.to_string()), "{calls:?}");
  assert_eq!(calls.last(), Some(&PROBE_ARCHIVE.to_string()), "{calls:?}");
  assert_stage_lines(&run);
}

#[test]
fn test_probe_names_the_wait_end_when_the_bootstrap_read_starts_after_it() {
  // The last pass's listing answers while the run is open, before the wait's end. The clock then passes the end, so
  // the bootstrap read sends no request, and the probe reports the wait's end, not a bad answer. The clock and the
  // answers are the test's, so the pass crosses the limit without a race.
  let sandbox = Sandbox::new();
  let env = sandbox.env();
  let snippet = r#"source "$1" rust "$2" &&
CHECK_LABEL=probe && CHECK_SESSION=probe-session && CHECK_START=0 && CHECK_END=1000000 &&
CHECK_OUTPUTS=1 && listed=0 &&
check_clock() { if [ "$listed" = 1 ]; then echo 1000001; else echo 999999; fi; } &&
api() { case "$2" in */runs*) listed=1 ;; *) echo "a request was sent to $2" ;; esac; API_STATUS=200; } &&
newest_run_fields() { printf 'run-1\x1frunning'; } &&
probe_wait_output
echo "probe returned $?""#;
  let mut command = harness::command("bash", &env);
  command.args(["-c", snippet, "bash"]).arg(repo_switch()).arg(step_target_sha());
  let run = harness::run(&mut command);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(run.stdout.lines().last(), Some("probe returned 1"), "{}", run.describe());
  assert!(
    stage_line(&run, r"probe: run did not end success within \d+s, with 1 assistant message\(s\)"),
    "{}",
    run.describe()
  );
  assert!(!run.stdout.contains("answered 000"), "{}", run.describe());
  assert!(!run.stdout.contains("a request was sent"), "{}", run.describe());
}

#[test]
fn test_probe_bootstrap_read_sent_with_no_answer_names_the_wait_end() {
  // The last pass reads the listing 11 ms before the wait's end, so the bootstrap
  // read gets those 11 ms as its time limit: the case of the failed CI run. The
  // stand-in answers after the end, so the read gets no answer, and the probe
  // reports the wait's end.
  let run = bootstrap_read_with_no_answer("running", 1_000_001);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(run.stdout.lines().last(), Some("probe returned 1"), "{}", run.describe());
  assert!(
    stage_line(&run, r"probe: run did not end success within \d+s, with 1 assistant message\(s\)"),
    "{}",
    run.describe()
  );
  assert!(!run.stdout.contains("the bootstrap answered 000"), "{}", run.describe());
}

#[test]
fn test_probe_bootstrap_read_after_a_success_with_no_answer_keeps_its_verdict() {
  // A run that ended success reads its bootstrap until the success floor, past the
  // wait's end. A read with no answer there is a bootstrap that did not answer, not
  // the wait's end, so the probe keeps that verdict.
  let run = bootstrap_read_with_no_answer("success", 5_989_001);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(run.stdout.lines().last(), Some("probe returned 1"), "{}", run.describe());
  assert!(run.stdout.contains("probe: the bootstrap answered 000"), "{}", run.describe());
  assert!(!run.stdout.contains("did not end"), "{}", run.describe());
}

/// The probe's wait loop for a run in `state`, with the wait's end at 1000000 µs.
/// The last pass reads the run's listing at 989000 µs, so its bootstrap read gets
/// the 11 ms before the end, and that read is answered at `answer_at` µs.
fn bootstrap_read_with_no_answer(state: &str, answer_at: u64) -> Run {
  let sandbox = Sandbox::new();
  let env = sandbox.env();
  let snippet = format!(
    r#"source "$1" rust "$2" &&
CHECK_LABEL=probe && CHECK_SESSION=probe-session && CHECK_RUN=run-1 && CHECK_START=0 && CHECK_END=1000000 &&
CHECK_OUTPUTS=1 && now=989000 &&
check_clock() {{ echo "$now"; }} &&
api() {{
  case "$2" in
    */runs*) API_STATUS=200 ;;
    */bootstrap*)
      now={answer_at}; API_STATUS=000; API_CURL_EXIT=28; API_CURL_ERROR="Operation timed out" ;;
    *) echo "unexpected request $2" ;;
  esac
}} &&
newest_run_fields() {{ printf 'run-1\x1f{state}'; }} &&
probe_wait_output
echo "probe returned $?""#
  );
  let mut command = harness::command("bash", &env);
  command.args(["-c", snippet.as_str(), "bash"]).arg(repo_switch()).arg(step_target_sha());
  harness::run(&mut command)
}

#[test]
#[ignore = "integration"]
fn test_probe_fails_when_the_run_ends_success_with_no_assistant_message() {
  // A run that ends success without an answer leaves the probe with nothing to show the server answers. The probe
  // fails on that, and the archive stops nothing, since the run has ended.
  let world = World::new();
  let (run, calls) =
    world.probe_turn(&[("run_state", json!("success")), ("output", json!("none"))]);
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    stage_line(&run, "probe: run ended success with no assistant message"),
    "{}",
    run.describe()
  );
  assert!(!calls.iter().any(|call| call.ends_with("/cancel")), "{calls:?}");
  assert_eq!(calls.last(), Some(&PROBE_ARCHIVE.to_string()), "{calls:?}");
  assert_stage_lines(&run);
}

#[test]
#[ignore = "integration"]
fn test_probe_fails_at_once_when_the_run_fails_before_any_output() {
  let world = World::new();
  let (run, calls) = world.probe_turn(&[("run_state", json!("failed")), ("output", json!("none"))]);
  assert_eq!(run.code, 1, "{}", run.describe());
  // The failed run ends the wait on its first read.
  assert_eq!(calls.iter().filter(|call| **call == PROBE_BOOTSTRAP).count(), 1, "{calls:?}");
  assert!(!calls.iter().any(|call| call.ends_with("/cancel")), "{calls:?}");
  assert_eq!(calls.last(), Some(&PROBE_ARCHIVE.to_string()), "{calls:?}");
  assert_stage_lines(&run);
}

#[test]
#[ignore = "integration"]
fn test_probe_fails_and_stops_the_run_when_no_output_comes_within_the_wait() {
  let mut world = World::new();
  world.expire_wait(PROBE_WAIT);
  let (run, calls) =
    world.probe_turn(&[("run_state", json!("running")), ("output", json!("none"))]);
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    stage_line(
      &run,
      &format!(
        r"probe: run did not end success within {EXPIRING_WAIT_S}s, with 0 assistant message\(s\)"
      )
    ),
    "{}",
    run.describe()
  );
  assert!(calls.contains(&PROBE_CANCEL.to_string()), "{calls:?}");
  assert_eq!(calls.last(), Some(&PROBE_ARCHIVE.to_string()), "{calls:?}");
  assert_stage_lines(&run);
}

#[test]
#[ignore = "integration"]
fn test_probe_fails_on_its_wait_when_the_run_listing_never_gets_an_answer() {
  // A server gone after the message leaves every run listing unanswered, so no bootstrap read sets the message count.
  // The probe still reports the wait's end and returns its failure, which the switch answers with a switch back.
  let mut world = World::new();
  world.expire_wait(PROBE_WAIT);
  world.expire_wait(PROBE_CANCEL_WAIT);
  let (run, _calls) = world.probe_turn(&[
    ("unanswered_route", json!("runs")),
    ("unanswered_count", json!(UNANSWERED_ALWAYS)),
  ]);
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    stage_line(
      &run,
      &format!(
        r"probe: run did not end success within {EXPIRING_WAIT_S}s, with 0 assistant message\(s\)"
      )
    ),
    "{}",
    run.describe()
  );
  assert!(run.stdout.contains(&leftover_warning("archive", "probe-session")), "{}", run.describe());
  assert_stage_lines(&run);
}

#[test]
#[ignore = "integration"]
fn test_probe_fails_when_the_stop_does_not_settle_within_its_wait() {
  let mut world = World::new();
  world.expire_wait(PROBE_WAIT);
  world.expire_wait(PROBE_CANCEL_WAIT);
  let (run, calls) = world.probe_turn(&[
    ("run_state", json!("running")),
    ("output", json!("tool")),
    ("probe_run_settles", json!(false)),
    ("cancel", json!("hangs")),
  ]);
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(calls.contains(&PROBE_CANCEL.to_string()), "{calls:?}");
  assert_stage_lines(&run);
}

#[test]
#[ignore = "integration"]
fn test_probe_archive_stops_the_follow_up_run_that_refuses_the_archive() {
  // The probe run ends success, then the server starts a follow-up run. The archive's 409 makes the probe stop it.
  let world = World::new();
  let (run, calls) = world.probe_turn(&[
    ("run_state", json!("success")),
    ("output", json!("message")),
    ("followup", json!("nudge")),
    ("cancel", json!("settles")),
  ]);
  assert_eq!(run.code, 0, "{}", run.describe());
  // The first archive answers 409.
  assert_eq!(calls.iter().filter(|call| **call == PROBE_ARCHIVE).count(), 2, "{calls:?}");
  let archive = calls.iter().position(|call| call == PROBE_ARCHIVE).expect("the first archive");
  let nudge = calls.iter().position(|call| call == NUDGE_CANCEL).expect("the follow-up stop");
  assert!(nudge > archive, "{calls:?}");
  assert_eq!(calls.last(), Some(&PROBE_ARCHIVE.to_string()), "{calls:?}");
  assert!(run.stdout.contains("probe: archive answered 409"), "{}", run.describe());
  assert!(
    stage_line(&run, r"probe: stop requested session=probe-session run=nudge-run elapsed=\d+s"),
    "{}",
    run.describe()
  );
  assert_stage_lines(&run);
}

#[test]
#[ignore = "integration"]
fn test_probe_archive_warns_naming_the_follow_up_run_that_does_not_settle() {
  // A follow-up run that the stop cannot end holds the archive. The run passed, so the probe keeps its pass: the
  // leftover is a warning that names the run it waited for and the session's archive command.
  let mut world = World::new();
  world.expire_wait(PROBE_CANCEL_WAIT);
  let (run, calls) = world.probe_turn(&[
    ("run_state", json!("success")),
    ("output", json!("message")),
    ("followup", json!("nudge")),
    ("cancel", json!("hangs")),
  ]);
  assert_eq!(run.code, 0, "{}", run.describe());
  // The archive was refused once. The stop timed out, so there is no second archive.
  assert_eq!(calls.iter().filter(|call| **call == PROBE_ARCHIVE).count(), 1, "{calls:?}");
  assert!(
    stage_line(
      &run,
      &format!(
        r"probe: run did not settle within {EXPIRING_WAIT_S}s session=probe-session run=nudge-run elapsed=\d+s"
      )
    ),
    "{}",
    run.describe()
  );
  assert!(run.stdout.contains(&leftover_warning("archive", "probe-session")), "{}", run.describe());
  assert_stage_lines(&run);
}

#[test]
#[ignore = "integration"]
fn test_probe_archive_does_not_cancel_an_empty_run_id() {
  // A refused message leaves no run to stop, but the probe still archives the empty session.
  let world = World::new();
  let (run, calls) = world.probe_turn(&[("message_status", json!(500))]);
  assert_eq!(run.code, 1, "{}", run.describe());
  assert_eq!(calls.last(), Some(&PROBE_ARCHIVE.to_string()), "{calls:?}");
  assert!(!calls.iter().any(|call| call.ends_with("/cancel")), "{calls:?}");
  assert!(run.stdout.contains("probe: archived session=probe-session"), "{}", run.describe());
  assert_stage_lines(&run);
}

#[test]
#[ignore = "integration"]
fn test_probe_archive_bounds_a_slow_run_list_by_its_wait() {
  // A run listing that answers only after END reports the wait timeout, not the listing's timed-out status. The
  // listing answers six waits after its request, so a turn that ends before then did not wait for the answer.
  let mut world = World::new();
  world.expire_wait(PROBE_CANCEL_WAIT);
  let listing_answer = Duration::from_secs(6 * EXPIRING_WAIT_S);
  let start = Instant::now();
  let (run, calls) = world.probe_turn(&[
    ("run_state", json!("success")),
    ("output", json!("message")),
    ("archive_runs_delay", json!(listing_answer.as_secs())),
  ]);
  let elapsed = start.elapsed();
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(elapsed < listing_answer, "the turn waited for the listing's answer: {elapsed:?}");
  assert!(calls.iter().any(|call| call.starts_with(SLOW_LISTING)), "{calls:?}");
  assert!(
    stage_line(
      &run,
      &format!(
        r"probe: archive did not finish within {EXPIRING_WAIT_S}s session=probe-session run=- elapsed=\d+s"
      )
    ),
    "{}",
    run.describe()
  );
  assert!(run.stdout.contains(&leftover_warning("archive", "probe-session")), "{}", run.describe());
  assert_stage_lines(&run);
}

#[test]
#[ignore = "integration"]
fn test_probe_retries_an_archive_that_gets_no_answer_once_and_passes() {
  // A server busy after boot leaves the archive's first request unanswered. The archive's retry answers, so the
  // probe passes with no leftover.
  let world = World::new();
  let (run, calls) = world.probe_turn(&[
    ("run_state", json!("success")),
    ("output", json!("message")),
    ("unanswered_route", json!("archive")),
    ("unanswered_count", json!(1)),
  ]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(calls.iter().filter(|call| **call == PROBE_ARCHIVE).count(), 2, "{calls:?}");
  assert!(run.stdout.contains("probe: archived session=probe-session"), "{}", run.describe());
  assert!(!run.stdout.contains("WARNING"), "{}", run.describe());
  assert_stage_lines(&run);
}

#[test]
#[ignore = "integration"]
fn test_probe_passes_with_a_warning_when_the_archive_never_gets_an_answer() {
  // The archive gets no answer for the whole cleanup wait. The run passed, so the probe passes; the warning names the
  // session and the command that archives it, and the final line of the switch will name it too.
  let mut world = World::new();
  world.expire_wait(PROBE_CANCEL_WAIT);
  let (run, calls) = world.probe_turn(&[
    ("run_state", json!("success")),
    ("output", json!("message")),
    ("unanswered_route", json!("archive")),
    ("unanswered_count", json!(UNANSWERED_ALWAYS)),
  ]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(calls.iter().filter(|call| **call == PROBE_ARCHIVE).count() >= 2, "{calls:?}");
  assert!(run.stdout.contains(&leftover_warning("archive", "probe-session")), "{}", run.describe());
  assert_stage_lines(&run);
}

#[test]
#[ignore = "integration"]
fn test_probe_retries_each_unanswered_request_once_and_passes() {
  // A server busy after boot leaves the first request of each route unanswered. Each request is retried within the
  // turn's limit, so the turn passes.
  for (route, logged) in [
    ("create", "POST /api/sessions/ got no answer"),
    ("message", "POST /api/chat/probe-session/message got no answer"),
    ("runs", "GET /api/sessions/probe-session/runs?order=desc&limit=1 got no answer"),
    ("bootstrap", "GET /api/sessions/probe-session/bootstrap got no answer"),
  ] {
    let world = World::new();
    let (run, _calls) = world.probe_turn(&[
      ("run_state", json!("success")),
      ("output", json!("message")),
      ("unanswered_route", json!(route)),
      ("unanswered_count", json!(1)),
    ]);
    assert_eq!(run.code, 0, "{route}: {}", run.describe());
    assert!(run.stdout.contains(logged), "{route}: {}", run.describe());
  }
}

#[test]
#[ignore = "integration"]
fn test_probe_fails_when_the_session_is_never_created() {
  // The create gets no answer for the whole turn wait. The turn has no session to archive, so it fails at once
  // with the answer it got, and no archive is requested.
  let mut world = World::new();
  world.expire_wait(PROBE_WAIT);
  let (run, calls) = world.probe_turn(&[
    ("unanswered_route", json!("create")),
    ("unanswered_count", json!(UNANSWERED_ALWAYS)),
  ]);
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stdout.contains("probe: creating a session answered 000"), "{}", run.describe());
  assert!(!calls.iter().any(|call| call.contains("/archive")), "{calls:?}");
}

#[test]
#[ignore = "integration"]
fn test_probe_fails_and_warns_when_the_run_fails_and_the_archive_never_answers() {
  // The run ends failed, so the probe fails whatever the archive leaves over. The leftover is still named.
  let mut world = World::new();
  world.expire_wait(PROBE_CANCEL_WAIT);
  let (run, _calls) = world.probe_turn(&[
    ("run_state", json!("failed")),
    ("output", json!("none")),
    ("unanswered_route", json!("archive")),
    ("unanswered_count", json!(UNANSWERED_ALWAYS)),
  ]);
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stdout.contains(&leftover_warning("archive", "probe-session")), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_probe_archive_names_the_run_when_its_listing_answers_after_the_wait() {
  // The wait ends while the run listing that follows the stop request is in flight. The probe reports the settle
  // timeout with the run it waited for, as the clock check at the top of a pass does. The listing answers six waits
  // after its request, so the wait ends during it.
  let mut world = World::new();
  world.expire_wait(PROBE_WAIT);
  world.expire_wait(PROBE_CANCEL_WAIT);
  let (run, calls) = world.probe_turn(&[
    ("run_state", json!("running")),
    ("output", json!("message")),
    ("probe_run_settles", json!(false)),
    ("cancel", json!("hangs")),
    ("archive_runs_delay", json!(6 * EXPIRING_WAIT_S)),
    ("archive_runs_delay_after", json!(1)),
  ]);
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(calls.contains(&PROBE_CANCEL.to_string()), "{calls:?}");
  assert_eq!(calls.iter().filter(|call| **call == SLOW_LISTING).count(), 2, "{calls:?}");
  assert!(
    stage_line(
      &run,
      &format!(
        r"probe: run did not settle within {EXPIRING_WAIT_S}s session=probe-session run=probe-run elapsed=\d+s"
      )
    ),
    "{}",
    run.describe()
  );
  assert_stage_lines(&run);
}

#[test]
#[ignore = "integration"]
fn test_probe_archive_passes_an_answer_later_than_fifteen_seconds_inside_its_budget() {
  // The archive answers 20 s after its request: later than 15 s, and inside the archive's production budget, which the
  // answer ends before it expires. The first archive is the one that passes.
  let world = World::new();
  let start = Instant::now();
  let (run, calls) = world.probe_turn(&[
    ("run_state", json!("success")),
    ("output", json!("message")),
    ("archive_delay", json!(20)),
  ]);
  let elapsed = start.elapsed();
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    elapsed >= Duration::from_secs(20),
    "the probe did not wait for the late answer: {elapsed:?}"
  );
  assert_eq!(calls.iter().filter(|call| **call == PROBE_ARCHIVE).count(), 1, "{calls:?}");
  assert!(run.stdout.contains("probe: archived session=probe-session"), "{}", run.describe());
  assert_stage_lines(&run);
}

/// Whether the run's stdout holds a line matching `pattern`.
fn stage_line(run: &Run, pattern: &str) -> bool {
  Regex::new(pattern).expect("the stage pattern").is_match(&run.stdout)
}

#[test]
#[ignore = "integration"]
fn test_probe_create_names_the_probe_backend_the_config_names() {
  let world = World::new();

  let (run, _) = world.probe_turn(&[("run_state", json!("success")), ("output", json!("message"))]);

  assert_eq!(run.code, 0, "{}", run.describe());
  // The create request names the backend `backends.calls.probe` of the home's config, so the probe cannot run on the
  // server's new_session fallback.
  // The create request also turns the status checks off, since the probe session is archived after its reply.
  assert_eq!(
    world.fake_server_bodies(),
    vec!["create claude-opus status_checks=false"],
    "{}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn test_probe_message_carries_the_marker_its_turn_checks_read() {
  // The probe's turn-end checks stand down on the request id this message carries, so the marker the script sends is
  // the contract the server's gate reads. A probe turn that lost the marker would collect the web follow-ups again.
  let world = World::new();

  let (run, _) = world.probe_turn(&[("run_state", json!("success")), ("output", json!("message"))]);

  assert_eq!(run.code, 0, "{}", run.describe());
  let ids = world.fake_server_request_ids();
  assert_eq!(ids.len(), 1, "{ids:?}");
  assert!(ids[0].starts_with("switch-server-probe:probe-session:"), "{ids:?}");
}

#[test]
#[ignore = "integration"]
fn test_probe_refuses_before_any_session_when_the_config_names_no_probe_backend() {
  let world = World::new();
  fs::write(
    world.home.join("config.yaml"),
    format!("server:\n  host: 127.0.0.1\n  port: {}\n", world.port),
  )
  .expect("the config without the probe call");

  let (run, calls) =
    world.probe_turn(&[("run_state", json!("success")), ("output", json!("none"))]);

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    run.stdout.contains("probe: no check backend: backends.calls.probe is unset in"),
    "{}",
    run.describe()
  );
  // No session was created: the refusal came before the first request.
  assert!(!calls.iter().any(|call| call.starts_with("POST /api/sessions/")), "{calls:?}");
}

/// Each probe stage logs one line that names its session and its run and gives the elapsed seconds.
fn assert_stage_lines(run: &Run) {
  let stage_lines: Vec<&str> = run
    .stdout
    .lines()
    .filter(|line| line.contains("switch: probe: ") && line.contains(" session="))
    .collect();
  assert!(!stage_lines.is_empty(), "{}", run.describe());
  let pattern = Regex::new(r"probe: .* session=probe-session run=\S+ elapsed=\d+s$")
    .expect("the stage pattern");
  for line in stage_lines {
    assert!(pattern.is_match(line), "{line}\n{}", run.describe());
  }
}

#[test]
#[ignore = "integration"]
fn probe_follows_spent_members_within_one_wait() {
  let errors = [
    "Your AI credits balance is too low to continue.",
    "Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 50m22s.",
  ];
  for (back, spent, answers) in
    [(false, 1, true), (true, 1, true), (false, 2, true), (false, 2, false), (true, 2, false)]
  {
    let sandbox = Sandbox::new();
    let home = sandbox.dir("home");
    let data = home.join("sessions/session/data");
    fs::create_dir_all(&data).unwrap();
    let mut events = String::new();
    for index in 0..spent {
      let done = json!({
        "type":"master_done", "run_id":format!("r{index}"), "failure_reason":"quota_error",
        "quota_exhausted":true, "error_message":errors[(index + usize::from(back)) % 2],
      });
      events.push_str(&format!("{done}\n"));
      if answers || index + 1 < spent {
        events.push_str(
          "{\"type\":\"quota_failover\",\"from\":\"a\",\"to\":\"b\",\"reason\":\"quota_error\"}\n",
        );
      }
    }
    if !answers {
      // With no member left, the server holds the message and records that it waits.
      let sent = json!({"type":"user", "content":"(switch check mark-1)"});
      let waits = json!({
        "type":"model_fallback_notice",
        "content":"Pool is out of quota. This message waits and runs at 2000-01-01 00:00 UTC.",
      });
      events.push_str(&format!("{sent}\n{waits}\n"));
    }
    fs::write(data.join("chat_events.jsonl"), events).unwrap();
    let mut command = harness::command("bash", &sandbox.env());
    command
      .args([
        "-c",
        r#"source "$1" rust "$2" || exit
HELPER_BIN=$3 HOME_DIR=$4 WORK=$4 CHARLIEBOT_SWITCH_BACK_RUN=$5 spent_count=$6 answers=$7
CHECK_SESSION=session CHECK_LABEL=probe CHECK_PRIOR_RUN="" CHECK_MARK="" SESSION_ERROR_WAIT_S=0
model_side_error "$8" || exit 1
model_side_error "Disk quota exceeded" && exit 1
check_clock() { echo "$poll"; }
check_sleep() { :; }
check_api() {
  API_STATUS=200
  if [[ $3 == */bootstrap ]]; then
    echo '{"messages":[{"role":"assistant"}]}' > "$WORK/body"
    return
  fi
  local id=$((poll / 2)) state=failed
  if (( id >= spent_count )); then
    if (( answers )); then state=success; else state=queued; fi
  fi
  # The retried check's message gets no run at all while the pool is out.
  if (( attempts > 1 && !answers )); then
    echo '{"items":[]}' > "$WORK/body"
    poll=$((poll + 1))
    return
  fi
  printf '{"items":[{"id":"r%d","state":"%s"}]}' "$id" "$state" > "$WORK/body"
  poll=$((poll + 1))
}
probe_turn() {
  attempts=$((attempts + 1))
  poll=0 CHECK_START=0 CHECK_END=6 CHECK_OUTPUTS=0 CHECK_RUN="" CHECK_STATE=""
  (( answers )) || CHECK_MARK=mark-1
  probe_wait_output
}
attempts=0
run_check probe_turn
status=$?
if (( answers )); then
  (( attempts == 1 && status == 0 )) && [[ $CHECK_RUN == r$spent_count ]]
else
  (( attempts == 2 && status == 1 - CHARLIEBOT_SWITCH_BACK_RUN && poll == CHECK_END ))
fi"#,
        "bash",
      ])
      .arg(repo_switch())
      .arg("a".repeat(40))
      .arg(super::world::fake_charliebot())
      .arg(home)
      .arg(u8::from(back).to_string())
      .arg(spent.to_string())
      .arg(u8::from(answers).to_string())
      .arg(errors[usize::from(back)]);
    let run = harness::run(&mut command);
    assert_eq!(run.code, 0, "{}", run.describe());
    assert!(run.stdout.contains("quota"), "{}", run.describe());
  }
}

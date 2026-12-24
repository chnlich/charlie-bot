//! The state a readback logs when its version request gets no answer (scripts/switch/server-state.sh). Each switch test
//! runs the whole switch to a release whose stand-in leaves that request unanswered.

use charliebot_shell_harness::{self as harness, Sandbox};
use regex::Regex;
use serde_json::json;

use super::world::{World, write_behavior};

#[test]
fn test_server_state_read_leaves_one_line_for_each_failing_read() {
  let sandbox = Sandbox::new();
  sandbox.stub("ss", "#!/bin/sh\necho 'ss is broken' >&2\nexit 3\n");
  let mut command = harness::command("bash", &sandbox.env());
  command.arg(harness::repo_root().join("scripts/switch/server-state.sh")).args(["1", "1"]);

  let run = harness::run(&mut command);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(
    run.stdout.lines().collect::<Vec<_>>(),
    ["sockets: ss exited 3: ss is broken", "processes: ss exited 3: ss is broken"],
    "{}",
    run.describe()
  );
}

/// A passing readback ends the timer within milliseconds of its start. A subshell signalled then can run the shell's EXIT
/// trap, which in the switch removes the work directory. The race shows in only some runs, so the test asks for the
/// cause: ending the timer calls no `kill`.
#[test]
fn test_ending_the_state_timer_sends_no_signal() {
  let sandbox = Sandbox::new();
  let script = r#"
    . "$1"
    WORK="$2"
    kill() { echo "kill $*"; command kill "$@"; }
    server_state_watch
    server_state_discard
  "#;
  let work = tempfile::tempdir().expect("work directory");
  let mut command = harness::command("bash", &sandbox.env());
  command.args(["-c", script, "bash"]);
  command.arg(harness::repo_root().join("scripts/switch/server-state.sh")).arg(work.path());

  let run = harness::run(&mut command);

  assert_eq!((run.code, run.stdout.as_str()), (0, ""), "{}", run.describe());
}

/// Switches to a release whose stand-in treats the version route as `version_route` says, checks that the switch
/// switched back as it does for any failed readback, and returns the state lines the log holds before the stop of that
/// release, with the port.
fn unanswered_readback(version_route: &str) -> (String, u16) {
  let world = World::new();
  let pane = world.start_pane();
  world.start_server(&pane);
  let new_sha = world.new_sha.clone();
  write_behavior(&world.releases.join(&new_sha), &[("version_route", json!(version_route))]);

  let run = world.switch(&["rust", &new_sha]);

  assert_eq!(run.code, 2, "{}", world.report(&run));
  world.assert_untouched();
  let log = world.switch_logs_text();
  let failed = log.find("did not answer 200 (got 000 (curl exit 28").expect("the failed readback");
  let stop =
    failed + log[failed..].find("stopping the old server").expect("the new release's stop");
  let state: Vec<&str> =
    log[failed..stop].lines().filter(|line| line.contains("readback state: ")).collect();
  assert!(
    log[failed..stop].contains("server state read 12s into the readback"),
    "{}",
    world.report(&run)
  );
  (state.join("\n"), world.port)
}

/// The process state of the stand-in server, which is the one listener.
fn listener_state(state: &str) -> &str {
  let line = Regex::new(r"process pid=\d+ state=(\S) .* comm=charliebot-serv").expect("regex");
  line
    .captures(state)
    .unwrap_or_else(|| panic!("no listener line in {state}"))
    .get(1)
    .unwrap()
    .as_str()
}

/// The receive queue of the server's end of the request's connection.
fn request_receive_queue(state: &str, port: u16) -> u32 {
  let line =
    Regex::new(&format!(r"socket ESTAB recv-q=(\d+) send-q=\d+ local=127\.0\.0\.1:{port} "))
      .expect("regex");
  line.captures(state).unwrap_or_else(|| panic!("no connection in {state}"))[1].parse().expect("n")
}

#[test]
#[ignore = "integration"]
fn test_readback_of_a_stopped_server_logs_its_state_and_the_unread_request() {
  let (state, port) = unanswered_readback("stops");

  assert_eq!(listener_state(&state), "T", "{state}");
  assert!(request_receive_queue(&state, port) > 0, "{state}");
  assert!(state.contains("thread tid="), "{state}");
}

#[test]
#[ignore = "integration"]
fn test_readback_of_a_silent_server_logs_a_state_unlike_the_stopped_one() {
  let (state, port) = unanswered_readback("silent");

  assert_eq!(listener_state(&state), "S", "{state}");
  assert_eq!(request_receive_queue(&state, port), 0, "{state}");
}

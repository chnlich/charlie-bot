//! The live capture stage (`scripts/live-capture.sh`) that the switch and a rerun share: the View commits it captures,
//! how one commit's failure leaves the others in place, the exit it reports, and where the access key goes during one
//! capture.

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use charliebot_shell_harness::{self as harness, Env, Run, Sandbox};

use crate::drain_line;
use crate::world::{
  CHROME_RECORDER_STUB, ENDED_RUN_TOKEN, World, desktop_size, install_release, touch_size,
};

/// The run of `body` in a shell that has sourced `scripts/live-capture.sh` for its functions, with the world's clone as
/// the repository the stage reads.
fn capture_functions(world: &World, body: &str) -> Run {
  let mut env = world.env.clone();
  env.insert("CHARLIEBOT_REPO_ROOT".to_string(), world.clone.display().to_string());
  let script = format!("source \"$1\" && {body}");
  let mut command = harness::command("bash", &env);
  command
    .args(["-c", script.as_str(), "bash"])
    .arg(harness::repo_root().join("scripts/live-capture.sh"));
  harness::run(&mut command)
}

/// The stand-in target switch script of the export test: the one capture call `scripts/switch-server.sh` makes, run
/// from the exported tree beside it. The release and the old commit come from the environment the test sets, and the
/// target from the launcher's arguments.
const STAND_IN_SWITCH: &str = r#"#!/usr/bin/env bash
set -euo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
exec "$SCRIPT_DIR/live-capture.sh" --release "$CAPTURE_RELEASE" --name switch_test "$CAPTURE_OLD" "$2"
"#;

/// The switch's export carries the files the page capture imports outside scripts/, so the capture run from the
/// exported tree reaches Chrome. A missing import fails the capture with ERR_MODULE_NOT_FOUND before any Chrome launch.
#[test]
#[ignore = "integration"]
fn test_the_exported_target_tree_carries_the_input_profile_so_its_capture_reaches_chrome() {
  let world = World::new();
  let old = world.git(&world.clone, &["rev-parse", "HEAD"]);
  fs::write(world.clone.join("scripts/switch-server.sh"), STAND_IN_SWITCH)
    .expect("the stand-in target switch");
  world.git(&world.clone, &["add", "scripts/switch-server.sh"]);
  world.git(&world.clone, &["commit", "-q", "-m", "Open the session\n\nView: /?session=5f1c0d2e"]);
  let target = world.git(&world.clone, &["rev-parse", "HEAD"]);

  let (run, chrome_arguments) = world.export_and_capture(&old, &target, "/?session=5f1c0d2e");

  assert_eq!(run.code, 7, "{}", world.report(&run));
  assert!(!run.stdout.contains("ERR_MODULE_NOT_FOUND"), "{}", world.report(&run));
  assert!(!chrome_arguments.is_empty(), "the capture never reached Chrome: {}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_commits_with_views_lists_each_commit_that_carries_a_view_oldest_first() {
  let world = World::new();
  let before = world.git(&world.clone, &["rev-parse", "HEAD"]);
  world.git(&world.clone, &["commit", "-q", "--allow-empty", "-m", "No page in this change"]);
  world.git(
    &world.clone,
    &["commit", "-q", "--allow-empty", "-m", "Open the status panel\n\nView: /?session=abc"],
  );
  let first = world.git(&world.clone, &["rev-parse", "HEAD"]);
  world.git(
    &world.clone,
    &[
      "commit",
      "-q",
      "--allow-empty",
      "-m",
      "Add the plan tray\n\nView: /?session=abc\nView: /plans",
    ],
  );
  let second = world.git(&world.clone, &["rev-parse", "HEAD"]);

  let run = capture_functions(&world, &format!("commits_with_views {before} HEAD"));

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(run.stdout.trim(), format!("{first}\n{second}"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_a_view_the_live_server_does_not_resolve_fails_its_capture_before_any_picture() {
  let world = World::new();
  let before = world.git(&world.clone, &["rev-parse", "HEAD"]);
  world.git(
    &world.clone,
    &["commit", "-q", "--allow-empty", "-m", "Open the session\n\nView: /?session=5f1c0d2e"],
  );
  let short = world.git(&world.clone, &["rev-parse", "--short", "HEAD"]);
  let head = world.git(&world.clone, &["rev-parse", "HEAD"]);

  let (run, captures) = world.live_capture(&before, &head, "/?session=known-session");

  assert_eq!(run.code, 7, "{}", world.report(&run));
  assert!(
    run.stdout.contains(&format!("live screenshot: commit {short}: ")),
    "{}",
    world.report(&run)
  );
  assert!(run.stdout.contains("View line \"View: /?session=5f1c0d2e\""), "{}", world.report(&run));
  assert!(
    captures.is_empty(),
    "a view that does not resolve is not captured: {}",
    world.report(&run)
  );
  assert!(
    run.stdout.contains(&format!("live capture stage: commit {short} failed: ")),
    "{}",
    world.report(&run)
  );
}

#[test]
#[ignore = "integration"]
fn test_a_view_the_live_server_resolves_is_captured_and_judged() {
  let world = World::new();
  let before = world.git(&world.clone, &["rev-parse", "HEAD"]);
  world.git(
    &world.clone,
    &["commit", "-q", "--allow-empty", "-m", "Open the session\n\nView: /?session=5f1c0d2e"],
  );
  let short = world.git(&world.clone, &["rev-parse", "--short", "HEAD"]);
  let head = world.git(&world.clone, &["rev-parse", "HEAD"]);

  let (run, captures) = world.live_capture(&before, &head, "/?session=5f1c0d2e");

  assert_eq!(run.code, 0, "{}", world.report(&run));
  let (width, height) = desktop_size();
  assert_eq!(
    captures,
    vec![format!("/?session=5f1c0d2e {width}x{height}")],
    "{}",
    world.report(&run)
  );
  assert!(
    run.stdout.contains(&format!("view /?session=5f1c0d2e size {width}×{height}")),
    "{}",
    world.report(&run)
  );
  assert!(
    run.stdout.contains(&format!("live view check: commit {short} view /?session=5f1c0d2e shows")),
    "{}",
    world.report(&run)
  );
  assert!(run.stdout.contains("every View commit passed (1 commit(s))"), "{}", world.report(&run));
}

/// The acceptance case: three View commits whose middle View the live server does not resolve. The first and the third
/// are captured and judged; the middle one fails alone, and the stage exits 7 naming it with its reason.
#[test]
#[ignore = "integration"]
fn test_an_unresolvable_middle_view_fails_only_its_commit_and_the_others_are_captured_and_judged() {
  let world = World::new();
  let before = world.git(&world.clone, &["rev-parse", "HEAD"]);
  world.git(
    &world.clone,
    &[
      "commit",
      "-q",
      "--allow-empty",
      "-m",
      "Open the first session\n\nView: /?session=first-session",
    ],
  );
  let first = world.git(&world.clone, &["rev-parse", "--short", "HEAD"]);
  world.git(
    &world.clone,
    &[
      "commit",
      "-q",
      "--allow-empty",
      "-m",
      "Open the missing session\n\nView: /?session=missing-session",
    ],
  );
  let second = world.git(&world.clone, &["rev-parse", "--short", "HEAD"]);
  world
    .git(&world.clone, &["commit", "-q", "--allow-empty", "-m", "Show the plans\n\nView: /plans"]);
  let third = world.git(&world.clone, &["rev-parse", "--short", "HEAD"]);
  let head = world.git(&world.clone, &["rev-parse", "HEAD"]);

  let (width, height) = desktop_size();
  let (run, captures) = world.live_capture(&before, &head, "/?session=first-session\n/plans");

  assert_eq!(run.code, 7, "{}", world.report(&run));
  assert_eq!(
    captures,
    vec![format!("/?session=first-session {width}x{height}"), format!("/plans {width}x{height}")],
    "{}",
    world.report(&run)
  );
  assert!(
    run.stdout.contains(&format!("live screenshot: commit {second}: ")),
    "{}",
    world.report(&run)
  );
  assert!(run.stdout.contains("must name a view on the live server"), "{}", world.report(&run));
  assert!(
    run.stdout.contains(&format!("live capture stage: commit {second} failed: ")),
    "{}",
    world.report(&run)
  );
  assert!(
    run
      .stdout
      .contains(&format!("live view check: commit {first} view /?session=first-session shows")),
    "{}",
    world.report(&run)
  );
  assert!(
    run.stdout.contains(&format!("live view check: commit {third} view /plans shows")),
    "{}",
    world.report(&run)
  );
  assert!(
    !run.stdout.contains(&format!("live capture stage: commit {first} failed")),
    "{}",
    world.report(&run)
  );
  assert!(
    !run.stdout.contains(&format!("live capture stage: commit {third} failed")),
    "{}",
    world.report(&run)
  );
  assert!(run.stdout.contains("1 of 3 View commit(s) failed"), "{}", world.report(&run));
}

/// A plain View commit and a `View (not-found):` commit. The plain one is captured and judged as before. The other is
/// neither captured nor judged: the stage records it `not-visible`, with a reason that names its session, and no
/// verdict is `broken`.
#[test]
#[ignore = "integration"]
fn test_a_not_found_view_is_recorded_not_visible_and_a_plain_view_keeps_its_judge_verdict() {
  let world = World::new();
  let before = world.git(&world.clone, &["rev-parse", "HEAD"]);
  world
    .git(&world.clone, &["commit", "-q", "--allow-empty", "-m", "Show the plans\n\nView: /plans"]);
  let plain = world.git(&world.clone, &["rev-parse", "--short", "HEAD"]);
  let session = "/?session=049e4acf-4c5a-450a-88ba-66f5763cfc58";
  world.git(
    &world.clone,
    &[
      "commit",
      "-q",
      "--allow-empty",
      "-m",
      &format!("Open the removed session\n\nView (not-found): {session}"),
    ],
  );
  let not_found = world.git(&world.clone, &["rev-parse", "--short", "HEAD"]);
  let head = world.git(&world.clone, &["rev-parse", "HEAD"]);
  let (width, height) = desktop_size();

  let (run, captures) = world.live_capture(&before, &head, "/plans");

  assert_eq!(run.code, 7, "{}", world.report(&run));
  assert_eq!(captures, vec![format!("/plans {width}x{height}")], "{}", world.report(&run));
  assert!(
    run.stdout.contains(&format!("live view check: commit {plain} view /plans shows")),
    "{}",
    world.report(&run)
  );
  assert!(
    run.stdout.contains(&format!(
      "live view check: commit {not_found} view {session} not-visible: the session in"
    )),
    "{}",
    world.report(&run)
  );
  assert!(
    run.stdout.contains(&format!(
      "live capture stage: commit {not_found} failed: view {session} not-visible: "
    )),
    "{}",
    world.report(&run)
  );
  assert!(!run.stdout.contains("broken"), "{}", world.report(&run));
  assert!(!run.stdout.contains(&format!("commit {plain} failed")), "{}", world.report(&run));
  assert!(run.stdout.contains("1 of 2 View commit(s) failed"), "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_a_stage_with_nothing_to_capture_runs_on_a_release_that_predates_the_access_key_read() {
  // A switch back runs the stage over the commits from the new release back to the old one. No View line lies in that
  // range, so the stage captures nothing and reads no access key, and the old release's binary runs it.
  let world = World::new();
  let before = world.git(&world.clone, &["rev-parse", "HEAD"]);
  world.git(
    &world.clone,
    &["commit", "-q", "--allow-empty", "-m", "Open the status panel\n\nView: /?session=abc"],
  );
  let after = world.git(&world.clone, &["rev-parse", "HEAD"]);

  let run = world.live_capture_on_release_without_access_key(&after, &before);

  assert_eq!(run.code, 0, "{}", world.report(&run));
  assert!(run.stdout.contains("nothing to capture"), "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_a_failed_live_capture_exits_7_and_keeps_the_new_release_serving() {
  let mut world = World::new();
  world.seed_live_run("run-live", Some("claude-opus"));
  world.record_outcome("run-live", "success");
  let pid = world.live[0].id();

  let run = world.switch_forward_with(pid, &drain_line("run-live"), ":", "return 1");

  assert_eq!(run.code, 7, "{}", world.report(&run));
  assert!(
    !world.root().join("restored").exists(),
    "the switch did not switch back: {}",
    world.report(&run)
  );
  let complete =
    run.stdout.find("SWITCH COMPLETE:").expect("the switch completes before its captures");
  let failed = run.stdout.find("live capture stage failed").expect("the capture stage fails");
  assert!(complete < failed, "{}", world.report(&run));
}

/// The stage's directory of a switch's capture stage, which the tests below read.
fn capture_stage_dir(world: &World) -> std::path::PathBuf {
  world.root().join("logs/live-screenshots/switch_test")
}

/// A switch whose capture stage is pending exits 8, not 7: no commit failed, the new release keeps serving, and nothing
/// is switched back. The judge waits for a live run.
#[test]
#[ignore = "integration"]
fn test_a_pending_live_judge_exits_8_and_keeps_the_new_release_serving() {
  let mut world = World::new();
  world.seed_live_run("run-live", Some("claude-opus"));
  world.record_outcome("run-live", "success");
  let pid = world.live[0].id();

  let run = world.switch_forward_with(pid, &drain_line("run-live"), ":", "return 8");

  assert_eq!(run.code, 8, "{}", world.report(&run));
  assert!(
    !world.root().join("restored").exists(),
    "the switch did not switch back: {}",
    world.report(&run)
  );
  assert!(run.stdout.contains("SWITCH COMPLETE, LIVE JUDGE PENDING"), "{}", world.report(&run));
}

/// The stage of a run that has ended: the live server refuses the run's token at the judge's `backend resolve`.
/// The View is still captured, but nothing is judged and no verdict is written. The stage exits 8 and leaves the
/// pending record.
#[test]
#[ignore = "integration"]
fn test_a_capture_under_an_ended_run_token_writes_captures_and_a_pending_record_and_exits_8() {
  let world = World::new();
  let before = world.git(&world.clone, &["rev-parse", "HEAD"]);
  world.git(
    &world.clone,
    &["commit", "-q", "--allow-empty", "-m", "Open the session\n\nView: /?session=5f1c0d2e"],
  );
  let short = world.git(&world.clone, &["rev-parse", "--short", "HEAD"]);
  let head = world.git(&world.clone, &["rev-parse", "HEAD"]);
  let (width, height) = desktop_size();

  let (run, captures) =
    world.live_capture_as(&before, &head, "/?session=5f1c0d2e", Some(ENDED_RUN_TOKEN));

  assert_eq!(run.code, 8, "{}", world.report(&run));
  assert_eq!(
    captures,
    vec![format!("/?session=5f1c0d2e {width}x{height}")],
    "{}",
    world.report(&run)
  );
  assert!(run.stdout.contains("the judge waits for a live run"), "{}", world.report(&run));
  assert!(
    run.stdout.contains("live capture stage: judge pending a live run"),
    "{}",
    world.report(&run)
  );
  assert!(!run.stdout.contains("every View commit passed"), "{}", world.report(&run));
  let stage = capture_stage_dir(&world);
  assert!(
    !stage.join(&short).join("answer.txt").exists(),
    "a stage with no active run judges nothing"
  );
  assert!(stage.join("pending-judge.txt").is_file(), "{}", world.report(&run));
}

/// The pending record's command, run from a live run, captures again and judges each commit with the run's own token:
/// it writes the verdict and removes the record.
#[test]
#[ignore = "integration"]
fn test_the_pending_command_judges_in_a_live_run_and_removes_the_record() {
  let world = World::new();
  let before = world.git(&world.clone, &["rev-parse", "HEAD"]);
  world.git(
    &world.clone,
    &["commit", "-q", "--allow-empty", "-m", "Open the session\n\nView: /?session=5f1c0d2e"],
  );
  let short = world.git(&world.clone, &["rev-parse", "--short", "HEAD"]);
  let head = world.git(&world.clone, &["rev-parse", "HEAD"]);
  let (ended, _) =
    world.live_capture_as(&before, &head, "/?session=5f1c0d2e", Some(ENDED_RUN_TOKEN));
  assert_eq!(ended.code, 8, "{}", world.report(&ended));
  let stage = capture_stage_dir(&world);
  let record = stage.join("pending-judge.txt");

  let run = world.run_pending_judge(&record, LIVE_RUN_TOKEN);

  assert_eq!(run.code, 0, "{}", world.report(&run));
  assert!(run.stdout.contains("every View commit passed (1 commit(s))"), "{}", world.report(&run));
  let answer =
    fs::read_to_string(stage.join(&short).join("answer.txt")).expect("the judge's answer");
  assert!(answer.contains("VERDICT /?session=5f1c0d2e shows"), "{answer}");
  assert!(!record.exists(), "a judged stage removes its pending record: {}", world.report(&run));
}

/// A switch in a live run judges in line and exits 0 with no pending record. The View is resolved and captured without
/// the run token, so the token the run holds is not the credential that the View's route sees.
#[test]
#[ignore = "integration"]
fn test_a_capture_under_a_live_run_token_judges_in_line_and_exits_0() {
  let world = World::new();
  let before = world.git(&world.clone, &["rev-parse", "HEAD"]);
  world.git(
    &world.clone,
    &["commit", "-q", "--allow-empty", "-m", "Open the session\n\nView: /?session=5f1c0d2e"],
  );
  let short = world.git(&world.clone, &["rev-parse", "--short", "HEAD"]);
  let head = world.git(&world.clone, &["rev-parse", "HEAD"]);
  let (width, height) = desktop_size();

  let (run, captures) =
    world.live_capture_as(&before, &head, "/?session=5f1c0d2e", Some(LIVE_RUN_TOKEN));

  assert_eq!(run.code, 0, "{}", world.report(&run));
  assert_eq!(
    captures,
    vec![format!("/?session=5f1c0d2e {width}x{height}")],
    "{}",
    world.report(&run)
  );
  assert!(run.stdout.contains("every View commit passed (1 commit(s))"), "{}", world.report(&run));
  let stage = capture_stage_dir(&world);
  assert!(stage.join(&short).join("answer.txt").is_file(), "{}", world.report(&run));
  assert!(!stage.join("pending-judge.txt").exists(), "{}", world.report(&run));
}

/// The run token of a live run: the stub release CLI accepts it at `backend resolve` and refuses it at a View route.
const LIVE_RUN_TOKEN: &str = "live-run-token";
const LIVE_KEY: &str = "live-shot-test-key";
const VIEW: &str = "/?session=abc";

/// A View route that refuses a run token, as `/slack-auto-reply` refuses an agent's token: under a live run the stage
/// resolves and captures that View without the token, and the judge runs in line.
#[test]
#[ignore = "integration"]
fn test_a_view_route_that_refuses_a_run_token_is_resolved_and_captured_under_a_live_run() {
  let world = World::new();
  let before = world.git(&world.clone, &["rev-parse", "HEAD"]);
  let view = "/slack-auto-reply?session=41a60284-e69f-5a5c-9567-7b56fc270d59";
  let message = format!("Open the Slack list\n\nView: {view}");
  world.git(&world.clone, &["commit", "-q", "--allow-empty", "-m", message.as_str()]);
  let short = world.git(&world.clone, &["rev-parse", "--short", "HEAD"]);
  let head = world.git(&world.clone, &["rev-parse", "HEAD"]);
  let (width, height) = desktop_size();

  let (run, captures) = world.live_capture_as(&before, &head, view, Some(LIVE_RUN_TOKEN));

  assert_eq!(run.code, 0, "{}", world.report(&run));
  assert_eq!(captures, vec![format!("{view} {width}x{height}")], "{}", world.report(&run));
  assert!(
    run.stdout.contains(&format!("live view check: commit {short} view {view} shows")),
    "{}",
    world.report(&run)
  );
  assert!(run.stdout.contains("every View commit passed (1 commit(s))"), "{}", world.report(&run));
  assert!(!capture_stage_dir(&world).join("pending-judge.txt").exists(), "{}", world.report(&run));
}

/// The two window sizes the fake `screenshots sizes` reports in the judge test: the desktop size, then the touch size.
fn desktop_and_touch_sizes() -> String {
  let (dw, dh) = desktop_size();
  let (tw, th) = touch_size();
  format!("{dw}x{dh} {tw}x{th}")
}

/// One request an origin received: its request target, its raw head, and the status it answered.
#[derive(Clone, Debug)]
struct Seen {
  target: String,
  head: String,
  status: u16,
}

/// The status, content type and body an origin answers one request with.
type Answer = (u16, &'static str, String);

/// An origin's answer to one request, given its request target and its raw head.
type Respond = Arc<dyn Fn(&str, &str) -> Answer + Send + Sync>;

/// Serves the requests of `listener` through `respond`, recording each one. Each connection gets its own thread, so an
/// idle connection that Chrome opens early does not hold up the others. An `OPTIONS` preflight is answered with 204.
fn stand_in_origin(listener: TcpListener, respond: Respond) -> Arc<Mutex<Vec<Seen>>> {
  let seen = Arc::new(Mutex::new(Vec::new()));
  let log = Arc::clone(&seen);
  thread::spawn(move || {
    for stream in listener.incoming() {
      let stream = stream.expect("a connection");
      let (log, respond) = (Arc::clone(&log), Arc::clone(&respond));
      thread::spawn(move || answer(stream, &log, respond.as_ref()));
    }
  });
  seen
}

fn answer(mut stream: TcpStream, seen: &Mutex<Vec<Seen>>, respond: &dyn Fn(&str, &str) -> Answer) {
  stream.set_read_timeout(Some(Duration::from_secs(10))).expect("a read timeout");
  let head = read_head(&mut stream);
  let mut words = head.split_whitespace();
  let method = words.next().unwrap_or_default();
  let target = words.next().unwrap_or_default();
  if method.is_empty() {
    return;
  }
  let (status, content_type, body) =
    if method == "OPTIONS" { (204, "text/plain", String::new()) } else { respond(target, &head) };
  seen.lock().expect("the request log").push(Seen { target: target.to_string(), head, status });
  let response = format!(
    "HTTP/1.1 {status} stand-in\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
     Access-Control-Allow-Origin: *\r\nAccess-Control-Allow-Headers: Authorization\r\nConnection: close\r\n\r\n{body}",
    body.len()
  );
  if let Err(error) = stream.write_all(response.as_bytes()) {
    eprintln!("stand-in origin: writing a response: {error}");
  }
}

/// The request head: the bytes up to the blank line that ends it.
fn read_head(stream: &mut TcpStream) -> String {
  let mut head = Vec::new();
  let mut byte = [0u8];
  while !head.ends_with(b"\r\n\r\n") {
    match stream.read(&mut byte) {
      Ok(0) => break,
      Ok(_) => head.push(byte[0]),
      Err(error) => {
        eprintln!("stand-in origin: reading a request: {error}");
        break;
      }
    }
  }
  String::from_utf8_lossy(&head).into_owned()
}

/// The value of each header that the head carries under `name`, in request order.
fn header_values<'a>(head: &'a str, name: &str) -> Vec<&'a str> {
  head
    .lines()
    .filter_map(|line| {
      let (field, value) = line.split_once(':')?;
      field.trim().eq_ignore_ascii_case(name).then_some(value.trim())
    })
    .collect()
}

/// Whether a request head carries the key as its bearer token or as the access-key cookie.
fn carries_key(head: &str) -> bool {
  let bearer = format!("Bearer {LIVE_KEY}");
  let cookie = format!("charliebot_access_key={LIVE_KEY}");
  header_values(head, "Authorization").contains(&bearer.as_str())
    || header_values(head, "Cookie")
      .iter()
      .any(|value| value.split(';').any(|pair| pair.trim() == cookie))
}

/// The login page the server serves to a browser navigation that carries no key (`login_page.html`).
const LOGIN_PAGE: &str = include_str!("../../../server/src/login_page.html");

/// CharlieBot as the server serves it: every page takes the key, so a navigation without it gets the login page with a
/// 401. A view answers 200 to a request that carries the key. The view's page loads a script from the second origin,
/// and its own fetch to that origin sends the key from localStorage as an Authorization header, the way the web
/// client's fetch wrapper does for every fetch.
fn charliebot(second_port: u16) -> Respond {
  Arc::new(move |_target, head| {
    if !carries_key(head) {
      return (401, "text/html", LOGIN_PAGE.to_string());
    }
    let page = format!(
      "<!doctype html><title>CharlieBot</title>\
       <div id=\"auth-overlay\" style=\"display:none\"><input id=\"auth-key-input\" type=\"password\"></div>\
       <div id=\"sidebar\"></div><div id=\"messages\"></div>\
       <script src=\"http://127.0.0.1:{second_port}/asset.js\"></script>\
       <script>fetch('http://127.0.0.1:{second_port}/api', {{ headers: {{ \
       Authorization: 'Bearer ' + localStorage.getItem('charliebot_access_key') }} }});</script>"
    );
    (200, "text/html", page)
  })
}

/// The second origin: a script and an API route that the view's page reaches.
fn second_origin() -> Respond {
  Arc::new(|target, _head| match target {
    "/asset.js" => (200, "text/javascript", "window.stand_in_asset = true;".to_string()),
    "/api" => (200, "text/plain", "ok".to_string()),
    _ => (404, "text/plain", String::new()),
  })
}

/// One `live-shot.mjs` capture of `view` from `base` at the window size `size`, with the stand-in's access key in the
/// environment.
fn run_live_shot_at(
  sandbox: &Sandbox,
  base: &str,
  view: &str,
  size: (u32, u32),
  out: &Path,
) -> Run {
  live_shot_under(sandbox.env(), base, view, size, out)
}

/// One `live-shot.mjs` capture of `view` from `base` at the desktop window size.
fn run_live_shot(sandbox: &Sandbox, base: &str, view: &str, out: &Path) -> Run {
  run_live_shot_at(sandbox, base, view, desktop_size(), out)
}

/// One `live-shot.mjs` capture of `view` from `base` at the desktop window size, with the load-event limit set to
/// `limit_ms` milliseconds.
fn run_live_shot_with_load_limit(
  sandbox: &Sandbox,
  base: &str,
  view: &str,
  out: &Path,
  limit_ms: u64,
) -> Run {
  let mut env = sandbox.env();
  env.insert("LIVE_SHOT_LOAD_TIMEOUT_MS".to_string(), limit_ms.to_string());
  live_shot_under(env, base, view, desktop_size(), out)
}

/// One `live-shot.mjs` capture under `env`, with the stand-in's access key added to it.
fn live_shot_under(mut env: Env, base: &str, view: &str, size: (u32, u32), out: &Path) -> Run {
  env.insert("CHARLIEBOT_ACCESS_KEY".to_string(), LIVE_KEY.to_string());
  let mut command = harness::command("node", &env);
  command
    .arg(harness::repo_root().join("scripts/live-shot.mjs"))
    .arg(base)
    .arg(view)
    .args([size.0.to_string(), size.1.to_string()])
    .arg(out);
  harness::run(&mut command)
}

/// A stand-in origin that answers every request with the login page, as the server does to a key it does not accept.
fn login_page_only() -> Respond {
  Arc::new(|_target, _head| (401, "text/html", LOGIN_PAGE.to_string()))
}

/// An unrelated page that answers 200. A successful response alone does not make a page the CharlieBot app.
fn unrelated_page() -> Respond {
  Arc::new(|_target, _head| {
    (200, "text/html", "<!doctype html><title>Other page</title>".to_string())
  })
}

/// The app's Diff Viewer page as the server serves it: it sits behind the access gate, and its shell is its own
/// rather than the chat shell, with no marker any other served page shares.
fn diff_page() -> Respond {
  Arc::new(|_target, head| {
    if !carries_key(head) {
      return (401, "text/html", LOGIN_PAGE.to_string());
    }
    (
      200,
      "text/html",
      "<!doctype html><title>Diff Viewer — CharlieBot@test</title><main></main>".to_string(),
    )
  })
}

/// The app's page as the stand-in serves it. Its access-key prompt opens when the page's localStorage holds no key, as
/// the app's startup does (`initAuth` in `web/static/js/config.js`).
const APP_PAGE: &str = r#"<!doctype html><title>CharlieBot</title>
<div id="auth-overlay" style="display:none"><input id="auth-key-input" type="password"></div>
<div id="sidebar"></div><div id="messages"></div>
<script>
if (!localStorage.getItem('charliebot_access_key')) {
  document.getElementById('auth-overlay').style.display = 'flex';
}
</script>"#;

/// A CharlieBot page that renders with a key but gets an unexpected status from the keyless access-gate probe.
fn unexpected_gate_status() -> Respond {
  Arc::new(|_target, head| {
    if carries_key(head) {
      (200, "text/html", APP_PAGE.to_string())
    } else {
      (503, "text/html", "Service Unavailable".to_string())
    }
  })
}

/// The view answers late, and its page opens the access-key prompt when the page holds no key. Requests without the
/// key get the login page; the keyed view answers after 1.5 s.
fn slow_view() -> Respond {
  Arc::new(|_target, head| {
    if !carries_key(head) {
      return (401, "text/html", LOGIN_PAGE.to_string());
    }
    thread::sleep(Duration::from_millis(1500));
    (200, "text/html", APP_PAGE.to_string())
  })
}

/// The view answers with the app's page and its access-key prompt showing, as an app that rejects the key shows.
fn prompt_showing() -> Respond {
  Arc::new(|_target, head| {
    if !carries_key(head) {
      return (401, "text/html", LOGIN_PAGE.to_string());
    }
    let page = APP_PAGE.replace("style=\"display:none\"", "style=\"display:flex\"");
    (200, "text/html", page)
  })
}

/// The view's page loads `/slow.js` as a script, so its load event waits until that script answers. The script answers
/// after `delay`, and the view answers only with the key, as the app does.
fn load_waits_on_script(delay: Duration) -> Respond {
  Arc::new(move |target, head| {
    if target == "/slow.js" {
      thread::sleep(delay);
      return (200, "text/javascript", "window.stand_in_slow = true;".to_string());
    }
    if !carries_key(head) {
      return (401, "text/html", LOGIN_PAGE.to_string());
    }
    (200, "text/html", format!("{APP_PAGE}<script src=\"/slow.js\"></script>"))
  })
}

/// The arguments `live-shot.mjs` hands Chrome at launch. A stub Chrome records them and exits at once, so the capture
/// fails at launch: the recorded arguments are the launch's own, and no page loads. The input profile's blink setting
/// is pinned here, so a change to the profile's launch arguments reaches this test.
#[test]
#[ignore = "integration"]
fn test_the_capture_launches_chrome_with_the_input_profile_and_its_scrollbars_shown() {
  let sandbox = Sandbox::new();
  let chrome = sandbox.dir("chrome").join("chrome");
  let recorded = sandbox.dir("chrome").join("arguments.txt");
  harness::write_executable(&chrome, CHROME_RECORDER_STUB);
  let mut env = sandbox.env();
  env.insert("LIVE_SHOT_CHROME".to_string(), chrome.display().to_string());
  env.insert("LIVE_SHOT_TEST_ARGUMENTS".to_string(), recorded.display().to_string());
  // A failed launch leaves its profile directory in the temporary directory; the sandbox's own directory holds it.
  env.insert("TMPDIR".to_string(), sandbox.dir("tmp").display().to_string());
  env.insert("CHARLIEBOT_ACCESS_KEY".to_string(), LIVE_KEY.to_string());
  let mut command = harness::command("node", &env);
  command
    .arg(harness::repo_root().join("scripts/live-shot.mjs"))
    .arg("http://127.0.0.1:9")
    .arg(VIEW)
    .args([desktop_size().0.to_string(), desktop_size().1.to_string()])
    .arg(sandbox.root().join("view.png"));
  let run = harness::run(&mut command);

  let arguments = fs::read_to_string(&recorded).expect("the stub Chrome recorded its arguments");
  let arguments: Vec<&str> = arguments.lines().collect();
  assert!(
    arguments.contains(&"--remote-debugging-pipe"),
    "the stub was not launched: {arguments:?}"
  );
  assert!(
    !arguments.contains(&"--hide-scrollbars"),
    "the capture hides the scrollbars: {arguments:?}"
  );
  assert!(
    arguments.contains(&"--blink-settings=primaryHoverType=2,primaryPointerType=4"),
    "the capture launches Chrome without the input profile: {arguments:?}"
  );
  assert_eq!(run.code, 1, "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_the_capture_sends_the_key_to_the_charliebot_origin_only() {
  let sandbox = Sandbox::new();
  let second_listener = TcpListener::bind("127.0.0.1:0").expect("a port");
  let second_port = second_listener.local_addr().expect("the port").port();
  let second_seen = stand_in_origin(second_listener, second_origin());
  let first_listener = TcpListener::bind("127.0.0.1:0").expect("a port");
  let first_port = first_listener.local_addr().expect("the port").port();
  let first_seen = stand_in_origin(first_listener, charliebot(second_port));
  let out = sandbox.dir("shots").join("view.png");

  let run = run_live_shot(&sandbox, &format!("http://127.0.0.1:{first_port}"), VIEW, &out);

  assert_eq!(run.code, 0, "{}", run.describe());
  let first = first_seen.lock().expect("the first origin's log").clone();
  let second = second_seen.lock().expect("the second origin's log").clone();
  // The view answers 200 only to a request that carries the key, so 200 is the logged-in render.
  assert!(
    first.iter().any(|seen| seen.target == VIEW && seen.status == 200),
    "the view did not render logged in: {first:?}"
  );
  // The second origin served the script and the fetch, so the checks below cover requests the view made.
  assert!(
    second.iter().any(|seen| seen.target == "/asset.js"),
    "the view loaded no script: {second:?}"
  );
  assert!(
    second.iter().any(|seen| seen.target == "/api"),
    "the view's fetch never arrived: {second:?}"
  );
  for seen in &second {
    assert!(
      header_values(&seen.head, "Authorization").is_empty(),
      "the second origin got an Authorization: {seen:?}"
    );
    assert!(!seen.head.contains(LIVE_KEY), "the second origin got the key: {seen:?}");
  }
}

#[test]
#[ignore = "integration"]
fn test_a_capture_loads_the_view_as_its_only_page_with_the_key() {
  let sandbox = Sandbox::new();
  let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
  let port = listener.local_addr().expect("the port").port();
  let seen = stand_in_origin(listener, slow_view());
  let out = sandbox.dir("shots").join("view.png");

  let run = run_live_shot(&sandbox, &format!("http://127.0.0.1:{port}"), VIEW, &out);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(out.exists(), "the capture wrote no picture: {}", run.describe());
  let seen = seen.lock().expect("the origin's log").clone();
  // The capture loads the view as its only page. A capture that loaded another page first would hold that page's
  // prompt when the view's navigation had not committed, because the page loaded before the key was set.
  let page_loads: Vec<&Seen> = seen
    .iter()
    .filter(|request| {
      header_values(&request.head, "Accept").iter().any(|accept| accept.contains("text/html"))
    })
    .collect();
  assert_eq!(page_loads.len(), 1, "the capture loaded more than the view: {seen:?}");
  assert_eq!(page_loads[0].target, VIEW, "{seen:?}");
  assert!(
    carries_key(&page_loads[0].head),
    "the view's page load went out without the key: {seen:?}"
  );
  assert_eq!(page_loads[0].status, 200, "{seen:?}");
}

/// A page whose load event comes 20 s after it starts is captured: the wait is longer than the limit the capture used
/// before, so a capture that gave up at 15 s would fail here.
#[test]
#[ignore = "integration"]
fn test_a_capture_waits_for_a_load_event_that_comes_after_20_seconds() {
  let sandbox = Sandbox::new();
  let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
  let port = listener.local_addr().expect("the port").port();
  let seen = stand_in_origin(listener, load_waits_on_script(Duration::from_secs(20)));
  let out = sandbox.dir("shots").join("view.png");

  let run = run_live_shot(&sandbox, &format!("http://127.0.0.1:{port}"), VIEW, &out);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(out.exists(), "the capture wrote no picture: {}", run.describe());
  let seen = seen.lock().expect("the origin's log").clone();
  assert!(
    seen.iter().any(|request| request.target == "/slow.js" && request.status == 200),
    "the load event did not wait on the script: {seen:?}"
  );
}

/// A page whose load event never comes fails at the injected limit. The error names how long the capture waited and
/// how many requests were still open; the stalled script is one of them.
#[test]
#[ignore = "integration"]
fn test_a_page_that_never_loads_fails_at_the_load_limit_and_names_the_wait_and_the_open_requests() {
  let sandbox = Sandbox::new();
  let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
  let port = listener.local_addr().expect("the port").port();
  // The script's answer comes an hour later, so the page does not load within the test.
  let _seen = stand_in_origin(listener, load_waits_on_script(Duration::from_secs(3600)));
  let out = sandbox.dir("shots").join("view.png");

  let run =
    run_live_shot_with_load_limit(&sandbox, &format!("http://127.0.0.1:{port}"), VIEW, &out, 2000);

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(!out.exists(), "a page that never loaded wrote a picture: {}", run.describe());
  // The capture measures its wait from the navigation, so a busy runner can overrun the 2 s limit by a few seconds.
  let waited = run
    .stderr
    .split("the page never finished loading: waited ")
    .nth(1)
    .and_then(|rest| rest.split(' ').next())
    .and_then(|secs| secs.parse::<f64>().ok());
  assert!(
    waited.is_some_and(|secs| (2.0..=5.0).contains(&secs)),
    "the error names no wait from 2 to 5 s: {}",
    run.describe()
  );
  let open = run
    .stderr
    .split(", with ")
    .nth(1)
    .and_then(|rest| rest.split(' ').next())
    .and_then(|count| count.parse::<u32>().ok());
  assert!(
    open.is_some_and(|open| open >= 1),
    "the error names no open-request count: {}",
    run.describe()
  );
  assert!(run.stderr.contains("still open"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_a_capture_showing_the_apps_access_key_prompt_fails_and_writes_no_picture() {
  let sandbox = Sandbox::new();
  let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
  let port = listener.local_addr().expect("the port").port();
  let _seen = stand_in_origin(listener, prompt_showing());
  let out = sandbox.dir("shots").join("view.png");

  let run = run_live_shot(&sandbox, &format!("http://127.0.0.1:{port}"), VIEW, &out);

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stderr.contains("the app's access-key prompt covers the page"), "{}", run.describe());
  assert!(
    !out.exists(),
    "a page under the access-key prompt is never written as a picture: {}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn test_a_capture_of_the_access_key_login_page_fails_and_writes_no_picture() {
  let sandbox = Sandbox::new();
  let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
  let port = listener.local_addr().expect("the port").port();
  let _seen = stand_in_origin(listener, login_page_only());
  let out = sandbox.dir("shots").join("view.png");

  let run = run_live_shot(&sandbox, &format!("http://127.0.0.1:{port}"), VIEW, &out);

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    run.stderr.contains("the page is the access-key login page, not the app"),
    "{}",
    run.describe()
  );
  assert!(!out.exists(), "a login page is never written as a picture: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_a_capture_of_an_unrelated_200_page_fails_and_writes_no_picture() {
  let sandbox = Sandbox::new();
  let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
  let port = listener.local_addr().expect("the port").port();
  let _seen = stand_in_origin(listener, unrelated_page());
  let out = sandbox.dir("shots").join("view.png");

  let run = run_live_shot(&sandbox, &format!("http://127.0.0.1:{port}"), VIEW, &out);

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stderr.contains("the page is not the CharlieBot app"), "{}", run.describe());
  assert!(
    !out.exists(),
    "a page outside the app is never written as a picture: {}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn test_a_capture_rejects_an_unexpected_keyless_access_gate_status() {
  let sandbox = Sandbox::new();
  let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
  let port = listener.local_addr().expect("the port").port();
  let _seen = stand_in_origin(listener, unexpected_gate_status());
  let out = sandbox.dir("shots").join("view.png");

  let run = run_live_shot(&sandbox, &format!("http://127.0.0.1:{port}"), VIEW, &out);

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    run.stderr.contains("keyless access-gate probe answered 503, not 401"),
    "{}",
    run.describe()
  );
  assert!(
    !out.exists(),
    "a page with an unexpected access-gate status is never written as a picture: {}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn test_a_capture_accepts_the_charliebot_diff_page() {
  let sandbox = Sandbox::new();
  let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
  let port = listener.local_addr().expect("the port").port();
  let _seen = stand_in_origin(listener, diff_page());
  let out = sandbox.dir("shots").join("diff.png");

  let run = run_live_shot(&sandbox, &format!("http://127.0.0.1:{port}"), "/diff", &out);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(out.exists(), "the Diff Viewer page was not captured: {}", run.describe());
}

/// One view form the release switch captures, with the loads its page makes. Each load is the exact target the page
/// sends, so a request that the guard refuses never reaches the origin.
struct ViewForm {
  /// Names the form in the failure messages and in its picture's file name.
  name: &'static str,
  /// The target the capture opens.
  view: &'static str,
  /// The loads the page makes after its shell: a stylesheet or a script by its path, and a fetch for any other target.
  requests: &'static [&'static str],
  /// Markup that the page adds after its loads, for a write the page makes.
  extra: &'static str,
}

/// The view forms that recent switches captured: the index, a session, token usage, the perfetto viewer over a local
/// trace, an artifact under an absolute path, and the diff page.
const VIEW_FORMS: [ViewForm; 6] = [
  ViewForm {
    name: "root",
    view: "/",
    requests: &[
      "/static/css/tailwind.css?v=1",
      "/static/vendor/fira-code-v27.css",
      "/static/vendor/highlight-github-dark-11.9.0.min.css",
      "/static/vendor/marked-15.0.12.min.js",
      "/api/sessions/groups",
    ],
    extra: "",
  },
  ViewForm {
    name: "session",
    view: "/?session=abc",
    requests: &[
      "/static/css/tailwind.css?v=1",
      "/static/vendor/fira-code-v27.css",
      "/static/vendor/highlight-github-dark-11.9.0.min.css",
      "/static/vendor/marked-15.0.12.min.js",
      "/api/sessions/abc/usage",
    ],
    // The page marks the session read on open; the switch path refuses that write, and the capture still loads.
    extra: "<script>fetch('/api/sessions/abc/read', {method: 'POST'}).catch(() => {});</script>",
  },
  ViewForm {
    name: "token-usage",
    view: "/token-usage",
    requests: &[
      "/static/features/usage/usage.css",
      "/static/features/usage/ext_usage.js",
      "/api/ext-usage",
    ],
    extra: "",
  },
  ViewForm {
    name: "perfetto",
    view: "/perfetto?trace=/absolute_filepath/tmp/trace.json",
    requests: &["/perfetto/merged?trace=%2Fabsolute_filepath%2Ftmp%2Ftrace.json"],
    extra: "",
  },
  ViewForm {
    name: "absolute-html",
    view: "/absolute_filepath/tmp/plan.html",
    // A stylesheet the page names by a relative path resolves beside the file, under the same absolute path.
    requests: &["/absolute_filepath/tmp/plan.css"],
    extra: "",
  },
  ViewForm {
    name: "diff",
    view: "/diff",
    requests: &[
      "/static/css/tailwind.css?v=1",
      "/static/vendor/highlight-github-11.9.0.min.css",
      "/static/vendor/highlight-11.9.0.min.js",
      "/static/vendor/diff-9.0.0.min.js",
      "/static/vendor/diff2html-3.5.0.min.css",
      "/api/git/repos",
    ],
    extra: "",
  },
];

/// The markup that makes one of a page's loads: a stylesheet or a script by its path, and a fetch for any other target.
fn load_markup(request: &str) -> String {
  let path = request.split('?').next().unwrap_or_default();
  if path.ends_with(".css") {
    format!("<link rel=\"stylesheet\" href=\"{request}\">")
  } else if path.ends_with(".js") {
    format!("<script src=\"{request}\"></script>")
  } else {
    format!("<script>fetch('{request}');</script>")
  }
}

/// The answer a stand-in origin gives to one of a view form's loads: an empty asset or an empty JSON body.
fn load_answer(request: &str) -> Answer {
  let path = request.split('?').next().unwrap_or_default();
  let content_type = if path.ends_with(".css") {
    "text/css"
  } else if path.ends_with(".js") {
    "text/javascript"
  } else {
    "application/json"
  };
  (200, content_type, "{}".to_string())
}

/// The origin of one view form. A request with the key gets the view's page, which makes the form's loads, and gets
/// each load's answer. A request without the key gets the login page, as the server answers it.
fn view_form_origin(form: &ViewForm) -> Respond {
  let (view, requests, extra) = (form.view, form.requests, form.extra);
  Arc::new(move |target, head| {
    if !carries_key(head) {
      return (401, "text/html", LOGIN_PAGE.to_string());
    }
    if target == view {
      let loads: String = requests.iter().map(|request| load_markup(request)).collect();
      return (200, "text/html", format!("{APP_PAGE}{loads}{extra}"));
    }
    match requests.iter().find(|request| **request == target) {
      Some(request) => load_answer(request),
      None => (404, "text/plain", String::new()),
    }
  })
}

/// The release switch captures each view form with the guard on. Each form's page loads, each of its loads reaches the
/// origin with the key, and no write reaches the origin. Every form runs, so a failure names each form that loses a view.
#[test]
#[ignore = "integration"]
fn test_the_capture_loads_every_view_form_the_release_switch_captures() {
  let sandbox = Sandbox::new();
  let mut failures = Vec::new();
  for form in VIEW_FORMS.iter() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
    let port = listener.local_addr().expect("the port").port();
    let seen = stand_in_origin(listener, view_form_origin(form));
    let out = sandbox.dir("shots").join(format!("{}.png", form.name));

    let run = run_live_shot(&sandbox, &format!("http://127.0.0.1:{port}"), form.view, &out);

    let seen = seen.lock().expect("the origin's log").clone();
    let arrived: Vec<(&str, u16)> =
      seen.iter().map(|request| (request.target.as_str(), request.status)).collect();
    if run.code != 0 {
      failures.push(format!("{}: the capture failed: {}", form.name, run.describe()));
    }
    if !out.exists() {
      failures.push(format!("{}: no picture was written", form.name));
    }
    let loaded_keyed = |target: &str| {
      seen.iter().any(|request| {
        request.target == target && request.status == 200 && carries_key(&request.head)
      })
    };
    if !loaded_keyed(form.view) {
      failures.push(format!("{}: the view did not load with the key: {arrived:?}", form.name));
    }
    for request in form.requests {
      if !loaded_keyed(request) {
        failures.push(format!("{}: {request} did not load with the key: {arrived:?}", form.name));
      }
    }
    for request in &seen {
      let method = request.head.split_whitespace().next().unwrap_or_default();
      if !matches!(method, "GET" | "HEAD" | "OPTIONS") {
        failures
          .push(format!("{}: a {method} reached the origin for {}", form.name, request.target));
      }
    }
  }
  assert!(
    failures.is_empty(),
    "the release switch loses views it captures today:\n{}",
    failures.join("\n")
  );
}

/// The app's page as the stand-in serves it to a request that carries the key, with `page` as its body. A request
/// without the key gets the login page.
fn keyed_page(page: String) -> Respond {
  Arc::new(move |_target, head| {
    if !carries_key(head) {
      return (401, "text/html", LOGIN_PAGE.to_string());
    }
    (200, "text/html", page.clone())
  })
}

/// The app's page as a browser that did not take the input profile shows it: the script before the app's own answers
/// the hover and pointer queries as a desktop mouse does, at every size.
fn desktop_readings_page() -> Respond {
  let desktop_answers = "window.matchMedia = (query) => ({ media: query, \
    matches: query === '(hover: hover)' || query === '(pointer: fine)' });\n";
  keyed_page(APP_PAGE.replace("<script>\n", &format!("<script>\n{desktop_answers}")))
}

/// The width and height that a PNG's IHDR chunk names.
fn picture_size(path: &Path) -> (u32, u32) {
  let bytes = fs::read(path).expect("the picture");
  let width = u32::from_be_bytes(bytes[16..20].try_into().expect("four bytes"));
  let height = u32::from_be_bytes(bytes[20..24].try_into().expect("four bytes"));
  (width, height)
}

/// A capture at the phone size runs under the touch profile: the page's hover and pointer answers pass the check, and
/// the picture is the phone size.
#[test]
#[ignore = "integration"]
fn test_a_phone_size_capture_passes_the_touch_profile_and_writes_the_phone_size() {
  let sandbox = Sandbox::new();
  let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
  let port = listener.local_addr().expect("the port").port();
  let _seen = stand_in_origin(listener, keyed_page(APP_PAGE.to_string()));
  let out = sandbox.dir("shots").join("phone.png");

  let run =
    run_live_shot_at(&sandbox, &format!("http://127.0.0.1:{port}"), VIEW, touch_size(), &out);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stdout.contains("(hover: none) true"),
    "the phone size has hover: {}",
    run.describe()
  );
  assert!(
    run.stdout.contains("(pointer: coarse) true"),
    "the phone size has a fine pointer: {}",
    run.describe()
  );
  assert_eq!(picture_size(&out), touch_size(), "{}", run.describe());
}

/// The counter-proof of the input profile: the page answers the hover and pointer queries as a desktop mouse at the
/// phone size, so it did not take the profile. The capture ends non-zero with InputProfileRefused named and the size in
/// its message, and it writes no picture.
#[test]
#[ignore = "integration"]
fn test_a_page_that_does_not_take_the_input_profile_fails_the_capture_and_writes_no_picture() {
  let sandbox = Sandbox::new();
  let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
  let port = listener.local_addr().expect("the port").port();
  let _seen = stand_in_origin(listener, desktop_readings_page());
  let out = sandbox.dir("shots").join("phone.png");

  let run =
    run_live_shot_at(&sandbox, &format!("http://127.0.0.1:{port}"), VIEW, touch_size(), &out);

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stderr.contains("InputProfileRefused"), "{}", run.describe());
  let (width, height) = touch_size();
  assert!(
    run.stderr.contains(&format!("the input profile of {width}x{height} did not take effect")),
    "{}",
    run.describe()
  );
  assert!(
    !out.exists(),
    "a page that did not take the profile is never written as a picture: {}",
    run.describe()
  );
}

/// A window size the input profile does not name stops the capture before Chrome starts: the refusal names the size and
/// the sizes it must come from, and no picture is written.
#[test]
#[ignore = "integration"]
fn test_a_window_size_the_input_profile_does_not_name_stops_before_any_picture() {
  let sandbox = Sandbox::new();
  let out = sandbox.dir("shots").join("view.png");

  let run = run_live_shot_at(&sandbox, "http://127.0.0.1:9", VIEW, (800, 600), &out);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.contains("the window size 800×600 is not one of the window sizes"),
    "{}",
    run.describe()
  );
  assert!(!out.exists(), "a size the profile does not name writes no picture: {}", run.describe());
}

/// The capture stage against a server that shows the login page: the commit's capture fails at its size with a line
/// that names the commit, the size and the login page, no picture is kept, and the commit is not judged.
#[test]
#[ignore = "integration"]
fn test_a_login_page_capture_fails_its_commit_and_size_through_the_capture_stage() {
  let world = World::new();
  let before = world.git(&world.clone, &["rev-parse", "HEAD"]);
  world.git(
    &world.clone,
    &["commit", "-q", "--allow-empty", "-m", "Open the session\n\nView: /?session=abc"],
  );
  let short = world.git(&world.clone, &["rev-parse", "--short", "HEAD"]);
  let head = world.git(&world.clone, &["rev-parse", "HEAD"]);
  let listener = world.take_port_listener().expect("the world's held port listener");
  let _seen = stand_in_origin(listener, login_page_only());

  let (width, height) = desktop_size();
  let shown = format!("{width}×{height}");
  let run = world.live_capture_against(world.port, &before, &head, "/?session=abc");

  assert_eq!(run.code, 7, "{}", world.report(&run));
  assert!(
    run.stdout.contains(&format!(
      "live screenshot: commit {short} view /?session=abc size {shown}: live-shot: /?session=abc at {shown}: \
       the page is the access-key login page, not the app"
    )),
    "{}",
    world.report(&run)
  );
  assert!(
    run.stdout.contains(&format!(
      "live capture stage: commit {short} failed: view /?session=abc size {shown}"
    )),
    "{}",
    world.report(&run)
  );
  assert!(
    run.stdout.contains(&format!("live view check: commit {short} not judged")),
    "{}",
    world.report(&run)
  );
  let shots = world.root().join("logs/live-screenshots/switch_test").join(&short);
  let pictures: Vec<String> = fs::read_dir(&shots)
    .expect("the commit's capture directory")
    .map(|entry| entry.expect("a directory entry").file_name().to_string_lossy().into_owned())
    .filter(|name| name.ends_with(".png"))
    .collect();
  assert!(pictures.is_empty(), "a login page is never kept as a picture: {pictures:?}");
}

/// The switch's own capture step, run for real against a target whose View line the live server does not know: the
/// capture fails before any picture, the log names the commit and the line, and the switch exits 7 on the new release.
#[test]
#[ignore = "integration"]
fn test_a_view_the_live_server_does_not_know_exits_7_through_the_switch_and_stays_switched() {
  let mut world = World::new();
  world.seed_live_run("run-live", Some("claude-opus"));
  world.record_outcome("run-live", "success");
  let pid = world.live[0].id();
  world.git(
    &world.clone,
    &["commit", "-q", "--allow-empty", "-m", "Open the session\n\nView: /?session=5f1c0d2e"],
  );
  let target = world.git(&world.clone, &["rev-parse", "HEAD"]);
  let short = world.git(&world.clone, &["rev-parse", "--short", "HEAD"]);
  install_release(&world.releases, &target);

  let run = world.switch_forward_capturing(
    &target,
    pid,
    &drain_line("run-live"),
    "/?session=known-session",
  );

  assert_eq!(run.code, 7, "{}", world.report(&run));
  assert!(
    !world.root().join("restored").exists(),
    "the switch did not switch back: {}",
    world.report(&run)
  );
  let current = fs::read_link(world.releases.join("current")).expect("current names a release");
  assert_eq!(current, Path::new(&target), "the new release stays switched: {}", world.report(&run));
  assert!(
    run.stdout.contains(&format!("live screenshot: commit {short}: ")),
    "{}",
    world.report(&run)
  );
  assert!(run.stdout.contains("View line `View: /?session=5f1c0d2e`"), "{}", world.report(&run));
  assert!(run.stdout.contains("live capture stage failed"), "{}", world.report(&run));
}

fn commit_with_file_and_views(world: &World, message: &str, views: &[&str]) -> (String, String) {
  let file = world.clone.join("web_fixture.txt");
  fs::write(&file, format!("{message}\n")).expect("write fixture");
  world.git(&world.clone, &["add", "web_fixture.txt"]);
  let mut full_message = message.to_string();
  full_message.push_str("\n\n");
  for view in views {
    full_message.push_str(&format!("View: {view}\n"));
  }
  world.git(&world.clone, &["commit", "-q", "-m", &full_message]);
  let target = world.git(&world.clone, &["rev-parse", "HEAD"]);
  let short = world.git(&world.clone, &["rev-parse", "--short", "HEAD"]);
  install_release(&world.releases, &target);
  (target, short)
}

fn setup_judge_world() -> (World, u32) {
  let mut world = World::new();
  world.seed_live_run("run-live", Some("claude-opus"));
  world.record_outcome("run-live", "success");
  let pid = world.live[0].id();
  (world, pid)
}

#[test]
#[ignore = "integration"]
fn test_judge_not_visible_exits_7_logs_commit_view_reason_and_keeps_new_release() {
  let (world, pid) = setup_judge_world();
  let (target, short) = commit_with_file_and_views(&world, "Wrap diff code on phones", &["/diff"]);

  let run = world.switch_forward_live(
    &target,
    pid,
    &drain_line("run-live"),
    "/diff",
    &[(
      "FAKE_JUDGE_STDOUT",
      "VERDICT /diff not-visible All three screenshots show an empty Diff Viewer form.\n",
    )],
  );

  assert_eq!(run.code, 7, "{}", world.report(&run));
  assert!(
    !world.root().join("restored").exists(),
    "the switch did not switch back: {}",
    world.report(&run)
  );
  let current = fs::read_link(world.releases.join("current")).expect("current names a release");
  assert_eq!(current, Path::new(&target), "the new release stays switched: {}", world.report(&run));
  assert!(
    run.stdout.contains(&format!(
      "live view check: commit {short} view /diff not-visible: All three screenshots show an empty Diff Viewer form."
    )),
    "{}",
    world.report(&run)
  );
}

#[test]
#[ignore = "integration"]
fn test_judge_all_views_shows_exits_0_and_logs_one_line_per_view() {
  let (world, pid) = setup_judge_world();
  let (target, short) =
    commit_with_file_and_views(&world, "Update status and plans", &["/?session=abc", "/plans"]);

  let run = world.switch_forward_live(
    &target,
    pid,
    &drain_line("run-live"),
    "/?session=abc\n/plans",
    &[(
      "FAKE_JUDGE_STDOUT",
      "VERDICT /?session=abc shows The status panel shows the updated badge.\n\
       VERDICT /plans shows The plan table renders the new column.\n",
    )],
  );

  assert_eq!(run.code, 0, "{}", world.report(&run));
  assert!(
    run.stdout.contains(&format!(
      "live view check: commit {short} view /?session=abc shows: The status panel shows the updated badge."
    )),
    "{}",
    world.report(&run)
  );
  assert!(
    run.stdout.contains(&format!(
      "live view check: commit {short} view /plans shows: The plan table renders the new column."
    )),
    "{}",
    world.report(&run)
  );
  assert!(run.stdout.contains("SWITCH COMPLETE:"), "{}", world.report(&run));
}

/// One switch to a commit whose `/diff` View the judge shows, with `extra` added to the switch's environment. The judge
/// answers only after its option resolves on the server, so a verdict in the log means the call got through.
fn switch_judge_shows(extra: &[(&str, &str)]) {
  let (world, pid) = setup_judge_world();
  let (target, short) = commit_with_file_and_views(&world, "Show the diff on phones", &["/diff"]);
  let mut judge_env = vec![(
    "FAKE_JUDGE_STDOUT",
    "VERDICT /diff shows The diff viewer renders the commit's change.\n",
  )];
  judge_env.extend_from_slice(extra);

  let run = world.switch_forward_live(&target, pid, &drain_line("run-live"), "/diff", &judge_env);

  assert_eq!(run.code, 0, "{}", world.report(&run));
  assert!(
    run.stdout.contains(&format!(
      "live view check: commit {short} view /diff shows: The diff viewer renders the commit's change."
    )),
    "{}",
    world.report(&run)
  );
  assert!(run.stdout.contains("SWITCH COMPLETE:"), "{}", world.report(&run));
}

/// The switch inherits the token of a run that has ended. The server refuses that token at the judge's
/// `backend resolve`, so the judge waits for a live run: no judge runs under the access key here, and the switch
/// exits 8.
#[test]
#[ignore = "integration"]
fn test_a_switch_that_inherits_an_ended_run_token_leaves_its_judge_pending() {
  let (world, pid) = setup_judge_world();
  let (target, short) = commit_with_file_and_views(&world, "Show the diff on phones", &["/diff"]);
  let judge_env = [
    ("FAKE_JUDGE_STDOUT", "VERDICT /diff shows The diff viewer renders the commit's change.\n"),
    ("CHARLIEBOT_RUN_TOKEN", ENDED_RUN_TOKEN),
  ];

  let run = world.switch_forward_live(&target, pid, &drain_line("run-live"), "/diff", &judge_env);

  assert_eq!(run.code, 8, "{}", world.report(&run));
  assert!(run.stdout.contains("SWITCH COMPLETE, LIVE JUDGE PENDING"), "{}", world.report(&run));
  assert!(
    !run.stdout.contains(&format!("live view check: commit {short} view /diff shows")),
    "{}",
    world.report(&run)
  );
}

/// A switch from a plain shell carries no run token, and its judge call runs on the access key the same way.
#[test]
#[ignore = "integration"]
fn test_judge_runs_on_the_access_key_from_a_shell_without_a_run_token() {
  switch_judge_shows(&[]);
}

#[test]
#[ignore = "integration"]
fn test_judge_broken_verdict_exits_7_and_logs_reason() {
  let (world, pid) = setup_judge_world();
  let (target, short) = commit_with_file_and_views(&world, "Render plans page", &["/plans"]);

  let run = world.switch_forward_live(
    &target,
    pid,
    &drain_line("run-live"),
    "/plans",
    &[("FAKE_JUDGE_STDOUT", "VERDICT /plans broken The page rendered a blank 500 error screen.\n")],
  );

  assert_eq!(run.code, 7, "{}", world.report(&run));
  assert!(!world.root().join("restored").exists(), "{}", world.report(&run));
  assert!(
    run.stdout.contains(&format!(
      "live view check: commit {short} view /plans broken: The page rendered a blank 500 error screen."
    )),
    "{}",
    world.report(&run)
  );
}

#[test]
#[ignore = "integration"]
fn test_judge_missing_verdict_exits_7_and_logs_missing() {
  let (world, pid) = setup_judge_world();
  let (target, short) =
    commit_with_file_and_views(&world, "Update two views", &["/?session=abc", "/plans"]);

  let run = world.switch_forward_live(
    &target,
    pid,
    &drain_line("run-live"),
    "/?session=abc\n/plans",
    &[("FAKE_JUDGE_STDOUT", "VERDICT /?session=abc shows The panel shows the change.\n")],
  );

  assert_eq!(run.code, 7, "{}", world.report(&run));
  assert!(!world.root().join("restored").exists(), "{}", world.report(&run));
  assert!(
    run.stdout.contains(&format!("live view check: commit {short} view /plans missing verdict")),
    "{}",
    world.report(&run)
  );
}

#[test]
#[ignore = "integration"]
fn test_judge_unrecognized_verdict_exits_7_and_logs_unrecognized() {
  let (world, pid) = setup_judge_world();
  let (target, short) = commit_with_file_and_views(&world, "Update diff header", &["/diff"]);

  let run = world.switch_forward_live(
    &target,
    pid,
    &drain_line("run-live"),
    "/diff",
    &[("FAKE_JUDGE_STDOUT", "VERDICT /diff maybe Could not tell from screenshot.\n")],
  );

  assert_eq!(run.code, 7, "{}", world.report(&run));
  assert!(!world.root().join("restored").exists(), "{}", world.report(&run));
  assert!(
    run.stdout.contains(&format!(
      "live view check: commit {short} view /diff unrecognized verdict 'maybe'"
    )),
    "{}",
    world.report(&run)
  );
}

#[test]
#[ignore = "integration"]
fn test_judge_backend_run_failure_exits_7_and_logs_error() {
  let (world, pid) = setup_judge_world();
  let (target, short) = commit_with_file_and_views(&world, "Update diff header", &["/diff"]);

  let run = world.switch_forward_live(
    &target,
    pid,
    &drain_line("run-live"),
    "/diff",
    &[("FAKE_JUDGE_EXIT_CODE", "1"), ("FAKE_JUDGE_STDERR", "gateway returned 503 overloaded")],
  );

  assert_eq!(run.code, 7, "{}", world.report(&run));
  assert!(!world.root().join("restored").exists(), "{}", world.report(&run));
  assert!(
    run.stdout.contains(&format!("live view check: commit {short}: judge failed:")),
    "{}",
    world.report(&run)
  );
  assert!(run.stdout.contains("gateway returned 503 overloaded"), "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_judge_unset_calls_config_exits_7_and_logs_missing_key() {
  let (world, pid) = setup_judge_world();
  let (target, short) = commit_with_file_and_views(&world, "Update diff header", &["/diff"]);

  let run = world.switch_forward_live(
    &target,
    pid,
    &drain_line("run-live"),
    "/diff",
    &[("FAKE_JUDGE_CHECK_CONFIG", "1")],
  );

  assert_eq!(run.code, 7, "{}", world.report(&run));
  assert!(!world.root().join("restored").exists(), "{}", world.report(&run));
  assert!(
    run.stdout.contains(&format!("live view check: commit {short}: judge failed:")),
    "{}",
    world.report(&run)
  );
  assert!(run.stdout.contains("backends.calls.judge"), "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_judge_verdict_with_leading_text_on_same_line_is_accepted() {
  let (world, pid) = setup_judge_world();
  let (target, short) =
    commit_with_file_and_views(&world, "Adjust badge color", &["/?session=abc"]);

  let run = world.switch_forward_live(
    &target,
    pid,
    &drain_line("run-live"),
    "/?session=abc",
    &[(
      "FAKE_JUDGE_STDOUT",
      "I need to read the screenshots.VERDICT /?session=abc shows The badge uses the new color.\n",
    )],
  );

  assert_eq!(run.code, 0, "{}", world.report(&run));
  assert!(
    run.stdout.contains(&format!(
      "live view check: commit {short} view /?session=abc shows: The badge uses the new color."
    )),
    "{}",
    world.report(&run)
  );
}

#[test]
#[ignore = "integration"]
fn test_judge_task_file_and_working_dir_include_commit_diff_views_and_pngs() {
  let (world, pid) = setup_judge_world();
  let (target, short) =
    commit_with_file_and_views(&world, "Style the status header", &["/?session=abc", "/plans"]);
  let record_dir = world.root().join("judge-record");
  let record_dir_str = record_dir.display().to_string();

  let run = world.switch_forward_live(
    &target,
    pid,
    &drain_line("run-live"),
    "/?session=abc\n/plans",
    &[
      ("FAKE_SCREENSHOT_SIZES", desktop_and_touch_sizes().as_str()),
      ("FAKE_JUDGE_RECORD_DIR", &record_dir_str),
      (
        "FAKE_JUDGE_STDOUT",
        "VERDICT /?session=abc shows Status header matches.\nVERDICT /plans shows Plans view unaffected.\n",
      ),
    ],
  );

  assert_eq!(run.code, 0, "{}", world.report(&run));
  let shot_dir = world.logs.join("live-screenshots/switch_test").join(&short);
  let recorded_cwd = fs::read_to_string(record_dir.join("cwd.txt")).expect("cwd.txt");
  assert_eq!(Path::new(recorded_cwd.trim()), shot_dir.as_path());

  let args = fs::read_to_string(record_dir.join("args.txt")).expect("args.txt");
  let arg_lines: Vec<&str> = args.lines().collect();
  assert!(arg_lines.windows(2).any(|w| w == ["--call", "judge"]), "{args}");
  assert!(arg_lines.contains(&"--task-file"), "{args}");
  assert!(!arg_lines.contains(&"--one-shot"), "never pass --one-shot: {args}");

  assert!(shot_dir.join("task.md").is_file());
  assert!(shot_dir.join("answer.txt").is_file());
  assert!(shot_dir.join("events.ndjson").is_file());

  let task_md = fs::read_to_string(record_dir.join("task.md")).expect("task.md");
  assert!(task_md.contains("# Live view check"), "{task_md}");
  assert!(task_md.contains("Style the status header"), "{task_md}");
  assert!(task_md.contains("web_fixture.txt | 1 +"), "{task_md}");
  assert!(task_md.contains("diff --git a/web_fixture.txt b/web_fixture.txt"), "{task_md}");
  assert!(task_md.contains("- View: /?session=abc"), "{task_md}");
  assert!(task_md.contains("- View: /plans"), "{task_md}");

  let cwd_entries =
    fs::read_to_string(record_dir.join("cwd_entries.txt")).expect("cwd_entries.txt");
  let pngs: Vec<&str> = cwd_entries.lines().filter(|name| name.ends_with(".png")).collect();
  assert_eq!(pngs.len(), 4, "expected 2 views x 2 sizes = 4 PNGs: {cwd_entries}");
  for png in pngs {
    assert!(task_md.contains(png), "task.md missing PNG {png}: {task_md}");
  }
}

/// The added lines are two bytes per character, so the diff is over the limit in bytes and under it in characters.
#[test]
#[ignore = "integration"]
fn test_judge_reads_a_diff_too_large_for_the_task_file_from_commit_diff() {
  let (world, pid) = setup_judge_world();
  fs::write(world.clone.join("large_fixture.txt"), format!("{}\n", "é".repeat(60)).repeat(1_800))
    .expect("write the large fixture");
  world.git(&world.clone, &["add", "large_fixture.txt"]);
  let (target, short) = commit_with_file_and_views(&world, "Reformat the fixtures", &["/plans"]);
  let record_dir = world.root().join("judge-record");
  let record_dir_str = record_dir.display().to_string();

  let run = world.switch_forward_live(
    &target,
    pid,
    &drain_line("run-live"),
    "/plans",
    &[
      ("FAKE_JUDGE_RECORD_DIR", &record_dir_str),
      ("FAKE_JUDGE_STDOUT", "VERDICT /plans shows Plans view unaffected.\n"),
    ],
  );

  assert_eq!(run.code, 0, "{}", world.report(&run));
  assert!(
    run.stdout.contains(&format!("live view check: commit {short} view /plans shows")),
    "{}",
    world.report(&run)
  );
  let shot_dir = world.logs.join("live-screenshots/switch_test").join(&short);
  let commit_diff = fs::read_to_string(shot_dir.join("commit.diff")).expect("commit.diff");
  let diff = world.git(&world.clone, &["diff", &format!("{target}~1..{target}")]);
  assert!(diff.len() > 200_000 && diff.chars().count() < 200_000, "{}", diff.len());
  assert_eq!(commit_diff.trim_end(), diff.trim_end());

  let task_md = fs::read_to_string(record_dir.join("task.md")).expect("task.md");
  assert!(task_md.len() < 200_000, "task.md is {} bytes", task_md.len());
  assert!(task_md.contains("commit.diff"), "{task_md}");
  assert!(task_md.contains(&commit_diff.len().to_string()), "{task_md}");
  assert!(!task_md.contains("diff --git"), "{task_md}");
  assert!(task_md.contains("Reformat the fixtures"), "{task_md}");
  assert!(task_md.contains("large_fixture.txt |"), "{task_md}");
  assert!(task_md.contains("- View: /plans"), "{task_md}");
}

#[test]
#[ignore = "integration"]
fn test_two_views_sharing_first_80_chars_produce_distinct_png_filenames() {
  let (world, pid) = setup_judge_world();
  let prefix = "/diff?repo=~/workspace/charlie-bot&base=0123456789abcdef0123456789abcdef01234567&";
  assert!(prefix.len() > 80);
  let view_a = format!("{prefix}head=aaaaaaa");
  let view_b = format!("{prefix}head=bbbbbbb");
  let (target, short) =
    commit_with_file_and_views(&world, "Two long diff views", &[&view_a, &view_b]);
  let known = format!("{view_a}\n{view_b}");
  let stdout =
    format!("VERDICT {view_a} shows View A rendered.\nVERDICT {view_b} shows View B rendered.\n");

  let run = world.switch_forward_live(
    &target,
    pid,
    &drain_line("run-live"),
    &known,
    &[("FAKE_JUDGE_STDOUT", &stdout)],
  );

  assert_eq!(run.code, 0, "{}", world.report(&run));
  let shot_dir = world.logs.join("live-screenshots/switch_test").join(&short);
  let pngs: Vec<String> = fs::read_dir(&shot_dir)
    .expect("shot dir")
    .filter_map(|entry| {
      let name = entry.expect("entry").file_name().to_string_lossy().into_owned();
      name.ends_with(".png").then_some(name)
    })
    .collect();
  assert_eq!(pngs.len(), 2, "two distinct PNGs expected for two long views: {pngs:?}");
  assert_ne!(pngs[0], pngs[1]);
}

/// A second switch restarts the server under a running capture stage, which holds nothing against it. A call that the
/// restart broke runs again against the new server, so the first switch's captures are not failed by the second.
#[test]
#[ignore = "integration"]
fn test_a_capture_call_broken_by_a_server_restart_runs_again() {
  let world = World::new();
  let marker = world.root().join("restarted");
  let body = format!(
    "SERVER_AT_START=1; server_answers() {{ :; }}; \
     server_instance() {{ if [ -e '{marker}' ]; then echo new; else echo old; fi; }}; \
     call() {{ if [ ! -e '{marker}' ]; then touch '{marker}'; return 1; fi; echo second; }}; \
     across_restarts '{out}' call && cat '{out}'",
    marker = marker.display(),
    out = world.root().join("call.out").display(),
  );

  let run = capture_functions(&world, &body);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stdout.contains("second"), "{}", run.describe());
}

/// The switch frees the host release lock before its capture stage, so the next release or switch is not refused while
/// the captures run.
#[test]
#[ignore = "integration"]
fn test_the_release_lock_is_free_once_the_switch_frees_it() {
  let world = World::new();
  let body = "release_lock_take switch-server.sh abc && ! flock -n \"$RELEASE_LOCK_FILE\" true \
              && free_release_lock && flock -n \"$RELEASE_LOCK_FILE\" true && [ ! -e \"$RELEASE_LOCK_RECORD\" ]";

  let run = world.disk_command(body);

  assert_eq!(run.code, 0, "{}", run.describe());
}

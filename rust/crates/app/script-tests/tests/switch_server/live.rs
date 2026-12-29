//! The release page check and the read-only browser it uses.

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use charliebot_shell_harness::{self as harness, Env, Run, Sandbox};
use chrono::Utc;

use crate::drain_line;
use crate::world::{CHROME_RECORDER_STUB, SESSION, World, desktop_size, touch_size};

#[test]
#[ignore = "integration"]
fn a_failed_page_check_switches_back_before_completion() {
  let mut world = World::new();
  world.seed_live_run("run-live", Some("claude-opus"));
  world.record_outcome("run-live", "success");
  let pid = world.live[0].id();

  let run = world.switch_forward_with(pid, &drain_line("run-live"), ":", "return 1");

  assert_eq!(run.code, 2, "{}", world.report(&run));
  assert!(world.root().join("restored").exists());
  assert!(!run.stdout.contains("SWITCH COMPLETE"));
}

const LIVE_KEY: &str = "live-shot-test-key";
const VIEW: &str = "/?session=abc";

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

/// Whether a request head carries the key as its bearer token.
fn carries_key(head: &str) -> bool {
  header_values(head, "Authorization").contains(&format!("Bearer {LIVE_KEY}").as_str())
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

/// What one page check handed the stand-in Chrome: the launch's arguments and the environment of each call.
struct Launch {
  arguments: Vec<String>,
  environment: String,
  run: Run,
}

impl Launch {
  fn profile(&self) -> &str {
    self
      .arguments
      .iter()
      .find_map(|argument| argument.strip_prefix("--user-data-dir="))
      .expect("the launch names a profile")
  }
}

/// Runs the repository's `script` with a stand-in Chrome, which records the launch and exits at once. The script's own
/// environment holds the access key. A failed launch leaves its profile behind, so this removes it.
fn launch_stand_in_chrome(sandbox: &Sandbox, script: &str, args: &[&str]) -> Launch {
  let chrome = sandbox.dir("chrome").join("chrome");
  let recorded = sandbox.dir("chrome").join("arguments.txt");
  let environment = sandbox.dir("chrome").join("environment.txt");
  harness::write_executable(&chrome, CHROME_RECORDER_STUB);
  let mut env = sandbox.env();
  env.insert("LIVE_SHOT_CHROME".to_string(), chrome.display().to_string());
  env.insert("LIVE_SHOT_TEST_ARGUMENTS".to_string(), recorded.display().to_string());
  env.insert("LIVE_SHOT_TEST_ENVIRONMENT".to_string(), environment.display().to_string());
  env.insert("CHARLIEBOT_ACCESS_KEY".to_string(), LIVE_KEY.to_string());
  let mut command = harness::command("node", &env);
  command.arg(harness::repo_root().join(script)).args(args);
  let run = harness::run(&mut command);

  let arguments = fs::read_to_string(&recorded).expect("the stub Chrome recorded its arguments");
  let launch = Launch {
    arguments: arguments.lines().map(str::to_string).collect(),
    environment: fs::read_to_string(&environment)
      .expect("the stub Chrome recorded its environment"),
    run,
  };
  drop(fs::remove_dir_all(launch.profile()));
  launch
}

/// One `live-shot.mjs` capture against the stand-in Chrome. No page loads.
fn launch_live_shot(sandbox: &Sandbox) -> Launch {
  let (width, height) = (desktop_size().0.to_string(), desktop_size().1.to_string());
  let out = sandbox.root().join("view.png").display().to_string();
  launch_stand_in_chrome(
    sandbox,
    "scripts/live-shot.mjs",
    &["http://127.0.0.1:9", VIEW, &width, &height, &out],
  )
}

/// The arguments `live-shot.mjs` hands Chrome at launch. The capture fails at launch, so the recorded arguments are the
/// launch's own. The input profile's blink setting is pinned here, so a change to the profile's launch arguments
/// reaches this test.
#[test]
#[ignore = "integration"]
fn test_the_capture_launches_chrome_with_the_input_profile_and_its_scrollbars_shown() {
  let sandbox = Sandbox::new();

  let launch = launch_live_shot(&sandbox);

  let arguments: Vec<&str> = launch.arguments.iter().map(String::as_str).collect();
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
  assert_eq!(launch.run.code, 1, "{}", launch.run.describe());
}

/// The page checks put the access key into their browser's profile, so the profile is in memory, and the browser
/// itself gets no key from its environment.
#[test]
#[ignore = "integration"]
fn test_the_page_checks_keep_the_access_key_off_disk_and_out_of_the_browser_environment() {
  let sandbox = Sandbox::new();
  let out = sandbox.root().join("chat.json").display().to_string();
  let deadline = (Utc::now().timestamp_millis() + 60_000).to_string();
  let chat_args = ["http://127.0.0.1:9", SESSION, "hi", "mark", &out, &deadline];
  let launches = [
    ("live-shot.mjs", launch_live_shot(&sandbox)),
    (
      "chat-check.mjs",
      launch_stand_in_chrome(&Sandbox::new(), "scripts/switch/chat-check.mjs", &chat_args),
    ),
  ];

  for (script, launch) in launches {
    let profile = launch.profile();
    assert!(profile.starts_with("/dev/shm/"), "{script}: the profile is at {profile}");
    assert!(
      !launch.environment.contains(LIVE_KEY),
      "{script}: the browser's environment holds the access key"
    );
  }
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
  assert!(run.stderr.contains("(loadavg "), "{}", run.describe());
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

/// One view form live-shot supports, with the loads its page makes. Each load is the exact target the page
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

/// Live-shot captures each view form with the guard on. Each form's page loads, each of its loads reaches the
/// origin with the key, and no write reaches the origin. Every form runs, so a failure names each form that loses a view.
#[test]
#[ignore = "integration"]
fn test_the_capture_loads_each_view_form_with_the_guard_on() {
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
    "the read guard prevented a page from loading:\n{}",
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

#[test]
#[ignore = "integration"]
fn the_page_check_retries_and_names_http_and_script_failures() {
  let sandbox = Sandbox::new();
  let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
  let port = listener.local_addr().unwrap().port();
  let app = keyed_page(APP_PAGE.to_owned());
  let seen = stand_in_origin(
    listener,
    Arc::new(move |target, head| {
      if !carries_key(head) {
        return app(target, head);
      }
      match target {
        "/api/sessions/" => (200, "application/json", r#"[{"id":"new"},{"id":"old"}]"#.to_string()),
        "/home" => (500, "text/plain", "failed".to_string()),
        "/diff" => (200, "text/html", format!("{APP_PAGE}<script>throw Error('boom')</script>")),
        _ => app(target, head),
      }
    }),
  );
  let mut command =
    harness::command(harness::repo_root().join("scripts/live-capture.sh"), &sandbox.env());
  command.env("CHARLIEBOT_ACCESS_KEY", LIVE_KEY).arg(port.to_string()).arg(sandbox.dir("shots"));
  let run = harness::run(&mut command);
  assert_ne!(run.code, 0, "{}", run.describe());
  for (page, reason) in [("/home", "500"), ("/diff", "boom")] {
    for size in ["1920x955", "859x826", "411x830"] {
      for attempt in [1, 2] {
        let failed = format!("{page} {size} attempt {attempt}");
        assert!(
          run.stderr.lines().any(|line| line.contains(&failed) && line.contains(reason)),
          "{}",
          run.describe()
        );
      }
    }
  }
  let requests = seen.lock().unwrap();
  assert_eq!(requests.iter().filter(|r| r.target == "/?session=new" && r.status == 200).count(), 3);
}

#[test]
#[ignore = "integration"]
fn preflight_refuses_unusable_node_or_missing_chrome_before_stop() {
  for missing in ["node", "Chrome"] {
    let mut world = World::new();
    if missing == "node" {
      world.sandbox.stub("node", "exit 127");
    } else {
      fs::remove_file(world.sandbox.bin().join("node")).unwrap();
      world
        .env
        .insert("LIVE_SHOT_CHROME".to_string(), world.root().join("absent").display().to_string());
    }
    let pane = world.start_pane();
    world.start_server(&pane);
    let run = world.switch(&["rust", &world.new_sha]);
    assert_eq!(run.code, 1, "{}", world.report(&run));
    assert!(world.switch_logs_text().contains(missing), "{}", world.report(&run));
    world.assert_untouched();
  }
}

#[test]
#[ignore = "integration"]
fn slow_pages_can_take_more_than_one_load_window_and_report_host_load_on_timeout() {
  let sandbox = Sandbox::new();
  sandbox.stub("curl", r#"echo '[{"id":"new"}]'"#);
  // Scale the clock by 30. Each page takes half a second, and six batches need at least three.
  sandbox.stub(
    "timeout",
    r#"
limit=$3
shift 3
exec /usr/bin/timeout "$((limit / 30))" "$@"
"#,
  );
  // One pair fails its first attempt.
  let failed_once = sandbox.dir("state").join("failed-once");
  sandbox.stub(
    "node",
    &r#"
[ "${LIVE_SHOT_LOAD_TIMEOUT_MS:-60000}" = 60000 ] || exit 1
if [ "$3 $4" = "/diff 411" ] && [ ! -e '{failed_once}' ]; then touch '{failed_once}'; exit 1; fi
sleep 0.5
touch "$6"
"#
    .replace("{failed_once}", &failed_once.display().to_string()),
  );
  let shots = sandbox.dir("shots");
  let mut command =
    harness::command(harness::repo_root().join("scripts/live-capture.sh"), &sandbox.env());
  command.env("CHARLIEBOT_ACCESS_KEY", LIVE_KEY).arg("1").arg(&shots);
  let run = harness::run(&mut command);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(fs::read_dir(shots).unwrap().count(), 24);
  // A passing run prints one line for all pages, so the switch's log keeps its earlier warnings in view. The retried
  // pair still shows: its failed attempt has a line, and the summary counts it.
  let summary: Vec<&str> = run.stdout.lines().collect();
  assert_eq!(summary.len(), 1, "{}", run.describe());
  assert!(summary[0].contains(" 24 ") && summary[0].contains(" 1 "), "{}", run.describe());
  assert_eq!(run.stderr.lines().count(), 1, "{}", run.describe());
  assert!(run.stderr.contains("/diff 411x830 attempt 1"), "{}", run.describe());

  // A home with no open session passes on the seven other pages.
  sandbox.stub("curl", "echo '[]'");
  let empty = sandbox.dir("empty-home-shots");
  let mut no_session =
    harness::command(harness::repo_root().join("scripts/live-capture.sh"), &sandbox.env());
  no_session.env("CHARLIEBOT_ACCESS_KEY", LIVE_KEY).arg("1").arg(&empty);
  let run = harness::run(&mut no_session);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(fs::read_dir(empty).unwrap().count(), 21);
  sandbox.stub("timeout", "exit 124");
  let run = harness::run(&mut command);
  assert_eq!(run.code, 124, "{}", run.describe());
  assert!(
    run.stderr.split_whitespace().filter(|word| word.parse::<f64>().is_ok()).count() >= 3,
    "{}",
    run.describe()
  );
}

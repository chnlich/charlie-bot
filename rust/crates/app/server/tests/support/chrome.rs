//! A headless Chrome that an integration check drives over its DevTools pipe. Chrome reads its commands from its fd 3 and
//! writes its replies to its fd 4, so the check opens no port. `chrome_binary` names the Chrome that
//! CHARLIEBOT_TEST_CHROME_BIN gives, and it panics when that variable or the file it names is missing: a check never
//! skips.

use std::collections::VecDeque;
use std::env;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, PipeReader, PipeWriter, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use serde_json::{Value, json};

/// How long one DevTools call or one page navigation may take.
const PAGE_LOAD_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a loaded page runs before the check reads it.
const PAGE_SETTLE: Duration = Duration::from_secs(3);
/// Replaces the shell with the browser: the shell's stdin is the pipe Chrome reads its commands from (fd 3), and its
/// stdout is the pipe Chrome writes its replies to (fd 4). Stdin and stdout then point at /dev/null.
const PIPE_LAUNCHER: &str = r#"exec "$0" "$@" 3<&0 4>&1 </dev/null >/dev/null"#;

/// The headless Chrome that CHARLIEBOT_TEST_CHROME_BIN names.
pub fn chrome_binary() -> PathBuf {
  let chrome = env::var_os("CHARLIEBOT_TEST_CHROME_BIN")
    .map(PathBuf::from)
    .expect("CHARLIEBOT_TEST_CHROME_BIN names the headless Chrome this check drives");
  assert!(chrome.is_file(), "CHARLIEBOT_TEST_CHROME_BIN names no file: {}", chrome.display());
  chrome
}

/// The DevTools protocol over Chrome's pipe transport. Commands are written to Chrome's fd 3 and its replies come from
/// fd 4, each message closed by a NUL byte. Events that arrive while a call waits are kept in the queue.
struct Cdp {
  commands: PipeWriter,
  replies: Receiver<Value>,
  next_id: u64,
  queued: VecDeque<Value>,
}

impl Cdp {
  fn call(&mut self, session: Option<&str>, method: &str, params: Value) -> Value {
    let id = self.next_id;
    self.next_id += 1;
    let mut message = json!({"id": id, "method": method, "params": params});
    if let Some(session) = session {
      message["sessionId"] = json!(session);
    }
    let mut bytes = message.to_string().into_bytes();
    bytes.push(0);
    self.commands.write_all(&bytes).expect("the DevTools call writes");
    let deadline = Instant::now() + PAGE_LOAD_TIMEOUT;
    loop {
      let value = self.read_until(deadline).unwrap_or_else(|| {
        panic!("the DevTools call {method} got no answer within {PAGE_LOAD_TIMEOUT:?}")
      });
      if value.get("id").and_then(Value::as_u64) == Some(id) {
        if let Some(error) = value.get("error") {
          panic!("the DevTools call {method} failed: {error}");
        }
        return value.get("result").cloned().unwrap_or(Value::Null);
      }
      self.queued.push_back(value);
    }
  }

  /// The next reply, or `None` when the deadline passes first.
  fn read_until(&mut self, deadline: Instant) -> Option<Value> {
    let remaining = deadline.checked_duration_since(Instant::now())?;
    match self.replies.recv_timeout(remaining) {
      Ok(value) => Some(value),
      Err(RecvTimeoutError::Timeout) => None,
      Err(RecvTimeoutError::Disconnected) => panic!("Chrome closed its DevTools pipe"),
    }
  }

  /// Keeps reading events until the deadline, so the queue holds what the page did in that time.
  fn settle(&mut self, duration: Duration) {
    let deadline = Instant::now() + duration;
    while let Some(value) = self.read_until(deadline) {
      self.queued.push_back(value);
    }
  }
}

/// Sends each NUL-closed reply that Chrome writes to its fd 4, until Chrome closes the pipe.
fn forward_replies(replies: PipeReader, sender: Sender<Value>) {
  let mut reader = BufReader::new(replies);
  let mut message = Vec::new();
  while reader.read_until(0, &mut message).expect("Chrome's reply pipe reads") > 0 {
    message.pop();
    let value: Value = serde_json::from_slice(&message).expect("a DevTools reply is JSON");
    message.clear();
    if sender.send(value).is_err() {
      return;
    }
  }
}

fn is_event(value: &Value, method: &str, session: &str) -> bool {
  value.get("method").and_then(Value::as_str) == Some(method)
    && value.get("sessionId").and_then(Value::as_str) == Some(session)
}

/// A headless Chrome with one page target, at one window size. It is killed with its process group when it drops.
pub struct Browser {
  child: Child,
  cdp: Cdp,
  session: String,
}

impl Browser {
  /// Starts Chrome with its profile and log in `root`, and a window of `width` by `height` CSS pixels. A `touch` window
  /// takes touch input and a coarse pointer, as the input profile of a touch size gives it; any other window is a
  /// desktop window.
  pub fn launch(chrome: &Path, root: &Path, width: u32, height: u32, touch: bool) -> Self {
    let profile = root.join("chrome-profile");
    fs::create_dir_all(&profile).expect("the Chrome profile directory is created");
    let stderr = File::create(root.join("chrome.log")).expect("the Chrome log is created");
    let (command_read, command_write) = io::pipe().expect("the command pipe is created");
    let (reply_read, reply_write) = io::pipe().expect("the reply pipe is created");
    let child = Command::new("/bin/sh")
      .arg("-c")
      .arg(PIPE_LAUNCHER)
      .arg(chrome)
      .args([
        "--headless",
        "--disable-gpu",
        "--no-sandbox",
        "--no-first-run",
        "--remote-debugging-pipe",
      ])
      .arg(format!("--user-data-dir={}", profile.display()))
      .arg("about:blank")
      .stdin(Stdio::from(command_read))
      .stdout(Stdio::from(reply_write))
      .stderr(Stdio::from(stderr))
      // The browser leads its own process group, so the kill reaches the processes Chrome forks.
      .process_group(0)
      .spawn()
      .unwrap_or_else(|error| panic!("Chrome at {} does not start: {error}", chrome.display()));
    let (sender, replies) = mpsc::channel();
    thread::spawn(move || forward_replies(reply_read, sender));
    let mut cdp = Cdp { commands: command_write, replies, next_id: 1, queued: VecDeque::new() };
    let target = cdp.call(None, "Target.createTarget", json!({"url": "about:blank"}));
    let target_id = target["targetId"].as_str().expect("the target has an id").to_owned();
    let attached =
      cdp.call(None, "Target.attachToTarget", json!({"targetId": target_id, "flatten": true}));
    let session =
      attached["sessionId"].as_str().expect("the attached target has a session").to_owned();
    for method in ["Page.enable", "Runtime.enable", "Log.enable", "Network.enable"] {
      cdp.call(Some(&session), method, json!({}));
    }
    // The chat page loads its math renderer from this CDN on demand. Blocking it makes each load fail the same way,
    // whatever the network's speed, so the two loads of a page see the same scripts and the same errors.
    cdp.call(
      Some(&session),
      "Network.setBlockedURLs",
      json!({"urls": ["https://cdn.jsdelivr.net/*"]}),
    );
    cdp.call(
      Some(&session),
      "Emulation.setDeviceMetricsOverride",
      json!({"width": width, "height": height, "deviceScaleFactor": 1, "mobile": touch}),
    );
    if touch {
      cdp.call(
        Some(&session),
        "Emulation.setTouchEmulationEnabled",
        json!({"enabled": true, "maxTouchPoints": 5}),
      );
    }
    Self { child, cdp, session }
  }

  /// Loads `path` of the server at `base` under `access_key`, and returns once the page has settled. The key in
  /// localStorage is what the page's own requests send, as the page reads it from its origin, and the login cookie the
  /// server answers it with opens the navigations. The events from here on are the page's: `events` returns them.
  pub fn open(&mut self, base: &str, path: &str, access_key: &str) {
    // A static file runs no page script. The root page renders a session view and opens its socket before the key is
    // in localStorage, and that socket's refusal would land in the page's error classes.
    self.navigate(&format!("{base}/static/css/styles.css"));
    self.cdp.call(
      Some(&self.session),
      "Runtime.evaluate",
      json!({"expression": format!(
        "localStorage.setItem('charliebot_access_key', {key}); \
         fetch('/api/auth/status', {{headers: {{Authorization: 'Bearer ' + {key}}}}}).then((r) => r.status)",
        key = json!(access_key),
      ), "awaitPromise": true}),
    );
    self.cdp.queued.clear();
    self.navigate(&format!("{base}{path}"));
    self.cdp.settle(PAGE_SETTLE);
  }

  /// The value of `expression` on the loaded page, by value. A page that throws fails the check with the thrown text.
  pub fn evaluate(&mut self, expression: &str) -> Value {
    let evaluated = self.cdp.call(
      Some(&self.session),
      "Runtime.evaluate",
      json!({"expression": expression, "returnByValue": true}),
    );
    assert!(
      evaluated.get("exceptionDetails").is_none(),
      "reading the page threw: {}",
      evaluated["exceptionDetails"]
    );
    evaluated["result"]["value"].clone()
  }

  /// Keeps reading events until `expression` is true on the page. A busy host answers a page's own fetch late, so a page
  /// read after a fixed time alone can lack what the fetch fills.
  #[allow(dead_code)] // Each test binary compiles this module, and not every one waits on its page.
  pub fn wait_for(&mut self, expression: &str) {
    let bound = Instant::now() + PAGE_LOAD_TIMEOUT;
    while self.evaluate(expression) != Value::Bool(true) {
      assert!(
        Instant::now() < bound,
        "the page did not reach {expression} within {PAGE_LOAD_TIMEOUT:?}"
      );
      self.cdp.settle(Duration::from_millis(50));
    }
  }

  /// The events the page sent since its last `open` began its navigation.
  pub fn events(&self) -> &VecDeque<Value> {
    &self.cdp.queued
  }

  pub fn session(&self) -> &str {
    &self.session
  }

  /// Navigates and returns once the page's load event has fired for this navigation.
  fn navigate(&mut self, url: &str) {
    self.cdp.queued.retain(|value| !is_event(value, "Page.loadEventFired", &self.session));
    self.cdp.call(Some(&self.session), "Page.navigate", json!({"url": url}));
    let deadline = Instant::now() + PAGE_LOAD_TIMEOUT;
    loop {
      if let Some(position) = self
        .cdp
        .queued
        .iter()
        .position(|value| is_event(value, "Page.loadEventFired", &self.session))
      {
        self.cdp.queued.remove(position);
        return;
      }
      let value = self
        .cdp
        .read_until(deadline)
        .unwrap_or_else(|| panic!("{url} did not finish loading within {PAGE_LOAD_TIMEOUT:?}"));
      self.cdp.queued.push_back(value);
    }
  }
}

impl Drop for Browser {
  fn drop(&mut self) {
    let _ = killpg(Pid::from_raw(self.child.id() as i32), Signal::SIGKILL);
    let _ = self.child.wait();
  }
}

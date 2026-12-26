use std::collections::{BTreeSet, HashMap};
use std::fs::{self, OpenOptions};
use std::io::ErrorKind;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow};
use charliebot_core::cgroup::{CHROME_EXE, CRASHPAD_HANDLER_EXE};
use charliebot_core::home::{CHARLIEBOT_HOME_ENV, charliebot_home_dir};
use charliebot_core::proc_identity::is_ended_state;
use charliebot_core::process_home;
use charliebot_core::process_signal;
use charliebot_core::str_methods;
use charliebot_core::text_repr;
use charliebot_services::FeatureContext;
use charliebot_services::hooks::{Phase, Service, ServiceContext};
use futures_util::future::BoxFuture;
use nix::sys::signal::Signal;
use nix::unistd::Pid;
use serde_json::{Map, Value, json};
use tempfile::{Builder, TempDir};
use tungstenite::client::IntoClientRequest;
use tungstenite::protocol::WebSocket;
use tungstenite::{Message, client};

use crate::renderer_owner::{self, RENDERER_TEMP_PREFIX};

mod process_scan;

use process_scan::{
  ProcessRead, ProcessRecord, ProcessScan, exe_name_needed, read_process_record, read_process_scan,
};

const HEADLESS_RENDER_TIMEOUT: Duration = Duration::from_secs(60);
/// The launch window for a headless Chrome: its DevTools port file and its first commands. On the CI runner the port
/// file can take more than 15 s to appear, so the window is 60 s.
const HEADLESS_LAUNCH_TIMEOUT: Duration = Duration::from_secs(60);
const HEADLESS_TEARDOWN_WAIT: Duration = Duration::from_secs(5);

/// The warm renderer that the server keeps for its whole life, read through `server_renderer`. The server's lifecycle
/// closes it on every stop path. A test that renders owns a `RendererSlot` of its own, so no other test's close reaches
/// its renderer.
static SERVER_RENDERER: RendererSlot = RendererSlot::new();

/// The server's warm renderer slot.
pub(crate) fn server_renderer() -> &'static RendererSlot {
  &SERVER_RENDERER
}

/// One warm renderer and the lock that guards it. A render and a close on one slot are serialized by the slot's lock.
pub(crate) struct RendererSlot {
  renderer: Mutex<Option<WarmRenderer>>,
}

impl RendererSlot {
  pub(crate) const fn new() -> Self {
    Self { renderer: Mutex::new(None) }
  }

  /// The raw text of the probe's `page-height` marker. The page-height report parses it.
  pub(crate) fn render_marker(&self, chrome_bin: &Path, probe_uri: &str) -> Result<String, String> {
    #[cfg(test)]
    if let Some(marker) = test_marker(chrome_bin) {
      return Ok(marker);
    }
    let mut guard = self.renderer.lock().map_err(|error| error.to_string())?;
    if guard.as_ref().is_none_or(|current| current.chrome_bin != chrome_bin) {
      if let Some(mut current) = guard.take() {
        current.close().map_err(|error| error.to_string())?;
      }
      *guard = Some(WarmRenderer::new(chrome_bin.to_path_buf()));
    }
    guard.as_mut().expect("the renderer was created").render_marker(probe_uri)
  }

  /// Closes the slot's warm renderer, if it has one.
  pub(crate) fn close(&self) -> anyhow::Result<()> {
    let mut guard = self
      .renderer
      .lock()
      .map_err(|error| anyhow!("headless renderer lock was poisoned: {error}"))?;
    if let Some(mut current) = guard.take() {
      current.close()?;
    }
    Ok(())
  }
}

impl Drop for RendererSlot {
  /// Ends the slot's renderer when its owner drops the slot, so a test's browser and profile never outlive the test.
  fn drop(&mut self) {
    if let Err(error) = self.close() {
      tracing::error!(error = format!("{error:#}"), "headless_renderer_close_failed_on_drop");
    }
  }
}

/// The page heights that tests fake, keyed by the Chrome path that measures them. Verbs run the assertions on the
/// blocking pool, so a fake set on the test thread would not reach them. A path is unique to one test's fixture.
#[cfg(test)]
static TEST_MARKERS: Mutex<Vec<(PathBuf, String)>> = Mutex::new(Vec::new());

struct WarmRenderer {
  chrome_bin: PathBuf,
  process: Option<Child>,
  socket: Option<WebSocket<TcpStream>>,
  user_data_dir: Option<TempDir>,
  stderr_path: Option<PathBuf>,
  session: Option<String>,
  message_id: u64,
  pending: Vec<Value>,
  deadline: Option<Instant>,
  /// The DevTools method or event the last wait was for, named in a timeout.
  awaiting: String,
}

enum RenderFailure {
  Launch(String),
  Value(String),
  Timeout,
  Other(String),
}

impl WarmRenderer {
  fn new(chrome_bin: PathBuf) -> Self {
    Self {
      chrome_bin,
      process: None,
      socket: None,
      user_data_dir: None,
      stderr_path: None,
      session: None,
      message_id: 0,
      pending: Vec::new(),
      deadline: None,
      awaiting: String::new(),
    }
  }

  /// The timeout message: the render waited past its deadline for `awaiting`. The stderr tail is added by the caller.
  fn timeout_message(&self) -> String {
    format!(
      "headless renderer timed out after {}s while measuring the plan page height, awaiting {}",
      HEADLESS_RENDER_TIMEOUT.as_secs(),
      self.awaiting
    )
  }

  fn render_marker(&mut self, probe_uri: &str) -> Result<String, String> {
    let needs_launch = self.process.is_none()
      || self.process_exited().map_err(|error| error.to_string())?
      || self.socket.is_none();
    if needs_launch {
      self.close().map_err(|error| format!("{error:#}"))?;
      if let Err(failure) = self.launch() {
        return Err(self.failure_message(failure)?);
      }
    }
    self.deadline = Some(Instant::now() + HEADLESS_RENDER_TIMEOUT);
    match self.render_once(probe_uri) {
      Ok(marker) => Ok(marker),
      Err(failure) => {
        let tail = self.stderr_tail().map_err(|error| error.to_string())?;
        self.close().map_err(|error| format!("{error:#}"))?;
        let message = match failure {
          RenderFailure::Value(message) => message,
          RenderFailure::Timeout => format!("{}{tail}", self.timeout_message()),
          RenderFailure::Other(message) => {
            format!(
              "headless renderer failed while measuring the plan page height: {message}{tail}"
            )
          }
          RenderFailure::Launch(message) => message,
        };
        Err(message)
      }
    }
  }

  fn render_once(&mut self, probe_uri: &str) -> Result<String, RenderFailure> {
    self.pending.clear();
    self.command("Page.enable", Map::new())?;
    let navigated = self.command(
      "Page.navigate",
      json!({"url": probe_uri})
        .as_object()
        .cloned()
        .expect("Page.navigate params use an object literal"),
    )?;
    // A refused navigation sends no load event, so waiting for one would only end at the deadline.
    if let Some(error_text) = navigated["result"]["errorText"].as_str() {
      return Err(RenderFailure::Value(format!(
        "headless renderer could not load the probe page: {error_text}"
      )));
    }
    self.wait_load()?;
    let params = json!({
      "expression": "document.getElementById('page-height')?.textContent ?? null",
      "returnByValue": true,
    })
    .as_object()
    .cloned()
    .expect("Runtime.evaluate params use an object literal");
    loop {
      let reply = self.command("Runtime.evaluate", params.clone())?;
      let value = reply
        .get("result")
        .and_then(|result| result.get("result"))
        .and_then(|result| result.get("value"));
      if let Some(value) = value.filter(|value| !value.is_null()) {
        return match value.as_str() {
          Some(marker) => Ok(marker.to_owned()),
          None => Err(RenderFailure::Value(format!(
            "headless renderer returned a non-text page-height marker: {value}"
          ))),
        };
      }
      if self.deadline.is_some_and(|deadline| Instant::now() > deadline) {
        return Err(RenderFailure::Value(
          "headless renderer output carried no page-height marker; cannot measure the plan page"
            .to_owned(),
        ));
      }
      thread::sleep(Duration::from_millis(5));
    }
  }

  fn launch(&mut self) -> Result<(), RenderFailure> {
    let home = charliebot_home_dir().map_err(|error| RenderFailure::Other(error.to_string()))?;
    let owner = renderer_owner::current_process()
      .map_err(|error| RenderFailure::Other(format!("{error:#}")))?;
    let prefix = renderer_owner::profile_prefix(&owner);
    let user_data_dir = Builder::new()
      .prefix(&prefix)
      .tempdir()
      .map_err(|error| RenderFailure::Other(error.to_string()))?;
    let stderr_path = user_data_dir.path().join("stderr.log");
    self.deadline = Some(Instant::now() + HEADLESS_LAUNCH_TIMEOUT);
    let stderr = match OpenOptions::new().write(true).create(true).truncate(true).open(&stderr_path)
    {
      Ok(stderr) => stderr,
      Err(error) => {
        self.user_data_dir = Some(user_data_dir);
        self.stderr_path = Some(stderr_path);
        let detail = os_error(&error, self.stderr_path.as_deref().expect("stderr path was set"));
        return Err(self.launch_failure(detail)?);
      }
    };
    self.user_data_dir = Some(user_data_dir);
    self.stderr_path = Some(stderr_path.clone());
    let user_data_path =
      self.user_data_dir.as_ref().expect("the renderer profile was stored").path().to_path_buf();
    let child = Command::new(&self.chrome_bin)
      .args([
        "--headless",
        "--disable-gpu",
        "--no-sandbox",
        "--allow-file-access-from-files",
        "--remote-debugging-port=0",
      ])
      .arg(format!("--user-data-dir={}", user_data_path.display()))
      .arg("about:blank")
      .env(CHARLIEBOT_HOME_ENV, &home)
      .stdout(Stdio::null())
      .stderr(Stdio::from(stderr))
      .spawn();
    self.process = match child {
      Ok(child) => Some(child),
      Err(error) => return Err(self.launch_failure(os_error(&error, &self.chrome_bin))?),
    };

    let port_path = user_data_path.join("DevToolsActivePort");
    let (port, path) = loop {
      if port_path.is_file() {
        let contents = fs::read_to_string(&port_path)
          .map_err(|error| RenderFailure::Other(error.to_string()))?;
        // The browser creates the file before it writes the port and path, so a read can find the file still empty.
        if let Some(endpoint) = devtools_endpoint(&contents) {
          break endpoint;
        }
      }
      if self.process_exited().map_err(|error| RenderFailure::Other(error.to_string()))?
        || self.deadline.is_some_and(|deadline| Instant::now() > deadline)
      {
        return Err(self.launch_failure("no DevToolsActivePort".to_owned())?);
      }
      thread::sleep(Duration::from_millis(50));
    };

    let address = format!("127.0.0.1:{port}");
    let stream = match TcpStream::connect(address.as_str()) {
      Ok(stream) => stream,
      Err(error) => return Err(self.launch_failure(error.to_string())?),
    };
    stream
      .set_read_timeout(Some(HEADLESS_LAUNCH_TIMEOUT))
      .map_err(|error| RenderFailure::Other(error.to_string()))?;
    stream
      .set_write_timeout(Some(HEADLESS_LAUNCH_TIMEOUT))
      .map_err(|error| RenderFailure::Other(error.to_string()))?;
    let url = format!("ws://{address}{path}");
    let request = url
      .as_str()
      .into_client_request()
      .map_err(|error| RenderFailure::Other(error.to_string()))?;
    self.socket = match client(request, stream) {
      Ok((socket, _response)) => Some(socket),
      Err(error) => return Err(self.launch_failure(error.to_string())?),
    };
    let target = self.command(
      "Target.createTarget",
      json!({"url": "about:blank"})
        .as_object()
        .cloned()
        .expect("Target.createTarget params use an object literal"),
    )?;
    let target_id = target
      .get("result")
      .and_then(|result| result.get("targetId"))
      .and_then(Value::as_str)
      .ok_or_else(|| RenderFailure::Other("Target.createTarget returned no targetId".to_owned()))?;
    let attach = self.command(
      "Target.attachToTarget",
      json!({"targetId": target_id, "flatten": true})
        .as_object()
        .cloned()
        .expect("Target.attachToTarget params use an object literal"),
    )?;
    self.session = Some(
      attach
        .get("result")
        .and_then(|result| result.get("sessionId"))
        .and_then(Value::as_str)
        .ok_or_else(|| {
          RenderFailure::Other("Target.attachToTarget returned no sessionId".to_owned())
        })?
        .to_owned(),
    );
    Ok(())
  }

  fn command(&mut self, method: &str, params: Map<String, Value>) -> Result<Value, RenderFailure> {
    self.message_id += 1;
    let id = self.message_id;
    self.awaiting = method.to_owned();
    let mut message = Map::new();
    message.insert("id".to_owned(), json!(id));
    message.insert("method".to_owned(), json!(method));
    message.insert("params".to_owned(), Value::Object(params));
    if let Some(session) = &self.session {
      message.insert("sessionId".to_owned(), json!(session));
    }
    let encoded = serde_json::to_string(&Value::Object(message))
      .map_err(|error| RenderFailure::Other(error.to_string()))?;
    let socket = self
      .socket
      .as_mut()
      .ok_or_else(|| RenderFailure::Other("headless renderer websocket is closed".to_owned()))?;
    match socket.write(Message::Text(encoded.into())) {
      // `write` formats the frame into the socket's out buffer before it writes to the stream, so the flush below
      // sends the frame; writing it again would send it twice.
      Err(tungstenite::Error::Io(io_error)) if io_error.kind() == ErrorKind::Interrupted => {}
      result => result.map_err(|error| RenderFailure::Other(error.to_string()))?,
    }
    retry_interrupted(|| socket.flush())
      .map_err(|error| RenderFailure::Other(error.to_string()))?;
    loop {
      let reply = self.next_message()?;
      if reply.get("id").and_then(Value::as_u64) == Some(id) {
        if let Some(error) = reply.get("error") {
          return Err(RenderFailure::Other(format!("{method}: {}", text_repr::value_str(error))));
        }
        return Ok(reply);
      }
      self.pending.push(reply);
    }
  }

  fn wait_load(&mut self) -> Result<(), RenderFailure> {
    self.awaiting = "Page.loadEventFired".to_owned();
    loop {
      if let Some(index) = self.pending.iter().position(is_load_event) {
        self.pending.remove(index);
        return Ok(());
      }
      let message = self.next_message()?;
      if is_load_event(&message) {
        return Ok(());
      }
      self.pending.push(message);
    }
  }

  fn next_message(&mut self) -> Result<Value, RenderFailure> {
    loop {
      let remaining = self
        .deadline
        .and_then(|deadline| deadline.checked_duration_since(Instant::now()))
        .filter(|duration| !duration.is_zero())
        .ok_or(RenderFailure::Timeout)?;
      let socket = self
        .socket
        .as_mut()
        .ok_or_else(|| RenderFailure::Other("headless renderer websocket is closed".to_owned()))?;
      socket
        .get_mut()
        .set_read_timeout(Some(remaining))
        .map_err(|error| RenderFailure::Other(error.to_string()))?;
      let message = match socket.read() {
        Ok(message) => message,
        // A signal that a handler took ends a timed read with EINTR, and the read did not fail: it runs again with the
        // time that is left.
        Err(tungstenite::Error::Io(io_error)) if io_error.kind() == ErrorKind::Interrupted => {
          continue;
        }
        Err(error) => return Err(read_failure(error)),
      };
      match message {
        Message::Text(text) => {
          return serde_json::from_str(&text)
            .map_err(|error| RenderFailure::Other(error.to_string()));
        }
        Message::Binary(bytes) => {
          return serde_json::from_slice(&bytes)
            .map_err(|error| RenderFailure::Other(error.to_string()));
        }
        Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {}
        Message::Close(_) => {
          return Err(RenderFailure::Other("websocket connection closed".to_owned()));
        }
      }
    }
  }

  fn process_exited(&mut self) -> std::io::Result<bool> {
    match self.process.as_mut() {
      Some(process) => Ok(process.try_wait()?.is_some()),
      None => Ok(true),
    }
  }

  fn launch_failure(&mut self, reason: String) -> Result<RenderFailure, RenderFailure> {
    let tail = self.stderr_tail().map_err(|error| RenderFailure::Other(error.to_string()))?;
    self.close().map_err(|error| RenderFailure::Other(format!("{error:#}")))?;
    Ok(RenderFailure::Launch(format!(
      "headless renderer could not be launched: {} ({reason}){tail}",
      self.chrome_bin.display()
    )))
  }

  fn failure_message(&mut self, failure: RenderFailure) -> Result<String, String> {
    match failure {
      RenderFailure::Launch(message) => Ok(message),
      RenderFailure::Value(message) => {
        let _tail = self.stderr_tail().map_err(|error| error.to_string())?;
        self.close().map_err(|error| format!("{error:#}"))?;
        Ok(message)
      }
      RenderFailure::Timeout => {
        let tail = self.stderr_tail().map_err(|error| error.to_string())?;
        self.close().map_err(|error| format!("{error:#}"))?;
        Ok(format!("{}{tail}", self.timeout_message()))
      }
      RenderFailure::Other(message) => {
        let tail = self.stderr_tail().map_err(|error| error.to_string())?;
        self.close().map_err(|error| format!("{error:#}"))?;
        Ok(format!(
          "headless renderer failed while measuring the plan page height: {message}{tail}"
        ))
      }
    }
  }

  fn stderr_tail(&self) -> std::io::Result<String> {
    let Some(stderr_path) = &self.stderr_path else { return Ok(String::new()) };
    if !stderr_path.is_file() {
      return Ok(String::new());
    }
    let data = fs::read(stderr_path)?;
    let start = data.len().saturating_sub(400);
    let tail = String::from_utf8_lossy(&data[start..]);
    let tail = tail.trim_matches(charliebot_whitespace);
    Ok(if tail.is_empty() { String::new() } else { format!(": {tail}") })
  }

  fn close(&mut self) -> anyhow::Result<()> {
    if let Some(socket) = self.socket.take() {
      drop(socket);
    }
    if let Some(mut process) = self.process.take()
      && process.try_wait()?.is_none()
    {
      process.kill().context("could not stop the headless renderer browser")?;
      process.wait().context("could not wait for the headless renderer browser")?;
    }
    if let Some(user_data_dir) = self.user_data_dir.take() {
      let path = user_data_dir.path().to_path_buf();
      end_renderer_processes(&path)?;
      user_data_dir.close().with_context(|| {
        format!("could not remove headless renderer profile {}", path.display())
      })?;
    }
    self.stderr_path = None;
    self.session = None;
    self.pending.clear();
    self.deadline = None;
    Ok(())
  }
}

#[cfg(test)]
fn test_marker(chrome_bin: &Path) -> Option<String> {
  let markers = TEST_MARKERS.lock().expect("the test marker table is not poisoned");
  markers.iter().find(|(path, _)| path.as_path() == chrome_bin).map(|(_, marker)| marker.clone())
}

/// Makes the fake renderer at `chrome_bin` answer every probe with `marker`, the raw `page-height` text.
#[cfg(test)]
pub(crate) fn set_test_height(chrome_bin: &Path, marker: &str) {
  TEST_MARKERS
    .lock()
    .expect("the test marker table is not poisoned")
    .push((chrome_bin.to_path_buf(), marker.to_owned()));
}

/// Closes the server's warm renderer, the one the lifecycle hook and the CLI close.
pub(crate) fn close_renderer() -> anyhow::Result<()> {
  server_renderer().close()
}

/// The server lifecycle hook that closes the process-wide renderer on every stop path.
pub(crate) struct RendererLifecycle;

impl Service for RendererLifecycle {
  fn name(&self) -> &'static str {
    "headless_renderer"
  }

  fn phase(&self) -> Phase {
    Phase::Early
  }

  fn start<'a>(&'a self, _ctx: ServiceContext) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async { Ok(()) })
  }

  fn stop<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async {
      tokio::task::spawn_blocking(close_renderer).await??;
      Ok(())
    })
  }
}

/// The startup sweep that ends the renderer browsers an ended server or CLI left behind, on the blocking pool.
pub(crate) fn sweep_headless_renderer_orphans_at_startup(
  _features: Arc<FeatureContext>,
) -> BoxFuture<'static, anyhow::Result<()>> {
  Box::pin(async move {
    tokio::task::spawn_blocking(end_orphaned_renderers).await??;
    Ok(())
  })
}

/// The DevTools port and browser path in the `DevToolsActivePort` file: its first two lines. Returns `None` while the
/// file holds fewer than two lines, because the browser has not finished writing it.
fn devtools_endpoint(contents: &str) -> Option<(String, String)> {
  let mut lines = contents.lines();
  let port = lines.next()?;
  let path = lines.next()?;
  Some((port.to_owned(), path.to_owned()))
}

/// The renderer profile of a renderer browser: a Chrome process that is not a child role and whose argv names a renderer
/// profile. `None` for every other process.
fn renderer_browser_profile(process: &ProcessRecord) -> Option<&str> {
  let argv0_name = process
    .argv
    .first()
    .and_then(|argument| Path::new(argument).file_name())
    .and_then(|name| name.to_str());
  let is_chrome = process.exe_name.as_deref() == Some(CHROME_EXE) || argv0_name == Some(CHROME_EXE);
  let is_child_role = process.argv.iter().any(|argument| argument.starts_with("--type="));
  if is_chrome && !is_ended_state(process.state) && !is_child_role {
    renderer_user_data_dir(&process.argv)
  } else {
    None
  }
}

/// Whether a renderer profile's owner process is gone, so its renderer is an orphan. A profile whose name holds no
/// owner cannot show that its owner is gone, so the sweep leaves it alone and names it.
fn profile_owner_is_gone(profile: &Path) -> anyhow::Result<bool> {
  let Some(owner) = renderer_owner::owner_named_by(profile) else {
    tracing::info!(path = %profile.display(), "headless_renderer_profile_unnamed_left_alone");
    return Ok(false);
  };
  renderer_owner::is_gone(&owner)
}

/// Ends each renderer whose owner process is gone and removes its profile. Read and cleanup errors are logged and
/// returned. Permission refusals are named once; a renderer whose owner cannot be read stays.
pub(crate) fn end_orphaned_renderers() -> anyhow::Result<()> {
  let scan = match read_process_scan() {
    Ok(scan) => scan,
    Err(error) => {
      tracing::error!(error = format!("{error:#}"), "headless_renderer_process_scan_failed");
      tracing::info!(count = 0, complete = false, "headless_renderer_orphans_ended");
      return Err(error);
    }
  };
  log_permission_refusals(&scan);
  end_orphaned_renderers_from(&scan, &charliebot_home_dir()?).map(|_| ())
}

/// Logs each process whose `/proc` fields refused permission.
fn log_permission_refusals(scan: &ProcessScan) {
  for pid in &scan.refused {
    tracing::info!(pid, "headless_renderer_process_unreadable_left_alone");
  }
  for process in &scan.records {
    let exe_refused = exe_name_needed(&process.argv) && process.exe_name.is_none();
    if exe_refused {
      tracing::info!(pid = process.pid, "headless_renderer_exe_read_refused");
    }
  }
}

/// Ends the orphaned renderer profiles that `home` started. A profile is one launch's, so its browser's home holds for
/// all of its processes: a profile is skipped whole, and its directory stays, unless its browser is proven to be of
/// `home`. A browser that exited after the scan proves nothing, like one that exited before it.
fn end_orphaned_renderers_from(scan: &ProcessScan, home: &Path) -> anyhow::Result<usize> {
  let mut profiles = BTreeSet::new();
  let renderer_browsers = scan
    .records
    .iter()
    .filter_map(|process| Some((process.pid, renderer_browser_profile(process)?)));
  for (pid, profile) in renderer_browsers {
    if profile_owner_is_gone(Path::new(profile))?
      && process_home::is_proven_own(pid, home, "headless_renderer_orphan")?
    {
      profiles.insert(PathBuf::from(profile));
    }
  }

  let mut ended = 0;
  let mut failures = Vec::new();
  for profile in profiles {
    match end_orphaned_renderer(&profile) {
      Ok(()) => ended += 1,
      Err(error) => {
        tracing::error!(
          path = %profile.display(),
          error = format!("{error:#}"),
          "headless_renderer_orphan_end_failed"
        );
        failures.push(format!("{}: {error:#}", profile.display()));
      }
    }
  }
  tracing::info!(count = ended, "headless_renderer_orphans_ended");
  if failures.is_empty() {
    Ok(ended)
  } else {
    Err(anyhow!(
      "could not end {} headless renderer orphan(s): {}",
      failures.len(),
      failures.join("; ")
    ))
  }
}

/// Ends every process whose command line names `profile`, waits for those processes, and removes the profile.
fn end_orphaned_renderer(profile: &Path) -> anyhow::Result<()> {
  end_renderer_processes(profile)?;
  match fs::remove_dir_all(profile) {
    Ok(()) => {}
    Err(error) if error.kind() == ErrorKind::NotFound => {
      tracing::debug!(path = %profile.display(), "headless_renderer_profile_already_removed");
    }
    Err(error) => {
      return Err(error)
        .with_context(|| format!("could not remove renderer profile {}", profile.display()));
    }
  }
  Ok(())
}

/// Tests for the renderer close. The hook they set runs once, between the scan of a profile's renderer processes and
/// the kill of their matches.
#[cfg(test)]
mod close_tests;

/// Tests for the sweep's home gate: a renderer that another home started stays running.
#[cfg(test)]
mod sweep_home_tests;

/// The hook a close test runs between the scan of a profile's renderer processes and the kill of their matches.
#[cfg(test)]
mod after_scan_hook;

#[cfg(test)]
use after_scan_hook::run_test_after_scan;

fn end_renderer_processes(profile: &Path) -> anyhow::Result<()> {
  let deadline = Instant::now() + HEADLESS_TEARDOWN_WAIT;
  let mut crashpad_pids: HashMap<u32, u64> = HashMap::new();
  loop {
    let scan = read_process_scan()?;
    let by_pid: HashMap<u32, &ProcessRecord> =
      scan.records.iter().map(|process| (process.pid, process)).collect();
    let matching: Vec<&ProcessRecord> = scan
      .records
      .iter()
      .filter(|process| process_uses_renderer_profile(process, profile))
      .collect();
    #[cfg(test)]
    run_test_after_scan(profile);
    for process in &matching {
      for cpid in crashpad_handler_pids(&process.argv) {
        if !crashpad_pids.contains_key(&cpid)
          && let Some(handler) = by_pid.get(&cpid)
          && is_crashpad_handler(handler)
        {
          crashpad_pids.insert(cpid, handler.start_time);
        }
      }
    }
    let crashpad_targets: Vec<&ProcessRecord> = crashpad_pids
      .iter()
      .filter_map(|(&pid, &start_time)| {
        by_pid
          .get(&pid)
          .copied()
          .filter(|process| process.start_time == start_time && !is_ended_state(process.state))
      })
      .collect();
    if matching.is_empty() && crashpad_targets.is_empty() {
      return Ok(());
    }
    for process in matching {
      kill_renderer_process(process, profile)?;
    }
    for handler in crashpad_targets {
      kill_crashpad_process(handler, profile)?;
    }
    if Instant::now() >= deadline {
      return Err(anyhow!(
        "processes using renderer profile {} remain after {}s",
        profile.display(),
        HEADLESS_TEARDOWN_WAIT.as_secs()
      ));
    }
    thread::sleep(Duration::from_millis(50));
  }
}

/// Reads a process again before its kill. A process whose fields refuse permission now cannot be verified, so it is
/// left alone and named.
fn reread_before_kill(
  process: &ProcessRecord,
  profile: &Path,
) -> anyhow::Result<Option<ProcessRecord>> {
  match read_process_record(process.pid)? {
    ProcessRead::Record(current) => Ok(Some(current)),
    ProcessRead::Gone => Ok(None),
    ProcessRead::Refused => {
      tracing::info!(pid = process.pid, path = %profile.display(), "headless_renderer_kill_skipped_unreadable");
      Ok(None)
    }
  }
}

/// Signals `process` only while it still names `profile`. Its start tick matched the scan, so a process that no longer
/// names the profile changed its argv in place, as an exec or a title rewrite does. That process is not this renderer:
/// it is left alone and logged.
fn kill_renderer_process(process: &ProcessRecord, profile: &Path) -> anyhow::Result<()> {
  let Some(current) = reread_before_kill(process, profile)? else { return Ok(()) };
  if current.start_time != process.start_time {
    return Err(anyhow!(
      "process {} changed while ending renderer profile {}",
      process.pid,
      profile.display()
    ));
  }
  if !process_uses_renderer_profile(&current, profile) {
    tracing::info!(pid = process.pid, path = %profile.display(), "headless_renderer_kill_skipped_profile_unnamed");
    return Ok(());
  }
  send_sigkill(process.pid)
}

/// Signals a crashpad handler that a renderer of `profile` names in its argv. Chrome makes its handler non-dumpable, so
/// its environment cannot be read here. The handler is collected only as the handler of a renderer of a profile that
/// the sweep or the close has already proven to be this home's (see `end_orphaned_renderers_from`).
fn kill_crashpad_process(process: &ProcessRecord, profile: &Path) -> anyhow::Result<()> {
  let Some(current) = reread_before_kill(process, profile)? else { return Ok(()) };
  if current.start_time != process.start_time {
    return Err(anyhow!(
      "crashpad process {} changed while ending renderer profile {}",
      process.pid,
      profile.display()
    ));
  }
  if !is_crashpad_handler(&current) {
    return Err(anyhow!(
      "process {} is no longer a crashpad handler while ending renderer profile {}",
      process.pid,
      profile.display()
    ));
  }
  send_sigkill(process.pid)
}

fn send_sigkill(raw_pid: u32) -> anyhow::Result<()> {
  let pid =
    Pid::from_raw(i32::try_from(raw_pid).context("renderer pid does not fit a signal pid")?);
  process_signal::signal_process(pid, Signal::SIGKILL)
    .with_context(|| format!("could not kill renderer process {raw_pid}"))
}

fn crashpad_handler_pids(argv: &[String]) -> Vec<u32> {
  argv
    .iter()
    .filter_map(|argument| argument.strip_prefix("--crashpad-handler-pid="))
    .filter_map(|pid| pid.parse::<u32>().ok())
    .collect()
}

fn is_crashpad_handler(process: &ProcessRecord) -> bool {
  let argv0_name = process
    .argv
    .first()
    .and_then(|argument| Path::new(argument).file_name())
    .and_then(|name| name.to_str());
  process.exe_name.as_deref() == Some(CRASHPAD_HANDLER_EXE)
    || argv0_name == Some(CRASHPAD_HANDLER_EXE)
}

fn process_uses_renderer_profile(process: &ProcessRecord, profile: &Path) -> bool {
  process.argv.iter().any(|argument| {
    let value = argument
      .strip_prefix("--user-data-dir=")
      .or_else(|| argument.split_once('=').map(|(_, value)| value));
    value.is_some_and(|value| Path::new(value).starts_with(profile))
      || Path::new(argument).starts_with(profile)
  })
}

/// The renderer profile the browser's argv names, if its directory has the renderer prefix.
fn renderer_user_data_dir(argv: &[String]) -> Option<&str> {
  argv.iter().find_map(|argument| {
    argument.strip_prefix("--user-data-dir=").filter(|directory| {
      Path::new(directory)
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with(RENDERER_TEMP_PREFIX))
    })
  })
}

fn is_load_event(value: &Value) -> bool {
  value.get("method").and_then(Value::as_str) == Some("Page.loadEventFired")
}

/// The render failure of a socket read that returned no message: a timed-out read is a timeout.
fn read_failure(error: tungstenite::Error) -> RenderFailure {
  match &error {
    tungstenite::Error::Io(io_error)
      if matches!(io_error.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) =>
    {
      RenderFailure::Timeout
    }
    tungstenite::Error::ConnectionClosed
    | tungstenite::Error::AlreadyClosed
    | tungstenite::Error::Io(_)
    | tungstenite::Error::Tls(_)
    | tungstenite::Error::Capacity(_)
    | tungstenite::Error::Protocol(_)
    | tungstenite::Error::WriteBufferFull(_)
    | tungstenite::Error::Utf8(_)
    | tungstenite::Error::AttackAttempt
    | tungstenite::Error::Url(_)
    | tungstenite::Error::Http(_)
    | tungstenite::Error::HttpFormat(_) => RenderFailure::Other(error.to_string()),
  }
}

/// Runs a socket step again while a signal interrupts it. A timed socket call fails with EINTR when a signal that a
/// handler took arrives, even under SA_RESTART, so the interrupted step did not fail.
fn retry_interrupted<T>(
  mut step: impl FnMut() -> tungstenite::Result<T>,
) -> tungstenite::Result<T> {
  loop {
    match step() {
      Err(tungstenite::Error::Io(io_error)) if io_error.kind() == ErrorKind::Interrupted => {}
      result => return result,
    }
  }
}

fn os_error(error: &std::io::Error, path: &Path) -> String {
  match error.kind() {
    ErrorKind::NotFound
    | ErrorKind::PermissionDenied
    | ErrorKind::AlreadyExists
    | ErrorKind::InvalidInput => {
      charliebot_core::os_error::text(error, &text_repr::str_repr(&path.to_string_lossy()))
    }
    _ => error.to_string(),
  }
}

fn charliebot_whitespace(character: char) -> bool {
  str_methods::is_whitespace(character)
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::net::TcpListener;
  use std::os::unix::process::CommandExt;
  use std::thread::JoinHandle;

  use charliebot_core::proc_identity::{parse_stat_fields, read_stat_text};
  use charliebot_services::lifespan::{Lifespan, StartupOutcome};
  use charliebot_services::startup_timing::StartupClock;
  use serde_json::{Value, json};
  use tungstenite::accept;

  use super::*;
  use crate::renderer_owner::RendererOwner;
  use crate::test_support::chrome_program;

  /// A fake Chrome that records each launch in `launches_path`, writes the DevTools port into the profile it is given,
  /// and runs until it is killed.
  fn chrome_stub(directory: &Path, port: u16, launches_path: &Path) -> PathBuf {
    chrome_program(
      directory,
      json!([
        {"append": {"path": launches_path.display().to_string(), "text": "launch\n"}},
        {"write_in_arg_dir": {
          "arg_prefix": "--user-data-dir=",
          "file": "DevToolsActivePort",
          "text": format!("{port}\n/devtools/browser/stub\n"),
        }},
        {"sleep_ms": 60000},
        {"exit": 0},
      ]),
    )
  }

  /// A fake crashpad handler that is non-dumpable, as Chrome's handlers are, so a non-root reader's `/proc/<pid>/exe`
  /// read is refused.
  fn crashpad_stub(directory: &Path, name: &str) -> PathBuf {
    let stub = directory.join(name);
    fs::create_dir(&stub).expect("the crashpad stub directory is created");
    let program = stub.join("chrome_crashpad_handler");
    std::os::unix::fs::symlink(charliebot_shell_harness::built_binary("chrome-stub"), &program)
      .expect("the fake links to the helper");
    fs::write(
      stub.join(charliebot_core::paths::PROBE_FILE_NAME),
      json!({"chrome_crashpad_handler": ["non_dumpable", {"sleep_ms": 60000}, {"exit": 0}]})
        .to_string(),
    )
    .expect("the crashpad steps are written");
    program
  }

  fn cdp_server(listener: TcpListener, count: usize, height: &str) -> JoinHandle<()> {
    let height = height.to_owned();
    thread::spawn(move || {
      for _ in 0..count {
        let (stream, _) = listener.accept().expect("Chrome connects to the fake DevTools server");
        let mut socket = accept(stream).expect("the fake DevTools websocket accepts Chrome");
        while let Ok(message) = socket.read() {
          let Message::Text(text) = message else { continue };
          let request: Value = serde_json::from_str(&text).expect("the DevTools command is JSON");
          let id = request["id"].clone();
          let method = request["method"].as_str().expect("the DevTools command has a method");
          let session = request.get("sessionId").cloned();
          let response = match method {
            "Target.createTarget" => json!({"targetId": "target"}),
            "Target.attachToTarget" => json!({"sessionId": "session"}),
            "Runtime.evaluate" => json!({"result": {"type": "string", "value": height}}),
            _ => json!({}),
          };
          let mut reply = json!({"id": id, "result": response});
          if let Some(session) = session {
            reply["sessionId"] = session;
          }
          socket.send(Message::Text(reply.to_string().into())).expect("the DevTools reply writes");
          if method == "Page.navigate" {
            socket
              .send(Message::Text(
                json!({"method": "Page.loadEventFired", "sessionId": "session"}).to_string().into(),
              ))
              .expect("the page load event writes");
          }
        }
      }
    })
  }

  #[test]
  fn devtools_endpoint_waits_until_the_browser_has_written_the_port_and_path() {
    assert_eq!(devtools_endpoint(""), None);
    assert_eq!(devtools_endpoint("9222\n"), None);
    let endpoint = ("9222".to_owned(), "/devtools/browser/stub".to_owned());
    assert_eq!(devtools_endpoint("9222\n/devtools/browser/stub\n"), Some(endpoint));
  }

  #[test]
  #[ignore = "integration"]
  fn test_render_marker_launches_once_and_serves_warm() {
    let directory = tempfile::tempdir().expect("a temporary directory exists");
    let listener = TcpListener::bind("127.0.0.1:0").expect("the DevTools port binds");
    let port = listener.local_addr().expect("the DevTools address is available").port();
    let launches = directory.path().join("launches.txt");
    let chrome = chrome_stub(directory.path(), port, &launches);
    let server = cdp_server(listener, 1, "800");
    let mut renderer = WarmRenderer::new(chrome);
    assert_eq!(renderer.render_marker("file:///synthetic/page.html").unwrap(), "800");
    assert_eq!(renderer.render_marker("file:///synthetic/page.html").unwrap(), "800");
    renderer.close().unwrap();
    server.join().unwrap();
    assert_eq!(fs::read_to_string(launches).unwrap().lines().count(), 1);
  }

  #[test]
  #[ignore = "integration"]
  fn crashed_renderer_relaunches_the_chrome_stub() {
    let directory = tempfile::tempdir().expect("a temporary directory exists");
    let listener = TcpListener::bind("127.0.0.1:0").expect("the DevTools port binds");
    let port = listener.local_addr().expect("the DevTools address is available").port();
    let launches = directory.path().join("launches.txt");
    let chrome = chrome_stub(directory.path(), port, &launches);
    let server = cdp_server(listener, 2, "800");
    let mut renderer = WarmRenderer::new(chrome);
    assert_eq!(renderer.render_marker("file:///synthetic/page.html").unwrap(), "800");
    renderer.process.as_mut().unwrap().kill().unwrap();
    renderer.process.as_mut().unwrap().wait().unwrap();
    assert_eq!(renderer.render_marker("file:///synthetic/page.html").unwrap(), "800");
    renderer.close().unwrap();
    server.join().unwrap();
    assert_eq!(fs::read_to_string(launches).unwrap().lines().count(), 2);
  }

  #[test]
  #[ignore = "integration"]
  fn chrome_launch_failure_reports_the_message_and_stderr_tail() {
    let directory = tempfile::tempdir().expect("a temporary directory exists");
    let chrome = chrome_program(
      directory.path(),
      json!([{"stderr": "synthetic renderer failure\n"}, {"exit": 1}]),
    );
    let mut renderer = WarmRenderer::new(chrome.clone());
    let error = renderer.render_marker("file:///synthetic/page.html").unwrap_err();
    assert_eq!(
      error,
      format!(
        "headless renderer could not be launched: {} (no DevToolsActivePort): synthetic renderer failure",
        chrome.display()
      )
    );
  }

  /// Whether `pid` still runs. A zombie has exited, and a missing `/proc` entry has been reaped.
  fn process_alive(pid: i32) -> bool {
    let Some(stat) = u32::try_from(pid).ok().and_then(|pid| read_stat_text(pid).ok()) else {
      return false;
    };
    !parse_stat_fields(&stat).is_ok_and(|fields| fields.has_ended())
  }

  /// The record of a process that the test expects to read: `None` once it has exited, and a refused field fails.
  pub(super) fn read_record(pid: u32) -> Option<ProcessRecord> {
    match read_process_record(pid).expect("the process reads") {
      ProcessRead::Record(process) => Some(process),
      ProcessRead::Gone => None,
      ProcessRead::Refused => panic!("process {pid} refused a /proc field"),
    }
  }

  /// The owner that names a process by its pid and start tick, read while the process runs.
  fn owner_of(pid: u32) -> RendererOwner {
    let fields = parse_stat_fields(&read_stat_text(pid).expect("the owner has a stat"))
      .expect("the owner stat parses");
    RendererOwner { pid, pid_start: fields.start_tick.to_string() }
  }

  /// Whether `/proc/<pid>/exe` refuses this reader, as it does for a non-dumpable process.
  fn exe_read_refused(pid: u32) -> bool {
    fs::read_link(format!("/proc/{pid}/exe"))
      .is_err_and(|error| error.kind() == ErrorKind::PermissionDenied)
  }

  /// A process record for a sweep classification test.
  fn process_record(pid: u32, exe_name: &str, argv: &[&str]) -> ProcessRecord {
    ProcessRecord {
      pid,
      start_time: 1,
      state: 'S',
      exe_name: Some(exe_name.to_owned()),
      argv: argv.iter().map(|argument| argument.to_string()).collect(),
    }
  }

  #[test]
  fn the_sweep_takes_renderer_browsers_by_argv_and_profile() {
    let orphan = process_record(
      100,
      "chrome",
      &[
        "/opt/google/chrome/chrome",
        "--headless",
        "--user-data-dir=/tmp/headless-render-42-99-abc",
        "about:blank",
      ],
    );
    let other_profile = process_record(
      102,
      "chrome",
      &["/opt/google/chrome/chrome", "--user-data-dir=/tmp/panel-abc"],
    );
    let renderer_child = process_record(
      103,
      "chrome",
      &["--type=renderer", "--user-data-dir=/tmp/headless-render-42-99-ghi"],
    );
    let not_chrome =
      process_record(104, "sleep", &["--user-data-dir=/tmp/headless-render-42-99-jkl"]);

    assert_eq!(renderer_browser_profile(&orphan), Some("/tmp/headless-render-42-99-abc"));
    assert_eq!(renderer_browser_profile(&other_profile), None, "other Chrome profiles stay");
    assert_eq!(
      renderer_browser_profile(&renderer_child),
      None,
      "Chrome renderer children are not roots"
    );
    assert_eq!(renderer_browser_profile(&not_chrome), None, "non-Chrome processes are not roots");

    let child_with_crashpad = process_record(
      105,
      "chrome",
      &[
        "--type=gpu-process",
        "--crashpad-handler-pid=200",
        "--user-data-dir=/tmp/headless-render-42-99-abc",
      ],
    );
    assert_eq!(crashpad_handler_pids(&child_with_crashpad.argv), vec![200]);
    let crashpad = process_record(
      200,
      CRASHPAD_HANDLER_EXE,
      &[
        "/opt/google/chrome/chrome_crashpad_handler",
        "--database=/home/user/.config/google-chrome/Crash Reports",
      ],
    );
    assert!(is_crashpad_handler(&crashpad));
    assert!(!is_crashpad_handler(&not_chrome));
  }

  /// A record whose exe read was refused: the sweep has only its argv.
  fn refused_exe_record(pid: u32, argv: &[&str]) -> ProcessRecord {
    ProcessRecord { exe_name: None, ..process_record(pid, "", argv) }
  }

  #[test]
  fn a_refused_exe_leaves_the_role_to_argv() {
    let orphan = refused_exe_record(
      100,
      &[
        "/opt/google/chrome/chrome",
        "--headless",
        "--user-data-dir=/tmp/headless-render-42-99-abc",
      ],
    );
    let renamed = refused_exe_record(
      106,
      &["/opt/other/launcher", "--user-data-dir=/tmp/headless-render-42-99-x"],
    );
    let crashpad = refused_exe_record(
      200,
      &[
        "/opt/google/chrome/chrome_crashpad_handler",
        "--database=/home/user/.config/google-chrome/Crash Reports",
      ],
    );
    let unnamed_crashpad = refused_exe_record(201, &["/opt/other/handler", "--database=/tmp/db"]);

    assert!(renderer_browser_profile(&orphan).is_some(), "argv0 chrome proves a renderer browser");
    assert!(
      renderer_browser_profile(&renamed).is_none(),
      "an argv0 that is not chrome proves nothing"
    );
    assert!(
      is_crashpad_handler(&crashpad),
      "argv0 chrome_crashpad_handler proves a crashpad handler"
    );
    assert!(!is_crashpad_handler(&unnamed_crashpad), "an unproven crashpad handler is not ours");
  }

  #[test]
  #[ignore = "integration"]
  fn startup_sweep_ends_a_gone_owners_renderer_and_keeps_a_live_owners() {
    // SAFETY: geteuid has no preconditions.
    assert_ne!(
      unsafe { libc::geteuid() },
      0,
      "non-dumpable process checks require a non-root test user"
    );
    let directory = tempfile::tempdir().expect("the test directory exists");
    let mut gone_owner =
      Command::new("sleep").arg("60").spawn().expect("the owner that ends starts");
    let gone_owner_record = owner_of(gone_owner.id());
    let live_owner =
      renderer_owner::current_process().expect("the test process is a renderer owner");
    let orphan_profile = Builder::new()
      .prefix(&renderer_owner::profile_prefix(&gone_owner_record))
      .tempdir()
      .expect("the orphan profile exists");
    let live_profile = Builder::new()
      .prefix(&renderer_owner::profile_prefix(&live_owner))
      .tempdir()
      .expect("the live profile exists");
    let orphan_directory = directory.path().join("orphan");
    let live_directory = directory.path().join("live");
    fs::create_dir(&orphan_directory).unwrap();
    fs::create_dir(&live_directory).unwrap();
    let orphan_browser_bin =
      chrome_program(&orphan_directory, json!([{"sleep_ms": 60000}, {"exit": 0}]));
    let live_browser_bin =
      chrome_program(&live_directory, json!([{"sleep_ms": 60000}, {"exit": 0}]));
    let orphan_crashpad_bin = crashpad_stub(directory.path(), "orphan_crashpad");
    let live_crashpad_bin = crashpad_stub(directory.path(), "live_crashpad");
    let unowned_crashpad_bin = crashpad_stub(directory.path(), "unowned_crashpad");
    let orphan_crashpad_db = directory.path().join("CrashReportsOutsideProfile");
    let home = charliebot_home_dir().expect("the test home resolves");
    let mut orphan_crashpad = Command::new(orphan_crashpad_bin)
      .arg(format!("--database={}", orphan_crashpad_db.display()))
      .process_group(0)
      .stdout(Stdio::null())
      .stderr(Stdio::null())
      .spawn()
      .expect("the orphan crashpad handler starts");
    let mut orphan_browser = Command::new(orphan_browser_bin)
      .arg("--headless")
      .env(CHARLIEBOT_HOME_ENV, &home)
      .arg(format!("--user-data-dir={}", orphan_profile.path().display()))
      .arg(format!("--crashpad-handler-pid={}", orphan_crashpad.id()))
      .process_group(0)
      .stdout(Stdio::null())
      .stderr(Stdio::null())
      .spawn()
      .expect("the orphan browser starts");
    let mut live_browser = Command::new(live_browser_bin)
      .arg("--headless")
      .arg(format!("--user-data-dir={}", live_profile.path().display()))
      .process_group(0)
      .stdout(Stdio::null())
      .stderr(Stdio::null())
      .spawn()
      .expect("the live server browser starts");
    let mut live_crashpad = Command::new(live_crashpad_bin)
      .arg(format!("--database={}/Crashpad", live_profile.path().display()))
      .process_group(0)
      .stdout(Stdio::null())
      .stderr(Stdio::null())
      .spawn()
      .expect("the live server crashpad handler starts");
    let mut unowned_crashpad = Command::new(unowned_crashpad_bin)
      .arg(format!("--database={}", directory.path().join("UnownedCrashReports").display()))
      .process_group(0)
      .stdout(Stdio::null())
      .stderr(Stdio::null())
      .spawn()
      .expect("the unowned crashpad handler starts");
    let orphan_browser_pid = orphan_browser.id();
    let orphan_crashpad_pid = orphan_crashpad.id();
    let live_browser_pid = live_browser.id();
    let live_crashpad_pid = live_crashpad.id();
    let unowned_crashpad_pid = unowned_crashpad.id();
    let test_pid = std::process::id();
    read_record(test_pid).expect("the test process has a proc record");

    // Each crashpad handler marks itself non-dumpable after its exec, so its exe read is refused only once that runs.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut scan = loop {
      let scan = read_process_scan().expect("the process table is readable");
      let ready = [
        orphan_browser_pid,
        orphan_crashpad_pid,
        live_browser_pid,
        live_crashpad_pid,
        unowned_crashpad_pid,
      ]
      .iter()
      .all(|pid| scan.records.iter().any(|process| process.pid == *pid));
      if ready
        && [orphan_crashpad_pid, live_crashpad_pid, unowned_crashpad_pid]
          .iter()
          .all(|pid| exe_read_refused(*pid))
      {
        break scan;
      }
      assert!(
        Instant::now() < deadline,
        "the crashpad handlers' exe reads were not refused (the test needs non-root)"
      );
      thread::sleep(Duration::from_millis(10));
    };
    scan.records.retain(|process| {
      [
        orphan_browser_pid,
        orphan_crashpad_pid,
        live_browser_pid,
        live_crashpad_pid,
        unowned_crashpad_pid,
        test_pid,
      ]
      .contains(&process.pid)
    });
    let orphan_browser_record =
      scan.records.iter().find(|process| process.pid == orphan_browser_pid).unwrap();
    let live_browser_record =
      scan.records.iter().find(|process| process.pid == live_browser_pid).unwrap();
    assert!(renderer_browser_profile(orphan_browser_record).is_some());
    assert!(renderer_browser_profile(live_browser_record).is_some());
    assert!(
      !profile_owner_is_gone(live_profile.path()).unwrap(),
      "the live profile's owner is the test process"
    );
    assert_ne!(
      nix::unistd::getpgid(Some(Pid::from_raw(orphan_browser_pid as i32))).unwrap(),
      nix::unistd::getpgid(Some(Pid::from_raw(orphan_crashpad_pid as i32))).unwrap(),
      "the crashpad handler uses a separate process group"
    );
    // The owner ends only now, so the orphan is not an orphan while the setup and process-group checks above run.
    // Another test's startup sweep runs in this process and would end the orphan's processes before those checks read
    // them.
    gone_owner.kill().expect("the owner that ends stops");
    gone_owner.wait().expect("the owner that ends is reaped");
    assert!(profile_owner_is_gone(orphan_profile.path()).unwrap(), "the orphan's owner has ended");

    assert_eq!(
      end_orphaned_renderers_from(&scan, &home).unwrap(),
      1,
      "the sweep proceeds past the refused exe read"
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while (process_alive(orphan_browser_pid as i32) || process_alive(orphan_crashpad_pid as i32))
      && Instant::now() < deadline
    {
      thread::sleep(Duration::from_millis(10));
    }
    assert!(!process_alive(orphan_browser_pid as i32));
    assert!(!process_alive(orphan_crashpad_pid as i32));
    assert!(!orphan_profile.path().exists());
    assert!(live_profile.path().exists());
    assert!(live_browser.try_wait().unwrap().is_none(), "the live owner's browser was ended");
    assert!(
      live_crashpad.try_wait().unwrap().is_none(),
      "the live owner's crashpad handler was ended"
    );
    assert!(
      unowned_crashpad.try_wait().unwrap().is_none(),
      "an unowned crashpad handler was ended"
    );

    orphan_browser.wait().unwrap();
    orphan_crashpad.wait().unwrap();
    live_browser.kill().unwrap();
    live_browser.wait().unwrap();
    live_crashpad.kill().unwrap();
    live_crashpad.wait().unwrap();
    unowned_crashpad.kill().unwrap();
    unowned_crashpad.wait().unwrap();
    live_profile.close().unwrap();
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn registered_lifecycle_closes_warm_renderer_and_its_crashpad_handler() {
    let (_home, features) = crate::test_support::features();
    let mut clock = StartupClock::new(Instant::now());
    let mut lifespan = match Lifespan::start(features, &mut clock).await.unwrap() {
      StartupOutcome::Ready(lifespan) => lifespan,
      StartupOutcome::Stopped(_) => panic!("the test lifecycle stopped during startup"),
    };
    let directory = tempfile::tempdir().expect("the test directory exists");
    let listener = TcpListener::bind("127.0.0.1:0").expect("the DevTools port binds");
    let port = listener.local_addr().expect("the DevTools address is available").port();
    let chrome = chrome_stub(directory.path(), port, &directory.path().join("launches.txt"));
    let server = cdp_server(listener, 1, "800");
    assert_eq!(
      server_renderer().render_marker(&chrome, "file:///synthetic/page.html").unwrap(),
      "800"
    );
    let profile = server_renderer()
      .renderer
      .lock()
      .unwrap()
      .as_ref()
      .expect("render_marker created the renderer, and it is warm")
      .user_data_dir
      .as_ref()
      .expect("the renderer has a profile")
      .path()
      .to_path_buf();
    let crashpad_bin = crashpad_stub(directory.path(), "lifecycle_crashpad");
    let mut crashpad = Command::new(crashpad_bin)
      .arg(format!("--database={}/Crashpad", profile.display()))
      .process_group(0)
      .stdout(Stdio::null())
      .stderr(Stdio::null())
      .spawn()
      .expect("the crashpad handler starts");
    let crashpad_pid = crashpad.id();
    let deadline = Instant::now() + Duration::from_secs(5);
    while read_record(crashpad_pid)
      .is_none_or(|process| !process_uses_renderer_profile(&process, &profile))
      && Instant::now() < deadline
    {
      thread::sleep(Duration::from_millis(10));
    }
    assert!(
      read_record(crashpad_pid)
        .is_some_and(|process| process_uses_renderer_profile(&process, &profile)),
      "the crashpad handler command line names the renderer profile"
    );

    let shutdown = lifespan
      .shutdown(tokio::time::Instant::now() + charliebot_services::lifespan::STOP_BUDGET)
      .await;
    assert!(shutdown.error.is_none(), "renderer lifecycle stop failed: {:?}", shutdown.error);
    server.join().unwrap();
    assert!(!profile.exists(), "the renderer profile remains after lifecycle shutdown");
    assert!(
      !process_alive(crashpad_pid as i32),
      "the renderer crashpad handler remains after shutdown"
    );
    crashpad.wait().unwrap();
    assert!(
      read_process_scan()
        .unwrap()
        .records
        .iter()
        .all(|process| !process_uses_renderer_profile(process, &profile)),
      "a process with the renderer profile in argv remains after shutdown"
    );
  }

  #[test]
  #[ignore = "integration"]
  fn renderer_close_drops_the_child_and_profile() {
    let directory = tempfile::tempdir().expect("a temporary directory exists");
    let listener = TcpListener::bind("127.0.0.1:0").expect("the DevTools port binds");
    let port = listener.local_addr().expect("the DevTools address is available").port();
    let chrome = chrome_stub(directory.path(), port, &directory.path().join("launches.txt"));
    let server = cdp_server(listener, 1, "800");
    let mut renderer = WarmRenderer::new(chrome);
    assert_eq!(renderer.render_marker("file:///synthetic/page.html").unwrap(), "800");
    let profile = renderer.user_data_dir.as_ref().unwrap().path().to_path_buf();
    renderer.close().unwrap();
    server.join().unwrap();
    assert!(!profile.exists());
  }
}

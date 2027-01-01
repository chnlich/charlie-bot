//! The server process that the integration checks run: a server on its own CHARLIEBOT_HOME, with the config it reads, the
//! listener it inherits and the log it writes. A check generates its home and writes its other files before it starts
//! the server. `chrome` is the headless Chrome that the browser checks drive against the server.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::fd::OwnedFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use charliebot_core::inherited_listener::USE_INHERITED_LISTENER_ENV;
use charliebot_services::test_home;

pub mod chrome;
pub mod dom;

/// How long a server has to log `server_ready` after it starts.
const SERVER_TIMEOUT: Duration = Duration::from_secs(60);

/// How many lines of the server's log a failing check prints.
const LOG_TAIL_LINES: usize = 60;

/// How long a `get` waits for its answer.
const READ_TIMEOUT: Duration = Duration::from_secs(60);

/// The `backends` section of a check that names no backend of its own: one Claude option, which opens new sessions.
pub const DEFAULT_BACKENDS: &str = "backends:\n  options:\n    - id: claude-synthetic\n      label: Synthetic\n      type: cc-claude\n      model: claude-fable-5-1\n    - id: claude-opus\n      label: Synthetic Opus\n      type: cc-claude\n      model: claude-opus-5\n    - id: claude-fable\n      label: Synthetic Fable\n      type: cc-claude\n      model: claude-fable-5-1\n  calls:\n    new_session: claude-synthetic\n";

fn config_text(port: u16, backends: &str, home: &Path) -> String {
  let body = format!(
    "server:\n  host: 127.0.0.1\n  port: {port}\n  session_memory_max_mb: 0\n  session_swap_max_mb: 0\n  session_tasks_max: 0\n  min_free_disk_gib: 0\n  enable_local_work_guard: false\n{backends}"
  );
  // A web reply's unread check scans the workspace directories, which refuse a missing entry; the home names its own
  // empty one in place of the missing default `~/workspace`.
  test_home::config_with_workspace(home, &body)
}

/// A server process on its own home. It is killed when the test ends. When the test fails, a failed start included, the
/// end of the server's log goes to stderr: the log lies in the test's directory, which is removed with the test.
pub struct Server {
  child: Child,
  port: u16,
  log: PathBuf,
}

impl Server {
  /// Starts `server_bin` with `home` as its CHARLIEBOT_HOME, `root` as HOME and `repo_root` as its repository, plus the
  /// variables in `env`. It writes the config for `home` with the default backends and logs to `log`, and returns once
  /// the log holds `server_ready`.
  pub fn start(
    root: &Path,
    home: &Path,
    log: &Path,
    server_bin: &Path,
    repo_root: &Path,
    env: &[(&str, &str)],
  ) -> Self {
    Self::start_with_backends(root, home, log, server_bin, repo_root, env, DEFAULT_BACKENDS)
  }

  /// [`Server::start`] with the `backends` section that the config names, so a check can give the CLI a probe backend
  /// that the server reads too.
  pub fn start_with_backends(
    root: &Path,
    home: &Path,
    log: &Path,
    server_bin: &Path,
    repo_root: &Path,
    env: &[(&str, &str)],
    backends: &str,
  ) -> Self {
    Self::start_with_config(root, home, log, server_bin, repo_root, env, |port| {
      config_text(port, backends, home)
    })
  }

  /// [`Server::start`] with the `config.yaml` text that `config` builds from the port this test binds, for a check that
  /// runs a config file as the product ships it.
  pub fn start_with_config(
    root: &Path,
    home: &Path,
    log: &Path,
    server_bin: &Path,
    repo_root: &Path,
    env: &[(&str, &str)],
    config: impl FnOnce(u16) -> String,
  ) -> Self {
    Self::start_with_file_size_limit(root, home, log, server_bin, repo_root, env, config, None)
  }

  /// [`Server::start_with_config`] with the child's file-size limit set to `limit` bytes, for a check that fills the
  /// disk the server writes on. The limit is set inside the child, so it never reaches this test process.
  #[allow(clippy::too_many_arguments)]
  pub fn start_with_config_and_file_size_limit(
    root: &Path,
    home: &Path,
    log: &Path,
    server_bin: &Path,
    repo_root: &Path,
    env: &[(&str, &str)],
    config: impl FnOnce(u16) -> String,
    limit: u64,
  ) -> Self {
    Self::start_with_file_size_limit(
      root,
      home,
      log,
      server_bin,
      repo_root,
      env,
      config,
      Some(limit),
    )
  }

  /// [`Server::start_with_config`] with `limit` applied to the child's `RLIMIT_FSIZE` when given.
  #[allow(clippy::too_many_arguments)]
  fn start_with_file_size_limit(
    root: &Path,
    home: &Path,
    log: &Path,
    server_bin: &Path,
    repo_root: &Path,
    env: &[(&str, &str)],
    config: impl FnOnce(u16) -> String,
    limit: Option<u64>,
  ) -> Self {
    // The server serves the listener this test binds, so the port is held from the pick until the server takes it.
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("a loopback port is free");
    let port = listener.local_addr().expect("the listener has an address").port();
    fs::write(home.join("config.yaml"), config(port)).expect("the config is written");
    let log_file = File::create(log).expect("the server log is created");
    let mut command = Command::new(server_bin);
    command
      .current_dir(repo_root)
      .env_clear()
      .env("PATH", "/usr/bin:/bin")
      .env("HOME", root)
      .env("CHARLIEBOT_HOME", home)
      .env("CHARLIEBOT_REPO_ROOT", repo_root)
      .env(USE_INHERITED_LISTENER_ENV, "1")
      // The server spools uploads in its temporary directory. It takes the test's own: an improve round's sandbox
      // refuses writes to /tmp itself.
      .envs(std::env::var_os("TMPDIR").map(|directory| ("TMPDIR", directory)))
      .envs(env.iter().copied())
      .stdin(Stdio::from(OwnedFd::from(listener)))
      .stdout(Stdio::from(log_file.try_clone().expect("the server log handle")))
      .stderr(Stdio::from(log_file));
    if let Some(limit) = limit {
      // A write past the limit fails with EFBIG instead of killing the server with SIGXFSZ. `pre_exec` runs between
      // fork and exec, where only async-signal-safe calls are allowed: `signal`, `getrlimit` and `setrlimit` are.
      // SAFETY: the hook calls only async-signal-safe libc functions on the child's own limit, before exec. `signal`
      // takes two constants and no pointer; `getrlimit` writes one `rlimit` into the initialized local `current`;
      // `setrlimit` only reads the live local `limit`.
      unsafe {
        command.pre_exec(move || {
          let previous = libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
          if previous == libc::SIG_ERR {
            return Err(std::io::Error::last_os_error());
          }
          let mut current = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
          if libc::getrlimit(libc::RLIMIT_FSIZE, &mut current) != 0 {
            return Err(std::io::Error::last_os_error());
          }
          let limit = libc::rlimit { rlim_cur: limit, rlim_max: current.rlim_max };
          if libc::setrlimit(libc::RLIMIT_FSIZE, &limit) != 0 {
            return Err(std::io::Error::last_os_error());
          }
          Ok(())
        });
      }
    }
    let child = command.spawn().expect("the server process starts");
    let mut server = Self { child, port, log: log.to_path_buf() };
    server.wait_until_ready(log);
    server
  }

  /// The server process's id, for a check that changes its limits from outside.
  pub fn pid(&self) -> u32 {
    self.child.id()
  }

  /// Ends the server process with SIGKILL and reaps it, as a crash does. The port it served frees with it.
  pub fn sigkill(&mut self) {
    if self.child.try_wait().expect("the server status can be read").is_none() {
      self.child.kill().expect("the server takes SIGKILL");
    }
    self.child.wait().expect("the killed server is reaped");
  }

  pub fn port(&self) -> u16 {
    self.port
  }

  pub fn base(&self) -> String {
    format!("http://127.0.0.1:{}", self.port)
  }

  /// Returns once the server's log holds `server_ready`. The handed listener accepts connections before the server
  /// serves them, so a connection proves nothing about readiness.
  fn wait_until_ready(&mut self, log: &Path) {
    let deadline = Instant::now() + SERVER_TIMEOUT;
    loop {
      let text = fs::read_to_string(log).unwrap_or_default();
      if text.split_whitespace().any(|word| word == "server_ready") {
        return;
      }
      if let Some(status) = self.child.try_wait().expect("the server status can be read") {
        panic!("the server exited before it was ready: {status}");
      }
      assert!(
        Instant::now() < deadline,
        "the server logged no server_ready within {SERVER_TIMEOUT:?}"
      );
      thread::sleep(Duration::from_millis(50));
    }
  }
}

impl Drop for Server {
  fn drop(&mut self) {
    if self.child.try_wait().expect("the server status can be read").is_none() {
      let _ = self.child.kill();
      let _ = self.child.wait();
    }
    if thread::panicking() {
      let text = fs::read_to_string(&self.log).unwrap_or_else(|error| error.to_string());
      let lines = text.lines().collect::<Vec<_>>();
      let tail = &lines[lines.len().saturating_sub(LOG_TAIL_LINES)..];
      eprintln!("the end of the server's log:\n{}", tail.join("\n"));
    }
  }
}

/// A GET of `path` on the server, as HTTP/1.0 so the answer carries no chunked framing. Returns the status and body.
pub fn get(server: &Server, path: &str) -> (u16, String) {
  let mut stream =
    TcpStream::connect(("127.0.0.1", server.port())).expect("the server accepts a connection");
  stream.set_read_timeout(Some(READ_TIMEOUT)).expect("the read timeout is set");
  write!(stream, "GET {path} HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n").expect("the request is sent");
  let mut response = String::new();
  stream.read_to_string(&mut response).expect("the response is read");
  let (head, body) = response.split_once("\r\n\r\n").expect("the response has a head");
  let status = head.split_whitespace().nth(1).expect("the status line has a code");
  (status.parse().expect("the status code is a number"), body.to_owned())
}

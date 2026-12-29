//! The sandbox that each CLI contract test runs its `charliebot` process in.
//!
//! A process gets a cleared environment, a temp `CHARLIEBOT_HOME`, the running release and the checkout's host
//! wrappers, and a 20 s timeout. A test that starts a process also starts a stub server and points `server.port` at
//! it, so no test reaches a live server or the host's home.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;

/// How long one CLI process may run before the test kills it and fails.
const PROCESS_TIMEOUT: Duration = Duration::from_secs(20);

/// The checkout root. A test that needs a shipped prompt or genre template reads it from here.
pub const CHECKOUT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../..");

pub struct Sandbox {
  temp: TempDir,
}

impl Sandbox {
  pub fn new() -> Sandbox {
    let sandbox = Sandbox { temp: tempfile::tempdir().expect("a temp root") };
    // The running release: the link `scripts/switch-server.sh` makes before a release starts.
    let releases = sandbox.root().join("releases");
    fs::create_dir_all(&releases).expect("the releases directory");
    std::os::unix::fs::symlink("sha-running", releases.join("current"))
      .expect("the running release link");
    // The agent gh wrapper and ssh guard that the CLI's host builder looks for in the checkout.
    sandbox.write_executable("repo/rust/crates/runtime/agents/gh_wrapper/gh", "#!/bin/sh\n");
    sandbox.write_executable("repo/rust/crates/runtime/agents/ssh_guard/ssh", "#!/bin/sh\n");
    sandbox
  }

  pub fn root(&self) -> &Path {
    self.temp.path()
  }

  pub fn home(&self) -> PathBuf {
    self.root().join("home")
  }

  /// Write a file under the sandbox root, creating its directories.
  pub fn write(&self, relative: &str, content: &str) {
    let path = self.root().join(relative);
    fs::create_dir_all(path.parent().expect("a file has a parent")).expect("the file's directory");
    fs::write(&path, content).expect("the file");
  }

  /// Write an executable script under the sandbox root: a stub agent CLI or a publisher.
  pub fn write_executable(&self, relative: &str, script: &str) {
    let path = self.root().join(relative);
    fs::create_dir_all(path.parent().expect("a file has a parent"))
      .expect("the script's directory");
    charliebot_shell_harness::write_executable(&path, script);
  }

  /// Create a directory under the sandbox root and return it, for a process that runs from inside it.
  pub fn directory(&self, relative: &str) -> PathBuf {
    let path = self.root().join(relative);
    fs::create_dir_all(&path).expect("the directory");
    path
  }

  /// Write `home/config.yaml` with the stub's port, followed by `extra` config text.
  pub fn configure(&self, port: u16, extra: &str) {
    self.write("home/config.yaml", &format!("server:\n  port: {port}\n{extra}"));
  }

  /// A `charliebot` process with the arguments, a cleared environment and the sandbox's paths, run from the root.
  pub fn charliebot(&self, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_charliebot"));
    command
      .args(args)
      .current_dir(self.root())
      .env_clear()
      .env("CHARLIEBOT_HOME", self.home())
      .env("HOME", self.root().join("user-home"))
      .env("PATH", std::env::var_os("PATH").unwrap_or_default())
      .env("CHARLIEBOT_REPO_ROOT", self.root().join("repo"))
      .env("CHARLIEBOT_RELEASES_DIR", self.root().join("releases"));
    command
  }
}

/// One finished process: its exit code and output, read after it exited.
pub struct Finished {
  pub code: i32,
  pub stdout: String,
  pub stderr: String,
}

impl Finished {
  /// The stderr of a refusal that the CLI prints as one JSON line.
  pub fn stderr_json(&self) -> Value {
    serde_json::from_str(self.stderr.trim())
      .unwrap_or_else(|error| panic!("stderr is not JSON ({error}): {}", self.stderr))
  }
}

/// Write `text` as the message file of `session`, under `home/sessions/<session>` where `session send --file` reads it
/// from, and return its absolute path: the `--file` value of a send from that session.
pub fn session_message_file(sandbox: &Sandbox, session: &str, text: &str) -> String {
  let relative = format!("home/sessions/{session}/message.txt");
  sandbox.write(&relative, text);
  sandbox.root().join(relative).to_str().expect("a UTF-8 path").to_string()
}

/// Run a command to completion within `PROCESS_TIMEOUT`. A process that runs past it is killed and the test fails.
pub fn run(command: &mut Command) -> Finished {
  run_with_input(command, None)
}

/// Run a command to completion with `text` written to its stdin, then closed.
pub fn run_with_stdin(command: &mut Command, text: &str) -> Finished {
  run_with_input(command, Some(text))
}

fn run_with_input(command: &mut Command, input: Option<&str>) -> Finished {
  let stdin = if input.is_some() { Stdio::piped() } else { Stdio::null() };
  command.stdin(stdin).stdout(Stdio::piped()).stderr(Stdio::piped());
  let mut child = command.spawn().expect("the CLI process starts");
  if let Some(text) = input {
    child
      .stdin
      .take()
      .expect("stdin is piped")
      .write_all(text.as_bytes())
      .expect("the stdin text is written");
  }
  let status = wait_bounded(&mut child).unwrap_or_else(|| {
    panic!("the CLI process ran past {} s and was killed", PROCESS_TIMEOUT.as_secs())
  });
  let mut stdout = String::new();
  child
    .stdout
    .take()
    .expect("stdout is piped")
    .read_to_string(&mut stdout)
    .expect("the CLI's stdout");
  let mut stderr = String::new();
  child
    .stderr
    .take()
    .expect("stderr is piped")
    .read_to_string(&mut stderr)
    .expect("the CLI's stderr");
  let code = status.code().expect("the CLI exited from a signal");
  Finished { code, stdout, stderr }
}

/// Wait for one CLI process. Past `PROCESS_TIMEOUT` it is killed and `None` answers.
fn wait_bounded(child: &mut Child) -> Option<ExitStatus> {
  let started = Instant::now();
  loop {
    if let Some(status) = child.try_wait().expect("the CLI process can be polled") {
      return Some(status);
    }
    if started.elapsed() > PROCESS_TIMEOUT {
      child.kill().expect("the overdue CLI process is killed");
      child.wait().expect("the killed CLI process is reaped");
      return None;
    }
    std::thread::sleep(Duration::from_millis(10));
  }
}

/// Run `charliebot` with the sandbox's `bin/` as its whole `PATH`, so the stub agent CLI answers the read, and the
/// checkout as its prompt tree.
pub fn reader_command(sandbox: &Sandbox, args: &[&str]) -> Command {
  let mut command = sandbox.charliebot(args);
  command.env("PATH", sandbox.root().join("bin")).env("CHARLIEBOT_REPO_ROOT", CHECKOUT);
  command
}

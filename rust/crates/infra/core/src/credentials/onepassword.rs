//! `op read`, the one way a 1Password reference turns into its value.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{ErrorKind, Read};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;

/// The longest one `op read` may take.
pub(crate) const OP_TIMEOUT: Duration = Duration::from_secs(10);
/// What `op` needs from this process's environment. Everything else stays behind, `OP_CONNECT_*` included.
const PASSED_ENVIRONMENT: [&str; 8] = [
  "PATH",
  "HOME",
  "HTTPS_PROXY",
  "HTTP_PROXY",
  "NO_PROXY",
  "https_proxy",
  "http_proxy",
  "no_proxy",
];
const TOKEN_ENVIRONMENT: &str = "OP_SERVICE_ACCOUNT_TOKEN";

/// The values of `references`, one `op read` each, all at once. An `Err` is the reason without the reference.
pub(crate) fn read_all<'a>(
  program: &Path,
  token: Option<&str>,
  timeout: Duration,
  references: impl IntoIterator<Item = &'a str>,
) -> HashMap<String, Result<String, String>> {
  thread::scope(|scope| {
    let reads: Vec<_> = references
      .into_iter()
      .map(|reference| (reference, scope.spawn(move || read(program, token, timeout, reference))))
      .collect();
    reads
      .into_iter()
      .map(|(reference, handle)| {
        (reference.to_string(), handle.join().expect("an op read thread does not panic"))
      })
      .collect()
  })
}

fn read(
  program: &Path,
  token: Option<&str>,
  timeout: Duration,
  reference: &str,
) -> Result<String, String> {
  let Some(token) = token.filter(|token| !token.is_empty()) else {
    return Err("credentials.onepassword.service_account_token is not set".to_string());
  };
  let environment: Vec<(&str, OsString)> = PASSED_ENVIRONMENT
    .iter()
    .filter_map(|name| std::env::var_os(name).map(|value| (*name, value)))
    .collect();
  let mut child = Command::new(program)
    .args(["read", "--no-newline", "--cache=false", reference])
    .env_clear()
    .envs(environment)
    .env(TOKEN_ENVIRONMENT, token)
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    // A timeout kills whatever `op` started along with it, so no holder of its pipes outlives the read.
    .process_group(0)
    .spawn()
    .map_err(|error| match error.kind() {
      ErrorKind::NotFound => "op is not installed or not on PATH".to_string(),
      _ => format!("cannot run op: {error}"),
    })?;
  let deadline = Instant::now() + timeout;
  let stdout = drain(child.stdout.take().expect("stdout is piped"));
  let Ok(value) = stdout.recv_timeout(deadline.saturating_duration_since(Instant::now())) else {
    kill(&mut child);
    return Err(format!("op did not answer within {} seconds", timeout.as_secs()));
  };
  let status = loop {
    match child.try_wait().map_err(|error| format!("cannot wait for op: {error}"))? {
      Some(status) => break status,
      None if Instant::now() >= deadline => {
        kill(&mut child);
        return Err(format!("op did not answer within {} seconds", timeout.as_secs()));
      }
      None => thread::sleep(Duration::from_millis(5)),
    }
  };
  if !status.success() {
    return Err(format!("op failed with {status}"));
  }
  let value = value.map_err(|_| "cannot read the complete op reply".to_string())?;
  match String::from_utf8(value) {
    Ok(value) if value.is_empty() => Err("1Password returned an empty value".to_string()),
    Ok(value) => Ok(value),
    Err(_) => Err("the value is not UTF-8 text".to_string()),
  }
}

fn drain(mut pipe: impl Read + Send + 'static) -> Receiver<std::io::Result<Vec<u8>>> {
  let (sender, receiver) = mpsc::channel();
  thread::spawn(move || {
    let mut bytes = Vec::new();
    let _ = sender.send(pipe.read_to_end(&mut bytes).map(|_| bytes));
  });
  receiver
}

fn kill(child: &mut Child) {
  // The group is gone when `op` and its children already exited.
  let _ = killpg(Pid::from_raw(child.id() as i32), Signal::SIGKILL);
  let _ = child.wait();
}

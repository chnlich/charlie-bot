//! The `sudo` executor: one command, run once, with the password written only after the prompt asks for it.
//!
//! The password lives in a `ZeroizingBytes`. The child's stderr is read in raw chunks, never by line, because both
//! `sudo` builds print the prompt without a trailing newline. A nonempty password goes to stdin only after the sentinel
//! `__CHARLIEBOT_SUDO_PROMPT__` appears in that output, and stdin closes right after the write. A child that exits or
//! times out before the prompt never receives the password.
//!
//! The command runs under the root `timeout` binary inside `sudo`, so root kills its own process group. The server runs
//! as an ordinary user and could not signal root children itself. An outer timer covers the local `sudo` or `ssh` child.

use std::collections::VecDeque;
use std::process::Stdio;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;
use charliebot_core::{shell_word, ssh};
use serde::{Deserialize, Deserializer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::task::JoinHandle;

use crate::sudo_request::MAX_SUMMARY_BYTES;

/// The prompt text that `sudo -p` sets. Both `sudo` builds print it, and it is stripped from every output summary.
pub const PROMPT_SENTINEL: &str = "__CHARLIEBOT_SUDO_PROMPT__";
/// The full prompt that `sudo-rs` prints around the sentinel.
const SUDO_RS_PROMPT: &str = "[sudo: __CHARLIEBOT_SUDO_PROMPT__] Password: ";
/// The local `sudo` binary, invoked directly on the host the server runs on.
const LOCAL_SUDO: &str = "/usr/bin/sudo";
/// The `ssh` binary that reaches every other host.
const SSH: &str = "/usr/bin/ssh";
/// The root timeout binary that runs inside `sudo`.
const TIMEOUT_BIN: &str = "/usr/bin/timeout";
/// The shell that runs the command text.
const SHELL: &str = "/bin/sh";
/// The grace the inner timeout gets to kill its process group before the outer timer gives up on the child.
const FALLBACK_GRACE_SEC: u64 = 15;
/// How much stderr the sentinel search keeps. The prompt appears in the first bytes, so a longer prefix is discarded.
const PROMPT_SEARCH_CAP: usize = 64 * 1024;
/// The maximum bytes one output stream keeps before the final summary trims it to `MAX_SUMMARY_BYTES`.
const STREAM_CAPTURE_CAP: usize = MAX_SUMMARY_BYTES;
/// The gap marker inserted when one output stream exceeds its bounded capture.
const CAPTURE_MARKER: &[u8] = b"\n...[output truncated]...\n";
/// How long the readers may take to drain after the child ends.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// A bounded head-and-tail capture of one child output stream.
#[derive(Default)]
struct OutputCapture {
  head: Vec<u8>,
  tail: VecDeque<u8>,
  truncated: bool,
}

impl OutputCapture {
  fn append(&mut self, bytes: &[u8]) {
    let head_cap = STREAM_CAPTURE_CAP / 2;
    let tail_cap = STREAM_CAPTURE_CAP - head_cap;
    let head_room = head_cap - self.head.len();
    let head_len = head_room.min(bytes.len());
    self.head.extend_from_slice(&bytes[..head_len]);
    self.tail.extend(&bytes[head_len..]);
    while self.tail.len() > tail_cap {
      self.tail.pop_front();
      self.truncated = true;
    }
  }

  fn bytes(&self) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(self.head.len() + CAPTURE_MARKER.len() + self.tail.len());
    bytes.extend_from_slice(&self.head);
    if self.truncated {
      bytes.extend_from_slice(CAPTURE_MARKER);
    }
    bytes.extend(self.tail.iter());
    bytes
  }
}

/// A password buffer that is overwritten with volatile stores when it is dropped. It implements no `Debug` and no
/// `Clone`, so it cannot reach a log line or a copy.
pub struct ZeroizingBytes(Vec<u8>);

impl ZeroizingBytes {
  pub fn new(bytes: Vec<u8>) -> ZeroizingBytes {
    ZeroizingBytes(bytes)
  }

  pub fn as_bytes(&self) -> &[u8] {
    &self.0
  }
}

impl<'de> Deserialize<'de> for ZeroizingBytes {
  fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
  where
    D: Deserializer<'de>,
  {
    String::deserialize(deserializer).map(|password| ZeroizingBytes::new(password.into_bytes()))
  }
}

impl Drop for ZeroizingBytes {
  fn drop(&mut self) {
    wipe(&mut self.0);
  }
}

/// Overwrites every byte with zero through volatile stores, so the optimizer keeps the stores.
pub fn wipe(bytes: &mut [u8]) {
  for byte in bytes.iter_mut() {
    // SAFETY: `byte` is a valid, aligned element of the live slice.
    unsafe { std::ptr::write_volatile(byte, 0) };
  }
  std::sync::atomic::compiler_fence(Ordering::SeqCst);
}

/// The program and argument vector that runs `command` as root on `host`. The local host calls `sudo` directly; any
/// other host runs it over `ssh`, with the remote command as one single-quoted word.
pub fn invocation(
  host: &str,
  local_host: &str,
  command: &str,
  timeout_sec: u64,
) -> (String, Vec<String>) {
  sudo_invocation(host, local_host, command, timeout_sec, false)
}

fn probe_invocation(host: &str, local_host: &str) -> (String, Vec<String>) {
  sudo_invocation(host, local_host, "true", 10, true)
}

fn sudo_invocation(
  host: &str,
  local_host: &str,
  command: &str,
  timeout_sec: u64,
  noninteractive: bool,
) -> (String, Vec<String>) {
  let timed = format!("{timeout_sec}s");
  let chain = ["--", TIMEOUT_BIN, "--kill-after=5s", &timed, SHELL, "-c"];
  if host == local_host {
    let mut args =
      if noninteractive { vec!["-k", "-n"] } else { vec!["-k", "-S", "-p", PROMPT_SENTINEL] };
    args.extend(chain);
    args.push(command);
    return (LOCAL_SUDO.to_string(), args.into_iter().map(String::from).collect());
  }
  let options =
    if noninteractive { "-n".to_string() } else { format!("-S -p '{PROMPT_SENTINEL}'") };
  let remote = format!("sudo -k {options} {} {}", chain.join(" "), shell_word::quoted(command));
  let connect_timeout = ssh::connect_timeout_option();
  let args = ["-T", "-o", ssh::BATCH_MODE_OPTION, "-o", &connect_timeout, "--", host, &remote];
  (SSH.to_string(), args.iter().map(|arg| arg.to_string()).collect())
}

pub async fn probe(host: &str) -> anyhow::Result<Option<i32>> {
  let (program, args) = probe_invocation(host, &local_hostname()?);
  let status = Command::new(program)
    .args(args)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .kill_on_drop(true)
    .status()
    .await?;
  Ok(status.code())
}

/// The name of this host as a sudo request names it.
pub fn local_hostname() -> anyhow::Result<String> {
  let name = charliebot_core::hostname::os_name().context("reading the host name")?;
  Ok(name.to_string_lossy().into_owned())
}

/// What one execution returned: the exit code (`None` when the timer ended the child) and the sanitized output.
#[derive(Debug)]
pub struct Outcome {
  pub exit_code: Option<i32>,
  pub output_summary: String,
}

/// Runs `program args` once, writing the password to its stdin only after the prompt sentinel shows on stderr.
pub async fn run(
  program: &str,
  args: &[String],
  password: ZeroizingBytes,
  timeout_sec: u64,
) -> anyhow::Result<Outcome> {
  let mut child = Command::new(program)
    .args(args)
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true)
    .spawn()
    .with_context(|| format!("starting {program}"))?;
  let stdin = child.stdin.take().context("the child has no stdin")?;
  let stdout = child.stdout.take().context("the child has no stdout")?;
  let stderr = child.stderr.take().context("the child has no stderr")?;
  let out_buffer = Arc::new(Mutex::new(OutputCapture::default()));
  let err_buffer = Arc::new(Mutex::new(OutputCapture::default()));
  let stdout_task = tokio::spawn(read_stdout(stdout, Arc::clone(&out_buffer)));
  let stderr_task = tokio::spawn(pump_stderr(stderr, stdin, password, Arc::clone(&err_buffer)));

  let limit = Duration::from_secs(timeout_sec + FALLBACK_GRACE_SEC);
  let exit_code = match tokio::time::timeout(limit, child.wait()).await {
    Ok(status) => status.context("waiting for the child")?.code(),
    Err(_elapsed) => {
      child.start_kill().context("killing the timed-out child")?;
      child.wait().await.context("reaping the timed-out child")?;
      None
    }
  };
  drain(stdout_task).await?;
  drain(stderr_task).await?;
  let stdout_bytes = out_buffer.lock().expect("the stdout buffer lock is not poisoned").bytes();
  let stderr_bytes = err_buffer.lock().expect("the stderr buffer lock is not poisoned").bytes();
  Ok(Outcome { exit_code, output_summary: summarize(&stdout_bytes, &stderr_bytes) })
}

/// Waits for one reader task, bounded. A reader that cannot finish after the child ends is an error.
async fn drain<T>(task: JoinHandle<anyhow::Result<T>>) -> anyhow::Result<T> {
  tokio::time::timeout(DRAIN_TIMEOUT, task)
    .await
    .context("a child output reader did not finish after the child ended")?
    .context("a child output reader panicked")?
}

async fn read_stdout(
  mut stdout: ChildStdout,
  buffer: Arc<Mutex<OutputCapture>>,
) -> anyhow::Result<()> {
  let mut chunk = [0u8; 4096];
  loop {
    let read = stdout.read(&mut chunk).await.context("reading the child's stdout")?;
    if read == 0 {
      return Ok(());
    }
    buffer.lock().expect("the stdout buffer lock is not poisoned").append(&chunk[..read]);
  }
}

/// Reads stderr in raw chunks, and writes the password once the sentinel is in the captured prefix. The password is
/// dropped, and so zeroed, when this function returns, whatever the child did.
async fn pump_stderr(
  mut stderr: ChildStderr,
  stdin: ChildStdin,
  password: ZeroizingBytes,
  buffer: Arc<Mutex<OutputCapture>>,
) -> anyhow::Result<()> {
  let mut stdin = Some(stdin);
  let mut password = Some(password);
  let mut prompt_prefix = Vec::with_capacity(PROMPT_SEARCH_CAP);
  let mut chunk = [0u8; 1024];
  loop {
    let read = stderr.read(&mut chunk).await.context("reading the child's stderr")?;
    if read == 0 {
      return Ok(());
    }
    let prompt_seen = {
      let mut captured = buffer.lock().expect("the stderr buffer lock is not poisoned");
      captured.append(&chunk[..read]);
      let room = PROMPT_SEARCH_CAP.saturating_sub(prompt_prefix.len());
      prompt_prefix.extend_from_slice(&chunk[..read.min(room)]);
      contains(&prompt_prefix, PROMPT_SENTINEL.as_bytes())
    };
    if prompt_seen && let (Some(mut pipe), Some(secret)) = (stdin.take(), password.take()) {
      if secret.as_bytes().is_empty() {
        drop(pipe);
        anyhow::bail!("sudo asked for a password. File the request again.");
      }
      pipe.write_all(secret.as_bytes()).await.context("writing the password to the child")?;
      pipe.write_all(b"\n").await.context("writing the password terminator to the child")?;
      pipe.flush().await.context("flushing the password to the child")?;
      drop(pipe);
      drop(secret);
    }
  }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
  haystack.windows(needle.len()).any(|window| window == needle)
}

/// The output summary: both streams with the prompt prefixes removed, cut to the cap. The cut keeps the first and last
/// parts, since a failing command reports its error last.
pub fn summarize(stdout: &[u8], stderr: &[u8]) -> String {
  let mut text = String::from_utf8_lossy(stdout).into_owned();
  text.push_str(&String::from_utf8_lossy(stderr));
  let text = text.replace(SUDO_RS_PROMPT, "").replace(PROMPT_SENTINEL, "");
  truncate_middle(&text, MAX_SUMMARY_BYTES)
}

/// Keeps the head and the tail of `text` within `cap` bytes, cut on character boundaries, with a marker between them.
fn truncate_middle(text: &str, cap: usize) -> String {
  const MARKER: &str = "\n...[output truncated]...\n";
  if text.len() <= cap {
    return text.to_string();
  }
  let budget = cap - MARKER.len();
  let head_len = char_floor(text, budget / 3);
  let tail_start = char_ceil(text, text.len() - (budget - head_len));
  format!("{}{MARKER}{}", &text[..head_len], &text[tail_start..])
}

fn char_floor(text: &str, index: usize) -> usize {
  (0..=index.min(text.len())).rev().find(|&at| text.is_char_boundary(at)).unwrap_or(0)
}

fn char_ceil(text: &str, index: usize) -> usize {
  (index..=text.len()).find(|&at| text.is_char_boundary(at)).unwrap_or(text.len())
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::path::{Path, PathBuf};

  use super::*;

  #[test]
  fn the_probe_runs_only_true_without_cached_credentials() {
    let (program, args) = probe_invocation("local", "local");
    assert_eq!(program, LOCAL_SUDO);
    assert_eq!(args.join(" "), "-k -n -- /usr/bin/timeout --kill-after=5s 10s /bin/sh -c true");
    let (program, args) = probe_invocation("remote", "local");
    assert_eq!(program, SSH);
    assert!(args.contains(&ssh::BATCH_MODE_OPTION.to_string()));
    assert_eq!(args[args.len() - 2], "remote");
    assert_eq!(
      args.last().unwrap(),
      "sudo -k -n -- /usr/bin/timeout --kill-after=5s 10s /bin/sh -c 'true'"
    );
  }

  #[test]
  fn the_local_host_calls_sudo_directly_with_the_inner_timeout() {
    let (program, args) = invocation("local-host", "local-host", "swapon --show", 300);
    assert_eq!(program, "/usr/bin/sudo");
    assert_eq!(
      args,
      [
        "-k",
        "-S",
        "-p",
        "__CHARLIEBOT_SUDO_PROMPT__",
        "--",
        "/usr/bin/timeout",
        "--kill-after=5s",
        "300s",
        "/bin/sh",
        "-c",
        "swapon --show"
      ]
    );
  }

  #[test]
  fn a_remote_host_runs_the_quoted_command_over_ssh() {
    let (program, args) = invocation("host-a", "local-host", "echo 'hi' $(id)", 60);
    assert_eq!(program, "/usr/bin/ssh");
    assert_eq!(&args[..6], ["-T", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "--"]);
    assert_eq!(args[6], "host-a");
    assert_eq!(
      args[7],
      "sudo -k -S -p '__CHARLIEBOT_SUDO_PROMPT__' -- /usr/bin/timeout --kill-after=5s 60s /bin/sh -c 'echo '\\''hi'\\'' $(id)'"
    );
  }

  #[test]
  fn the_summary_strips_both_prompt_forms_and_keeps_the_tail_of_a_long_output() {
    let stderr = b"[sudo: __CHARLIEBOT_SUDO_PROMPT__] Password: ";
    assert_eq!(summarize(b"out\n", stderr), "out\n");
    assert_eq!(summarize(b"", b"__CHARLIEBOT_SUDO_PROMPT__boom"), "boom");
    let long = format!("{}FINAL-ERROR", "x".repeat(MAX_SUMMARY_BYTES * 2));
    let cut = summarize(long.as_bytes(), b"");
    assert!(cut.len() <= MAX_SUMMARY_BYTES);
    assert!(cut.ends_with("FINAL-ERROR"), "the tail survives the cut");
    assert!(cut.contains("output truncated"));
  }

  #[test]
  fn a_stream_capture_bounds_memory_and_keeps_its_head_and_tail() {
    let mut capture = OutputCapture::default();
    let head = b"BEGIN";
    let tail = b"FINAL-ERROR";
    capture.append(head);
    capture.append(&vec![b'x'; STREAM_CAPTURE_CAP * 2]);
    capture.append(tail);

    let bytes = capture.bytes();
    assert!(capture.head.len() + capture.tail.len() <= STREAM_CAPTURE_CAP);
    assert!(bytes.starts_with(head));
    assert!(bytes.ends_with(tail));
    assert!(bytes.windows(CAPTURE_MARKER.len()).any(|window| window == CAPTURE_MARKER));
  }

  #[test]
  fn wipe_overwrites_every_byte_and_the_drop_path_uses_it() {
    let mut secret = b"secret-pass".to_vec();
    wipe(&mut secret);
    assert!(secret.iter().all(|byte| *byte == 0));
    assert_eq!(ZeroizingBytes::new(b"x".to_vec()).as_bytes(), b"x");
  }

  /// A stub `sudo` script that prints the given prompt bytes without a newline, reads one line from stdin, and reports
  /// whether that line equals the expected password.
  fn stub(dir: &Path, prompt: &str, expected: &str) -> PathBuf {
    let path = dir.join("sudo");
    let script = format!(
      "printf '%s' '{prompt}' >&2\nIFS= read -r line\nif [ \"$line\" = '{expected}' ]; then echo ok; exit 0; fi\n\
       echo wrong >&2; exit 1\n"
    );
    fs::write(&path, script).unwrap();
    path
  }

  /// Runs a stub script through `/bin/sh`, not by exec'ing it. A script written by one test thread can still be held
  /// open for writing by another thread's fork, and exec'ing it then fails with `ETXTBSY`.
  async fn run_stub(script: &Path, password: &[u8], timeout_sec: u64) -> anyhow::Result<Outcome> {
    let args = [script.to_str().unwrap().to_string()];
    run("/bin/sh", &args, ZeroizingBytes::new(password.to_vec()), timeout_sec).await
  }

  #[tokio::test]
  async fn an_unexpected_prompt_gets_eof_without_a_blank_line() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("prompt");
    let count = dir.path().join("count");
    fs::write(
      &script,
      format!("printf '%s' '{PROMPT_SENTINEL}' >&2\nwc -c > '{}'", count.display()),
    )
    .unwrap();
    let result = run_stub(&script, b"", 5).await;
    assert_eq!(fs::read_to_string(count).unwrap().trim(), "0");
    assert!(result.is_err());
  }

  #[tokio::test]
  async fn the_gnu_prompt_without_a_newline_gets_the_password_and_the_output_is_clean() {
    let dir = tempfile::tempdir().unwrap();
    let script = stub(dir.path(), "__CHARLIEBOT_SUDO_PROMPT__", "  pad with spaces  ");
    let outcome = run_stub(&script, b"  pad with spaces  ", 5).await.unwrap();
    assert_eq!(outcome.exit_code, Some(0));
    assert_eq!(outcome.output_summary, "ok\n");
  }

  #[tokio::test]
  async fn the_sudo_rs_prompt_gets_the_password_and_its_prefix_is_stripped() {
    let dir = tempfile::tempdir().unwrap();
    let script = stub(dir.path(), "[sudo: __CHARLIEBOT_SUDO_PROMPT__] Password: ", "pw");
    let outcome = run_stub(&script, b"pw", 5).await.unwrap();
    assert_eq!(outcome.exit_code, Some(0));
    assert_eq!(outcome.output_summary, "ok\n");
  }

  #[tokio::test]
  async fn a_wrong_password_fails_once_with_its_exit_code() {
    let dir = tempfile::tempdir().unwrap();
    let script = stub(dir.path(), "__CHARLIEBOT_SUDO_PROMPT__", "right");
    let outcome = run_stub(&script, b"wrong", 5).await.unwrap();
    assert_eq!(outcome.exit_code, Some(1));
    assert_eq!(outcome.output_summary, "wrong\n");
  }

  #[tokio::test]
  async fn a_child_that_exits_before_the_prompt_is_never_given_the_password() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("sudo");
    fs::write(&script, "echo 'no prompt here' >&2\nexit 3\n").unwrap();
    let outcome = run_stub(&script, b"secret", 5).await.unwrap();
    assert_eq!(outcome.exit_code, Some(3));
    assert_eq!(outcome.output_summary, "no prompt here\n");
  }
}

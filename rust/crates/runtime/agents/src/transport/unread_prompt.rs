//! A prompt write that fails because the command closed its end of the pipe, judged by how the command ended.
//!
//! A command can stop before it reads its prompt, such as a launcher that refuses a busy host. Its write then fails with
//! a broken pipe. The judgment reads the finished process, so it holds in either order of the exit and the write error.

use std::io::{self, ErrorKind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use nix::sys::signal::Signal;
use tokio::sync::watch::Receiver;

use super::kill;

/// Settles the error of a prompt write. `own_exit` is the exit code of a command that ended by itself, and `None` for a
/// command that the server ended.
///
/// A broken pipe of a command that exited with a failure code is `Ok`: that exit code and the command's stderr are the
/// run's record. A command that exited 0 stays an error, because it did not do its work. Every other error is returned
/// as it is. That includes a command ended by a signal (a negative code), so a stop that signals a run before its prompt
/// write keeps the broken pipe that the stop is recognized by.
pub fn judge(error: io::Error, own_exit: Option<i32>) -> io::Result<()> {
  if error.kind() != ErrorKind::BrokenPipe {
    return Err(error);
  }
  match own_exit {
    Some(0) => Err(io::Error::new(
      ErrorKind::BrokenPipe,
      format!("the command exited 0 without reading its prompt: {error}"),
    )),
    Some(code) if code > 0 => Ok(()),
    _ => Err(error),
  }
}

/// Whether a write failed in another way than the command closing its end of the pipe.
pub(crate) fn is_other_failure(written: &io::Result<()>) -> bool {
  written.as_ref().is_err_and(|error| error.kind() != ErrorKind::BrokenPipe)
}

/// The reader of a followed command's prompt pipe.
#[derive(Clone)]
pub(crate) struct PromptReader {
  pid: u32,
  exit: Receiver<Option<Result<i32, String>>>,
  grace: Duration,
  ended: Arc<AtomicBool>,
}

impl PromptReader {
  pub(crate) fn new(
    pid: u32,
    exit: Receiver<Option<Result<i32, String>>>,
    cleanup_timeout: Duration,
  ) -> Self {
    let grace = cleanup_timeout.min(kill::KILL_ESCALATION_GRACE);
    Self { pid, exit, grace, ended: Arc::default() }
  }

  /// Passes on the result of a prompt write. After a broken pipe, a command that is still running after the grace time
  /// is ended here, so a command that only closed its stdin does not run on.
  pub(crate) async fn watch(&self, written: io::Result<()>) -> io::Result<()> {
    let closed = written.as_ref().is_err_and(|error| error.kind() == ErrorKind::BrokenPipe);
    if closed && !self.exits_within_grace().await {
      self.ended.store(true, Ordering::Release);
      kill::kill_process_group(self.pid, Signal::SIGTERM);
      if !self.exits_within_grace().await {
        kill::kill_process_group(self.pid, Signal::SIGKILL);
      }
    }
    written
  }

  /// [`judge`] for a followed run. `stopped` says that the runner stopped the command for another reason.
  pub(crate) fn judge_run(
    &self,
    error: anyhow::Error,
    exit_code: Option<i32>,
    stopped: bool,
  ) -> anyhow::Result<()> {
    let own_exit = exit_code.filter(|_| !stopped && !self.ended.load(Ordering::Acquire));
    Ok(judge(error.downcast::<io::Error>()?, own_exit)?)
  }

  async fn exits_within_grace(&self) -> bool {
    let mut exit = self.exit.clone();
    tokio::time::timeout(self.grace, exit.wait_for(Option::is_some)).await.is_ok()
  }
}

//! The write of a run's first stdin payload from a dedicated thread.
//!
//! The CLI waits 3 s for its prompt on stdin and then runs without one. A write queued on the async runtime waits for
//! a runtime worker, so a stalled runtime can hold it past that wait. This thread writes with `poll` and `write` on the
//! pipe's descriptor and needs no runtime. The spawn starts it, so the payload is on its way before the spawn returns.

use std::io::{self, ErrorKind};
use std::os::fd::RawFd;
use std::thread::Builder;

use tokio::sync::oneshot::{self, Receiver};

use super::pipe_writer::AgentPipeWriter;

/// A write in progress on its thread. `finish` returns the writer when the write kept stdin open, and the write's
/// result.
pub struct PromptWrite {
  done: Receiver<(Option<AgentPipeWriter>, io::Result<()>)>,
}

/// Starts writing `payload` into `stdin` on a new thread. With `keep_open`, the thread hands the writer back in
/// `finish` for later writes; without it, the thread drops the writer after the write, so the child reads end of file.
pub fn start(stdin: AgentPipeWriter, payload: Vec<u8>, keep_open: bool) -> io::Result<PromptWrite> {
  let fd = stdin.raw_fd().ok_or_else(|| io::Error::other("agent stdin is already closed"))?;
  let (sender, done) = oneshot::channel();
  Builder::new().name("stdin-prompt".to_string()).spawn(move || {
    let written = write_all(fd, &payload);
    let outcome = (keep_open.then_some(stdin), written);
    if sender.send(outcome).is_err() {
      tracing::warn!("stdin prompt write finished after its run stopped waiting for it");
    }
  })?;
  Ok(PromptWrite { done })
}

impl PromptWrite {
  /// Waits for the write. A thread that ended without a result reports that as the write's error.
  pub async fn finish(self) -> (Option<AgentPipeWriter>, io::Result<()>) {
    match self.done.await {
      Ok(outcome) => outcome,
      Err(_) => {
        (None, Err(io::Error::other("the stdin prompt write thread ended without a result")))
      }
    }
  }
}

/// Writes all of `payload` to the pipe's write end, waiting with `poll` whenever the pipe is full.
fn write_all(fd: RawFd, mut payload: &[u8]) -> io::Result<()> {
  while !payload.is_empty() {
    let mut pollfd = libc::pollfd { fd, events: libc::POLLOUT, revents: 0 };
    // SAFETY: `pollfd` is one valid entry for the length given to the call.
    if unsafe { libc::poll(&mut pollfd, 1, -1) } < 0 {
      let error = io::Error::last_os_error();
      if error.kind() == ErrorKind::Interrupted {
        continue;
      }
      return Err(error);
    }
    // SAFETY: `fd` is the write end that the thread's writer owns for the whole call, and `payload` is valid for its
    // length.
    let written = unsafe { libc::write(fd, payload.as_ptr().cast(), payload.len()) };
    if written < 0 {
      let error = io::Error::last_os_error();
      match error.kind() {
        ErrorKind::WouldBlock | ErrorKind::Interrupted => continue,
        _ => return Err(error),
      }
    }
    payload = &payload[written as usize..];
  }
  Ok(())
}

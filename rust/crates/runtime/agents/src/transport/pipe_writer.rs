//! The write end of a child's stdin pipe, registered with Tokio's IO driver.
//!
//! The spawn and the stdin prompt write each own one. The module stands alone, so `spawn` and `prompt_write` both
//! import it from here and neither imports the other.

use std::io::{self, ErrorKind};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::pin::Pin;
use std::task::Poll;

use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncWrite, Interest};

/// A nonblocking pipe writer registered with Tokio's IO driver.
pub struct AgentPipeWriter {
  fd: Option<AsyncFd<OwnedFd>>,
}

impl AgentPipeWriter {
  pub(super) fn new(fd: OwnedFd) -> io::Result<Self> {
    // SAFETY: `fd` owns a stable open descriptor for the entire AsyncFd lifetime.
    Ok(Self { fd: Some(unsafe { AsyncFd::register_with_interest(fd, Interest::WRITABLE)? }) })
  }

  /// The pipe's write end, or `None` once the writer is closed. The descriptor stays owned by this writer.
  pub(crate) fn raw_fd(&self) -> Option<RawFd> {
    self.fd.as_ref().map(|fd| fd.get_ref().as_raw_fd())
  }
}

impl AsyncWrite for AgentPipeWriter {
  fn poll_write(
    self: Pin<&mut Self>,
    context: &mut std::task::Context<'_>,
    buffer: &[u8],
  ) -> Poll<io::Result<usize>> {
    let this = self.get_mut();
    if buffer.is_empty() {
      return Poll::Ready(Ok(0));
    }
    loop {
      let Some(fd) = this.fd.as_ref() else {
        return Poll::Ready(Err(io::Error::new(ErrorKind::BrokenPipe, "agent stdin is closed")));
      };
      let mut ready = std::task::ready!(fd.poll_write_ready(context))?;
      match ready.try_io(|fd| {
        // SAFETY: `fd` is the writer's open pipe, and `buffer` is readable for `buffer.len()` bytes.
        let count =
          unsafe { libc::write(fd.get_ref().as_raw_fd(), buffer.as_ptr().cast(), buffer.len()) };
        if count < 0 { Err(io::Error::last_os_error()) } else { Ok(count as usize) }
      }) {
        Ok(Ok(count)) => return Poll::Ready(Ok(count)),
        Ok(Err(error)) if error.kind() == ErrorKind::Interrupted => continue,
        Ok(Err(error)) => return Poll::Ready(Err(error)),
        Err(_) => continue,
      }
    }
  }

  fn poll_flush(
    self: Pin<&mut Self>,
    _context: &mut std::task::Context<'_>,
  ) -> Poll<io::Result<()>> {
    Poll::Ready(Ok(()))
  }

  fn poll_shutdown(
    self: Pin<&mut Self>,
    _context: &mut std::task::Context<'_>,
  ) -> Poll<io::Result<()>> {
    self.get_mut().fd.take();
    Poll::Ready(Ok(()))
  }
}

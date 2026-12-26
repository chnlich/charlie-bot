//! The blocking DevTools socket of the warm renderer: its connect, and the retry of a socket step that a signal
//! interrupted.

use std::io::ErrorKind;
use std::net::TcpStream;
use std::time::{Duration, Instant};

use tungstenite::client;
use tungstenite::handshake::HandshakeError;
use tungstenite::handshake::client::Request;
use tungstenite::protocol::WebSocket;

/// Connects to the browser's DevTools at `address` and completes the websocket handshake of `request` by `deadline`.
/// A signal during the handshake consumes its stream, so each attempt connects again to the same browser.
pub(super) fn connect_devtools(
  address: &str,
  request: &Request,
  deadline: Instant,
  write_timeout: Duration,
) -> tungstenite::Result<WebSocket<TcpStream>> {
  retry_interrupted(deadline, |remaining| {
    let stream = TcpStream::connect(address)?;
    stream.set_read_timeout(Some(remaining))?;
    stream.set_write_timeout(Some(write_timeout))?;
    match client(request.clone(), stream) {
      Ok((socket, _response)) => Ok(socket),
      Err(HandshakeError::Failure(error)) => Err(error),
      // A blocking stream stops a handshake midway only when its read timeout ends.
      Err(HandshakeError::Interrupted(_)) => {
        Err(tungstenite::Error::Io(ErrorKind::TimedOut.into()))
      }
    }
  })
}

/// Runs a socket step again while a signal interrupts it and `deadline` has not passed. A timed socket call fails with
/// EINTR when a signal that a handler took arrives, even under SA_RESTART, so the interrupted step did not fail. Each
/// run gets the time that is left, never zero, which a socket timeout refuses.
pub(super) fn retry_interrupted<T>(
  deadline: Instant,
  mut step: impl FnMut(Duration) -> tungstenite::Result<T>,
) -> tungstenite::Result<T> {
  loop {
    let remaining = deadline.saturating_duration_since(Instant::now());
    match step(remaining.max(Duration::from_millis(1))) {
      Err(tungstenite::Error::Io(io_error))
        if io_error.kind() == ErrorKind::Interrupted && Instant::now() < deadline => {}
      result => return result,
    }
  }
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::io::Read;
  use std::net::TcpListener;
  use std::thread;
  use std::time::Duration;

  use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction};

  use super::super::WarmRenderer;
  use super::super::tests::{cdp_server, chrome_stub};

  /// Signals `thread` once while it sleeps in a socket read, with a handler that only returns, so the read fails with
  /// EINTR as it does when a child's SIGCHLD reaches it.
  fn interrupt_blocked_thread(tid: libc::pid_t, thread: libc::pthread_t) {
    extern "C" fn ignore(_: libc::c_int) {}
    let action = SigAction::new(SigHandler::Handler(ignore), SaFlags::SA_RESTART, SigSet::empty());
    // SAFETY: the handler does nothing, and no other code in this process handles or sends SIGURG.
    unsafe { sigaction(Signal::SIGURG, &action) }.expect("the SIGURG handler installs");
    let stat_path = format!("/proc/self/task/{tid}/stat");
    while !fs::read_to_string(&stat_path).expect("the launching thread has a stat").contains(") S ")
    {
      thread::sleep(Duration::from_millis(1));
    }
    // SAFETY: the launching thread waits for this handshake's reply, so it is alive.
    assert_eq!(unsafe { libc::pthread_kill(thread, libc::SIGURG) }, 0);
  }

  #[test]
  #[ignore = "integration"]
  fn an_interrupted_handshake_does_not_fail_the_launch() {
    let directory = tempfile::tempdir().expect("a temporary directory exists");
    let listener = TcpListener::bind("127.0.0.1:0").expect("the DevTools port binds");
    let port = listener.local_addr().expect("the DevTools address is available").port();
    let launches = directory.path().join("launches.txt");
    let chrome = chrome_stub(directory.path(), port, &launches);
    // SAFETY: both calls only name the calling thread.
    let (tid, launcher) = unsafe { (libc::gettid(), libc::pthread_self()) };
    let server = thread::spawn(move || {
      let (mut first, _) = listener.accept().expect("the renderer connects");
      let mut request = Vec::new();
      let mut chunk = [0; 1024];
      while !request.ends_with(b"\r\n\r\n") {
        let read = first.read(&mut chunk).expect("the handshake request reads");
        assert!(read > 0, "the handshake request is complete");
        request.extend_from_slice(&chunk[..read]);
      }
      // The request is sent and no reply comes, so the launching thread can only sleep in the reply's read.
      interrupt_blocked_thread(tid, launcher);
      assert_eq!(first.read(&mut chunk).expect("the interrupted connection closes"), 0);
      cdp_server(listener, 1, "800").join().expect("the second connection is served");
    });
    let mut renderer = WarmRenderer::new(chrome);
    assert_eq!(renderer.render_marker("file:///synthetic/page.html").unwrap(), "800");
    renderer.close().unwrap();
    server.join().unwrap();
    assert_eq!(fs::read_to_string(launches).unwrap().lines().count(), 1);
  }
}

//! The end of the listener at a stop, so that a connection which reached it is answered and not reset.
//!
//! Closing a listener resets the connections in its accept queue, and axum's graceful shutdown drops an accepted
//! connection whose first request it has not read. So [`DrainingListener`] holds the graceful shutdown back after the
//! stop request. It first steers new connections to the other socket on the port (a switch's holder), and then accepts
//! until the handshakes under way had their time, no queued connection is left and each new connection has sent its
//! first bytes. A quiet port passes that within milliseconds.
//!
//! The steering is a SO_REUSEPORT program that names the socket at index 1. The kernel numbers the sockets of a port in
//! the order they started to listen, so the server is at 0 and a holder beside it at 1. With no second socket the index
//! is out of range, and the kernel goes on to pick the server's own. Kernel 7.0 refuses a socket filter on a TCP
//! socket without privilege, so dropping the SYNs is no option.

use std::io::{self, IoSlice};
use std::net::SocketAddr;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::serve::Listener;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot::{self, Receiver, Sender};
use tokio::time::{Instant, sleep, timeout};

/// How long after its accept a connection that sent nothing still holds the shutdown back. An older silent connection
/// is closed at once, as an idle one is.
const FIRST_BYTES_WAIT: Duration = Duration::from_millis(100);
/// How long the drain lasts at least, for a handshake whose SYN reached this socket before the steering. A peer on
/// this host ends one at once. A peer with a longer round trip can still be reset: the kernel does not say how many
/// handshakes are under way short of a read of its whole socket table, which takes hundreds of milliseconds on a busy
/// host.
const HANDSHAKE_WAIT: Duration = Duration::from_millis(5);
/// The longest the drain lasts. With no second socket, new connections keep reaching this one until it closes.
const DRAIN_BOUND: Duration = Duration::from_millis(200);
/// How often the drain looks again.
const TICK: Duration = Duration::from_millis(2);

/// A listener that serves until its stop request, then drains as the module states.
pub struct DrainingListener {
  listener: TcpListener,
  stop: Receiver<()>,
  drained: Option<Sender<()>>,
  stopping_since: Option<Instant>,
  /// The connections that sent nothing yet, with their accept time.
  silent: Vec<(Instant, Arc<AtomicBool>)>,
}

impl DrainingListener {
  /// The listener, and the graceful shutdown signal that resolves once the drain after `stop` is done. A dropped
  /// sender of `stop` also stops it.
  pub fn new(
    listener: TcpListener,
    stop: Receiver<()>,
  ) -> (Self, impl Future<Output = ()> + Send + 'static) {
    let (drained, done) = oneshot::channel::<()>();
    let this =
      Self { listener, stop, drained: Some(drained), stopping_since: None, silent: Vec::new() };
    (this, async move {
      let _ = done.await;
    })
  }

  fn track(&mut self, stream: TcpStream) -> Connection {
    let heard = Arc::new(AtomicBool::new(false));
    self.silent.retain(|(accepted, heard)| {
      !heard.load(Ordering::Acquire) && accepted.elapsed() < FIRST_BYTES_WAIT
    });
    self.silent.push((Instant::now(), Arc::clone(&heard)));
    Connection { stream, heard }
  }

  fn awaits_first_bytes(&self) -> bool {
    self.silent.iter().any(|(accepted, heard)| {
      !heard.load(Ordering::Acquire) && accepted.elapsed() < FIRST_BYTES_WAIT
    })
  }
}

impl Listener for DrainingListener {
  type Io = Connection;
  type Addr = SocketAddr;

  async fn accept(&mut self) -> (Connection, SocketAddr) {
    if self.stopping_since.is_none() {
      tokio::select! {
        (stream, peer) = Listener::accept(&mut self.listener) => return (self.track(stream), peer),
        _ = &mut self.stop => {
          if let Err(error) = steer_new_connections_away(self.listener.as_fd()) {
            tracing::error!(error = %error, "listener_steering_failed");
          }
          self.stopping_since = Some(Instant::now());
        }
      }
    }
    let since = self.stopping_since.expect("the stop request was seen");
    while since.elapsed() < DRAIN_BOUND {
      // Read before the queue: a handshake that ends in between is then in the queue.
      let handshakes = since.elapsed() < HANDSHAKE_WAIT;
      if queued(self.listener.as_fd()) {
        // A peer may abort a queued connection, so the wait is bounded.
        if let Ok((stream, peer)) = timeout(TICK, Listener::accept(&mut self.listener)).await {
          return (self.track(stream), peer);
        }
      } else if !handshakes && !self.awaits_first_bytes() {
        break;
      } else {
        sleep(TICK).await;
      }
    }
    if let Some(drained) = self.drained.take() {
      // The receiver is gone only when the server ends anyway.
      let _ = drained.send(());
    }
    std::future::pending().await
  }

  fn local_addr(&self) -> io::Result<SocketAddr> {
    self.listener.local_addr()
  }
}

/// Attaches the SO_REUSEPORT program that gives each new connection of the port to the socket at index 1. It needs no
/// privilege. A socket that does not share its port has no other socket to steer to.
fn steer_new_connections_away(listener: BorrowedFd<'_>) -> io::Result<()> {
  // One classic BPF instruction: return 1.
  let mut program =
    [libc::sock_filter { code: (libc::BPF_RET | libc::BPF_K) as u16, jt: 0, jf: 0, k: 1 }];
  let filter = libc::sock_fprog { len: 1, filter: program.as_mut_ptr() };
  match set_socket_option(listener, libc::SO_ATTACH_REUSEPORT_CBPF, &filter) {
    Err(error) if error.raw_os_error() == Some(libc::EINVAL) => Ok(()),
    result => result,
  }
}

/// Removes the program a stopped server left on the port of a socket that outlived it, so the port's connections reach
/// this socket again. The kernel answers ENOENT for a port with no program and EINVAL for a socket that shares none.
pub fn accept_new_connections(listener: BorrowedFd<'_>) -> io::Result<()> {
  match set_socket_option(listener, libc::SO_DETACH_REUSEPORT_BPF, &0_i32) {
    Err(error) if matches!(error.raw_os_error(), Some(libc::ENOENT | libc::EINVAL)) => Ok(()),
    result => result,
  }
}

fn set_socket_option<T>(socket: BorrowedFd<'_>, option: i32, value: &T) -> io::Result<()> {
  // SAFETY: `value` is a live value of the size passed, and the kernel copies what it points to during the call.
  let status = unsafe {
    libc::setsockopt(
      socket.as_raw_fd(),
      libc::SOL_SOCKET,
      option,
      std::ptr::from_ref(value).cast(),
      size_of::<T>() as libc::socklen_t,
    )
  };
  if status == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// Whether the accept queue holds a connection.
fn queued(listener: BorrowedFd<'_>) -> bool {
  let mut fds = [PollFd::new(listener, PollFlags::POLLIN)];
  poll(&mut fds, PollTimeout::ZERO).is_ok_and(|ready| ready > 0)
}

/// An accepted connection that notes when its peer first sends bytes or ends.
pub struct Connection {
  stream: TcpStream,
  heard: Arc<AtomicBool>,
}

impl Connection {
  pub fn local_addr(&self) -> io::Result<SocketAddr> {
    self.stream.local_addr()
  }
}

impl Drop for Connection {
  fn drop(&mut self) {
    self.heard.store(true, Ordering::Release);
  }
}

impl AsyncRead for Connection {
  fn poll_read(
    mut self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    buffer: &mut ReadBuf<'_>,
  ) -> Poll<io::Result<()>> {
    let read = Pin::new(&mut self.stream).poll_read(cx, buffer);
    if read.is_ready() {
      self.heard.store(true, Ordering::Release);
    }
    read
  }
}

impl AsyncWrite for Connection {
  fn poll_write(
    mut self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    buffer: &[u8],
  ) -> Poll<io::Result<usize>> {
    Pin::new(&mut self.stream).poll_write(cx, buffer)
  }

  fn poll_write_vectored(
    mut self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    buffers: &[IoSlice<'_>],
  ) -> Poll<io::Result<usize>> {
    Pin::new(&mut self.stream).poll_write_vectored(cx, buffers)
  }

  fn is_write_vectored(&self) -> bool {
    self.stream.is_write_vectored()
  }

  fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    Pin::new(&mut self.stream).poll_flush(cx)
  }

  fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    Pin::new(&mut self.stream).poll_shutdown(cx)
  }
}

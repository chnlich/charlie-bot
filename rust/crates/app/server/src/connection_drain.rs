//! The end of the listener at a stop, so that a connection which reached it is answered and not reset.
//!
//! Closing a listener resets the connections in its accept queue, and axum's graceful shutdown drops an accepted
//! connection whose first request it has not read. So [`DrainingListener`] holds the graceful shutdown back after the
//! stop request. It first steers new connections to the other socket on the port (a switch's holder), and then accepts
//! until the handshakes under way had their time, no queued connection is left and the first bytes of each new connection
//! are read. A quiet port passes that within milliseconds.
//!
//! The steering is a SO_REUSEPORT program that names the socket at index 1. The kernel numbers the sockets of a port in
//! the order they started to listen, so the server is at 0 and a holder beside it at 1. With no second socket the index
//! is out of range, and the kernel goes on to pick the server's own. Kernel 7.0 refuses a socket filter on a TCP
//! socket without privilege, so dropping the SYNs is no option.

use std::io::{self, IoSlice};
use std::net::SocketAddr;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, RawFd};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::serve::Listener;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot::{self, Receiver, Sender};
use tokio::time::{Instant, sleep, timeout};

/// How long after its accept a connection that sent nothing still holds the shutdown back. An older silent connection
/// is closed at once, as an idle one is. Bytes that arrived and that the server has not read yet are not silence.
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
  /// The connections whose first bytes are not read yet, with their accept time.
  unread: Vec<(Instant, Unread)>,
}

/// The socket of a connection until its first read or its drop, and `None` after. The socket is open while the lock
/// holds a value.
type Unread = Arc<Mutex<Option<RawFd>>>;

fn lock(unread: &Unread) -> MutexGuard<'_, Option<RawFd>> {
  unread.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether a connection accepted at `accepted` holds the shutdown back: it is new, or bytes wait in its socket, which a
/// server that stalled can find on a connection of any age.
fn holds_drain(accepted: Instant, unread: &Unread) -> bool {
  lock(unread).is_some_and(|socket| {
    // SAFETY: the connection clears the value under this lock before it closes the socket.
    accepted.elapsed() < FIRST_BYTES_WAIT || readable(unsafe { BorrowedFd::borrow_raw(socket) })
  })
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
      Self { listener, stop, drained: Some(drained), stopping_since: None, unread: Vec::new() };
    (this, async move {
      let _ = done.await;
    })
  }

  fn track(&mut self, stream: TcpStream) -> Connection {
    let unread: Unread = Arc::new(Mutex::new(Some(stream.as_raw_fd())));
    self.unread.retain(|(accepted, unread)| holds_drain(*accepted, unread));
    self.unread.push((Instant::now(), Arc::clone(&unread)));
    Connection { stream, unread: Some(unread) }
  }

  fn awaits_first_bytes(&self) -> bool {
    self.unread.iter().any(|(accepted, unread)| holds_drain(*accepted, unread))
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
      if readable(self.listener.as_fd()) {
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

/// Whether a read of `socket` would not wait: a listener holds a queued connection, or a connection holds bytes or
/// its end.
fn readable(socket: BorrowedFd<'_>) -> bool {
  let mut fds = [PollFd::new(socket, PollFlags::POLLIN)];
  poll(&mut fds, PollTimeout::ZERO).is_ok_and(|ready| ready > 0)
}

/// An accepted connection that notes when its peer's first bytes or end are read.
pub struct Connection {
  stream: TcpStream,
  /// Taken at the first read.
  unread: Option<Unread>,
}

impl Connection {
  pub fn local_addr(&self) -> io::Result<SocketAddr> {
    self.stream.local_addr()
  }

  fn mark_read(&mut self) {
    if let Some(unread) = self.unread.take() {
      *lock(&unread) = None;
    }
  }
}

impl Drop for Connection {
  fn drop(&mut self) {
    self.mark_read();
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
      self.mark_read();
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

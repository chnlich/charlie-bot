//! The end of the listener at a stop, so that a connection which reached it is answered and not reset.
//!
//! Closing a listener resets the connections in its accept queue, and axum's graceful shutdown drops an accepted
//! connection whose first request it has not read. So [`DrainingListener`] holds the graceful shutdown back after the
//! stop request. It first steers new connections to the other socket on the port (a switch's holder), and then accepts
//! until the handshakes under way had their time, no queued connection is left and the first bytes of each new connection
//! are read. A quiet port passes that within milliseconds.
//!
//! The connections that had reached this socket by then are a finite set: the accepted ones with their first bytes
//! unread and the ones in the queue. The drain lasts for them up to [`REACHED_BOUND`], and for later ones, which keep
//! coming on a port with no second socket, up to [`LATER_BOUND`].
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
use nix::sys::socket::{MsgFlags, SockFlag, accept4, recv};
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
/// The longest the drain lasts for the connections that reached this socket before the stop. A busy host takes longer
/// than [`LATER_BOUND`] to read them. This stays inside the server's `STOP_BUDGET`, which leaves the requests and the
/// services their time, and so well inside the 60 s stop budget of `scripts/switch-server.sh`.
const REACHED_BOUND: Duration = Duration::from_secs(5);
/// The longest the drain lasts for later connections. With no second socket, they keep reaching this one until it
/// closes.
const LATER_BOUND: Duration = Duration::from_millis(200);
/// How often the drain looks again.
const TICK: Duration = Duration::from_millis(2);

/// A listener that serves until its stop request, then drains as the module states.
pub struct DrainingListener {
  listener: TcpListener,
  stop: Receiver<()>,
  drained: Option<Sender<()>>,
  stopping_since: Option<Instant>,
  /// How many queued connections had reached the socket by the stop and are not accepted yet. `None` until the
  /// handshakes under way had their time.
  reached_queued: Option<u32>,
  /// The connections whose first bytes are not read yet.
  pending: Vec<Pending>,
}

struct Pending {
  accepted: Instant,
  unread: Unread,
  /// Whether the connection had reached the socket by the stop.
  reached: bool,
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
    let this = Self {
      listener,
      stop,
      drained: Some(drained),
      stopping_since: None,
      reached_queued: None,
      pending: Vec::new(),
    };
    (this, async move {
      let _ = done.await;
    })
  }

  fn track(&mut self, stream: TcpStream) -> Connection {
    let unread: Unread = Arc::new(Mutex::new(Some(stream.as_raw_fd())));
    let reached = self.stopping_since.is_some() && self.reached_queued != Some(0);
    self.reached_queued = self.reached_queued.map(|left| left.saturating_sub(1));
    self.pending.retain(|one| holds_drain(one.accepted, &one.unread));
    self.pending.push(Pending { accepted: Instant::now(), unread: Arc::clone(&unread), reached });
    Connection { stream, unread: Some(unread) }
  }

  fn awaits_first_bytes(&self) -> bool {
    self.pending.iter().any(|one| holds_drain(one.accepted, &one.unread))
  }

  /// Whether a connection that had reached the socket by the stop still waits for its accept or its first read.
  fn owes_reached(&self) -> bool {
    self.reached_queued != Some(0)
      || self.pending.iter().any(|one| one.reached && holds_drain(one.accepted, &one.unread))
  }

  /// Counts only sockets with data. A silent handshake and a readable EOF carry no request.
  fn warn_of_lost_requests(&self) {
    let unread = self.pending.iter().filter(|one| lock(&one.unread).is_some_and(has_bytes)).count();
    let left = unread + queued_with_bytes(self.listener.as_fd());
    if left > 0 {
      tracing::warn!(left, "listener_drain_cut");
    }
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
          self.pending.iter_mut().for_each(|one| one.reached = true);
        }
      }
    }
    let since = self.stopping_since.expect("the stop request was seen");
    loop {
      let elapsed = since.elapsed();
      // Read before the queue: a handshake that ends in between is then in the queue.
      let handshakes = elapsed < HANDSHAKE_WAIT;
      if !handshakes && self.reached_queued.is_none() {
        self.reached_queued = Some(queued(self.listener.as_fd()));
      }
      if elapsed >= REACHED_BOUND || (elapsed >= LATER_BOUND && !self.owes_reached()) {
        self.warn_of_lost_requests();
        break;
      }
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

/// The connections in the accept queue of `listener`.
fn queued(listener: BorrowedFd<'_>) -> u32 {
  // SAFETY: `tcp_info` holds integers only, so zero is a value of it.
  let mut info: libc::tcp_info = unsafe { std::mem::zeroed() };
  let mut length = size_of::<libc::tcp_info>() as libc::socklen_t;
  // SAFETY: the kernel writes at most `length` bytes into `info`.
  let status = unsafe {
    libc::getsockopt(
      listener.as_raw_fd(),
      libc::IPPROTO_TCP,
      libc::TCP_INFO,
      (&raw mut info).cast(),
      &mut length,
    )
  };
  assert_eq!(status, 0, "TCP_INFO of a listener: {}", io::Error::last_os_error());
  // A listening socket reports the length of its accept queue here.
  info.tcpi_unacked
}

fn has_bytes(socket: RawFd) -> bool {
  matches!(recv(socket, &mut [0], MsgFlags::MSG_PEEK | MsgFlags::MSG_DONTWAIT), Ok(1))
}

/// At the deadline these sockets would be reset on close. Inspect at most the queue snapshot
/// so new arrivals cannot extend the stop. The listener is nonblocking.
fn queued_with_bytes(listener: BorrowedFd<'_>) -> usize {
  let mut count = 0;
  for _ in 0..queued(listener) {
    let Ok(socket) = accept4(listener.as_raw_fd(), SockFlag::SOCK_CLOEXEC) else {
      break;
    };
    count += usize::from(has_bytes(socket));
    let _ = nix::unistd::close(socket);
  }
  count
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

#[cfg(test)]
mod tests {
  use std::io::Write;
  use std::net::{TcpListener, TcpStream};
  use std::os::fd::AsFd;

  #[test]
  fn only_queued_connections_with_bytes_count_as_lost_requests() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let connect = || TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let _silent = connect();
    drop(connect());
    let mut request = connect();
    request.write_all(b"GET / HTTP/1.0\r\n\r\n").unwrap();
    assert_eq!(super::queued_with_bytes(listener.as_fd()), 1);
  }
}

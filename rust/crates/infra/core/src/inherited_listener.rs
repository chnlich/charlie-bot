//! A listening TCP socket that one process makes and another serves.
//!
//! The server reads the switch [`USE_INHERITED_LISTENER_ENV`] at startup and serves the socket on its stdin. The
//! release trial's helper, the code-server opener and the switch's listener holder set the switch when they start a
//! process with a socket they bound. The name lives here, so the reader and each setter spell one name.
//!
//! Sockets that share a configured address set SO_REUSEPORT, so a second socket can listen on it while the first
//! still serves. A descriptor crosses a Unix socket with SCM_RIGHTS.

use std::io::{self, ErrorKind, IoSlice, IoSliceMut};
use std::net::{IpAddr, SocketAddr, TcpListener, ToSocketAddrs};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;

use nix::sys::socket::{
  AddressFamily, Backlog, ControlMessage, ControlMessageOwned, MsgFlags, SockFlag, SockType,
  SockaddrIn, SockaddrIn6, bind, listen, recvmsg, sendmsg, setsockopt, socket,
  sockopt::{ReuseAddr, ReusePort},
};

/// The environment variable that makes the process serve the listening socket on its stdin. Its value `1` turns the
/// switch on, and an unset variable or `0` leaves it off. Any other value stops the server at start.
pub const USE_INHERITED_LISTENER_ENV: &str = "USE_INHERITED_LISTENER";

/// The one-byte payload that SCM_RIGHTS needs beside the descriptor.
const HANDOFF_BYTE: [u8; 1] = *b"L";

/// The address `server.host` and `port` name: an IPv6 socket when the host holds a `:`, IPv4 otherwise.
pub fn configured_address(host: &str, port: u16) -> Result<SocketAddr, String> {
  if host.contains(':') {
    let ip: IpAddr = host
      .parse()
      .map_err(|error| format!("server.host {host:?} is not an IPv6 address: {error}"))?;
    Ok(SocketAddr::new(ip, port))
  } else {
    (host, port)
      .to_socket_addrs()
      .map_err(|error| format!("resolving server.host {host:?} failed: {error}"))?
      .find(SocketAddr::is_ipv4)
      .ok_or_else(|| format!("server.host {host:?} has no IPv4 address"))
  }
}

/// Fails when a socket already listens on `address`, which SO_REUSEPORT would otherwise let a second server join
/// and take half of its connections. It binds without listening, so it never receives a connection itself.
pub fn ensure_unclaimed(address: SocketAddr) -> io::Result<()> {
  bound_socket(address, false).map(drop)
}

/// A listening socket on `address` that shares it with every other SO_REUSEPORT socket of this user.
pub fn listen_shared(address: SocketAddr, backlog: i32) -> io::Result<TcpListener> {
  let fd = bound_socket(address, true)?;
  listen(&fd, Backlog::new(backlog)?)?;
  Ok(TcpListener::from(fd))
}

fn bound_socket(address: SocketAddr, share: bool) -> io::Result<OwnedFd> {
  let family = if address.is_ipv4() { AddressFamily::Inet } else { AddressFamily::Inet6 };
  let fd = socket(family, SockType::Stream, SockFlag::SOCK_CLOEXEC, None)?;
  setsockopt(&fd, ReuseAddr, &true)?;
  if share {
    setsockopt(&fd, ReusePort, &true)?;
  }
  match address {
    SocketAddr::V4(v4) => bind(fd.as_raw_fd(), &SockaddrIn::from(v4))?,
    SocketAddr::V6(v6) => bind(fd.as_raw_fd(), &SockaddrIn6::from(v6))?,
  }
  Ok(fd)
}

/// Sends `descriptor` to the peer of `stream`.
pub fn send_descriptor(stream: &UnixStream, descriptor: BorrowedFd<'_>) -> io::Result<()> {
  let descriptors = [descriptor.as_raw_fd()];
  let sent = sendmsg::<()>(
    stream.as_raw_fd(),
    &[IoSlice::new(&HANDOFF_BYTE)],
    &[ControlMessage::ScmRights(&descriptors)],
    MsgFlags::empty(),
    None,
  )?;
  if sent != HANDOFF_BYTE.len() {
    return Err(io::Error::new(ErrorKind::WriteZero, "descriptor handoff payload was incomplete"));
  }
  Ok(())
}

/// Receives the descriptor that [`send_descriptor`] sent, marked close-on-exec.
pub fn receive_descriptor(stream: &UnixStream) -> io::Result<OwnedFd> {
  let mut payload = [0_u8; 1];
  let mut vector = [IoSliceMut::new(&mut payload)];
  let mut control = nix::cmsg_space!([RawFd; 1]);
  let message =
    recvmsg::<()>(stream.as_raw_fd(), &mut vector, Some(&mut control), MsgFlags::MSG_CMSG_CLOEXEC)?;
  let descriptor = message.cmsgs()?.find_map(|control| match control {
    ControlMessageOwned::ScmRights(descriptors) => descriptors.first().copied(),
    _ => None,
  });
  let received = message.bytes;
  match descriptor {
    // SAFETY: SCM_RIGHTS installed this descriptor in this process and ownership transfers to OwnedFd.
    Some(raw) if received == 1 && payload == HANDOFF_BYTE => {
      Ok(unsafe { OwnedFd::from_raw_fd(raw) })
    }
    _ => Err(io::Error::new(ErrorKind::InvalidData, "no descriptor arrived")),
  }
}

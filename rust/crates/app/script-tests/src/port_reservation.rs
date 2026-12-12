//! The loopback port of a switch test, reserved for the whole test.
//!
//! A port that no socket holds is free for any process to bind. The switch moves between two fake servers on one port,
//! and the port is free in the gap between the old server's stop and the new server's bind. Every test of a run binds
//! its port from the same ephemeral pool, so another test can take the port in that gap: the new server then fails to
//! bind, and the switch back finds a listener it does not know. The reservation closes the gap. It is a bound socket
//! that never listens, and only sockets that set SO_REUSEPORT may share the port with it. The test's listening socket
//! and the fake servers set it, so a process that binds without it is refused for the whole test. A reservation that
//! never listens is absent from `ss -l`, so it never counts as a server.

use std::io;
use std::mem::{size_of, zeroed};
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

/// The backlog a listening socket asks for, as std's `TcpListener::bind` does.
const LISTEN_BACKLOG: libc::c_int = 128;

/// Reserves a loopback port: the socket that holds it, and a listening socket on the same port.
pub fn reserve_port() -> io::Result<(OwnedFd, TcpListener)> {
  let reservation = reuseport_socket()?;
  bind_loopback(&reservation, 0)?;
  let port = local_port(&reservation)?;
  let listener = listen_on(port)?;
  Ok((reservation, listener))
}

/// A listening socket on the reserved `port`, for a fake server to take over the switch's port.
pub fn listen_on(port: u16) -> io::Result<TcpListener> {
  let fd = reuseport_socket()?;
  set_int(&fd, libc::SOL_SOCKET, libc::SO_REUSEADDR, 1)?;
  bind_loopback(&fd, port)?;
  // SAFETY: listen takes no pointer and the descriptor is an open socket this function owns.
  if unsafe { libc::listen(fd.as_raw_fd(), LISTEN_BACKLOG) } == -1 {
    return Err(io::Error::last_os_error());
  }
  Ok(TcpListener::from(fd))
}

/// A stream socket that sets SO_REUSEPORT, and no SO_REUSEADDR: the reservation must refuse a plain bind.
fn reuseport_socket() -> io::Result<OwnedFd> {
  // SAFETY: socket takes no pointer; the returned descriptor is owned by the OwnedFd it is wrapped in.
  let raw = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
  if raw == -1 {
    return Err(io::Error::last_os_error());
  }
  // SAFETY: raw is a fresh descriptor that no other owner holds.
  let fd = unsafe { OwnedFd::from_raw_fd(raw) };
  set_int(&fd, libc::SOL_SOCKET, libc::SO_REUSEPORT, 1)?;
  Ok(fd)
}

fn set_int(
  fd: &OwnedFd,
  level: libc::c_int,
  name: libc::c_int,
  value: libc::c_int,
) -> io::Result<()> {
  // SAFETY: the option value is a live c_int of the length given, and fd is an open socket.
  let status = unsafe {
    libc::setsockopt(
      fd.as_raw_fd(),
      level,
      name,
      (&value as *const libc::c_int).cast(),
      size_of::<libc::c_int>() as libc::socklen_t,
    )
  };
  if status == -1 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

fn bind_loopback(fd: &OwnedFd, port: u16) -> io::Result<()> {
  let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
  // SAFETY: sockaddr_in is plain old data, so all-zero is a valid value before the fields are set.
  let mut raw: libc::sockaddr_in = unsafe { zeroed() };
  raw.sin_family = libc::AF_INET as libc::sa_family_t;
  raw.sin_port = address.port().to_be();
  raw.sin_addr = libc::in_addr { s_addr: u32::from(*address.ip()).to_be() };
  // SAFETY: the pointer and length describe the sockaddr_in that lives for the call.
  let status = unsafe {
    libc::bind(
      fd.as_raw_fd(),
      (&raw as *const libc::sockaddr_in).cast(),
      size_of::<libc::sockaddr_in>() as libc::socklen_t,
    )
  };
  if status == -1 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

fn local_port(fd: &OwnedFd) -> io::Result<u16> {
  // SAFETY: a zeroed sockaddr_in and its length are valid out-parameters for getsockname.
  let mut raw: libc::sockaddr_in = unsafe { zeroed() };
  let mut length = size_of::<libc::sockaddr_in>() as libc::socklen_t;
  // SAFETY: the out-pointer and length describe the sockaddr_in above, and fd is an open socket.
  let status = unsafe {
    libc::getsockname(fd.as_raw_fd(), (&mut raw as *mut libc::sockaddr_in).cast(), &mut length)
  };
  if status == -1 {
    return Err(io::Error::last_os_error());
  }
  Ok(u16::from_be(raw.sin_port))
}

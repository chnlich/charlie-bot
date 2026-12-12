//! Pass a listener across a Unix socket when a test launcher starts the server outside its process tree.

use std::io::{self, ErrorKind};
use std::mem::{size_of, zeroed};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::ptr;

/// Sends one descriptor with a one-byte payload, as required for SCM_RIGHTS.
pub fn send(stream: &UnixStream, descriptor: BorrowedFd<'_>) -> io::Result<()> {
  let mut payload = *b"L";
  let mut vector = libc::iovec { iov_base: payload.as_mut_ptr().cast(), iov_len: payload.len() };
  let mut control = control_buffer();
  // SAFETY: The message points to live payload and control buffers for the duration of sendmsg.
  let mut message: libc::msghdr = unsafe { zeroed() };
  message.msg_iov = &mut vector;
  message.msg_iovlen = 1;
  message.msg_control = control.as_mut_ptr().cast();
  message.msg_controllen = control.len() * size_of::<usize>();
  // SAFETY: The aligned control buffer has room for one cmsghdr and one RawFd.
  unsafe {
    let header = libc::CMSG_FIRSTHDR(&message);
    (*header).cmsg_level = libc::SOL_SOCKET;
    (*header).cmsg_type = libc::SCM_RIGHTS;
    (*header).cmsg_len = libc::CMSG_LEN(size_of::<libc::c_int>() as _) as usize;
    ptr::copy_nonoverlapping(
      (&descriptor.as_raw_fd() as *const libc::c_int).cast::<u8>(),
      libc::CMSG_DATA(header),
      size_of::<libc::c_int>(),
    );
    let sent = libc::sendmsg(stream.as_raw_fd(), &message, 0);
    if sent == -1 {
      return Err(io::Error::last_os_error());
    }
    if sent != payload.len() as isize {
      return Err(io::Error::new(
        ErrorKind::WriteZero,
        "descriptor handoff payload was incomplete",
      ));
    }
  }
  Ok(())
}

/// Receives the descriptor sent by [`send`].
pub fn receive(stream: &UnixStream) -> io::Result<OwnedFd> {
  let mut payload = [0_u8; 1];
  let mut vector = libc::iovec { iov_base: payload.as_mut_ptr().cast(), iov_len: payload.len() };
  let mut control = control_buffer();
  // SAFETY: The message points to live payload and control buffers for the duration of recvmsg.
  let mut message: libc::msghdr = unsafe { zeroed() };
  message.msg_iov = &mut vector;
  message.msg_iovlen = 1;
  message.msg_control = control.as_mut_ptr().cast();
  message.msg_controllen = control.len() * size_of::<usize>();
  // SAFETY: The message buffers remain live for the call; MSG_CMSG_CLOEXEC marks the received descriptor close-on-exec.
  let received = unsafe { libc::recvmsg(stream.as_raw_fd(), &mut message, libc::MSG_CMSG_CLOEXEC) };
  if received == -1 {
    return Err(io::Error::last_os_error());
  }
  if received != payload.len() as isize || payload != *b"L" {
    return Err(io::Error::new(ErrorKind::InvalidData, "descriptor handoff payload was invalid"));
  }
  if message.msg_flags & libc::MSG_CTRUNC != 0 {
    return Err(io::Error::new(
      ErrorKind::InvalidData,
      "descriptor handoff control message was truncated",
    ));
  }
  // SAFETY: recvmsg filled the aligned control buffer with the single SCM_RIGHTS header sent by `send`.
  let header = unsafe { libc::CMSG_FIRSTHDR(&message) };
  // SAFETY: The reads follow the null check, so header points at a cmsghdr in the live control buffer.
  if header.is_null()
    || unsafe { (*header).cmsg_level != libc::SOL_SOCKET }
    || unsafe { (*header).cmsg_type != libc::SCM_RIGHTS }
    || unsafe { (*header).cmsg_len < libc::CMSG_LEN(size_of::<libc::c_int>() as _) as usize }
  {
    return Err(io::Error::new(
      ErrorKind::InvalidData,
      "descriptor handoff control message was invalid",
    ));
  }
  // SAFETY: The validated SCM_RIGHTS header contains one installed file descriptor.
  let raw_fd = unsafe { ptr::read_unaligned(libc::CMSG_DATA(header).cast::<libc::c_int>()) };
  // SAFETY: SCM_RIGHTS installed `raw_fd` in this process and ownership transfers to OwnedFd.
  Ok(unsafe { OwnedFd::from_raw_fd(raw_fd) })
}

fn control_buffer() -> Vec<usize> {
  // SAFETY: CMSG_SPACE computes a size from its argument and reads no memory.
  let bytes = unsafe { libc::CMSG_SPACE(size_of::<libc::c_int>() as _) } as usize;
  vec![0; bytes.div_ceil(size_of::<usize>())]
}

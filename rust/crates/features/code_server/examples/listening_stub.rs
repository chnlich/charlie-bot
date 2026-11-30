//! The listening stub that the code-server tests start as the configured executable. It listens on the socket handed
//! over on stdin, and exits once its parent process changes, so it outlives no test run.

use std::io;
use std::net::TcpListener;
use std::os::fd::{AsFd, AsRawFd};
use std::thread;
use std::time::Duration;

fn main() -> io::Result<()> {
  let parent = nix::unistd::getppid();
  let stdin = io::stdin();
  let owned = stdin.as_fd().try_clone_to_owned()?;
  // SAFETY: stdin names the bound IPv4 socket the code-server test hands over.
  if unsafe { libc::listen(owned.as_raw_fd(), libc::SOMAXCONN) } == -1 {
    return Err(io::Error::last_os_error());
  }
  let _listener = TcpListener::from(owned);
  while nix::unistd::getppid() == parent {
    thread::sleep(Duration::from_millis(50));
  }
  Ok(())
}

//! The listener the server serves: the configured address, or a listener its caller hands over on stdin.
//!
//! With `USE_INHERITED_LISTENER=1`, stdin is a bound, listening TCP socket that the caller made before it started the
//! server. The server serves that socket and binds nothing, so a port the caller picked stays held from the pick until
//! the server serves it, and no other process can take it in between. Its IP must match the configured host; its port
//! must match a nonzero configured port. Port 0 lets the caller report the port from the listener it handed over. The
//! server marks stdin close-on-exec, so no process it starts inherits the socket. The switch is 0 when unset, and then
//! the server binds the configured address.

use std::env::{self, VarError};
use std::fs::File;
use std::net::{SocketAddr, TcpListener as StdTcpListener};
use std::os::fd::AsFd;

use charliebot_core::inherited_listener::{
  USE_INHERITED_LISTENER_ENV, configured_address, ensure_unclaimed, listen_shared,
};
use nix::fcntl::{FcntlArg, FdFlag, fcntl};
use nix::unistd::dup2_stdin;
use tokio::net::TcpListener;

use crate::connection_drain::accept_new_connections;

/// The pending connections the kernel queues for this server.
const LISTEN_BACKLOG: i32 = 1024;

/// Reads the listener switch before startup can spawn a child, marking a handed socket close-on-exec.
pub fn prepare() -> Result<bool, String> {
  let switch = env::var(USE_INHERITED_LISTENER_ENV);
  match switch.as_deref() {
    Ok("1") => {
      cloexec_stdin()?;
      Ok(true)
    }
    Ok("0") | Err(VarError::NotPresent) => Ok(false),
    _ => Err(format!("{USE_INHERITED_LISTENER_ENV} must be 0 or 1, got {switch:?}")),
  }
}

fn cloexec_stdin() -> Result<(), String> {
  fcntl(std::io::stdin().as_fd(), FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))
    .map(drop)
    .map_err(|error| format!("stdin cannot be marked close-on-exec: {error}"))
}

/// The listener the server serves at `host` and `port`, or the one handed over on stdin when requested.
pub async fn listen(
  host: &str,
  port: u16,
  use_inherited_listener: bool,
) -> Result<TcpListener, String> {
  let address = configured_address(host, port)?;
  if use_inherited_listener { inherited(address) } else { bind(address) }
}

/// The configured address, shared by SO_REUSEPORT so that a switch's holder can listen on it too.
fn bind(address: SocketAddr) -> Result<TcpListener, String> {
  ensure_unclaimed(address)
    .and_then(|()| listen_shared(address, LISTEN_BACKLOG))
    .and_then(tokio_listener)
    .map_err(|error| format!("error while attempting to bind on address {address}: {error}"))
}

fn tokio_listener(listener: StdTcpListener) -> std::io::Result<TcpListener> {
  listener.set_nonblocking(true)?;
  TcpListener::from_std(listener)
}

/// The listening socket on stdin, served at `address`. A zero configured port accepts the socket's assigned port. The
/// server keeps a close-on-exec duplicate and leaves /dev/null on stdin for children. Dropping the
/// listener then closes the socket without leaving a queue on stdin during shutdown.
fn inherited(address: SocketAddr) -> Result<TcpListener, String> {
  let owned = std::io::stdin()
    .as_fd()
    .try_clone_to_owned()
    .map_err(|error| format!("stdin cannot be duplicated for the handed listener: {error}"))?;
  let null =
    File::open("/dev/null").map_err(|error| format!("/dev/null cannot be opened: {error}"))?;
  dup2_stdin(&null).map_err(|error| format!("stdin cannot be released: {error}"))?;
  let listener = StdTcpListener::from(owned);
  // A server that stopped beside this socket left its steering program on their port.
  accept_new_connections(listener.as_fd())
    .map_err(|error| format!("the handed listener cannot take connections: {error}"))?;
  let served =
    listener.local_addr().map_err(|error| format!("stdin is not a listening socket: {error}"))?;
  if served.ip() != address.ip() || (address.port() != 0 && served.port() != address.port()) {
    return Err(format!(
      "the handed listener serves {served}, not the configured address {address}"
    ));
  }
  tokio_listener(listener).map_err(|error| format!("the handed listener cannot be served: {error}"))
}

#[cfg(test)]
mod tests {
  use std::os::fd::OwnedFd;
  use std::process::Command;

  use super::*;

  #[tokio::test]
  #[ignore = "integration"]
  async fn child_inherits_null_after_handoff() {
    const PORT: &str = "TEST_HANDOFF_PORT";
    if let Ok(port) = env::var(PORT) {
      let _listener = listen("127.0.0.1", port.parse().unwrap(), prepare().unwrap()).await.unwrap();
      let status = Command::new("sh").args(["-c", "test /dev/null -ef /proc/self/fd/0"]).status();
      assert!(status.unwrap().success());
      return;
    }

    let socket = StdTcpListener::bind("127.0.0.1:0").unwrap();
    let status = Command::new(env::current_exe().unwrap())
      .arg("child_inherits_null_after_handoff")
      .arg("--ignored")
      .env(PORT, socket.local_addr().unwrap().port().to_string())
      .env(USE_INHERITED_LISTENER_ENV, "1")
      .stdin(OwnedFd::from(socket))
      .status()
      .unwrap();
    assert!(status.success());
  }
}

//! The listener the server serves: the configured address, or a listener its caller hands over on stdin.
//!
//! With `USE_INHERITED_LISTENER=1`, stdin is a bound, listening TCP socket that the caller made before it started the
//! server. The server serves that socket and binds nothing, so a port the caller picked stays held from the pick until
//! the server serves it, and no other process can take it in between. The socket's address must be the configured
//! address. The server marks stdin close-on-exec, so no process it starts inherits the socket. The switch is 0 when
//! unset, and then the server binds the configured address.

use std::env::{self, VarError};
use std::net::{IpAddr, SocketAddr, TcpListener as StdTcpListener, ToSocketAddrs};
use std::os::fd::AsFd;

use nix::fcntl::{FcntlArg, FdFlag, fcntl};
use tokio::net::TcpListener;

/// The environment switch that makes the server serve the listener on stdin. Any value but 0 or 1 stops the server at
/// start.
pub const USE_INHERITED_LISTENER_ENV: &str = "USE_INHERITED_LISTENER";

/// The listener the server serves at `host` and `port`, or the one handed over on stdin when the switch is 1.
pub async fn listen(host: &str, port: u16) -> Result<TcpListener, String> {
  let address = configured_address(host, port)?;
  let switch = env::var(USE_INHERITED_LISTENER_ENV);
  match switch.as_deref() {
    Ok("1") => inherited(address),
    Ok("0") | Err(VarError::NotPresent) => bind(address).await,
    _ => Err(format!("{USE_INHERITED_LISTENER_ENV} must be 0 or 1, got {switch:?}")),
  }
}

/// An IPv6 socket when the host holds a `:`, IPv4 otherwise.
fn configured_address(host: &str, port: u16) -> Result<SocketAddr, String> {
  if host.contains(':') {
    let ip: IpAddr = host.parse().map_err(|error| format!("server.host {host:?} is not an IPv6 address: {error}"))?;
    Ok(SocketAddr::new(ip, port))
  } else {
    (host, port)
      .to_socket_addrs()
      .map_err(|error| format!("resolving server.host {host:?} failed: {error}"))?
      .find(SocketAddr::is_ipv4)
      .ok_or_else(|| format!("server.host {host:?} has no IPv4 address"))
  }
}

async fn bind(address: SocketAddr) -> Result<TcpListener, String> {
  TcpListener::bind(address)
    .await
    .map_err(|error| format!("error while attempting to bind on address {address}: {error}"))
}

/// The listening socket on stdin, served at `address`. The server keeps its own duplicate, and stdin is close-on-exec,
/// so the socket reaches no child process.
fn inherited(address: SocketAddr) -> Result<TcpListener, String> {
  let stdin = std::io::stdin();
  let owned = stdin
    .as_fd()
    .try_clone_to_owned()
    .map_err(|error| format!("stdin cannot be duplicated for the handed listener: {error}"))?;
  fcntl(stdin.as_fd(), FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))
    .map_err(|error| format!("stdin cannot be marked close-on-exec: {error}"))?;
  let listener = StdTcpListener::from(owned);
  let served = listener.local_addr().map_err(|error| format!("stdin is not a listening socket: {error}"))?;
  if served != address {
    return Err(format!("the handed listener serves {served}, not the configured address {address}"));
  }
  listener.set_nonblocking(true).map_err(|error| format!("the handed listener cannot be non-blocking: {error}"))?;
  TcpListener::from_std(listener).map_err(|error| format!("the handed listener cannot be served: {error}"))
}

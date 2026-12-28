//! The listener holder of a switch and the launcher's take of its socket.
//!
//! `hold-listener HOME SOCKET BOUND_S` listens on the configured address beside the old server, so the port stays
//! open after the old server stops: a connection waits in the holder's queue. It hands the socket to the first caller
//! of this user on the Unix socket SOCKET, then exits, so no process but the new server keeps the port open. With no
//! caller within BOUND_S it exits and the waiting connections are reset. It prints `holding` once it listens.
//!
//! `take-listener SOCKET -- PROGRAM [ARG...]` takes the socket and replaces itself with PROGRAM, the socket on its
//! stdin. When it gets none, PROGRAM starts as it would without a holder.

use std::ffi::OsString;
use std::fs::{self, Permissions};
use std::io::{self, ErrorKind, Read};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use charliebot_cli_common::exit::CliExit;
use charliebot_core::config::{self, ServerConfig};
use charliebot_core::inherited_listener::{
  USE_INHERITED_LISTENER_ENV, configured_address, listen_shared, receive_descriptor,
  send_descriptor,
};
use nix::sys::socket::getsockopt;
use nix::sys::socket::sockopt::PeerCredentials;
use nix::unistd::{Uid, dup2_stdin};
use serde_json::{Map, Value};

use super::common::{USAGE, exact, failed, read_config};

/// The connections the kernel queues while no server accepts.
const HOLDER_BACKLOG: i32 = 4096;
/// How long a take waits for the holder's answer and for its exit.
const TAKE_WAIT: Duration = Duration::from_secs(10);

pub(super) fn hold(args: &[OsString]) -> Result<(), CliExit> {
  let [home, socket, bound] = exact::<3>(args)?;
  let bound: u64 = bound.parse().map_err(|_| CliExit::usage(USAGE))?;
  // The switch's verb probe names a home that does not exist. A missing config reads as the defaults, so without this
  // check the probe would listen on the default port and take connections from a server that shares it.
  if !Path::new(&home).is_dir() {
    return Err(failed(format!("no home at {}", Path::new(&home).display())));
  }
  let document = read_config(Path::new(&home)).map_err(failed)?;
  let server =
    document.get(config::SERVER_KEY).cloned().unwrap_or_else(|| Value::Object(Map::new()));
  let server: ServerConfig = serde_json::from_value(server).map_err(failed)?;
  let address = configured_address(&server.host, server.port).map_err(failed)?;
  // A non-dumpable process hides its descriptors from `ss -p`, so no reader of the port's listeners, this release's or
  // an older one's, counts the holder as a server. It is set before the socket listens.
  nix::sys::prctl::set_dumpable(false).map_err(failed)?;
  let listener = listen_shared(address, HOLDER_BACKLOG).map_err(failed)?;
  let socket = Path::new(&socket);
  if let Some(parent) = socket.parent() {
    fs::create_dir_all(parent).map_err(failed)?;
  }
  match fs::remove_file(socket) {
    Err(error) if error.kind() != ErrorKind::NotFound => return Err(failed(error)),
    _ => {}
  }
  let handoff = UnixListener::bind(socket).map_err(failed)?;
  let served = serve(&handoff, socket, listener.as_fd(), Duration::from_secs(bound));
  // The next holder replaces a file that stays, and a take from it is refused, so a failed removal is harmless.
  let _ = fs::remove_file(socket);
  served.map_err(failed)
}

fn serve(
  handoff: &UnixListener,
  socket: &Path,
  listener: BorrowedFd<'_>,
  bound: Duration,
) -> io::Result<()> {
  fs::set_permissions(socket, Permissions::from_mode(0o600))?;
  handoff.set_nonblocking(true)?;
  println!("holding {}", socket.display());
  charliebot_core::cli_output::flush()?;
  let deadline = Instant::now() + bound;
  while Instant::now() < deadline {
    match handoff.accept() {
      Ok((stream, _)) => {
        let peer = getsockopt(&stream, PeerCredentials)?;
        if peer.uid() == Uid::effective().as_raw() {
          stream.set_nonblocking(false)?;
          send_descriptor(&stream, listener)?;
          println!("handed over");
          return Ok(());
        }
      }
      Err(error) if error.kind() == ErrorKind::WouldBlock => {
        thread::sleep(Duration::from_millis(20));
      }
      Err(error) => return Err(error),
    }
  }
  Err(io::Error::new(
    ErrorKind::TimedOut,
    format!("the socket was not taken within {}s", bound.as_secs()),
  ))
}

pub(super) fn take(args: &[OsString]) -> Result<(), CliExit> {
  let [socket, separator, program, rest @ ..] = args else {
    return Err(CliExit::usage(USAGE));
  };
  if separator != "--" {
    return Err(CliExit::usage(USAGE));
  }
  let mut command = Command::new(program);
  command.args(rest);
  match take_socket(Path::new(socket)) {
    Ok(()) => {
      println!("launcher: listener handoff: the server takes the socket the switch holds");
      command.env(USE_INHERITED_LISTENER_ENV, "1");
    }
    Err(error) => {
      println!("launcher: listener handoff: no socket ({error}); the server binds the port itself");
    }
  }
  charliebot_core::cli_output::flush().map_err(failed)?;
  Err(failed(format!("cannot start {}: {}", program.display(), command.exec())))
}

/// Puts the holder's listening socket on stdin. After a failure it waits for the holder to end, so the server that
/// binds the port next does not find the holder still listening on it.
fn take_socket(socket: &Path) -> io::Result<()> {
  let mut stream = UnixStream::connect(socket)?;
  stream.set_read_timeout(Some(TAKE_WAIT))?;
  let taken = receive_descriptor(&stream).and_then(|fd| Ok(dup2_stdin(fd)?));
  if taken.is_err() {
    // End of stream means the holder's process closed its sockets. An error here changes nothing: the take already
    // failed and its error is the one reported.
    let _ = stream.read_to_end(&mut Vec::new());
  }
  taken
}

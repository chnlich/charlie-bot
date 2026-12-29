//! The Unix socket over which a command gets the values that the server fetched.
//!
//! A connection carries one reply and no request: the server writes each reference of the current file with its
//! value or its reason, then closes. File mode `0600` and a same-user check at both ends are the access rule.

use std::collections::HashMap;
use std::fs::{self, DirBuilder, File, Permissions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use nix::sys::socket::{getsockopt, sockopt::PeerCredentials};
use serde::{Deserialize, Serialize};

use crate::home::RUN_STATE_DIR_NAME;

/// The socket's name under `<home>/run/`.
pub const SOCKET_NAME: &str = "credentials.sock";
/// Longer than one refetch and the one that a change during it starts.
const REPLY_TIMEOUT: Duration = Duration::from_secs(30);
/// Room for `sun_path`, which holds 108 bytes with the closing NUL.
const MAX_SOCKET_PATH: usize = 100;

#[derive(Serialize, Deserialize)]
pub(crate) struct Reply {
  pub values: HashMap<String, Result<String, String>>,
}

/// Why a command got no reply.
pub(crate) enum FetchError {
  NotRunning,
  Failed(String),
}

/// A path to `dir/name` that fits `sun_path` however long `dir` is, and the descriptor that keeps it valid.
fn short_path(dir: &Path, name: &str) -> io::Result<(PathBuf, Option<File>)> {
  let path = dir.join(name);
  if path.as_os_str().len() <= MAX_SOCKET_PATH {
    return Ok((path, None));
  }
  let handle = File::open(dir)?;
  Ok((PathBuf::from(format!("/proc/self/fd/{}/{name}", handle.as_raw_fd())), Some(handle)))
}

fn same_user(stream: &UnixStream) -> io::Result<()> {
  let peer = getsockopt(stream, PeerCredentials)?;
  if peer.uid() == nix::unistd::geteuid().as_raw() {
    Ok(())
  } else {
    Err(io::Error::new(
      io::ErrorKind::PermissionDenied,
      "the other end of the socket runs as another user",
    ))
  }
}

/// Listen at `<home>/run/credentials.sock`, replacing a socket that an earlier server left. The socket is bound in a
/// private directory, set to `0600` there and only then renamed into place, so the public path never names a socket
/// with another mode. `before_publish` sees the bound socket just before the rename.
pub(crate) fn bind(home: &Path, before_publish: impl FnOnce(&Path)) -> io::Result<UnixListener> {
  let run = home.join(RUN_STATE_DIR_NAME);
  fs::create_dir_all(&run)?;
  let staging = run.join(format!(".credentials-{}", std::process::id()));
  let _ = fs::remove_dir_all(&staging);
  DirBuilder::new().mode(0o700).create(&staging)?;
  let (path, _handle) = short_path(&staging, SOCKET_NAME)?;
  let listener = UnixListener::bind(&path)?;
  let bound = staging.join(SOCKET_NAME);
  fs::set_permissions(&bound, Permissions::from_mode(0o600))?;
  before_publish(&bound);
  fs::rename(&bound, run.join(SOCKET_NAME))?;
  fs::remove_dir(&staging)?;
  Ok(listener)
}

pub(crate) fn reply(mut stream: UnixStream, reply: impl FnOnce() -> Reply) -> io::Result<()> {
  same_user(&stream)?;
  let bytes = serde_json::to_vec(&reply())?;
  stream.set_write_timeout(Some(REPLY_TIMEOUT))?;
  stream.write_all(&bytes)
}

pub(crate) fn fetch(home: &Path) -> Result<Reply, FetchError> {
  let failed = |error: io::Error| match error.kind() {
    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => FetchError::NotRunning,
    _ => FetchError::Failed(error.to_string()),
  };
  let (path, _handle) = short_path(&home.join(RUN_STATE_DIR_NAME), SOCKET_NAME).map_err(failed)?;
  let mut stream = UnixStream::connect(&path).map_err(failed)?;
  same_user(&stream).map_err(failed)?;
  stream.set_read_timeout(Some(REPLY_TIMEOUT)).map_err(failed)?;
  let mut bytes = Vec::new();
  stream.read_to_end(&mut bytes).map_err(failed)?;
  // The parser's message can quote the reply, which holds values.
  serde_json::from_slice(&bytes).map_err(|_| FetchError::Failed("its reply is cut off".to_string()))
}

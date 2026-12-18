//! The pseudo-terminal that a login with `use_pty` runs under, and the output source that reads a login's output from a
//! pipe or from that terminal.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::task::{Context, Poll};

use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncRead, Interest, ReadBuf};
use tokio::process::{Child, ChildStdout, Command};

/// The byte a terminal sends for Enter. A reader in raw mode ends its line on it. A canonical-mode reader gets the
/// line too, because the terminal's ICRNL maps the `\r` to `\n` on input.
pub(super) const ENTER: u8 = b'\r';

/// The login child's output: a pipe for a login without `use_pty`, or the master side of its pseudo-terminal.
pub(super) enum OutputSource {
  Pipe(ChildStdout),
  Pty(Arc<PtyMaster>),
}

impl OutputSource {
  /// *bytes* written to the login's terminal. A pipe carries no terminal, and validation makes
  /// `enter_after_pattern` require `use_pty`, so no entry asks a pipe to answer.
  pub(super) async fn write_terminal(&self, bytes: &[u8]) -> io::Result<()> {
    match self {
      OutputSource::Pipe(_) => Ok(()),
      OutputSource::Pty(master) => master.write_terminal(bytes).await,
    }
  }
}

impl AsyncRead for OutputSource {
  fn poll_read(
    self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    buf: &mut ReadBuf<'_>,
  ) -> Poll<io::Result<()>> {
    match self.get_mut() {
      OutputSource::Pipe(stdout) => Pin::new(stdout).poll_read(cx, buf),
      OutputSource::Pty(master) => master.poll_read_terminal(cx, buf),
    }
  }
}

/// The master side of a pseudo-terminal, read for the login's output and written to answer its prompt.
pub(super) struct PtyMaster {
  fd: AsyncFd<OwnedFd>,
}

impl PtyMaster {
  /// The master in its async wrapper, whose reads and writes the wrapper drives without blocking.
  fn new(fd: OwnedFd) -> io::Result<Arc<PtyMaster>> {
    // SAFETY: `fd` is an open descriptor this function owns, and `F_GETFL` takes no pointer argument.
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
    if flags == -1 {
      return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is still open, and `F_SETFL` takes an integer argument, so it reads no memory of this program.
    if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
      return Err(io::Error::last_os_error());
    }
    // SAFETY: the owned descriptor stays open and unchanged inside the `AsyncFd` until the login ends.
    let fd =
      unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE | Interest::WRITABLE) }
        .map_err(|error| error.into_parts().1)?;
    Ok(Arc::new(PtyMaster { fd }))
  }

  fn poll_read_terminal(
    &self,
    cx: &mut Context<'_>,
    buf: &mut ReadBuf<'_>,
  ) -> Poll<io::Result<()>> {
    loop {
      let mut ready = match self.fd.poll_read_ready(cx) {
        Poll::Ready(Ok(ready)) => ready,
        Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
        Poll::Pending => return Poll::Pending,
      };
      let outcome = {
        let unfilled = buf.initialize_unfilled();
        ready.try_io(|inner| read_bytes(inner.get_ref().as_raw_fd(), unfilled))
      };
      match outcome {
        Ok(Ok(read)) => {
          buf.advance(read);
          return Poll::Ready(Ok(()));
        }
        // A master read answers EIO once no process holds the slave: the login's output has ended.
        Ok(Err(error)) if error.raw_os_error() == Some(libc::EIO) => return Poll::Ready(Ok(())),
        Ok(Err(error)) => return Poll::Ready(Err(error)),
        Err(_would_block) => {}
      }
    }
  }

  pub(super) async fn write_terminal(&self, bytes: &[u8]) -> io::Result<()> {
    let mut written = 0;
    while written < bytes.len() {
      let mut ready = self.fd.writable().await?;
      let rest = &bytes[written..];
      match ready.try_io(|inner| write_bytes(inner.get_ref().as_raw_fd(), rest)) {
        Ok(Ok(count)) => written += count,
        Ok(Err(error)) => return Err(error),
        Err(_would_block) => {}
      }
    }
    Ok(())
  }
}

/// A child running *argv* under a pseudo-terminal of its own session, so ssh reads keyboard-interactive answers from
/// `/dev/tty` on that terminal instead of on the server's own. With `echo` off the terminal does not echo what is typed
/// into it, so a value typed for the login stays out of the login's output.
pub(super) fn spawn_pty(argv: &[String], echo: bool) -> io::Result<(Child, Arc<PtyMaster>)> {
  let (program, arguments) = argv.split_first().expect("the config requires a non-empty command");
  let (master, slave) = open_pty()?;
  if !echo {
    disable_echo(slave.as_raw_fd())?;
  }
  let master = PtyMaster::new(master)?;
  let mut command = Command::new(program);
  command
    .args(arguments)
    .stdin(Stdio::from(slave.try_clone()?))
    .stdout(Stdio::from(slave.try_clone()?))
    .stderr(Stdio::from(slave));
  // SAFETY: `setsid` and `ioctl` are async-signal-safe, and the closure runs between fork and exec with nothing
  // else to touch. The child's standard descriptors are the terminal by the time this runs.
  unsafe {
    command.pre_exec(|| {
      if libc::setsid() == -1 {
        return Err(io::Error::last_os_error());
      }
      if libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY, 0) == -1 {
        return Err(io::Error::last_os_error());
      }
      Ok(())
    });
  }
  let child = command.spawn()?;
  // The child holds its own copies of the slave. The parent closes its copies with this command, so a master read
  // ends at the child's exit.
  Ok((child, master))
}

/// A pseudo-terminal: the master side and the slave the login child owns.
///
/// Both carry close-on-exec. An unrelated fork of this process may hold the descriptors until it execs. A copy
/// of the slave that survived an exec would keep a master read from ending at the login's exit.
fn open_pty() -> io::Result<(OwnedFd, OwnedFd)> {
  // SAFETY: `posix_openpt` takes only flag integers and returns a new descriptor or -1, which the next check rejects.
  let master = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
  if master == -1 {
    return Err(io::Error::last_os_error());
  }
  // SAFETY: the descriptor is newly opened and no other owner holds it.
  let master = unsafe { OwnedFd::from_raw_fd(master) };
  // SAFETY: `master` is the open master descriptor from above, and both calls take no pointer argument.
  if unsafe { libc::grantpt(master.as_raw_fd()) } == -1
    || unsafe { libc::unlockpt(master.as_raw_fd()) } == -1
  {
    return Err(io::Error::last_os_error());
  }
  let mut name: [libc::c_char; 128] = [0; 128];
  // SAFETY: `ptsname_r` writes the NUL-terminated name into `name` and stops at its `name.len()` bytes.
  if unsafe { libc::ptsname_r(master.as_raw_fd(), name.as_mut_ptr(), name.len()) } != 0 {
    return Err(io::Error::last_os_error());
  }
  // SAFETY: `ptsname_r` wrote a NUL-terminated path into `name`.
  let slave = unsafe { libc::open(name.as_ptr(), libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
  if slave == -1 {
    return Err(io::Error::last_os_error());
  }
  // SAFETY: the descriptor is newly opened and no other owner holds it.
  Ok((master, unsafe { OwnedFd::from_raw_fd(slave) }))
}

/// The clearing of the terminal's echo of typed input.
fn disable_echo(fd: libc::c_int) -> io::Result<()> {
  // SAFETY: `termios` holds integers only, so the zeroed value is valid.
  let mut term: libc::termios = unsafe { std::mem::zeroed() };
  // SAFETY: `fd` is the open terminal the caller holds for the call, and `tcgetattr` writes only into `term`.
  if unsafe { libc::tcgetattr(fd, &mut term) } == -1 {
    return Err(io::Error::last_os_error());
  }
  term.c_lflag &= !libc::ECHO;
  // SAFETY: `term` is the attribute set `tcgetattr` just read, with the echo flag cleared.
  if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &term) } == -1 {
    return Err(io::Error::last_os_error());
  }
  Ok(())
}

fn read_bytes(fd: libc::c_int, buffer: &mut [u8]) -> io::Result<usize> {
  // SAFETY: the caller passes an open descriptor, and `read` writes at most `buffer.len()` bytes into `buffer`.
  let read = unsafe { libc::read(fd, buffer.as_mut_ptr().cast(), buffer.len()) };
  if read < 0 { Err(io::Error::last_os_error()) } else { Ok(read as usize) }
}

fn write_bytes(fd: libc::c_int, bytes: &[u8]) -> io::Result<usize> {
  // SAFETY: the caller passes an open descriptor, and `write` reads at most `bytes.len()` bytes from `bytes`.
  let written = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
  if written < 0 { Err(io::Error::last_os_error()) } else { Ok(written as usize) }
}

/// One output line decoded, with its line ending removed.
pub(super) fn text_of(bytes: &[u8]) -> String {
  String::from_utf8_lossy(bytes).trim_end_matches(['\r', '\n']).to_string()
}

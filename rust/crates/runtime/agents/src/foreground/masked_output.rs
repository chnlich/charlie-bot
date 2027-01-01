//! Runs a call's command with its stdout and stderr relayed through the secret mask, so the agent CLI never reads a
//! stored value or a token shape: not for the model, the run log or its own transcript, whether the command succeeds
//! or fails.
//!
//! The relay streams. A stream that is a terminal is left as it is, because a pipe would change what the command does;
//! a post-tool hook is what masks it. Stdout and stderr that are one file share one pipe, which keeps their order.

use std::fs::File;
use std::io::{self, ErrorKind, PipeReader, PipeWriter, Read, Write};
use std::mem::ManuallyDrop;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::fs::MetadataExt;
use std::process::{Child, Command, ExitStatus, Stdio};

use charliebot_core::secret_mask::SecretMask;

/// How often the relay looks for the command's exit while its pipes are quiet, in ms. A background job that holds a
/// pipe open is the one case where the exit does not also close the pipe.
const EXIT_POLL_MS: i32 = 20;

/// The bytes read after the command's exit before the rest is left to the background relay. A pipe holds less.
const EXIT_DRAIN_BYTES: usize = 1024 * 1024;

/// One relayed pipe and the descriptor its masked bytes go to.
struct Stream {
  reader: Option<PipeReader>,
  target: RawFd,
  pending: Vec<u8>,
  /// The stream bytes before `pending[0]` that the boundary rule reads, at most `LEFT_BYTES` of them.
  left: Vec<u8>,
}

impl Stream {
  /// A new pipe whose bytes go to `target`, after `attach` has given the command its write end.
  fn open(target: RawFd, attach: impl FnOnce(PipeWriter) -> io::Result<()>) -> io::Result<Self> {
    let (reader, writer) = io::pipe()?;
    attach(writer)?;
    Ok(Self { reader: Some(reader), target, pending: Vec::new(), left: Vec::new() })
  }

  /// Read once and write what the mask releases; the byte count, 0 at the end of the stream. A target that no longer
  /// takes bytes closes the pipe, so the command gets the broken pipe it would have had.
  fn relay(&mut self, mask: &SecretMask) -> io::Result<usize> {
    let Some(reader) = &mut self.reader else {
      return Ok(0);
    };
    let mut chunk = [0u8; 64 * 1024];
    let count = match reader.read(&mut chunk) {
      Ok(count) => count,
      Err(error) if error.kind() == ErrorKind::Interrupted => return Ok(1),
      Err(error) => return Err(error),
    };
    self.pending.extend_from_slice(&chunk[..count]);
    let mut output = Vec::new();
    mask.drain(&mut self.pending, count == 0, &mut self.left, &mut output);
    if write_all(self.target, &output).is_err() || count == 0 {
      self.reader = None;
    }
    Ok(count)
  }
}

/// Write to a borrowed descriptor, waiting when the CLI left it non-blocking.
fn write_all(fd: RawFd, mut bytes: &[u8]) -> io::Result<()> {
  // SAFETY: `fd` is this process's stdout or stderr, and `ManuallyDrop` never closes it.
  let mut file = ManuallyDrop::new(unsafe { File::from_raw_fd(fd) });
  while !bytes.is_empty() {
    match file.write(bytes) {
      Ok(0) => return Err(ErrorKind::WriteZero.into()),
      Ok(count) => bytes = &bytes[count..],
      Err(error) if error.kind() == ErrorKind::WouldBlock => {
        poll(&mut [pollfd(fd, libc::POLLOUT)], -1)?;
      }
      Err(error) if error.kind() == ErrorKind::Interrupted => {}
      Err(error) => return Err(error),
    }
  }
  Ok(())
}

fn pollfd(fd: RawFd, events: i16) -> libc::pollfd {
  libc::pollfd { fd, events, revents: 0 }
}

fn poll(fds: &mut [libc::pollfd], timeout_ms: i32) -> io::Result<()> {
  // SAFETY: the pointer and length describe the caller's slice.
  let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
  let error = io::Error::last_os_error();
  if ready < 0 && error.kind() != ErrorKind::Interrupted {
    return Err(error);
  }
  Ok(())
}

fn is_terminal(fd: RawFd) -> bool {
  // SAFETY: isatty only reads the descriptor's state.
  unsafe { libc::isatty(fd) == 1 }
}

/// Whether the two descriptors are one file.
fn same_file(first: RawFd, second: RawFd) -> io::Result<bool> {
  let identity = |fd| -> io::Result<(u64, u64)> {
    // SAFETY: `fd` is this process's stdout or stderr, and `ManuallyDrop` never closes it.
    let metadata = ManuallyDrop::new(unsafe { File::from_raw_fd(fd) }).metadata()?;
    Ok((metadata.dev(), metadata.ino()))
  };
  Ok(identity(first)? == identity(second)?)
}

/// Spawn `command` through `spawn` with the output it would send to `targets` (its stdout and stderr) masked, relay
/// until it exits, and return its status.
pub(super) fn run_masked(
  mut command: Command,
  mask: &SecretMask,
  targets: [RawFd; 2],
  spawn: impl FnOnce(&mut Command) -> io::Result<Child>,
) -> io::Result<ExitStatus> {
  let mut streams = Vec::new();
  let [stdout, stderr] = targets;
  let shared = !is_terminal(stdout) && same_file(stdout, stderr)?;
  if !is_terminal(stdout) {
    streams.push(Stream::open(stdout, |writer| {
      if shared {
        command.stderr(Stdio::from(writer.try_clone()?));
      }
      command.stdout(Stdio::from(writer));
      Ok(())
    })?);
  }
  if !shared && !is_terminal(stderr) {
    streams.push(Stream::open(stderr, |writer| {
      command.stderr(Stdio::from(writer));
      Ok(())
    })?);
  }
  let mut child = spawn(&mut command)?;
  // The command holds the write ends; a pipe ends only when they are closed.
  drop(command);
  while streams.iter().any(|stream| stream.reader.is_some()) {
    if child.try_wait()?.is_some() {
      finish(&mut streams, mask)?;
      break;
    }
    relay_ready(&mut streams, mask, EXIT_POLL_MS)?;
  }
  child.wait()
}

/// Wait for bytes on the open pipes and relay one read of each that has some; the bytes relayed, `None` when no pipe
/// had anything.
fn relay_ready(
  streams: &mut [Stream],
  mask: &SecretMask,
  timeout_ms: i32,
) -> io::Result<Option<usize>> {
  let mut fds: Vec<libc::pollfd> = streams
    .iter()
    // poll ignores a negative descriptor, which keeps the two lists aligned.
    .map(|stream| pollfd(stream.reader.as_ref().map_or(-1, AsRawFd::as_raw_fd), libc::POLLIN))
    .collect();
  poll(&mut fds, timeout_ms)?;
  let mut relayed = None;
  for (stream, fd) in streams.iter_mut().zip(fds) {
    if fd.revents != 0 {
      *relayed.get_or_insert(0) += stream.relay(mask)?;
    }
  }
  Ok(relayed)
}

/// Relay what the exited command left in the pipes. A pipe that stays open belongs to a background job, which held the
/// CLI's own descriptor before the mask: a forked relay keeps serving it, and this process returns the exit status.
fn finish(streams: &mut [Stream], mask: &SecretMask) -> io::Result<()> {
  let mut drained = 0;
  while drained < EXIT_DRAIN_BYTES {
    match relay_ready(streams, mask, 0)? {
      Some(count) => drained += count,
      None => break,
    }
  }
  if streams.iter().all(|stream| stream.reader.is_none()) {
    return Ok(());
  }
  // SAFETY: the call entry runs one thread, and the child only relays and exits.
  match unsafe { libc::fork() } {
    -1 => Err(io::Error::last_os_error()),
    0 => {
      // SAFETY: a new session keeps a later signal to the call's process group from ending the job's relay.
      unsafe { libc::setsid() };
      while streams.iter().any(|stream| stream.reader.is_some()) {
        if relay_ready(streams, mask, -1).is_err() {
          break;
        }
      }
      // SAFETY: ends the forked relay without running the parent's exit handlers.
      unsafe { libc::_exit(0) }
    }
    _ => Ok(()),
  }
}

#[cfg(test)]
mod tests {
  use charliebot_core::config::CREDENTIALS_FILENAME;

  use super::*;

  #[test]
  #[ignore = "integration"]
  fn a_failed_command_and_its_background_job_reach_the_target_masked() {
    let dir = tempfile::tempdir().unwrap();
    let value = "synthetic-alpha-0123456789";
    std::fs::write(dir.path().join(CREDENTIALS_FILENAME), format!("s:\n  api_key: {value}\n"))
      .unwrap();
    let mask = SecretMask::load(dir.path()).unwrap();
    // The write end of a pipe stands for the CLI's descriptor: its reader ends only when every relay has closed.
    let (mut reader, writer) = io::pipe().unwrap();
    let mut command = Command::new("/bin/bash");
    command.arg("-c").arg(format!(
      "echo out {value}; echo err {value} >&2; (read -rt 0.3 <> <(:); echo late {value}) & exit 3"
    ));
    let fd = writer.as_raw_fd();
    let status = run_masked(command, &mask, [fd, fd], |command| command.spawn()).unwrap();
    assert_eq!(status.code(), Some(3));
    drop(writer);
    let mut output = String::new();
    reader.read_to_string(&mut output).unwrap();
    let masked = "<masked: credentials.yaml s.api_key>";
    assert_eq!(output, format!("out {masked}\nerr {masked}\nlate {masked}\n"));
  }
}

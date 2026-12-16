//! Classifies a launch error that a stop request caused.
//!
//! A stop that lands after a run's pid is recorded is signalled to the run's process group. The child can die before
//! its initial prompt write, and that write then fails with a broken pipe. The run's durable stop request is the fact
//! that makes the failure the stop, so the turn ends as a stop and does not surface as a crash.

use std::io::ErrorKind;

use charliebot_store::StoreResult;

/// Whether a launch error is the broken-pipe write to a run that a durable stop request has stopped. The stop fact is
/// read only for a broken pipe. Any other write failure, and a broken pipe with no stop request, stays an error.
pub(crate) fn is_stopped_stdin_write(
  error: &anyhow::Error,
  stop_requested: impl FnOnce() -> StoreResult<bool>,
) -> StoreResult<bool> {
  let Some(io_error) = error.downcast_ref::<std::io::Error>() else { return Ok(false) };
  if io_error.kind() != ErrorKind::BrokenPipe {
    return Ok(false);
  }
  stop_requested()
}

#[cfg(test)]
mod tests {
  use std::io;

  use super::*;

  #[test]
  fn a_broken_pipe_of_a_stopped_run_is_the_stop() {
    let error = anyhow::Error::from(io::Error::from_raw_os_error(32));
    assert_eq!(error.to_string(), "Broken pipe (os error 32)");
    assert!(is_stopped_stdin_write(&error, || Ok(true)).unwrap());
  }

  #[test]
  fn a_broken_pipe_without_a_stop_request_stays_an_error() {
    let error = anyhow::Error::from(io::Error::from_raw_os_error(32));
    assert!(!is_stopped_stdin_write(&error, || Ok(false)).unwrap());
  }

  #[test]
  fn another_write_failure_of_a_stopped_run_stays_an_error() {
    let error = anyhow::Error::from(io::Error::from(ErrorKind::PermissionDenied));
    assert!(!is_stopped_stdin_write(&error, || Ok(true)).unwrap());
  }
}

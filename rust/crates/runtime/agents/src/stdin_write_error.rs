//! The io error that a mid-turn stdin write ends its run with.
//!
//! The write reports an anyhow error whose chain holds the pipe's io error. The stdin task is typed as an io result, so
//! the conversion keeps the io kind of that error. A caller can then tell a broken pipe from other write failures.

use std::io::{self, ErrorKind};

/// The io error for a failed mid-turn stdin write, carrying the kind of the io error in the write's chain.
pub(crate) fn io_error(error: anyhow::Error) -> io::Error {
  let kind = error.downcast_ref::<io::Error>().map_or(ErrorKind::Other, io::Error::kind);
  io::Error::new(kind, format!("{error:#}"))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_broken_pipe_keeps_its_kind_and_its_message() {
    let error = io_error(
      anyhow::Error::from(io::Error::from_raw_os_error(32)).context("writing the initial prompt"),
    );
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    assert_eq!(error.to_string(), "writing the initial prompt: Broken pipe (os error 32)");
  }

  #[test]
  fn an_error_without_an_io_cause_is_other() {
    let error = io_error(anyhow::anyhow!("the mid-turn stdin writer is missing"));
    assert_eq!(error.kind(), io::ErrorKind::Other);
    assert_eq!(error.to_string(), "the mid-turn stdin writer is missing");
  }
}

//! The test seam that names the final-stdout supervisor of a process-spawning test.
//!
//! A test calls `use_final_stdout_supervisor` on the thread that drives its runtime before it starts a run.
//! `RunRequest::new` reads the name from that thread, so each test names its own supervisor and no other test sees it.
//! Builds without the `test-support` feature compile none of this module.

use std::cell::RefCell;
use std::path::PathBuf;

thread_local! {
  static FINAL_STDOUT_SUPERVISOR: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

/// Name the executable that implements the capture supervisor entry point for runs started on this thread.
pub fn use_final_stdout_supervisor(path: PathBuf) {
  FINAL_STDOUT_SUPERVISOR.with(|cell| *cell.borrow_mut() = Some(path));
}

/// The supervisor that runs started on this thread use, or `None` when the test named none.
pub(crate) fn final_stdout_supervisor() -> Option<PathBuf> {
  FINAL_STDOUT_SUPERVISOR.with(|cell| cell.borrow().clone())
}

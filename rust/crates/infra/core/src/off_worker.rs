//! Runs a blocking section without stalling the async runtime.
//!
//! A runtime worker inside a synchronous file read, a long parse or a contended lock polls no other task, and when it
//! holds the IO and timer driver the whole server stops answering.

use tokio::runtime::{Handle, RuntimeFlavor};

/// Runs `work` on this thread. On a multi-thread runtime's worker, the worker first hands its scheduler to another
/// thread, so timers, sockets and queued tasks keep running. Off a worker (a blocking-pool thread, a plain thread, a
/// current-thread runtime), `work` runs as a plain call.
pub fn off_worker<T>(work: impl FnOnce() -> T) -> T {
  match Handle::try_current() {
    Ok(handle) if handle.runtime_flavor() == RuntimeFlavor::MultiThread => {
      tokio::task::block_in_place(work)
    }
    _ => work(),
  }
}

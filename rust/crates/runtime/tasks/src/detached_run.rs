//! Runs the work that follows a stored input or state change to its end, whatever the caller does.

use std::future::Future;

use charliebot_store::{StoreError, StoreResult};

/// Run `work` as a task of its own and wait for its result. A caller that stops waiting, by a disconnect or a client
/// timeout, drops only this wait: `work` runs to its end, so an input that `work` stored is still dispatched. A panic in
/// `work` propagates to the caller, as it does for work awaited in place.
pub async fn run_to_end<T, W>(work: W) -> StoreResult<T>
where
  T: Send + 'static,
  W: Future<Output = StoreResult<T>> + Send + 'static,
{
  match tokio::spawn(work).await {
    Ok(result) => result,
    Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
    Err(error) => Err(StoreError::new(format!("detached run was cancelled: {error}"))),
  }
}

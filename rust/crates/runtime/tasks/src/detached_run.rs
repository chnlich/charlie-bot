//! Runs the work that follows a stored input or state change to its end, whatever the caller does.

use std::future::Future;
use std::time::Duration;

use charliebot_store::{StoreError, StoreResult};
use tokio::sync::oneshot;
use tokio::task::JoinError;
use tokio::time::Instant;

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
    Err(error) => join_failure(error),
  }
}

/// [`run_to_end`] for work of two stages whose caller needs the first stage's result and waits for the second only
/// until `deadline_after` has passed since this call. Both stages run as one task of their own to their end. The second
/// result goes to exactly one side: the caller as `Some`, or `unanswered` when the caller got `None` or left.
pub async fn run_to_end_awaiting_first<A, B, W, N, T, U, V>(
  first: W,
  then: N,
  unanswered: U,
  deadline_after: Duration,
) -> StoreResult<(A, Option<StoreResult<B>>)>
where
  A: Clone + Send + 'static,
  B: Send + 'static,
  W: Future<Output = StoreResult<A>> + Send + 'static,
  N: FnOnce(A) -> T + Send + 'static,
  T: Future<Output = StoreResult<B>> + Send + 'static,
  U: FnOnce(StoreResult<B>) -> V + Send + 'static,
  V: Future<Output = ()> + Send + 'static,
{
  let deadline = Instant::now() + deadline_after;
  let (first_sender, first_receiver) = oneshot::channel();
  let (second_sender, mut second_receiver) = oneshot::channel();
  let task = tokio::spawn(async move {
    match first.await {
      Ok(value) => {
        // A send fails only when the caller left; the second stage runs all the same.
        let _ = first_sender.send(Ok(value.clone()));
        if let Err(second) = second_sender.send(then(value).await) {
          unanswered(second).await;
        }
      }
      Err(error) => {
        let _ = first_sender.send(Err(error));
      }
    }
  });
  let Ok(first) = first_receiver.await else {
    // The sender is dropped unsent only when the task died in the first stage.
    return match task.await {
      Ok(()) => Err(StoreError::new("detached run ended without a first result")),
      Err(error) => join_failure(error),
    };
  };
  let first = first?;
  match tokio::time::timeout_at(deadline, &mut second_receiver).await {
    Ok(Ok(second)) => Ok((first, Some(second))),
    Ok(Err(_)) => match task.await {
      Ok(()) => Err(StoreError::new("detached run ended without a second result")),
      Err(error) => join_failure(error),
    },
    Err(_) => {
      // Closed before the last read, so a result that arrived meanwhile is read here and a later one is refused.
      second_receiver.close();
      Ok((first, second_receiver.try_recv().ok()))
    }
  }
}

fn join_failure<T>(error: JoinError) -> StoreResult<T> {
  if error.is_panic() {
    std::panic::resume_unwind(error.into_panic());
  }
  Err(StoreError::new(format!("detached run was cancelled: {error}")))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[tokio::test(start_paused = true)]
  async fn a_slow_second_stage_leaves_the_answer_at_the_deadline_and_hands_its_result_to_unanswered()
   {
    let (finished, second_finished) = oneshot::channel();
    let started = Instant::now();
    let (first, second) = run_to_end_awaiting_first(
      async { Ok(1) },
      |_| async {
        tokio::time::sleep(Duration::from_secs(20)).await;
        Ok(2)
      },
      |second| async move {
        finished.send(second.unwrap()).expect("the test waits for the second result");
      },
      Duration::from_secs(1),
    )
    .await
    .unwrap();
    assert!(first == 1 && second.is_none());
    assert_eq!(started.elapsed(), Duration::from_secs(1));
    assert_eq!(second_finished.await.unwrap(), 2);
  }
}

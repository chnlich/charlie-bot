//! The Slack reads of one auto-reply run: the requests sent per method and the 429 answers waited out. The counts belong
//! to the run's task, so every reader the run builds adds to them (the pipeline's, the bot id's, the send check's). A
//! read outside [`counted`] is not counted.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::future::Future;
use std::time::Duration;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct ReadCounts {
  /// Every request sent, pages and the second try after a 429 included.
  pub(super) requests: BTreeMap<&'static str, u64>,
  pub(super) rate_limits_waited: u64,
}

tokio::task_local! {
  static COUNTS: RefCell<ReadCounts>;
}

/// Runs `run` with its own counts, starting at zero.
pub(super) async fn counted<F: Future>(run: F) -> F::Output {
  COUNTS.scope(RefCell::default(), run).await
}

/// Counts one request of the read method `method`.
pub(crate) fn request(method: &'static str) {
  let _outside_a_run =
    COUNTS.try_with(|counts| *counts.borrow_mut().requests.entry(method).or_default() += 1);
}

/// Counts one 429 answer that a read waited out.
pub(super) fn rate_limit_waited() {
  let _outside_a_run = COUNTS.try_with(|counts| counts.borrow_mut().rate_limits_waited += 1);
}

/// The counts so far. Only for a caller inside [`counted`].
pub(super) fn current() -> ReadCounts {
  COUNTS.with(|counts| counts.borrow().clone())
}

/// Writes the run's one log line. Only for a caller inside [`counted`].
pub(super) fn log_run(elapsed: Duration) {
  let counts = current();
  tracing::info!(
    event = "slack_auto_reply_run",
    elapsed_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
    reads = ?counts.requests,
    rate_limits_waited = counts.rate_limits_waited,
    "the auto-reply run ended"
  );
}

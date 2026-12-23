//! The `record_id` of a ledger row that CharlieBot captures or splits. Its prefix says what the row counts, so every
//! writer, parser and query of these ids takes the prefix from here. The ledger stores the ids: a changed prefix leaves
//! the stored rows unmatched.

/// A charlie-bot run: `run:<run id>`.
pub(crate) const RUN_PREFIX: &str = "run:";

/// One result line of a thread's log: `thread:<session>/<thread>/<index>`.
pub(crate) const THREAD_PREFIX: &str = "thread:";

/// One run of a master session: `master:<session>/<start time>`.
pub(crate) const MASTER_PREFIX: &str = "master:";

/// One API call of a split run: `call:<run id>/<message id>`.
pub(crate) const CALL_PREFIX: &str = "call:";

/// Whether the row counts several requests in one: a run row or a thread result row.
pub(crate) fn is_whole(record_id: &str) -> bool {
  record_id.starts_with(RUN_PREFIX) || record_id.starts_with(THREAD_PREFIX)
}

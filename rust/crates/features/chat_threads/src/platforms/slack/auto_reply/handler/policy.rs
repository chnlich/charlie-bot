//! The cron handler's name and its time windows, in seconds. A burst is due `WAIT_SECS` after its last message.

use super::super::burst::WAIT_SECS;

/// The cron handler's name: the name a cron task file gives in its handler field.
pub const HANDLER: &str = charliebot_core::cron_handler::SLACK_AUTO_REPLY;
/// Earliest age for an interim sentence. Before the hour, a pending decision also needs an internal
/// audience and a classification that calls for a reply.
pub(super) const INTERIM_AFTER_SECS: i64 = WAIT_SECS + 5 * 60;
/// A decided burst goes out by itself up to this many seconds after its last message; later it is only a draft.
pub(super) const SEND_WITHIN_SECS: i64 = 3600;
/// After this many seconds without a decision, the burst gets one row that says no reply could be written.
pub(super) const NO_REPLY_ROW_AFTER_SECS: i64 = 3600;
/// A burst whose last message is older than this many seconds is ignored.
pub(super) const IGNORE_AFTER_SECS: i64 = 24 * 3600;
/// The searches reach this far back. A burst is decided only while it is at most a day old, so an older trigger is
/// never needed; the hour of margin covers a burst whose first message is older than its last one by a day.
pub(super) const SEARCH_BACK_SECS: i64 = 25 * 3600;
/// The automatic replies allowed in one conversation on one operator day.
pub(super) const AUTOMATIC_PER_DAY: usize = 3;

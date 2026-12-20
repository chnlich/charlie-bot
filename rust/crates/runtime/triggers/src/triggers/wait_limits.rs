//! The wait limits of a scheduled-trigger registration: the longest wait a pure delay and a watch may ask for, and
//! the refusal of a registration past its limit.

/// The longest wait, in seconds, that a registration without watch targets accepts. Nothing re-checks a pure delay,
/// so no trigger waits longer unchecked: a longer watch is checked at this interval ([`MAX_WATCH_WAIT_SECONDS`]).
pub const MAX_TRIGGER_DELAY_SECONDS: i64 = 14_400;

/// The longest wait, in seconds, that a registration with watch targets accepts: seven days.
///
/// A watch may outlast [`MAX_TRIGGER_DELAY_SECONDS`] because the server checks it at that interval. A check that
/// finds every unfinished target answering renews the watch: it stamps `renewed_at` in the trigger file, logs
/// `trigger_renewed`, and admits no input. A check that a target does not answer wakes the session as a timeout.
/// Seven days covers a job at the usual longest Slurm time limit, and it bounds how long a forgotten watch holds one
/// of the session's `MAX_PENDING_TRIGGERS` slots.
pub const MAX_WATCH_WAIT_SECONDS: i64 = 604_800;

/// The longest wait a registration accepts, by whether it names watch targets. The schedule route and the
/// `session trigger` command both ask here, so neither spells the rule on its own.
pub fn max_delay_seconds(watched: bool) -> i64 {
  if watched { MAX_WATCH_WAIT_SECONDS } else { MAX_TRIGGER_DELAY_SECONDS }
}

/// The refusal detail of a registration that asks for a longer wait than its kind accepts, or `None` within the limit.
pub(super) fn delay_refusal(delay_seconds: i64, watched: bool) -> Option<String> {
  let limit = max_delay_seconds(watched);
  let kind =
    if watched { "a trigger with watch targets" } else { "a trigger without watch targets" };
  (delay_seconds > limit)
    .then(|| format!("delay_seconds {delay_seconds} exceeds the {limit} second limit of {kind}"))
}

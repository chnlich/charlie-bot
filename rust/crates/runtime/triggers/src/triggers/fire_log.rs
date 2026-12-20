//! Log lines and reason text for a fired or waiting trigger: the fire lag, the remote end read and the wait summary.

use charliebot_core::logging::TRIGGERS_LOG_TARGET;
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::trigger_files::PendingTrigger;
use time::OffsetDateTime;

use super::model::{EndFields, FireLog, WaitReason};
use crate::end_record::{self, EndSource, RemoteTargetEnd};

/// One wake's lag, in ms: the fire moment minus the later of the recorded remote end and the trigger's
/// registration. Every end source reports this one quantity, and `seen_gone_at` never enters it: how long the server
/// took to learn the end, or to read it back, is part of the wake rather than of the job's end.
pub(super) fn fire_lag_ms(
  fired_at: UtcDateTime,
  end_at: OffsetDateTime,
  created_at: OffsetDateTime,
) -> i64 {
  (fired_at.into_inner() - end_at.max(created_at)).whole_milliseconds() as i64
}

/// One trigger's fire log, built from its remote end readings. The latest recorded end wins, and a job that ended
/// before the trigger was created lags from the creation instead.
pub(super) fn build_fire_log(
  trigger: &PendingTrigger,
  fired_at: UtcDateTime,
  ends: &[RemoteTargetEnd],
  recovered: bool,
) -> FireLog {
  let created_at = trigger.created_at.into_inner();
  let seen_gone_at = ends.iter().map(|end| end.seen_gone_at).max();
  let end = ends
    .iter()
    .filter_map(|end| Some((end.end_at?, end.source?, end.clock_offset_ms?)))
    .max_by_key(|(end_at, _, _)| *end_at)
    .map(|(end_at, source, clock_offset_ms)| EndFields {
      end_at,
      source,
      lag_ms: fire_lag_ms(fired_at, end_at, created_at),
      clock_offset_ms,
    });
  FireLog {
    seen_gone_at,
    end,
    recovered,
    wait_s: (fired_at.into_inner() - created_at).as_seconds_f64(),
  }
}

/// The `trigger_fired` line of a remote-target trigger. The end-derived fields are absent when no end was
/// recorded. `seen_gone_at` is absent when the server never saw a remote target gone.
pub(super) fn log_remote_fired(trigger: &PendingTrigger, reason: WaitReason, log: &FireLog) {
  let end_source = end_record::end_source_label(log.end.as_ref().map(|end| end.source));
  let wait_s = format!("{:.3}", log.wait_s);
  match (&log.end, log.seen_gone_at) {
    (Some(end), Some(seen_gone_at)) => tracing::info!(
      target: TRIGGERS_LOG_TARGET,
      trigger_id = %trigger.id,
      session = %trigger.session_id,
      reason = %reason,
      recovered = %log.recovered,
      wait_s = %wait_s,
      seen_gone_at = %end_record::rfc3339(seen_gone_at),
      remote_end_at = %end_record::rfc3339(end.end_at),
      end_source = %end_source,
      lag_ms = end.lag_ms,
      clock_offset_ms = end.clock_offset_ms,
      "trigger_fired"
    ),
    (None, Some(seen_gone_at)) => tracing::info!(
      target: TRIGGERS_LOG_TARGET,
      trigger_id = %trigger.id,
      session = %trigger.session_id,
      reason = %reason,
      recovered = %log.recovered,
      wait_s = %wait_s,
      seen_gone_at = %end_record::rfc3339(seen_gone_at),
      end_source = %end_source,
      "trigger_fired"
    ),
    (None, None) => tracing::info!(
      target: TRIGGERS_LOG_TARGET,
      trigger_id = %trigger.id,
      session = %trigger.session_id,
      reason = %reason,
      recovered = %log.recovered,
      wait_s = %wait_s,
      end_source = %end_source,
      "trigger_fired"
    ),
    (Some(_), None) => {
      unreachable!("an end reading carries the moment the server saw the target gone")
    }
  }
}

/// One remote target's end reading from the ssh that read the end back, or a warning naming the trigger when the
/// clock math fails. A failure never delays or blocks the fire.
pub(super) fn end_reading_or_warn(
  end_remote_ns: i128,
  remote_now_ns: i128,
  local_midpoint_ns: i128,
  source: EndSource,
  seen_gone_at: OffsetDateTime,
  trigger_id: &str,
  target: &str,
) -> Option<RemoteTargetEnd> {
  match end_record::reading(end_remote_ns, remote_now_ns, local_midpoint_ns, source, seen_gone_at) {
    Some(end) => Some(end),
    None => {
      tracing::warn!(target: TRIGGERS_LOG_TARGET, trigger_id, target, "remote_end_read_failed");
      None
    }
  }
}

/// The entry a target the server saw gone carries when no end was recorded.
pub(super) fn seen_gone_only(seen_gone_at: OffsetDateTime) -> RemoteTargetEnd {
  RemoteTargetEnd { end_at: None, source: None, clock_offset_ms: None, seen_gone_at }
}

pub(super) fn format_suffix(
  reason: WaitReason,
  finished: &[String],
  held: &[String],
  still_alive: &[String],
) -> String {
  let finished_part = finished.join(", ");
  let held_part = held.join(", ");
  let alive_part = still_alive.join(", ");
  match reason {
    WaitReason::Completed => format!(" (finished: {finished_part})"),
    WaitReason::WatchFailed => format!(" (watch failed: {finished_part})"),
    WaitReason::Held => {
      let mut parts = Vec::new();
      if !finished_part.is_empty() {
        parts.push(format!("finished: {finished_part}"));
      }
      parts.push(format!("held: {held_part}"));
      if !alive_part.is_empty() {
        parts.push(format!("still alive: {alive_part}"));
      }
      format!(" ({})", parts.join("; "))
    }
    WaitReason::Timeout => {
      if finished_part.is_empty() {
        format!(" (still alive: {alive_part})")
      } else {
        format!(" (finished: {finished_part}; still alive: {alive_part})")
      }
    }
  }
}

//! How a run record names an end that came from outside CharlieBot: a SIGTERM or the host's reboot.

use time::OffsetDateTime;

use super::RunRecord;

/// The opening of the error text a drained run records when its process ended while no server
/// watched it and it left no result, no failure message and no exit status of its own. A reader
/// tells by it that the text states how the run was found, not why its process ended.
pub const UNWATCHED_END: &str = "The agent process ended while no server watched it";

/// What ended a finished run from outside CharlieBot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutsideStop {
  /// A SIGTERM that no CharlieBot code sent.
  Sigterm,
  /// The host's reboot, which cut the run's process before it ended.
  Reboot,
}

/// Whether a run's recorded error is the unwatched-end text: its process ended while no server
/// watched it, and the run left no result, no failure message and no exit status of its own.
pub fn unwatched_end(run: &RunRecord) -> bool {
  run.error.as_deref().is_some_and(|error| error.starts_with(UNWATCHED_END))
}

/// Whether a run's recorded end is one the host's reboot caused: the end was not seen
/// (`unwatched_end`), and the run launched at or before `host_boot_time`, so no process of the
/// current boot could have ended it. A run without a launch time is not a reboot's.
pub fn ended_by_host_reboot(run: &RunRecord, host_boot_time: OffsetDateTime) -> bool {
  unwatched_end(run) && run.started_at.is_some_and(|started| started.into_inner() <= host_boot_time)
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;
  use crate::metadata::UtcDateTime;

  /// A run record with the given launch time and error text.
  fn run_with(started_at: Option<&str>, error: Option<&str>) -> RunRecord {
    serde_json::from_value::<RunRecord>(json!({
      "id": "run-a",
      "session_id": "synthetic",
      "started_at": started_at,
      "error": error,
    }))
    .unwrap()
  }

  /// The unwatched-end text marks a drained run; any other error, or none, does not.
  #[test]
  fn unwatched_end_reads_the_error_text_alone() {
    let unwatched =
      format!("{UNWATCHED_END}, so its exit status is unknown; it last wrote output at x.");
    assert!(unwatched_end(&run_with(None, Some(&unwatched))));
    assert!(!unwatched_end(&run_with(None, Some("the agent failed"))));
    assert!(!unwatched_end(&run_with(None, None)));
  }

  /// A run whose recorded end was not seen is the reboot's when it launched at or before the
  /// boot. A run launched after the boot, one with no launch time, and one whose end was seen
  /// are not.
  #[test]
  fn ended_by_host_reboot_compares_the_launch_time_with_the_boot() {
    let boot = UtcDateTime::parse("2026-12-30T13:00:53Z").unwrap().into_inner();
    let unwatched =
      format!("{UNWATCHED_END}, so its exit status is unknown; it last wrote output at x.");

    assert!(ended_by_host_reboot(&run_with(Some("2026-12-30T12:59:45Z"), Some(&unwatched)), boot));
    assert!(
      ended_by_host_reboot(&run_with(Some("2026-12-30T13:00:53Z"), Some(&unwatched)), boot),
      "a launch at the boot instant is the reboot's"
    );
    assert!(!ended_by_host_reboot(&run_with(Some("2026-12-30T13:00:54Z"), Some(&unwatched)), boot));
    assert!(
      !ended_by_host_reboot(&run_with(None, Some(&unwatched)), boot),
      "a run without a launch time is not a reboot's"
    );
    assert!(
      !ended_by_host_reboot(&run_with(Some("2026-12-30T12:59:45Z"), None), boot),
      "a seen end is not a reboot's"
    );
  }
}

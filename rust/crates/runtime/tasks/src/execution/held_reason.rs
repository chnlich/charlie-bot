//! The `held_reason` of a queued run that the low-disk check holds: why it waits, how many held runs are ahead of it, and
//! how often the pass checks. The held-run pass writes it into the wait report, and the session tree and the session's
//! run list read it. Each reader builds it here from the queue order and the disk check that the pass uses, so no stored
//! copy can go stale.

use super::disk::{DiskShortfall, disk_headroom_shortfall};
use super::model::TaskExecutionAdapter;
use crate::session_archive::SCAN_INTERVAL;
use charliebot_store::{StoreError, StoreResult};

/// One held run that still waits, with the text that says why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldRunReason {
  pub session_id: String,
  pub run_id: String,
  pub held_reason: String,
}

/// The cause of a low-disk hold. The free space is rounded down to a tenth, so the shown free space never reads as
/// enough for the shown need: the need is a whole number of tenths, since the reserve is 0.5 GiB per start.
pub(super) fn shortfall_text(shortfall: &DiskShortfall) -> String {
  let free_gib = (shortfall.free_gib * 10.0).floor() / 10.0;
  format!("low disk: {free_gib:.1} GiB free, a start needs {:.1} GiB", shortfall.needed_gib)
}

/// The `held_reason` of a held run `ahead` runs back in queue order: the cause, the held runs ahead, and the time between
/// passes. With room for its start, the run names that it waits for its turn.
pub(super) fn held_reason_text(shortfall: Option<&DiskShortfall>, ahead: usize) -> String {
  let ahead_text = if ahead == 1 { "1 held run ahead".to_string() } else { format!("{ahead} held runs ahead") };
  let interval = format!("checked every {} minutes", SCAN_INTERVAL.as_secs() / 60);
  match shortfall {
    Some(shortfall) => format!("{}; {ahead_text}; {interval}", shortfall_text(shortfall)),
    None => format!("waits for its turn: {ahead_text}; {interval}"),
  }
}

impl TaskExecutionAdapter {
  /// The held runs that still wait, in the order the pass starts them, each with its `held_reason`. The disk check runs
  /// once, and only when a run waits. The read ends no hold and starts none; it prunes the pass starts that ended, as
  /// the pass does before its own check.
  pub fn held_run_reasons(&self) -> StoreResult<Vec<HeldRunReason>> {
    let waiting = self.held_queue()?.waiting;
    if waiting.is_empty() {
      return Ok(Vec::new());
    }
    let cfg = self.features.config.get().map_err(|error| StoreError::new(error.to_string()))?;
    let shortfall = disk_headroom_shortfall(&cfg, self.in_flight_starts()?.len())?;
    Ok(
      waiting
        .into_iter()
        .enumerate()
        .map(|(ahead, (_, session_id, run))| HeldRunReason {
          session_id,
          run_id: run.id,
          held_reason: held_reason_text(shortfall.as_ref(), ahead),
        })
        .collect(),
    )
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_low_disk_hold_names_the_cause_the_numbers_and_the_held_runs_ahead() {
    let shortfall = DiskShortfall { free_gib: 9.6, needed_gib: 10.5 };
    let cause = "low disk: 9.6 GiB free, a start needs 10.5 GiB";
    assert_eq!(held_reason_text(Some(&shortfall), 0), format!("{cause}; 0 held runs ahead; checked every 5 minutes"));
    assert_eq!(held_reason_text(Some(&shortfall), 1), format!("{cause}; 1 held run ahead; checked every 5 minutes"));
    assert_eq!(held_reason_text(Some(&shortfall), 2), format!("{cause}; 2 held runs ahead; checked every 5 minutes"));
  }

  #[test]
  fn a_held_run_with_room_for_its_start_says_it_waits_for_its_turn() {
    assert_eq!(held_reason_text(None, 12), "waits for its turn: 12 held runs ahead; checked every 5 minutes");
  }

  #[test]
  fn the_shown_free_space_stays_below_the_shown_need() {
    let shortfall = DiskShortfall { free_gib: 10.46, needed_gib: 10.5 };
    assert_eq!(shortfall_text(&shortfall), "low disk: 10.4 GiB free, a start needs 10.5 GiB");
  }
}

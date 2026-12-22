//! The `held_reason` of a queued run that a hold keeps: why it waits, the held runs it waits behind, and how often the
//! pass checks. The held-run pass writes it into the wait report, and the session tree, the session's run list and the
//! pending-wake check read it. Each reader builds it here from the queue order, the disk check that the pass uses and
//! the prompt refusals that hold a run, so no stored copy can go stale.

use super::disk::{DiskShortfall, floor_gib, headroom_readings, headroom_shortfall};
use super::model::TaskExecutionAdapter;
use crate::session_archive::SCAN_INTERVAL;
use charliebot_services::held_run_hooks::HeldRunReason;
use charliebot_store::{StoreError, StoreResult};

/// The cause of a low-disk hold, naming the path that lacks room. The free space is rounded down to a tenth, so the
/// shown free space never reads as enough for the shown need: the need is a whole number of tenths, since the reserve
/// is 0.5 GiB per start.
pub(super) fn shortfall_text(shortfall: &DiskShortfall) -> String {
  let free_gib = (shortfall.free_gib * 10.0).floor() / 10.0;
  format!(
    "low disk: {free_gib:.1} GiB free on {}, a start needs {:.1} GiB",
    shortfall.path.display(),
    shortfall.needed_gib
  )
}

fn ahead_text(ahead: usize) -> String {
  if ahead == 1 { "1 held run ahead".to_string() } else { format!("{ahead} held runs ahead") }
}

fn interval_text() -> String {
  format!("checked every {} minutes", SCAN_INTERVAL.as_secs() / 60)
}

/// Whether a held run holds back a later one in the queue. A repository-less script run waits behind no held run and
/// holds none back, so only a pair of standard runs blocks. The pass and the text both decide blocking here.
pub(super) fn blocks(older_script: bool, later_script: bool) -> bool {
  !older_script && !later_script
}

/// The held runs that block a run, counted from the script flags of the runs queued ahead of it, in queue order.
pub(super) fn blocking_count(older_scripts: &[bool], later_script: bool) -> usize {
  older_scripts.iter().filter(|older_script| blocks(**older_script, later_script)).count()
}

/// The queue part of the text: a script run waits for no other run, and a standard run waits behind `ahead` runs.
fn queue_text(repo_less_script: bool, ahead: usize) -> String {
  if repo_less_script { "waits for no other run".to_string() } else { ahead_text(ahead) }
}

/// The `held_reason` of a held run: the cause, its queue position, and the time between passes. With room for its start,
/// a standard run names that it waits for its turn.
pub(super) fn held_reason_text(
  shortfall: Option<&DiskShortfall>,
  repo_less_script: bool,
  ahead: usize,
) -> String {
  let queue = queue_text(repo_less_script, ahead);
  match shortfall {
    Some(shortfall) => format!("{}; {queue}; {}", shortfall_text(shortfall), interval_text()),
    None if repo_less_script => format!("{queue}; {}", interval_text()),
    None => format!("waits for its turn: {queue}; {}", interval_text()),
  }
}

/// The `held_reason` of a held run whose last launch an unreadable prompt document refused while the disk has room. It
/// waits on that document, not on its turn, so the text names the document.
pub(super) fn prompt_held_reason_text(repo_less_script: bool, ahead: usize) -> String {
  format!(
    "prompt document unreadable; {}; {}",
    queue_text(repo_less_script, ahead),
    interval_text()
  )
}

impl TaskExecutionAdapter {
  /// The held runs that still wait, in the order the pass starts them, each with its `held_reason`. The disk is read
  /// once, and only when a run waits. Each run is checked against the floor the pass gives it: the configured one, or
  /// the repository-less script floor. The read ends no hold and starts none; it prunes the pass starts that ended, as
  /// the pass does before its own check.
  pub fn held_run_reasons(&self) -> StoreResult<Vec<HeldRunReason>> {
    let waiting = self.held_queue()?.waiting;
    if waiting.is_empty() {
      return Ok(Vec::new());
    }
    let cfg = self.features.config.get().map_err(|error| StoreError::new(error.to_string()))?;
    let unseen = self.in_flight_starts()?.len();
    let readings = headroom_readings(&cfg, &self.free_disk)?;
    let mut older_scripts = Vec::with_capacity(waiting.len());
    let mut reasons = Vec::with_capacity(waiting.len());
    for (_, session_id, run) in waiting {
      let repo_less_script = self.is_repo_less_script(&session_id, &run)?;
      let ahead = blocking_count(&older_scripts, repo_less_script);
      older_scripts.push(repo_less_script);
      let floor = floor_gib(cfg.server.min_free_disk_gib, repo_less_script);
      let shortfall = headroom_shortfall(&readings, floor, unseen);
      // The pass starts a run with room for its start, unless its last launch found an unreadable prompt document.
      let held_reason =
        if shortfall.is_none() && self.prompt_launch_refusals(&session_id, &run.id) > 0 {
          prompt_held_reason_text(repo_less_script, ahead)
        } else {
          held_reason_text(shortfall.as_ref(), repo_less_script, ahead)
        };
      reasons.push(HeldRunReason { session_id, run_id: run.id, held_reason });
    }
    Ok(reasons)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  const CAUSE: &str = "low disk: 9.6 GiB free on /data, a start needs 10.5 GiB";

  #[test]
  fn a_low_disk_hold_names_the_cause_the_numbers_and_the_held_runs_ahead() {
    let shortfall = DiskShortfall { path: "/data".into(), free_gib: 9.6, needed_gib: 10.5 };
    assert_eq!(
      held_reason_text(Some(&shortfall), false, 0),
      format!("{CAUSE}; 0 held runs ahead; checked every 5 minutes")
    );
    assert_eq!(
      held_reason_text(Some(&shortfall), false, 1),
      format!("{CAUSE}; 1 held run ahead; checked every 5 minutes")
    );
    assert_eq!(
      held_reason_text(Some(&shortfall), false, 2),
      format!("{CAUSE}; 2 held runs ahead; checked every 5 minutes")
    );
  }

  #[test]
  fn a_standard_run_behind_an_older_script_run_counts_no_run_ahead() {
    let shortfall = DiskShortfall { path: "/data".into(), free_gib: 9.6, needed_gib: 10.5 };
    let ahead = blocking_count(&[true], false);
    assert_eq!(
      held_reason_text(Some(&shortfall), false, ahead),
      format!("{CAUSE}; 0 held runs ahead; checked every 5 minutes")
    );
  }

  #[test]
  fn a_standard_run_behind_an_older_standard_run_counts_that_run_ahead() {
    let shortfall = DiskShortfall { path: "/data".into(), free_gib: 9.6, needed_gib: 10.5 };
    let ahead = blocking_count(&[false], false);
    assert_eq!(
      held_reason_text(Some(&shortfall), false, ahead),
      format!("{CAUSE}; 1 held run ahead; checked every 5 minutes")
    );
  }

  #[test]
  fn a_script_run_waits_for_no_other_run_whatever_is_queued_ahead() {
    let shortfall = DiskShortfall { path: "/data".into(), free_gib: 9.6, needed_gib: 10.5 };
    assert_eq!(blocking_count(&[false, false], true), 0);
    assert_eq!(
      held_reason_text(Some(&shortfall), true, blocking_count(&[false, false], true)),
      format!("{CAUSE}; waits for no other run; checked every 5 minutes")
    );
    assert_eq!(held_reason_text(None, true, 0), "waits for no other run; checked every 5 minutes");
  }

  #[test]
  fn a_held_run_with_room_for_its_start_says_it_waits_for_its_turn() {
    assert_eq!(
      held_reason_text(None, false, 12),
      "waits for its turn: 12 held runs ahead; checked every 5 minutes"
    );
  }

  #[test]
  fn a_run_held_by_an_unreadable_prompt_names_the_document_not_its_turn() {
    assert_eq!(
      prompt_held_reason_text(false, 0),
      "prompt document unreadable; 0 held runs ahead; checked every 5 minutes"
    );
    assert_eq!(
      prompt_held_reason_text(false, 1),
      "prompt document unreadable; 1 held run ahead; checked every 5 minutes"
    );
    assert_eq!(
      prompt_held_reason_text(true, 0),
      "prompt document unreadable; waits for no other run; checked every 5 minutes"
    );
  }

  #[test]
  fn only_a_pair_of_standard_runs_blocks() {
    assert!(blocks(false, false));
    assert!(!blocks(true, false), "a script run holds back no standard run");
    assert!(!blocks(false, true), "a script run waits behind no held run");
    assert!(!blocks(true, true));
  }

  #[test]
  fn the_shown_free_space_stays_below_the_shown_need() {
    let shortfall = DiskShortfall { path: "/data".into(), free_gib: 10.46, needed_gib: 10.5 };
    assert_eq!(
      shortfall_text(&shortfall),
      "low disk: 10.4 GiB free on /data, a start needs 10.5 GiB"
    );
  }
}

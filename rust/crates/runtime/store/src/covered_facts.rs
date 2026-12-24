//! The start of a fold over a cached live log: the facts of the history that the fold does not need to visit.
//!
//! A fold over a cached live log needs the facts of the archived events first. The archives of a long-lived manager
//! hold up to a gigabyte, and the control lock is often held during the fold. So the fold starts from the session's
//! fact checkpoint, which holds the facts of every archived event and of the live log's first events. The archives are
//! read only when no checkpoint covers the history. That read is the fact scan, which leaves a checkpoint for the next
//! fold.

use crate::fact_scan::read_log;
use crate::run_facts::RunFacts;
use crate::task_tree::fold_node_facts_from;
use crate::task_tree_state::NodeFacts;
use crate::{Store, StoreResult};
use charliebot_core::off_worker::off_worker;

/// The facts of the archived events and the first `covered` live events.
#[derive(Default)]
pub(crate) struct CoveredFacts {
  pub(crate) facts: NodeFacts,
  pub(crate) runs: RunFacts,
  pub(crate) covered: usize,
}

impl Store {
  /// The facts that a fold over the session's `live_events` cached live events starts from. Without archived events it
  /// is the empty start. `None` when `should_stop` fires.
  pub(crate) fn covered_facts(
    &self,
    session_id: &str,
    archived: usize,
    live_events: usize,
    should_stop: &mut impl FnMut() -> bool,
  ) -> StoreResult<Option<CoveredFacts>> {
    if archived == 0 {
      return Ok(Some(CoveredFacts::default()));
    }
    off_worker(|| {
      if let Some(start) = self.checkpoint_start(session_id, archived, live_events)? {
        return Ok(Some(start));
      }
      if should_stop() {
        return Ok(None);
      }
      if self.scan_live_facts(session_id)?.is_some()
        && let Some(start) = self.checkpoint_start(session_id, archived, live_events)?
      {
        return Ok(Some(start));
      }
      // The log has no checkpoint that ends inside the caller's list: the scan could not write one, or the log moved.
      let Some(archive) = self.load_archive_range_until(session_id, 0, archived, should_stop)?
      else {
        return Ok(None);
      };
      let mut start = CoveredFacts::default();
      let folded = fold_node_facts_from(
        &self.fold_session(session_id),
        &mut start.facts,
        &archive,
        0,
        should_stop,
        Some(&mut start.runs),
      )?;
      Ok(folded.then_some(start))
    })
  }

  /// The start that the session's checkpoint gives, when it covers the history and ends within the caller's list.
  fn checkpoint_start(
    &self,
    session_id: &str,
    archived: usize,
    live_events: usize,
  ) -> StoreResult<Option<CoveredFacts>> {
    let Some(parsed) = self.open_checkpoint(session_id) else { return Ok(None) };
    let covered = parsed.checkpoint.covered;
    let log = read_log(&self.chat_events_path(session_id))?;
    let marks = self.archive_marks(session_id)?;
    if covered > live_events
      || !parsed.checkpoint.covers(log.as_deref().unwrap_or(&[]), archived, &marks)
    {
      return Ok(None);
    }
    #[cfg_attr(not(test), expect(unused_mut))]
    let mut runs = parsed.runs;
    #[cfg(test)]
    {
      // The test-only visit count a whole-history fold accumulates.
      runs.observed_events = archived + covered;
    }
    Ok(Some(CoveredFacts { facts: parsed.facts, runs, covered }))
  }
}

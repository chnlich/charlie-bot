//! The acknowledged inputs of a run's first `run_finished` fact.

use charliebot_core::event_types::{RUN_FINISHED, RUN_ID};

use crate::compact::CompactValue;
use crate::event_types::ChatEvent;
use crate::events::LiveHistory;
use crate::run_records::event_input_ids;
use crate::{Store, StoreResult};

impl Store {
  /// The input ids of the run's first terminal fact, or none when the history holds no such fact.
  ///
  /// The task facts hold the fact's history position, so a cached live log answers with one index. Every manager turn
  /// end asks this under the control lock. A fact in the archives, or a cold log, is found by a scan of the files.
  pub(crate) fn first_finish_input_ids(
    &self,
    session_id: &str,
    run_id: &str,
  ) -> StoreResult<Vec<String>> {
    let finishes = |event: &ChatEvent| {
      event.get("type").and_then(CompactValue::as_str) == Some(RUN_FINISHED)
        && event.get(RUN_ID).and_then(CompactValue::as_str) == Some(run_id)
    };
    let facts = self.node_facts(session_id)?;
    let archived = self.read_archive_offset(session_id)?;
    let position =
      facts.task().ok().and_then(|task| task.run_finish_positions.get(run_id)).copied();
    if let Some(live_position) = position.and_then(|position| position.checked_sub(archived))
      && let LiveHistory::Cached { events, .. } = self.live_history(session_id)?
      && let Some(event) = events.get(live_position).filter(|event| finishes(event))
    {
      return Ok(event_input_ids(event));
    }
    let facts = self.chat_facts_of_types_sync(session_id, &[RUN_FINISHED])?;
    Ok(facts.iter().find(|event| finishes(event)).map(event_input_ids).unwrap_or_default())
  }
}

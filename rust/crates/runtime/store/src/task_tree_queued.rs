//! Whether a queued run can still start: the verdict behind `TaskTreeActivity::has_queued_start`, which keeps a line
//! active while a delegated run waits for its process.

use std::collections::{HashMap, HashSet};

use charliebot_core::event_types;

use crate::compact::CompactValue;
use crate::event_types::SharedChatEvent;
use crate::run_facts::launch_withheld_stop_request_id;
use crate::run_records::{RunKind, RunRecord};
use crate::task_tree::NodeReads;
use crate::task_tree_state::TASK_ANCESTOR_HOP_LIMIT;
use crate::{Store, StoreError, StoreResult};

impl NodeReads<'_> {
  /// The node's open gate for a derivation's queued and withheld runs, read once and kept in `memo`.
  pub(crate) fn node_task_open(
    &mut self,
    session_id: &str,
    memo: &mut Option<bool>,
  ) -> StoreResult<bool> {
    match *memo {
      Some(open) => Ok(open),
      None => {
        let open = self.task_state(session_id)? == "open";
        *memo = Some(open);
        Ok(open)
      }
    }
  }

  /// Whether a strict ancestor of the node reads closed, walking the metadata parent chain. Each ancestor's state is
  /// this pass's [`Self::task_state`], the sealed tail read a tree-index build already paid for every session, so the
  /// walk adds no history read of its own. An ancestor whose metadata is gone answers closed: its queued run cannot
  /// be verified startable.
  pub(crate) fn has_closed_ancestor(&mut self, session_id: &str) -> StoreResult<bool> {
    let mut seen = HashSet::from([session_id.to_string()]);
    let mut current = session_id.to_string();
    for _ in 0..TASK_ANCESTOR_HOP_LIMIT {
      let Some(meta) = self.store.get_session_cached_or_read_sync(&current)? else {
        return Ok(true);
      };
      let Some(parent) = meta.task_parent_id.clone() else {
        return Ok(false);
      };
      if !seen.insert(parent.clone()) {
        return Err(StoreError::conflict(vec![format!("task relation cycle through {parent}")]));
      }
      if self.task_state(&parent)? != "open" {
        return Ok(true);
      }
      current = parent;
    }
    Err(StoreError::conflict(vec![format!(
      "ancestor chain of {session_id} exceeds {TASK_ANCESTOR_HOP_LIMIT} hops"
    )]))
  }
}

impl Store {
  /// Whether a queued run of an open task can still start, the verdict a wake check reads as `has_queued_start`.
  ///
  /// `closed_ancestor` is the caller's once-per-node answer for a strict ancestor that reads closed: such a run is
  /// withheld and stopped at the next dispatch instead of launching, so it does not count. A run another home
  /// launched is never dispatched or reported here, so it does not count either. Of the rest, only a queued manager
  /// turn with no bound input can be void: the dispatcher skips it while no waking input pends, which
  /// [`Store::has_claimable_turn_inputs`] answers once per derivation through `turn_pending`. Every other queued run —
  /// worker, review, iteration, scheduled or sequence-owned — launches through dispatch or its sequence owner, so it
  /// counts without a pending-input read.
  pub(crate) fn queued_run_can_start(
    &self,
    session_id: &str,
    run: &RunRecord,
    closed_ancestor: bool,
    turn_pending: &mut Option<bool>,
  ) -> StoreResult<bool> {
    if self.launched_under_other_home(run)? || closed_ancestor {
      return Ok(false);
    }
    if run.kind != RunKind::ManagerTurn || !run.input_event_ids.is_empty() {
      return Ok(true);
    }
    match *turn_pending {
      Some(pending) => Ok(pending),
      None => {
        let pending = self.has_claimable_turn_inputs(session_id)?;
        *turn_pending = Some(pending);
        Ok(pending)
      }
    }
  }

  /// Whether the session has a pending input that asks for a turn: the batch `Dispatcher::claimable_turn_inputs`
  /// would return non-empty for. The fold's input candidates minus the confirmed and claimed ids, less the deferred
  /// (`no_wake`) and listener-held inputs. Only a queued manager turn's start verdict asks this, so the node state it
  /// reads is already the dispatch path's own memo. A task fold that fails to read answers none: the dispatcher's own
  /// claimable-input read fails the same way, so the run cannot start while it lasts.
  fn has_claimable_turn_inputs(&self, session_id: &str) -> StoreResult<bool> {
    let state = self.node_state(session_id)?;
    let Ok(task) = state.task() else {
      return Ok(false);
    };
    if task.boundary_index.is_none() && task.imported_pending_ids.is_empty() {
      return Ok(false);
    }
    if task.input_candidates.is_empty() {
      return Ok(false);
    }
    // The pending set mirrors `Dispatcher::all_pending_inputs` and `deduplicate_pending_inputs`: the confirmed and
    // claimed ids drop out, and the last candidate of each id wins.
    let runs = &state.runs;
    let mut claimed = HashSet::new();
    for run in self.list_run_records_sync(session_id)? {
      let launched = run.pid.is_some() || runs.terminal_outcome(&run.id)?.is_some();
      let withheld = runs.stop_requested(&run.id, Some(&launch_withheld_stop_request_id(&run.id)));
      if !launched && !withheld && runs.stop_requested(&run.id, None) {
        continue;
      }
      claimed.extend(run.input_event_ids.iter().cloned());
    }
    let mut positions: HashMap<&str, usize> = HashMap::new();
    let mut pending: Vec<&SharedChatEvent> = Vec::new();
    for event in task.input_candidates.iter() {
      let id = event.get("id").and_then(CompactValue::as_str).unwrap_or("None");
      if task.confirmed_input_ids.contains(id) || claimed.contains(id) {
        continue;
      }
      if let Some(&position) = positions.get(id) {
        pending[position] = event;
      } else {
        positions.insert(id, pending.len());
        pending.push(event);
      }
    }
    // `claimable_turn_inputs` then keeps the inputs that ask for a turn and are not held back from a claim.
    Ok(pending.iter().any(|event| {
      event.get(event_types::NO_WAKE).and_then(CompactValue::as_bool) != Some(true)
        && !self.input_held(event.get("id").and_then(CompactValue::as_str).unwrap_or("None"))
    }))
  }
}

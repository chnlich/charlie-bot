//! A cold facts read that starts from the facts already memoized for the log, so it reads only the appended lines.
//!
//! A read under the control lock finds its memo behind the log whenever a line landed since the caller's read outside
//! the lock. The checkpoint would answer it too, but that read parses the whole checkpoint, which grows with the log.

use std::sync::Arc;

use crate::event_types::{FileIdentity, SharedChatEvent};
use crate::fact_scan::{FoldedNodeFacts, scan_line};
use crate::file_scan::open_fact_file;
use crate::history_change::{LiveChange, live_change, suffix_is_whole};
use crate::prompt_change::{PromptScope, newest_prompt_change};
use crate::run_facts::RunFacts;
use crate::scanned_facts::FoldBooking;
use crate::task_tree::fold_appended_history;
use crate::task_tree_state::{CachedNodeFacts, LivePromptChanges, NodeFactsKey};
use crate::{Store, StoreResult, ndjson};

impl Store {
  /// The run facts that let a fold over the cached list `live_events` long start from the file-keyed memo `entry`: a
  /// cold read folded it, and the log was only appended to since, so the list begins with the events it covers.
  pub(crate) fn file_memo_runs(
    &self,
    session_id: &str,
    entry: &CachedNodeFacts,
    archived: usize,
    live_events: usize,
  ) -> StoreResult<Option<RunFacts>> {
    let NodeFactsKey::File(since) = entry.key else { return Ok(None) };
    self.drop_caches_after_sync_failure();
    let current = FileIdentity::read(&self.chat_events_path(session_id))?;
    if entry.archived != archived
      || entry.covered > live_events
      || matches!(live_change(Some(since), current), LiveChange::Replaced)
    {
      return Ok(None);
    }
    Ok(self.memoized_run_facts(session_id, since, entry).map(|runs| runs.as_ref().clone()))
  }

  /// The facts of the log at `identity`: the memoized facts of the same file at a shorter length, folded with the lines
  /// appended since. `None` when no memo of this file and archive extent is held, or the change is not an append.
  pub(crate) fn fold_from_memo(
    &self,
    session_id: &str,
    identity: FileIdentity,
    archived: usize,
  ) -> StoreResult<Option<FoldedNodeFacts>> {
    // Without a checkpoint the scan answers, since it writes one and the refresh sweep only rewrites an existing one.
    if !self.fact_checkpoint_path(session_id).exists() {
      return Ok(None);
    }
    // A failed fsync cuts lines off a log, and later appends can grow it past a memo that folded them.
    self.drop_caches_after_sync_failure();
    let held = self
      .node_facts_cache
      .lock()
      .expect("node facts cache mutex is not poisoned")
      .get(session_id)
      .filter(|entry| entry.archived == archived)
      .cloned();
    let Some(entry) = held else { return Ok(None) };
    let NodeFactsKey::File(since) = entry.key else { return Ok(None) };
    let LiveChange::Appended { floor, end } = live_change(Some(since), Some(identity)) else {
      return Ok(None);
    };
    let Some(runs) = self.memoized_run_facts(session_id, since, &entry) else { return Ok(None) };
    let Some(map) = open_fact_file(&self.chat_events_path(session_id))? else { return Ok(None) };
    if !suffix_is_whole(&map, floor, end) {
      return Ok(None);
    }
    let tail: Vec<SharedChatEvent> =
      ndjson::split_lines_of(&map[floor as usize..end as usize], &scan_line)
        .into_iter()
        .map(Arc::new)
        .collect();
    let prompt_changes = self
      .sealed_prompt_changes
      .lock()
      .expect("sealed prompt changes mutex is not poisoned")
      .get(session_id)
      .filter(|sealed| sealed.identity == since)
      .map(|sealed| LivePromptChanges {
        subtree: newest_prompt_change(&tail, PromptScope::Subtree)
          .or_else(|| sealed.changes.subtree.clone()),
        node: newest_prompt_change(&tail, PromptScope::Node)
          .or_else(|| sealed.changes.node.clone()),
      });
    let mut facts = entry.facts.as_ref().clone();
    let mut runs = runs.as_ref().clone();
    fold_appended_history(
      &self.fold_session(session_id),
      &mut facts,
      &mut runs,
      &tail,
      archived + entry.covered,
    )?;
    Ok(Some(FoldedNodeFacts {
      session_id: session_id.to_string(),
      identity,
      archived,
      covered: entry.covered + tail.len(),
      booking: FoldBooking::Suffix { events: tail.len() as u64 },
      facts: Arc::new(facts),
      runs: Arc::new(runs),
      prompt_changes,
    }))
  }
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use crate::metadata::TaskProfile;
  use crate::task_tree::tests::{create_node, make_store};

  /// A send's replay check and a report's duplicate check rest on these facts, so facts resumed from a memo must
  /// equal the facts of a whole fold.
  #[tokio::test]
  async fn facts_resumed_from_a_memo_equal_the_whole_fold() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let node = create_node(&store, "resumed", None, TaskProfile::Manager).await;
    let append = async |event| store.append_chat_event(&node.id, event).await.unwrap();
    append(json!({"id": "first", "type": "user", "content": "one"})).await;
    store.clear_chat_events_cache(&node.id);
    store.node_facts(&node.id).unwrap();
    append(json!({"id": "report", "type": "child_report", "child_session_id": "c", "child_event_id": "e"})).await;
    append(json!({"id": "done", "type": "run_finished", "run_id": "r", "outcome": "success", "input_event_ids": ["first"]}))
      .await;
    append(json!({"id": "first", "type": "user", "content": "repeated id"})).await;
    let parses = store.history_work().checkpoint_parses;
    let resumed = store.node_facts(&node.id).unwrap();

    assert_eq!(
      store.history_work().checkpoint_parses,
      parses,
      "the memo answers, not the checkpoint"
    );
    let whole = make_store(home.path()).facts_of(&node.id).unwrap();
    let resumed = resumed.task().unwrap();
    assert_eq!(resumed.confirmed_input_ids, whole.confirmed_input_ids);
    assert_eq!(resumed.delivered_reports, whole.delivered_reports);
    assert_eq!(resumed.events_by_id.len(), whole.events_by_id.len());
  }
}

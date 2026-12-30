//! A cold facts read that starts from the facts already memoized for the log, so it reads only the appended lines.
//!
//! A read under the control lock finds its memo behind the log whenever a line landed since the caller's read outside
//! the lock. The checkpoint would answer it too, but that read parses the whole checkpoint, which grows with the log.

use std::sync::Arc;

use crate::event_types::{FileIdentity, SharedChatEvent};
use crate::events::LiveHistory;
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

  /// Whether the session's node facts and run facts are answered from memory: by the memos as they are, or by the
  /// memos and the lines appended since. Reads no log and no checkpoint, so a holder of the control lock asks it.
  pub(crate) fn facts_in_memory(&self, session_id: &str) -> StoreResult<bool> {
    self.drop_caches_after_sync_failure();
    let history = self.live_history(session_id)?;
    let archived = self.read_archive_offset(session_id)?;
    let held = self
      .node_facts_cache
      .lock()
      .expect("node facts cache mutex is not poisoned")
      .get(session_id)
      .filter(|entry| entry.archived == archived)
      .cloned();
    let Some(entry) = held else { return Ok(false) };
    Ok(match (history, entry.key) {
      (LiveHistory::Cached { generation, identity, events, .. }, key) => {
        entry.covered <= events.len()
          && match key {
            NodeFactsKey::Cached { generation: folded, covered } => {
              folded == generation
                && covered == entry.covered
                && self
                  .run_facts_memo
                  .lock()
                  .expect("run facts memo mutex is not poisoned")
                  .get(&identity)
                  .is_some()
            }
            NodeFactsKey::File(since) => {
              let current = FileIdentity::read(&self.chat_events_path(session_id))?;
              !matches!(live_change(Some(since), current), LiveChange::Replaced)
                && self.memoized_run_facts(session_id, since, &entry).is_some()
            }
          }
      }
      (LiveHistory::Cold(Some(identity)), NodeFactsKey::File(since)) => {
        let answered = if since == identity {
          self.sealed_state_version(session_id, identity, archived).is_some()
        } else {
          // [`Store::fold_from_memo`] folds the appended lines onto the memo only for a session with a checkpoint.
          matches!(live_change(Some(since), Some(identity)), LiveChange::Appended { .. })
            && self.fact_checkpoint_path(session_id).exists()
        };
        answered && self.memoized_run_facts(session_id, since, &entry).is_some()
      }
      (LiveHistory::Cold(_), _) => false,
    })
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
  use std::sync::Arc;
  use std::sync::atomic::{AtomicBool, Ordering};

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

  /// A read under the control lock that finds a line landed since the facts were folded appends it to them. It must not
  /// copy the facts of the history, which would hold every other session for as long as that history is large.
  #[tokio::test]
  async fn a_locked_read_after_an_appended_line_copies_no_covered_fact() {
    // An agent start reads the parent's state; the close of a worker asks the parent for its report. Each runs with the
    // parent's events parsed in memory and without.
    for (start, parsed) in [(true, false), (true, true), (false, false), (false, true)] {
      let home = tempfile::tempdir().unwrap();
      let store = make_store(home.path());
      let parent = create_node(&store, "parent", None, TaskProfile::Manager).await;
      let append = async |id: &str| {
        let event = json!({"id": id, "type": "user", "content": "x"});
        store.append_chat_event(&parent.id, event).await.unwrap()
      };
      // Enough lines that the first one is far from the collection chunk an appended line copies. They are written in
      // one call: an append apiece costs more than the test's time limit.
      let history = (0..200)
        .map(|index| {
          format!("{}\n", json!({"id": format!("e{index}"), "type": "user", "content": "x"}))
        })
        .collect::<String>();
      std::fs::write(store.chat_events_path(&parent.id), history).unwrap();
      store.clear_chat_events_cache(&parent.id);
      if parsed {
        store.load_chat_events_shared_sync(&parent.id).unwrap();
      }
      let before = store.node_facts(&parent.id).unwrap();
      let covered = Arc::clone(before.task().unwrap().events_by_id.get("e0").unwrap());
      append("landed").await;
      if parsed {
        store.load_chat_events_shared_sync(&parent.id).unwrap();
      }
      let references = Arc::strong_count(&covered);

      if start {
        create_node(&store, "child", Some(&parent.id), TaskProfile::Worker).await;
      } else {
        let guard = store.control_lock().await;
        assert!(store.stored_event_present_sync(&parent.id, "landed").unwrap());
        guard.release().await.unwrap();
      }

      let after = store.node_facts(&parent.id).unwrap();
      assert!(after.task().unwrap().events_by_id.contains_key("landed"));
      assert_eq!(Arc::strong_count(&covered), references, "start={start} parsed={parsed}");
    }
  }

  /// However the facts are lost between their preparation and the control lock, the holder's read under the lock reads
  /// no history from its start.
  #[tokio::test]
  async fn facts_lost_before_the_control_lock_are_made_ready_again_outside_it() {
    #[derive(Clone, Copy, Debug)]
    enum Loss {
      Memo,
      ParsedLog,
      ReplacedLog,
    }
    for loss in [Loss::Memo, Loss::ParsedLog, Loss::ReplacedLog] {
      let home = tempfile::tempdir().unwrap();
      let store = make_store(home.path());
      let node = create_node(&store, "lost", None, TaskProfile::Manager).await;
      for index in 0..10 {
        let event = json!({"id": format!("e{index}"), "type": "user", "content": "x"});
        store.append_chat_event(&node.id, event).await.unwrap();
      }
      store.load_chat_events_shared_sync(&node.id).unwrap();
      let (id, lost) = (node.id.clone(), AtomicBool::new(false));
      store.set_warm_lock_hook_for_test(move |store| {
        if lost.swap(true, Ordering::Relaxed) {
          return;
        }
        match loss {
          Loss::Memo => store.drop_node_facts_for_test(&id),
          Loss::ParsedLog => store.clear_chat_events_cache(&id),
          Loss::ReplacedLog => {
            let path = store.chat_events_path(&id);
            let copy = path.with_extension("copy");
            std::fs::copy(&path, &copy).unwrap();
            std::fs::rename(&copy, &path).unwrap();
            store.clear_chat_events_cache(&id);
          }
        }
      });
      let guard = store.control_lock_with_facts(&[&node.id]).await.unwrap();
      let before = store.history_work();
      assert!(store.stored_event_present_sync(&node.id, "e9").unwrap());
      store.node_state(&node.id).unwrap();
      let after = store.history_work();
      assert_eq!(
        (after.full_folds, after.checkpoint_parses, after.file_reads),
        (before.full_folds, before.checkpoint_parses, before.file_reads),
        "{loss:?}"
      );
      guard.release().await.unwrap();
    }
  }
}

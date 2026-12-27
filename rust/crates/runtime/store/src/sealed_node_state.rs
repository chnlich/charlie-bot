//! Sealed and checkpointed node-state lookups over the store's fact memos.

use std::sync::Arc;

use charliebot_core::off_worker::off_worker;

use crate::Store;
use crate::StoreResult;
use crate::event_types::FileIdentity;
use crate::fact_scan::VersionedFacts;
use crate::task_tree_state::NodeFactsKey;

impl Store {
  /// The version, facts and run facts memoized for `identity` at `archived`, when the memos hold all three. Each is
  /// matched to that history, so an entry that another thread replaced for another history answers nothing.
  pub(crate) fn sealed_node_state(
    &self,
    session_id: &str,
    identity: FileIdentity,
    archived: usize,
  ) -> Option<VersionedFacts> {
    let version = self.sealed_state_version(session_id, identity, archived)?;
    let entry = self
      .node_facts_cache
      .lock()
      .expect("node facts cache mutex is not poisoned")
      .get(session_id)
      .filter(|entry| entry.key == NodeFactsKey::File(identity) && entry.archived == archived)
      .cloned()?;
    let listed = self
      .run_facts_memo
      .lock()
      .expect("run facts memo mutex is not poisoned")
      .get(&entry.list_identity)
      .filter(|cached| cached.covered == entry.covered)
      .map(|cached| cached.facts);
    let runs = listed.or_else(|| {
      self
        .run_facts_by_session
        .lock()
        .expect("run facts by session mutex is not poisoned")
        .get(session_id)
        .filter(|cached| cached.identity == Some(identity))
        .map(|cached| Arc::clone(&cached.facts))
    })?;
    Some((version, entry.facts, runs))
  }

  /// The state version, facts and run facts of one checkpoint fold, memoized as [`Store::checkpoint_facts_until`] does.
  /// All three come from the fold, so another thread that changes the memo meanwhile does not reach this answer.
  pub(crate) fn checkpoint_state(
    &self,
    session_id: &str,
    identity: FileIdentity,
    archived: usize,
  ) -> StoreResult<Option<VersionedFacts>> {
    off_worker(|| {
      let Some(folded) =
        self.fold_from_checkpoint(session_id, identity, archived, &mut || false)?
      else {
        return Ok(None);
      };
      let (facts, runs) = (Arc::clone(&folded.facts), Arc::clone(&folded.runs));
      Ok(Some((self.insert_facts(folded), facts, runs)))
    })
  }
}

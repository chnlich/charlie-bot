//! The title phase of a sidebar search: the sessions whose name holds the query, answered from memory.
//!
//! The full answer lists these same rows first and then sweeps the chat files for the body matches. This phase
//! reads no chat file, so the route can answer it while a sweep is still running or blocked.

use std::cmp::Reverse;
use std::sync::{Arc, Mutex};

use charliebot_store::metadata::{SessionMetadata, SessionStatus};
use charliebot_store::{Store, StoreResult};

use super::{SEARCH_MEMOS, SEARCH_RESULT_LIMIT, SearchMemos};

/// The title rows of `query`, newest first, capped as the full answer caps its title group. A blank query lists the
/// active sessions, as the full answer does.
pub(crate) fn search_titles(store: &Store, query: &str) -> StoreResult<Vec<Arc<SessionMetadata>>> {
  search_titles_with_memos(store, query, &SEARCH_MEMOS)
}

fn search_titles_with_memos(
  store: &Store,
  query: &str,
  memos: &Mutex<SearchMemos>,
) -> StoreResult<Vec<Arc<SessionMetadata>>> {
  if query.trim().is_empty() {
    return Ok(store.list_sessions(Some(SessionStatus::Active), None, None)?.rows);
  }
  let needle = query.to_lowercase();
  let sessions_dir = store.config().sessions_dir();
  let (all, _) = store.load_session_metas_snapshot_versioned(None)?;
  let work = memos.lock().expect("session search memo mutex is not poisoned").corpus_work(
    &all,
    &sessions_dir,
    store,
  );
  let mut names: Vec<&Arc<SessionMetadata>> = all
    .iter()
    .enumerate()
    .filter(|(row, _)| work.lowered_names[*row].contains(&needle))
    .map(|(_, meta)| meta)
    .collect();
  names.sort_by_key(|meta| Reverse(meta.updated_at));
  names.truncate(SEARCH_RESULT_LIMIT);
  Ok(names.into_iter().map(Arc::clone).collect())
}

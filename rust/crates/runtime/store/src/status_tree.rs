//! The status page's task subtree. A node's open or closed state is [`Store::task_state_for_tree_index`], the verdict
//! the task tree reads: the walk needs no other fact of a node, and the full fact fold of every node of a large
//! subtree takes seconds after a restart.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use charliebot_core::parallel_walk;

use crate::metadata::{SessionMetadata, SessionStatus};
use crate::task_tree::{archived_with, descendant_ids_until};
use crate::task_tree_state::{TASK_ANCESTOR_HOP_LIMIT, TaskState, TreeIndex, index_meta};
use crate::{Store, StoreError, StoreResult};

impl Store {
  /// The direct children and open descendants, in the task index's order, using each node's lifecycle state. The third
  /// value is the node whose task state archives `session_id`: itself when its own task is not open, else its nearest
  /// ancestor whose task is not open, else None.
  #[allow(clippy::type_complexity)]
  pub fn status_subtree(
    &self,
    session_id: &str,
  ) -> StoreResult<(Vec<String>, Vec<SessionMetadata>, Option<SessionMetadata>)> {
    let (rows, _) = self.load_session_metas_snapshot_versioned(None)?;
    let metas: HashMap<String, Arc<SessionMetadata>> =
      rows.iter().map(|meta| (meta.id.clone(), Arc::clone(meta))).collect();
    if !metas.contains_key(session_id) {
      return Err(StoreError::not_found(format!("task {session_id} not found")));
    }
    let mut children: HashMap<Option<String>, Vec<String>> = HashMap::new();
    for (id, meta) in &metas {
      children.entry(meta.task_parent_id.clone()).or_default().push(id.clone());
    }
    for child_ids in children.values_mut() {
      child_ids.sort_by(|left, right| {
        metas[left].created_at.cmp(&metas[right].created_at).then_with(|| left.cmp(right))
      });
    }
    let index = TreeIndex {
      metas,
      children,
      revision: String::new(),
      derived_archived_ids: Arc::new(Vec::new()),
      archive_by_id: HashMap::new(),
      build_id: 0,
      inputs: Vec::new(),
      structural_lines: HashMap::new(),
    };
    let mut never_stop = || false;
    let mut archive_memo = HashMap::new();
    let mut task_states = self.read_status_states_ahead(&index, session_id);
    let mut state_of = |id: &str| {
      if let Some(state) = task_states.get(id) {
        return Ok(state.clone());
      }
      let state = self.task_state_for_tree_index(id)?;
      task_states.insert(id.to_string(), state.clone());
      Ok(state)
    };
    let mut closed = None;
    let mut node = index.metas.get(session_id);
    for _ in 0..TASK_ANCESTOR_HOP_LIMIT {
      let Some(meta) = node else { break };
      if state_of(&meta.id)? != "open" {
        closed = Some(SessionMetadata::clone(meta));
        break;
      }
      node = meta.task_parent_id.as_ref().and_then(|parent_id| index.metas.get(parent_id));
    }
    let mut is_archived = |id: &str| archived_with(&index, id, &mut archive_memo, &mut state_of);
    let descendants = descendant_ids_until(&index, session_id, &mut is_archived, &mut never_stop)?
      .expect("the no-stop status subtree walk completes");
    let children = index.children.get(&Some(session_id.to_string())).cloned().unwrap_or_default();
    let mut open = Vec::new();
    for descendant_id in descendants {
      let meta = index_meta(&index, &descendant_id)?;
      if meta.status == SessionStatus::Archived || is_archived(&descendant_id)? {
        continue;
      }
      open.push(meta.clone());
    }
    Ok((children, open, closed))
  }

  /// The task states of the session, its ancestors and its descendants, read across threads. Each read stats its
  /// node's log, and one thread spends hundreds of milliseconds on a subtree of thousands of nodes.
  ///
  /// A state that fails to read is left out: the walk reads it again if its answer depends on it, and raises then.
  fn read_status_states_ahead(
    &self,
    index: &TreeIndex,
    session_id: &str,
  ) -> HashMap<String, TaskState> {
    let mut ids = Vec::new();
    let mut seen = HashSet::new();
    let mut node = index.metas.get(session_id);
    for _ in 0..TASK_ANCESTOR_HOP_LIMIT {
      let Some(meta) = node else { break };
      seen.insert(meta.id.as_str());
      ids.push(meta.id.as_str());
      node = meta.task_parent_id.as_ref().and_then(|parent_id| index.metas.get(parent_id));
    }
    let mut stack = vec![session_id];
    while let Some(parent_id) = stack.pop() {
      for child_id in index.children.get(&Some(parent_id.to_string())).into_iter().flatten() {
        if seen.insert(child_id) {
          ids.push(child_id);
          stack.push(child_id);
        }
      }
    }
    let states = parallel_walk::map_until_around(&ids, &|| false, &|work| work(), |id| {
      self.task_state_for_tree_index(id)
    })
    .expect("the no-stop state read completes");
    ids
      .into_iter()
      .zip(states)
      .filter_map(|(id, state)| state.ok().map(|state| (id.to_string(), state)))
      .collect()
  }
}

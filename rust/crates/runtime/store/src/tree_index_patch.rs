//! Single-session incremental patching of the task-tree index.
//!
//! A single-session mutation marks its session dirty in the index cache's slot instead of clearing the cache. A reader
//! then merges each dirty session into the cached index. The merge reads the session's fresh values with the slot's
//! mutex released, then applies them to the index under the mutex in memory only. Merges lead through the flight, so one
//! merge runs at a time, and a reader that finds no merge in flight sees every mark that landed before its read.
//!
//! Lock order: the slot's mutex is never held across disk IO, and it is never nested with the flight's mutex. A merge
//! holds the flight as its leader and takes the slot only for short critical sections.
//!
//! A renewal of a stale snapshot merges the sessions an external edit moved into a copy; see `tree_index_renew`.

use std::cmp::Ordering as CmpOrdering;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::event_types::FileIdentity;
use crate::metadata::{SessionMetadata, SessionStatus};
use crate::path_error;
use crate::request_probe::Lap;
use crate::task_tree::{PatchTask, read_tree_input};
use crate::task_tree_state::{
  TASK_ANCESTOR_HOP_LIMIT, TreeIndex, TreeIndexInput, revision_of, structural_line,
};
use crate::{Store, StoreError, StoreResult};

/// One dirty session's values read from disk: what a merge applies to the cached index.
struct SessionRefresh {
  session_id: String,
  /// The session's index input, or None when its directory is gone.
  input: Option<TreeIndexInput>,
  /// The session's metadata and task state. None when the directory is gone or holds no metadata.
  present: Option<(Arc<SessionMetadata>, String)>,
}

impl Store {
  /// Mark one session's cached entry stale. A reader patches it in before the index is returned.
  ///
  /// With the switch off, the whole cached index is cleared, as before the patch.
  pub fn invalidate_tree_index_session(&self, session_id: &str) {
    if !self.incremental_tree_index {
      self.invalidate_tree_index_for("session_write_with_patch_off");
      return;
    }
    self
      .task_tree_index
      .lock()
      .expect("task tree index mutex is not poisoned")
      .dirty_tree_sessions
      .insert(session_id.to_string());
  }

  /// Refresh a session's file identities after an in-process write that moves no index field.
  ///
  /// The TTL check compares both identities with the disk. Without this refresh, an in-process metadata or history write
  /// would look like an external edit, and its renewal would merge the session as if another process had written it. A
  /// session the cached inputs lack is marked dirty instead.
  pub fn refresh_tree_index_input(&self, session_id: &str) -> StoreResult<()> {
    let sessions_dir = self.cfg.sessions_dir();
    let dir = open_sessions_dir(&sessions_dir)?;
    let input = read_tree_input(&dir, session_id, &mut Vec::with_capacity(96))?;
    let mut guard = self.task_tree_index.lock().expect("task tree index mutex is not poisoned");
    let slot = &mut *guard;
    let Some(cached) = slot.cached.as_mut() else {
      slot.dirty_tree_sessions.insert(session_id.to_string());
      return Ok(());
    };
    match cached.index.inputs.binary_search_by(|entry| entry.session_id.as_str().cmp(session_id)) {
      Ok(at) => {
        let entry = &mut Arc::make_mut(&mut cached.index).inputs[at];
        entry.metadata = input.metadata;
        entry.history = input.history;
      }
      Err(_) => {
        slot.dirty_tree_sessions.insert(session_id.to_string());
      }
    }
    Ok(())
  }

  /// Read the current metadata set for permanent-delete reference checks without rebuilding the task-tree index.
  pub(crate) fn fresh_session_metas(&self) -> StoreResult<HashMap<String, SessionMetadata>> {
    let sessions_dir = self.cfg.sessions_dir();
    let names = crate::task_tree::session_dir_names(&sessions_dir)?;
    let mut metas = HashMap::with_capacity(names.len());
    for session_id in names {
      if let Some(meta) = self.read_metadata_fresh(&session_id)? {
        metas.insert(session_id, meta);
      }
    }
    Ok(metas)
  }

  /// Prepare the index and invalidation choices for one task patch.
  pub(crate) fn prepare_task_patch_index(
    &self,
    session_id: &str,
    patch: &PatchTask,
    agent_scope: bool,
  ) -> StoreResult<(Option<Arc<TreeIndex>>, bool, bool)> {
    let index_fields_changed =
      patch.name.is_some() || patch.profile.is_some() || patch.task_parent_id.is_some();
    let prompt_change_requested = patch.subtree_prompt.is_some() || patch.node_prompt.is_some();
    let needs_index = agent_scope || patch.profile.is_some() || patch.task_parent_id.is_some();
    let index = if needs_index {
      self.invalidate_tree_index_session(session_id);
      Some(self.tree_index()?)
    } else {
      None
    };
    Ok((index, index_fields_changed, prompt_change_requested))
  }

  /// Direct children from one fresh metadata snapshot, in the task index's `(created_at, id)` order.
  pub(crate) fn session_children_from_metas(
    &self,
    metas: &HashMap<String, SessionMetadata>,
    parent_id: &str,
  ) -> Vec<String> {
    let mut children: Vec<String> = metas
      .iter()
      .filter(|(_, meta)| meta.task_parent_id.as_deref() == Some(parent_id))
      .map(|(id, _)| id.clone())
      .collect();
    children.sort_by(|left, right| {
      metas[left].created_at.cmp(&metas[right].created_at).then_with(|| left.cmp(right))
    });
    children
  }

  /// Whether a session is archived, counting an archived ancestor, read fresh from disk.
  ///
  /// The chain walk reads each node's metadata and task state. It never touches the index, so a caller on a hot path
  /// neither clears nor rebuilds it. The walk stops at the same hop limit and cycle test as the index's own chain walk.
  pub fn archived_of_fresh(&self, session_id: &str) -> StoreResult<bool> {
    self.archived_of_fresh_with_hop_limit(session_id, TASK_ANCESTOR_HOP_LIMIT)
  }

  fn archived_of_fresh_with_hop_limit(
    &self,
    session_id: &str,
    hop_limit: usize,
  ) -> StoreResult<bool> {
    let mut seen = HashSet::from([session_id.to_string()]);
    let mut current = session_id.to_string();
    let mut meta = self
      .read_metadata_fresh(&current)?
      .ok_or_else(|| StoreError::not_found(format!("task {current} not found")))?;
    let mut ancestors = 0;
    let mut archived = false;
    loop {
      archived |= self.task_state_for_tree_index(&current)? != "open";
      let Some(parent) = meta.task_parent_id else { return Ok(archived) };
      if !seen.insert(parent.clone()) {
        return Err(StoreError::conflict(vec![format!("task relation cycle through {parent}")]));
      }
      ancestors += 1;
      if ancestors > hop_limit {
        return Err(StoreError::conflict(vec![format!(
          "ancestor chain of {session_id} exceeds {hop_limit} hops"
        )]));
      }
      meta = self
        .read_metadata_fresh(&parent)?
        .ok_or_else(|| StoreError::not_found(format!("task {parent} not found")))?;
      current = parent;
    }
  }

  /// Merge every pending dirty session into the cached index at `generation`. Returns false when `should_stop` ends a
  /// wait for another leader first.
  pub(crate) fn patch_pending_tree_sessions(
    &self,
    generation: u64,
    should_stop: &mut impl FnMut() -> bool,
  ) -> StoreResult<bool> {
    while self.has_pending_tree_sessions(generation) {
      match self.tree_index_flight.try_begin() {
        Some(leader) => {
          let merged = self.merge_dirty_tree_sessions(generation);
          drop(leader);
          merged?;
        }
        None => {
          if !self.tree_index_flight.wait_idle(should_stop) {
            return Ok(false);
          }
        }
      }
    }
    Ok(true)
  }

  /// The cached index at `generation`, when the cache still holds that generation.
  pub(crate) fn cached_tree_index_at(&self, generation: u64) -> Option<Arc<TreeIndex>> {
    let guard = self.task_tree_index.lock().expect("task tree index mutex is not poisoned");
    guard
      .cached
      .as_ref()
      .filter(|cached| cached.generation == generation)
      .map(|cached| Arc::clone(&cached.index))
  }

  /// Put back marks that a merge could not read, so a later read can retry them.
  pub(crate) fn restore_dirty_tree_sessions(&self, sessions: HashSet<String>) {
    let mut guard = self.task_tree_index.lock().expect("task tree index mutex is not poisoned");
    guard.merging_tree_sessions.clear();
    guard.dirty_tree_sessions.extend(sessions);
  }

  fn has_pending_tree_sessions(&self, generation: u64) -> bool {
    let guard = self.task_tree_index.lock().expect("task tree index mutex is not poisoned");
    guard.has_pending_marks()
      && guard.cached.as_ref().is_some_and(|cached| cached.generation == generation)
  }

  /// Apply the pending marks to the cached index until none is pending. The caller leads the flight.
  ///
  /// A mark moves from `dirty` to `merging` when the merge takes it, and leaves `merging` in the lock that applies it.
  /// A reader that finds a mark in either set waits for the flight, so it never serves the snapshot without the session.
  fn merge_dirty_tree_sessions(&self, generation: u64) -> StoreResult<()> {
    let _lap = Lap::start(|probe| &mut probe.tree_patch_merge);
    loop {
      let dirty = {
        let mut guard = self.task_tree_index.lock().expect("task tree index mutex is not poisoned");
        let slot = &mut *guard;
        if !slot.has_pending_marks()
          || !slot.cached.as_ref().is_some_and(|cached| cached.generation == generation)
        {
          return Ok(());
        }
        // Marks that an earlier merge took and did not apply are taken again with the new ones.
        let mut taken = std::mem::take(&mut slot.dirty_tree_sessions);
        taken.extend(std::mem::take(&mut slot.merging_tree_sessions));
        slot.merging_tree_sessions = taken.clone();
        taken
      };
      #[cfg(test)]
      self.tree_index_flight.run_merge_hook();
      let refreshes = match self.read_session_refreshes(&dirty) {
        Ok(refreshes) => refreshes,
        Err(error) => {
          self.restore_dirty_tree_sessions(dirty);
          return Err(error);
        }
      };
      let build_id = self.next_tree_index_build_id.fetch_add(1, Ordering::Relaxed);
      let patched = {
        let mut guard = self.task_tree_index.lock().expect("task tree index mutex is not poisoned");
        let slot = &mut *guard;
        slot.merging_tree_sessions.clear();
        let Some(cached) = slot.cached.as_mut().filter(|cached| cached.generation == generation)
        else {
          // The generation moved during the read. A retained snapshot still owes these marks, so they go back to dirty.
          slot.dirty_tree_sessions.extend(dirty);
          return Ok(());
        };
        apply_session_refreshes(Arc::make_mut(&mut cached.index), refreshes, build_id)
      };
      if !patched {
        // The index cannot hold this change in place, so the next read builds it again and surfaces any error there.
        self.discard_tree_index("patch_declined");
        return Ok(());
      }
    }
  }

  /// A copy of `base` with each session in `sessions` read from disk and applied to it. No lock is held while the
  /// sessions are read. None when the copy cannot hold the change in place, so the caller builds the index.
  pub(crate) fn merged_copy_of_sessions(
    &self,
    base: &TreeIndex,
    sessions: &HashSet<String>,
  ) -> StoreResult<Option<TreeIndex>> {
    let _lap = Lap::start(|probe| &mut probe.tree_patch_merge);
    let refreshes = self.read_session_refreshes(sessions)?;
    let mut index = base.clone();
    let build_id = self.next_tree_index_build_id.fetch_add(1, Ordering::Relaxed);
    Ok(apply_session_refreshes(&mut index, refreshes, build_id).then_some(index))
  }

  /// Read each dirty session's fresh values from disk, in session-id order. No lock is held here.
  fn read_session_refreshes(&self, dirty: &HashSet<String>) -> StoreResult<Vec<SessionRefresh>> {
    let mut ids: Vec<&String> = dirty.iter().collect();
    ids.sort();
    let sessions_dir = self.cfg.sessions_dir();
    let dir = open_sessions_dir(&sessions_dir)?;
    let mut relative = Vec::with_capacity(96);
    let mut refreshes = Vec::with_capacity(ids.len());
    for session_id in ids {
      if FileIdentity::read(&sessions_dir.join(session_id))?.is_none() {
        refreshes.push(SessionRefresh {
          session_id: session_id.clone(),
          input: None,
          present: None,
        });
        continue;
      }
      let input = read_tree_input(&dir, session_id, &mut relative)?;
      let present = match self.read_metadata_fresh(session_id)? {
        Some(meta) => {
          let task_state = self.task_state_for_tree_index(session_id)?;
          Some((Arc::new(meta), task_state))
        }
        None => None,
      };
      refreshes.push(SessionRefresh {
        session_id: session_id.clone(),
        input: Some(input),
        present,
      });
    }
    Ok(refreshes)
  }
}

fn open_sessions_dir(sessions_dir: &Path) -> StoreResult<File> {
  File::open(sessions_dir).map_err(|error| path_error(sessions_dir, error))
}

/// Apply the refreshed sessions to `index` in memory, and report whether the index holds the change in place.
///
/// The index stays the one a cold build would produce from the same inputs. A removed session that still has children,
/// a chain with a missing parent, a cycle and an overlong chain each report false, so the caller rebuilds the index and
/// takes the verdict a cold build reaches, a fresh snapshot or an error.
fn apply_session_refreshes(
  index: &mut TreeIndex,
  refreshes: Vec<SessionRefresh>,
  build_id: u64,
) -> bool {
  let mut present = Vec::new();
  let mut removed = Vec::new();
  let mut refreshed_states = HashMap::new();
  for refresh in refreshes {
    detach_session(index, &refresh.session_id);
    upsert_input(&mut index.inputs, &refresh.session_id, refresh.input);
    match refresh.present {
      Some((meta, task_state)) => {
        attach_session(index, &refresh.session_id, meta);
        refreshed_states.insert(refresh.session_id.clone(), task_state);
        present.push(refresh.session_id);
      }
      None => removed.push(refresh.session_id),
    }
  }
  for session_id in &removed {
    if index.children.get(&Some(session_id.clone())).is_some_and(|children| !children.is_empty()) {
      return false;
    }
  }
  // Every session whose chain the change can reach: the sessions that remain, and all their descendants. A node
  // outside this set keeps its archive state, because no changed node is among its ancestors.
  let mut closure: HashSet<String> = HashSet::new();
  let mut stack = present.clone();
  while let Some(node) = stack.pop() {
    if !closure.insert(node.clone()) {
      continue;
    }
    if let Some(children) = index.children.get(&Some(node.clone())) {
      stack.extend(children.iter().cloned());
    }
  }
  let mut memo = HashMap::new();
  let mut archived_now = Vec::with_capacity(closure.len());
  for node in &closure {
    let Some(archived) = archived_in_patch(index, node, &closure, &refreshed_states, &mut memo)
    else {
      return false;
    };
    archived_now.push((node.clone(), archived));
  }

  for session_id in &removed {
    index.archive_by_id.remove(session_id);
    index.structural_lines.remove(session_id);
    if let Ok(at) = index.derived_archived_ids.binary_search(session_id) {
      Arc::make_mut(&mut index.derived_archived_ids).remove(at);
    }
  }
  for (node, archived) in archived_now {
    let meta = Arc::clone(&index.metas[&node]);
    let task_state = refreshed_states
      .get(&node)
      .map(String::as_str)
      .or_else(|| indexed_task_state(index, &node))
      .expect("every indexed session has a structural task state")
      .to_string();
    let keep = meta.status != SessionStatus::Archived && archived;
    let derived = Arc::make_mut(&mut index.derived_archived_ids);
    match (derived.binary_search(&node), keep) {
      (Ok(at), false) => {
        derived.remove(at);
      }
      (Err(at), true) => derived.insert(at, node.clone()),
      _ => {}
    }
    index.structural_lines.insert(node.clone(), structural_line(&meta, &task_state, archived));
    index.archive_by_id.insert(node, archived);
  }
  index.revision = revision_of(&index.structural_lines);
  index.build_id = build_id;
  true
}

/// Remove a session from the metadata map and from its parent's child list. An emptied list leaves the map, as a cold
/// build leaves it.
fn detach_session(index: &mut TreeIndex, session_id: &str) {
  let Some(old) = index.metas.remove(session_id) else { return };
  if let Some(siblings) = index.children.get_mut(&old.task_parent_id) {
    siblings.retain(|sibling| sibling.as_str() != session_id);
    if siblings.is_empty() {
      index.children.remove(&old.task_parent_id);
    }
  }
}

/// Add a session to the metadata map and to its parent's child list, at its `(created_at, id)` position.
fn attach_session(index: &mut TreeIndex, session_id: &str, meta: Arc<SessionMetadata>) {
  let metas = &index.metas;
  let siblings = index.children.entry(meta.task_parent_id.clone()).or_default();
  let at = siblings.partition_point(|sibling| {
    let sibling_meta = &metas[sibling];
    sibling_meta.created_at.cmp(&meta.created_at).then_with(|| sibling.as_str().cmp(session_id))
      == CmpOrdering::Less
  });
  siblings.insert(at, session_id.to_string());
  index.metas.insert(session_id.to_string(), meta);
}

/// Insert, replace or drop a session's input so the list stays sorted by session id.
fn upsert_input(inputs: &mut Vec<TreeIndexInput>, session_id: &str, input: Option<TreeIndexInput>) {
  match (inputs.binary_search_by(|entry| entry.session_id.as_str().cmp(session_id)), input) {
    (Ok(at), Some(input)) => inputs[at] = input,
    (Ok(at), None) => {
      inputs.remove(at);
    }
    (Err(at), Some(input)) => inputs.insert(at, input),
    (Err(_), None) => {}
  }
}

/// Whether a node is archived, counting an archived ancestor, for a node of the closure. A node outside the closure
/// answers with its archive state the index already holds. None when the chain is broken, cyclic or overlong.
fn archived_in_patch(
  index: &TreeIndex,
  session_id: &str,
  closure: &HashSet<String>,
  refreshed_states: &HashMap<String, String>,
  memo: &mut HashMap<String, bool>,
) -> Option<bool> {
  let mut chain: Vec<&str> = Vec::new();
  let mut current = session_id;
  let mut inherited = loop {
    if let Some(&known) = memo.get(current) {
      break known;
    }
    if !closure.contains(current) {
      break *index.archive_by_id.get(current)?;
    }
    if chain.len() > TASK_ANCESTOR_HOP_LIMIT {
      return None;
    }
    chain.push(current);
    match index.metas.get(current)?.task_parent_id.as_deref() {
      Some(parent) => current = parent,
      None => break false,
    }
  };
  let nodes_root_first = chain.into_iter().rev();
  for node in nodes_root_first {
    let task_state =
      refreshed_states.get(node).map(String::as_str).or_else(|| indexed_task_state(index, node))?;
    inherited = inherited || task_state != "open";
    memo.insert(node.to_string(), inherited);
  }
  Some(inherited)
}

/// Read one indexed task state from the structural line using the known metadata prefix. The state itself may contain
/// `|`, so splitting the line on that delimiter would make caller-supplied ids or outcomes ambiguous.
fn indexed_task_state<'a>(index: &'a TreeIndex, session_id: &str) -> Option<&'a str> {
  let meta = index.metas.get(session_id)?;
  let line = index.structural_lines.get(session_id)?;
  let profile = serde_json::to_value(meta.profile).expect("task profile serializes to JSON");
  let prefix = format!(
    "{}|{}|{}|{}|",
    meta.id,
    meta.task_parent_id.as_deref().unwrap_or_default(),
    profile.as_str().expect("task profile serializes as a string"),
    meta.status.as_str(),
  );
  let state_and_archive = line.strip_prefix(&prefix)?;
  state_and_archive.strip_suffix("|True").or_else(|| state_and_archive.strip_suffix("|False"))
}

#[cfg(test)]
pub(crate) mod tests {
  use std::fs;
  use std::sync::Barrier;
  use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
  use std::thread;

  use serde_json::{Value, json};

  use super::*;
  use charliebot_core::event_types;

  use crate::control_events::{self, ACTOR_USER, archived_close_event};
  use crate::metadata::{TaskProfile, UtcDateTime};
  use crate::task_tree::tests::{append, create_node, make_store};
  use crate::task_tree::{PatchTask, StructuralBlockers, TaskCaller};
  use crate::tree_index_flight_state::TreeIndexFlight;

  /// Structural guards that never block: the reparent and archive checks have nothing pending to report.
  struct NoBlockers;

  impl StructuralBlockers for NoBlockers {
    fn pending_input_blockers(&self, _session_id: &str) -> StoreResult<Vec<String>> {
      Ok(Vec::new())
    }

    fn undelivered_report_blockers(&self, _session_id: &str) -> StoreResult<Vec<String>> {
      Ok(Vec::new())
    }
  }

  /// The index the store serves now, read through the same path a reader takes.
  pub(crate) fn served_index(store: &Store) -> Arc<TreeIndex> {
    store.tree_index_until(&mut || false).unwrap().unwrap()
  }

  /// Assert that `patched` equals the index a cold build makes from the same disk state. The cold build is forced here,
  /// so the build count moves; callers read it before this check.
  pub(crate) fn assert_matches_cold_build(store: &Store, patched: &TreeIndex) {
    store.invalidate_tree_index();
    let cold = served_index(store);
    assert_eq!(patched.revision, cold.revision, "revision equals a cold build's");
    assert_eq!(
      patched.structural_lines, cold.structural_lines,
      "structural lines equal a cold build's"
    );
    assert_eq!(
      patched.children, cold.children,
      "child lists equal a cold build's, in (created_at, id) order"
    );
    assert_eq!(patched.archive_by_id, cold.archive_by_id, "archive states equal a cold build's");
    assert_eq!(
      patched.derived_archived_ids, cold.derived_archived_ids,
      "derived archive ids equal a cold build's"
    );
    assert_eq!(patched.inputs, cold.inputs, "inputs equal a cold build's");
    let mut patched_ids: Vec<&String> = patched.metas.keys().collect();
    let mut cold_ids: Vec<&String> = cold.metas.keys().collect();
    patched_ids.sort();
    cold_ids.sort();
    assert_eq!(patched_ids, cold_ids, "indexed sessions equal a cold build's");
  }

  /// Archive one session the way a user archive does, leaving the index to the mark the append makes.
  async fn archive_session(store: &Store, session_id: &str) {
    let guard = store.control_lock().await;
    let event = archived_close_event(
      session_id,
      "archive-patch",
      "archived by the user",
      None,
      None,
      None,
      ACTOR_USER,
      &[],
      &[],
    );
    store.append_control_fact(&guard, session_id, event).await.unwrap();
  }

  /// Reopen one closed session, as a user unarchive does.
  async fn reopen_session(store: &Store, session_id: &str) {
    let guard = store.control_lock().await;
    let event = control_events::build_control_event(
      event_types::TASK_REOPENED,
      ACTOR_USER,
      session_id,
      Some("reopen-patch"),
      None,
      [(event_types::REQUEST_ID.to_string(), json!("reopen-patch"))],
    );
    store.append_control_fact(&guard, session_id, event).await.unwrap();
  }

  fn reparent(parent: &str) -> PatchTask {
    PatchTask {
      name: None,
      task_parent_id: Some(Some(parent.to_string())),
      profile: None,
      task: None,
      subtree_prompt: None,
      node_prompt: None,
      approver: None,
    }
  }

  fn user_event(text: &str) -> Value {
    json!({ "type": "user", "content": text })
  }

  #[tokio::test]
  async fn reparenting_a_child_patches_the_index_without_a_build() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let a = create_node(&store, "patch-a", None, TaskProfile::Manager).await;
    let c = create_node(&store, "patch-c", None, TaskProfile::Manager).await;
    let b = create_node(&store, "patch-b", Some(&a.id), TaskProfile::Manager).await;
    create_node(&store, "patch-g", Some(&b.id), TaskProfile::Manager).await;
    served_index(&store);
    let warm = store.task_tree_index_build_count();

    store.patch_task(&b.id, reparent(&c.id), TaskCaller::Operator, &NoBlockers).await.unwrap();
    let patched = served_index(&store);
    assert_eq!(store.task_tree_index_build_count(), warm, "the reparent patches the cached index");
    assert!(!patched.children.get(&Some(a.id.clone())).is_some_and(|ids| ids.contains(&b.id)));
    assert!(patched.children.get(&Some(c.id.clone())).is_some_and(|ids| ids.contains(&b.id)));
    assert_matches_cold_build(&store, &patched);
  }

  #[tokio::test]
  async fn archiving_and_creating_under_a_patched_subtree_match_a_cold_build() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let a = create_node(&store, "subtree-a", None, TaskProfile::Manager).await;
    let b = create_node(&store, "subtree-b", Some(&a.id), TaskProfile::Manager).await;
    served_index(&store);
    let warm = store.task_tree_index_build_count();

    create_node(&store, "subtree-new", Some(&b.id), TaskProfile::Manager).await;
    let grown = served_index(&store);
    assert_eq!(store.task_tree_index_build_count(), warm, "creating a child patches the index");
    assert_matches_cold_build(&store, &grown);

    let warm = store.task_tree_index_build_count();
    archive_session(&store, &a.id).await;
    let archived = served_index(&store);
    assert_eq!(store.task_tree_index_build_count(), warm, "archiving a parent patches the index");
    assert!(archived.archive_by_id[&b.id], "a descendant of an archived parent is archived");
    assert!(archived.derived_archived_ids.contains(&b.id));
    assert_matches_cold_build(&store, &archived);

    let warm = store.task_tree_index_build_count();
    reopen_session(&store, &a.id).await;
    let reopened = served_index(&store);
    assert_eq!(store.task_tree_index_build_count(), warm, "unarchiving a parent patches the index");
    assert!(!reopened.archive_by_id[&b.id], "a reopened parent un-archives its descendants");
    assert!(!reopened.derived_archived_ids.contains(&b.id));
    assert_matches_cold_build(&store, &reopened);
  }

  #[tokio::test]
  async fn a_user_message_and_a_node_prompt_change_leave_the_index_in_place() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let a = create_node(&store, "quiet-a", None, TaskProfile::Manager).await;
    let initial = served_index(&store);
    let warm = store.task_tree_index_build_count();

    append(&store, &a.id, user_event("hello")).await;
    let node_prompt = PatchTask {
      name: None,
      task_parent_id: None,
      profile: None,
      task: None,
      subtree_prompt: None,
      node_prompt: Some(Some("a node-level prompt".to_string())),
      approver: None,
    };
    store.patch_task(&a.id, node_prompt, TaskCaller::Operator, &NoBlockers).await.unwrap();
    store.update_thinking_state(&a.id, UtcDateTime::now()).await.unwrap();
    store.refresh_tree_index_input(&a.id).unwrap();
    let generation = store.task_tree_generation.load(AtomicOrdering::Acquire);
    assert!(
      store.renew_stale_tree_index(generation).unwrap(),
      "in-process metadata and history writes renew without a rebuild"
    );
    let served = served_index(&store);
    assert_eq!(
      store.task_tree_index_build_count(),
      warm,
      "no false invalidation rebuilt the index"
    );
    assert_eq!(
      served.build_id, initial.build_id,
      "a node prompt refreshes its input without patching the index"
    );
    assert_matches_cold_build(&store, &served);
  }

  #[tokio::test]
  async fn a_metadata_write_refreshed_in_place_keeps_the_ttl_renewal() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let a = create_node(&store, "ttl-a", None, TaskProfile::Manager).await;
    served_index(&store);
    let generation = store.task_tree_generation.load(AtomicOrdering::Acquire);

    store.update_thinking_state(&a.id, UtcDateTime::now()).await.unwrap();
    store.refresh_tree_index_input(&a.id).unwrap();
    assert!(
      store.renew_stale_tree_index(generation).unwrap(),
      "the refreshed input holds for the TTL sweep"
    );
    assert!(
      store.task_tree_index.lock().unwrap().dirty_tree_sessions.is_empty(),
      "a refreshed input marks nothing"
    );
  }

  #[tokio::test]
  async fn an_unrefreshed_metadata_write_renews_by_a_merge_not_a_build() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let a = create_node(&store, "ttl-a", None, TaskProfile::Manager).await;
    served_index(&store);
    let generation = store.task_tree_generation.load(AtomicOrdering::Acquire);
    let builds = store.task_tree_index_build_count();

    store.update_thinking_state(&a.id, UtcDateTime::now()).await.unwrap();
    assert!(
      store.renew_stale_tree_index(generation).unwrap(),
      "an unrefreshed metadata write renews by merging its session"
    );
    let served = served_index(&store);
    assert_eq!(
      store.task_tree_index_build_count(),
      builds,
      "the merge patches the index without a build"
    );
    assert_matches_cold_build(&store, &served);
  }

  #[tokio::test]
  async fn deleting_a_leaf_leaves_the_index_equal_to_a_cold_build() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let a = create_node(&store, "gone-a", None, TaskProfile::Manager).await;
    let leaf = create_node(&store, "gone-leaf", Some(&a.id), TaskProfile::Manager).await;
    served_index(&store);
    let warm = store.task_tree_index_build_count();

    assert!(store.delete_permanently(&leaf.id, TaskCaller::Operator).await.unwrap());
    let after = served_index(&store);
    assert_eq!(
      store.task_tree_index_build_count(),
      warm,
      "deleting one session patches the cached index"
    );
    assert!(!after.metas.contains_key(&leaf.id), "the deleted session leaves the index");
    assert!(!after.children.get(&Some(a.id.clone())).is_some_and(|ids| ids.contains(&leaf.id)));
    assert_matches_cold_build(&store, &after);
  }

  #[tokio::test]
  async fn an_unpatchable_dirty_change_rebuilds_instead_of_returning_the_old_snapshot() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let a = create_node(&store, "cycle-a", None, TaskProfile::Manager).await;
    let b = create_node(&store, "cycle-b", Some(&a.id), TaskProfile::Manager).await;
    served_index(&store);

    let mut meta = store.read_metadata_fresh(&a.id).unwrap().unwrap();
    meta.task_parent_id = Some(b.id.clone());
    store.save_metadata_locked(&mut meta, false).unwrap();
    store.invalidate_tree_index_session(&a.id);
    let result = store.tree_index_until(&mut || false);
    assert!(result.is_err(), "a cold-build error surfaces after an unpatchable change");
    assert!(
      store.task_tree_index.lock().unwrap().cached.is_none(),
      "the invalid snapshot stays cleared"
    );
  }

  #[tokio::test]
  async fn a_queued_writer_sees_archive_and_reopen_without_building_under_the_lock() {
    for incremental in [true, false] {
      let home = tempfile::tempdir().unwrap();
      let mut store = make_store(home.path());
      store.incremental_tree_index = incremental;
      let parent = create_node(&store, "parent", None, TaskProfile::Manager).await;
      let child = create_node(&store, "child", Some(&parent.id), TaskProfile::Manager).await;
      for archived in [true, false] {
        let queued = store.control_lock_after_tree_index().unwrap();
        if archived {
          archive_session(&store, &parent.id).await;
        } else {
          reopen_session(&store, &parent.id).await;
        }
        let guard = queued.await.unwrap();
        let builds = store.task_tree_index_build_count();
        assert_eq!(store.archived_of(&child.id).unwrap(), archived);
        assert_eq!(store.task_tree_index_build_count(), builds);
        guard.release().await.unwrap();
      }
    }
  }

  #[tokio::test]
  async fn archived_of_fresh_reads_the_chain_without_building_the_index() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let a = create_node(&store, "fresh-a", None, TaskProfile::Manager).await;
    let b = create_node(&store, "fresh-b", Some(&a.id), TaskProfile::Manager).await;
    let warm = store.task_tree_index_build_count();

    assert!(!store.archived_of_fresh(&b.id).unwrap(), "an open chain is not archived");
    archive_session(&store, &a.id).await;
    assert!(store.archived_of_fresh(&b.id).unwrap(), "an archived ancestor archives the child");
    assert!(store.archived_of_fresh(&a.id).unwrap());
    reopen_session(&store, &a.id).await;
    assert!(!store.archived_of_fresh(&b.id).unwrap(), "a reopened ancestor un-archives the child");
    assert_eq!(store.task_tree_index_build_count(), warm, "the chain walk reads no index");
  }

  #[tokio::test]
  async fn archived_of_fresh_refuses_a_cycle() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let a = create_node(&store, "cycle-a", None, TaskProfile::Manager).await;
    let b = create_node(&store, "cycle-b", Some(&a.id), TaskProfile::Manager).await;
    let mut meta = store.read_metadata_fresh(&a.id).unwrap().unwrap();
    meta.task_parent_id = Some(b.id.clone());
    store.save_metadata_locked(&mut meta, false).unwrap();
    append(&store, &b.id, json!({"type": "task_closed", "outcome": "completed"})).await;

    let error = store.archived_of_fresh(&b.id).unwrap_err();
    assert_eq!(error.to_string(), format!("task relation cycle through {}", b.id));
  }

  #[tokio::test]
  async fn archived_of_fresh_matches_the_ancestor_hop_limit() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let hop_limit = 4;
    let count = hop_limit + 2;
    for index in 0..count {
      let id = format!("hop-{index:04}");
      let mut meta = SessionMetadata::new(id.clone(), id.clone(), TaskProfile::Manager);
      meta.task_parent_id = (index + 1 < count).then(|| format!("hop-{:04}", index + 1));
      let session_dir = store.session_dir(&id);
      fs::create_dir_all(session_dir.join("data")).unwrap();
      fs::write(session_dir.join("metadata.json"), meta.to_json_string(&store.slots, true))
        .unwrap();
      fs::write(store.chat_events_path(&id), "").unwrap();
    }

    assert!(
      !store.archived_of_fresh_with_hop_limit("hop-0001", hop_limit).unwrap(),
      "exactly the allowed number of ancestors is valid"
    );
    let error = store.archived_of_fresh_with_hop_limit("hop-0000", hop_limit).unwrap_err();
    assert_eq!(error.to_string(), format!("ancestor chain of hop-0000 exceeds {hop_limit} hops"));
  }

  #[tokio::test]
  async fn a_patch_recovers_a_pipe_containing_task_state_from_the_structural_line() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let parent = create_node(&store, "pipe|parent", None, TaskProfile::Manager).await;
    let child = create_node(&store, "pipe|child", Some(&parent.id), TaskProfile::Manager).await;
    append(&store, &child.id, json!({"type": "task_closed", "outcome": "closed|opaque"})).await;
    served_index(&store);

    reopen_session(&store, &parent.id).await;
    let patched = served_index(&store);
    assert!(
      patched.archive_by_id[&child.id],
      "the child's pipe-containing lifecycle state remains archived"
    );
    assert_matches_cold_build(&store, &patched);
  }

  #[tokio::test]
  async fn a_session_mark_during_a_cold_build_is_merged_into_the_published_index() {
    let home = tempfile::tempdir().unwrap();
    let store = Arc::new(make_store(home.path()));
    let a = create_node(&store, "mid-a", None, TaskProfile::Manager).await;
    let b = create_node(&store, "mid-b", Some(&a.id), TaskProfile::Manager).await;
    let c = create_node(&store, "mid-c", None, TaskProfile::Manager).await;
    store.invalidate_tree_index();
    let builds_before = store.task_tree_index_build_count();
    let generation_before = store.task_tree_generation.load(AtomicOrdering::Acquire);

    // The walk has read every session. A reparent then lands on disk and is marked, and the walk's result is still
    // published, because the single-session mark does not move the tree generation.
    let ran = Arc::new(AtomicBool::new(false));
    let hook_store = Arc::clone(&store);
    let hook_ran = Arc::clone(&ran);
    let (b_id, c_id) = (b.id.clone(), c.id.clone());
    store.tree_index_flight.set_walk_hook(move || {
      if hook_ran.swap(true, AtomicOrdering::AcqRel) {
        return Ok(());
      }
      let mut meta = hook_store.read_metadata_fresh(&b_id)?.expect("the child exists");
      meta.task_parent_id = Some(c_id.clone());
      hook_store.save_metadata_locked(&mut meta, false)?;
      hook_store.invalidate_tree_index_session(&b_id);
      Ok(())
    });

    let merged = served_index(&store);
    assert!(ran.load(AtomicOrdering::Acquire), "the walk hook ran");
    assert_eq!(
      store.task_tree_index_build_count(),
      builds_before + 1,
      "the cold build was not discarded"
    );
    assert_eq!(store.task_tree_generation.load(AtomicOrdering::Acquire), generation_before);
    assert!(
      merged.children.get(&Some(c.id.clone())).is_some_and(|ids| ids.contains(&b.id)),
      "the mark is merged"
    );
    assert_matches_cold_build(&store, &merged);
  }

  /// Wait until `condition` holds, failing the test after a bound rather than hanging.
  pub(crate) fn wait_for(what: &str, condition: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !condition() {
      assert!(std::time::Instant::now() < deadline, "timed out waiting for {what}");
      thread::sleep(std::time::Duration::from_millis(1));
    }
  }

  /// A read that runs while a merge has taken a session's mark and not yet applied it sees that session. A worker's
  /// launch reads its ancestry this way while a status poll's merge of the worker's creation is still applying it.
  #[tokio::test]
  async fn a_read_during_a_merge_sees_the_session_the_merge_is_applying() {
    let home = tempfile::tempdir().unwrap();
    let store = Arc::new(make_store(home.path()));
    let parent = create_node(&store, "merge-read-parent", None, TaskProfile::Manager).await;
    served_index(&store);
    let child =
      create_node(&store, "merge-read-child", Some(&parent.id), TaskProfile::Worker).await;

    // The merge holds after taking the child's mark until the test releases it. The hold is bounded, so a failing run
    // ends its merge thread instead of hanging.
    let reached = Arc::new(AtomicBool::new(false));
    let released = Arc::new(AtomicBool::new(false));
    let hold_reached = Arc::clone(&reached);
    let hold_released = Arc::clone(&released);
    store.tree_index_flight.set_merge_hook(move || {
      hold_reached.store(true, AtomicOrdering::Release);
      let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
      while !hold_released.load(AtomicOrdering::Acquire) && std::time::Instant::now() < deadline {
        thread::sleep(std::time::Duration::from_millis(1));
      }
    });

    let merge_store = Arc::clone(&store);
    let merge = thread::spawn(move || merge_store.tree_index_until(&mut || false));
    wait_for("the merge to take the child's mark", || reached.load(AtomicOrdering::Acquire));

    let read_store = Arc::clone(&store);
    let child_id = child.id.clone();
    let read = thread::spawn(move || read_store.closed_ancestor_blocker(&child_id));
    // The read answers now or waits for the merge to finish. It must not answer from the snapshot without the mark.
    wait_for("the read to answer or wait for the merge", || {
      read.is_finished() || store.tree_index_flight.waiters() > 0
    });
    released.store(true, AtomicOrdering::Release);

    let blocker = read.join().expect("the read thread does not panic");
    let merged =
      merge.join().expect("the merge thread does not panic").unwrap().expect("the merge completes");
    assert!(merged.metas.contains_key(&child.id), "the merge applies the child's mark");
    assert_eq!(blocker.expect("a read during a merge sees the session being merged"), None);
  }

  #[tokio::test]
  async fn a_metadata_input_refresh_during_a_cold_build_is_merged_before_return() {
    let home = tempfile::tempdir().unwrap();
    let store = Arc::new(make_store(home.path()));
    let a = create_node(&store, "mid-metadata-a", None, TaskProfile::Manager).await;
    store.invalidate_tree_index();
    let builds_before = store.task_tree_index_build_count();
    let generation = store.task_tree_generation.load(AtomicOrdering::Acquire);
    let hook_store = Arc::clone(&store);
    let session_id = a.id.clone();
    store.tree_index_flight.set_walk_hook(move || {
      let mut meta = hook_store.read_metadata_fresh(&session_id)?.expect("the session exists");
      meta.updated_at = UtcDateTime::now();
      hook_store.save_metadata_locked(&mut meta, false)?;
      hook_store.refresh_tree_index_input(&session_id)?;
      let indexed = hook_store
        .cached_tree_index_at(generation)
        .and_then(|index| index.metas.get(&session_id).cloned());
      assert!(indexed.is_none(), "the cold build has not published its cache yet");
      Ok(())
    });

    let merged = served_index(&store);

    assert_eq!(
      store.task_tree_index_build_count(),
      builds_before + 1,
      "the cold walk is not discarded"
    );
    assert!(
      store.renew_stale_tree_index(generation).unwrap(),
      "the merged input identity renews without another build"
    );
    let fresh = store.read_metadata_fresh(&a.id).unwrap().unwrap();
    assert_eq!(
      merged.metas[&a.id].updated_at, fresh.updated_at,
      "the non-index metadata also comes from the refresh"
    );
    let sessions_dir = fs::File::open(store.config().sessions_dir()).unwrap();
    let input = read_tree_input(&sessions_dir, &a.id, &mut Vec::with_capacity(96)).unwrap();
    assert_eq!(
      merged.inputs,
      [input],
      "the input identity matches the metadata write that landed during the walk"
    );
  }

  #[tokio::test]
  async fn an_older_parallel_cold_build_cannot_overwrite_a_merged_session_mark() {
    let home = tempfile::tempdir().unwrap();
    let mut owned_store = make_store(home.path());
    owned_store.tree_index_flight = Arc::new(TreeIndexFlight::new_for_test(false));
    let store = Arc::new(owned_store);
    let a = create_node(&store, "parallel-a", None, TaskProfile::Manager).await;
    let c = create_node(&store, "parallel-c", None, TaskProfile::Manager).await;
    let b = create_node(&store, "parallel-b", Some(&a.id), TaskProfile::Manager).await;
    store.invalidate_tree_index();

    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let first_reached = Arc::new(Barrier::new(2));
    let first_release = Arc::new(Barrier::new(2));
    let second_reached = Arc::new(Barrier::new(2));
    let second_release = Arc::new(Barrier::new(2));
    let hook_calls = Arc::clone(&calls);
    let barriers = [
      (Arc::clone(&first_reached), Arc::clone(&first_release)),
      (Arc::clone(&second_reached), Arc::clone(&second_release)),
    ];
    store.tree_index_flight.set_walk_hook(move || {
      let call = hook_calls.fetch_add(1, AtomicOrdering::AcqRel);
      let (reached, release) = &barriers[call];
      reached.wait();
      release.wait();
      Ok(())
    });

    let first_store = Arc::clone(&store);
    let first = thread::spawn(move || served_index(&first_store));
    first_reached.wait();
    let second_store = Arc::clone(&store);
    let second = thread::spawn(move || served_index(&second_store));
    second_reached.wait();

    let mut moved = store.read_metadata_fresh(&b.id).unwrap().unwrap();
    moved.task_parent_id = Some(c.id.clone());
    store.save_metadata_locked(&mut moved, false).unwrap();
    store.invalidate_tree_index_session(&b.id);

    first_release.wait();
    let first_index = first.join().unwrap();
    assert!(first_index.children.get(&Some(c.id.clone())).is_some_and(|ids| ids.contains(&b.id)));

    second_release.wait();
    let second_index = second.join().unwrap();
    assert!(second_index.children.get(&Some(c.id.clone())).is_some_and(|ids| ids.contains(&b.id)));
  }

  #[tokio::test]
  async fn the_switch_off_clears_the_index_on_a_session_mark() {
    let home = tempfile::tempdir().unwrap();
    let mut store = make_store(home.path());
    let a = create_node(&store, "switch-a", None, TaskProfile::Manager).await;
    served_index(&store);

    store.incremental_tree_index = false;
    store.invalidate_tree_index_session(&a.id);
    assert!(
      store.task_tree_index.lock().unwrap().cached.is_none(),
      "the switch off clears the whole index"
    );
    assert!(store.task_tree_index.lock().unwrap().dirty_tree_sessions.is_empty());

    store.incremental_tree_index = true;
    served_index(&store);
    store.invalidate_tree_index_session(&a.id);
    let slot = store.task_tree_index.lock().unwrap();
    assert!(slot.cached.is_some(), "the switch on keeps the snapshot");
    assert!(slot.dirty_tree_sessions.contains(&a.id));
  }
}

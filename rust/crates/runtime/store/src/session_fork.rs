//! Session fork and elone. A fork copies one session's chat history into a new manager
//! session. A clone of a manager source is a sibling at the source's task-tree position. An elone replaces a manager
//! source in place. The child takes over the source's decomposition edge and subtree, the source closes archived, and
//! the scheduled bindings of the source move to the child. An elone of a worker source is an ordinary fork, and its
//! source only archives. Both elones give the child the source's stored status (`history_spawn`).

use std::collections::HashSet;

use crate::history_spawn::{HistorySpawnSpec, PreparedHistorySpawn};
use crate::metadata::{SessionMetadata, SessionStatus, TaskProfile, UtcDateTime};
use crate::{
  ControlGuard, SESSION_NOT_FOUND_DETAIL, Store, StoreError, StoreHookFuture, StoreResult,
};

/// The opener of a clone's bootstrap prompt (`session_fork.FORK_BOOTSTRAP_OPENER`).
pub const FORK_BOOTSTRAP_OPENER: &str = "This session continues a prior conversation.";
/// The opener of an elone's bootstrap prompt (`session_fork.ELONE_BOOTSTRAP_OPENER`).
pub const ELONE_BOOTSTRAP_OPENER: &str =
  "You're taking over because the user wasn't satisfied with the previous session.";
/// Where the earlier history stays readable. The fork and elone bootstraps and the context-reset note share it.
pub const HISTORY_LOCATION_NOTE: &str = concat!(
  "Earlier turns' history remains readable in this session's chat log, ",
  "data/chat_events.jsonl in the working directory."
);

/// The command that lists `session_id`'s current child tasks. The fork and elone bootstraps and the manager reset
/// note share it.
pub fn child_task_list_note(session_id: &str) -> String {
  format!("Run `charliebot session tree --root {session_id}` to list your current child tasks.")
}

/// The dispatcher's share of an elone: it redelivers the close reports that one node still owes
/// (`TaskTreeManager._redeliver_subtree_close_reports`). The dispatcher implements it, and the elone receives it.
pub trait CloseReportRedelivery: Send + Sync {
  /// The redelivery of the close reports `session_id` owes its recipients. The caller holds the control lock through
  /// `guard`.
  fn redeliver_close_reports_locked<'a>(
    &'a self,
    guard: &'a ControlGuard,
    session_id: &'a str,
  ) -> StoreHookFuture<'a, ()>;
}

/// The completion owner's archive write for a replaced elone source.
pub trait ReplacedSourceArchive: Send + Sync {
  /// The archive of `source_id` after the elone successor is published and its children are moved.
  fn archive_replaced_source_locked<'a>(
    &'a self,
    store: &'a Store,
    guard: &'a ControlGuard,
    source_id: &'a str,
    successor_id: &'a str,
  ) -> StoreHookFuture<'a, ()>;
}

/// The listener owner's part of an elone: the source's chat places move to the successor. Both calls run under the
/// elone's control guard, before the source archives.
pub trait ElonePlaces: Send + Sync {
  /// The ids of the source's stored inputs that wait in a place it listens to. The history copy leaves them out, so the
  /// move admits each one to the successor once: a copied event sits before the successor's creation fact and never
  /// counts as pending, and a second event with its id is ignored.
  fn waiting_place_inputs(&self, source_id: &str) -> StoreResult<HashSet<String>>;

  /// Move every place of the source to the successor, waiting inputs included.
  fn move_places_locked<'a>(
    &'a self,
    guard: &'a ControlGuard,
    source_id: &'a str,
    successor_id: &'a str,
  ) -> StoreHookFuture<'a, ()>;
}

struct EloneCallbacks<'a> {
  places: &'a dyn ElonePlaces,
  redelivery: &'a dyn CloseReportRedelivery,
  source_archive: &'a dyn ReplacedSourceArchive,
}

impl Store {
  /// `SessionFork.fork_session`: copy the source's history up to `event_index` (all of it when `None`) into a new
  /// session. A closed parent task refuses the clone of a manager source before anything is written.
  pub async fn fork_session(
    &self,
    parent_id: &str,
    event_index: Option<i64>,
    backend: Option<&str>,
  ) -> StoreResult<SessionMetadata> {
    if let Some(blocker) = self.clone_blocker(parent_id).await? {
      return Err(StoreError::conflict(vec![blocker]));
    }
    let meta =
      self.spawn_with_history(parent_id, event_index, backend, "C", &HashSet::new()).await?;
    log_spawn("session_cloned", &meta, parent_id, event_index);
    Ok(meta)
  }

  /// `SessionFork.elone_session`: a successor that starts from the source's history up to `event_index`. The source
  /// archives, and its `successor_session_id` names the most recent successor.
  pub async fn elone_session(
    &self,
    parent_id: &str,
    event_index: i64,
    backend: Option<&str>,
    places: &dyn ElonePlaces,
    redelivery: &dyn CloseReportRedelivery,
    source_archive: &dyn ReplacedSourceArchive,
  ) -> StoreResult<SessionMetadata> {
    let fresh_parent = self.read_metadata_fresh(parent_id)?.ok_or_else(session_not_found)?;
    if fresh_parent.profile != TaskProfile::Manager {
      return self.elone_ordinary_session(parent_id, event_index, backend, places).await;
    }
    let callbacks = EloneCallbacks { places, redelivery, source_archive };
    let meta = self.run_elone_replacement(&fresh_parent, event_index, backend, &callbacks).await?;
    log_spawn("session_eloned", &meta, parent_id, Some(event_index));
    Ok(meta)
  }

  /// The clone refusal for one source: a manager source whose parent task is not open.
  async fn clone_blocker(&self, source_id: &str) -> StoreResult<Option<String>> {
    let Some(source) = self.load_meta(source_id).await? else { return Ok(None) };
    let Some(parent_task) = source.task_parent_id.as_deref() else { return Ok(None) };
    if source.profile != TaskProfile::Manager {
      return Ok(None);
    }
    let state = self.task_state(parent_task)?;
    if state != "open" {
      return Ok(Some(format!("parent task {parent_task} is {state}; the clone writes nothing")));
    }
    Ok(None)
  }

  /// `TaskTreeManager.run_elone_replacement`: replace one manager source with its elone child under the control lock.
  /// The steps run in order, and a failed step names the steps that completed in the log. The child's history copy
  /// runs before the lock: appends only extend the source's log, so the staged `[0, end)` prefix stays valid, and a
  /// recycle rewrite fails the copy the same way it did inside the lock. A source whose copied metadata changed
  /// meanwhile is staged again inside the lock.
  async fn run_elone_replacement(
    &self,
    source: &SessionMetadata,
    event_index: i64,
    backend: Option<&str>,
    callbacks: &EloneCallbacks<'_>,
  ) -> StoreResult<SessionMetadata> {
    // The waiting inputs the copy leaves out are read before the lock; the move recomputes them under it.
    let spec = HistorySpawnSpec {
      parent_id: &source.id,
      event_index: Some(event_index),
      backend,
      name_prefix: "E",
      replaces_source: true,
    };
    let waiting = callbacks.places.waiting_place_inputs(&source.id)?;
    let prepared = self.prepare_history_spawn(&spec, &waiting).await?;
    self.read_ahead_replacement(source);
    let guard = self.control_lock_after_tree_index_with_facts(&[&source.id]).await?;
    let fresh = self.read_metadata_fresh(&source.id)?.ok_or_else(session_not_found)?;
    let waiting = callbacks.places.waiting_place_inputs(&source.id)?;
    let prepared = self.settle_take_over(prepared, &spec, &fresh, &waiting).await?;
    let mut completed = Vec::new();
    let result = self.replace_source(&guard, source, prepared, callbacks, &mut completed).await;
    if let Err(error) = &result {
      tracing::warn!(
        source_id = %source.id,
        completed = ?completed,
        error = %error,
        "elone_replacement_failed"
      );
    }
    guard.release().await?;
    result
  }

  /// Read, before the control lock, the run records and node states that `replace_source` reads from files under it.
  /// The locked part reads again and decides.
  fn read_ahead_replacement(&self, source: &SessionMetadata) {
    let _ = self.elone_blockers(source);
    for descendant_id in self.descendant_ids(&source.id).unwrap_or_default() {
      let _ = self.node_state(&descendant_id);
    }
  }

  async fn replace_source(
    &self,
    guard: &ControlGuard,
    source: &SessionMetadata,
    prepared: PreparedHistorySpawn,
    callbacks: &EloneCallbacks<'_>,
    completed: &mut Vec<&'static str>,
  ) -> StoreResult<SessionMetadata> {
    let blockers = self.elone_blockers(source)?;
    if !blockers.is_empty() {
      return Err(StoreError::conflict(blockers));
    }
    completed.push("validated the source");
    self.redeliver_subtree_close_reports(guard, &source.id, callbacks.redelivery).await?;
    completed.push("redelivered the subtree's undelivered close reports");
    let children = self.child_ids(&source.id)?;
    let new_meta = self.commit_history_spawn(prepared).await?;
    completed.push("published the new node");
    self.move_source_children(children, &new_meta.id).await?;
    completed.push("moved the source's child tasks");
    callbacks.places.move_places_locked(guard, &source.id, &new_meta.id).await?;
    completed.push("moved the source's listened places");
    callbacks
      .source_archive
      .archive_replaced_source_locked(self, guard, &source.id, &new_meta.id)
      .await?;
    completed.push("closed the source");
    self.archive_source(&source.id, &new_meta.id).await?;
    completed.push("archived the source with its successor pointer");
    self.rebind_elone_bindings_locked(guard, &source.id, &new_meta.id).await?;
    completed.push("rebound the scheduled tasks");
    Ok(new_meta)
  }

  /// `TaskTreeManager._elone_blockers`: an unfinished run on the source, or a closed parent task.
  fn elone_blockers(&self, source: &SessionMetadata) -> StoreResult<Vec<String>> {
    let mut blockers: Vec<String> = self
      .run_blockers(&source.id)?
      .into_iter()
      .map(|blocker| format!("{}: {}", source.id, blocker.reason))
      .collect();
    if let Some(parent_task) = source.task_parent_id.as_deref() {
      let state = self.task_state(parent_task)?;
      if state != "open" {
        blockers.push(format!("parent task {parent_task} is {state}"));
      }
    }
    Ok(blockers)
  }

  /// `TaskTreeManager._redeliver_subtree_close_reports`: each node below the source delivers the reports it owes
  /// before the source closes, so no close report reaches a closed node.
  async fn redeliver_subtree_close_reports(
    &self,
    guard: &ControlGuard,
    source_id: &str,
    redelivery: &dyn CloseReportRedelivery,
  ) -> StoreResult<()> {
    for descendant_id in self.descendant_ids(source_id)? {
      redelivery.redeliver_close_reports_locked(guard, &descendant_id).await?;
    }
    Ok(())
  }

  /// `TaskTreeManager._move_source_children`: each direct child's decomposition edge points at the elone child.
  async fn move_source_children(&self, children: Vec<String>, new_id: &str) -> StoreResult<()> {
    for child_id in children {
      self
        .mutate_fresh(&child_id, false, true, |meta| {
          meta.task_parent_id = Some(new_id.to_string());
          meta.updated_at = UtcDateTime::now();
          Ok(true)
        })
        .await?
        .ok_or_else(|| StoreError::not_found(format!("task {child_id} not found")))?;
      self.invalidate_tree_index_session(&child_id);
    }
    Ok(())
  }

  /// `SessionFork._archive_source`: the stored-status archive and the successor pointer, latest takeover wins.
  async fn archive_source(&self, source_id: &str, new_id: &str) -> StoreResult<()> {
    {
      let _session_guard = self.lock_for(source_id).await;
      if let Some(mut fresh_source) = self.get_session(source_id).await? {
        fresh_source.status = SessionStatus::Archived;
        fresh_source.successor_session_id = Some(new_id.to_string());
        fresh_source.updated_at = UtcDateTime::now();
        self.save_metadata_locked(&mut fresh_source, false)?;
        self.invalidate_tree_index_session(source_id);
      }
    }
    self.drop_session_runtime_state(source_id);
    Ok(())
  }

  /// `SessionFork._elone_ordinary_session`: a worker source's elone is a manager-root child and an archived source.
  async fn elone_ordinary_session(
    &self,
    parent_id: &str,
    event_index: i64,
    backend: Option<&str>,
    places: &dyn ElonePlaces,
  ) -> StoreResult<SessionMetadata> {
    let spec = HistorySpawnSpec {
      parent_id,
      event_index: Some(event_index),
      backend,
      name_prefix: "E",
      replaces_source: true,
    };
    let waiting = places.waiting_place_inputs(parent_id)?;
    let prepared = self.prepare_history_spawn(&spec, &waiting).await?;
    let guard = self.control_lock_with_facts(&[parent_id]).await?;
    let fresh = self.read_metadata_fresh(parent_id)?.ok_or_else(session_not_found)?;
    let waiting = places.waiting_place_inputs(parent_id)?;
    let prepared = self.settle_take_over(prepared, &spec, &fresh, &waiting).await?;
    let meta = self.commit_history_spawn(prepared).await?;
    places.move_places_locked(&guard, parent_id, &meta.id).await?;
    self.archive_source(parent_id, &meta.id).await?;
    guard.release().await?;
    log_spawn("session_eloned", &meta, parent_id, Some(event_index));
    Ok(meta)
  }

  /// `SessionFork._spawn_with_history`: create a manager session whose chat log opens with the parent's raw event lines
  /// for `[0, end)` without the events `left_out` names, then the `clone_start` marker, then the child's creation fact.
  /// The copy stages outside the control lock and `commit_history_spawn` publishes the node.
  async fn spawn_with_history(
    &self,
    parent_id: &str,
    event_index: Option<i64>,
    backend: Option<&str>,
    name_prefix: &str,
    left_out: &HashSet<String>,
  ) -> StoreResult<SessionMetadata> {
    // The one caller is the clone, so the child stands beside its source.
    let spec =
      HistorySpawnSpec { parent_id, event_index, backend, name_prefix, replaces_source: false };
    let prepared = self.prepare_history_spawn(&spec, left_out).await?;
    self.commit_history_spawn(prepared).await
  }
}

fn session_not_found() -> StoreError {
  StoreError::not_found(SESSION_NOT_FOUND_DETAIL)
}

/// `SessionFork._log_spawn`: one log shape for both spawn flows, distinguished by the event name.
fn log_spawn(
  event: &'static str,
  meta: &SessionMetadata,
  parent_id: &str,
  event_index: Option<i64>,
) {
  tracing::info!(
    event,
    new_session = %meta.id,
    parent = parent_id,
    event_index = ?event_index,
    backend = %meta.backend,
    "session_spawned"
  );
}

#[cfg(test)]
pub(crate) mod tests {
  use crate::test_doubles::InertHooks;
  use std::fs;
  use std::path::PathBuf;

  use charliebot_core::event_types;
  use serde_json::{Map, Value, json};
  use uuid::Uuid;

  use super::*;
  use crate::control_events::{ACTOR_USER, archived_close_event};
  use crate::metadata::{TaskApprover, TaskSpec};
  use crate::task_tree::tests::{create_node, make_store, queued_run};
  use crate::{CreateTask, TaskCaller};

  /// A redelivery with no reports owed, for elone tests whose subtree has no undelivered close reports.
  struct NoRedelivery;

  impl ReplacedSourceArchive for NoRedelivery {
    fn archive_replaced_source_locked<'a>(
      &'a self,
      store: &'a Store,
      guard: &'a ControlGuard,
      source_id: &'a str,
      successor_id: &'a str,
    ) -> StoreHookFuture<'a, ()> {
      Box::pin(async move {
        if store.task_state(source_id)? != "open" {
          return Ok(());
        }
        let request_id = format!("elone-{}", Uuid::new_v4());
        let summary = format!("archived by elone successor {successor_id}");
        let event = archived_close_event(
          source_id,
          &request_id,
          &summary,
          None,
          None,
          None,
          ACTOR_USER,
          &[],
          &[],
        );
        store.append_control_fact(guard, source_id, event).await?;
        store.invalidate_tree_index_session(source_id);
        Ok(())
      })
    }
  }

  /// An elone at event index 0 whose source owes no close report and listens to no place.
  pub(crate) async fn elone(store: &Store, id: &str) -> StoreResult<SessionMetadata> {
    store.elone_session(id, 0, None, &InertHooks, &InertHooks, &NoRedelivery).await
  }

  async fn create_with_goal(
    store: &Store,
    request_id: &str,
    parent: Option<&str>,
    profile: TaskProfile,
    goal: &str,
  ) -> SessionMetadata {
    store
      .create_task(
        CreateTask {
          request_id: request_id.to_string(),
          task_parent_id: parent.map(str::to_string),
          profile,
          task: Some(TaskSpec {
            goal: goal.to_string(),
            repo_path: None,
            base_branch: None,
            task_type: None,
            keep_worktree: false,
            cold_read: None,
            approver: TaskApprover::User,
            improve_host: None,
            needs_images: false,
            force_push_branch: None,
          }),
          name: Some(request_id.to_string()),
          backend: Some("synthetic".to_string()),
          group: None,
          session_id: None,
        },
        TaskCaller::System,
        Map::new(),
      )
      .await
      .unwrap()
  }

  fn user_event(session_id: &str, content: &str) -> Value {
    json!({"type": event_types::USER, "actor": "user", "source_session_id": session_id, "content": content})
  }

  pub(crate) async fn append_user(store: &Store, session_id: &str, content: &str) {
    store.append_chat_event(session_id, user_event(session_id, content)).await.unwrap();
  }

  /// The session directories under the home, the set a refused fork or elone must leave unchanged.
  pub(crate) fn session_dirs(store: &Store) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = fs::read_dir(store.config().sessions_dir())
      .unwrap()
      .map(|entry| entry.unwrap().path())
      .filter(|path| path.is_dir())
      .collect();
    dirs.sort();
    dirs
  }

  /// Every child chat log the store has written, in the sessions directory.
  fn chat_logs(store: &Store) -> Vec<PathBuf> {
    session_dirs(store)
      .into_iter()
      .map(|dir| dir.join("data").join("chat_events.jsonl"))
      .filter(|path| path.is_file())
      .collect()
  }

  /// One archived close fact, written as the completion owner's archive writes it.
  async fn archive_task(store: &Store, session_id: &str) {
    let guard = store.control_lock().await;
    let event = archived_close_event(
      session_id,
      "elone-test-archive",
      "archived by the user",
      None,
      None,
      None,
      ACTOR_USER,
      &[],
      &[],
    );
    store.append_control_fact(&guard, session_id, event).await.unwrap();
    drop(guard);
    store.invalidate_tree_index();
  }

  #[tokio::test]
  async fn fork_copies_parent_prefix_and_clone_marker_into_child_log() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let parent = create_node(&store, "parent", None, TaskProfile::Manager).await;
    append_user(&store, &parent.id, "e0").await;
    append_user(&store, &parent.id, "e1").await;
    // A third user event past the fork point proves the copied prefix stops there.
    append_user(&store, &parent.id, "e2").await;
    let parent_events = store.load_chat_events_sync(&parent.id).unwrap();

    let child = store.fork_session(&parent.id, Some(2), None).await.unwrap();

    let child_events = store.load_chat_events_sync(&child.id).unwrap();
    // The parent holds its creation fact, then e0, e1 and e2. The cut at index 2 keeps the first three.
    assert_eq!(child_events.len(), 5);
    assert_eq!(child_events[..3], parent_events[..3]);
    assert_eq!(child_events[1]["content"].as_str(), Some("e0"));
    assert_eq!(child_events[2]["content"].as_str(), Some("e1"));
    assert_eq!(child_events[3]["type"].as_str(), Some(event_types::CLONE_START));
    assert_eq!(child_events[3]["parent_session_id"].as_str(), Some(parent.id.as_str()));
    assert_eq!(child_events[4]["type"].as_str(), Some(event_types::TASK_CREATED));
    assert_eq!(child_events[4]["source_session_id"].as_str(), Some(child.id.as_str()));
  }

  #[tokio::test]
  async fn fork_rejects_corrupt_parent_line_and_writes_no_child_log() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let parent = create_node(&store, "parent", None, TaskProfile::Manager).await;
    append_user(&store, &parent.id, "ok").await;
    let mut log =
      fs::OpenOptions::new().append(true).open(store.chat_events_path(&parent.id)).unwrap();
    std::io::Write::write_all(&mut log, b"{truncated\n").unwrap();
    let logs_before = chat_logs(&store);

    let error = store.fork_session(&parent.id, None, None).await.unwrap_err();

    assert!(
      matches!(&error, StoreError::Invalid(message) if message.contains("not a serialized event object"))
    );
    assert_eq!(chat_logs(&store), logs_before);
  }

  #[tokio::test]
  async fn fork_copies_non_ascii_lines_verbatim_and_undecodable_bytes_raise() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let parent = create_node(&store, "parent", None, TaskProfile::Manager).await;
    append_user(&store, &parent.id, "ok").await;
    // A valid non-ASCII line passes the UTF-8 check, and the copy keeps its raw bytes.
    let non_ascii = format!("{}\n", json!({"type": event_types::USER, "content": "中文"}));
    let mut log =
      fs::OpenOptions::new().append(true).open(store.chat_events_path(&parent.id)).unwrap();
    std::io::Write::write_all(&mut log, non_ascii.as_bytes()).unwrap();
    drop(log);
    let parent_bytes = fs::read(store.chat_events_path(&parent.id)).unwrap();

    let child = store.fork_session(&parent.id, None, None).await.unwrap();

    let child_bytes = fs::read(store.chat_events_path(&child.id)).unwrap();
    assert!(child_bytes.starts_with(&parent_bytes));
    let marker_lines: Vec<Value> = std::str::from_utf8(&child_bytes[parent_bytes.len()..])
      .unwrap()
      .lines()
      .map(|line| serde_json::from_str(line).unwrap())
      .collect();
    let types: Vec<&str> =
      marker_lines.iter().map(|event| event["type"].as_str().unwrap()).collect();
    assert_eq!(types, [event_types::CLONE_START, event_types::TASK_CREATED]);

    // Undecodable bytes raise at fork time, and the failed fork writes no child chat log.
    let other = create_node(&store, "other", None, TaskProfile::Manager).await;
    append_user(&store, &other.id, "ok").await;
    let mut log =
      fs::OpenOptions::new().append(true).open(store.chat_events_path(&other.id)).unwrap();
    std::io::Write::write_all(&mut log, b"\xff\xfe\n").unwrap();
    drop(log);
    let logs_before = chat_logs(&store);

    let error = store.fork_session(&other.id, None, None).await.unwrap_err();

    assert!(matches!(error, StoreError::Invalid(_)));
    assert_eq!(chat_logs(&store), logs_before);
  }

  #[tokio::test]
  async fn fork_refuses_an_event_index_outside_the_parent_log_and_writes_nothing() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let parent = create_node(&store, "parent", None, TaskProfile::Manager).await;
    let dirs_before = session_dirs(&store);

    for index in [-1, 1] {
      let error = store.fork_session(&parent.id, Some(index), None).await.unwrap_err();
      assert!(matches!(&error, StoreError::Invalid(message) if message.contains("out of range")));
    }
    assert_eq!(session_dirs(&store), dirs_before);
  }

  #[tokio::test]
  async fn elone_writes_successor_pointer_and_archives_parent() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let parent = create_node(&store, "parent", None, TaskProfile::Manager).await;

    let child = elone(&store, &parent.id).await.unwrap();

    let fresh_parent = store.read_metadata_fresh(&parent.id).unwrap().unwrap();
    assert_eq!(fresh_parent.successor_session_id.as_deref(), Some(child.id.as_str()));
    assert_eq!(fresh_parent.status, SessionStatus::Archived);
  }

  #[tokio::test]
  async fn elone_restages_a_source_that_changed_before_the_control_lock() {
    let home = tempfile::tempdir().unwrap();
    let store = std::sync::Arc::new(make_store(home.path()));
    let source = create_node(&store, "source", None, TaskProfile::Manager).await;
    let dirs_before = session_dirs(&store).len();

    let guard = store.control_lock().await;
    let elone = tokio::spawn({
      let (store, id) = (std::sync::Arc::clone(&store), source.id.clone());
      async move { elone(&store, &id).await }
    });
    // The staged child directory shows that the elone read the source and now waits for the lock.
    while session_dirs(&store).len() == dirs_before {
      tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    {
      let _session_guard = store.lock_for(&source.id).await;
      let mut fresh = store.read_metadata_fresh(&source.id).unwrap().unwrap();
      fresh.name = "renamed".to_string();
      store.save_metadata_locked(&mut fresh, false).unwrap();
    }
    guard.release().await.unwrap();

    let child = elone.await.unwrap().unwrap();
    assert_eq!(child.name, "Erenamed");
    assert_eq!(session_dirs(&store).len(), dirs_before + 1, "the stale staging is removed");
  }

  #[tokio::test]
  async fn archiving_a_source_patches_the_cached_tree_index() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let source = create_node(&store, "archive-source", None, TaskProfile::Manager).await;
    let successor = create_node(&store, "archive-successor", None, TaskProfile::Manager).await;
    let initial = store.task_tree_snapshot().unwrap();
    let builds = store.task_tree_index_build_count();
    assert_eq!(initial.meta(&source.id).unwrap().status, SessionStatus::Active);

    store.archive_source(&source.id, &successor.id).await.unwrap();

    let patched = store.task_tree_snapshot().unwrap();
    assert_eq!(
      store.task_tree_index_build_count(),
      builds,
      "the one-session status change patches in place"
    );
    assert_eq!(patched.meta(&source.id).unwrap().status, SessionStatus::Archived);
    assert_eq!(patched.build_id(), initial.build_id() + 1);
  }

  #[tokio::test]
  async fn successor_chain_walks_across_three_elone_generations() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let gen0 = create_node(&store, "G0", None, TaskProfile::Manager).await;

    let gen1 = elone(&store, &gen0.id).await.unwrap();
    let gen2 = elone(&store, &gen1.id).await.unwrap();
    let gen3 = elone(&store, &gen2.id).await.unwrap();

    let resolved = store.resolve_successor_chain(&gen0.id).unwrap();
    assert_eq!(resolved.last().unwrap().id, gen3.id);
  }

  #[tokio::test]
  async fn clone_child_manager_copies_position_and_stays_childless() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let root = create_with_goal(&store, "root", None, TaskProfile::Manager, "project").await;
    let source =
      create_with_goal(&store, "source", Some(&root.id), TaskProfile::Manager, "feature").await;
    let source_child =
      create_node(&store, "source-child", Some(&source.id), TaskProfile::Manager).await;
    let rule = store.store_prompt_body("the user's rule").unwrap();
    let subtree_ref = rule.clone();
    store
      .mutate_fresh(&source.id, false, true, |meta| {
        meta.subtree_prompt_ref = Some(subtree_ref);
        meta.node_prompt_ref = Some("sha-node".to_string());
        meta.group = Some("quant".to_string());
        Ok(true)
      })
      .await
      .unwrap();

    let clone = store.fork_session(&source.id, None, None).await.unwrap();

    let fresh = store.get_session(&clone.id).await.unwrap().unwrap();
    assert_eq!(fresh.task_parent_id.as_deref(), Some(root.id.as_str()));
    assert_eq!(fresh.profile, TaskProfile::Manager);
    assert_eq!(fresh.task.as_ref().map(|task| task.goal.as_str()), Some("feature"));
    assert_eq!(fresh.group.as_deref(), Some("quant"));
    assert_eq!(fresh.subtree_prompt_ref, Some(rule));
    assert_eq!(fresh.node_prompt_ref.as_deref(), Some("sha-node"));
    assert_eq!(fresh.parent_session_id.as_deref(), Some(source.id.as_str()));
    assert!(store.child_ids(&clone.id).unwrap().is_empty());
    // The source keeps its position and its subtree.
    let fresh_source = store.get_session(&source.id).await.unwrap().unwrap();
    assert_eq!(fresh_source.task_parent_id.as_deref(), Some(root.id.as_str()));
    let fresh_child = store.get_session(&source_child.id).await.unwrap().unwrap();
    assert_eq!(fresh_child.task_parent_id.as_deref(), Some(source.id.as_str()));
    assert_eq!(store.task_state(&source.id).unwrap(), "open");
  }

  #[tokio::test]
  async fn clone_root_manager_is_a_root() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let root = create_with_goal(&store, "root", None, TaskProfile::Manager, "project").await;

    let clone = store.fork_session(&root.id, None, None).await.unwrap();

    let fresh = store.get_session(&clone.id).await.unwrap().unwrap();
    assert_eq!(fresh.task_parent_id, None);
  }

  #[tokio::test]
  async fn elone_moves_subtree_and_archives_source() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let root = create_node(&store, "root", None, TaskProfile::Manager).await;
    let source = create_node(&store, "source", Some(&root.id), TaskProfile::Manager).await;
    let still_child = create_node(&store, "c1", Some(&source.id), TaskProfile::Manager).await;
    let running = create_node(&store, "c2", Some(&source.id), TaskProfile::Worker).await;
    {
      let guard = store.control_lock().await;
      store
        .register_run_locked(&guard, &running.id, queued_run(&running.id, "run-queued"), None)
        .await
        .unwrap();
    }

    let new = elone(&store, &source.id).await.unwrap();

    assert_eq!(
      store.get_session(&still_child.id).await.unwrap().unwrap().task_parent_id.as_deref(),
      Some(new.id.as_str())
    );
    assert_eq!(
      store.get_session(&running.id).await.unwrap().unwrap().task_parent_id.as_deref(),
      Some(new.id.as_str())
    );
    let mut children = store.child_ids(&new.id).unwrap();
    children.sort();
    let mut expected = vec![still_child.id.clone(), running.id.clone()];
    expected.sort();
    assert_eq!(children, expected);
    let closes = store
      .load_all_facts(&source.id)
      .unwrap()
      .into_iter()
      .filter(|event| event["type"].as_str() == Some(event_types::TASK_CLOSED))
      .collect::<Vec<_>>();
    assert_eq!(closes.len(), 1);
    assert_eq!(closes[0]["outcome"].as_str(), Some("archived"));
    assert_eq!(closes[0]["report_to"].to_value(), Value::Null);
    let fresh_source = store.read_metadata_fresh(&source.id).unwrap().unwrap();
    assert_eq!(fresh_source.status, SessionStatus::Archived);
    assert_eq!(fresh_source.successor_session_id.as_deref(), Some(new.id.as_str()));
  }

  #[tokio::test]
  async fn elone_moves_children_created_after_the_cut() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let root = create_node(&store, "root", None, TaskProfile::Manager).await;
    let source = create_node(&store, "source", Some(&root.id), TaskProfile::Manager).await;
    // The cut at index 0 copies only the creation fact, and this child is created after that point.
    let late_child =
      create_node(&store, "late-child", Some(&source.id), TaskProfile::Manager).await;

    let new = elone(&store, &source.id).await.unwrap();

    assert_eq!(
      store.get_session(&late_child.id).await.unwrap().unwrap().task_parent_id.as_deref(),
      Some(new.id.as_str())
    );
    assert_eq!(store.child_ids(&new.id).unwrap(), vec![late_child.id.clone()]);
    let copied: Vec<String> = store
      .load_chat_events_sync(&new.id)
      .unwrap()
      .iter()
      .map(|event| event["type"].as_str().unwrap().to_string())
      .collect();
    assert_eq!(
      copied,
      [event_types::TASK_CREATED, event_types::CLONE_START, event_types::TASK_CREATED]
    );
  }

  #[tokio::test]
  async fn elone_rebinds_scheduled_bindings_and_copies_cron_bookkeeping() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let source = create_node(&store, "source", None, TaskProfile::Manager).await;
    let slots = json!({"nightly": {
      "last_scheduled_run": "2026-01-02T03:04:05+00:00",
      "last_scheduled_cron": "0 3 * * *",
      "last_run_status": "success",
    }});
    let mut cron = Map::new();
    cron.insert("task_schedule_slots".to_string(), slots.clone());
    {
      let guard = store.control_lock().await;
      store.update_slot_fields_locked(&guard, &source.id, "cron", cron).await.unwrap();
    }

    // The test store's binding mover reports that it moved a binding, so the elone copies the scheduler fields.
    let new = elone(&store, &source.id).await.unwrap();

    let fresh = store.get_session(&new.id).await.unwrap().unwrap();
    assert_eq!(fresh.extra("task_schedule_slots"), Some(&slots));
  }

  #[tokio::test]
  async fn elone_with_unfinished_run_refuses_and_writes_nothing() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let source = create_node(&store, "source", None, TaskProfile::Manager).await;
    {
      let guard = store.control_lock().await;
      store
        .register_run_locked(&guard, &source.id, queued_run(&source.id, "run-queued"), None)
        .await
        .unwrap();
    }
    let dirs_before = session_dirs(&store);
    let source_before = store.read_metadata_fresh(&source.id).unwrap().unwrap();

    let error = elone(&store, &source.id).await.unwrap_err();

    assert!(matches!(&error, StoreError::Conflict(blockers) if blockers.len() == 1));
    assert_eq!(session_dirs(&store), dirs_before);
    let source_after = store.read_metadata_fresh(&source.id).unwrap().unwrap();
    assert_eq!(source_after.status, source_before.status);
    assert_eq!(source_after.successor_session_id, None);
  }

  #[tokio::test]
  async fn worker_source_clone_and_elone_keep_the_ordinary_shape() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let root = create_node(&store, "root", None, TaskProfile::Manager).await;
    let worker = create_node(&store, "worker", Some(&root.id), TaskProfile::Worker).await;

    let clone = store.fork_session(&worker.id, None, None).await.unwrap();
    let fresh_clone = store.get_session(&clone.id).await.unwrap().unwrap();
    assert_eq!(fresh_clone.profile, TaskProfile::Manager);
    assert_eq!(fresh_clone.task_parent_id, None);
    assert!(fresh_clone.name.starts_with('C'));

    let elone = elone(&store, &worker.id).await.unwrap();
    let fresh_elone = store.get_session(&elone.id).await.unwrap().unwrap();
    assert_eq!(fresh_elone.profile, TaskProfile::Manager);
    assert_eq!(fresh_elone.task_parent_id, None);
    assert!(fresh_elone.name.starts_with('E'));
    let fresh_worker = store.read_metadata_fresh(&worker.id).unwrap().unwrap();
    assert_eq!(fresh_worker.status, SessionStatus::Archived);
    assert_eq!(fresh_worker.successor_session_id.as_deref(), Some(elone.id.as_str()));
  }

  #[tokio::test]
  async fn clone_and_elone_write_nothing_into_the_tree_parent_log() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let root = create_node(&store, "root", None, TaskProfile::Manager).await;
    let source = create_node(&store, "source", Some(&root.id), TaskProfile::Manager).await;
    let log_before = fs::read(store.chat_events_path(&root.id)).unwrap();

    store.fork_session(&source.id, None, None).await.unwrap();
    elone(&store, &source.id).await.unwrap();

    assert_eq!(fs::read(store.chat_events_path(&root.id)).unwrap(), log_before);
  }

  #[tokio::test]
  async fn closed_parent_refuses_clone_and_elone() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let root = create_node(&store, "root", None, TaskProfile::Manager).await;
    let source = create_node(&store, "source", Some(&root.id), TaskProfile::Manager).await;
    archive_task(&store, &root.id).await;
    let dirs_before = session_dirs(&store);

    let clone_error = store.fork_session(&source.id, None, None).await.unwrap_err();
    assert!(matches!(&clone_error, StoreError::Conflict(blockers) if blockers.len() == 1));
    let elone_error = elone(&store, &source.id).await.unwrap_err();
    assert!(matches!(&elone_error, StoreError::Conflict(blockers) if blockers.len() == 1));

    assert_eq!(session_dirs(&store), dirs_before);
  }

  #[tokio::test]
  async fn cloned_open_manager_is_authorized_under_open_parent() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let root = create_node(&store, "root", None, TaskProfile::Manager).await;
    let source = create_node(&store, "source", Some(&root.id), TaskProfile::Manager).await;
    append_user(&store, &source.id, "the user's instruction").await;

    let clone = store.fork_session(&source.id, None, None).await.unwrap();

    assert!(store.check_task_authorization(&clone.id).is_ok());
  }

  #[tokio::test]
  async fn archived_source_successor_starts_open() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let source = create_node(&store, "source", None, TaskProfile::Manager).await;
    archive_task(&store, &source.id).await;
    assert_eq!(store.task_state(&source.id).unwrap(), "archived");

    let new = elone(&store, &source.id).await.unwrap();

    assert_eq!(store.task_state(&new.id).unwrap(), "open");
  }

  #[tokio::test]
  async fn clone_of_an_archived_source_under_an_open_parent_starts_open() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let root = create_node(&store, "root", None, TaskProfile::Manager).await;
    let source = create_node(&store, "source", Some(&root.id), TaskProfile::Manager).await;
    archive_task(&store, &source.id).await;
    assert_eq!(store.task_state(&source.id).unwrap(), "archived");

    let clone = store.fork_session(&source.id, None, None).await.unwrap();

    assert_eq!(store.task_state(&clone.id).unwrap(), "open");
  }

  /// A creation and an elone read their parent and source ahead of the control lock; what lands before they take it
  /// decides.
  #[tokio::test]
  #[ignore = "integration"]
  async fn what_lands_while_a_create_or_an_elone_waits_for_the_lock_decides_it() {
    let home = tempfile::tempdir().unwrap();
    let store = std::sync::Arc::new(make_store(home.path()));
    let parent = create_node(&store, "parent", None, TaskProfile::Manager).await;
    let source = create_node(&store, "source", None, TaskProfile::Manager).await;

    // The parent is archived while a child's creation waits.
    let guard = store.control_lock().await;
    let create = tokio::spawn({
      let (store, id) = (std::sync::Arc::clone(&store), parent.id.clone());
      async move {
        let request = CreateTask {
          request_id: "child".to_string(),
          task_parent_id: Some(id),
          profile: TaskProfile::Manager,
          task: None,
          name: None,
          backend: None,
          group: None,
          session_id: None,
        };
        store.create_task(request, TaskCaller::Operator, Map::new()).await
      }
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let event = archived_close_event(
      &parent.id,
      "waits",
      "archived by the user",
      None,
      None,
      None,
      ACTOR_USER,
      &[],
      &[],
    );
    store.append_control_fact(&guard, &parent.id, event).await.unwrap();
    store.invalidate_tree_index();
    guard.release().await.unwrap();
    let refused = create.await.unwrap();
    assert!(matches!(refused, Err(StoreError::Conflict(_))), "{refused:?}");

    // A run starts on the source while its elone waits.
    let guard = store.control_lock().await;
    let elone = tokio::spawn({
      let (store, id) = (std::sync::Arc::clone(&store), source.id.clone());
      async move { elone(&store, &id).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let run = serde_json::from_value(serde_json::json!({
      "id": "run-1", "session_id": source.id, "kind": "manager_turn"
    }))
    .unwrap();
    store.register_run_locked(&guard, &source.id, run, None).await.unwrap();
    guard.release().await.unwrap();
    let refused = elone.await.unwrap();
    assert!(matches!(refused, Err(StoreError::Conflict(_))), "{refused:?}");
  }
}

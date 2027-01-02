/// The session the fold tests read: its pages sit under a root no host has.
fn synthetic_session() -> FoldSession<'static> {
  FoldSession {
    id: "synthetic",
    page_root: "/absolute_filepath/home/sessions/synthetic/artifacts/".to_string(),
  }
}

/// Fold `events`, which start at absolute history position `offset`, into `facts` holding the history before them.
fn fold_task_facts(events: &[Value]) -> StoreResult<TaskFacts> {
  let events =
    events.iter().map(|event| Arc::new(ChatEvent::from_value(event))).collect::<Vec<_>>();
  let mut facts = TaskFacts::default();
  let mut never_stop = || false;
  assert!(fold_task_facts_from(
    &synthetic_session(),
    &mut facts,
    &events,
    0,
    &mut never_stop,
    None
  )?);
  Ok(facts)
}

use crate::control_events;
use crate::store::test_support::AnchorReconciler;
use crate::test_doubles::{InertHooks, MovedBindings};
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::SystemTime;

use charliebot_core::metadata_slot::{MetadataFile, MetadataSlot, SlotField};
use charliebot_core::parallel_walk;
use serde_json::{Map, Value, json};

use crate::ChatEvent;
use crate::compact::CompactValue;
use crate::hooks::EmptyRuntimeEventHooks;
use crate::metadata::EventRef;

use super::*;
use crate::metadata::{TaskApprover, TaskProfile, TaskSpec, TaskType};
use crate::page_links::FoldSession;
use crate::run_records::{RunKind, RunOutcome, RunOutcomeKind, RunRecord};
use crate::store::test_support::TestStoreBuilder;
use crate::store::{AccountLabelKeeper, SequenceArchiveHook, StoreHooks};
use crate::streaming::{SIDEBAR_CHANNEL, Subscription};
use crate::tree_index_renew::TREE_INDEX_SWEEP_SLICES;

/// The heading pattern `^\s{0,3}#{1,6}(\s|$)`: up to three leading spaces, one to six marks, then
/// whitespace or the line's end.
#[test]
fn markdown_heading_lines_match_the_pattern() {
  for line in ["# Title", "## Sub", "###### six", "#", "  ## indented", "   # three", "\t# tabbed"]
  {
    assert!(is_markdown_heading(line), "{line:?} is a heading");
  }
  for line in ["####### seven", "    # four spaces", "#no space", "  #x", "plain content", ""] {
    assert!(!is_markdown_heading(line), "{line:?} is not a heading");
  }
}

struct TestAccountLabels;

impl AccountLabelKeeper for TestAccountLabels {
  fn record_account_label(
    &self,
    meta: &mut SessionMetadata,
    label: Option<&str>,
  ) -> StoreResult<bool> {
    let value = label.map_or(Value::Null, |value| Value::String(value.to_string()));
    if meta.extra("account_label") == Some(&value) {
      return Ok(false);
    }
    meta.set_extra("account_label", value);
    Ok(true)
  }

  fn account_label(&self, meta: &SessionMetadata) -> Option<String> {
    meta.extra("account_label").and_then(Value::as_str).map(str::to_string)
  }
}

fn slots() -> Vec<MetadataSlot> {
  vec![
    MetadataSlot {
      owner: "cron",
      on: MetadataFile::Session,
      after: Some("backend"),
      fields: vec![SlotField { name: "task_schedule_slots", default: Value::Null }],
    },
    MetadataSlot {
      owner: "slack",
      on: MetadataFile::Session,
      after: Some("successor_session_id"),
      fields: vec![SlotField { name: "slack_fixture_ts", default: Value::Null }],
    },
  ]
}

pub(crate) fn make_store(home: &Path) -> Store {
  make_store_with_archive(home, Arc::new(InertHooks))
}

fn make_store_with_archive(home: &Path, sequence_archive: Arc<dyn SequenceArchiveHook>) -> Store {
  fs::create_dir_all(home).unwrap();
  let hooks = StoreHooks {
    account_labels: Some(Arc::new(TestAccountLabels)),
    anchor_reconciler: Some(Arc::new(AnchorReconciler)),
    sequence_listing: Some(Arc::new(InertHooks)),
    runtime_events: Some(Arc::new(EmptyRuntimeEventHooks)),
    sequence_archive: Some(sequence_archive),
    sequence_binding_mover: Some(Arc::new(MovedBindings)),
  };
  TestStoreBuilder::new(home).slots(slots()).hooks(hooks).build().unwrap()
}

pub(crate) async fn create_node(
  store: &Store,
  request_id: &str,
  parent: Option<&str>,
  profile: TaskProfile,
) -> SessionMetadata {
  store
    .create_task(
      CreateTask {
        request_id: request_id.to_string(),
        task_parent_id: parent.map(str::to_string),
        profile,
        task: (profile == TaskProfile::Worker)
          .then(|| TaskSpec { goal: request_id.to_string(), ..TaskSpec::default() }),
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

async fn create_unnamed_node(store: &Store, request_id: &str) -> SessionMetadata {
  store
    .create_task(
      CreateTask {
        request_id: request_id.to_string(),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: None,
        name: None,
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

fn user_event(content: Value) -> Value {
  json!({"type": "user", "content": content})
}

pub(crate) async fn append(store: &Store, session_id: &str, event: Value) {
  store.append_chat_event(session_id, event).await.unwrap();
}

#[tokio::test]
async fn create_replay_and_slot_updates_preserve_the_original_node() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let root = create_node(&store, "root-request", None, TaskProfile::Manager).await;
  let mut values = Map::new();
  values.insert("slack_fixture_ts".to_string(), json!("before"));
  let child_request = CreateTask {
    request_id: "child-request".to_string(),
    task_parent_id: Some(root.id.clone()),
    profile: TaskProfile::Worker,
    task: Some(TaskSpec {
      goal: "child goal".to_string(),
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
    name: Some("Child".to_string()),
    backend: Some("synthetic".to_string()),
    group: Some("group-a".to_string()),
    session_id: None,
  };
  let child = store.create_task(child_request.clone(), TaskCaller::System, values).await.unwrap();
  let event_count = store.load_chat_events_sync(&child.id).unwrap().len();
  let replay = store.create_task(child_request, TaskCaller::System, Map::new()).await.unwrap();
  assert_eq!(replay.created_by_event, child.created_by_event);
  assert_eq!(store.load_chat_events_sync(&child.id).unwrap().len(), event_count);

  let guard = store.control_lock().await;
  let mut update = Map::new();
  update.insert("slack_fixture_ts".to_string(), json!("after"));
  let updated =
    store.update_task_slot_fields_locked(&guard, &child.id, "slack", update).await.unwrap();
  assert_eq!(updated.extra("slack_fixture_ts"), Some(&json!("after")));
  assert_eq!(updated.backend, "synthetic");
  assert_eq!(updated.task_parent_id.as_deref(), Some(root.id.as_str()));
}

#[tokio::test]
async fn record_native_anchor_reset_clears_only_the_held_conversation() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let node = create_node(&store, "native-anchor", None, TaskProfile::Manager).await;
  store.persist_cc_session_id(&node.id, "previous-conversation", None).await.unwrap();

  store
    .record_native_anchor_with_reset(&node.id, "prompt-hash", "synthetic", Some("model-a"), true)
    .await
    .unwrap();

  let updated = store.read_metadata_fresh(&node.id).unwrap().unwrap();
  assert_eq!(updated.native_prompt_hash.as_deref(), Some("prompt-hash"));
  assert_eq!(updated.native_backend.as_deref(), Some("synthetic"));
  assert_eq!(updated.native_model.as_deref(), Some("model-a"));
  assert_eq!(updated.cc_session_id, None);
  assert_eq!(updated.cc_session_started_at, None);
}

#[tokio::test]
async fn gate_requires_an_open_manager_chain() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let root = create_node(&store, "root", None, TaskProfile::Manager).await;
  let child = create_node(&store, "child", Some(&root.id), TaskProfile::Manager).await;
  let grandchild = create_node(&store, "grandchild", Some(&child.id), TaskProfile::Manager).await;

  assert!(store.check_task_authorization(&root.id).is_ok());
  assert!(store.check_task_authorization(&grandchild.id).is_ok());

  for state in ["completed", "cancelled", "archived"] {
    let guard = store.control_lock().await;
    let event = control_events::build_control_event(
      "task_closed",
      ACTOR_SYSTEM,
      &root.id,
      None,
      None,
      [("outcome".to_string(), json!(state))],
    );
    store.append_control_fact(&guard, &root.id, event).await.unwrap();
    drop(guard);
    let error = store.check_task_authorization(&grandchild.id).unwrap_err();
    assert_eq!(
      error.to_string(),
      format!("Delegation blocked: ancestor task {} is {state}; open it first", root.id)
    );
    let guard = store.control_lock().await;
    let reopen =
      control_events::build_control_event("task_reopened", ACTOR_SYSTEM, &root.id, None, None, []);
    store.append_control_fact(&guard, &root.id, reopen).await.unwrap();
  }

  let worker = create_node(&store, "worker", Some(&child.id), TaskProfile::Worker).await;
  let error = store.check_task_authorization(&worker.id).unwrap_err();
  assert_eq!(
    error.to_string(),
    format!("task {} is not a manager; agent calls run only under a manager task", worker.id)
  );
}

#[tokio::test]
async fn gate_allows_manager_chain_without_user_message_and_across_clone_markers() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let root = create_node(&store, "root", None, TaskProfile::Manager).await;
  let child = create_node(&store, "child", Some(&root.id), TaskProfile::Manager).await;
  let grandchild = create_node(&store, "grandchild", Some(&child.id), TaskProfile::Manager).await;
  for session_id in [&root.id, &child.id, &grandchild.id] {
    append(&store, session_id, json!({"type": "agent_message", "content": "take off"})).await;
    append(&store, session_id, json!({"type": "scheduled_trigger", "content": "take off"})).await;
    append(&store, session_id, json!({"type": "child_report", "content": "take off"})).await;
    append(&store, session_id, user_event(json!([{"type": "tool_result", "content": "take off"}])))
      .await;
  }
  assert!(store.check_task_authorization(&grandchild.id).is_ok());

  let clone = create_node(&store, "clone", Some(&root.id), TaskProfile::Manager).await;
  append(&store, &clone.id, json!({"type": "clone_start"})).await;
  assert!(store.check_task_authorization(&clone.id).is_ok());
}

#[tokio::test]
async fn agent_create_allows_worker_without_user_message_and_blocks_closed_chain() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let root = create_node(&store, "agent-root", None, TaskProfile::Manager).await;
  append(&store, &root.id, json!({"type": "scheduled_trigger", "content": "cron tick"})).await;

  let manager_request = CreateTask {
    request_id: "agent-manager-child".to_string(),
    task_parent_id: Some(root.id.clone()),
    profile: TaskProfile::Manager,
    task: None,
    name: Some("coordination child".to_string()),
    backend: Some("synthetic".to_string()),
    group: None,
    session_id: None,
  };
  let child = store
    .create_task(manager_request, TaskCaller::Agent { session_id: root.id.clone() }, Map::new())
    .await
    .unwrap();

  let worker_request = CreateTask {
    request_id: "agent-worker-child".to_string(),
    task_parent_id: Some(root.id.clone()),
    profile: TaskProfile::Worker,
    task: Some(TaskSpec { goal: "implementation child".to_string(), ..TaskSpec::default() }),
    name: Some("implementation child".to_string()),
    backend: Some("synthetic".to_string()),
    group: None,
    session_id: None,
  };
  assert!(
    store
      .create_task(
        worker_request.clone(),
        TaskCaller::Agent { session_id: root.id.clone() },
        Map::new()
      )
      .await
      .is_ok()
  );

  let guard = store.control_lock().await;
  let close = control_events::build_control_event(
    "task_closed",
    ACTOR_SYSTEM,
    &root.id,
    None,
    None,
    [("outcome".to_string(), json!("completed"))],
  );
  store.append_control_fact(&guard, &root.id, close).await.unwrap();
  drop(guard);

  let blocked = store
    .create_task(
      CreateTask {
        request_id: "closed-ancestor-worker".to_string(),
        task_parent_id: Some(child.id.clone()),
        profile: worker_request.profile,
        task: worker_request.task,
        name: worker_request.name,
        backend: worker_request.backend,
        group: worker_request.group,
        session_id: worker_request.session_id,
      },
      TaskCaller::Agent { session_id: child.id.clone() },
      Map::new(),
    )
    .await
    .unwrap_err();
  assert_eq!(blocked.status_code(), Some(403));
  assert_eq!(
    blocked.to_string(),
    format!("Delegation blocked: ancestor task {} is completed; open it first", root.id)
  );

  let verify_request = CreateTask {
    task: Some(TaskSpec {
      goal: "verify the change".to_string(),
      repo_path: None,
      base_branch: None,
      task_type: Some(TaskType::Verify),
      keep_worktree: false,
      cold_read: None,
      approver: TaskApprover::User,
      improve_host: None,
      needs_images: false,
      force_push_branch: None,
    }),
    request_id: "closed-ancestor-verify".to_string(),
    task_parent_id: Some(child.id.clone()),
    profile: TaskProfile::Worker,
    name: Some("verify child".to_string()),
    backend: Some("synthetic".to_string()),
    group: None,
    session_id: None,
  };
  let verify_blocked = store
    .create_task(verify_request, TaskCaller::Agent { session_id: child.id }, Map::new())
    .await
    .unwrap_err();
  assert_eq!(verify_blocked.status_code(), Some(403));
}

#[tokio::test]
async fn task_index_archive_activity_and_successor_reads_follow_durable_state() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let root = create_node(&store, "root", None, TaskProfile::Manager).await;
  let child = create_node(&store, "child", Some(&root.id), TaskProfile::Manager).await;
  let leaf = create_node(&store, "leaf", Some(&child.id), TaskProfile::Worker).await;
  assert_eq!(store.ancestor_ids(&leaf.id).unwrap(), [child.id.clone(), root.id.clone()]);
  let child_ids = store.child_ids(&root.id).unwrap();
  assert_eq!(child_ids.len(), 1);
  assert_eq!(child_ids[0], child.id);
  assert_eq!(store.descendant_ids(&root.id).unwrap(), [child.id.clone(), leaf.id.clone()]);

  let run = RunRecord {
    charliebot_home: None,
    id: "queued-run".to_string(),
    session_id: leaf.id.clone(),
    kind: RunKind::Work,
    input_event_ids: Vec::new(),
    task_spec_hash: None,
    task_spec_ref: None,
    prompt_snapshot_ref: None,
    retry_of_run_id: None,
    review_of_run_id: None,
    backend: Some("synthetic".to_string()),
    model: None,
    native_session_id: None,
    pid: None,
    pid_start: None,
    started_at: None,
    ended_at: None,
    exit_code: None,
    error: None,
    repo_path: None,
    base_branch: None,
    branch_name: None,
    worktree_path: None,
    work_commits: None,
    review_start_sha: None,
    force_push_start_sha: None,
    sequence_ref: None,
    raw_log_ref: None,
    events_ref: None,
    result_ref: None,
    claimed_at: None,
    held_since: None,
    output_keys: Vec::new(),
    extra: Map::new(),
  };
  let guard = store.control_lock().await;
  store.register_run_locked(&guard, &leaf.id, run, None).await.unwrap();
  assert_eq!(store.task_tree_activity(&leaf.id).unwrap().work_state, "waiting");
  let stopped = control_events::build_control_event(
    "run_stop_requested",
    ACTOR_SYSTEM,
    &leaf.id,
    None,
    None,
    [
      ("request_id".to_string(), json!("cancel-queued")),
      ("run_id".to_string(), json!("queued-run")),
    ],
  );
  store.append_control_fact(&guard, &leaf.id, stopped).await.unwrap();
  let close = control_events::build_control_event(
    "task_closed",
    ACTOR_SYSTEM,
    &root.id,
    None,
    None,
    [("outcome".to_string(), json!("archived"))],
  );
  store.append_control_fact(&guard, &root.id, close).await.unwrap();
  drop(guard);
  store.invalidate_tree_index();
  assert!(store.archived_of(&leaf.id).unwrap());
  let mut archived = store.derived_archived_ids().unwrap().as_ref().clone();
  archived.sort();
  let mut expected_archived = vec![root.id.clone(), child.id.clone(), leaf.id.clone()];
  expected_archived.sort();
  assert_eq!(archived, expected_archived);
  let active: Vec<String> = store
    .list_sessions(Some(SessionStatus::Active), None, None)
    .unwrap()
    .rows
    .iter()
    .map(|meta| meta.id.clone())
    .collect();
  assert!(!active.contains(&leaf.id));
  let archived_listing =
    store.list_sessions(Some(SessionStatus::Archived), None, None).unwrap().rows;
  let mut archived_listing_ids: Vec<&str> =
    archived_listing.iter().map(|meta| meta.id.as_str()).collect();
  archived_listing_ids.sort();
  let mut expected_listing_ids = vec![root.id.as_str(), child.id.as_str(), leaf.id.as_str()];
  expected_listing_ids.sort();
  assert_eq!(archived_listing_ids, expected_listing_ids);
  assert!(
    archived_listing.iter().all(|meta| meta.status == SessionStatus::Archived),
    "a derived-archived row is labelled archived in an archived listing"
  );
  let archived_page = store.list_archived_page(None, 10, None).unwrap();
  let archived_page_ids: Vec<String> =
    archived_page.sessions.into_iter().map(|meta| meta.id).collect();
  assert!(archived_page_ids.contains(&root.id));
  assert!(archived_page_ids.contains(&child.id));
  assert!(archived_page_ids.contains(&leaf.id));
  assert_eq!(store.read_metadata_fresh(&leaf.id).unwrap().unwrap().status, SessionStatus::Active);
  assert_eq!(store.task_tree_activity(&leaf.id).unwrap().work_state, "idle");

  let successor = create_node(&store, "successor", None, TaskProfile::Manager).await;
  let guard = store.control_lock().await;
  store
    .mutate_fresh(&root.id, false, true, |meta| {
      meta.successor_session_id = Some(successor.id.clone());
      Ok(true)
    })
    .await
    .unwrap();
  drop(guard);
  store.invalidate_tree_index();
  let chain = store.resolve_successor_chain(&root.id).unwrap();
  assert_eq!(
    chain.iter().map(|meta| meta.id.as_str()).collect::<Vec<_>>(),
    [root.id.as_str(), successor.id.as_str()]
  );
  assert_eq!(
    store
      .deliver_to_successor(&root.id, json!({"type": "agent_message", "content": "forwarded"}))
      .await
      .unwrap(),
    Some(successor.id.clone())
  );
  let event = store.load_chat_events_sync(&successor.id).unwrap().pop().unwrap();
  assert_eq!(event["origin_session_id"].as_str(), Some(root.id.as_str()));
}

/// A session whose parent metadata is gone cannot answer its own ancestry read, but the index
/// still builds for every other tree: the orphan counts as open and its own chain read fails.
#[tokio::test]
async fn a_missing_parent_metadata_still_lets_the_index_build() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let parent = create_node(&store, "gone-parent", None, TaskProfile::Manager).await;
  let child = create_node(&store, "dangling-child", Some(&parent.id), TaskProfile::Worker).await;
  std::fs::remove_file(store.metadata_path(&parent.id)).unwrap();
  store.invalidate_cache(&parent.id);
  store.invalidate_tree_index();

  let index = store.tree_index().unwrap();
  assert!(index.metas.contains_key(&child.id), "the orphan's own metadata still indexes");
  assert!(!index.metas.contains_key(&parent.id));
  assert!(!store.archived_of(&child.id).unwrap(), "a missing ancestor lends no archive state");
  assert!(store.ancestor_ids(&child.id).is_err(), "the broken chain still fails its own read");
}

#[tokio::test]
async fn tree_index_reuses_cached_metadata_and_shares_its_snapshot() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let root = create_node(&store, "index-root", None, TaskProfile::Manager).await;
  let child = create_node(&store, "index-child", Some(&root.id), TaskProfile::Manager).await;
  let leaf = create_node(&store, "index-leaf", Some(&child.id), TaskProfile::Worker).await;
  for id in [&root.id, &child.id, &leaf.id] {
    store.get_session(id).await.unwrap().unwrap();
  }

  store.invalidate_tree_index();
  store.tree_index_metadata_reads.store(0, Ordering::Relaxed);
  let first = store.tree_index().unwrap();
  let cached = store.fresh_cached_meta(&root.id).unwrap().unwrap();
  let second = store.tree_index().unwrap();

  assert_eq!(store.tree_index_metadata_reads.load(Ordering::Relaxed), 0);
  assert!(Arc::ptr_eq(&cached, first.metas.get(&root.id).unwrap()));
  assert!(Arc::ptr_eq(&first, &second));
  assert!(
    Arc::ptr_eq(&store.derived_archived_ids().unwrap(), &store.derived_archived_ids().unwrap()),
    "the archive ids belong to the shared index, so a reader shares rather than clones them"
  );
  assert_eq!(store.child_ids(&root.id).unwrap(), [child.id]);
}

#[tokio::test]
async fn a_stale_tree_index_serves_its_snapshot_while_a_background_renewal_merges_the_edit() {
  let home = tempfile::tempdir().unwrap();
  let store = Arc::new(make_store(home.path()));
  let root = create_node(&store, "refresh-root", None, TaskProfile::Manager).await;
  store.get_session(&root.id).await.unwrap().unwrap();
  store.invalidate_tree_index();
  let first = store.tree_index().unwrap();
  assert_eq!(store.task_tree_index_build_count(), 1);

  store.enable_background_refresh();
  // An external edit moves one input of the index: the metadata file another process rewrote.
  let path = store.metadata_path(&root.id);
  let mut meta: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
  meta["name"] = Value::String("renamed by another process".to_string());
  fs::write(&path, serde_json::to_string(&meta).unwrap()).unwrap();
  store.expire_tree_index_for_test();
  let stale = store.tree_index().unwrap();
  assert!(
    Arc::ptr_eq(&first, &stale),
    "a read past the TTL serves the snapshot instead of walking the home"
  );

  let mut refreshed = Arc::clone(&first);
  for _ in 0..200 {
    refreshed = store.tree_index().unwrap();
    if !Arc::ptr_eq(&refreshed, &first) {
      break;
    }
    std::thread::sleep(Duration::from_millis(10));
  }
  assert!(
    !Arc::ptr_eq(&refreshed, &first),
    "the background renewal merges the edit into the next index"
  );
  assert_eq!(store.task_tree_index_build_count(), 1, "the edited metadata merges without a build");
  assert_eq!(
    refreshed.metas[&root.id].name, "renamed by another process",
    "the merged session carries the edit"
  );
}

#[tokio::test]
async fn a_stale_tree_index_whose_inputs_hold_keeps_its_build() {
  let home = tempfile::tempdir().unwrap();
  let store = Arc::new(make_store(home.path()));
  let root = create_node(&store, "quiet-root", None, TaskProfile::Manager).await;
  store.get_session(&root.id).await.unwrap().unwrap();
  store.invalidate_tree_index();
  let first = store.tree_index().unwrap();
  assert_eq!(store.task_tree_index_build_count(), 1);

  store.enable_background_refresh();
  store.expire_tree_index_for_test();
  let stale = store.tree_index().unwrap();
  assert!(
    Arc::ptr_eq(&first, &stale),
    "a read past the TTL serves the snapshot instead of walking the home"
  );

  // The home holds every input the build read, so the refresh renews the index's age and walks nothing.
  for _ in 0..200 {
    if !store.tree_index_flight.in_flight() {
      break;
    }
    std::thread::sleep(Duration::from_millis(1));
  }
  assert!(!store.tree_index_flight.in_flight(), "the refresh ends");
  assert!(
    Arc::ptr_eq(&store.tree_index().unwrap(), &first),
    "the index that no input moved stays the index"
  );
  assert_eq!(store.task_tree_index_build_count(), 1, "no walk runs over a home nothing moved in");
}

#[tokio::test]
async fn a_sweep_compares_every_session_within_its_slice_count() {
  let home = tempfile::tempdir().unwrap();
  let store = Arc::new(make_store(home.path()));
  // One session per slice: the edited session, the last of them, is reached only by the last renewal.
  let mut nodes = Vec::new();
  for index in 0..TREE_INDEX_SWEEP_SLICES {
    nodes.push(create_node(&store, &format!("sweep-{index:02}"), None, TaskProfile::Manager).await);
  }
  for node in &nodes {
    store.get_session(&node.id).await.unwrap().unwrap();
  }
  store.invalidate_tree_index();
  let first = store.tree_index().unwrap();
  assert_eq!(store.task_tree_index_build_count(), 1);
  store.enable_background_refresh();

  // An external edit moves the input the sweep reaches last: the index's inputs are sorted by session id, and the
  // last slice covers the last of them.
  let last = first.inputs.last().expect("the built index records every session").session_id.clone();
  let path = store.metadata_path(&last);
  let mut meta: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
  meta["name"] = Value::String("renamed by another process".to_string());
  fs::write(&path, serde_json::to_string(&meta).unwrap()).unwrap();

  // Each of the sweep's renewals compares one slice and marks what moved. The last renewal marks the edit, and the
  // read after it merges the mark.
  for _ in 0..TREE_INDEX_SWEEP_SLICES {
    store.expire_tree_index_for_test();
    store.tree_index().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while store.tree_index_flight.in_flight() {
      assert!(Instant::now() < deadline, "the renewal ends");
      std::thread::yield_now();
    }
  }
  store.expire_tree_index_for_test();
  let index = store.tree_index().unwrap();
  assert_eq!(
    index.metas[&last].name, "renamed by another process",
    "a sweep of TREE_INDEX_SWEEP_SLICES renewals reaches the edited session"
  );
  assert_eq!(
    store.task_tree_index_build_count(),
    1,
    "the moved input merges into the index without a build"
  );
}

#[tokio::test]
async fn a_stale_tree_index_whose_live_history_grew_merges_the_append() {
  let home = tempfile::tempdir().unwrap();
  let store = Arc::new(make_store(home.path()));
  let root = create_node(&store, "history-root", None, TaskProfile::Manager).await;
  store.get_session(&root.id).await.unwrap().unwrap();
  store.invalidate_tree_index();
  let first = store.tree_index().unwrap();
  assert_eq!(store.task_tree_index_build_count(), 1);

  store.enable_background_refresh();
  // Another process appended to the live log: the history identity the build read has moved, so the renewal marks the
  // session for the next read to merge.
  let mut log = OpenOptions::new().append(true).open(store.chat_events_path(&root.id)).unwrap();
  log
    .write_all(
      b"{\"id\":\"external-append\",\"type\":\"user\",\"content\":\"outside the server\"}\n",
    )
    .unwrap();
  drop(log);
  store.expire_tree_index_for_test();
  let stale = store.tree_index().unwrap();
  assert!(
    Arc::ptr_eq(&first, &stale),
    "a read past the TTL serves the snapshot instead of walking the home"
  );

  let mut refreshed = Arc::clone(&first);
  for _ in 0..200 {
    refreshed = store.tree_index().unwrap();
    if !Arc::ptr_eq(&refreshed, &first) {
      break;
    }
    std::thread::sleep(Duration::from_millis(10));
  }
  assert!(
    !Arc::ptr_eq(&refreshed, &first),
    "the background renewal merges the append into the next index"
  );
  assert_eq!(
    store.task_tree_index_build_count(),
    1,
    "the moved history identity merges without a build"
  );
  let sessions_dir = File::open(store.config().sessions_dir()).unwrap();
  let input = read_tree_input(&sessions_dir, &root.id, &mut Vec::with_capacity(96)).unwrap();
  assert_eq!(refreshed.inputs, [input], "the merged history identity matches the append");
}

#[tokio::test]
async fn a_session_added_behind_the_build_merges_into_the_stale_index() {
  let home = tempfile::tempdir().unwrap();
  let store = Arc::new(make_store(home.path()));
  let root = create_node(&store, "add-root", None, TaskProfile::Manager).await;
  store.get_session(&root.id).await.unwrap().unwrap();
  store.invalidate_tree_index();
  let first = store.tree_index().unwrap();
  let builds = store.task_tree_index_build_count();

  // Another process creates a session directory the build never read. Its arrival moves the sessions directory's
  // identity, so the renewal walks the names, finds the one the build lacks and marks it for the next read to merge.
  let other = make_store(home.path());
  let added = create_node(&other, "added-behind-the-build", None, TaskProfile::Manager).await;
  store.enable_background_refresh();
  store.expire_tree_index_for_test();
  let stale = store.tree_index().unwrap();
  assert!(
    Arc::ptr_eq(&first, &stale),
    "a read past the TTL serves the snapshot instead of walking the home"
  );

  let mut refreshed = Arc::clone(&first);
  for _ in 0..200 {
    refreshed = store.tree_index().unwrap();
    if !Arc::ptr_eq(&refreshed, &first) {
      break;
    }
    std::thread::sleep(Duration::from_millis(10));
  }
  assert!(!Arc::ptr_eq(&refreshed, &first), "the new session directory merges into the next index");
  assert_eq!(
    store.task_tree_index_build_count(),
    builds,
    "the new session directory merges without a build"
  );
  assert!(
    refreshed.metas.contains_key(&added.id),
    "the rebuilt index holds the session the build never saw"
  );
}

#[tokio::test]
async fn a_session_removed_behind_the_build_merges_out_of_the_stale_index() {
  let home = tempfile::tempdir().unwrap();
  let store = Arc::new(make_store(home.path()));
  let root = create_node(&store, "remove-root", None, TaskProfile::Manager).await;
  let child = create_node(&store, "remove-child", Some(&root.id), TaskProfile::Manager).await;
  store.get_session(&child.id).await.unwrap().unwrap();
  store.invalidate_tree_index();
  let first = store.tree_index().unwrap();
  let builds = store.task_tree_index_build_count();

  // Another process removes the child's session directory. Its departure moves the sessions directory's identity,
  // so the renewal walks the names and marks the child the build still lists for the next read to merge.
  fs::remove_dir_all(store.config().sessions_dir().join(&child.id)).unwrap();
  store.enable_background_refresh();
  store.expire_tree_index_for_test();
  let stale = store.tree_index().unwrap();
  assert!(
    Arc::ptr_eq(&first, &stale),
    "a read past the TTL serves the snapshot instead of walking the home"
  );

  let mut refreshed = Arc::clone(&first);
  for _ in 0..200 {
    refreshed = store.tree_index().unwrap();
    if !Arc::ptr_eq(&refreshed, &first) {
      break;
    }
    std::thread::sleep(Duration::from_millis(10));
  }
  assert!(
    !Arc::ptr_eq(&refreshed, &first),
    "the departed session directory merges out of the next index"
  );
  assert_eq!(
    store.task_tree_index_build_count(),
    builds,
    "the departed session directory merges without a build"
  );
  assert!(
    !refreshed.metas.contains_key(&child.id),
    "the rebuilt index drops the session the build still listed"
  );
}

#[tokio::test]
async fn a_renewal_that_holds_records_the_directory_identity_it_proved() {
  let home = tempfile::tempdir().unwrap();
  let store = Arc::new(make_store(home.path()));
  let root = create_node(&store, "identity-root", None, TaskProfile::Manager).await;
  store.get_session(&root.id).await.unwrap().unwrap();
  store.invalidate_tree_index();
  let first = store.tree_index().unwrap();
  let builds = store.task_tree_index_build_count();
  store.enable_background_refresh();

  // A foreign entry the index never lists moves the sessions directory's identity. The session names and their inputs
  // stay as the build read them. So the next renewal renews the index instead of rebuilding it.
  let sessions_dir = store.config().sessions_dir();
  let foreign = sessions_dir.join("not-a-session");
  fs::write(&foreign, b"x").unwrap();
  fs::remove_file(&foreign).unwrap();
  let moved = FileIdentity::read(&sessions_dir).unwrap();

  store.expire_tree_index_for_test();
  assert!(
    Arc::ptr_eq(&store.tree_index().unwrap(), &first),
    "a read past the TTL serves the snapshot"
  );
  for _ in 0..200 {
    if !store.tree_index_flight.in_flight() {
      break;
    }
    std::thread::sleep(Duration::from_millis(1));
  }
  assert_eq!(
    store.task_tree_index_build_count(),
    builds,
    "a held input set renews without a rebuild"
  );
  let recorded = store.task_tree_index.lock().unwrap().cached.as_ref().unwrap().sessions_dir;
  assert_eq!(
    recorded, moved,
    "the renewal records the identity it proved, so the next refresh skips the name walk"
  );
}

#[tokio::test]
async fn tree_index_build_stops_between_nodes_without_publishing_a_partial_index() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let root = create_node(&store, "stop-root", None, TaskProfile::Manager).await;
  let child = create_node(&store, "stop-child", Some(&root.id), TaskProfile::Manager).await;
  let leaf = create_node(&store, "stop-leaf", Some(&child.id), TaskProfile::Worker).await;
  for id in [&root.id, &child.id, &leaf.id] {
    store.get_session(id).await.unwrap().unwrap();
  }

  store.invalidate_tree_index();
  let builds_before = store.task_tree_index_build_count();
  let mut checks = 0;
  let stopped = store
    .descendant_ids_until(&root.id, &mut || {
      checks += 1;
      checks == 10
    })
    .unwrap();

  assert!(stopped.is_none(), "a stopped index build returns no partial descendant list");
  assert_eq!(checks, 10, "the metadata index checks the stop between node reads");
  assert_eq!(
    store.task_tree_index_build_count(),
    builds_before,
    "a stopped build is not published"
  );
  assert_eq!(store.descendant_ids(&root.id).unwrap(), [child.id, leaf.id]);
  assert_eq!(
    store.task_tree_index_build_count(),
    builds_before + 1,
    "the retry publishes one complete index"
  );
}

#[tokio::test]
async fn descendant_walk_checks_the_stop_for_each_node() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let root = create_node(&store, "walk-root", None, TaskProfile::Manager).await;
  let child = create_node(&store, "walk-child", Some(&root.id), TaskProfile::Manager).await;
  let leaf = create_node(&store, "walk-leaf", Some(&child.id), TaskProfile::Worker).await;
  assert_eq!(store.descendant_ids(&root.id).unwrap(), [child.id.clone(), leaf.id]);

  let mut checks = 0;
  let stopped = store
    .descendant_ids_until(&root.id, &mut || {
      checks += 1;
      checks == 4
    })
    .unwrap();

  assert!(stopped.is_none(), "a stopped walk discards its partial descendant list");
  assert_eq!(checks, 4, "the cached index lookup and each visited descendant check the stop");
}

#[tokio::test]
async fn prompt_facts_are_idempotent_and_elone_rebind_copies_cron_fields() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let source = create_node(&store, "source", None, TaskProfile::Manager).await;
  let new = create_node(&store, "new", None, TaskProfile::Manager).await;
  let ref_a = store.store_prompt_body("synthetic rule\n").unwrap();
  let ref_b = store.store_prompt_body("replacement rule\n").unwrap();
  let ensure_fact = async |metadata: &SessionMetadata| {
    let guard = store.control_lock().await;
    store
      .ensure_prompt_changed_fact_locked(&guard, &source.id, metadata, PromptScope::Node)
      .await
      .unwrap();
    guard.release().await.unwrap();
  };
  let mut metadata = source.clone();
  metadata.node_prompt_ref = Some(ref_a.clone());
  ensure_fact(&metadata).await;
  let first_len = store.load_chat_events_sync(&source.id).unwrap().len();
  ensure_fact(&metadata).await;
  assert_eq!(store.load_chat_events_sync(&source.id).unwrap().len(), first_len);
  metadata.node_prompt_ref = Some(ref_b.clone());
  ensure_fact(&metadata).await;
  let prompts: Vec<_> = store
    .load_chat_events_sync(&source.id)
    .unwrap()
    .into_iter()
    .filter(|event| event["type"].as_str() == Some("prompt_changed"))
    .collect();
  assert_eq!(prompts[1]["previous_ref"].to_value(), ref_a);
  assert_eq!(prompts[1]["new_ref"].to_value(), ref_b);

  let slots = json!({"nightly": {
    "last_scheduled_run": "2025-02-03T04:05:06+00:00",
    "last_scheduled_cron": "0 0 * * *",
    "last_run_status": "success",
  }});
  let mut source_slots = Map::new();
  source_slots.insert("task_schedule_slots".to_string(), slots.clone());
  let source = {
    let guard = store.control_lock().await;
    store
      .update_slot_fields_locked(&guard, &source.id, "cron", source_slots)
      .await
      .unwrap()
      .unwrap()
  };
  let guard = store.control_lock().await;
  assert!(store.rebind_elone_bindings_locked(&guard, &source.id, &new.id).await.unwrap());
  let updated = store.read_metadata_fresh(&new.id).unwrap().unwrap();
  assert_eq!(updated.extra("task_schedule_slots"), Some(&slots));
}

pub(crate) fn queued_run(session_id: &str, run_id: &str) -> RunRecord {
  RunRecord {
    charliebot_home: None,
    id: run_id.to_string(),
    session_id: session_id.to_string(),
    kind: RunKind::Work,
    input_event_ids: Vec::new(),
    task_spec_hash: None,
    task_spec_ref: None,
    prompt_snapshot_ref: None,
    retry_of_run_id: None,
    review_of_run_id: None,
    backend: Some("synthetic".to_string()),
    model: None,
    native_session_id: None,
    pid: None,
    pid_start: None,
    started_at: None,
    ended_at: None,
    exit_code: None,
    error: None,
    repo_path: None,
    base_branch: None,
    branch_name: None,
    worktree_path: None,
    work_commits: None,
    review_start_sha: None,
    force_push_start_sha: None,
    sequence_ref: None,
    raw_log_ref: None,
    events_ref: None,
    result_ref: None,
    claimed_at: None,
    held_since: None,
    output_keys: Vec::new(),
    extra: Map::new(),
  }
}

/// Structural guards keyed by node: the dispatcher answers these in production.
#[derive(Default)]
struct StubGuards {
  pending: HashMap<String, Vec<String>>,
}

impl StructuralBlockers for StubGuards {
  fn pending_input_blockers(&self, session_id: &str) -> StoreResult<Vec<String>> {
    Ok(self.pending.get(session_id).cloned().unwrap_or_default())
  }

  fn undelivered_report_blockers(&self, _session_id: &str) -> StoreResult<Vec<String>> {
    Ok(Vec::new())
  }
}

fn prompt_facts(store: &Store, session_id: &str) -> Vec<ChatEvent> {
  store
    .load_chat_events_sync(session_id)
    .unwrap()
    .into_iter()
    .filter(|event| event["type"].as_str() == Some(event_types::PROMPT_CHANGED))
    .collect()
}

#[tokio::test]
async fn patch_task_refuses_structural_changes_under_guards_and_writes_nothing() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let root = create_node(&store, "root", None, TaskProfile::Manager).await;
  let other = create_node(&store, "other", None, TaskProfile::Manager).await;
  let worker = create_node(&store, "worker", Some(&root.id), TaskProfile::Worker).await;
  let pending = format!("{} has an unprocessed input", worker.id);
  let guards = StubGuards { pending: HashMap::from([(worker.id.clone(), vec![pending.clone()])]) };

  let demotion = PatchTask {
    name: None,
    task_parent_id: None,
    profile: Some(Some(TaskProfile::Worker)),
    task: Some(Some(TaskSpec { goal: "demoted work".to_string(), ..TaskSpec::default() })),
    subtree_prompt: None,
    node_prompt: None,
    approver: None,
  };
  let error =
    store.patch_task(&root.id, demotion, TaskCaller::Operator, &guards).await.unwrap_err();
  let blocker = "demotion to worker requires a task with no child tasks".to_string();
  assert_eq!(error.status_code(), Some(409));
  assert_eq!(error.blockers(), Some(std::slice::from_ref(&blocker)));

  // The node's own guard counts once for the structural change and once for the moving subtree.
  let reparent = PatchTask {
    name: None,
    task_parent_id: Some(Some(other.id.clone())),
    profile: None,
    task: None,
    subtree_prompt: None,
    node_prompt: None,
    approver: None,
  };
  let error =
    store.patch_task(&worker.id, reparent, TaskCaller::Operator, &guards).await.unwrap_err();
  let mut expected = vec![pending.clone(), format!("{}: {pending}", worker.id)];
  expected.sort();
  assert_eq!(error.blockers(), Some(expected.as_slice()));

  let ghost = PatchTask {
    name: None,
    task_parent_id: Some(Some("ghost".to_string())),
    profile: None,
    task: None,
    subtree_prompt: None,
    node_prompt: None,
    approver: None,
  };
  let error = store.patch_task(&worker.id, ghost, TaskCaller::Operator, &guards).await.unwrap_err();
  assert_eq!(error.status_code(), Some(404));
  assert_eq!(error.to_string(), "task ghost not found");

  let renamed = PatchTask {
    name: Some("renamed".to_string()),
    task_parent_id: None,
    profile: None,
    task: None,
    subtree_prompt: None,
    node_prompt: None,
    approver: None,
  };
  let error = store.patch_task(&root.id, renamed, TaskCaller::System, &guards).await.unwrap_err();
  assert_eq!(error.status_code(), Some(403));

  let root_after = store.read_metadata_fresh(&root.id).unwrap().unwrap();
  let worker_after = store.read_metadata_fresh(&worker.id).unwrap().unwrap();
  assert_eq!(root_after.profile, TaskProfile::Manager);
  assert_eq!(root_after.name, root.name);
  assert_eq!(worker_after.task_parent_id.as_deref(), Some(root.id.as_str()));
  assert!(prompt_facts(&store, &root.id).is_empty());
}

#[tokio::test]
async fn patch_task_lands_one_prompt_fact_per_scope_edit_and_is_idempotent() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let root = create_node(&store, "root", None, TaskProfile::Manager).await;
  let subtree_ref = store.store_prompt_body("subtree rule\n").unwrap();
  let node_ref = store.store_prompt_body("node rule\n").unwrap();
  let edit = || PatchTask {
    name: Some("renamed".to_string()),
    task_parent_id: None,
    profile: None,
    task: None,
    subtree_prompt: Some(Some("subtree rule\n".to_string())),
    node_prompt: Some(Some("node rule\n".to_string())),
    approver: None,
  };

  let guards = StubGuards::default();
  // No patch may load the whole live log: its parse takes seconds on a long one.
  let file_reads = store.history_work().file_reads;
  let patched = store.patch_task(&root.id, edit(), TaskCaller::Operator, &guards).await.unwrap();
  assert_eq!(patched.name, "renamed");
  assert_eq!(patched.subtree_prompt_ref.as_deref(), Some(subtree_ref.as_str()));
  assert_eq!(patched.node_prompt_ref.as_deref(), Some(node_ref.as_str()));
  assert_eq!(store.history_work().file_reads, file_reads);
  assert_eq!(prompt_facts(&store, &root.id).len(), 2);

  store.patch_task(&root.id, edit(), TaskCaller::Operator, &guards).await.unwrap();
  assert_eq!(prompt_facts(&store, &root.id).len(), 2);

  let cleared = PatchTask {
    name: None,
    task_parent_id: None,
    profile: None,
    task: None,
    subtree_prompt: None,
    node_prompt: Some(None),
    approver: None,
  };
  let patched = store.patch_task(&root.id, cleared, TaskCaller::Operator, &guards).await.unwrap();
  assert_eq!(patched.node_prompt_ref, None);
  let facts = prompt_facts(&store, &root.id);
  assert_eq!(facts.len(), 3);
  assert_eq!(facts[2]["scope"].as_str(), Some("node"));
  assert_eq!(facts[2]["previous_ref"].to_value(), node_ref);
  assert_eq!(facts[2]["new_ref"].to_value(), Value::Null);
}

#[tokio::test]
async fn patch_task_lands_an_interrupted_prompt_edit_before_the_next_one() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let root = create_node(&store, "root", None, TaskProfile::Manager).await;
  let interrupted_ref = store.store_prompt_body("interrupted rule\n").unwrap();
  // A crash after the metadata swap and before its fact: the metadata is ahead of the fact stream.
  store
    .mutate_fresh(&root.id, false, true, |meta| {
      meta.node_prompt_ref = Some(interrupted_ref.clone());
      Ok(true)
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn delete_permanently_refuses_every_saved_task_reference_and_evidence() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());

  let parent = create_node(&store, "delete-parent", None, TaskProfile::Manager).await;
  let child = create_node(&store, "delete-child", Some(&parent.id), TaskProfile::Worker).await;
  let error = store.delete_permanently(&parent.id, TaskCaller::Operator).await.unwrap_err();
  assert_eq!(error.to_string(), format!("has child task(s): {}", child.id));

  let with_run = create_node(&store, "delete-with-run", None, TaskProfile::Manager).await;
  let guard = store.control_lock().await;
  store
    .register_run_locked(&guard, &with_run.id, queued_run(&with_run.id, "delete-run"), None)
    .await
    .unwrap();
  drop(guard);
  let error = store.delete_permanently(&with_run.id, TaskCaller::Operator).await.unwrap_err();
  assert_eq!(error.to_string(), "has run record(s): delete-run");

  let with_trigger = create_node(&store, "delete-with-trigger", None, TaskProfile::Manager).await;
  let triggers_dir = store.session_dir(&with_trigger.id).join("triggers");
  // An ended trigger alone still blocks.
  fs::create_dir_all(triggers_dir.join("ended")).unwrap();
  fs::write(triggers_dir.join("ended/trigger-a.json"), "{}\n").unwrap();
  let error = store.delete_permanently(&with_trigger.id, TaskCaller::Operator).await.unwrap_err();
  assert_eq!(error.to_string(), "has saved trigger reference(s)");

  let with_evidence = create_node(&store, "delete-with-evidence", None, TaskProfile::Manager).await;
  append(&store, &with_evidence.id, json!({"type": "user", "content": "preserve this"})).await;
  let error = store.delete_permanently(&with_evidence.id, TaskCaller::Operator).await.unwrap_err();
  assert_eq!(error.to_string(), "has preserved conversation/evidence: user");

  let target = create_node(&store, "delete-reference-target", None, TaskProfile::Manager).await;
  let reference = create_node(&store, "delete-reference-source", None, TaskProfile::Manager).await;
  let reference_kinds =
    ["parent_session_id", "successor_session_id", "origin_ref", "created_by_event"];
  for reference_kind in reference_kinds {
    let _guard = store.lock_for(&reference.id).await;
    let mut meta = store.read_metadata_fresh(&reference.id).unwrap().unwrap();
    meta.parent_session_id = None;
    meta.successor_session_id = None;
    meta.origin_ref = None;
    meta.created_by_event = None;
    match reference_kind {
      "parent_session_id" => meta.parent_session_id = Some(target.id.clone()),
      "successor_session_id" => meta.successor_session_id = Some(target.id.clone()),
      "origin_ref" => {
        meta.origin_ref = Some(EventRef {
          session_id: target.id.clone(),
          event_id: Some("origin-event".to_string()),
        });
      }
      "created_by_event" => {
        meta.created_by_event = Some(EventRef {
          session_id: target.id.clone(),
          event_id: Some("created-event".to_string()),
        });
      }
      _ => unreachable!(),
    }
    store.save_metadata_locked(&mut meta, false).unwrap();
    drop(_guard);

    let error = store.delete_permanently(&target.id, TaskCaller::Operator).await.unwrap_err();
    assert_eq!(
      error.to_string(),
      format!("referenced by task {} ({reference_kind})", reference.id)
    );
  }

  let report_target = create_node(&store, "delete-report-target", None, TaskProfile::Manager).await;
  let reporter = create_node(&store, "delete-report-source", None, TaskProfile::Manager).await;
  append(
    &store,
    &reporter.id,
    json!({
      "type": "child_report",
      "child_session_id": report_target.id,
      "child_event_id": "reported-event",
    }),
  )
  .await;
  let error = store.delete_permanently(&report_target.id, TaskCaller::Operator).await.unwrap_err();
  assert_eq!(error.to_string(), format!("referenced by a child report in task {}", reporter.id));
}

#[tokio::test]
async fn delete_permanently_is_operator_only_reports_missing_tasks_and_removes_an_empty_task() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let root = create_node(&store, "delete-empty", None, TaskProfile::Manager).await;
  let other_a = create_node(&store, "delete-other-a", None, TaskProfile::Manager).await;
  let other_b = create_node(&store, "delete-other-b", None, TaskProfile::Manager).await;

  let error = store
    .delete_permanently(&root.id, TaskCaller::Agent { session_id: root.id.clone() })
    .await
    .unwrap_err();
  assert_eq!(error.status_code(), Some(403));
  let error = store.delete_permanently("missing-task", TaskCaller::Operator).await.unwrap_err();
  assert_eq!(error.to_string(), "task missing-task not found");
  assert_eq!(error.status_code(), Some(404));

  for id in [&root.id, &other_a.id, &other_b.id] {
    store.clear_chat_events_cache(id);
  }
  let before = store.history_work();
  assert!(store.delete_permanently(&root.id, TaskCaller::Operator).await.unwrap());
  let after = store.history_work();
  assert_eq!(
    after.full_folds - before.full_folds,
    3,
    "each node history is folded once for deletion checks"
  );
  assert!(!store.session_dir(&root.id).exists());
  assert!(store.read_metadata_fresh(&root.id).unwrap().is_none());
}

#[tokio::test]
async fn agent_create_refusals_are_forbidden_with_text() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let root = create_node(&store, "agent-root", None, TaskProfile::Manager).await;
  let other = create_node(&store, "other-root", None, TaskProfile::Manager).await;
  let caller = TaskCaller::Agent { session_id: root.id.clone() };

  // `task_sessions.AGENT_CREATE_SCOPE_REFUSAL`: a create outside the caller's own manager task.
  let foreign = CreateTask {
    request_id: "foreign-child".to_string(),
    task_parent_id: Some(other.id.clone()),
    profile: TaskProfile::Manager,
    task: None,
    name: None,
    backend: Some("synthetic".to_string()),
    group: None,
    session_id: None,
  };
  let error = store.create_task(foreign, caller.clone(), Map::new()).await.unwrap_err();
  assert_eq!(
    error.to_string(),
    "an agent may only create a task directly under its own open manager task"
  );
  assert_eq!(error.status_code(), Some(403));

  // A worker created under a closed manager is refused with 403 before the conflict check runs.
  let guard = store.control_lock().await;
  let close = control_events::build_control_event(
    "task_closed",
    ACTOR_SYSTEM,
    &root.id,
    None,
    None,
    [("outcome".to_string(), json!("completed"))],
  );
  store.append_control_fact(&guard, &root.id, close).await.unwrap();
  drop(guard);
  let gated = CreateTask {
    request_id: "gated-worker".to_string(),
    task_parent_id: Some(root.id.clone()),
    profile: TaskProfile::Worker,
    task: None,
    name: None,
    backend: Some("synthetic".to_string()),
    group: None,
    session_id: None,
  };
  let error = store.create_task(gated, caller, Map::new()).await.unwrap_err();
  assert_eq!(
    error.to_string(),
    format!("Delegation blocked: task {} is completed; open it first", root.id)
  );
  assert_eq!(error.status_code(), Some(403));
}

/// Write one archive close fact directly, as the completion owner's archive writes it.
pub(crate) async fn archive_node(store: &Store, session_id: &str) {
  let guard = store.control_lock().await;
  let event = control_events::archived_close_event(
    session_id,
    "archive-test",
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
async fn create_under_an_archived_parent_is_a_conflict_naming_the_parent() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let root = create_node(&store, "root", None, TaskProfile::Manager).await;
  archive_node(&store, &root.id).await;

  // `task_sessions.create_task`: a closed parent is a `TaskConflictError` whose one blocker names the state.
  let late = CreateTask {
    request_id: "late-child".to_string(),
    task_parent_id: Some(root.id.clone()),
    profile: TaskProfile::Worker,
    task: Some(TaskSpec { goal: "late child".to_string(), ..TaskSpec::default() }),
    name: None,
    backend: Some("synthetic".to_string()),
    group: None,
    session_id: None,
  };
  let error = store.create_task(late, TaskCaller::System, Map::new()).await.unwrap_err();

  let blocker = format!("parent task {} is archived", root.id);
  assert_eq!(error.to_string(), blocker);
  assert_eq!(error.status_code(), Some(409));
  assert_eq!(error.blockers(), Some(std::slice::from_ref(&blocker)));
}

#[test]
fn archived_refusal_is_the_plain_sentence_without_blockers() {
  // `task_errors.TaskArchivedError`, raised for machine input to an archived node such as a report to an
  // archived parent: the 409 detail is this sentence alone.
  let error = StoreError::archived("node-a");

  assert_eq!(
    error.to_string(),
    concat!(
      "task node-a has ended and is archived; to continue its work, dispatch a new task ",
      "that carries the commits already on its task branch"
    )
  );
  assert_eq!(error.status_code(), Some(409));
  assert_eq!(error.blockers(), None);
}

#[tokio::test]
async fn invalid_create_requests_are_400_with_text() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let worker = create_node(&store, "worker", None, TaskProfile::Worker).await;

  let empty_id = CreateTask {
    request_id: String::new(),
    task_parent_id: None,
    profile: TaskProfile::Manager,
    task: None,
    name: None,
    backend: Some("synthetic".to_string()),
    group: None,
    session_id: None,
  };
  let error = store.create_task(empty_id, TaskCaller::System, Map::new()).await.unwrap_err();
  assert_eq!(error.to_string(), "request_id is required for task creation");
  assert_eq!(error.status_code(), Some(400));

  // `TaskInvalidError("parent task <id> is not a manager")`: a worker cannot parent a task.
  let under_worker = CreateTask {
    request_id: "under-worker".to_string(),
    task_parent_id: Some(worker.id.clone()),
    profile: TaskProfile::Worker,
    task: Some(TaskSpec { goal: "under worker".to_string(), ..TaskSpec::default() }),
    name: None,
    backend: Some("synthetic".to_string()),
    group: None,
    session_id: None,
  };
  let error = store.create_task(under_worker, TaskCaller::System, Map::new()).await.unwrap_err();
  assert_eq!(error.to_string(), format!("parent task {} is not a manager", worker.id));
  assert_eq!(error.status_code(), Some(400));

  // A worker's task text is its Goal source, so a create or a patch that leaves it empty is refused.
  for (index, task) in [
    None,
    Some(TaskSpec::default()),
    Some(TaskSpec { goal: "  ".to_string(), ..TaskSpec::default() }),
  ]
  .into_iter()
  .enumerate()
  {
    let empty_worker = CreateTask {
      request_id: format!("empty-worker-{index}"),
      task_parent_id: Some(worker.id.clone()),
      profile: TaskProfile::Worker,
      task,
      name: None,
      backend: Some("synthetic".to_string()),
      group: None,
      session_id: None,
    };
    let error = store.create_task(empty_worker, TaskCaller::System, Map::new()).await.unwrap_err();
    assert_eq!(error.to_string(), "a worker task requires non-empty task text");
    assert_eq!(error.status_code(), Some(400));
  }
  let cleared = PatchTask {
    name: None,
    task_parent_id: None,
    profile: None,
    task: Some(None),
    subtree_prompt: None,
    node_prompt: None,
    approver: None,
  };
  let error = store
    .patch_task(&worker.id, cleared, TaskCaller::Operator, &StubGuards::default())
    .await
    .unwrap_err();
  assert_eq!(error.to_string(), "a worker task requires non-empty task text");
  assert_eq!(error.status_code(), Some(400));
}

#[tokio::test]
async fn absent_task_is_a_404_with_text() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());

  let error = store.load_task_meta("missing").await.unwrap_err();

  assert_eq!(error.to_string(), "task missing not found");
  assert_eq!(error.status_code(), Some(404));
}

async fn next_sidebar_frame(sidebar: &mut Subscription) -> Value {
  let frame = tokio::time::timeout(Duration::from_secs(5), sidebar.recv())
    .await
    .expect("a sidebar frame arrives")
    .expect("the sidebar channel stays open");
  serde_json::from_str(&frame).unwrap()
}

#[tokio::test]
async fn control_facts_and_task_creation_notify_the_sidebar_by_session() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let mut sidebar = store.subscribe(SIDEBAR_CHANNEL);
  let root = create_node(&store, "root", None, TaskProfile::Manager).await;
  let child = create_node(&store, "child", Some(&root.id), TaskProfile::Worker).await;
  for node in [&root.id, &child.id] {
    assert_eq!(
      next_sidebar_frame(&mut sidebar).await,
      json!({"type": "task_tree_changed", "session_id": node})
    );
  }

  archive_node(&store, &root.id).await;
  archive_node(&store, &child.id).await;

  for node in [&root.id, &child.id] {
    assert_eq!(
      next_sidebar_frame(&mut sidebar).await,
      json!({"type": "task_tree_changed", "session_id": node})
    );
  }
}

#[tokio::test]
async fn unnamed_sessions_follow_the_counter_and_recover_from_the_directory_count() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  create_node(&store, "named-a", None, TaskProfile::Manager).await;
  create_node(&store, "named-b", None, TaskProfile::Manager).await;
  let counter = home.path().join("sessions").join(".counter");

  fs::write(&counter, "not-a-number").unwrap();
  assert_eq!(create_unnamed_node(&store, "unnamed-a").await.name, "Session 2");
  assert_eq!(fs::read_to_string(&counter).unwrap(), "3");

  fs::write(&counter, " 7\n").unwrap();
  assert_eq!(create_unnamed_node(&store, "unnamed-b").await.name, "Session 7");
  assert_eq!(fs::read_to_string(&counter).unwrap(), "8");
}

fn empty_tree_index() -> TreeIndex {
  TreeIndex {
    metas: HashMap::new(),
    children: HashMap::new(),
    revision: String::new(),
    derived_archived_ids: Arc::new(Vec::new()),
    archive_by_id: HashMap::new(),
    build_id: 0,
    inputs: Vec::new(),
    structural_lines: HashMap::new(),
  }
}

fn add_tree_node(
  index: &mut TreeIndex,
  session_id: String,
  parent_id: Option<String>,
  status: SessionStatus,
  archived: bool,
) {
  let mut meta = SessionMetadata::new(session_id.clone(), session_id.clone(), TaskProfile::Worker);
  meta.task_parent_id = parent_id.clone();
  meta.status = status;
  index.children.entry(parent_id).or_default().push(session_id.clone());
  index.metas.insert(session_id.clone(), Arc::new(meta));
  index.archive_by_id.insert(session_id, archived);
}

#[tokio::test]
async fn a_move_counts_the_root_log_at_the_ancestor_hop_limit() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let mut index = empty_tree_index();
  let mut parent = None;
  for depth in 0..=TASK_ANCESTOR_HOP_LIMIT {
    add_tree_node(&mut index, depth.to_string(), parent, SessionStatus::Active, false);
    parent = Some(depth.to_string());
  }
  let root = store.chat_events_path("0");
  let moved = (TASK_ANCESTOR_HOP_LIMIT - 1).to_string();
  store
    .narrowed(async {
      assert_eq!(descendant_ids(&store, &index, &moved).unwrap().len(), 1);
      assert!(read_set::touched().unwrap().contains(&root));
    })
    .await;
}

// Archived descendants do not count toward the 1000-node subtree cap.
#[test]
fn subtree_walk_keeps_more_than_a_thousand_archived_descendants() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let mut index = empty_tree_index();
  add_tree_node(&mut index, "root".to_string(), None, SessionStatus::Active, false);
  for sequence in 0..1001 {
    add_tree_node(
      &mut index,
      format!("archived-{sequence:04}"),
      Some("root".to_string()),
      SessionStatus::Archived,
      true,
    );
  }
  add_tree_node(
    &mut index,
    "open-a".to_string(),
    Some("root".to_string()),
    SessionStatus::Active,
    false,
  );
  add_tree_node(
    &mut index,
    "open-b".to_string(),
    Some("root".to_string()),
    SessionStatus::Active,
    false,
  );
  let walked = descendant_ids(&store, &index, "root");
  assert!(walked.as_ref().is_ok_and(|ids| ids.len() == 1003), "{walked:?}");
}

// More than 1000 non-archived descendants is a conflict naming the cap.
#[test]
fn subtree_walk_refuses_more_than_a_thousand_non_archived_descendants() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let mut index = empty_tree_index();
  add_tree_node(&mut index, "root".to_string(), None, SessionStatus::Active, false);
  for sequence in 0..1001 {
    add_tree_node(
      &mut index,
      format!("open-{sequence:04}"),
      Some("root".to_string()),
      SessionStatus::Active,
      false,
    );
  }
  let refusal = descendant_ids(&store, &index, "root").err();
  assert!(
    matches!(&refusal, Some(StoreError::Conflict(blockers))
      if blockers == &["subtree of root exceeds 1000 non-archived nodes"]),
    "{refusal:?}"
  );
}

// A node archived only by its ancestor's derived marker does not count toward the cap.
#[tokio::test]
async fn subtree_cap_does_not_count_a_node_only_the_derived_archive_marks() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let mut index = empty_tree_index();
  add_tree_node(&mut index, "root".to_string(), None, SessionStatus::Active, false);
  add_tree_node(
    &mut index,
    "closed".to_string(),
    Some("root".to_string()),
    SessionStatus::Active,
    true,
  );
  for sequence in 0..1001 {
    add_tree_node(
      &mut index,
      format!("under-closed-{sequence:04}"),
      Some("closed".to_string()),
      SessionStatus::Active,
      true,
    );
  }
  assert!(index.archive_by_id["under-closed-0000"]);
  let walked = descendant_ids(&store, &index, "root");
  assert!(walked.as_ref().is_ok_and(|ids| ids.len() == 1002), "{walked:?}");
}

#[test]
fn fact_fold_tracks_boundaries_closes_reports_and_run_positions() {
  let events = vec![
    json!({"id": "created", "type": "task_created"}),
    json!({"id": "input-a", "type": "user", "content": "first"}),
    json!({"id": "imported", "type": "task_imported", "pending_inputs": [{"input_id": "input-a"}]}),
    json!({"id": "closed", "type": "task_closed", "outcome": "cancelled"}),
    json!({"id": "input-b", "type": "user", "content": "during close"}),
    json!({"id": "reopened", "type": "task_reopened"}),
    json!({"id": "input-c", "type": "user", "content": "after reopen"}),
    json!({"id": "finished", "type": "run_finished", "run_id": "run-a", "outcome": "success", "input_event_ids": ["input-c"]}),
    json!({"id": "close-request", "type": "task_close_requested"}),
    json!({"id": "report", "type": "child_report", "child_session_id": "child-a", "child_event_id": "event-a"}),
    json!({"id": "report", "type": "child_report", "child_session_id": "child-a", "child_event_id": "duplicate"}),
    json!({"id": "reason", "type": "agent_message", "content": "answer the question",
           (event_types::TURN_HOOKS_ID): "record-1"}),
    json!({"id": "message", "type": "agent_message", "content": "from elsewhere"}),
  ];
  let facts = fold_task_facts(&events).unwrap();
  assert_eq!(facts.task_state, "open");
  // The turn-end check's shown reason is no input; another agent message is one.
  assert_eq!(
    facts.input_candidates.iter().map(|event| event["id"].as_str().unwrap()).collect::<Vec<_>>(),
    ["input-c", "report", "message"]
  );
  assert_eq!(facts.confirmed_input_ids, imbl::HashSet::from_iter(["input-c".to_string()]));
  assert_eq!(facts.run_outcomes["run-a"], "success");
  assert_eq!(facts.terminal_run_outcome("run-a").unwrap(), Some(RunOutcomeKind::Success));
  assert_eq!(facts.run_finish_positions["run-a"], 7);
  assert_eq!(facts.close_events.len(), 1);
  assert_eq!(facts.close_requests.len(), 1);
  assert_eq!(
    facts.delivered_reports,
    imbl::HashSet::from_iter([("child-a".to_string(), "event-a".to_string())])
  );
  assert_eq!(facts.covered, events.len());
}

#[test]
fn fact_fold_keeps_only_the_newest_64_status_click_references_for_this_session() {
  let mut lines = vec!["[Status · Waiting on you]".to_string()];
  for index in 0..70 {
    lines.push(format!(
      "{}. ▸ Waiting on you · session synthetic · item {:016x} · since 2026-11-06T16:50:57.752710Z\n   ↳ Done",
      index + 1,
      index
    ));
  }
  lines.push(
    "71. ▸ Waiting on you · session another-session · item ffffffffffffffff · since 2026-11-06T16:50:57Z\n   ↳ Done"
      .to_string(),
  );
  lines.push(
    "72. ▸ Waiting on you · session synthetic · item invalid · since 2026-11-06T16:50:57Z\n   ↳ Done".to_string(),
  );
  let facts =
    fold_task_facts(&[json!({"id": "clicks", "type": "user", "content": lines.join("\n")})])
      .unwrap();

  assert_eq!(facts.clicked.len(), 64);
  assert_eq!(facts.clicked.first().map(|click| click.item_id.clone()), Some(format!("{:016x}", 6)));
  assert_eq!(facts.clicked.last().map(|click| click.item_id.clone()), Some(format!("{:016x}", 69)));
}

/// A status click message whose item line names `item` and whose first answer line is `label`.
fn item_click(id: &str, timestamp: &str, item: &str, label: &str) -> Value {
  json!({
    "id": id,
    "type": "user",
    "timestamp": timestamp,
    "content": format!(
      "[Status · Waiting on you]\n1. ▸ Waiting on you · session synthetic · item {item} · since 2026-11-06T16:50:57Z\n   ↳ {label}"
    )
  })
}

#[test]
fn a_status_click_records_its_button_and_only_a_done_click_keeps_its_item() {
  let facts = fold_task_facts(&[
    item_click("rewrite", "2026-12-11T02:10:00+00:00", "0123456789abcdef", "Rewrite"),
    item_click("explain", "2026-12-11T02:11:00+00:00", "0123456789abcdef", "Explain"),
    item_click("done", "2026-12-11T02:12:00+00:00", "ffffffffffffffff", "Done"),
    item_click("rewrite-after-done", "2026-12-11T02:13:00+00:00", "ffffffffffffffff", "Rewrite"),
  ])
  .unwrap();

  // The newest other-button click replaces the older one; the later Rewrite leaves the done click as it is.
  assert_eq!(facts.clicked.len(), 2);
  assert_eq!(facts.clicked[0].item_id, "0123456789abcdef");
  assert_eq!(facts.clicked[0].label, "Explain");
  assert_eq!(facts.clicked[0].at.map(|at| at.to_str()), Some("2026-12-11T02:11:00Z".to_string()));
  assert_eq!(facts.clicked[1].item_id, "ffffffffffffffff");
  assert_eq!(facts.clicked[1].label, "Done");
  assert_eq!(facts.clicked[1].at.map(|at| at.to_str()), Some("2026-12-11T02:12:00Z".to_string()));
}

#[test]
fn a_status_click_that_names_no_item_or_has_no_answer_records_nothing() {
  let facts = fold_task_facts(&[
    json!({"id": "whole", "type": "user", "content": "[Status · Waiting on you]\n1. ▸ Waiting on you · session synthetic · whole list\n   ↳ Consolidate"}),
    json!({"id": "status", "type": "user", "content": "[Status · Waiting on you]\n1. ▸ Status · session synthetic\n   ↳ Update"}),
    json!({"id": "other", "type": "user", "content": "[Status · Waiting on you]\n1. ▸ Waiting on you · session another-session · item 0123456789abcdef · since 2026-11-06T16:50:57Z\n   ↳ Done"}),
    json!({"id": "bare", "type": "user", "content": "[Status · Waiting on you]\n1. ▸ Waiting on you · session synthetic · item 0123456789abcdef · since 2026-11-06T16:50:57Z"}),
  ])
  .unwrap();

  assert!(facts.clicked.is_empty());
}

#[test]
fn a_clone_start_clears_status_click_references() {
  let facts = fold_task_facts(&[
    json!({
      "id": "before-fork",
      "type": "user",
      "content": "[Status · Waiting on you]\n1. ▸ Waiting on you · session synthetic · item 0123456789abcdef · since 2026-11-06T16:50:57Z\n   ↳ Done"
    }),
    json!({"type": "clone_start"}),
    json!({
      "id": "after-fork",
      "type": "user",
      "content": "[Status · Waiting on you]\n1. ▸ Waiting on you · session synthetic · item ffffffffffffffff · since 2026-11-06T16:50:57Z\n   ↳ Done"
    }),
  ])
  .unwrap();

  assert_eq!(
    facts.clicked.iter().map(|click| click.item_id.as_str()).collect::<Vec<_>>(),
    ["ffffffffffffffff"]
  );
}

#[test]
fn task_fact_outcomes_preserve_run_facts_null_and_unknown_rules() {
  let events = vec![
    json!({"type": "run_finished", "run_id": "null", "outcome": null}),
    json!({"type": "run_finished", "run_id": "number", "outcome": 7}),
    json!({"type": "run_finished", "run_id": "literal-none", "outcome": "None"}),
    json!({"type": "run_finished", "run_id": "unknown", "outcome": "unexpected"}),
  ];
  let facts = fold_task_facts(&events).unwrap();

  assert_eq!(facts.terminal_run_outcome("null").unwrap(), None);
  assert_eq!(facts.terminal_run_outcome("number").unwrap(), None);
  assert_eq!(
    facts.terminal_run_outcome("literal-none").unwrap_err().to_string(),
    "run literal-none has unknown terminal outcome \"None\""
  );
  assert_eq!(
    facts.terminal_run_outcome("unknown").unwrap_err().to_string(),
    "run unknown has unknown terminal outcome \"unexpected\""
  );
}

#[tokio::test]
async fn run_record_recovery_walk_checks_each_entry_before_reading_it() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let node = create_node(&store, "run-record-stop-walk", None, TaskProfile::Manager).await;
  for index in 0..3 {
    let run_id = format!("run-{index}");
    let path = store.run_metadata_path(&node.id, &run_id);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, serde_json::to_string(&queued_run(&node.id, &run_id)).unwrap()).unwrap();
  }

  let reads_before = store.run_record_read_count();
  let mut checks = 0;
  let records = store
    .list_run_records_until(&node.id, &mut || {
      checks += 1;
      checks == 3
    })
    .unwrap();

  assert!(records.is_none(), "a stopped run-directory walk returns no partial record list");
  assert_eq!(checks, 3, "the recovery checks before each run directory entry");
  assert_eq!(
    store.run_record_read_count() - reads_before,
    2,
    "the third record is not read after stop"
  );
}

#[test]
fn task_fact_event_index_keeps_unique_order_without_copying_id_keys() {
  let facts = fold_task_facts(&[
    json!({"id": "event-a", "type": "user", "content": "first"}),
    json!({"id": "event-a", "type": "user", "content": "duplicate"}),
    json!({"id": "event-b", "type": "agent_message", "content": "second"}),
  ])
  .unwrap();

  assert_eq!(
    facts.events_by_id.len(),
    2,
    "the ordered references include each unique event id once"
  );
  assert_eq!(
    facts.events_by_id.by_hash.len(),
    2,
    "the index keeps one fixed-width hash key per unique id"
  );
  assert!(
    facts
      .events_by_id
      .by_hash
      .keys()
      .all(|key| std::mem::size_of_val(key) == std::mem::size_of::<u64>())
  );
  for (id, event) in facts.events_by_id.iter() {
    assert_eq!(event["id"].as_str().unwrap(), id);
    assert!(Arc::ptr_eq(event, facts.events_by_id.get(id).unwrap()));
  }
  assert_eq!(facts.events_by_id.iter().next().unwrap().0, "event-a");
  assert_eq!(facts.events_by_id.iter().nth(1).unwrap().0, "event-b");
}

#[test]
fn task_fact_event_index_checks_hash_collisions_by_event_id() {
  let first = Arc::new(json!({"id": "event-a", "type": "user"}).into());
  let second = Arc::new(json!({"id": "event-b", "type": "agent_message"}).into());
  let duplicate = Arc::new(json!({"id": "event-b", "type": "duplicate"}).into());
  let mut index = EventIdIndex::default();

  assert!(index.insert_hashed(first, |_| 7));
  assert!(index.insert_hashed(second, |_| 7));
  assert!(!index.insert_hashed(duplicate, |_| 7));

  assert_eq!(index.by_hash.len(), 1, "colliding ids share one fixed-width hash key");
  assert_eq!(index.len(), 2, "the collision bucket retains only distinct event references");
  assert_eq!(index.get_hashed("event-a", |_| 7).unwrap()["type"].as_str(), Some("user"));
  assert_eq!(index.get_hashed("event-b", |_| 7).unwrap()["type"].as_str(), Some("agent_message"));
}

#[test]
fn node_state_view_retains_one_shared_node_facts_owner() {
  let facts = Arc::new(NodeFacts::default());
  let state = NodeState { facts: Arc::clone(&facts), runs: Arc::new(RunFacts::default()) };

  assert!(Arc::ptr_eq(&facts, &state.facts));
  assert_eq!(Arc::strong_count(&facts), 2, "the view adds one Arc owner and no RunFacts copy");
}

#[test]
fn the_latest_withheld_fact_decides_a_runs_withheld_state() {
  let events = [
    json!({"type": "run_launch_withheld", "run_id": "run-a", "reason": "closed task"}),
    json!({"type": "run_launch_withheld", "run_id": "run-b", "reason": "other task"}),
    json!({"type": "run_launch_withheld", "run_id": "run-a", "reason": ""}),
  ];
  let mut facts = RunFacts::default();
  for event in &events {
    facts.observe(&ChatEvent::from_value(event));
  }

  assert!(facts.withheld("run-b"), "a withheld fact with a reason marks the run");
  assert!(!facts.withheld("run-a"), "the latest empty reason clears the earlier withheld state");
  assert!(!facts.withheld("run-c"), "a run with no withheld fact is not withheld");
}

#[test]
fn imported_pending_inputs_require_stable_input_ids() {
  let error = fold_task_facts(&[
    json!({"id": "bad-import", "type": "task_imported", "pending_inputs": [{}]}),
  ])
  .unwrap_err();
  assert!(error.to_string().contains("without a stable input_id"));
}

/// Cold node-facts reads around appends scan the log and load none of its history, and each read's facts equal the
/// whole-log fold that `facts_of` makes.
#[tokio::test]
async fn node_facts_cold_reads_load_no_history_and_match_the_full_fold() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let node = create_node(&store, "node-facts-suffix", None, TaskProfile::Manager).await;

  assert_eq!(store.node_facts(&node.id).unwrap().task().unwrap().task_state, "open");
  append(&store, &node.id, json!({"id": "user-a", "type": "user", "content": "first"})).await;
  append(&store, &node.id, json!({"type": "task_closed", "outcome": "completed"})).await;
  append(&store, &node.id, json!({"id": "user-b", "type": "user", "content": "after close"})).await;
  let reads = store.history_work().file_reads;
  let folded = store.node_facts(&node.id).unwrap();
  let folded = folded.task().unwrap();
  assert_eq!(
    store.history_work().file_reads,
    reads,
    "the cold read scans the log and loads none of it"
  );
  let full = store.facts_of(&node.id).unwrap();
  assert_eq!(folded.task_state, full.task_state);
  assert_eq!(folded.covered, full.covered);
  assert_eq!(folded.boundary_index, full.boundary_index);
  assert_eq!(folded.input_candidates, full.input_candidates);
}

#[tokio::test]
async fn task_facts_and_authorization_reuse_the_node_memo_after_recovery_eviction() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let node = create_node(&store, "facts-memo", None, TaskProfile::Manager).await;
  append(&store, &node.id, json!({"id": "user-request", "type": "user", "content": "work"})).await;

  let before = store.history_work();
  let facts = store.facts_of(&node.id).unwrap();
  assert_eq!(facts.task_state, "open");
  let after_fold = store.history_work();
  assert_eq!(after_fold.full_folds - before.full_folds, 1);
  assert_eq!(after_fold.folded_events - before.folded_events, facts.covered as u64);
  store.evict_recovery_history(&node.id);

  let before_read = store.history_work();
  assert_eq!(store.facts_of(&node.id).unwrap().task_state, "open");
  assert!(store.check_task_authorization(&node.id).is_ok());
  let after_read = store.history_work();
  assert_eq!(after_read.file_reads, before_read.file_reads);
  assert_eq!(after_read.full_folds, before_read.full_folds);
  assert_eq!(after_read.folded_events, before_read.folded_events);
}

#[tokio::test]
async fn many_run_blockers_fold_one_node_history_once() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let node = create_node(&store, "run-facts-memo", None, TaskProfile::Manager).await;
  let mut event_count = 1;
  for index in 0..50 {
    let run_id = format!("run-{index:02}");
    let run_dir = store.run_dir(&node.id, &run_id);
    fs::create_dir_all(&run_dir).unwrap();
    fs::write(
      run_dir.join(crate::run_records::RUN_METADATA_NAME),
      serde_json::to_string(&queued_run(&node.id, &run_id)).unwrap(),
    )
    .unwrap();
    let fact = match index {
      0..30 => Some(json!({"type": "run_finished", "run_id": run_id, "outcome": "success"})),
      30..40 => Some(json!({"type": "run_stop_requested", "run_id": run_id, "request_id": "stop"})),
      _ => None,
    };
    if let Some(fact) = fact {
      append(&store, &node.id, fact).await;
      event_count += 1;
    }
  }

  let before = store.history_work();
  let blockers = store.run_blockers(&node.id).unwrap();
  assert_eq!(blockers.len(), 10);
  let folded = store.history_work();
  assert_eq!(folded.full_folds - before.full_folds, 1);
  assert_eq!(folded.folded_events - before.folded_events, event_count);
  assert_eq!(store.run_blockers(&node.id).unwrap().len(), 10);
  assert_eq!(store.history_work().folded_events, folded.folded_events);
}

#[tokio::test]
#[ignore = "integration"]
async fn request_stop_folds_once_and_extends_the_run_facts_suffix() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let node = create_node(&store, "stop-facts-memo", None, TaskProfile::Manager).await;
  let run = queued_run(&node.id, "queued-stop");
  let run_dir = store.run_dir(&node.id, &run.id);
  fs::create_dir_all(&run_dir).unwrap();
  fs::write(
    run_dir.join(crate::run_records::RUN_METADATA_NAME),
    serde_json::to_string(&run).unwrap(),
  )
  .unwrap();
  for index in 0..20 {
    append(&store, &node.id, json!({"type": "ordinary_event", "index": index})).await;
  }
  store.clear_chat_events_cache(&node.id);

  let before = store.history_work();
  let result = store.request_stop(&node.id, &run.id, "stop-once").await.unwrap();
  assert!(result.stop_requested);
  let folded = store.history_work();
  assert_eq!(folded.full_folds - before.full_folds, 1);
  assert_eq!(folded.folded_events - before.folded_events, 21);

  store.request_stop(&node.id, &run.id, "stop-once").await.unwrap();
  let extended = store.history_work();
  assert_eq!(extended.full_folds, folded.full_folds);
  assert_eq!(
    extended.folded_events - folded.folded_events,
    1,
    "the existing stop fact is only the appended suffix"
  );
}

#[test]
fn node_facts_memo_keeps_more_than_sixty_four_sessions() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let ids: Vec<String> = (0..65).map(|index| format!("memo-node-{index:02}")).collect();
  for session_id in &ids {
    let metadata_path = store.metadata_path(session_id);
    let events_path = store.chat_events_path(session_id);
    fs::create_dir_all(metadata_path.parent().unwrap()).unwrap();
    fs::create_dir_all(events_path.parent().unwrap()).unwrap();
    fs::write(
      &metadata_path,
      format!(r#"{{"id":"{session_id}","name":"{session_id}","profile":"manager"}}"#),
    )
    .unwrap();
    fs::write(
      &events_path,
      format!("{{\"id\": \"{session_id}-event\", \"type\": \"task_created\"}}\n"),
    )
    .unwrap();
  }

  for session_id in &ids {
    store.node_facts(session_id).unwrap();
  }
  assert_eq!(store.node_facts_cache.lock().unwrap().len(), ids.len());
  let full_folds = store.history_work().full_folds;
  for session_id in &ids {
    store.node_facts(session_id).unwrap();
  }
  assert_eq!(store.history_work().full_folds, full_folds);
}

#[tokio::test]
async fn task_state_tail_reads_reuse_file_identity_and_move_after_append() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let node = create_node(&store, "task-state-tail", None, TaskProfile::Manager).await;
  let reads_before = store.task_state_tail_read_count();
  let folds_before = store.history_work().full_folds;
  append(&store, &node.id, json!({"type": "task_closed", "outcome": "completed"})).await;

  assert_eq!(store.task_state_fast(&node.id).unwrap(), "completed");
  let reads_after_close = store.task_state_tail_read_count();
  assert_eq!(reads_after_close - reads_before, 1);
  assert_eq!(
    store.history_work().full_folds,
    folds_before,
    "a tail lifecycle fact does not load the full history"
  );
  assert_eq!(store.task_state_fast(&node.id).unwrap(), "completed");
  assert_eq!(store.task_state_tail_read_count(), reads_after_close);

  // The reopen is an append under the same inode and archive set, so the runtime tail scan reads only its bytes.
  append(&store, &node.id, json!({"type": "task_reopened"})).await;
  assert_eq!(store.task_state_fast(&node.id).unwrap(), "open");
  assert_eq!(store.task_state_tail_read_count(), reads_after_close);
}

#[tokio::test]
async fn task_state_for_tree_index_reuses_the_sealed_recovery_fold() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let node = create_node(&store, "sealed-task-state", None, TaskProfile::Manager).await;
  append(&store, &node.id, json!({"type": "task_closed", "outcome": "completed"})).await;
  store.node_facts(&node.id).unwrap();
  store.evict_recovery_history(&node.id);
  let tails_before = store.task_state_tail_read_count();
  let files_before = store.history_work().file_reads;

  assert_eq!(store.task_state_for_tree_index(&node.id).unwrap(), "completed");

  assert_eq!(
    store.task_state_tail_read_count(),
    tails_before,
    "a sealed recovery fold avoids a tail-file read"
  );
  assert_eq!(
    store.history_work().file_reads,
    files_before,
    "the sealed state avoids loading the chat history"
  );
}

#[tokio::test]
async fn task_state_tail_reads_the_deep_fact_without_caching_history() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let node = create_node(&store, "deep-close", None, TaskProfile::Manager).await;
  let mut raw =
    String::from("{\"id\":\"close-a\",\"type\":\"task_closed\",\"outcome\":\"completed\"}\n");
  for index in 0..1001 {
    raw.push_str(&format!("{{\"id\":\"message-{index}\",\"type\":\"user\"}}\n"));
  }
  fs::write(store.chat_events_path(&node.id), raw).unwrap();
  store.clear_chat_events_cache(&node.id);

  assert_eq!(store.task_state_fast(&node.id).unwrap(), "completed");
  assert!(
    store.cached_chat_events(&node.id).is_none(),
    "the tail read leaves the history out of the events cache"
  );
  assert_eq!(store.task_state(&node.id).unwrap(), "completed", "the full fold agrees");
}

#[tokio::test]
async fn task_state_tail_reads_an_archived_fact_without_caching_history() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let node = create_node(&store, "archived-close", None, TaskProfile::Manager).await;
  let mut raw = String::from(concat!(
    "{\"id\":\"close-a\",\"type\":\"task_closed\",\"outcome\":\"completed\",",
    "\"timestamp\":\"2025-02-01T00:00:00+00:00\"}\n",
  ));
  for index in 0..3 {
    raw.push_str(&format!(
      "{{\"id\":\"new-{index}\",\"type\":\"user\",\"timestamp\":\"2025-02-05T00:00:0{index}+00:00\"}}\n"
    ));
  }
  fs::write(store.chat_events_path(&node.id), raw).unwrap();
  store
    .archive_events_before(&node.id, UtcDateTime::parse("2025-02-04T00:00:00Z").unwrap())
    .await
    .unwrap()
    .unwrap();
  let mut live = OpenOptions::new().append(true).open(store.chat_events_path(&node.id)).unwrap();
  for index in 0..3 {
    Write::write_all(
      &mut live,
      format!("{{\"id\":\"filler-{index}\",\"type\":\"user\"}}\n").as_bytes(),
    )
    .unwrap();
  }
  store.clear_chat_events_cache(&node.id);

  assert_eq!(store.task_state_fast(&node.id).unwrap(), "completed");
  assert!(
    store.cached_chat_events(&node.id).is_none(),
    "the archive walk leaves the history out of the events cache"
  );
  assert_eq!(store.task_state(&node.id).unwrap(), "completed", "the full fold agrees");
}

async fn queued_worker(store: &Store) -> SessionMetadata {
  let root = create_node(store, "root", None, TaskProfile::Manager).await;
  create_node(store, "w1", Some(&root.id), TaskProfile::Worker).await
}

#[tokio::test]
#[ignore = "integration"]
async fn queued_run_with_a_stop_request_is_idle_and_caches_no_history() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let worker = queued_worker(&store).await;
  let guard = store.control_lock().await;
  store
    .register_run_locked(&guard, &worker.id, queued_run(&worker.id, "r-stop"), None)
    .await
    .unwrap();
  drop(guard);
  assert_eq!(store.task_tree_activity(&worker.id).unwrap().work_state, "waiting");

  store.request_stop(&worker.id, "r-stop", "stop-1").await.unwrap();
  store.clear_chat_events_cache(&worker.id);
  assert_eq!(store.task_tree_activity(&worker.id).unwrap().work_state, "idle");
  assert!(
    store.cached_chat_events(&worker.id).is_none(),
    "the stop verdict leaves the history uncached"
  );
}

#[tokio::test]
async fn launched_run_with_a_live_pid_and_no_terminal_fact_is_running_and_caches_no_history() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let worker = queued_worker(&store).await;
  let guard = store.control_lock().await;
  store
    .register_run_locked(&guard, &worker.id, queued_run(&worker.id, "r-live"), None)
    .await
    .unwrap();
  drop(guard);
  let pid = std::process::id();
  let pid_start = charliebot_core::proc_identity::read_pid_stat(pid).unwrap().pid_start;
  store.record_launch(&worker.id, "r-live", pid, &pid_start).await.unwrap();
  store.clear_chat_events_cache(&worker.id);

  let activity = store.task_tree_activity(&worker.id).unwrap();
  assert_eq!((activity.has_running_tasks, activity.work_state.as_str()), (true, "running"));
  assert!(
    store.cached_chat_events(&worker.id).is_none(),
    "the liveness verdict leaves the history uncached"
  );
}

#[tokio::test]
async fn detail_of_a_running_worker_carries_the_same_live_fields_as_the_status_answer() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let worker = queued_worker(&store).await;
  let guard = store.control_lock().await;
  store
    .register_run_locked(&guard, &worker.id, queued_run(&worker.id, "r-live"), None)
    .await
    .unwrap();
  drop(guard);
  let pid = std::process::id();
  let pid_start = charliebot_core::proc_identity::read_pid_stat(pid).unwrap().pid_start;
  store.record_launch(&worker.id, "r-live", pid, &pid_start).await.unwrap();
  // The start the worker's launch opens, as note_run_liveness opens it.
  store.mark_run_busy(&worker.id, "r-live", UtcDateTime::now());

  let detail = store.session_detail(&worker.id).unwrap();
  let activity = store.task_tree_activity(&worker.id).unwrap();
  let busy_since = store.busy_since(&worker.id).expect("the launched run opened a busy interval");
  assert!(activity.has_running_tasks);
  assert_eq!(
    detail["has_running_tasks"],
    json!(activity.has_running_tasks),
    "the detail's flag is the activity's"
  );
  assert_eq!(detail["work_state"], json!(activity.work_state));
  assert_eq!(
    detail["thinking_since"],
    json!(busy_since.to_isoformat_text()),
    "the detail's timer is the busy interval's"
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn a_checkpoint_settles_only_the_runs_it_records_as_ended() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let worker = queued_worker(&store).await;
  let mut guard = store.control_lock().await;
  for index in 0..64 {
    let run_id = format!("r-done-{index}");
    store
      .register_run_locked(&guard, &worker.id, queued_run(&worker.id, &run_id), None)
      .await
      .unwrap();
    store
      .record_finish_locked(guard, &worker.id, &run_id, RunOutcome::new(RunOutcomeKind::Success))
      .await
      .unwrap();
    guard = store.control_lock().await;
  }
  store
    .register_run_locked(&guard, &worker.id, queued_run(&worker.id, "r-queued"), None)
    .await
    .unwrap();
  drop(guard);
  store.clear_chat_events_cache(&worker.id);
  assert!(store.settled_run_ids(&worker.id, 65).is_empty(), "no checkpoint settles nothing");

  // The registrations left a checkpoint of the first event. The status read writes one over the whole log.
  let _ = std::fs::remove_file(store.fact_checkpoint_path(&worker.id));
  store.status_task_state(&worker.id).unwrap();
  let checkpoint =
    OpenOptions::new().write(true).open(store.fact_checkpoint_path(&worker.id)).unwrap();
  checkpoint.set_modified(SystemTime::UNIX_EPOCH).unwrap();
  let settled = store.settled_run_ids(&worker.id, 65);
  assert_eq!(settled.len(), 64);
  assert!(!settled.contains("r-queued"));
  assert_eq!(store.task_tree_activity(&worker.id).unwrap().work_state, "waiting");

  // A log that the checkpoint no longer covers takes its answer away.
  std::fs::write(store.chat_events_path(&worker.id), "{}\n").unwrap();
  assert!(store.settled_run_ids(&worker.id, 65).is_empty());
}

#[tokio::test]
async fn run_with_ended_at_is_settled_without_reading_its_history() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let worker = queued_worker(&store).await;
  let guard = store.control_lock().await;
  store
    .register_run_locked(&guard, &worker.id, queued_run(&worker.id, "r-done"), None)
    .await
    .unwrap();
  store
    .record_finish_locked(guard, &worker.id, "r-done", RunOutcome::new(RunOutcomeKind::Success))
    .await
    .unwrap();
  store.clear_chat_events_cache(&worker.id);

  let reads_before = store.history_work().file_reads;
  assert_eq!(store.task_tree_activity(&worker.id).unwrap().work_state, "idle");
  assert_eq!(
    store.history_work().file_reads,
    reads_before,
    "a run whose record has ended_at reads no history"
  );
  assert!(store.cached_chat_events(&worker.id).is_none());
}

/// A page's rows across an append to an open worker. The worker's history identity is read either just before or
/// just after the append, and every row shows the worker wholly before or wholly after it.
async fn tree_rows_computed_across_an_append(stage: IdentityStage) {
  let home = tempfile::tempdir().unwrap();
  let store = Arc::new(make_store(home.path()));
  let root = create_node(&store, "tree-root", None, TaskProfile::Manager).await;
  let mid = create_node(&store, "tree-mid", Some(&root.id), TaskProfile::Manager).await;
  let worker = create_node(&store, "tree-worker", Some(&mid.id), TaskProfile::Worker).await;
  let guard = store.control_lock().await;
  store
    .register_run_locked(&guard, &worker.id, queued_run(&worker.id, "r-queued"), None)
    .await
    .unwrap();
  drop(guard);
  for session_id in [&root.id, &mid.id, &worker.id] {
    store.clear_chat_events_cache(session_id);
  }
  let before = store
    .task_tree_page(&store.task_tree_snapshot().unwrap(), Some(&root.id), true, None, 100)
    .unwrap()
    .rows;
  assert_eq!(before[0].open_descendant_count, 1);
  // An announced history change makes the read below validate the stored page instead of answering it outright.
  store.clear_chat_events_cache(&root.id);

  let (paused_tx, paused_rx) = std::sync::mpsc::channel();
  let (resume_tx, resume_rx) = std::sync::mpsc::channel::<()>();
  let resume_rx = Mutex::new(resume_rx);
  let worker_id = worker.id.clone();
  let paused = AtomicBool::new(false);
  *store.identity_hook.lock().unwrap() =
    Some(Arc::new(move |session_id: &str, seen: IdentityStage| {
      if session_id != worker_id || seen != stage || paused.swap(true, Ordering::SeqCst) {
        return;
      }
      paused_tx.send(()).unwrap();
      let _ = resume_rx.lock().unwrap().recv_timeout(Duration::from_secs(1));
    }));

  let reader = Arc::clone(&store);
  let root_id = root.id.clone();
  let rows = tokio::task::spawn_blocking(move || -> StoreResult<Arc<Vec<TaskTreeRow>>> {
    let snapshot = reader.task_tree_snapshot()?;
    Ok(reader.task_tree_page(&snapshot, Some(&root_id), true, None, 100)?.rows)
  });
  let paused_seen =
    tokio::task::spawn_blocking(move || paused_rx.recv_timeout(Duration::from_secs(1)).is_ok())
      .await
      .unwrap();
  assert!(paused_seen, "the row computation reads the worker's history identity");
  append(&store, &worker.id, json!({"type": "task_closed", "outcome": "completed"})).await;
  resume_tx.send(()).unwrap();
  let during = rows.await.unwrap().unwrap();
  *store.identity_hook.lock().unwrap() = None;

  let after = store
    .task_tree_page(&store.task_tree_snapshot().unwrap(), Some(&root.id), true, None, 100)
    .unwrap()
    .rows;
  assert_eq!(after[0].open_descendant_count, 0);
  let expected = if stage == IdentityStage::AfterStat { &before } else { &after };
  assert_eq!(&during, expected);
  assert_eq!(store.task_state_fast(&worker.id).unwrap(), "completed");
  assert_eq!(store.task_tree_activity(&worker.id).unwrap().work_state, "idle");
  for session_id in [&root.id, &mid.id, &worker.id] {
    assert!(store.cached_chat_events(session_id).is_none(), "the page leaves the history uncached");
  }
}

#[tokio::test]
async fn tree_rows_computed_across_an_append_equal_the_rows_before_or_after_it_before_stat() {
  tree_rows_computed_across_an_append(IdentityStage::BeforeStat).await;
}

#[tokio::test]
async fn tree_rows_computed_across_an_append_equal_the_rows_before_or_after_it_after_stat() {
  tree_rows_computed_across_an_append(IdentityStage::AfterStat).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tree_row_computations_share_one_computation_at_a_time() {
  let home = tempfile::tempdir().unwrap();
  let store = Arc::new(make_store(home.path()));
  let root = create_node(&store, "tree-root", None, TaskProfile::Manager).await;
  create_node(&store, "tree-child", Some(&root.id), TaskProfile::Manager).await;
  let active = Arc::new(AtomicUsize::new(0));
  let peak = Arc::new(AtomicUsize::new(0));
  let (active_in_hook, peak_in_hook) = (Arc::clone(&active), Arc::clone(&peak));
  *store.tree_rows_hook.lock().unwrap() = Some(Arc::new(move || {
    let now = active_in_hook.fetch_add(1, Ordering::SeqCst) + 1;
    peak_in_hook.fetch_max(now, Ordering::SeqCst);
    std::thread::yield_now();
    active_in_hook.fetch_sub(1, Ordering::SeqCst);
  }));

  let snapshot = store.task_tree_snapshot().unwrap();
  let start = Arc::new(Barrier::new(3));
  let computations: Vec<_> = (0..2)
    .map(|_| {
      let store = Arc::clone(&store);
      let snapshot = snapshot.clone();
      let root_id = root.id.clone();
      let start = Arc::clone(&start);
      tokio::task::spawn_blocking(move || {
        start.wait();
        store.task_tree_page(&snapshot, Some(&root_id), true, None, 100)
      })
    })
    .collect();
  start.wait();
  for computation in computations {
    computation.await.unwrap().unwrap();
  }
  *store.tree_rows_hook.lock().unwrap() = None;
  assert_eq!(
    peak.load(Ordering::SeqCst),
    1,
    "concurrent tree requests share one computation at a time"
  );
}

#[tokio::test]
async fn a_tree_page_does_not_wait_for_another_parents_computation() {
  let home = tempfile::tempdir().unwrap();
  let store = Arc::new(make_store(home.path()));
  let root = create_node(&store, "apart-root", None, TaskProfile::Manager).await;
  create_node(&store, "apart-child", Some(&root.id), TaskProfile::Manager).await;
  let snapshot = store.task_tree_snapshot().unwrap();
  let page = |parent: Option<&str>| store.task_tree_page(&snapshot, parent, true, None, 100);
  store.with_tree_page_locked_for_test(None, || {
    assert_eq!(page(Some(&root.id)).unwrap().rows.len(), 1);
  });
}

#[tokio::test]
async fn a_repeat_tree_page_serves_the_stored_rows_until_an_input_moves() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let root = create_node(&store, "memo-root", None, TaskProfile::Manager).await;
  let child = create_node(&store, "memo-child", Some(&root.id), TaskProfile::Manager).await;

  let first = store
    .task_tree_page(&store.task_tree_snapshot().unwrap(), Some(&root.id), true, None, 100)
    .unwrap();
  let calls = store.task_tree_activity_call_count();
  let second = store
    .task_tree_page(&store.task_tree_snapshot().unwrap(), Some(&root.id), true, None, 100)
    .unwrap();
  assert_eq!(second.rows, first.rows);
  assert_eq!(
    store.task_tree_activity_call_count(),
    calls,
    "a repeat page serves the stored rows without deriving their activity again"
  );

  append(&store, &child.id, json!({"type": "task_closed", "outcome": "completed"})).await;
  let after_append = store
    .task_tree_page(&store.task_tree_snapshot().unwrap(), Some(&root.id), true, None, 100)
    .unwrap();
  assert_eq!(
    after_append.rows[0].task_state, "completed",
    "a changed history identity recomputes the page"
  );

  // A rebuild can carry the same revision while a metadata-derived field moved, so the build bounds the memo.
  store.invalidate_tree_index();
  let calls = store.task_tree_activity_call_count();
  store
    .task_tree_page(&store.task_tree_snapshot().unwrap(), Some(&root.id), true, None, 100)
    .unwrap();
  assert!(
    store.task_tree_activity_call_count() > calls,
    "a new index build computes the page again"
  );
}

/// A repeat page answers from the memo alone until the store writes or removes a history. The page a validation keeps
/// answers the requests after it without another stat.
#[tokio::test]
async fn a_repeat_tree_page_reads_no_history_identity_until_the_store_writes_a_history() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let root = create_node(&store, "quiet-root", None, TaskProfile::Manager).await;
  let child = create_node(&store, "quiet-child", Some(&root.id), TaskProfile::Manager).await;

  let first = store
    .task_tree_page(&store.task_tree_snapshot().unwrap(), Some(&root.id), true, None, 100)
    .unwrap();
  let identity_reads = Arc::new(AtomicUsize::new(0));
  let counter = Arc::clone(&identity_reads);
  *store.identity_hook.lock().unwrap() = Some(Arc::new(move |_: &str, stage: IdentityStage| {
    if stage == IdentityStage::BeforeStat {
      counter.fetch_add(1, Ordering::SeqCst);
    }
  }));

  let quiet = store
    .task_tree_page(&store.task_tree_snapshot().unwrap(), Some(&root.id), true, None, 100)
    .unwrap();
  assert_eq!(quiet.rows, first.rows);
  assert_eq!(
    identity_reads.load(Ordering::SeqCst),
    0,
    "a page no history write names answers without a stat"
  );

  append(&store, &child.id, json!({"type": "user", "content": "hello"})).await;
  let validated = store
    .task_tree_page(&store.task_tree_snapshot().unwrap(), Some(&root.id), true, None, 100)
    .unwrap();
  assert!(
    identity_reads.load(Ordering::SeqCst) > 0,
    "a history write makes the page read the identities again"
  );
  assert_eq!(validated.rows, first.rows);

  let reads_after_validation = identity_reads.load(Ordering::SeqCst);
  let settled = store
    .task_tree_page(&store.task_tree_snapshot().unwrap(), Some(&root.id), true, None, 100)
    .unwrap();
  assert_eq!(settled.rows, first.rows);
  assert_eq!(
    identity_reads.load(Ordering::SeqCst),
    reads_after_validation,
    "the page a validation kept answers the requests after it without another stat"
  );

  store.delete_session_permanently(&child.id).await.unwrap();
  store
    .task_tree_page(&store.task_tree_snapshot().unwrap(), Some(&root.id), true, None, 100)
    .unwrap();
  assert!(
    identity_reads.load(Ordering::SeqCst) > reads_after_validation,
    "a session delete makes the page read the identities again"
  );
  *store.identity_hook.lock().unwrap() = None;
}

#[tokio::test]
#[ignore = "integration"]
async fn a_page_whose_activity_read_proc_is_not_served_from_the_memo() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let node = create_node(&store, "proc-root", None, TaskProfile::Manager).await;
  let guard = store.control_lock().await;
  store.register_run_locked(&guard, &node.id, queued_run(&node.id, "live"), None).await.unwrap();
  drop(guard);
  let pid = std::process::id();
  let pid_start = charliebot_core::proc_identity::read_pid_stat(pid).unwrap().pid_start;
  store.record_launch(&node.id, "live", pid, &pid_start).await.unwrap();

  let first =
    store.task_tree_page(&store.task_tree_snapshot().unwrap(), None, true, None, 100).unwrap();
  assert_eq!(first.rows[0].work_state, "running");
  let calls = store.task_tree_activity_call_count();
  let second =
    store.task_tree_page(&store.task_tree_snapshot().unwrap(), None, true, None, 100).unwrap();
  assert_eq!(second.rows, first.rows);
  assert!(
    store.task_tree_activity_call_count() > calls,
    "a verdict judged through /proc depends on no file, so the page is derived again"
  );
}

#[tokio::test]
async fn run_facts_agree_with_a_cold_refold_across_a_recycle() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let worker = queued_worker(&store).await;
  let guard = store.control_lock().await;
  store.register_run_locked(&guard, &worker.id, queued_run(&worker.id, "r1"), None).await.unwrap();
  store
    .record_finish_locked(guard, &worker.id, "r1", RunOutcome::new(RunOutcomeKind::Success))
    .await
    .unwrap();
  assert_eq!(store.task_tree_activity(&worker.id).unwrap().work_state, "idle");

  let archive = store
    .archive_events_before(&worker.id, UtcDateTime::parse("2999-01-01T00:00:00Z").unwrap())
    .await;
  assert!(archive.unwrap().is_some(), "the recycle archives the finished run's facts");
  assert_eq!(store.task_tree_activity(&worker.id).unwrap().work_state, "idle");

  let guard = store.control_lock().await;
  store.register_run_locked(&guard, &worker.id, queued_run(&worker.id, "r2"), None).await.unwrap();
  store
    .record_finish_locked(guard, &worker.id, "r2", RunOutcome::new(RunOutcomeKind::Success))
    .await
    .unwrap();
  let warm = store.run_facts(&worker.id).unwrap();
  store.clear_chat_events_cache(&worker.id);
  let cold = store.run_facts(&worker.id).unwrap();
  for run_id in ["r1", "r2"] {
    assert_eq!(warm.terminal_outcome(run_id).unwrap(), Some(RunOutcomeKind::Success));
    assert_eq!(cold.terminal_outcome(run_id).unwrap(), warm.terminal_outcome(run_id).unwrap());
  }
}

fn history_reads(store: &Store) -> u64 {
  store.history_reads.load(Ordering::Relaxed)
}

#[tokio::test]
async fn activity_of_a_node_with_fifty_runs_reads_its_history_once() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let node = create_node(&store, "fifty-runs", None, TaskProfile::Manager).await;
  // The records and facts land as files: 30 finished runs, 10 stopped queued runs and 10 queued runs that can start.
  let mut facts = String::new();
  for index in 0..50 {
    let run_id = format!("run-{index:02}");
    let run_dir = store.run_dir(&node.id, &run_id);
    fs::create_dir_all(&run_dir).unwrap();
    let record = serde_json::to_string(&queued_run(&node.id, &run_id)).unwrap();
    fs::write(run_dir.join(crate::run_records::RUN_METADATA_NAME), record).unwrap();
    let fact = match index {
      0..30 => json!({"type": "run_finished", "run_id": run_id, "outcome": "success"}),
      30..40 => json!({"type": "run_stop_requested", "run_id": run_id, "request_id": "stop"}),
      _ => continue,
    };
    facts.push_str(&format!("{fact}\n"));
  }
  let mut log = OpenOptions::new().append(true).open(store.chat_events_path(&node.id)).unwrap();
  Write::write_all(&mut log, facts.as_bytes()).unwrap();
  // The facts landed behind the cache, so the derivation starts cold and parses the log.
  store.clear_chat_events_cache(&node.id);

  let walks_before = store.history_fact_walk_count();
  let activity = store.task_tree_activity(&node.id).unwrap();
  // One walk folds the Run facts for every run, and one walk reads the lifecycle state for the queued runs' gate.
  assert_eq!(
    store.history_fact_walk_count() - walks_before,
    2,
    "one derivation walks the node's history per fact kind, not once per run"
  );
  assert_eq!(
    activity,
    TaskTreeActivity {
      has_running_tasks: false,
      work_state: "waiting".to_string(),
      has_queued_start: true
    }
  );
  assert!(store.cached_chat_events(&node.id).is_none(), "the derivation loads no cached history");

  // The memoized verdict: its key check is the one read, and it walks nothing.
  let walks_before = store.history_fact_walk_count();
  assert_eq!(store.task_tree_activity(&node.id).unwrap(), activity);
  assert_eq!(store.history_fact_walk_count() - walks_before, 0);

  // A new fact moves the key: the queued runs stop, and the node is idle.
  for index in 40..50 {
    append(
      &store,
      &node.id,
      json!({"type": "run_stop_requested", "run_id": format!("run-{index:02}")}),
    )
    .await;
  }
  let walks_before = store.history_fact_walk_count();
  assert_eq!(store.task_tree_activity(&node.id).unwrap().work_state, "idle");
  assert_eq!(store.history_fact_walk_count() - walks_before, 1);
}

#[test]
fn each_unnamed_record_counts_once_in_the_task_fold_pass() {
  use charliebot_core::test_support::LogCapture;
  let records: Vec<Value> = (0..1000)
    .map(|index| json!({"type": "a_writer_added_later", "id": format!("r{index}")}))
    .collect();
  let log = LogCapture::default();
  let _capture = log.install();
  fold_task_facts(&records).unwrap();
  let text = log.text();
  assert_eq!(text.matches("store_fold_unnamed_type").count(), 1, "{text}");
  assert!(text.contains("count=1000"), "{text}");
}

#[test]
fn a_settled_run_never_scans_the_history_for_a_withheld_reason() {
  // The withheld-reason question is asked only on the queued branch, after the outcome and
  // stop-request maps decline the Run. The closure is that question. A settled Run must not ask it, or a node's
  // display-state pass walks its whole history once per Run. That pass cost 912 Runs over a 15 MB log on the
  // production copy.
  let mut facts = RunFacts::default();
  for event in [
    json!({"type": "run_finished", "run_id": "done", "outcome": "success"}),
    json!({"type": "run_stop_requested", "run_id": "stopped"}),
    json!({"type": "run_launch_withheld", "run_id": "queued", "reason": "task closed"}),
  ] {
    facts.observe(&ChatEvent::from_value(&event));
  }
  let mut boot = HostBoot::default();
  let mut scans = 0;

  let terminal = queued_run("session-a", "done");
  assert_eq!(
    facts
      .display_state(&terminal, &mut boot, || {
        scans += 1;
        false
      })
      .unwrap(),
    RunDisplayState::Success
  );
  let stopped = queued_run("session-a", "stopped");
  assert_eq!(
    facts
      .display_state(&stopped, &mut boot, || {
        scans += 1;
        false
      })
      .unwrap(),
    RunDisplayState::Stopped
  );
  assert_eq!(scans, 0, "settled Runs answer from the fact maps without a history scan");

  let queued = queued_run("session-a", "queued");
  assert_eq!(
    facts
      .display_state(&queued, &mut boot, || {
        scans += 1;
        true
      })
      .unwrap(),
    RunDisplayState::Withheld
  );
  assert_eq!(scans, 1, "the queued Run's withheld question scans the history once");
}

#[tokio::test]
async fn a_session_detail_reuses_the_tree_indexs_lifecycle_tail_read() {
  // The session detail reads `task_state` through the shared lifecycle-tail memo, whose entries the index build
  // already fills for every node. The
  // detail must not fall back to a full history fold: on the production copy that fold was the whole tail of the
  // `GET /api/sessions/{id}` p95.
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let node = create_node(&store, "detail-tail", None, TaskProfile::Manager).await;
  append(&store, &node.id, json!({"type": "task_closed", "outcome": "completed"})).await;
  // The index build reads each node's lifecycle tail. The detail answers from that same memo.
  assert_eq!(store.task_state_for_tree_index(&node.id).unwrap(), "completed");

  let tails = store.task_state_tail_read_count();
  let reads = history_reads(&store);
  let detail = store.session_detail(&node.id).unwrap();
  assert_eq!(detail["task_state"], "completed");
  assert_eq!(
    store.task_state_tail_read_count(),
    tails,
    "the detail reuses the index build's tail read"
  );
  assert_eq!(history_reads(&store), reads, "the detail loads no history");
}

#[tokio::test]
async fn a_boot_pass_eviction_keeps_the_node_state_for_the_first_sidebar_read() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let node = create_node(&store, "sealed", None, TaskProfile::Manager).await;
  for run_id in ["done", "queued-a", "queued-b"] {
    let run_dir = store.run_dir(&node.id, run_id);
    fs::create_dir_all(&run_dir).unwrap();
    let record = serde_json::to_string(&queued_run(&node.id, run_id)).unwrap();
    fs::write(run_dir.join(crate::run_records::RUN_METADATA_NAME), record).unwrap();
  }
  append(&store, &node.id, json!({"type": "run_finished", "run_id": "done", "outcome": "success"}))
    .await;
  // The boot pass reads the node's facts, then drops its events.
  store.node_facts(&node.id).unwrap();
  store.evict_recovery_history(&node.id);

  let reads = store.history_work().file_reads;
  let waiting = TaskTreeActivity {
    has_running_tasks: false,
    work_state: "waiting".to_string(),
    has_queued_start: true,
  };
  assert_eq!(store.task_tree_activity(&node.id).unwrap(), waiting);
  assert_eq!(store.task_state(&node.id).unwrap(), "open");
  assert_eq!(
    store.history_work().file_reads,
    reads,
    "the sealed state answers without parsing the log"
  );

  // An append to the cold log moves the file's identity, so the next derivation walks the log again.
  for run_id in ["queued-a", "queued-b"] {
    append(&store, &node.id, json!({"type": "run_stop_requested", "run_id": run_id})).await;
  }
  assert_eq!(store.task_tree_activity(&node.id).unwrap().work_state, "idle");
  assert_eq!(
    store.history_work().file_reads,
    reads,
    "the derivation walks the log and loads no cached history"
  );

  // A fold that misses the last append is not sealed: the read after the eviction scans the log, and loads none of
  // its history.
  store.node_facts(&node.id).unwrap();
  append(&store, &node.id, json!({"type": "task_closed", "outcome": "cancelled"})).await;
  store.evict_recovery_history(&node.id);
  let reads = store.history_work().file_reads;
  assert_eq!(store.task_state(&node.id).unwrap(), "cancelled");
  assert_eq!(store.history_work().file_reads, reads, "the cold scan loads no whole-log history");
}

#[tokio::test]
async fn a_runless_node_is_idle_without_a_history_read() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let node = create_node(&store, "runless", None, TaskProfile::Manager).await;
  // `activity_of` answers a runless node before its task fold, so a fold error does not reach the verdict.
  append(
    &store,
    &node.id,
    json!({"id": "import", "type": "task_imported", "pending_inputs": "malformed"}),
  )
  .await;
  store.evict_recovery_history(&node.id);

  let before = history_reads(&store);
  let activity = store.task_tree_activity(&node.id).unwrap();
  assert_eq!(
    activity,
    TaskTreeActivity {
      has_running_tasks: false,
      work_state: "idle".to_string(),
      has_queued_start: false
    }
  );
  assert_eq!(store.task_tree_activity(&node.id).unwrap(), activity);
  assert_eq!(history_reads(&store), before);
}

#[tokio::test]
#[ignore = "integration"]
async fn an_activity_verdict_that_read_proc_is_not_memoized() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let node = create_node(&store, "live-run", None, TaskProfile::Manager).await;
  let guard = store.control_lock().await;
  store.register_run_locked(&guard, &node.id, queued_run(&node.id, "live"), None).await.unwrap();
  drop(guard);
  let pid = std::process::id();
  let pid_start = charliebot_core::proc_identity::read_pid_stat(pid).unwrap().pid_start;
  store.record_launch(&node.id, "live", pid, &pid_start).await.unwrap();

  let running = TaskTreeActivity {
    has_running_tasks: true,
    work_state: "running".to_string(),
    has_queued_start: false,
  };
  assert_eq!(store.task_tree_activity(&node.id).unwrap(), running);
  assert!(
    !store.activity_cache.lock().unwrap().contains_key(&node.id),
    "a /proc verdict is not stored"
  );

  append(&store, &node.id, json!({"type": "run_finished", "run_id": "live", "outcome": "success"}))
    .await;
  assert_eq!(store.task_tree_activity(&node.id).unwrap().work_state, "idle");
  assert!(
    store.activity_cache.lock().unwrap().contains_key(&node.id),
    "a fact-only verdict is stored"
  );
}

#[tokio::test]
async fn the_task_state_memo_answers_the_full_fold() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let node = create_node(&store, "state-memo", None, TaskProfile::Manager).await;
  let guard = store.control_lock().await;
  store.register_run_locked(&guard, &node.id, queued_run(&node.id, "queued"), None).await.unwrap();
  drop(guard);
  let created_id =
    store.load_chat_events_sync(&node.id).unwrap()[0]["id"].as_str().unwrap().to_string();
  let steps = [
    (json!({"id": "close-1", "type": "task_closed", "outcome": "cancelled"}), "cancelled"),
    (json!({"id": "reopen-1", "type": "task_reopened"}), "open"),
    // A fact whose id repeats an earlier event's id is skipped by the fold.
    (json!({"id": created_id, "type": "task_closed", "outcome": "completed"}), "open"),
    (json!({"id": "close-2", "type": "task_closed", "outcome": ""}), "completed"),
    (json!({"id": "clone", "type": "clone_start"}), "open"),
  ];
  for (event, expected) in steps {
    append(&store, &node.id, event).await;
    assert_eq!(store.task_state(&node.id).unwrap(), expected);
    assert_eq!(store.facts_of(&node.id).unwrap().task_state, expected);
  }

  let import =
    json!({"id": "import", "type": "task_imported", "pending_inputs": [{"input_id": ""}]});
  append(&store, &node.id, import).await;
  let fold_error = store.facts_of(&node.id).unwrap_err().to_string();
  assert_eq!(store.task_state(&node.id).unwrap_err().to_string(), fold_error);
  // The activity reads only the lifecycle and Run facts, so the rejected fact does not reach it.
  assert_eq!(store.task_tree_activity(&node.id).unwrap().work_state, "waiting");
  // The Run facts still fold past the rejected fact.
  append(
    &store,
    &node.id,
    json!({"type": "run_finished", "run_id": "queued", "outcome": "failed"}),
  )
  .await;
  assert_eq!(store.run_display_state(&node.id, "queued").unwrap(), RunDisplayState::Failed);
}

/// Writes `run_ids`' run records without runs, as the fifty-runs fixture does.
fn write_run_records(store: &Store, session_id: &str, run_ids: &[&str]) {
  for run_id in run_ids {
    let run_dir = store.run_dir(session_id, run_id);
    fs::create_dir_all(&run_dir).unwrap();
    let record = serde_json::to_string(&queued_run(session_id, run_id)).unwrap();
    fs::write(run_dir.join(crate::run_records::RUN_METADATA_NAME), record).unwrap();
  }
}

/// The activity derivation's run facts and the queued gate's task state answer from the fact checkpoint
/// and the sealed fold, and give the verdicts the history walk gives.
#[tokio::test]
async fn activity_answers_from_the_fact_checkpoint_and_sealed_fold() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let node = create_node(&store, "checkpoint-activity", None, TaskProfile::Manager).await;
  write_run_records(&store, &node.id, &["done", "stopped", "queued"]);
  append(&store, &node.id, json!({"type": "user", "content": "kickoff"})).await;
  append(&store, &node.id, json!({"type": "run_finished", "run_id": "done", "outcome": "success"}))
    .await;
  append(
    &store,
    &node.id,
    json!({"type": "run_stop_requested", "run_id": "stopped", "request_id": "stop-1"}),
  )
  .await;
  append(&store, &node.id, json!({"type": "task_closed", "outcome": "completed"})).await;
  append(&store, &node.id, json!({"type": "task_reopened"})).await;
  // The checkpoint covers this history; the appended tail folds past it.
  assert!(store.scan_live_facts(&node.id).unwrap().is_some());
  append(&store, &node.id, json!({"type": "user", "content": "after the checkpoint"})).await;
  store.clear_chat_events_cache(&node.id);

  let walks_before = store.history_fact_walk_count();
  let archives_before = store.history_fact_walk_archive_count();
  let activity = store.task_tree_activity(&node.id).unwrap();
  assert_eq!(
    activity,
    TaskTreeActivity {
      has_running_tasks: false,
      work_state: "waiting".to_string(),
      has_queued_start: true
    }
  );
  assert_eq!(store.history_fact_walk_count(), walks_before, "the run facts walk nothing");
  assert_eq!(
    store.history_fact_walk_archive_count(),
    archives_before,
    "the run facts open no archive"
  );
  assert!(store.cached_chat_events(&node.id).is_none(), "the derivation loads no history");

  // A close after the checkpoint folds into the tail, and the queued run's gate reads the sealed state.
  append(&store, &node.id, json!({"type": "task_closed", "outcome": "failed"})).await;
  let activity = store.task_tree_activity(&node.id).unwrap();
  assert_eq!(activity.work_state, "idle", "a queued run on a closed task waits on nothing");
  assert_eq!(store.task_state_for_tree_index(&node.id).unwrap(), "failed");
  assert_eq!(store.history_fact_walk_count(), walks_before, "the close still walks nothing");

  // Without the checkpoint the same history walks to the same verdicts.
  std::fs::remove_file(store.fact_checkpoint_path(&node.id)).unwrap();
  drop(store);
  let store = make_store(home.path());
  let walked = store.task_tree_activity(&node.id).unwrap();
  assert_eq!(walked, activity, "the walk gives the checkpoint fold's verdict");
  assert!(store.history_fact_walk_count() > 0, "the fallback did walk the history");
}

/// The three session shapes the sidebar probe reads: a run that never ended, a run with a stop request, and a task
/// that closed and reopened. Each log's checkpoint covers a prefix and a tail follows it.
async fn write_probe_shapes(store: &Store) -> Vec<String> {
  let shapes = [
    ("unended", vec![json!({"type": "user", "content": "kickoff"})]),
    (
      "stopping",
      vec![json!({"type": "run_stop_requested", "run_id": "unended", "request_id": "stop-1"})],
    ),
    (
      "reopened",
      vec![
        json!({"type": "run_finished", "run_id": "unended", "outcome": "success"}),
        json!({"type": "task_closed", "outcome": "completed"}),
        json!({"type": "task_reopened"}),
      ],
    ),
  ];
  let mut ids = Vec::new();
  for (name, events) in shapes {
    let node = create_node(store, name, None, TaskProfile::Manager).await;
    write_run_records(store, &node.id, &["unended"]);
    for event in events {
      append(store, &node.id, event).await;
    }
    assert!(store.scan_live_facts(&node.id).unwrap().is_some());
    append(store, &node.id, json!({"type": "user", "content": "after the checkpoint"})).await;
    ids.push(node.id);
  }
  ids
}

/// What the sidebar probe reads of one session: its run outcomes, its stop requests, its task state and its activity.
/// `observed_events` is left out: the walk counts run facts only, a fold counts every event, and no verdict reads it.
fn probe_answers(store: &Store, session_id: &str, sealed: bool) -> (String, TaskTreeActivity) {
  let identity = NodeReads::new(store).identity(session_id).unwrap();
  let activity = store.task_tree_activity(session_id).unwrap();
  let runs = store.run_facts_at(session_id, identity).unwrap();
  let state = store.task_state_at(session_id, identity, sealed, None).unwrap();
  (format!("{:?} {:?} {state:?}", runs.outcomes, runs.stop_requests), activity)
}

/// The checkpoint and sealed-fold reads answer every probed item as the history walk does.
#[tokio::test]
async fn probe_reads_equal_the_history_walk() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let ids = write_probe_shapes(&store).await;
  drop(store);

  let store = make_store(home.path());
  let read: Vec<_> = ids.iter().map(|id| probe_answers(&store, id, true)).collect();
  assert_eq!(store.history_fact_walk_count(), 0, "the checkpoint answered every run fact");
  for id in &ids {
    std::fs::remove_file(store.fact_checkpoint_path(id)).unwrap();
  }
  drop(store);
  let store = make_store(home.path());
  let walked: Vec<_> = ids.iter().map(|id| probe_answers(&store, id, false)).collect();
  assert!(store.history_fact_walk_count() > 0, "the control walked the history");
  assert_eq!(read, walked);
}

/// A probe of a checkpointed session reads the checkpoint and the tail: its history walks and whole-log loads stay
/// under the cap.
#[tokio::test]
async fn a_probe_of_a_checkpointed_session_reads_under_a_byte_cap() {
  const CAP: u64 = 256 * 1024;
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let node = create_node(&store, "large-log", None, TaskProfile::Manager).await;
  write_run_records(&store, &node.id, &["unended"]);
  let filler = "x".repeat(64 * 1024);
  for _ in 0..32 {
    append(&store, &node.id, json!({"type": "assistant", "content": filler})).await;
  }
  assert!(store.scan_live_facts(&node.id).unwrap().is_some());
  drop(store);

  let store = make_store(home.path());
  store.task_tree_activity(&node.id).unwrap();
  let read = store.history_fact_walk_live_bytes.load(Ordering::Relaxed)
    + store.history_work().file_read_bytes;
  assert!(read < CAP, "the probe read {read} bytes of a log above 2 MiB");
}

/// A cold read stores its checkpoint fold, then answers. Another thread removes the stored state in between.
#[tokio::test]
async fn a_state_read_answers_when_its_memo_entry_is_removed_under_it() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let node = create_node(&store, "raced-state", None, TaskProfile::Manager).await;
  append(&store, &node.id, json!({"type": "task_closed", "outcome": "completed"})).await;
  assert!(store.scan_live_facts(&node.id).unwrap().is_some());
  drop(store);
  let store = make_store(home.path());

  std::thread::scope(|scope| {
    // The fold takes this lock after it stores the state, so the reader waits here with the entry stored.
    let held = store.sealed_prompt_changes.lock().unwrap();
    let reader = scope.spawn(|| store.task_state(&node.id));
    while store.node_state_cache.lock().unwrap().remove(&node.id).is_none() {
      assert!(!reader.is_finished(), "the read stores its state through the checkpoint fold");
      std::thread::yield_now();
    }
    drop(held);
    assert_eq!(reader.join().unwrap().unwrap(), "completed");
  });
}

/// A sealed fold whose task facts failed still lets the activity's lifecycle gate walk the tail, so the
/// row answers as it always did.
#[tokio::test]
async fn activity_walks_past_a_sealed_task_fold_error() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let node = create_node(&store, "sealed-task-error", None, TaskProfile::Manager).await;
  write_run_records(&store, &node.id, &["queued"]);
  append(
    &store,
    &node.id,
    json!({"id": "bad-import", "type": "task_imported", "pending_inputs": "malformed"}),
  )
  .await;
  // A cold fold seals the log's facts; its task fold keeps the import's error.
  store.clear_chat_events_cache(&node.id);
  store.node_facts(&node.id).unwrap();
  store.clear_chat_events_cache(&node.id);

  let activity = store.task_tree_activity(&node.id).unwrap();
  assert_eq!(
    activity,
    TaskTreeActivity {
      has_running_tasks: false,
      work_state: "waiting".to_string(),
      has_queued_start: true
    }
  );
}

/// A probe of a session whose events are cached leaves its fact memo warm, so the next facts read folds only the
/// appended events.
#[tokio::test]
async fn a_probe_of_a_warm_session_keeps_its_fact_memo() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let node = create_node(&store, "warm-probe", None, TaskProfile::Manager).await;
  write_run_records(&store, &node.id, &["unended"]);
  for _ in 0..8 {
    append(&store, &node.id, json!({"type": "user", "content": "kickoff"})).await;
  }
  assert!(store.scan_live_facts(&node.id).unwrap().is_some());
  store.load_all_facts_shared_sync(&node.id).unwrap();
  store.node_facts(&node.id).unwrap();
  append(&store, &node.id, json!({"type": "user", "content": "while warm"})).await;

  let folded_before = store.history_work().folded_events;
  store.task_tree_activity(&node.id).unwrap();
  store.node_facts(&node.id).unwrap();
  assert_eq!(store.history_work().folded_events - folded_before, 1);
}

#[tokio::test]
async fn repeated_task_state_reads_fold_a_node_once() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let node = create_node(&store, "state-repeat", None, TaskProfile::Manager).await;
  let event_count = store.load_chat_events_shared_sync(&node.id).unwrap().len() as u64;
  let before = store.history_work();
  for _ in 0..100 {
    assert_eq!(store.task_state(&node.id).unwrap(), "open");
  }
  let after = store.history_work();
  assert_eq!(after.node_state_full_folds - before.node_state_full_folds, 1);
  assert_eq!(after.node_state_folded_events - before.node_state_folded_events, event_count);
}

#[tokio::test]
async fn task_facts_share_cached_event_payloads_until_cache_invalidation() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let node = create_node(&store, "shared-task-events", None, TaskProfile::Manager).await;
  let event = store
    .append_chat_event(&node.id, json!({"type": "user", "content": "synthetic shared payload"}))
    .await
    .unwrap();
  let id = event.get("id").unwrap().as_str().unwrap();

  let before = store.history_work();
  let history = store.load_chat_events_shared_sync(&node.id).unwrap();
  let facts = store.node_facts(&node.id).unwrap();
  let identity = match store.live_history(&node.id).unwrap() {
    LiveHistory::Cached { identity, .. } => identity,
    LiveHistory::Cold(_) => panic!("the task event list remains cached"),
  };
  let cached = history
    .iter()
    .find(|candidate| candidate.get("id").and_then(CompactValue::as_str) == Some(id))
    .unwrap();
  let fact = facts.task().unwrap().events_by_id.get(id).unwrap();
  assert!(Arc::ptr_eq(cached, fact), "task facts point at the one cached parsed payload");
  assert!(Arc::ptr_eq(cached, &facts.task().unwrap().input_candidates[0]));
  assert_eq!(
    Arc::strong_count(cached),
    3,
    "the history, ordered id map, and candidate list share one payload"
  );
  assert_eq!(store.history_work().owned_event_clones, before.owned_event_clones);
  assert_eq!(
    store.run_facts_memo.lock().unwrap().get(&identity).unwrap().events.len(),
    history.len(),
    "the run-facts memo retains the list whose identity it keys"
  );

  store
    .append_chat_event(&node.id, json!({"type": "agent_message", "content": "append"}))
    .await
    .unwrap();
  let appended = store.load_chat_events_shared_sync(&node.id).unwrap();
  let appended_identity = match store.live_history(&node.id).unwrap() {
    LiveHistory::Cached { identity, .. } => identity,
    LiveHistory::Cold(_) => panic!("the appended event list remains cached"),
  };
  assert!(Arc::ptr_eq(&identity, &appended_identity), "append keeps the Python list identity");
  assert_eq!(
    store.run_facts_memo.lock().unwrap().get(&identity).unwrap().events.len(),
    appended.len(),
    "append refreshes the retained list without adding a memo entry"
  );
  let still_cached = appended
    .iter()
    .find(|candidate| candidate.get("id").and_then(CompactValue::as_str) == Some(id))
    .unwrap();
  assert!(Arc::ptr_eq(cached, still_cached), "an append shares every existing parsed payload");

  store.clear_chat_events_cache(&node.id);
  let reloaded = store.load_chat_events_shared_sync(&node.id).unwrap();
  let replacement_identity = match store.live_history(&node.id).unwrap() {
    LiveHistory::Cached { identity, .. } => identity,
    LiveHistory::Cold(_) => panic!("the reloaded event list remains cached"),
  };
  assert!(
    !Arc::ptr_eq(&identity, &replacement_identity),
    "clear and reload replaces the Python list identity"
  );
  let replaced = reloaded
    .iter()
    .find(|candidate| candidate.get("id").and_then(CompactValue::as_str) == Some(id))
    .unwrap();
  assert!(
    !Arc::ptr_eq(cached, replaced),
    "cache invalidation reparses the event and replaces its identity"
  );
  let refreshed_facts = store.node_facts(&node.id).unwrap();
  assert!(Arc::ptr_eq(replaced, refreshed_facts.task().unwrap().events_by_id.get(id).unwrap()));
  let memo = store.run_facts_memo.lock().unwrap();
  assert_eq!(
    memo.len(),
    2,
    "replacement creates a miss while the bounded memo retains the prior list"
  );
  assert!(memo.get(&identity).is_some(), "the old list remains strongly retained until eviction");
  assert!(memo.get(&replacement_identity).is_some(), "the replacement list gets its own entry");
}

#[test]
fn node_fact_fold_checks_stop_at_each_256_event_boundary() {
  let events = (0..1024)
    .map(|index| {
      Arc::new(
        json!({
          "id": format!("finish-{index}"),
          "type": "run_finished",
          "run_id": format!("run-{index}"),
          "outcome": "success"
        })
        .into(),
      )
    })
    .collect::<Vec<_>>();
  let mut facts = NodeFacts::default();
  let mut runs = RunFacts::default();
  let mut checks = 0;
  let folded = fold_node_facts_from(
    &synthetic_session(),
    &mut facts,
    &events,
    0,
    &mut || {
      checks += 1;
      checks == 3
    },
    Some(&mut runs),
  )
  .unwrap();

  assert!(!folded);
  assert_eq!(checks, 3, "the fold checks once initially and then at the 256 event boundary");
  assert_eq!(runs.terminal_outcome("run-255").unwrap(), Some(RunOutcomeKind::Success));
  assert_eq!(runs.terminal_outcome("run-256").unwrap(), None);
}

#[test]
fn node_fact_fold_visits_each_event_once_for_task_and_run_facts() {
  let events = [
    Arc::new(
      json!({"id": "finish-a", "type": "run_finished", "run_id": "run-a", "outcome": "success"})
        .into(),
    ),
    Arc::new(json!({"id": "stop-b", "type": "run_stop_requested", "run_id": "run-b"}).into()),
    Arc::new(json!({"id": "user-c", "type": "user", "content": "synthetic"}).into()),
  ];
  let mut facts = NodeFacts::default();
  let mut runs = RunFacts::default();
  let mut stop_checks = 0;
  let completed = fold_node_facts_from(
    &synthetic_session(),
    &mut facts,
    &events,
    0,
    &mut || {
      stop_checks += 1;
      false
    },
    Some(&mut runs),
  )
  .unwrap();

  assert!(completed);
  assert_eq!(
    runs.observed_events,
    events.len(),
    "Run facts observe one event visit per history entry"
  );
  assert_eq!(
    facts.task().unwrap().covered,
    events.len(),
    "task facts cover the same events in that pass"
  );
  assert_eq!(
    stop_checks, 3,
    "one block needs an initial, block-boundary, and completion stop check"
  );
}

/// A stop that lands during a cold read returns no facts and publishes no parsed history. The cold scan checks the
/// stop flag before it starts and before its facts are returned; the next read answers the full fold.
#[tokio::test]
async fn node_facts_cold_read_honors_a_stop_and_publishes_no_prefix() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let node = create_node(&store, "stop-cold-event-read", None, TaskProfile::Manager).await;
  for index in 0..5 {
    append(&store, &node.id, json!({"type": "user", "content": format!("synthetic-{index}")}))
      .await;
  }
  let expected_events = store.load_chat_events_shared_sync(&node.id).unwrap().len();
  store.clear_chat_events_cache(&node.id);

  let mut checks = 0;
  let facts = store
    .node_facts_until(&node.id, &mut || {
      checks += 1;
      checks >= 2
    })
    .unwrap();

  assert!(facts.is_none(), "the stopped recovery returns no partial node facts");
  assert_eq!(checks, 2, "the stop is checked before the cold scan starts and is honored there");
  assert!(
    store.cached_chat_events(&node.id).is_none(),
    "a cancelled read does not publish its parsed prefix"
  );
  assert_eq!(store.node_facts(&node.id).unwrap().task().unwrap().covered, expected_events);
  assert_eq!(store.load_chat_events_shared_sync(&node.id).unwrap().len(), expected_events);
}

#[test]
fn task_spec_hash_matches_canonical_text() {
  let implement = TaskSpec {
    goal: "Ship the é change".to_string(),
    repo_path: Some("/home/synthetic/repo".to_string()),
    base_branch: Some("main".to_string()),
    task_type: Some(TaskType::Implement),
    keep_worktree: true,
    cold_read: None,
    approver: TaskApprover::User,
    improve_host: None,
    needs_images: false,
    force_push_branch: None,
  };
  let text = serde_json::to_string(&implement).unwrap();
  assert_eq!(
    text,
    concat!(
      r#"{"goal":"Ship the é change","repo_path":"/home/synthetic/repo","#,
      r#""base_branch":"main","task_type":"implement","keep_worktree":true,"cold_read":null}"#
    )
  );
  assert_eq!(
    task_spec_hash(&implement).unwrap(),
    "e7fbf6373f6bd68ec36edba7afc6737364e61cea3e41a40e14d2c8aa8d745891"
  );

  let verify = TaskSpec {
    goal: "check".to_string(),
    repo_path: None,
    base_branch: None,
    task_type: Some(TaskType::Verify),
    keep_worktree: false,
    cold_read: None,
    approver: TaskApprover::User,
    improve_host: None,
    needs_images: false,
    force_push_branch: None,
  };
  assert_eq!(
    serde_json::to_string(&verify).unwrap(),
    concat!(
      r#"{"goal":"check","repo_path":null,"base_branch":null,"#,
      r#""task_type":"verify","keep_worktree":false,"cold_read":null}"#
    )
  );
  assert_eq!(
    task_spec_hash(&verify).unwrap(),
    "c82e3d1be5c5baed6963893dae49d1ab7dec73a8863b95bb343f679f135ac8e6"
  );

  // A record written while the retired keys existed still reads, and the read drops them: the next save omits them.
  let written_with_retired_keys = concat!(
    r#"{"goal":"check","acceptance":["tests pass"],"context_refs":["docs/a.md"],"repo_path":null,"#,
    r#""base_branch":null,"task_type":"verify","keep_worktree":false,"cold_read":null,"context_work":true}"#
  );
  let read = serde_json::from_str::<TaskSpec>(written_with_retired_keys).unwrap();
  assert_eq!(read, verify);
  assert_eq!(serde_json::to_string(&read).unwrap(), serde_json::to_string(&verify).unwrap());
}

#[test]
fn staging_dir_name_carries_task_id_process_id_and_uuid() {
  let name = staging_dir_name("synthetic-task-id");
  // The tree walkers skip staging dirs on the `.task-` prefix and `.tmp` suffix alone
  // (task_tree.rs build_tree_index), so both ends must hold.
  assert!(name.starts_with(".task-synthetic-task-id-"), "unexpected staging name prefix: {name}");
  assert!(name.ends_with(".tmp"), "unexpected staging name suffix: {name}");
  let body = name.trim_start_matches(".task-").trim_end_matches(".tmp");
  let mut parts = body.rsplitn(3, '-');
  let uuid_part = parts.next().expect("staging name has no uuid segment");
  let pid_part = parts.next().expect("staging name has no pid segment");
  let id_part = parts.next().expect("staging name has no task id segment");
  assert_eq!(id_part, "synthetic-task-id");
  assert_eq!(pid_part.parse::<u32>().unwrap(), std::process::id());
  assert_eq!(uuid_part.len(), 32);
  assert!(uuid_part.chars().all(|c| c.is_ascii_hexdigit()));
}

/// A sealed session holds each chat-content line as a stand-in that keeps only its id and type, and `admits_input`
/// rejects every one of them. A turn's inputs are selected by id from the same facts, so no stand-in reaches a turn.
#[test]
fn admits_input_rejects_every_stand_in_of_a_sealed_session() {
  let (_home, store) = crate::store::test_support::make_test_store();
  let lines = [
    json!({"id": "assistant-line", "type": event_types::ASSISTANT, "content": "x"}),
    json!({"id": "system-line", "type": event_types::SYSTEM, "content": "x"}),
    json!({"id": "result-line", "type": event_types::RESULT, "content": "x"}),
    json!({"id": "tool-use-line", "type": event_types::TOOL_USE, "content": "x"}),
    json!({"id": "tool-result-line", "type": event_types::TOOL_RESULT, "content": "x"}),
    json!({"id": "thinking-line", "type": event_types::THINKING, "content": "x"}),
    json!({"id": "rate-limit-line", "type": event_types::RATE_LIMIT_EVENT, "content": "x"}),
    json!({"id": "master-done-line", "type": event_types::MASTER_DONE, "content": "x"}),
    json!({"id": "structured-user-line", "type": event_types::USER, "content": [{"type": "tool_result"}]}),
  ];
  let path = store.chat_events_path("synthetic");
  std::fs::create_dir_all(path.parent().unwrap()).unwrap();
  let mut log = Vec::new();
  for line in &lines {
    serde_json::to_writer(&mut log, line).unwrap();
    log.push(b'\n');
  }
  std::fs::write(&path, log).unwrap();
  let scanned =
    store.scan_live_facts("synthetic").unwrap().expect("nothing writes during the scan");
  assert!(store.seal_scanned_facts("synthetic", &scanned).unwrap());

  let facts = store.node_facts("synthetic").unwrap();
  let task = facts.task().unwrap();
  for line in &lines {
    let id = line["id"].as_str().unwrap();
    let sealed = task.events_by_id.find_event(id).expect("the seal indexes every line");
    assert!(sealed.get("content").is_none(), "the seal holds {id} as a stand-in");
    assert!(!admits_input(&sealed), "admits_input rejects the stand-in {id}");
  }
}

#[test]
fn a_cold_scan_keeps_the_click_of_an_item_a_web_status_still_lists() {
  let (_home, store) = crate::store::test_support::make_test_store();
  let item = crate::waiting_item_id::item_id("Approve", "", "");
  let click = format!(
    "[Status · Waiting on you]\n1. ▸ Waiting on you · session synthetic · item {item} · since 2026-11-06T16:50:57Z\n   ↳ Done"
  );
  let lines = [
    json!({"id": "click", "type": "user", "content": click}),
    json!({"id": "status", "type": event_types::WEB_STATUS, "web_status": {"waiting": [{"text": "Approve"}]}}),
  ];
  let path = store.chat_events_path("synthetic");
  std::fs::create_dir_all(path.parent().unwrap()).unwrap();
  std::fs::write(&path, lines.map(|line| format!("{line}\n")).concat()).unwrap();

  let clicked = store.status_clicked("synthetic").unwrap();
  assert_eq!(clicked.into_iter().map(|record| record.item_id).collect::<Vec<_>>(), [item]);
}

#[tokio::test]
async fn patch_task_system_caller_moves_an_idle_node_under_the_same_guards_and_records_the_system_actor()
 {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let target = create_node(&store, "system-target", None, TaskProfile::Manager).await;
  let moved = create_node(&store, "system-moved", None, TaskProfile::Manager).await;
  let busy = StubGuards {
    pending: HashMap::from([(moved.id.clone(), vec!["a pending input".to_string()])]),
  };
  let reparent =
    PatchTask { task_parent_id: Some(Some(target.id.clone())), ..PatchTask::default() };

  let error =
    store.patch_task(&moved.id, reparent.clone(), TaskCaller::System, &busy).await.unwrap_err();
  assert_eq!(error.status_code(), Some(409));
  assert_eq!(store.get_session(&moved.id).await.unwrap().unwrap().task_parent_id, None);

  let patched = store
    .patch_task(&moved.id, reparent, TaskCaller::System, &StubGuards::default())
    .await
    .unwrap();
  assert_eq!(patched.task_parent_id.as_deref(), Some(target.id.as_str()));
  let fact = store
    .load_chat_events_sync(&moved.id)
    .unwrap()
    .into_iter()
    .map(|event| event.to_value())
    .find(|event| event["type"] == event_types::TASK_REPARENTED)
    .expect("the move is recorded");
  assert_eq!(fact[control_events::ACTOR_FIELD], ACTOR_SYSTEM);
}

#[tokio::test]
async fn an_unchanged_closed_session_reads_no_run_record_on_the_next_walk() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let root = create_node(&store, "settled-root", None, TaskProfile::Manager).await;
  let child = create_node(&store, "settled-child", Some(&root.id), TaskProfile::Manager).await;
  let mut settled = queued_run(&child.id, "settled-run");
  settled.ended_at = Some(UtcDateTime::now());
  store.write_run_record(&child.id, &settled).unwrap();
  append(&store, &child.id, json!({"type": "task_closed", "outcome": "completed"})).await;
  let page = || {
    let snapshot = store.task_tree_snapshot().unwrap();
    store.task_tree_page(&snapshot, Some(&root.id), true, None, 100).unwrap()
  };
  let first = page();
  // A later event moves the history identity, so the activity verdict is derived again.
  append(&store, &child.id, json!({"type": "user"})).await;
  let reads = store.run_record_read_count();
  assert_eq!(page().rows, first.rows);
  assert_eq!(store.run_record_read_count(), reads);

  store.write_run_record(&child.id, &queued_run(&child.id, "later-run")).unwrap();
  assert_eq!(page().rows[0].work_state, "idle", "a queued run of a closed task never launches");
  assert!(store.run_record_read_count() > reads, "a run written since is read");
  append(&store, &child.id, json!({"type": "task_reopened"})).await;
  let reads = store.run_record_read_count();
  assert_eq!(page().rows[0].work_state, "waiting");
  assert_eq!(store.run_record_read_count(), reads, "a reopen reads the kept unsettled run");
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_in_line_for_one_page_share_one_computation() {
  let home = tempfile::tempdir().unwrap();
  let store = Arc::new(make_store(home.path()));
  let root = create_node(&store, "line-root", None, TaskProfile::Manager).await;
  let child = create_node(&store, "line-child", Some(&root.id), TaskProfile::Manager).await;
  let computations = Arc::new(AtomicUsize::new(0));
  let (counted, writer, child_id) =
    (Arc::clone(&computations), Arc::downgrade(&store), child.id.clone());
  // A run write during the computation keeps the page out of the store's memo.
  *store.tree_rows_hook.lock().unwrap() = Some(Arc::new(move || {
    counted.fetch_add(1, Ordering::SeqCst);
    writer.upgrade().unwrap().invalidate_cache(&child_id);
  }));
  let snapshot = store.task_tree_snapshot().unwrap();
  let mut waiters = Vec::new();
  store.with_tree_page_locked_for_test(Some(&root.id), || {
    for _ in 0..4 {
      let (store, snapshot, root_id) = (Arc::clone(&store), snapshot.clone(), root.id.clone());
      waiters.push(std::thread::spawn(move || {
        store.task_tree_page(&snapshot, Some(&root_id), true, None, 100).unwrap().rows
      }));
    }
    while store.tree_page_locks.waiting(Some(&root.id)) < 4 {
      std::thread::yield_now();
    }
  });
  for waiter in waiters {
    assert_eq!(waiter.join().unwrap().len(), 1);
  }
  *store.tree_rows_hook.lock().unwrap() = None;
  assert_eq!(computations.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_shared_page_hit_and_a_memo_hit_read_apart_on_the_probe() {
  let home = tempfile::tempdir().unwrap();
  let store = Arc::new(make_store(home.path()));
  let root = create_node(&store, "probe-root", None, TaskProfile::Manager).await;
  let child = create_node(&store, "probe-child", Some(&root.id), TaskProfile::Manager).await;
  // A run write during the computation moves the records generation, so no memo entry names the page.
  let (writer, child_id, run) =
    (Arc::downgrade(&store), child.id.clone(), queued_run(&child.id, "probe-run"));
  *store.tree_rows_hook.lock().unwrap() = Some(Arc::new(move || {
    writer.upgrade().unwrap().write_run_record(&child_id, &run).unwrap();
  }));
  let snapshot = store.task_tree_snapshot().unwrap();
  let mut waiters = Vec::new();
  store.with_tree_page_locked_for_test(Some(&root.id), || {
    for _ in 0..3 {
      let (store, snapshot, root_id) = (Arc::clone(&store), snapshot.clone(), root.id.clone());
      waiters.push(std::thread::spawn(move || {
        crate::request_probe::collect(|| {
          store.task_tree_page(&snapshot, Some(&root_id), true, None, 100).unwrap().rows
        })
      }));
    }
    while store.tree_page_locks.waiting(Some(&root.id)) < 3 {
      std::thread::yield_now();
    }
  });
  let (mut computed, mut shared) = (0, 0);
  for waiter in waiters {
    let (_rows, probe) = waiter.join().unwrap();
    assert_eq!(probe.tree_page_memo_hit, Some(false), "{probe:?}");
    match probe.tree_page_shared_hit {
      Some(true) => {
        shared += 1;
        assert!(probe.page_compute.is_none(), "{probe:?}");
      }
      Some(false) => {
        computed += 1;
        assert!(probe.page_compute.is_some(), "{probe:?}");
        assert!(probe.page_run_records_ms.is_some(), "{probe:?}");
        assert!(probe.page_history_ms.is_some(), "{probe:?}");
        assert!(probe.page_verdict_ms.is_some(), "{probe:?}");
        assert!(probe.history_stat_files.is_some_and(|files| files > 0), "{probe:?}");
      }
      other => panic!("a page request records its hit kind: {other:?}"),
    }
  }
  assert_eq!((computed, shared), (1, 2));

  *store.tree_rows_hook.lock().unwrap() = None;
  let (_page, probe) = crate::request_probe::collect(|| {
    store.task_tree_page(&snapshot, Some(&root.id), true, None, 100).unwrap()
  });
  assert_eq!(probe.tree_page_memo_hit, Some(false), "{probe:?}");
  assert_eq!(probe.tree_page_shared_hit, Some(false), "{probe:?}");
  let (_page, probe) = crate::request_probe::collect(|| {
    store.task_tree_page(&snapshot, Some(&root.id), true, None, 100).unwrap()
  });
  assert_eq!(probe.tree_page_memo_hit, Some(true), "{probe:?}");
  assert_eq!(probe.tree_page_shared_hit, Some(false), "{probe:?}");
}

/// An append to a large log must not send a probe back through the whole log, cached or checkpointed, and each answer
/// must equal the walk over the whole history that a store with neither gives.
#[tokio::test]
async fn activity_after_an_append_reads_no_whole_log_and_matches_the_full_walk() {
  let home = tempfile::tempdir().unwrap();
  let warm = make_store(home.path());
  let node = create_node(&warm, "large-activity", None, TaskProfile::Manager).await;
  append(&warm, &node.id, json!({"type": "assistant", "content": "x".repeat(2 << 20)})).await;
  warm.scan_live_facts(&node.id).unwrap().expect("nothing writes during the scan");
  let queue = |run_id: &str| {
    let run_dir = warm.run_dir(&node.id, run_id);
    fs::create_dir_all(&run_dir).unwrap();
    let record = serde_json::to_string(&queued_run(&node.id, run_id)).unwrap();
    fs::write(run_dir.join(crate::run_records::RUN_METADATA_NAME), record).unwrap();
    warm.invalidate_metadata_cache_entry(&node.id);
  };
  queue("run-a");
  // A reader of the chat content caches the events, as a running manager's session holds them.
  warm.load_chat_events_shared_sync(&node.id).unwrap();

  let steps = [
    json!({"type": "user", "content": "grown past the checkpoint"}),
    json!({"type": "run_stop_requested", "run_id": "run-a", "request_id": "stop"}),
    json!({"type": "task_closed", "outcome": "completed"}),
    json!({"type": "task_reopened"}),
  ];
  for (index, step) in steps.into_iter().enumerate() {
    append(&warm, &node.id, step).await;
    if index == 3 {
      queue("run-b");
    }
    let cached = warm.task_tree_activity(&node.id).unwrap();
    let cached_state = warm.task_state_for_tree_index(&node.id).unwrap();

    let checkpointed = make_store(home.path());
    assert_eq!(checkpointed.task_tree_activity(&node.id).unwrap(), cached);
    assert_eq!(checkpointed.history_fact_walk_count(), 0);
    assert_eq!(checkpointed.history_work().file_read_bytes, 0);

    let checkpoint = warm.fact_checkpoint_path(&node.id);
    let saved = fs::read(&checkpoint).unwrap();
    fs::remove_file(&checkpoint).unwrap();
    let walked = make_store(home.path());
    assert_eq!(walked.task_tree_activity(&node.id).unwrap(), cached, "step {index}");
    assert_eq!(walked.task_state_for_tree_index(&node.id).unwrap(), cached_state, "step {index}");
    fs::write(&checkpoint, saved).unwrap();
  }
  assert_eq!(warm.history_fact_walk_count(), 0, "a cached session never walks its log");
}

/// A status read of a session whose whole log is still loading must answer from the checkpoint, not wait for the load.
#[tokio::test]
async fn a_probe_does_not_wait_for_a_whole_log_load() {
  // Far above what either wait takes; a probe that waits for the load fails the test here in place of hanging.
  const WAIT_LIMIT: Duration = Duration::from_secs(10);
  let home = tempfile::tempdir().unwrap();
  let writer = make_store(home.path());
  let node = create_node(&writer, "loading-activity", None, TaskProfile::Manager).await;
  append(&writer, &node.id, json!({"type": "user", "content": "first"})).await;
  writer.scan_live_facts(&node.id).unwrap().expect("nothing writes during the scan");

  let store = Arc::new(make_store(home.path()));
  let (started, load_started) = std::sync::mpsc::channel();
  let (release, released) = std::sync::mpsc::channel::<()>();
  let released = Mutex::new(released);
  *store.event_read_hook.lock().unwrap() = Some(Arc::new(move || {
    started.send(()).unwrap();
    released.lock().unwrap().recv_timeout(WAIT_LIMIT).expect("the probe waited for the load");
  }));
  std::thread::scope(|scope| {
    let loader = scope.spawn(|| store.load_chat_events_shared_sync(&node.id).unwrap().len());
    load_started.recv_timeout(WAIT_LIMIT).unwrap();
    assert_eq!(store.task_tree_activity(&node.id).unwrap().work_state, "idle");
    assert_eq!(store.status_task_state(&node.id).unwrap(), "open");
    release.send(()).unwrap();
    assert!(loader.join().unwrap() > 0);
  });
}

#[tokio::test]
async fn the_parallel_state_walk_gives_the_serial_index_verdicts() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let root = create_node(&store, "walk-root", None, TaskProfile::Manager).await;
  // The walk reads only what is on disk, so the children are copies of one created node's metadata and log: a
  // `create_task` for each of them costs most of this test's time.
  let template = create_node(&store, "walk-child", Some(&root.id), TaskProfile::Worker).await;
  let template_log = fs::read(store.chat_events_path(&template.id)).unwrap();
  let slots = slots();
  for index in 0..parallel_walk::MIN_ITEMS + 6 {
    let mut node = template.clone();
    if index > 0 {
      node.id = format!("walk-child-{index:02}");
      node.name = node.id.clone();
      let log = store.chat_events_path(&node.id);
      fs::create_dir_all(log.parent().unwrap()).unwrap();
      fs::write(store.metadata_path(&node.id), node.to_json_string(&slots, true)).unwrap();
      fs::write(log, &template_log).unwrap();
    }
    if index < 10 {
      append(&store, &node.id, json!({"type": "task_closed", "outcome": "completed"})).await;
    } else if index < 15 {
      // Only the archive records the close. The live log has a later user message.
      fs::write(
        store.chat_events_path(&node.id),
        concat!(
          "{\"id\":\"old-close\",\"type\":\"task_closed\",\"outcome\":\"completed\",",
          "\"timestamp\":\"2025-02-01T00:00:00+00:00\"}\n",
          "{\"id\":\"old-user\",\"type\":\"user\",\"timestamp\":\"2025-02-02T00:00:00+00:00\"}\n",
        ),
      )
      .unwrap();
      store
        .archive_events_before(&node.id, UtcDateTime::parse("2025-02-04T00:00:00Z").unwrap())
        .await
        .unwrap()
        .unwrap();
      append(&store, &node.id, json!({"type": "user", "content": "after the rotation"})).await;
    }
  }

  let serial = make_store(home.path());
  let index = make_store(home.path()).tree_index().unwrap();
  assert_eq!(index.metas.len(), parallel_walk::MIN_ITEMS + 7);
  let mut memo = HashMap::new();
  let mut lines = HashMap::new();
  for meta in index.metas.values() {
    let state = serial.task_state_for_tree_index(&meta.id).unwrap();
    let archived =
      archived_with(&index, &meta.id, &mut memo, &mut |node| serial.task_state_fast(node)).unwrap();
    lines.insert(meta.id.clone(), structural_line(meta, &state, archived));
  }
  assert_eq!(index.archive_by_id, memo);
  assert_eq!(index.structural_lines, lines);
  assert_eq!(index.revision, revision_of(&lines));
  let mut expected_derived: Vec<String> = index
    .metas
    .values()
    .filter(|meta| meta.status != SessionStatus::Archived && index.archive_by_id[&meta.id])
    .map(|meta| meta.id.clone())
    .collect();
  expected_derived.sort();
  assert_eq!(*index.derived_archived_ids, expected_derived);
}

#[tokio::test]
async fn a_stop_request_interrupts_the_parallel_state_walk() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  for index in 0..parallel_walk::MIN_ITEMS + 8 {
    create_node(&store, &format!("stop-node-{index:03}"), None, TaskProfile::Manager).await;
  }

  let stats = Arc::new(AtomicUsize::new(0));
  *store.identity_hook.lock().unwrap() = Some(Arc::new({
    let stats = Arc::clone(&stats);
    move |_, stage| {
      if stage == IdentityStage::AfterStat {
        stats.fetch_add(1, Ordering::Relaxed);
      }
    }
  }));
  let built = build_tree_index_until(&store, &mut || stats.load(Ordering::Relaxed) >= 5).unwrap();
  assert!(built.is_none());
  assert!(stats.load(Ordering::Relaxed) < parallel_walk::MIN_ITEMS);
}

/// A create stages its node and warms the parent's state before the control lock. A close that lands in between refuses
/// the create, which publishes no node.
#[tokio::test]
async fn a_parent_closed_after_the_create_was_prepared_gets_no_child() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let parent = create_node(&store, "parent", None, TaskProfile::Manager).await;
  let request = CreateTask {
    request_id: "child".to_string(),
    task_parent_id: Some(parent.id.clone()),
    profile: TaskProfile::Manager,
    task: None,
    name: Some("Child".to_string()),
    backend: Some("fable".to_string()),
    group: None,
    session_id: Some("child".to_string()),
  };
  let prepared = store.prepare_task_create(&request, &TaskCaller::Operator).unwrap();
  let guard = store.control_lock().await;
  store
    .append_chat_event_locked(
      &guard,
      &parent.id,
      json!({"type": "task_closed", "outcome": "completed"}),
    )
    .unwrap();

  let refused = store
    .create_prepared_task_locked(&guard, request, TaskCaller::Operator, Map::new(), prepared)
    .await
    .unwrap_err();

  assert!(matches!(refused, StoreError::Conflict(_)), "{refused}");
  assert!(store.read_metadata_fresh("child").unwrap().is_none());
}

/// A failed fsync clears the facts cache from any thread, so the clear can fall between the two reads of one run-facts
/// read, which then reads the facts again.
#[tokio::test]
async fn a_run_facts_read_survives_a_facts_cache_clear_between_its_two_reads() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let node = create_node(&store, "cleared", None, TaskProfile::Manager).await;
  *store.facts_reread_hook.lock().unwrap() =
    Some(|store| store.node_facts_cache.lock().unwrap().clear());
  store.run_facts(&node.id).unwrap();
  assert!(store.facts_reread_hook.lock().unwrap().is_none(), "the clear ran");
}

/// A delivery waits for its fsync with the successor's metadata lock free: a control holder that writes the session's
/// metadata does not wait for the disk.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delivery_to_a_successor_frees_the_metadata_lock_before_its_fsync() {
  let home = tempfile::tempdir().unwrap();
  let store = Arc::new(make_store(home.path()));
  let node = create_node(&store, "delivery-lock", None, TaskProfile::Manager).await;
  let hold = crate::write_faults::hold_append_syncs(&store, &store.chat_events_path(&node.id));
  let delivery = tokio::spawn({
    let (store, id) = (Arc::clone(&store), node.id.clone());
    async move { store.deliver_to_successor(&id, serde_json::json!({"type": "system"})).await }
  });
  while !hold.reached() {
    tokio::task::yield_now().await;
  }

  let deadline = Duration::from_secs(20);
  tokio::time::timeout(deadline, store.lock_for(&node.id)).await.expect("the lock is free");
  assert!(!delivery.is_finished(), "the delivery waits for its fsync");
  drop(hold);
  assert_eq!(delivery.await.unwrap().unwrap(), Some(node.id));
}

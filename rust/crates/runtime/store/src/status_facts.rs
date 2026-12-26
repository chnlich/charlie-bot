//! Exact task facts for status reads, backed by recovery's seal or a persisted checkpoint. A cold archived session
//! without either gets one fact scan on its first status read; later reads use the checkpoint.
//!
//! A read folds the history that its identity names, and no append made after it. The identity, `archive_offset` and
//! the archive marks are captured under the session lock that every append holds, so a warm read folds the cached list
//! it captured under that lock, and a cold read reads the log's first `size` bytes. An append during the read therefore
//! leaves the read's facts as they were. The read fails only when the log was replaced or shortened, its archive
//! changed, or its archive does not hold `archive_offset` events. Each failure is a [`StoreError::HistoryRead`]. The
//! read does not retry.

use std::sync::Arc;

use crate::event_types::{FileIdentity, SharedChatEvent};
use crate::events::LiveHistory;
use crate::log_prefix::ArchiveMark;
use crate::task_tree_state::{LatestClose, NodeFacts, NodeFactsKey};
use crate::waiting_clicks::ClickRecord;
use crate::{Store, StoreError, StoreResult};

/// The state one status read captured under the session lock.
struct StatusCapture {
  history: LiveHistory,
  identity: Option<FileIdentity>,
  archived: usize,
  archive_marks: Option<Vec<ArchiveMark>>,
}

impl Store {
  /// The full-fold task state without reading archive files during a status request.
  pub fn status_task_state(&self, session_id: &str) -> StoreResult<String> {
    Ok(self.status_facts(session_id)?.task()?.task_state.clone())
  }

  /// [`Self::status_task_state`] for an async caller. The read runs on the blocking pool, so a scan of a cold history
  /// stalls no async worker.
  pub async fn status_task_state_off_worker(
    self: &Arc<Self>,
    session_id: &str,
  ) -> StoreResult<String> {
    let store = Arc::clone(self);
    let session_id = session_id.to_owned();
    tokio::task::spawn_blocking(move || store.status_task_state(&session_id))
      .await
      .map_err(|error| StoreError::new(format!("the task state read did not finish: {error}")))?
  }

  /// The newest close fact's time and actor, from the same facts as [`Self::status_task_state`].
  pub fn status_latest_close(&self, session_id: &str) -> StoreResult<LatestClose> {
    Ok(self.status_facts(session_id)?.task()?.latest_close())
  }

  /// The click records of the waiting items without folding archived history during a status request.
  pub fn status_clicked(&self, session_id: &str) -> StoreResult<Vec<ClickRecord>> {
    Ok(self.status_facts(session_id)?.task()?.clicked.clone())
  }

  /// The events that may record a model switch, oldest first ([`crate::model_switch_events`]), over the whole history.
  pub fn status_model_switches(&self, session_id: &str) -> StoreResult<Vec<SharedChatEvent>> {
    Ok(self.status_facts(session_id)?.task()?.model_switches.clone())
  }

  /// The live log's identity and `archive_offset`, captured as a status read captures them.
  pub(crate) fn history_stamp(
    &self,
    session_id: &str,
  ) -> StoreResult<(Option<FileIdentity>, usize)> {
    let capture = self.status_capture(session_id)?;
    Ok((capture.identity, capture.archived))
  }

  /// The exact fact fold from the current memo or checkpoint, scanning an unsealed archive once to create that
  /// checkpoint.
  fn status_facts(&self, session_id: &str) -> StoreResult<Arc<NodeFacts>> {
    let StatusCapture { history, identity, archived, archive_marks } =
      self.status_capture(session_id)?;
    if archive_marks.as_ref().is_some_and(Vec::is_empty) {
      return Err(StoreError::HistoryRead(format!(
        "{session_id}: archive_offset has no archive files"
      )));
    }

    let cached = self
      .node_facts_cache
      .lock()
      .expect("node facts cache mutex is not poisoned")
      .get(session_id)
      .cloned();
    let facts = if let Some(entry) = cached
      && entry.archived == archived
      && match (&history, entry.key) {
        (
          LiveHistory::Cached { generation, events, identity: list_identity, .. },
          NodeFactsKey::Cached { generation: cached_generation, covered },
        ) => {
          *generation == cached_generation
            && events.len() == covered
            && entry.covered == covered
            && Arc::ptr_eq(list_identity, &entry.list_identity)
        }
        (_, NodeFactsKey::File(cached_identity)) => identity == Some(cached_identity),
        _ => false,
      } {
      entry.facts
    } else {
      self.fold_status_history(session_id, &history, identity, archived)?
    };
    #[cfg(test)]
    pause_status_read(self);
    self.ensure_status_history_unchanged(
      session_id,
      identity,
      archived,
      archive_marks.as_deref(),
    )?;
    Ok(facts)
  }

  /// What a status read answers, captured in one critical section under the session lock that every append holds: the
  /// live history, the log identity, `archive_offset` and the archive marks. The identity's size is the size of the log
  /// that holds exactly the events of that history.
  fn status_capture(&self, session_id: &str) -> StoreResult<StatusCapture> {
    // A load in progress holds the lock and has published the identity this capture would read after waiting.
    let cache_entry = self.events_cache_entry(session_id);
    let cache = self.loading_marks.lock_unless_loading(session_id, &cache_entry);
    let identity = match &cache {
      Err(loading) => Some(*loading),
      Ok(_) => FileIdentity::read(&self.chat_events_path(session_id))?,
    };
    let archived = self.read_archive_offset(session_id)?;
    let archive_marks = (archived > 0).then(|| self.archive_marks(session_id)).transpose()?;
    let history = match &cache {
      Ok(cache) => LiveHistory::under_cache_lock(cache, identity),
      Err(_) => LiveHistory::Cold(identity),
    };
    Ok(StatusCapture { history, identity, archived, archive_marks })
  }

  /// The facts of a history that the memo does not answer, folded from the history the read captured.
  fn fold_status_history(
    &self,
    session_id: &str,
    history: &LiveHistory,
    identity: Option<FileIdentity>,
    archived: usize,
  ) -> StoreResult<Arc<NodeFacts>> {
    match (history, identity) {
      (LiveHistory::Cached { generation, identity: list_identity, events, .. }, _)
        if archived == 0 =>
      {
        let facts = self.node_facts_of(
          session_id,
          *generation,
          Arc::clone(list_identity),
          events,
          &mut || false,
        )?;
        Ok(facts.expect("the no-stop fold completes"))
      }
      (_, None) if archived == 0 => self.node_facts(session_id),
      (_, None) => Err(StoreError::HistoryRead(format!(
        "{session_id}: history changed during the status fact read: its live log is missing"
      ))),
      (_, Some(identity)) => self.log_status_facts(session_id, identity, archived),
    }
  }

  /// The facts of the live log's first `identity.size()` bytes: a checkpoint's facts and the bytes past its offset, or
  /// else one scan of those bytes that writes the checkpoint for them.
  fn log_status_facts(
    &self,
    session_id: &str,
    identity: FileIdentity,
    archived: usize,
  ) -> StoreResult<Arc<NodeFacts>> {
    if let Some(facts) =
      self.checkpoint_facts_until(session_id, identity, archived, &mut || false)?
    {
      return Ok(facts);
    }
    let Some(scanned) = self.scan_live_facts_through(session_id, identity)? else {
      return Err(StoreError::HistoryRead(format!(
        "{session_id}: history changed during the status fact read"
      )));
    };
    // With an archive, a read without the checkpoint would parse the archive again, so the read fails rather than
    // answer. A live-only log folds in one scan, so its unwritten checkpoint costs the next read that scan.
    if archived > 0 && !scanned.checkpoint_persisted() {
      return Err(StoreError::new(format!(
        "{session_id}: could not persist fact checkpoint at {}",
        self.fact_checkpoint_path(session_id).display()
      )));
    }
    let (_, scanned_archived) = scanned.snapshot_key();
    if scanned_archived != archived {
      return Err(StoreError::HistoryRead(format!(
        "{session_id}: history changed during the status fact read"
      )));
    }
    Ok(scanned.facts())
  }

  /// Fail the read when the history it folded changed in a way an append cannot make: the log was replaced or
  /// shortened, or the archive changed. An append only extends the log, so the read's facts stay exact for the history
  /// it captured.
  fn ensure_status_history_unchanged(
    &self,
    session_id: &str,
    identity: Option<FileIdentity>,
    archived: usize,
    archive_marks: Option<&[ArchiveMark]>,
  ) -> StoreResult<()> {
    let current_identity = FileIdentity::read(&self.chat_events_path(session_id))?;
    let current_archived = self.read_archive_offset(session_id)?;
    let archives_changed = match archive_marks {
      Some(expected) => self.archive_marks(session_id)?.as_slice() != expected,
      None => false,
    };
    if !FileIdentity::keeps_prefix_of(current_identity, identity)
      || current_archived != archived
      || archives_changed
    {
      return Err(StoreError::HistoryRead(format!(
        "{session_id}: history changed during the status fact read"
      )));
    }
    Ok(())
  }

  /// The covered live-event count of a complete fact memo for the history that `history` names. The caller holds the
  /// session's event cache lock and passes the history that lock holds, so this does not take that lock again.
  pub(crate) fn status_fact_coverage(
    &self,
    session_id: &str,
    history: &LiveHistory,
    identity: Option<FileIdentity>,
    archived: usize,
  ) -> Option<usize> {
    let identity = identity?;
    let facts = self.node_facts_cache.lock().expect("node facts cache mutex is not poisoned");
    let entry = facts.get(session_id)?;
    if entry.archived != archived {
      return None;
    }
    let complete = match (history, entry.key) {
      (LiveHistory::Cold(Some(cached)), NodeFactsKey::File(key)) => {
        *cached == identity && key == identity
      }
      (
        LiveHistory::Cached { generation, identity: list_identity, events, .. },
        NodeFactsKey::Cached { generation: cached_generation, covered },
      ) => {
        *generation == cached_generation
          && events.len() == covered
          && entry.covered == covered
          && Arc::ptr_eq(list_identity, &entry.list_identity)
      }
      _ => false,
    };
    complete.then_some(entry.covered)
  }

  /// Re-key a complete fact memo when archival only moves its covered live prefix into the archive.
  pub(crate) fn rebase_status_facts_after_archive(
    &self,
    session_id: &str,
    previous_identity: Option<FileIdentity>,
    previous_archived: usize,
    previous_live_events: usize,
    archived_events: usize,
    identity: Option<FileIdentity>,
  ) {
    let (Some(previous_identity), Some(identity)) = (previous_identity, identity) else { return };
    let Some(remaining_live_events) = previous_live_events.checked_sub(archived_events) else {
      return;
    };
    let mut facts = self.node_facts_cache.lock().expect("node facts cache mutex is not poisoned");
    let Some(entry) = facts.get_mut(session_id) else { return };
    let key_matches = match entry.key {
      NodeFactsKey::File(cached) => cached == previous_identity,
      NodeFactsKey::Cached { covered, .. } => covered == previous_live_events,
    };
    if entry.archived != previous_archived || entry.covered != previous_live_events || !key_matches
    {
      return;
    }
    entry.key = NodeFactsKey::File(identity);
    entry.archived = previous_archived + archived_events;
    entry.covered = remaining_live_events;
    entry.list_identity = Arc::new(());
  }
}

// The action a test installed for the next status read on its thread. It runs once, between that read's fold and its
// unchanged-check, and receives the store the read runs on.
#[cfg(test)]
type StatusReadPause = Box<dyn FnOnce(&Store)>;

#[cfg(test)]
thread_local! {
  static STATUS_READ_PAUSE: std::cell::RefCell<Option<StatusReadPause>> = const { std::cell::RefCell::new(None) };
}

/// Runs the action a test installed for this status read, if one is installed.
#[cfg(test)]
fn pause_status_read(store: &Store) {
  if let Some(action) = STATUS_READ_PAUSE.with(|slot| slot.borrow_mut().take()) {
    action(store);
  }
}

#[cfg(test)]
mod tests {
  use std::future::Future;
  use std::sync::Arc;
  use std::task::{Context, Poll, Waker};
  use std::time::Duration;

  use charliebot_core::fsutil;
  use serde_json::{Value, json};

  use super::STATUS_READ_PAUSE;
  use crate::event_types::FileIdentity;
  use crate::fact_checkpoint::FactCheckpoint;
  use crate::fact_scan::checkpoint_line;
  use crate::metadata::{SessionMetadata, TaskProfile, UtcDateTime};
  use crate::task_tree::tests::{append, create_node, make_store};
  use crate::{Store, StoreError};

  /// Installs `action` to run between the next status read's fold and its unchanged-check, on this thread.
  fn pause_next_status_read(action: impl FnOnce(&Store) + 'static) {
    STATUS_READ_PAUSE.with(|slot| *slot.borrow_mut() = Some(Box::new(action)));
  }

  /// Appends one event through the store's append path. The append has no await point that pends, so one poll finishes
  /// it.
  fn append_now(store: &Store, session_id: &str, event: Value) {
    let mut appending = std::pin::pin!(store.append_chat_event(session_id, event));
    let Poll::Ready(result) = appending.as_mut().poll(&mut Context::from_waker(Waker::noop()))
    else {
      panic!("a chat append finishes on its first poll");
    };
    result.unwrap();
  }

  /// One status read with an append between its fold and its unchanged-check. The read answers `before`, the next read
  /// and the full fold answer `after`.
  fn read_across_an_append(
    store: &Store,
    session_id: &str,
    event: Value,
    before: &str,
    after: &str,
  ) {
    let appended_to = session_id.to_string();
    pause_next_status_read(move |current| append_now(current, &appended_to, event));
    assert_eq!(
      store.status_task_state(session_id).unwrap(),
      before,
      "the read answers the history it captured"
    );
    assert_eq!(
      store.status_task_state(session_id).unwrap(),
      after,
      "the next read includes the append"
    );
    assert_eq!(store.task_state(session_id).unwrap(), after);
  }

  #[tokio::test]
  async fn status_facts_match_the_full_fold_across_lifecycle_transitions_and_archive_rotation() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let node = create_node(&store, "status-facts-equivalence", None, TaskProfile::Manager).await;
    let created_id =
      store.load_chat_events_sync(&node.id).unwrap()[0]["id"].as_str().unwrap().to_string();
    let steps = [
      (
        json!({"id": "closed-cancelled", "type": "task_closed", "outcome": "cancelled"}),
        "cancelled",
      ),
      (json!({"id": "reopened", "type": "task_reopened"}), "open"),
      // The full fold skips this repeated id; the status read must keep that exact behavior.
      (json!({"id": created_id, "type": "task_closed", "outcome": "failed"}), "open"),
      (json!({"id": "closed-default", "type": "task_closed", "outcome": ""}), "completed"),
      (json!({"id": "clone-start", "type": "clone_start"}), "open"),
      (
        json!({"id": "imported", "type": "task_imported", "pending_inputs": [{"input_id": "input-a"}]}),
        "open",
      ),
      (json!({"id": "closed-failed", "type": "task_closed", "outcome": "failed"}), "failed"),
    ];
    for (event, expected) in steps {
      append(&store, &node.id, event).await;
      assert_eq!(store.status_task_state(&node.id).unwrap(), expected);
      assert_eq!(store.status_task_state(&node.id).unwrap(), store.task_state(&node.id).unwrap());
    }

    append(
      &store,
      &node.id,
      json!({
        "type": "user",
        "content": "[Status · Waiting on you]\n1. ▸ Waiting on you · session status-facts-equivalence · item 0123456789abcdef · since 2026-11-06T16:50:57Z\n   ↳ Done"
      }),
    )
    .await;
    append(&store, &node.id, json!({"id": "newest-state", "type": "task_reopened"})).await;
    assert_eq!(store.status_clicked(&node.id).unwrap(), store.facts_of(&node.id).unwrap().clicked);
    assert_eq!(store.status_task_state(&node.id).unwrap(), store.task_state(&node.id).unwrap());

    let far_future = UtcDateTime::parse("2100-01-01T00:00:00Z").unwrap();
    let archive = store.archive_events_before(&node.id, far_future).await.unwrap().unwrap();
    assert!(std::fs::read_to_string(archive).unwrap().contains("newest-state"));

    assert_eq!(store.status_task_state(&node.id).unwrap(), "open");
    assert_eq!(store.status_task_state(&node.id).unwrap(), store.task_state(&node.id).unwrap());
    assert_eq!(store.status_clicked(&node.id).unwrap(), store.facts_of(&node.id).unwrap().clicked);
  }

  /// Writes an unsealed archived session: three archived events, the last one closing the task, and one live event. Its
  /// `archive_offset` covers the archived events, and no checkpoint or seal exists yet.
  fn write_unsealed_archive_fixture(store: &Store, session_id: &str) {
    let session_dir = store.session_dir(session_id);
    let data_dir = session_dir.join("data");
    let archive_dir = data_dir.join("archives");
    std::fs::create_dir_all(&archive_dir).unwrap();
    let mut metadata = SessionMetadata::new(session_id, "archived fixture", TaskProfile::Manager);
    metadata.archive_offset = 3;
    std::fs::write(store.metadata_path(session_id), metadata.to_json_string(&[], true)).unwrap();
    std::fs::write(
      archive_dir.join("chat_events.2026-W49.jsonl"),
      concat!(
        "{\"id\": \"created\", \"type\": \"task_created\", \"actor\": \"user\"}\n",
        "{\"id\": \"ask\", \"type\": \"user\", \"content\": \"do the work\"}\n",
        "{\"id\": \"close-1\", \"type\": \"task_closed\", \"request_id\": \"close-1\", ",
        "\"outcome\": \"completed\"}\n",
      ),
    )
    .unwrap();
    std::fs::write(
      store.chat_events_path(session_id),
      "{\"id\": \"live-chat\", \"type\": \"assistant\", \"content\": \"recent\"}\n",
    )
    .unwrap();
  }

  #[tokio::test]
  async fn status_facts_checkpoint_an_unsealed_archive_once() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let session_id = "status-facts-unsealed-archive";
    write_unsealed_archive_fixture(&store, session_id);
    let checkpoint_path = store.fact_checkpoint_path(session_id);
    assert!(!checkpoint_path.exists(), "the fixture has no pre-existing checkpoint");

    assert_eq!(store.status_task_state(session_id).unwrap(), "completed");
    assert!(checkpoint_path.exists(), "the first read persists a checkpoint");
    let archive_reads = store.event_read_caches.lock().unwrap().archive_file_reads;
    assert_eq!(archive_reads, 1, "the first read scans the archive once");

    assert_eq!(store.status_task_state(session_id).unwrap(), "completed");
    assert_eq!(
      store.event_read_caches.lock().unwrap().archive_file_reads,
      archive_reads,
      "the second read does not parse archive bytes"
    );

    drop(store);
    let reopened = make_store(home.path());
    let archive_reads = reopened.event_read_caches.lock().unwrap().archive_file_reads;
    assert_eq!(reopened.status_task_state(session_id).unwrap(), "completed");
    assert_eq!(
      reopened.event_read_caches.lock().unwrap().archive_file_reads,
      archive_reads,
      "a reopened store answers from the persisted checkpoint without parsing archive bytes"
    );
  }

  #[tokio::test]
  async fn status_facts_and_the_full_fold_fail_on_the_same_malformed_import() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let node =
      create_node(&store, "status-facts-malformed-import", None, TaskProfile::Manager).await;
    append(
      &store,
      &node.id,
      json!({"id": "bad-import", "type": "task_imported", "pending_inputs": "bad"}),
    )
    .await;

    let status_error = store.status_task_state(&node.id).unwrap_err().to_string();
    let full_error = store.task_state(&node.id).unwrap_err().to_string();

    assert_eq!(status_error, full_error);
  }

  /// A status read answers the history it captured. An append that lands between its fold and its unchanged-check is
  /// left out of that answer, and the next read includes it. The warm read, the scanned cold read and the checkpointed
  /// cold read each hold this, and a checkpoint written during a read covers only the bytes that read folded.
  #[tokio::test]
  async fn an_append_during_a_status_read_is_left_out_of_its_facts() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let node = create_node(&store, "status-read-append", None, TaskProfile::Manager).await;
    let session_id = node.id.clone();

    // Warm: the cached list is the history the read folds.
    store.load_chat_events_shared_sync(&session_id).unwrap();
    read_across_an_append(
      &store,
      &session_id,
      json!({"id": "closed-warm", "type": "task_closed", "outcome": "cancelled"}),
      "open",
      "cancelled",
    );

    // Cold and unscanned: the read scans the log prefix, and the checkpoint it writes covers only that prefix.
    drop(store);
    let store = make_store(home.path());
    let checkpoint_path = store.fact_checkpoint_path(&session_id);
    assert!(!checkpoint_path.exists(), "the cold read starts with no checkpoint");
    let prefix = std::fs::metadata(store.chat_events_path(&session_id)).unwrap().len();
    read_across_an_append(
      &store,
      &session_id,
      json!({"id": "reopened", "type": "task_reopened"}),
      "cancelled",
      "open",
    );
    let bytes = Arc::new(
      fsutil::read_or_map_file(&checkpoint_path).unwrap().expect("the scan writes a checkpoint"),
    );
    let checkpoint = FactCheckpoint::parse(&bytes, checkpoint_line).expect("the checkpoint parses");
    assert_eq!(
      checkpoint.checkpoint.log.offset, prefix,
      "the checkpoint covers the bytes the read folded, not the append"
    );

    // Cold and checkpointed: the checkpoint covers the bytes before the last append, and the read folds the tail.
    drop(store);
    let store = make_store(home.path());
    read_across_an_append(
      &store,
      &session_id,
      json!({"id": "closed-cold", "type": "task_closed", "outcome": "failed"}),
      "open",
      "failed",
    );
  }

  /// A status read that queued for the session lock before a load published its mark answers from the mark, while the
  /// load still holds the lock.
  #[tokio::test]
  async fn a_queued_status_read_does_not_wait_for_a_load_that_publishes_after_it() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let node = create_node(&store, "status-read-queued", None, TaskProfile::Manager).await;
    let identity = FileIdentity::read(&store.chat_events_path(&node.id)).unwrap();
    let entry = store.events_cache_entry(&node.id);

    std::thread::scope(|scope| {
      let held = entry.lock().unwrap();
      let (answer, answered) = std::sync::mpsc::channel();
      let (reading, id) = (&store, &node.id);
      scope.spawn(move || answer.send(reading.status_task_state(id).unwrap()).unwrap());
      // The read finds no mark and waits for the lock.
      assert!(answered.recv_timeout(Duration::from_millis(50)).is_err());
      let mark = store.loading_marks.publish(&node.id, identity);
      let state = answered.recv_timeout(Duration::from_secs(10));
      drop(mark);
      drop(held);
      assert_eq!(state.unwrap(), "open");
    });
  }

  /// A status read that waits for the session lock on a runtime worker hands the worker's other tasks on.
  #[test]
  fn a_queued_status_read_leaves_the_runtime_worker_free() {
    let runtime =
      tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
    let home = tempfile::tempdir().unwrap();
    let store = Arc::new(make_store(home.path()));
    let node =
      runtime.block_on(create_node(&store, "status-read-worker", None, TaskProfile::Manager));
    let entry = store.events_cache_entry(&node.id);
    let held = entry.lock().unwrap();

    let (started, reading) = std::sync::mpsc::channel();
    let reader = Arc::clone(&store);
    let read = runtime.spawn(async move {
      started.send(()).unwrap();
      reader.status_task_state(&node.id).unwrap()
    });
    reading.recv().unwrap();
    let (ran, other) = std::sync::mpsc::channel();
    runtime.spawn(async move { ran.send(()).unwrap() });
    let other = other.recv_timeout(Duration::from_secs(10));
    drop(held);
    assert!(other.is_ok(), "the waiting read held the only runtime worker");
    assert_eq!(runtime.block_on(read).unwrap(), "open");
  }

  /// An archived session holds the same rule. Its warm read folds the archive and the live prefix it captured, and the
  /// checkpoint that read writes covers only that prefix. A later checkpointed read crosses an append and skips the archive.
  #[tokio::test]
  async fn an_append_during_an_archived_status_read_is_left_out_of_its_facts() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let session_id = "status-read-archived-append";
    write_unsealed_archive_fixture(&store, session_id);

    store.load_chat_events_shared_sync(session_id).unwrap();
    read_across_an_append(
      &store,
      session_id,
      json!({"id": "reopened", "type": "task_reopened"}),
      "completed",
      "open",
    );

    drop(store);
    let store = make_store(home.path());
    let archive_reads = store.event_read_caches.lock().unwrap().archive_file_reads;
    read_across_an_append(
      &store,
      session_id,
      json!({"id": "closed-cold", "type": "task_closed", "outcome": "failed"}),
      "open",
      "failed",
    );
    assert_eq!(
      store.event_read_caches.lock().unwrap().archive_file_reads,
      archive_reads,
      "the checkpointed read crosses the append without parsing the archive"
    );
  }

  /// A status read whose live log is truncated or replaced during the read still fails with the history-changed error.
  #[tokio::test]
  async fn a_status_read_fails_when_its_log_is_truncated_or_replaced_during_the_read() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let node = create_node(&store, "status-read-replaced", None, TaskProfile::Manager).await;
    append(
      &store,
      &node.id,
      json!({"id": "closed", "type": "task_closed", "outcome": "cancelled"}),
    )
    .await;
    let session_id = node.id.clone();
    let log = store.chat_events_path(&session_id);

    // Warm: the log shrinks under the read's identity.
    store.load_chat_events_shared_sync(&session_id).unwrap();
    let truncated = log.clone();
    pause_next_status_read(move |_| {
      let bytes = std::fs::read(&truncated).unwrap();
      std::fs::write(&truncated, &bytes[..bytes.len() / 2]).unwrap();
    });
    let error = store.status_task_state(&session_id).unwrap_err();
    assert!(matches!(error, StoreError::HistoryRead(_)), "{error}");

    // Cold and scanned: a replacement has a new inode, so it fails the read even when it is longer.
    drop(store);
    let store = make_store(home.path());
    let replaced = log.clone();
    pause_next_status_read(move |_| {
      let mut replacement = std::fs::read(&replaced).unwrap();
      replacement.extend_from_slice(b"{\"id\": \"appended\", \"type\": \"task_reopened\"}\n");
      let staged = replaced.with_extension("replacement");
      std::fs::write(&staged, replacement).unwrap();
      std::fs::rename(&staged, &replaced).unwrap();
    });
    let error = store.status_task_state(&session_id).unwrap_err();
    assert!(matches!(error, StoreError::HistoryRead(_)), "{error}");
  }

  /// An `archive_offset` that names more events than the archive holds is a history-read error. The read does not fold
  /// the live log alone and answer as if the archive were complete.
  #[tokio::test]
  async fn an_archive_offset_outside_the_archive_is_a_history_read_error() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let session_id = "status-read-archive-coverage";
    write_unsealed_archive_fixture(&store, session_id);
    let mut metadata = SessionMetadata::new(session_id, "archived fixture", TaskProfile::Manager);
    metadata.archive_offset = 5;
    std::fs::write(store.metadata_path(session_id), metadata.to_json_string(&[], true)).unwrap();

    let error = store.status_task_state(session_id).unwrap_err();
    assert!(matches!(error, StoreError::HistoryRead(_)), "{error}");
  }

  /// A recycle that moves the session's history between a status read's fold and its unchanged-check fails that read
  /// as a history-read error. The read does not retry: the next read answers the recycled history.
  #[tokio::test]
  async fn a_recycle_during_a_status_read_fails_that_read_without_a_retry() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let session_id = "status-read-recycled";
    write_unsealed_archive_fixture(&store, session_id);
    // The live events are dated in the fixture archive's ISO week, so the recycle appends to that archive file.
    std::fs::write(
      store.chat_events_path(session_id),
      concat!(
        "{\"id\": \"live-old\", \"type\": \"assistant\", \"timestamp\": \"2026-12-01T00:00:00+00:00\"}\n",
        "{\"id\": \"live-new\", \"type\": \"assistant\", \"timestamp\": \"2026-12-07T00:00:00+00:00\"}\n",
      ),
    )
    .unwrap();
    let cutoff = UtcDateTime::parse("2026-12-04T00:00:00Z").unwrap();
    let recycled = session_id.to_string();
    pause_next_status_read(move |current| {
      let mut recycling = std::pin::pin!(current.archive_events_before(&recycled, cutoff));
      let Poll::Ready(result) = recycling.as_mut().poll(&mut Context::from_waker(Waker::noop()))
      else {
        panic!("a recycle finishes on its first poll");
      };
      assert!(result.unwrap().is_some(), "the recycle archives the old live event");
    });

    let error = store.status_task_state(session_id).unwrap_err();
    assert!(matches!(error, StoreError::HistoryRead(_)), "{error}");
    assert_eq!(store.status_task_state(session_id).unwrap(), store.task_state(session_id).unwrap());
  }
}

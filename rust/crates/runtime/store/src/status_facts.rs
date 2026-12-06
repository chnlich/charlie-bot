//! Exact task facts for status reads, backed by recovery's seal or a persisted checkpoint. A cold archived session
//! without either gets one fact scan on its first status read; later reads use the checkpoint.

use std::sync::Arc;

use crate::event_types::FileIdentity;
use crate::events::LiveHistory;
use crate::fact_checkpoint::ArchiveMark;
use crate::task_tree_state::{NodeFacts, NodeFactsKey};
use crate::{Store, StoreError, StoreResult};

impl Store {
  /// The full-fold task state without reading archive files during a status request.
  pub fn status_task_state(&self, session_id: &str) -> StoreResult<String> {
    Ok(self.status_facts(session_id)?.task()?.task_state.clone())
  }

  /// The clicked waiting-item ids without folding archived history during a status request.
  pub fn status_clicked(&self, session_id: &str) -> StoreResult<Vec<String>> {
    Ok(self.status_facts(session_id)?.task()?.clicked.clone())
  }

  /// The exact fact fold from the current memo or checkpoint, scanning an unsealed archive once to create that
  /// checkpoint.
  fn status_facts(&self, session_id: &str) -> StoreResult<Arc<NodeFacts>> {
    let archived = self.read_archive_offset(session_id)?;
    let archive_marks = (archived > 0).then(|| self.archive_marks(session_id)).transpose()?;
    if archive_marks.as_ref().is_some_and(Vec::is_empty) {
      return Err(StoreError::new(format!("{session_id}: archive_offset has no archive files")));
    }
    let history = self.live_history(session_id)?;
    let identity = match &history {
      LiveHistory::Cached { .. } => FileIdentity::read(&self.chat_events_path(session_id))?,
      LiveHistory::Cold(identity) => *identity,
    };

    let cached = self.node_facts_cache.lock().expect("node facts cache mutex is not poisoned").get(session_id).cloned();
    if let Some(entry) = cached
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
      }
    {
      self.ensure_status_history_unchanged(session_id, identity, archived, archive_marks.as_deref())?;
      return Ok(entry.facts);
    }

    if archived == 0 {
      let facts = self.node_facts(session_id)?;
      self.ensure_status_history_unchanged(session_id, identity, archived, None)?;
      return Ok(facts);
    }

    if let Some(identity) = identity
      && let Some(facts) = self.checkpoint_facts_until(session_id, identity, archived, &mut || false)?
    {
      self.ensure_status_history_unchanged(session_id, Some(identity), archived, archive_marks.as_deref())?;
      return Ok(facts);
    }

    let Some(scanned) = self.scan_live_facts(session_id)? else {
      return Err(StoreError::new(format!(
        "{session_id}: history changed during the status fact read or its archive does not cover archive_offset"
      )));
    };
    if !scanned.checkpoint_persisted() {
      return Err(StoreError::new(format!(
        "{session_id}: could not persist fact checkpoint at {}",
        self.fact_checkpoint_path(session_id).display()
      )));
    }
    let (scanned_identity, scanned_archived) = scanned.snapshot_key();
    if identity != Some(scanned_identity) || scanned_archived != archived {
      return Err(StoreError::new(format!("{session_id}: history changed during the status fact read")));
    }
    self.ensure_status_history_unchanged(
      session_id,
      Some(scanned_identity),
      scanned_archived,
      archive_marks.as_deref(),
    )?;
    Ok(scanned.facts())
  }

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
    if current_identity != identity || current_archived != archived || archives_changed {
      return Err(StoreError::new(format!("{session_id}: history changed during the status fact read")));
    }
    Ok(())
  }

  pub(crate) fn status_fact_coverage(
    &self,
    session_id: &str,
    identity: Option<FileIdentity>,
    archived: usize,
  ) -> StoreResult<Option<usize>> {
    let Some(identity) = identity else { return Ok(None) };
    let history = self.live_history(session_id)?;
    let facts = self.node_facts_cache.lock().expect("node facts cache mutex is not poisoned");
    let Some(entry) = facts.get(session_id) else { return Ok(None) };
    if entry.archived != archived {
      return Ok(None);
    }
    let complete = match (&history, entry.key) {
      (LiveHistory::Cold(Some(cached)), NodeFactsKey::File(key)) => *cached == identity && key == identity,
      (
        LiveHistory::Cached { generation, identity: list_identity, events },
        NodeFactsKey::Cached { generation: cached_generation, covered },
      ) => {
        *generation == cached_generation
          && events.len() == covered
          && entry.covered == covered
          && Arc::ptr_eq(list_identity, &entry.list_identity)
      }
      _ => false,
    };
    Ok(complete.then_some(entry.covered))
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
    let Some(remaining_live_events) = previous_live_events.checked_sub(archived_events) else { return };
    let mut facts = self.node_facts_cache.lock().expect("node facts cache mutex is not poisoned");
    let Some(entry) = facts.get_mut(session_id) else { return };
    let key_matches = match entry.key {
      NodeFactsKey::File(cached) => cached == previous_identity,
      NodeFactsKey::Cached { covered, .. } => covered == previous_live_events,
    };
    if entry.archived != previous_archived || entry.covered != previous_live_events || !key_matches {
      return;
    }
    entry.key = NodeFactsKey::File(identity);
    entry.archived = previous_archived + archived_events;
    entry.covered = remaining_live_events;
    entry.list_identity = Arc::new(());
  }
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use crate::metadata::{SessionMetadata, TaskProfile, UtcDateTime};
  use crate::task_tree::tests::{append, create_node, make_store};

  #[tokio::test]
  async fn status_facts_match_the_full_fold_across_lifecycle_transitions_and_archive_rotation() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let node = create_node(&store, "status-facts-equivalence", None, TaskProfile::Manager).await;
    let created_id = store.load_chat_events_sync(&node.id).unwrap()[0]["id"].as_str().unwrap().to_string();
    let steps = [
      (json!({"id": "closed-cancelled", "type": "task_closed", "outcome": "cancelled"}), "cancelled"),
      (json!({"id": "reopened", "type": "task_reopened"}), "open"),
      // The full fold skips this repeated id; the status read must keep that exact behavior.
      (json!({"id": created_id, "type": "task_closed", "outcome": "failed"}), "open"),
      (json!({"id": "closed-default", "type": "task_closed", "outcome": ""}), "completed"),
      (json!({"id": "clone-start", "type": "clone_start"}), "open"),
      (json!({"id": "imported", "type": "task_imported", "pending_inputs": [{"input_id": "input-a"}]}), "open"),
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

  #[tokio::test]
  async fn status_facts_checkpoint_an_unsealed_archive_once() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let session_id = "status-facts-unsealed-archive";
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
    let node = create_node(&store, "status-facts-malformed-import", None, TaskProfile::Manager).await;
    append(&store, &node.id, json!({"id": "bad-import", "type": "task_imported", "pending_inputs": "bad"})).await;

    let status_error = store.status_task_state(&node.id).unwrap_err().to_string();
    let full_error = store.task_state(&node.id).unwrap_err().to_string();

    assert_eq!(status_error, full_error);
  }
}

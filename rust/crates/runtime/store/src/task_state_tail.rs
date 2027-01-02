//! The runtime's task-state tail scan: a node's lifecycle verdict carried across appends to its live log.
//!
//! [`Store::task_state_on_miss`] answers a task-state read whose history identity misses the cache. A live log that only
//! grew under an unchanged archive set can hold a newer lifecycle fact only in the bytes it gained. So those bytes alone
//! are scanned, through the boot lifecycle's appended-range scan. Any other change walks the history in full.
//!
//! Unlike the boot pass, this scan does not wait out a file's mtime. An active session appends an event at least every
//! two seconds, so the boot pass's settle rule would keep the cache from serving any append.
//!
//! The switch `USE_RUNTIME_INCREMENTAL_TAIL` turns the scan off. Each miss then takes the boot lifecycle path with no
//! archive digest read, as it did before the scan.

use std::sync::OnceLock;

use charliebot_core::env_switch;

use crate::event_types::FileIdentity;
use crate::read_memos::ends_with_newline;
use crate::request_probe;
use crate::state_seed::SeedRows;
use crate::task_tree_state::{CachedTaskStateTail, TaskState};
use crate::{Store, StoreResult};

/// The environment switch for the runtime tail scan.
pub(crate) const USE_RUNTIME_INCREMENTAL_TAIL: &str = "USE_RUNTIME_INCREMENTAL_TAIL";

/// The switch, read once per process.
fn incremental_tail_enabled() -> bool {
  static ENABLED: OnceLock<bool> = OnceLock::new();
  *ENABLED.get_or_init(|| env_switch::on_unless_off(USE_RUNTIME_INCREMENTAL_TAIL))
}

impl Store {
  /// The task state of the history at `identity`, for a read that missed the cache. The verdict replaces the cached
  /// entry, with the archive digest it was read under.
  pub(crate) fn task_state_on_miss(
    &self,
    session_id: &str,
    identity: Option<FileIdentity>,
    seed: Option<(&SeedRows, i64)>,
  ) -> StoreResult<TaskState> {
    if let Some((state, archive_digest)) = self.unarchived_boot_verdict(session_id, identity) {
      self.cache_task_state_tail(session_id, identity, Some(archive_digest), &state);
      return Ok(state);
    }
    if let Some((seed, archive_offset)) = seed
      && let Some(state) = self.seeded_task_state(seed, session_id, identity, archive_offset)?
    {
      return Ok(state);
    }
    if !incremental_tail_enabled() {
      let state = self.lifecycle_state_for_boot(session_id, identity)?;
      self.cache_task_state_tail(session_id, identity, None, &state);
      return Ok(state);
    }
    let prior = self
      .task_state_tail_cache
      .lock()
      .expect("task-state tail cache mutex is not poisoned")
      .get(session_id)
      .cloned();
    // The digest is read before the scan or the walk. A rotation that lands during either leaves the cache with the
    // older digest, so the next miss walks the history again.
    let archive_digest = self.archive_digest(session_id)?;
    let appended = match prior {
      Some(prior) => self.appended_task_state(session_id, identity, &prior, &archive_digest)?,
      None => None,
    };
    let state = match appended {
      Some(state) => state,
      None => self.lifecycle_state_for_boot(session_id, identity)?,
    };
    self.cache_task_state_tail(session_id, identity, Some(archive_digest), &state);
    Ok(state)
  }

  /// The verdict of the bytes that the live log gained since `prior`, when `prior`'s verdict still holds for everything
  /// before them. `None` when the change is not a pure append: a replaced or truncated log, a changed archive set, or
  /// an append that does not start on a line boundary.
  fn appended_task_state(
    &self,
    session_id: &str,
    identity: Option<FileIdentity>,
    prior: &CachedTaskStateTail,
    archive_digest: &str,
  ) -> StoreResult<Option<TaskState>> {
    let (Some(now), Some(then)) = (identity, prior.identity) else { return Ok(None) };
    if now.inode != then.inode
      || now.size <= then.size
      || prior.archive_digest.as_deref() != Some(archive_digest)
    {
      return Ok(None);
    }
    if !ends_with_newline(&self.chat_events_path(session_id), then.size)? {
      return Ok(None);
    }
    request_probe::note(|probe| probe.history_reads += 1);
    let (appended, _examined) =
      self.lifecycle_state_appended(session_id, &(then.size..now.size))?;
    Ok(Some(appended.unwrap_or_else(|| prior.state.clone())))
  }

  /// Cache a verdict that a fold in memory gave, with the archive digest. Without the digest the next append would
  /// walk the whole history instead of the appended bytes.
  pub(crate) fn cache_folded_task_state(
    &self,
    session_id: &str,
    identity: Option<FileIdentity>,
    state: &TaskState,
  ) -> StoreResult<()> {
    let archive_digest =
      incremental_tail_enabled().then(|| self.archive_digest(session_id)).transpose()?;
    self.cache_task_state_tail(session_id, identity, archive_digest, state);
    Ok(())
  }

  /// Cache the verdict of the history at `identity`, with the archive digest it was read under when one was read.
  pub(crate) fn cache_task_state_tail(
    &self,
    session_id: &str,
    identity: Option<FileIdentity>,
    archive_digest: Option<String>,
    state: &TaskState,
  ) {
    self.task_state_tail_cache.lock().expect("task-state tail cache mutex is not poisoned").insert(
      session_id.to_string(),
      CachedTaskStateTail { identity, archive_digest, state: state.clone() },
    );
  }
}

#[cfg(test)]
mod tests {
  use std::fs::{self, OpenOptions};
  use std::io::Write;

  use serde_json::json;

  use super::incremental_tail_enabled;
  use crate::Store;
  use crate::metadata::{TaskProfile, UtcDateTime};
  use crate::task_tree::tests::{append, create_node, make_store};

  /// A manager node whose task state is primed in the tail cache, and the tail reads that priming took.
  async fn primed_node(store: &Store, name: &str) -> String {
    let node = create_node(store, name, None, TaskProfile::Manager).await;
    assert_eq!(store.task_state_fast(&node.id).unwrap(), "open");
    node.id
  }

  #[tokio::test]
  async fn an_exact_identity_hit_reads_no_tail() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let id = primed_node(&store, "tail-exact").await;
    let reads = store.task_state_tail_read_count();

    assert_eq!(store.task_state_fast(&id).unwrap(), "open");
    assert_eq!(store.task_state_tail_read_count(), reads);
  }

  #[tokio::test]
  async fn an_appended_event_that_is_no_lifecycle_fact_scans_only_its_bytes() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let id = primed_node(&store, "tail-user").await;
    let reads = store.task_state_tail_read_count();

    append(&store, &id, json!({"type": "user"})).await;
    assert_eq!(store.task_state_fast(&id).unwrap(), "open");
    assert_eq!(store.task_state_tail_read_count(), reads, "the appended bytes alone are scanned");
  }

  #[tokio::test]
  async fn an_append_follows_the_runtime_tail_switch() {
    let incremental = incremental_tail_enabled();
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let id = primed_node(&store, "tail-switch").await;
    let reads = store.task_state_tail_read_count();

    append(&store, &id, json!({"type": "user"})).await;
    assert_eq!(store.task_state_fast(&id).unwrap(), "open");
    assert_eq!(
      store.task_state_tail_read_count(),
      reads + u64::from(!incremental),
      "the switch selects appended-byte scanning or the full tail read",
    );
  }

  #[tokio::test]
  async fn an_appended_close_and_reopen_take_effect_without_a_full_read() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let id = primed_node(&store, "tail-close-reopen").await;
    let reads = store.task_state_tail_read_count();

    append(&store, &id, json!({"type": "task_closed", "outcome": "completed"})).await;
    assert_eq!(store.task_state_fast(&id).unwrap(), "completed");
    append(&store, &id, json!({"type": "task_reopened"})).await;
    assert_eq!(store.task_state_fast(&id).unwrap(), "open");
    assert_eq!(store.task_state_tail_read_count(), reads);
  }

  #[tokio::test]
  async fn a_replayed_close_that_repeats_an_earlier_id_closes_the_node_in_every_reader() {
    // A user reopen followed by replayed closes that repeat the first close's id. The fold and the tail read both apply
    // the newest close, so the node reads completed, in the fold, in the tail read and after a fresh boot.
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let id = primed_node(&store, "tail-replay").await;
    let path = store.chat_events_path(&id);
    fs::write(
      &path,
      concat!(
        "{\"id\":\"close-a\",\"type\":\"task_closed\",\"request_id\":\"r\",\"outcome\":\"completed\"}\n",
        "{\"id\":\"reopen-a\",\"type\":\"task_reopened\"}\n",
        "{\"id\":\"close-a\",\"type\":\"task_closed\",\"request_id\":\"r\",\"outcome\":\"completed\"}\n",
        "{\"id\":\"close-a\",\"type\":\"task_closed\",\"request_id\":\"r\",\"outcome\":\"completed\"}\n",
      ),
    )
    .unwrap();
    store.clear_chat_events_cache(&id);
    assert_eq!(store.task_state(&id).unwrap(), "completed");
    assert_eq!(store.task_state_fast(&id).unwrap(), "completed");
    assert_eq!(
      make_store(home.path()).task_state_fast(&id).unwrap(),
      "completed",
      "a fresh boot reads the same state"
    );
  }

  #[tokio::test]
  async fn an_appended_replayed_close_that_repeats_an_earlier_id_closes_the_node() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let id = primed_node(&store, "tail-replay-append").await;
    let path = store.chat_events_path(&id);
    fs::write(
      &path,
      concat!(
        "{\"id\":\"close-a\",\"type\":\"task_closed\",\"request_id\":\"r\",\"outcome\":\"completed\"}\n",
        "{\"id\":\"reopen-a\",\"type\":\"task_reopened\"}\n",
      ),
    )
    .unwrap();
    store.clear_chat_events_cache(&id);
    assert_eq!(store.task_state_fast(&id).unwrap(), "open");

    let mut appended = OpenOptions::new().append(true).open(&path).unwrap();
    Write::write_all(
      &mut appended,
      b"{\"id\":\"close-a\",\"type\":\"task_closed\",\"request_id\":\"r\",\"outcome\":\"completed\"}\n",
    )
    .unwrap();
    drop(appended);
    store.clear_chat_events_cache(&id);

    assert_eq!(store.task_state(&id).unwrap(), "completed");
    assert_eq!(
      store.task_state_fast(&id).unwrap(),
      "completed",
      "the appended replay closes the node as the fold does"
    );
  }

  #[tokio::test]
  async fn a_truncated_live_log_falls_back_to_a_full_read() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let id = primed_node(&store, "tail-truncate").await;
    let path = store.chat_events_path(&id);
    fs::write(&path, "{\"id\":\"close-a\",\"type\":\"task_closed\",\"outcome\":\"completed\"}\n")
      .unwrap();
    store.clear_chat_events_cache(&id);
    assert_eq!(store.task_state_fast(&id).unwrap(), "completed");
    let reads = store.task_state_tail_read_count();

    fs::write(&path, "{\"id\":\"user-a\",\"type\":\"user\"}\n").unwrap();
    store.clear_chat_events_cache(&id);
    assert_eq!(store.task_state_fast(&id).unwrap(), "open");
    assert_eq!(store.task_state_tail_read_count(), reads + 1, "a shorter log walks in full");
  }

  #[tokio::test]
  async fn an_atomic_replacement_falls_back_to_a_full_read() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let id = primed_node(&store, "tail-rename").await;
    let path = store.chat_events_path(&id);
    let reads = store.task_state_tail_read_count();

    let replacement = path.with_extension("replacement");
    fs::write(
      &replacement,
      concat!(
        "{\"id\":\"user-a\",\"type\":\"user\"}\n",
        "{\"id\":\"close-a\",\"type\":\"task_closed\",\"outcome\":\"completed\"}\n",
        "{\"id\":\"user-b\",\"type\":\"user\"}\n",
      ),
    )
    .unwrap();
    fs::rename(&replacement, &path).unwrap();
    store.clear_chat_events_cache(&id);

    assert_eq!(store.task_state_fast(&id).unwrap(), "completed");
    assert_eq!(store.task_state_tail_read_count(), reads + 1, "a new inode walks in full");
  }

  #[tokio::test]
  async fn an_append_that_does_not_start_on_a_line_boundary_falls_back_to_a_full_read() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let id = primed_node(&store, "tail-boundary").await;
    let path = store.chat_events_path(&id);
    fs::write(
      &path,
      "{\"id\":\"user-a\",\"type\":\"user\"}\n{\"id\":\"close-a\",\"type\":\"task_closed\"",
    )
    .unwrap();
    store.clear_chat_events_cache(&id);
    assert_eq!(store.task_state_fast(&id).unwrap(), "open");
    let reads = store.task_state_tail_read_count();

    // The bytes that finish the partial line at the old end are not a whole line of their own.
    let mut appended = OpenOptions::new().append(true).open(&path).unwrap();
    Write::write_all(&mut appended, b",\"outcome\":\"completed\"}\n").unwrap();
    drop(appended);
    store.clear_chat_events_cache(&id);

    assert_eq!(store.task_state_fast(&id).unwrap(), "completed");
    assert_eq!(store.task_state_tail_read_count(), reads + 1, "a split line walks in full");
  }

  #[tokio::test]
  async fn an_archive_rotation_falls_back_to_a_full_read_and_then_scans_appends_again() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let node = create_node(&store, "tail-rotate", None, TaskProfile::Manager).await;
    let id = node.id.clone();
    let mut raw = String::from(
      "{\"id\":\"old-a\",\"type\":\"user\",\"timestamp\":\"2025-02-01T00:00:00+00:00\"}\n",
    );
    for index in 0..3 {
      raw.push_str(&format!(
        "{{\"id\":\"new-{index}\",\"type\":\"user\",\"timestamp\":\"2025-02-05T00:00:0{index}+00:00\"}}\n"
      ));
    }
    fs::write(store.chat_events_path(&id), raw).unwrap();
    store.clear_chat_events_cache(&id);
    assert_eq!(store.task_state_fast(&id).unwrap(), "open");
    let digest_before = store.archive_digest(&id).unwrap();
    let reads = store.task_state_tail_read_count();

    store
      .archive_events_before(&id, UtcDateTime::parse("2025-02-04T00:00:00Z").unwrap())
      .await
      .unwrap()
      .unwrap();
    assert_ne!(
      store.archive_digest(&id).unwrap(),
      digest_before,
      "the rotation changes the archive set"
    );
    append(&store, &id, json!({"type": "task_closed", "outcome": "completed"})).await;
    assert_eq!(store.task_state_fast(&id).unwrap(), "completed");
    assert_eq!(store.task_state_tail_read_count(), reads + 1, "the rotation walks in full");

    append(&store, &id, json!({"type": "user"})).await;
    assert_eq!(store.task_state_fast(&id).unwrap(), "completed");
    assert_eq!(
      store.task_state_tail_read_count(),
      reads + 1,
      "the fallback caches the new archive digest"
    );
  }

  /// The full fold and the fast read give one verdict after each lifecycle transition the status path reads.
  #[tokio::test]
  async fn fast_and_full_task_state_agree_across_lifecycle_transitions() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let id = create_node(&store, "tail-transitions", None, TaskProfile::Manager).await.id;
    assert_eq!(store.task_state(&id).unwrap(), "open");
    assert_eq!(store.task_state_fast(&id).unwrap(), "open");
    let steps = [
      (json!({"id": "close-1", "type": "task_closed", "outcome": "completed"}), "completed"),
      (json!({"id": "reopen-1", "type": "task_reopened"}), "open"),
      (json!({"id": "close-2", "type": "task_closed"}), "completed"),
      (json!({"id": "close-3", "type": "task_closed", "outcome": "failed"}), "failed"),
      (json!({"type": "user", "content": "after the close"}), "failed"),
      (json!({"id": "clone-1", "type": "clone_start"}), "open"),
      (json!({"id": "close-4", "type": "task_closed", "outcome": ""}), "completed"),
    ];
    for (event, expected) in steps {
      append(&store, &id, event).await;
      assert_eq!(store.task_state(&id).unwrap(), expected);
      assert_eq!(store.task_state_fast(&id).unwrap(), expected);
    }
  }

  /// The fast read walks into the archives for a lifecycle fact that the live log no longer holds, and the fold
  /// agrees with it both for an archived close and for a history with no lifecycle fact at all.
  #[tokio::test]
  async fn fast_and_full_task_state_agree_when_the_newest_fact_is_archived() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let closed = create_node(&store, "tail-archived-close", None, TaskProfile::Manager).await.id;
    append(&store, &closed, json!({"type": "task_closed", "outcome": "failed"})).await;
    append(&store, &closed, json!({"type": "user", "content": "kept"})).await;
    let far_future = UtcDateTime::parse("2100-01-01T00:00:00Z").unwrap();
    store.archive_events_before(&closed, far_future).await.unwrap().unwrap();
    append(&store, &closed, json!({"type": "user", "content": "live"})).await;
    assert_eq!(store.task_state(&closed).unwrap(), "failed");
    assert_eq!(store.task_state_fast(&closed).unwrap(), "failed");

    let bare = create_node(&store, "tail-archived-none", None, TaskProfile::Manager).await.id;
    append(&store, &bare, json!({"type": "user", "content": "old"})).await;
    store.archive_events_before(&bare, far_future).await.unwrap().unwrap();
    append(&store, &bare, json!({"type": "user", "content": "live"})).await;
    assert_eq!(store.task_state(&bare).unwrap(), "open");
    assert_eq!(store.task_state_fast(&bare).unwrap(), "open");
  }

  #[tokio::test]
  async fn a_verdict_folded_in_memory_still_scans_only_the_appended_bytes() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let node = create_node(&store, "tail-folded", None, TaskProfile::Manager).await.id;
    append(&store, &node, json!({"type": "user", "content": "old"})).await;
    store.load_chat_events_shared_sync(&node).unwrap();
    assert_eq!(store.task_state_for_tree_index(&node).unwrap(), "open");
    store.clear_chat_events_cache(&node);
    append(&store, &node, json!({"type": "user", "content": "new"})).await;
    store.clear_chat_events_cache(&node);
    let walks = store.task_state_tail_read_count();

    assert_eq!(store.task_state_for_tree_index(&node).unwrap(), "open");

    assert_eq!(store.task_state_tail_read_count(), walks, "no walk of the whole history");
  }

  /// Recovery seals the descendant's exact state before the parent status read, so its archived history stays closed.
  #[tokio::test]
  async fn a_cold_status_read_with_archived_history_opens_no_archive() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let root = create_node(&store, "tail-status-root", None, TaskProfile::Manager).await;
    let child =
      create_node(&store, "tail-status-child", Some(&root.id), TaskProfile::Manager).await;
    append(&store, &child.id, json!({"type": "user", "content": "old"})).await;
    let far_future = UtcDateTime::parse("2100-01-01T00:00:00Z").unwrap();
    store.archive_events_before(&child.id, far_future).await.unwrap().unwrap();
    append(&store, &child.id, json!({"type": "task_reopened"})).await;
    drop(store);

    let store = make_store(home.path());
    let scanned =
      store.scan_live_facts(&child.id).unwrap().expect("recovery scans the archived task");
    assert!(
      store.seal_scanned_facts(&child.id, &scanned).unwrap(),
      "recovery seals the exact task facts"
    );
    store.load_chat_events_shared_sync(&child.id).unwrap();
    let parses = store.event_read_caches.lock().unwrap().archive_file_reads;
    let walked = store.history_fact_walk_archive_count();
    let open = store.open_descendants(&root.id).unwrap();
    assert_eq!(
      open.iter().map(|meta| meta.id.as_str()).collect::<Vec<_>>(),
      vec![child.id.as_str()]
    );
    assert_eq!(
      store.event_read_caches.lock().unwrap().archive_file_reads,
      parses,
      "no archive is parsed"
    );
    assert_eq!(store.history_fact_walk_archive_count(), walked, "no archive is opened by a walk");
    assert_eq!(
      store.task_state_for_tree_index(&child.id).unwrap(),
      store.task_state(&child.id).unwrap()
    );
  }
}

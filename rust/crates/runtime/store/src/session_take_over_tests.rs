//! A take-over's successor starts with the source's stored status, and an item closed on the source stays closed.

use std::sync::Arc;
use std::time::Duration;

use charliebot_core::event_types;
use serde_json::{Value, json};

use crate::Store;
use crate::metadata::TaskProfile;
use crate::session_fork::tests::{append_user, elone, session_dirs};
use crate::task_tree::tests::{create_node, make_store};

/// The `web_status` the take-over tests store: one Waiting on you item.
fn stored_status() -> Value {
  json!({"goal": "Ship", "now": "asking", "remaining": ["Land"],
    "waiting": [{"text": "Approve the release", "since": "2026-01-02T03:04:05Z"}]})
}

fn status_item_id() -> String {
  crate::waiting_item_id::item_id("Approve the release", "", "")
}

async fn store_status(store: &Store, session_id: &str, status: Value) {
  store
    .mutate_fresh(session_id, false, true, |meta| {
      meta.set_extra(event_types::WEB_STATUS, status);
      Ok(true)
    })
    .await
    .unwrap();
}

fn status_of(store: &Store, session_id: &str) -> Option<Value> {
  let meta = store.read_metadata_fresh(session_id).unwrap().unwrap();
  meta.extra(event_types::WEB_STATUS).cloned()
}

async fn click(store: &Store, session_id: &str, label: &str) {
  let content = format!(
    "[Status · Waiting on you]\n1. ▸ Waiting on you · session {session_id} · item {} · since 2026-01-02T03:04:05Z\n   ↳ {label}",
    status_item_id()
  );
  append_user(store, session_id, &content).await;
}

fn closed_ids(store: &Store, session_id: &str) -> Vec<String> {
  let clicked = store.status_clicked(session_id).unwrap();
  clicked.into_iter().filter(|c| c.closes_item()).map(|c| c.item_id).collect()
}

#[tokio::test]
async fn a_take_over_copies_the_status_and_a_click_closes_its_item_in_the_successor() {
  // The manager replacement and the ordinary elone.
  for profile in [TaskProfile::Manager, TaskProfile::Worker] {
    for label in ["Done", "Reply"] {
      let home = tempfile::tempdir().unwrap();
      let store = make_store(home.path());
      let source = create_node(&store, "source", None, profile).await;
      store_status(&store, &source.id, stored_status()).await;

      // The cut at index 0 copies no event that stored the status.
      let child = elone(&store, &source.id).await.unwrap();

      assert_eq!(status_of(&store, &child.id), Some(stored_status()));
      assert_eq!(status_of(&store, &source.id), Some(stored_status()));
      assert!(closed_ids(&store, &child.id).is_empty());
      click(&store, &child.id, label).await;
      assert_eq!(closed_ids(&store, &child.id), [status_item_id()]);
    }
  }
}

#[tokio::test]
async fn a_take_over_keeps_an_item_closed_that_the_user_closed_on_the_source() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let source = create_node(&store, "source", None, TaskProfile::Manager).await;
  store_status(&store, &source.id, stored_status()).await;
  click(&store, &source.id, "Done").await;

  let child = elone(&store, &source.id).await.unwrap();
  let grandchild = elone(&store, &child.id).await.unwrap();

  assert_eq!(closed_ids(&store, &child.id), [status_item_id()]);
  assert_eq!(closed_ids(&store, &grandchild.id), [status_item_id()]);
}

#[tokio::test]
async fn a_take_over_carries_what_the_source_stored_between_staging_and_the_lock() {
  let home = tempfile::tempdir().unwrap();
  let store = Arc::new(make_store(home.path()));
  let source = create_node(&store, "source", None, TaskProfile::Manager).await;
  let dirs_before = session_dirs(&store).len();

  let guard = store.control_lock().await;
  let takeover = tokio::spawn({
    let (store, id) = (Arc::clone(&store), source.id.clone());
    async move { elone(&store, &id).await }
  });
  while session_dirs(&store).len() == dirs_before {
    tokio::time::sleep(Duration::from_millis(5)).await;
  }
  // Another writer's task: these appends wait for their own fsync.
  let writer = {
    let (store, id) = (Arc::clone(&store), source.id.clone());
    tokio::spawn(async move {
      store_status(&store, &id, stored_status()).await;
      click(&store, &id, "Done").await;
    })
  };
  writer.await.unwrap();
  guard.release().await.unwrap();

  let child = takeover.await.unwrap().unwrap();
  assert_eq!(status_of(&store, &child.id), Some(stored_status()));
  assert_eq!(closed_ids(&store, &child.id), [status_item_id()]);
}

#[tokio::test]
async fn a_clone_or_a_take_over_of_a_source_without_a_status_starts_without_one() {
  let home = tempfile::tempdir().unwrap();
  let store = make_store(home.path());
  let source = create_node(&store, "source", None, TaskProfile::Manager).await;
  let bare = create_node(&store, "bare", None, TaskProfile::Manager).await;
  store_status(&store, &source.id, stored_status()).await;

  let clone = store.fork_session(&source.id, None, None).await.unwrap();
  let child = elone(&store, &bare.id).await.unwrap();

  assert_eq!(status_of(&store, &clone.id), None);
  assert_eq!(status_of(&store, &child.id), None);
}

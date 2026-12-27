use super::*;
use serde_json::json;
use std::time::Duration;

use crate::store::test_support::TestStoreBuilder;

#[test]
fn construction_fails_when_required_hooks_are_missing() {
  let home = tempfile::tempdir().unwrap();
  let cfg = charliebot_core::config::load_config(
    home.path(),
    &charliebot_core::config::ConfigSchema::default(),
  )
  .unwrap();
  let error = Store::new(cfg, Vec::new(), StoreHooks::default()).err().unwrap();
  assert!(error.to_string().contains("account label keeper"));
}

#[tokio::test]
async fn slot_fields_at_writes_fields_and_timestamp_together_and_keeps_a_concurrent_field() {
  let home = tempfile::tempdir().unwrap();
  let slots = vec![MetadataSlot {
    owner: "slack",
    on: MetadataFile::Session,
    after: None,
    fields: vec![
      charliebot_core::metadata_slot::SlotField { name: "slack_origin", default: Value::Null },
      charliebot_core::metadata_slot::SlotField { name: "slack_fixture_ts", default: Value::Null },
    ],
  }];
  let store = TestStoreBuilder::new(home.path()).slots(slots.clone()).build().unwrap();
  let meta = SessionMetadata::new(
    "synthetic-thread",
    "Synthetic thread",
    crate::metadata::TaskProfile::Manager,
  );
  let path = store.metadata_path(&meta.id);
  fs::create_dir_all(path.parent().unwrap()).unwrap();
  fs::write(&path, meta.to_json_string(&slots, true)).unwrap();

  let updated_at = UtcDateTime::parse("2026-10-19T12:34:56Z").unwrap();
  let (read_point_update, origin_update) = tokio::join!(
    store.update_slot_fields_at(
      "synthetic-thread",
      "slack",
      Map::from_iter([("slack_fixture_ts".to_string(), json!("123.456"))]),
      updated_at,
    ),
    store.update_slot_fields(
      "synthetic-thread",
      "slack",
      Map::from_iter([("slack_origin".to_string(), json!({"channel_id": "C0SYNTHETIC"}))]),
    ),
  );
  read_point_update.unwrap().unwrap();
  origin_update.unwrap().unwrap();

  let saved = store.read_metadata_fresh("synthetic-thread").unwrap().unwrap();
  assert_eq!(saved.extra("slack_fixture_ts"), Some(&json!("123.456")));
  assert_eq!(saved.extra("slack_origin"), Some(&json!({"channel_id": "C0SYNTHETIC"})));
  assert_eq!(saved.updated_at, updated_at);
}

#[tokio::test]
async fn expired_cache_entries_revalidate_the_disk_signature() {
  let home = tempfile::tempdir().unwrap();
  let store = TestStoreBuilder::new(home.path()).build().unwrap();
  let mut meta =
    SessionMetadata::new("synthetic-id", "seed", crate::metadata::TaskProfile::Manager);
  let path = store.metadata_path(&meta.id);
  fs::create_dir_all(path.parent().unwrap()).unwrap();
  fs::write(&path, meta.to_json_string(&[], true)).unwrap();
  let signature = stat_signature(&path).unwrap();
  store.metadata_cache.lock().unwrap().insert(
    meta.id.clone(),
    CachedMetadata {
      value: Arc::new(meta.clone()),
      at: Instant::now() - METADATA_CACHE_TTL - Duration::from_secs(1),
      signature: Some(signature),
      identity: Arc::new(()),
    },
  );
  assert_eq!(store.get_session(&meta.id).await.unwrap().unwrap().name, "seed");

  meta.name = "fresh metadata".to_string();
  fs::write(&path, meta.to_json_string(&[], true)).unwrap();
  store.metadata_cache.lock().unwrap().get_mut(&meta.id).unwrap().at =
    Instant::now() - METADATA_CACHE_TTL - Duration::from_secs(1);
  assert_eq!(store.get_session(&meta.id).await.unwrap().unwrap().name, "fresh metadata");
}

#[tokio::test]
async fn a_same_size_edit_in_the_tick_of_a_cached_read_is_read_again() {
  let home = tempfile::tempdir().unwrap();
  let store = TestStoreBuilder::new(home.path()).build().unwrap();
  let mut meta =
    SessionMetadata::new("synthetic-id", "seed", crate::metadata::TaskProfile::Manager);
  let path = store.metadata_path(&meta.id);
  fs::create_dir_all(path.parent().unwrap()).unwrap();
  fs::write(&path, meta.to_json_string(&[], true)).unwrap();
  let tick = fs::metadata(&path).unwrap().modified().unwrap();
  assert_eq!(store.get_session(&meta.id).await.unwrap().unwrap().name, "seed");

  meta.name = "edit".to_string();
  fs::write(&path, meta.to_json_string(&[], true)).unwrap();
  fs::File::options().write(true).open(&path).unwrap().set_modified(tick).unwrap();
  store.metadata_cache.lock().unwrap().get_mut(&meta.id).unwrap().at =
    Instant::now() - METADATA_CACHE_TTL - Duration::from_secs(1);
  assert_eq!(store.get_session(&meta.id).await.unwrap().unwrap().name, "edit");
}

#[test]
fn cached_metadata_reads_share_the_cache_allocation() {
  let home = tempfile::tempdir().unwrap();
  let store = TestStoreBuilder::new(home.path()).build().unwrap();
  let meta = SessionMetadata::new("synthetic-id", "seed", crate::metadata::TaskProfile::Manager);
  let path = store.metadata_path(&meta.id);
  fs::create_dir_all(path.parent().unwrap()).unwrap();
  fs::write(&path, meta.to_json_string(&[], true)).unwrap();

  let first = store.get_session_cached_or_read_sync(&meta.id).unwrap().unwrap();
  let second = store.get_session_cached_or_read_sync(&meta.id).unwrap().unwrap();
  assert!(Arc::ptr_eq(&first, &second));
  assert_eq!(second.name, "seed");
}

#[test]
fn stalled_metadata_stat_does_not_block_other_sessions_and_keeps_a_concurrent_write() {
  let home = tempfile::tempdir().unwrap();
  let store = Arc::new(TestStoreBuilder::new(home.path()).build().unwrap());
  for (id, name) in [("synthetic-a", "Session A"), ("synthetic-b", "Session B")] {
    let meta = SessionMetadata::new(id, name, crate::metadata::TaskProfile::Manager);
    let path = store.metadata_path(id);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, meta.to_json_string(&[], true)).unwrap();
  }

  let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
  runtime.block_on(store.get_session("synthetic-a")).unwrap().unwrap();
  runtime.block_on(store.get_session("synthetic-b")).unwrap().unwrap();
  let expired_at = Instant::now() - METADATA_CACHE_TTL - Duration::from_secs(1);
  for id in ["synthetic-a", "synthetic-b"] {
    store.metadata_cache.lock().unwrap().get_mut(id).unwrap().at = expired_at;
  }

  let stat_path = store.metadata_path("synthetic-a");
  let stat_entered = Arc::new(std::sync::Barrier::new(2));
  let release_stat = Arc::new(std::sync::Barrier::new(2));
  let hook_entered = Arc::clone(&stat_entered);
  let hook_release = Arc::clone(&release_stat);
  *store.metadata_stat_hook.lock().unwrap() = Some(Arc::new(move |path| {
    if path == stat_path.as_path() {
      hook_entered.wait();
      hook_release.wait();
    }
  }));

  let reader_store = Arc::clone(&store);
  let reader_a = std::thread::spawn(move || {
    tokio::runtime::Builder::new_current_thread()
      .enable_all()
      .build()
      .unwrap()
      .block_on(reader_store.get_session("synthetic-a"))
  });
  stat_entered.wait();

  let (reader_b_tx, reader_b_rx) = std::sync::mpsc::channel();
  let reader_store = Arc::clone(&store);
  let reader_b = std::thread::spawn(move || {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    reader_b_tx.send(runtime.block_on(reader_store.get_session("synthetic-b"))).unwrap();
  });
  let result_b = match reader_b_rx.recv_timeout(Duration::from_secs(1)) {
    Ok(result) => result,
    Err(error) => {
      release_stat.wait();
      let _reader_a_result = reader_a.join().unwrap().unwrap();
      reader_b.join().unwrap();
      panic!("session B metadata read waited for session A stat: {error}");
    }
  };
  assert_eq!(result_b.unwrap().unwrap().name, "Session B");
  reader_b.join().unwrap();

  let updated_at = UtcDateTime::parse("2026-01-06T00:00:00Z").unwrap();
  let updated = runtime
    .block_on(store.rename_session_at("synthetic-a", "Updated A", updated_at))
    .unwrap()
    .unwrap();
  release_stat.wait();
  let raced = reader_a.join().unwrap().unwrap().unwrap();
  assert_eq!(raced.name, updated.name);
  assert_eq!(raced.updated_at, updated.updated_at);

  let next = runtime.block_on(store.get_session("synthetic-a")).unwrap().unwrap();
  assert_eq!(next.name, updated.name);
  assert_eq!(next.updated_at, updated.updated_at);
}

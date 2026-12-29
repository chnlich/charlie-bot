//! The stored files that `fsutil::atomic_write_text` replaces: what their reads answer after a power loss, and what a
//! replacement under the control lock waits for.

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use charliebot_core::fsutil::{
  clear_synced_write_steps, set_background_sync_delay, skip_merge_wait, synced_write_steps,
};
use serde_json::json;

use crate::metadata::{TaskProfile, UtcDateTime};
use crate::task_tree::tests::{create_node, make_store};
use crate::{RunKind, RunRecord, Store, listener_files, listener_posts, trigger_files};

fn run_record(session_id: &str, run_id: &str) -> RunRecord {
  serde_json::from_value(json!({
    "id": run_id, "session_id": session_id, "kind": RunKind::Work, "input_event_ids": [],
  }))
  .expect("a run record")
}

/// One session with one recorded run.
async fn seeded(store: &Store) -> (String, RunRecord) {
  let id = create_node(store, "seed", None, TaskProfile::Manager).await.id;
  let run = run_record(&id, "run-1");
  fs::create_dir_all(store.run_dir(&id, &run.id)).expect("the run directory");
  store.write_run_record(&id, &run).expect("the run record is written");
  (id, run)
}

type Read = Box<dyn Fn() -> String>;

#[tokio::test]
async fn a_damaged_file_of_each_class_reads_as_its_good_sibling() {
  let home = tempfile::tempdir().expect("a scratch home");
  let store = std::sync::Arc::new(make_store(home.path()));
  let (id, run) = seeded(&store).await;
  let root = home.path().to_path_buf();
  let listener = listener_files::listener_path(&root, "discord", "c1").expect("a listener path");
  let post = root.join("listeners/discord/posted/m1.json");
  let trigger = trigger_files::trigger_path(&store.session_dir(&id), "t1");
  let classes: [(PathBuf, String, Read); 5] = [
    (store.metadata_path(&id), fs::read_to_string(store.metadata_path(&id)).unwrap(), {
      let (store, id) = (store.clone(), id.clone());
      Box::new(move || store.read_metadata_fresh(&id).unwrap().expect("a session").id)
    }),
    (
      store.run_metadata_path(&id, &run.id),
      fs::read_to_string(store.run_metadata_path(&id, &run.id)).unwrap(),
      {
        let (store, id) = (store.clone(), id.clone());
        Box::new(move || store.read_run_sync(&id, "run-1").unwrap().expect("a run").id)
      },
    ),
    (listener, r#"{"session_id":"s","label":"l","read_points":{}}"#.to_string(), {
      let root = root.clone();
      Box::new(move || {
        listener_files::read_listener(&root, "discord", "c1").unwrap().expect("a listener").label
      })
    }),
    (post, r#"{"session_id":"s"}"#.to_string(), {
      let root = root.clone();
      Box::new(move || listener_posts::posted_by(&root, "discord", "m1").unwrap().expect("a post"))
    }),
    (
      trigger.clone(),
      json!({"id": "t1", "session_id": id, "fire_at": UtcDateTime::now(), "message": "wake"})
        .to_string(),
      Box::new(move || trigger_files::read_trigger(&trigger).unwrap().message),
    ),
  ];
  for (path, good, read) in classes {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, &good).unwrap();
    let expected = read();
    let name = path.file_name().unwrap().to_string_lossy().into_owned();
    for damaged in ["", &good[..good.len() / 2], "\0\0\0\0"] {
      let sibling = |digit: u32| path.with_file_name(format!(".{name}.{digit:032}.tmp"));
      fs::write(sibling(1), &good).unwrap();
      // The newer sibling is valid JSON and no record of this class.
      fs::write(sibling(2), r#"{"unrelated":1}"#).unwrap();
      fs::write(&path, damaged).unwrap();
      assert_eq!(read(), expected, "{}: {damaged:?}", path.display());
      assert_eq!(fs::read_to_string(&path).unwrap(), damaged, "{}", path.display());
    }
  }
}

#[tokio::test]
async fn a_replacement_under_the_control_lock_neither_renames_over_nor_waits_for_the_disk() {
  let home = tempfile::tempdir().expect("a scratch home");
  let store = make_store(home.path());
  let (id, run) = seeded(&store).await;
  let other = create_node(&store, "other", None, TaskProfile::Manager).await.id;
  let mut meta = store.read_metadata_fresh(&id).unwrap().expect("the session");
  // Every background sync takes 3 s, and one is under way while the writes below run.
  skip_merge_wait();
  set_background_sync_delay(Duration::from_secs(3));
  store.write_run_record(&id, &run).unwrap();
  tokio::time::sleep(Duration::from_millis(30)).await;

  let guard = store.control_lock().await;
  clear_synced_write_steps();
  let started = Instant::now();
  store.write_run_record(&id, &run).unwrap();
  let run_write = started.elapsed();
  let started = Instant::now();
  store.save_metadata_locked(&mut meta, true).unwrap();
  let metadata_write = started.elapsed();
  assert_eq!(synced_write_steps(), ["written", "exchange", "written", "exchange"]);
  drop(guard);

  let started = Instant::now();
  let guard = store.control_lock().await;
  store
    .append_chat_event_locked(&guard, &other, json!({"type": "user", "content": "hello"}))
    .unwrap();
  guard.release().await.unwrap();
  let send = started.elapsed();
  set_background_sync_delay(Duration::ZERO);

  assert!(run_write < Duration::from_millis(100), "{run_write:?}");
  assert!(metadata_write < Duration::from_millis(100), "{metadata_write:?}");
  assert!(send < Duration::from_secs(1), "{send:?}");
}

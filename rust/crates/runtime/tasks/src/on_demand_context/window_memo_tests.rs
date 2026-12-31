//! The warm read, which keeps the window in memory, against the read of a restarted server, which walks the whole
//! window; and what a later turn reads.

use std::fs::{self, OpenOptions, Permissions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use charliebot_core::run_kind::RunKind;
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_services::FeatureContext;
use charliebot_store::metadata::SessionMetadata;
use charliebot_store::run_records::LAUNCH_TEXT_FILENAME;
use serde_json::{Value, json};
use tempfile::TempDir;

use super::{record_midturn_delivery, recorded, scan, select_for_turn, signals_text};
use crate::test_fixtures;

const SKILLS: [&str; 3] = ["alpha-ledger", "beta-ledger", "gamma-ledger"];
const TURN: &str = "Use alpha-ledger, beta-ledger and gamma-ledger.";

struct Scene {
  _home: TempDir,
  checkout: PathBuf,
  features: Arc<FeatureContext>,
  session_id: String,
}

fn open(checkout: &Path) -> Arc<FeatureContext> {
  test_fixtures::features_with(checkout, checkout, &test_fixtures::claude_config(None), |hooks| {
    charliebot_backends::drivers::claude_code::register(hooks)?;
    charliebot_web_reply::register(hooks)
  })
}

impl Scene {
  /// A manager session in its first conversation, whose one run claimed the input `in-1`.
  async fn new() -> Self {
    let home = tempfile::tempdir().unwrap();
    let checkout = home.path().join("home");
    let features = open(&checkout);
    for name in SKILLS {
      let dir = checkout.join("skills").join(name);
      fs::create_dir_all(&dir).unwrap();
      let text =
        format!("---\nname: {name}\ndescription: Keeps entries.\n---\n\nBody of {name}.\n");
      fs::write(dir.join("SKILL.md"), text).unwrap();
    }
    let session_id =
      test_fixtures::manager_session(&features, "memo", "fable", None, "claude-memo")
        .await
        .id
        .to_string();
    let scene = Self { _home: home, checkout, features, session_id };
    scene.start_conversation("native-1", "in-1", "run-1", "2000-01-01T00:00:01Z").await;
    scene
  }

  async fn start_conversation(&self, native: &str, input: &str, run_id: &str, started: &str) {
    let stamp = UtcDateTime::parse(started).unwrap();
    self
      .features
      .store
      .persist_cc_session_id_at(&self.session_id, native, None, stamp)
      .await
      .unwrap();
    let mut run = test_fixtures::run_record(&self.session_id, run_id, RunKind::ManagerTurn);
    run.started_at = Some(UtcDateTime::parse(started).unwrap());
    run.native_session_id = Some(native.to_string());
    run.input_event_ids = vec![input.to_string()];
    let store = &self.features.store;
    fs::create_dir_all(store.run_dir(&self.session_id, run_id)).unwrap();
    fs::write(
      store.run_metadata_path(&self.session_id, run_id),
      serde_json::to_string(&run).unwrap(),
    )
    .unwrap();
    store.invalidate_cache(&self.session_id);
    self.append(json!({"id": input, "type": "user", "content": "go"})).await;
  }

  async fn append(&self, mut event: Value) {
    event["timestamp"] = json!(UtcDateTime::now().to_string());
    self.features.store.persist_and_broadcast(&self.session_id, event).await.unwrap();
  }

  async fn meta(&self) -> SessionMetadata {
    self.features.store.get_session(&self.session_id).await.unwrap().unwrap()
  }

  /// The block of the warm server, asserted equal to the block of a restarted one, with the skills it delivers.
  async fn due(&self) -> Vec<&'static str> {
    let meta = self.meta().await;
    let warm = select_for_turn(&self.features, &meta, TURN, false).unwrap().text;
    let restarted = select_for_turn(&open(&self.checkout), &meta, TURN, false).unwrap().text;
    assert_eq!(warm, restarted);
    println!("BLOCK {:?}", warm.replace(self.checkout.to_str().unwrap(), "HOME"));
    SKILLS.into_iter().filter(|name| warm.contains(&format!("Body of {name}."))).collect()
  }
}

#[tokio::test]
async fn a_warm_read_gives_the_block_a_restarted_server_gives() {
  let scene = Scene::new().await;
  let store = &scene.features.store;
  assert_eq!(scene.due().await, SKILLS);

  let launch = store.run_dir(&scene.session_id, "run-1").join(LAUNCH_TEXT_FILENAME);
  fs::write(&launch, "text\n\n<!-- on-demand-context: skill:alpha-ledger=full -->\n").unwrap();
  assert_eq!(scene.due().await, ["beta-ledger", "gamma-ledger"]);

  let marker = "<!-- on-demand-context: skill:beta-ledger=pointer -->";
  record_midturn_delivery(store, &scene.session_id, "run-1", marker).unwrap();
  assert_eq!(scene.due().await, ["gamma-ledger"]);

  scene
    .append(json!({"type": "assistant", "message": {"content":
      [{"type": "tool_use", "name": "Skill", "input": {"skill": "gamma-ledger"}}]}}))
    .await;
  assert!(scene.due().await.is_empty());

  let later = UtcDateTime::parse("2999-01-01T00:00:00Z").unwrap();
  store.archive_events_before(&scene.session_id, later).await.unwrap().unwrap();
  scene.append(json!({"type": "assistant", "message": {"content": []}})).await;
  assert!(scene.due().await.is_empty());

  // A turn that failed to launch left no launch text.
  let mut failed = test_fixtures::run_record(&scene.session_id, "failed", RunKind::ManagerTurn);
  failed.started_at = Some(UtcDateTime::now());
  failed.ended_at = failed.started_at;
  fs::create_dir_all(store.run_dir(&scene.session_id, "failed")).unwrap();
  fs::write(
    store.run_metadata_path(&scene.session_id, "failed"),
    serde_json::to_string(&failed).unwrap(),
  )
  .unwrap();
  store.invalidate_cache(&scene.session_id);
  assert!(scene.due().await.is_empty());

  scene.append(json!({"type": "context_compacted"})).await;
  assert_eq!(scene.due().await, SKILLS);
  scene
    .append(json!({"type": "assistant", "message": {"content":
      [{"type": "tool_use", "name": "Skill", "input": {"skill": "alpha-ledger"}}]}}))
    .await;
  assert_eq!(scene.due().await, ["beta-ledger", "gamma-ledger"]);

  // The first run ends, so the next conversation's window does not reach back to it.
  let store = &scene.features.store;
  let path = store.run_metadata_path(&scene.session_id, "run-1");
  let mut ended: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
  ended["ended_at"] = json!(UtcDateTime::now().to_string());
  fs::write(path, ended.to_string()).unwrap();
  store.invalidate_cache(&scene.session_id);
  let now = UtcDateTime::now().to_string();
  scene.start_conversation("native-2", "in-2", "run-2", &now).await;
  assert_eq!(scene.due().await, SKILLS);
}

/// Append `bytes` of assistant events to the live log, stamped now.
fn grow(scene: &Scene, label: &str, bytes: usize) {
  let path = scene.features.store.chat_events_path(&scene.session_id);
  let mut file = OpenOptions::new().append(true).open(path).unwrap();
  let filler = "x".repeat(4000);
  // The first run ends, so the next conversation's window does not reach back to it.
  let store = &scene.features.store;
  let path = store.run_metadata_path(&scene.session_id, "run-1");
  let mut ended: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
  ended["ended_at"] = json!(UtcDateTime::now().to_string());
  fs::write(path, ended.to_string()).unwrap();
  store.invalidate_cache(&scene.session_id);
  let now = UtcDateTime::now().to_string();
  for index in 0..bytes / 4100 {
    let event = json!({"id": format!("{label}-{index}"), "type": "assistant", "timestamp": now,
      "message": {"content": [{"type": "text", "text": filler}]}});
    writeln!(file, "{event}").unwrap();
  }
}

#[tokio::test]
async fn a_second_turn_reads_only_what_the_log_gained() {
  let scene = Scene::new().await;
  grow(&scene, "long", 1_000_000);
  let meta = scene.meta().await;
  let store = &scene.features.store;
  select_for_turn(&scene.features, &meta, TURN, false).unwrap();
  let first = store.window_read_bytes();
  assert!(first > 900_000, "{first}");

  grow(&scene, "turn", 40_000);
  select_for_turn(&scene.features, &meta, TURN, false).unwrap();
  let second = store.window_read_bytes() - first;
  assert!(second < 60_000, "{second}");
}

/// Give the session `count` closed worker children, written straight to disk, and return their files.
async fn close_children(scene: &Scene, count: usize) -> Vec<PathBuf> {
  let child = test_fixtures::dispatched_worker_session(
    &scene.features,
    &scene.session_id,
    "child",
    "closed-child",
    "/synthetic/repo",
  )
  .await;
  let store = &scene.features.store;
  let template = fs::read_to_string(store.metadata_path(&child.id)).unwrap();
  let mut files = Vec::new();
  for index in 0..count {
    let id = format!("closed-{index:04}");
    let log = store.chat_events_path(&id);
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    fs::write(store.metadata_path(&id), template.replace(child.id.as_str(), &id)).unwrap();
    fs::write(&log, "{\"id\": \"c\", \"type\": \"task_closed\", \"outcome\": \"completed\"}\n")
      .unwrap();
    files.extend([store.metadata_path(&id), log]);
  }
  files
}

#[tokio::test]
async fn a_second_turn_opens_no_file_of_a_closed_child() {
  let scene = Scene::new().await;
  let files = close_children(&scene, 50).await;
  let features = open(&scene.checkout);
  let meta = scene.meta().await;
  let first = select_for_turn(&features, &meta, TURN, false).unwrap().text;
  for file in &files {
    fs::set_permissions(file, Permissions::from_mode(0o0)).unwrap();
  }
  assert!(fs::read(&files[0]).is_err(), "the test needs a user that permissions bind");
  assert_eq!(select_for_turn(&features, &meta, TURN, false).unwrap().text, first);
}

/// Prints each step's time and the log bytes the window read walked, on a 200 MB conversation with an archive and 2,000
/// closed children. Run by name with `--ignored --nocapture`.
#[tokio::test]
#[ignore = "integration"]
async fn measure_the_steps_of_a_long_conversation() {
  let scene = Scene::new().await;
  close_children(&scene, 2000).await;
  let store = &scene.features.store;
  grow(&scene, "old", 100_000_000);
  let cutoff = UtcDateTime::now();
  store.archive_events_before(&scene.session_id, cutoff).await.unwrap().unwrap();
  grow(&scene, "new", 100_000_000);
  let features = open(&scene.checkout);
  let meta = scene.meta().await;
  let catalog = scan(&features).unwrap();
  for turn in ["first", "second"] {
    let at = Instant::now();
    scan(&features).unwrap();
    let scanned = at.elapsed();
    let at = Instant::now();
    signals_text(&features, &meta, TURN).unwrap();
    let signals = at.elapsed();
    let before = features.store.window_read_bytes();
    let at = Instant::now();
    recorded(&features, &meta, &catalog).unwrap();
    println!(
      "{turn}: scan={scanned:?} signals={signals:?} recorded={:?} walked={}",
      at.elapsed(),
      features.store.window_read_bytes() - before
    );
    grow(&scene, turn, 40_000);
  }
}

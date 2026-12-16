//! The pending-wake turn-end check against the cron feature's bound scheduled tasks. Each test writes task files into the
//! home's `config.d/cron.d` and the check reads them through the cron loader and the scheduler's next-fire code, as the
//! server does. The sessions are seeded as metadata files only; no schedule field is written by hand.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use charliebot_services::child_env::Env;
use charliebot_services::turn::{CheckResult, TurnInput};
use charliebot_services::{FeatureContext, RuntimeHooks, test_home};
use charliebot_store::control_events::{ACTOR_USER, archived_close_event};
use charliebot_store::metadata::{SessionMetadata, TaskProfile};
use charliebot_web_reply::pending_wake::check_pending_wake;
use charliebot_wiring::LateObjects;
use serde_json::json;
use tempfile::TempDir;

mod support;
use support::fill_late;

/// A synthetic home with the cron feature registered, and the startup state the cron loader and the pending-trigger
/// count read: the repo root the task files' prompts resolve under, and the trigger manager.
struct Home {
  _dir: TempDir,
  home: PathBuf,
  features: Arc<FeatureContext>,
}

impl Home {
  fn new() -> Home {
    let dir = tempfile::tempdir().expect("a temporary directory is available");
    let home = dir.path().join("home");
    let repo = dir.path().join("repo");
    fs::create_dir_all(home.join("config.d/cron.d")).expect("the cron directory");
    fs::create_dir_all(repo.join("prompts")).expect("the prompts directory");
    fs::write(repo.join("prompts/synthetic.md"), "Synthetic prompt\n").expect("the prompt file");

    let late = LateObjects::default();
    let mut registry = RuntimeHooks::new();
    registry
      .install_package("features.cron", |hooks| charliebot_cron::register(hooks, &late.tasks))
      .expect("the cron package registers");
    let features = test_home::features_at(&home, &repo, Env::new(), Arc::new(registry));
    fill_late(&features, &late);
    Home { _dir: dir, home, features }
  }

  /// Seeds one open manager session `id` under `parent`, with the metadata file the store reads.
  fn seed_manager(&self, id: &str, parent: Option<&str>) {
    let mut metadata = SessionMetadata::new(id, id, TaskProfile::Manager);
    metadata.backend = "synthetic-web".to_string();
    metadata.task_parent_id = parent.map(str::to_string);
    let path = self.features.store.metadata_path(id);
    fs::create_dir_all(path.parent().expect("a session directory")).expect("the session directory");
    fs::write(path, metadata.to_json_string(&self.features.hooks.metadata_slots(), true))
      .expect("the metadata");
  }

  /// Writes the task file `name` in the home's cron directory: a master task on a synthetic prompt, bound to
  /// `session_id`, enabled or not.
  fn write_task(&self, name: &str, session_id: &str, enabled: bool) {
    let text = format!(
      "cron: \"0 9 * * *\"\ntimezone: UTC\nmode: master\nprompt_file: prompts/synthetic.md\nenabled: {enabled}\n\
       session_id: {session_id}\n"
    );
    self.write_raw_task(name, &text);
  }

  fn write_raw_task(&self, name: &str, text: &str) {
    fs::write(self.home.join("config.d/cron.d").join(format!("{name}.yaml")), text)
      .expect("the task file");
  }

  /// Writes the history file of `session_id` with `text`, the lines the store folds for that session.
  fn write_history(&self, session_id: &str, text: &str) {
    let history = self.features.store.chat_events_path(session_id);
    fs::create_dir_all(history.parent().expect("the history has a directory"))
      .expect("the data directory");
    fs::write(&history, text).expect("the history writes");
  }

  /// Archives the task of `session_id` with its lifecycle fact, as a user's archive does. The scheduler reads that task
  /// state to skip each fire of a bound session, so the bound task holds no fire after this.
  async fn archive_task(&self, session_id: &str) {
    let guard = self.features.store.control_lock().await;
    let event = archived_close_event(
      session_id,
      "synthetic-archive",
      "archived by the user",
      None,
      None,
      None,
      ACTOR_USER,
      &[],
      &[],
    );
    self
      .features
      .store
      .append_control_fact(&guard, session_id, event)
      .await
      .expect("the archive fact appends");
    drop(guard);
    self.features.store.invalidate_tree_index();
  }

  /// The check's answer for one web turn of `session_id`, the turn that ends with no Waiting on you item.
  async fn answer(&self, session_id: &str) -> CheckResult {
    check_pending_wake(&self.features, &web_turn(session_id)).await.expect("the check answers")
  }
}

/// A web turn with no Waiting on you item, whose only event is the user message it answers.
fn web_turn(session_id: &str) -> TurnInput {
  TurnInput {
    session_id: session_id.to_string(),
    run_id: "synthetic-run".to_string(),
    colleague_read_only: false,
    parent_approved: false,
    exit_code: 0,
    continuation_failed: false,
    status: json!({"goal": "a goal", "waiting": []}),
    status_checked_at: None,
    status_checks: true,
    last_input_provenance: None,
    turn: vec![
      json!({"type": "user", "id": "u1", "content": "go on", "received_at": "2026-11-19T10:00:00Z"}),
    ],
  }
}

/// A history line with one user message, the smallest history a fold reads.
const USER_LINE: &str = "{\"id\":\"u1\",\"type\":\"user\",\"content\":\"go on\",\"received_at\":\"2026-11-19T10:00:00Z\"}\n";

/// A history line that closes its task as completed.
const CLOSE_LINE: &str = "{\"id\":\"close-1\",\"type\":\"task_closed\",\"request_id\":\"close-1\",\"outcome\":\"completed\"}\n";

/// A history line whose import lists a pending input with no stable id, which the full fold rejects.
const MALFORMED_IMPORT_LINE: &str =
  "{\"id\":\"bad-import\",\"type\":\"task_imported\",\"pending_inputs\":[{}]}\n";

fn is_pass(result: &CheckResult) -> bool {
  matches!(result, CheckResult::Pass)
}

fn is_block(result: &CheckResult) -> bool {
  matches!(result, CheckResult::Block(_))
}

#[tokio::test]
async fn an_enabled_task_bound_to_the_session_passes() {
  let home = Home::new();
  home.seed_manager("root", None);
  home.write_task("bound-task", "root", true);
  let result = home.answer("root").await;
  assert!(is_pass(&result), "{result:?}");
}

#[tokio::test]
async fn a_disabled_task_bound_to_the_session_blocks() {
  let home = Home::new();
  home.seed_manager("root", None);
  home.write_task("bound-task", "root", false);
  let result = home.answer("root").await;
  assert!(is_block(&result), "{result:?}");
}

#[tokio::test]
async fn an_enabled_task_bound_to_an_open_child_passes_the_parent_turn() {
  let home = Home::new();
  home.seed_manager("root", None);
  home.seed_manager("child", Some("root"));
  home.write_task("child-task", "child", true);
  let result = home.answer("root").await;
  assert!(is_pass(&result), "{result:?}");
}

#[tokio::test]
async fn a_task_bound_to_an_archived_session_blocks() {
  let home = Home::new();
  home.seed_manager("root", None);
  home.write_task("bound-task", "root", true);
  home.archive_task("root").await;
  let result = home.answer("root").await;
  assert!(is_block(&result), "{result:?}");
}

#[tokio::test]
async fn a_malformed_task_file_holds_no_wake_and_blocks() {
  let home = Home::new();
  home.seed_manager("root", None);
  home.write_raw_task("broken-task", "cron: [unclosed\nsession_id: root\n");
  let result = home.answer("root").await;
  assert!(is_block(&result), "{result:?}");
}

/// A malformed import in a bound session's history leaves the session open, as the subtree walk reads it: the open read
/// takes no import, so the check passes. The full fold still fails on that history.
#[tokio::test]
async fn a_malformed_bound_session_history_holds_the_wake_as_the_subtree_walk_reads_it() {
  let home = Home::new();
  home.seed_manager("root", None);
  home.write_task("bound-task", "root", true);
  home.write_history("root", MALFORMED_IMPORT_LINE);
  let error =
    home.features.store.task_state("root").expect_err("the malformed task fold still fails");
  assert!(error.to_string().contains("without a stable input_id"), "{error}");
  let result = home.answer("root").await;
  assert!(is_pass(&result), "{result:?}");
}

/// The same rule for a bound child: its malformed import leaves it open, so the parent's turn passes on its task.
#[tokio::test]
async fn a_malformed_bound_child_history_holds_the_parent_wake() {
  let home = Home::new();
  home.seed_manager("root", None);
  home.seed_manager("child", Some("root"));
  home.write_task("child-task", "child", true);
  home.write_history("child", MALFORMED_IMPORT_LINE);
  let result = home.answer("root").await;
  assert!(is_pass(&result), "{result:?}");
}

/// A check folds no bound session's history. The bound-fire read names each bound session from its task file, so the
/// four sessions here, each holding a history a full fold would read, cost the check no fold.
#[tokio::test]
async fn a_check_folds_no_bound_session_history() {
  let home = Home::new();
  home.seed_manager("root", None);
  for index in 0..4 {
    let session = format!("bound-{index}");
    home.seed_manager(&session, None);
    home.write_history(&session, USER_LINE);
    home.write_task(&format!("bound-task-{index}"), &session, true);
  }
  let folds = home.features.store.history_work().node_state_full_folds;
  let result = home.answer("root").await;
  assert!(is_block(&result), "{result:?}");
  assert_eq!(
    home.features.store.history_work().node_state_full_folds,
    folds,
    "the check folded a bound session's history"
  );
}

/// A closed session holds no wake, whether the check reads it as the checked session or as a child. The bound-fire read
/// names a bound session whatever its state, so the check tests the state of each session it holds.
#[tokio::test]
async fn a_closed_bound_session_holds_no_wake() {
  let closed_checked = Home::new();
  closed_checked.seed_manager("root", None);
  closed_checked.write_task("bound-task", "root", true);
  closed_checked.write_history("root", CLOSE_LINE);
  let result = closed_checked.answer("root").await;
  assert!(is_block(&result), "the closed checked session: {result:?}");

  let closed_child = Home::new();
  closed_child.seed_manager("root", None);
  closed_child.seed_manager("child", Some("root"));
  closed_child.write_task("child-task", "child", true);
  closed_child.write_history("child", CLOSE_LINE);
  let result = closed_child.answer("root").await;
  assert!(is_block(&result), "the closed child: {result:?}");
}

/// The check's time for a turn that leaves no wake under 45 open children: the whole subtree is read, and the entry must
/// answer within 2 s. A task bound to a session outside the subtree keeps the cron read live without a wake. Run with
/// `--ignored --nocapture` to see the timings.
#[tokio::test]
#[ignore = "integration"]
async fn a_turn_with_45_open_children_answers_within_two_seconds() {
  let home = Home::new();
  home.seed_manager("root", None);
  for index in 0..45 {
    home.seed_manager(&format!("child-{index:02}"), Some("root"));
  }
  home.seed_manager("elsewhere", None);
  home.write_task("bound-elsewhere", "elsewhere", true);
  let mut timings = Vec::new();
  for _ in 0..5 {
    let started = Instant::now();
    let result = home.answer("root").await;
    timings.push(started.elapsed());
    assert!(is_block(&result), "{result:?}");
  }
  let longest = timings.iter().max().copied().unwrap_or_default();
  eprintln!("pending-wake entry, 45 open children: {timings:?}");
  assert!(longest < Duration::from_secs(2), "the entry took {longest:?}");
}

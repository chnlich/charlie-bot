//! The TTL archive policy: scanner deadlines, unfinished-work gates, self-archive refusal, and field validation.

use std::fs;
use std::sync::Arc;

use charliebot_core::event_types;
use charliebot_core::run_token::RunTokenClaims;
use charliebot_services::caller_identity::CallerIdentity;
use charliebot_services::hooks::{BoundTask, FeatureContext};
use charliebot_services::{Late, RuntimeHooks, thread_origin};
use charliebot_store::control_events;
use charliebot_store::metadata::{SessionMetadata, TaskApprover, TaskProfile, UtcDateTime};
use charliebot_store::run_records::{RunOutcome, RunOutcomeKind, RunRecord};
use charliebot_store::trigger_files::{self, PendingTrigger, TriggerStatus};
use charliebot_store::{CreateTask, StoreError, TaskCaller};
use charliebot_tasks::archive_scanner;
use charliebot_tasks::completion::{ArchiveAuthority, CompletionEvidence, TaskCompletion};
use charliebot_tasks::dispatch::Dispatcher;
use charliebot_tasks::session_archive::{self, ArchiveMode, interleave, point};
use charliebot_tasks::task_runtime::TaskRuntime;
use charliebot_tasks::test_support::task_runtime_over;

use serde_json::{Map, Value, json};
use tempfile::TempDir;

/// The `bound_tasks` reader of this harness: one enabled task per `<task> <session id>` line of `bound_tasks` under
/// the home.
fn read_bound_tasks(features: &FeatureContext) -> anyhow::Result<Vec<BoundTask>> {
  let path = features.config.get()?.charliebot_home.join("bound_tasks");
  let lines = fs::read_to_string(path).unwrap_or_default();
  Ok(
    lines
      .lines()
      .filter_map(|line| line.split_once(' '))
      .map(|(task, session_id)| BoundTask { task: task.into(), session_id: session_id.into() })
      .collect(),
  )
}

/// A runtime stack over one temporary home, with the real metadata slot and config section registered.
struct Harness {
  home: Arc<TempDir>,
  ttl_minutes: u64,
  features: Arc<FeatureContext>,
  completion: Arc<TaskCompletion>,
  dispatcher: Arc<Dispatcher>,
  tasks: Arc<TaskRuntime>,
}

impl Harness {
  fn new(ttl_minutes: u64) -> Self {
    Self::open(Arc::new(tempfile::tempdir().expect("temporary home")), ttl_minutes)
  }

  /// The same home opened again, as a server restart does: every fact comes back from the files it left.
  fn restart(self) -> Self {
    let Self { home, ttl_minutes, features, completion, dispatcher, tasks } = self;
    drop((features, completion, dispatcher, tasks));
    Self::open(home, ttl_minutes)
  }

  fn open(home: Arc<TempDir>, ttl_minutes: u64) -> Self {
    let config = format!("session_archive:\n  ttl_minutes: {ttl_minutes}\n");
    fs::write(home.path().join("config.yaml"), config).expect("config writes");
    let late = Late::default();
    let mut registry = RuntimeHooks::new();
    charliebot_tasks::test_support::empty_memory::register(&mut registry)
      .expect("the memory entries reader registers");
    charliebot_tasks::test_support::plan_registry::register(&mut registry)
      .expect("the the plan registry reader registers");
    registry
      .install_package("runtime.tasks", |hooks| charliebot_tasks::register(hooks, &late))
      .expect("runtime tasks register");
    registry.bound_tasks(read_bound_tasks).expect("the bound tasks reader registers");
    registry
      .install_package("features.web_reply", charliebot_web_reply::register)
      .expect("the web reply package registers");
    registry
      .install_package("test.thread_origin", |registry| {
        registry.metadata_slot(charliebot_core::metadata_slot::MetadataSlot {
          owner: "slack",
          on: charliebot_core::metadata_slot::MetadataFile::Session,
          after: None,
          fields: vec![charliebot_core::metadata_slot::SlotField {
            name: "slack_origin",
            default: Value::Null,
          }],
        })?;
        registry.thread_origin_field("slack", "slack_origin")
      })
      .expect("the test thread origin registers");
    let features = charliebot_services::test_home::features_over(home.path(), Arc::new(registry));
    let tasks = task_runtime_over(features);
    late.set(Arc::clone(&tasks));
    Self {
      home,
      ttl_minutes,
      features: Arc::clone(&tasks.features),
      completion: Arc::clone(&tasks.completion),
      dispatcher: Arc::clone(&tasks.dispatch),
      tasks,
    }
  }

  /// Make the enabled task `task` the only one, bound to `session_id`.
  fn bind(&self, task: &str, session_id: &str) {
    let line = format!("{task} {session_id}\n");
    fs::write(self.home.path().join("bound_tasks"), line).expect("the binding writes");
  }

  async fn start_run(&self, session_id: &str, run_id: &str) {
    let guard = self.features.store.control_lock().await;
    self
      .features
      .store
      .register_run_locked(&guard, session_id, live_run(session_id, run_id), None)
      .await
      .expect("the run registers");
  }

  /// Record `run_id` as succeeded without the dispatcher's end-of-run work.
  async fn end_run(&self, session_id: &str, run_id: &str) {
    let guard = self.features.store.control_lock().await;
    let outcome = RunOutcome::new(RunOutcomeKind::Success);
    self
      .features
      .store
      .record_finish_locked(&guard, session_id, run_id, outcome)
      .await
      .expect("the run finishes");
  }

  async fn create_manager(
    &self,
    request_id: &str,
    parent: Option<&str>,
    slots: Map<String, Value>,
  ) -> SessionMetadata {
    self
      .features
      .store
      .create_task(
        CreateTask {
          request_id: request_id.to_string(),
          task_parent_id: parent.map(str::to_string),
          profile: TaskProfile::Manager,
          task: None,
          name: Some(request_id.to_string()),
          backend: Some("synthetic".to_string()),
          group: None,
          session_id: None,
        },
        TaskCaller::System,
        slots,
      )
      .await
      .expect("the manager task is created")
  }

  async fn create_ttl(&self, request_id: &str, inbound_at: UtcDateTime) -> SessionMetadata {
    self
      .create_manager(
        request_id,
        None,
        session_archive::create_slot_values("ttl", Some(inbound_at)).unwrap(),
      )
      .await
  }

  async fn finish_run_at(&self, session_id: &str, run_id: &str, ended_at: UtcDateTime) {
    let guard = self.features.store.control_lock().await;
    self
      .features
      .store
      .register_run_locked(&guard, session_id, run_record(session_id, run_id), None)
      .await
      .expect("the run registers");
    let mut outcome = RunOutcome::new(RunOutcomeKind::Success);
    outcome.ended_at = Some(ended_at);
    self
      .features
      .store
      .record_finish_locked(&guard, session_id, run_id, outcome)
      .await
      .expect("the run finishes");
  }

  async fn state(&self, session_id: &str) -> String {
    self.features.store.task_state(session_id).expect("the task state reads")
  }
}

fn hours_ago(hours: i64) -> UtcDateTime {
  minutes_ago(hours * 60)
}

fn minutes_ago(minutes: i64) -> UtcDateTime {
  UtcDateTime::from(UtcDateTime::now().into_inner() - time::Duration::minutes(minutes))
}

fn run_record(session_id: &str, run_id: &str) -> RunRecord {
  serde_json::from_value(json!({
    "id": run_id,
    "session_id": session_id,
    "kind": "manager_turn",
    "input_event_ids": [],
    "started_at": UtcDateTime::now().to_str(),
  }))
  .expect("the run record deserializes")
}

fn live_run(session_id: &str, run_id: &str) -> RunRecord {
  let mut run = run_record(session_id, run_id);
  run.pid = Some(std::process::id());
  run.pid_start = Some(
    charliebot_core::proc_identity::read_pid_stat(std::process::id())
      .expect("the test process exists")
      .pid_start,
  );
  run
}

fn evidence() -> CompletionEvidence {
  CompletionEvidence {
    summary: "done".to_string(),
    result_refs: vec!["run:run-1".to_string()],
    run_ids: vec!["run-1".to_string()],
    review_run_ids: vec![],
    landing: None,
    user_finished: false,
  }
}

fn agent(session_id: &str, run_id: &str) -> CallerIdentity {
  CallerIdentity::Agent {
    claims: RunTokenClaims {
      session_id: session_id.to_string(),
      run_id: run_id.to_string(),
      agent: "synthetic".into(),
    },
  }
}

#[tokio::test]
async fn scanner_archives_a_due_idle_ttl_session_as_the_server() {
  let h = Harness::new(60);
  let session = h.create_ttl("ttl-due", hours_ago(2)).await;

  let archived = archive_scanner::scan_once(&h.tasks).await.expect("the scanner round completes");

  assert_eq!(archived, 1);
  assert_eq!(h.state(&session.id).await, "archived");
  let close = h
    .features
    .store
    .load_all_facts(&session.id)
    .unwrap()
    .into_iter()
    .find(|event| event["type"] == "task_closed")
    .expect("the close fact exists");
  assert_eq!(close["actor"], "server");
  assert!(close["request_id"].as_str().unwrap().starts_with("ttl-archive-"), "{close:?}");
}

#[tokio::test]
async fn scanner_reads_the_later_of_inbound_time_and_subtree_run_end() {
  let h = Harness::new(60);
  let session = h.create_ttl("ttl-run-clock", hours_ago(2)).await;
  h.finish_run_at(&session.id, "run-1", minutes_ago(30)).await;

  assert_eq!(archive_scanner::scan_once(&h.tasks).await.unwrap(), 0);
  assert_eq!(h.state(&session.id).await, "open");

  let later = h.create_ttl("ttl-trigger-fired-clock", hours_ago(2)).await;
  h.finish_run_at(&later.id, "run-1", hours_ago(2)).await;
  assert_eq!(archive_scanner::scan_once(&h.tasks).await.unwrap(), 1);
  assert_eq!(h.state(&later.id).await, "archived");
}

#[tokio::test]
async fn unfinished_subtree_work_defers_every_due_ttl_archive() {
  let h = Harness::new(60);
  let pending_trigger = h.create_ttl("ttl-pending-trigger", hours_ago(2)).await;
  let trigger = PendingTrigger {
    id: trigger_files::fresh_uuid(),
    session_id: pending_trigger.id.clone(),
    fire_at: UtcDateTime::now(),
    message: "wait".to_string(),
    created_at: UtcDateTime::now(),
    status: TriggerStatus::Pending,
    fired_at: None,
    watch_targets: vec![],
    fire_reason: None,
    renewed_at: Vec::new(),
  };
  trigger_files::write_trigger(&h.features.store.session_dir(&pending_trigger.id), &trigger)
    .unwrap();

  let queued = h.create_ttl("ttl-queued-input", hours_ago(2)).await;
  h.dispatcher
    .admit_input(
      &queued.id,
      event_types::AGENT_MESSAGE,
      "queued",
      "agent",
      json!({"input_id": "queued-input"}),
    )
    .await
    .unwrap();

  let running = h.create_ttl("ttl-running-run", hours_ago(2)).await;
  let guard = h.features.store.control_lock().await;
  h.features
    .store
    .register_run_locked(&guard, &running.id, live_run(&running.id, "live-run"), None)
    .await
    .unwrap();
  drop(guard);

  let parent = h.create_ttl("ttl-open-child", hours_ago(2)).await;
  h.create_manager("open-child", Some(&parent.id), Map::new()).await;

  assert_eq!(archive_scanner::scan_once(&h.tasks).await.unwrap(), 0);
  for session in [&pending_trigger.id, &queued.id, &running.id, &parent.id] {
    assert_eq!(h.state(session).await, "open", "{session}");
  }
}

#[tokio::test]
async fn a_ttl_manager_cannot_archive_itself_and_a_saved_close_request_stays_inert() {
  let h = Harness::new(60);
  let session = h
    .create_manager(
      "ttl-self-refusal",
      None,
      session_archive::create_slot_values("ttl", Some(hours_ago(2))).unwrap(),
    )
    .await;
  let guard = h.features.store.control_lock().await;
  h.features
    .store
    .register_run_locked(&guard, &session.id, live_run(&session.id, "run-1"), None)
    .await
    .unwrap();
  drop(guard);

  let result = h
    .completion
    .archive_task(&session.id, "self-archive", &evidence(), &agent(&session.id, "run-1"), false)
    .await;
  assert!(matches!(result, Err(StoreError::Conflict(_))), "{result:?}");
  assert_eq!(h.state(&session.id).await, "open");

  let saved = h.create_manager("ttl-close-request", None, Map::new()).await;
  let guard = h.features.store.control_lock().await;
  h.features
    .store
    .register_run_locked(&guard, &saved.id, live_run(&saved.id, "run-1"), None)
    .await
    .unwrap();
  drop(guard);
  let (status, _) = h
    .completion
    .archive_task(&saved.id, "self-before-ttl", &evidence(), &agent(&saved.id, "run-1"), false)
    .await
    .expect("self mode stores the close request");
  assert_eq!(status, 202);
  session_archive::write_fields(&h.features.store, &saved.id, "ttl", Some(hours_ago(2)))
    .await
    .unwrap();
  h.dispatcher
    .finish_run(&saved.id, "run-1", RunOutcome::new(RunOutcomeKind::Success))
    .await
    .unwrap();

  assert_eq!(
    h.state(&saved.id).await,
    "open",
    "the ttl mode leaves saved close requests incomplete"
  );
}

#[tokio::test]
async fn validation_boundaries_refuse_bad_modes_and_surface_corrupt_reads() {
  let h = Harness::new(60);
  assert!(session_archive::create_slot_values("forever", Some(hours_ago(1))).is_err());
  assert!(session_archive::create_slot_values("ttl", None).is_err());

  let session = h.create_manager("validation-target", None, Map::new()).await;
  assert!(
    session_archive::write_fields(&h.features.store, &session.id, "forever", None).await.is_err()
  );
  let unchanged = h.features.store.load_task_meta(&session.id).await.unwrap();
  assert_eq!(session_archive::mode_of(&unchanged).unwrap(), ArchiveMode::SelfMode);

  let mut corrupt = unchanged.clone();
  corrupt.set_extra(session_archive::MODE_FIELD, json!("forever"));
  assert!(session_archive::mode_of(&corrupt).is_err());
  corrupt.set_extra(session_archive::MODE_FIELD, json!(7));
  assert!(session_archive::mode_of(&corrupt).is_err());
  corrupt.set_extra(session_archive::MODE_FIELD, json!("ttl"));
  corrupt.set_extra(session_archive::INBOUND_FIELD, json!("not a timestamp"));
  assert!(session_archive::inbound_at_of(&corrupt).is_err());
}

#[test]
fn metadata_without_the_slot_round_trips_the_archive_fields_for_rollback() {
  let mut meta = SessionMetadata::new("rollback", "rollback", TaskProfile::Manager);
  meta.set_extra(session_archive::MODE_FIELD, json!("ttl"));
  meta.set_extra(session_archive::INBOUND_FIELD, json!("2026-01-01T00:00:00Z"));

  let written = meta.to_json_string(&[], true);
  let read =
    SessionMetadata::from_json(&written, None).expect("metadata without the slot still reads");

  assert_eq!(read.extra(session_archive::MODE_FIELD), Some(&json!("ttl")));
  assert_eq!(read.extra(session_archive::INBOUND_FIELD), Some(&json!("2026-01-01T00:00:00Z")));
}

#[test]
fn the_registered_slot_exposes_self_as_the_default() {
  let slot = session_archive::metadata_slot();
  let fields: Map<String, Value> =
    slot.fields.into_iter().map(|field| (field.name.to_string(), field.default)).collect();
  assert_eq!(fields[session_archive::MODE_FIELD], json!("self"));
  assert_eq!(fields[session_archive::INBOUND_FIELD], Value::Null);
  assert_eq!(
    thread_origin::platform_of(&SessionMetadata::new("plain", "plain", TaskProfile::Manager)),
    None
  );
}

#[test]
fn session_archive_config_defaults_and_refuses_unknown_or_invalid_keys() {
  for (body, expected) in [("", 10_080), ("session_archive:\n  ttl_minutes: 5\n", 5)] {
    let home = tempfile::tempdir().unwrap();
    fs::write(home.path().join("config.yaml"), body).unwrap();
    let mut registry = RuntimeHooks::new();
    charliebot_tasks::test_support::empty_memory::register(&mut registry)
      .expect("the memory entries reader registers");
    registry
      .install_package("runtime.tasks", |hooks| {
        charliebot_tasks::register(hooks, &charliebot_services::Late::default())
      })
      .unwrap();
    let config = registry.load_config(home.path()).unwrap();
    assert_eq!(session_archive::ttl_minutes(&config), expected);
  }

  for body in ["session_archive:\n  unknown: 1\n", "session_archive:\n  ttl_minutes: seven\n"] {
    let home = tempfile::tempdir().unwrap();
    fs::write(home.path().join("config.yaml"), body).unwrap();
    let mut registry = RuntimeHooks::new();
    charliebot_tasks::test_support::empty_memory::register(&mut registry)
      .expect("the memory entries reader registers");
    registry
      .install_package("runtime.tasks", |hooks| {
        charliebot_tasks::register(hooks, &charliebot_services::Late::default())
      })
      .unwrap();
    assert!(registry.load_config(home.path()).is_err(), "{body}");
  }
}

/// The change a test makes inside the archive's final control lock, after its pre-check passed.
#[derive(Clone, Copy, Debug)]
enum FinalChange {
  Mode,
  Deadline,
  Blocker,
}

fn ttl_slots(inbound_at: UtcDateTime) -> Map<String, Value> {
  session_archive::create_slot_values("ttl", Some(inbound_at)).unwrap()
}

fn task_closed_count(h: &Harness, session_id: &str) -> usize {
  h.features
    .store
    .load_all_facts(session_id)
    .unwrap()
    .iter()
    .filter(|event| event["type"] == "task_closed")
    .count()
}

async fn register_live(h: &Harness, session_id: &str, run_id: &str) {
  let guard = h.features.store.control_lock().await;
  h.features
    .store
    .register_run_locked(&guard, session_id, live_run(session_id, run_id), None)
    .await
    .unwrap();
}

async fn finish_run_at_locked(h: &Harness, session_id: &str, run_id: &str, ended_at: UtcDateTime) {
  let guard = h.features.store.control_lock().await;
  let mut outcome = RunOutcome::new(RunOutcomeKind::Success);
  outcome.ended_at = Some(ended_at);
  h.features
    .store
    .record_finish_locked(&guard, session_id, run_id, outcome)
    .await
    .expect("the run finishes");
}

#[tokio::test]
async fn a_run_past_the_ttl_keeps_its_session_open_and_its_end_restarts_the_clock() {
  let h = Harness::new(60);
  let session = h.create_ttl("ttl-long-run", hours_ago(3)).await;
  register_live(&h, &session.id, "long-run").await;

  assert_eq!(archive_scanner::scan_once(&h.tasks).await.unwrap(), 0);
  assert_eq!(h.state(&session.id).await, "open", "a live run past the ttl blocks the archive");

  finish_run_at_locked(&h, &session.id, "long-run", minutes_ago(30)).await;
  assert_eq!(archive_scanner::scan_once(&h.tasks).await.unwrap(), 0);
  assert_eq!(h.state(&session.id).await, "open", "the run end restarts the ttl clock");
}

#[tokio::test]
async fn a_change_inside_the_final_lock_writes_no_close_fact() {
  for change in [FinalChange::Mode, FinalChange::Deadline, FinalChange::Blocker] {
    let h = Harness::new(60);
    let session = h.create_ttl(&format!("ttl-final-{change:?}"), hours_ago(2)).await;
    let (store, id) = (Arc::clone(&h.features.store), session.id.clone());
    interleave::hold_locked(point::ARCHIVE_IN_COMMIT, &session.id, move |guard| {
      Box::pin(async move {
        match change {
          FinalChange::Mode => {
            session_archive::write_fields_locked(&store, guard, &id, "self", None).await.unwrap();
          }
          FinalChange::Deadline => {
            session_archive::write_inbound_locked(&store, guard, &id, UtcDateTime::now())
              .await
              .unwrap();
          }
          FinalChange::Blocker => {
            store.register_run_locked(guard, &id, live_run(&id, "late-run"), None).await.unwrap();
          }
        }
      })
    });

    assert_eq!(archive_scanner::scan_once(&h.tasks).await.unwrap(), 0, "{change:?}");
    assert_eq!(h.state(&session.id).await, "open", "{change:?}");
    assert_eq!(task_closed_count(&h, &session.id), 0, "{change:?}");
  }
}

#[tokio::test]
async fn a_queued_input_and_the_commit_gate_race_both_ways() {
  // Input first: the commit gate reads the queued input under the final lock and defers the archive.
  let h = Harness::new(60);
  let session = h.create_ttl("ttl-input-first", hours_ago(2)).await;
  let (dispatcher, id) = (Arc::clone(&h.dispatcher), session.id.clone());
  interleave::hold(point::ARCHIVE_BEFORE_COMMIT, &session.id, move || {
    Box::pin(async move {
      dispatcher
        .admit_input(
          &id,
          event_types::AGENT_MESSAGE,
          "queued",
          "agent",
          json!({"input_id": "queued-input"}),
        )
        .await
        .unwrap();
    })
  });
  assert_eq!(archive_scanner::scan_once(&h.tasks).await.unwrap(), 0);
  assert_eq!(h.state(&session.id).await, "open");
  assert_eq!(h.dispatcher.pending_inputs(&session.id).unwrap().len(), 1);

  // Archive first: the archive commits, and the input admission rechecks the archived state under the lock.
  let h = Harness::new(60);
  let session = h.create_ttl("ttl-archive-first", hours_ago(2)).await;
  let (tasks, id) = (Arc::clone(&h.tasks), session.id.clone());
  interleave::hold(point::INPUT_BEFORE_ADMISSION, &session.id, move || {
    Box::pin(async move {
      assert_eq!(archive_scanner::scan_once(&tasks).await.unwrap(), 1);
    })
  });
  let result = h
    .dispatcher
    .admit_input(
      &id,
      event_types::AGENT_MESSAGE,
      "late",
      "agent",
      json!({"input_id": "late-input"}),
    )
    .await;
  assert!(matches!(result, Err(StoreError::Archived(_))), "{result:?}");
  assert_eq!(h.state(&session.id).await, "archived");
  assert!(h.dispatcher.pending_inputs(&session.id).unwrap().is_empty());
}

#[tokio::test]
async fn a_restarted_server_recomputes_the_same_mode_inbound_time_and_deadline() {
  let h = Harness::new(60);
  let session = h.create_ttl("ttl-restart", hours_ago(3)).await;
  h.finish_run_at(&session.id, "run-1", minutes_ago(30)).await;
  let before = h.features.store.load_task_meta(&session.id).await.unwrap();
  let inbound_before = session_archive::inbound_at_of(&before).unwrap();
  let activity_before =
    session_archive::latest_activity(&h.features.store, std::slice::from_ref(&session.id))
      .await
      .unwrap();

  let h = h.restart();

  let after = h.features.store.load_task_meta(&session.id).await.unwrap();
  assert_eq!(session_archive::mode_of(&after).unwrap(), ArchiveMode::Ttl);
  assert_eq!(session_archive::inbound_at_of(&after).unwrap(), inbound_before);
  assert_eq!(
    session_archive::latest_activity(&h.features.store, std::slice::from_ref(&session.id))
      .await
      .unwrap(),
    activity_before
  );
  assert_eq!(archive_scanner::scan_once(&h.tasks).await.unwrap(), 0);
  assert_eq!(h.state(&session.id).await, "open");
}

#[tokio::test]
async fn a_crash_after_the_inbound_write_keeps_the_deadline_on_the_persisted_clock() {
  let h = Harness::new(60);
  let session = h.create_ttl("ttl-crash-before-rearm", hours_ago(3)).await;
  // The follow admission wrote its inbound time, then the process died before it armed the trigger.
  let guard = h.features.store.control_lock().await;
  session_archive::write_inbound_locked(&h.features.store, &guard, &session.id, UtcDateTime::now())
    .await
    .unwrap();
  drop(guard);

  let h = h.restart();

  assert_eq!(archive_scanner::scan_once(&h.tasks).await.unwrap(), 0);
  assert_eq!(h.state(&session.id).await, "open", "the persisted inbound time moves the deadline");
}

#[tokio::test]
async fn a_thread_manager_and_a_web_manager_follow_the_same_ttl_policy() {
  let h = Harness::new(60);
  let web = h.create_manager("web-ttl", None, ttl_slots(hours_ago(2))).await;
  let mut thread_slots = ttl_slots(hours_ago(2));
  thread_slots.insert("slack_origin".to_string(), json!({"channel_id": "c1", "thread_ts": "t1"}));
  let thread = h.create_manager("thread-ttl", None, thread_slots).await;

  for session in [&web, &thread] {
    register_live(&h, &session.id, "run-1").await;
    let result = h
      .completion
      .archive_task(&session.id, "self-archive", &evidence(), &agent(&session.id, "run-1"), false)
      .await;
    assert!(matches!(result, Err(StoreError::Conflict(_))), "{} {result:?}", session.id);
  }
  assert_eq!(archive_scanner::scan_once(&h.tasks).await.unwrap(), 0);

  for session in [&web, &thread] {
    finish_run_at_locked(&h, &session.id, "run-1", hours_ago(2)).await;
  }
  assert_eq!(archive_scanner::scan_once(&h.tasks).await.unwrap(), 2);
  assert_eq!(h.state(&web.id).await, "archived");
  assert_eq!(h.state(&thread.id).await, "archived");
}

#[tokio::test]
async fn a_bound_session_refuses_its_own_archive_request_and_stays_open_to_the_user() {
  let h = Harness::new(60);
  let session = h.create_manager("bound-own", None, Map::new()).await;
  h.start_run(&session.id, "run-1").await;
  h.bind("nightly-sweep", &session.id);

  let refused = h
    .completion
    .archive_task(&session.id, "self-archive", &evidence(), &agent(&session.id, "run-1"), false)
    .await;

  let Err(StoreError::Conflict(blockers)) = refused else { panic!("{refused:?}") };
  assert!(blockers.iter().any(|blocker| blocker.contains("'nightly-sweep'")), "{blockers:?}");
  h.end_run(&session.id, "run-1").await;
  let user = CallerIdentity::Operator { session_id: None };
  h.completion
    .archive_task(&session.id, "user-archive", &evidence(), &user, false)
    .await
    .expect("the user archives a bound session");
  assert_eq!(h.state(&session.id).await, "archived");
}

#[tokio::test]
async fn an_accepted_archive_request_does_not_close_a_session_bound_since() {
  let h = Harness::new(60);
  let session = h.create_manager("bound-later", None, Map::new()).await;
  h.start_run(&session.id, "run-1").await;
  let (status, _) = h
    .completion
    .archive_task(&session.id, "self-archive", &evidence(), &agent(&session.id, "run-1"), false)
    .await
    .expect("an unbound session accepts the request");
  assert_eq!(status, 202);
  h.bind("nightly-sweep", &session.id);

  h.end_run(&session.id, "run-1").await;
  let blockers = h.completion.recheck_close_requests(&session.id, "run-1").await;

  assert_eq!(h.state(&session.id).await, "open", "{blockers:?}");
}

#[tokio::test]
async fn the_scanner_defers_a_due_ttl_subtree_that_holds_a_bound_session() {
  let h = Harness::new(60);
  let parent = h.create_ttl("ttl-bound-parent", hours_ago(2)).await;
  let child = h.create_manager("ttl-bound-child", Some(&parent.id), Map::new()).await;
  h.features
    .store
    .append_control_fact(
      &h.features.store.control_lock().await,
      &child.id,
      charliebot_store::control_events::archived_close_event(
        &child.id,
        "child-archive",
        "archived by the user",
        None,
        None,
        None,
        charliebot_store::control_events::ACTOR_USER,
        &[],
        &[],
      ),
    )
    .await
    .unwrap();
  h.features.store.invalidate_tree_index();
  h.bind("nightly-sweep", &child.id);

  assert_eq!(archive_scanner::scan_once(&h.tasks).await.unwrap(), 0);
  assert_eq!(h.state(&parent.id).await, "open");
}

#[tokio::test]
async fn an_agent_cancel_of_a_bound_child_manager_is_refused_and_the_other_cancels_go_through() {
  let h = Harness::new(60);
  let parent = h.create_manager("cancel-parent", None, Map::new()).await;
  let bound = h.create_manager("cancel-bound", Some(&parent.id), Map::new()).await;
  let unbound = h.create_manager("cancel-unbound", Some(&parent.id), Map::new()).await;
  h.start_run(&parent.id, "run-1").await;
  let caller = agent(&parent.id, "run-1");
  h.bind("nightly-sweep", &bound.id);

  let refused = h.completion.cancel_task(&bound.id, "agent-cancel", "obsolete", &caller).await;

  let Err(StoreError::Conflict(blockers)) = refused else { panic!("{refused:?}") };
  assert!(blockers.iter().any(|blocker| blocker.contains("'nightly-sweep'")), "{blockers:?}");
  assert_eq!(h.state(&bound.id).await, "open");

  h.completion
    .cancel_task(&unbound.id, "unbound-cancel", "obsolete", &caller)
    .await
    .expect("an agent cancels an unbound child");
  assert_ne!(h.state(&unbound.id).await, "open");

  // A disabled task leaves the reader's answer.
  fs::remove_file(h.home.path().join("bound_tasks")).expect("the binding is removed");
  h.completion
    .cancel_task(&bound.id, "after-disable", "obsolete", &caller)
    .await
    .expect("an agent cancels after the task is disabled");
  assert_ne!(h.state(&bound.id).await, "open");

  let kept = h.create_manager("cancel-by-user", Some(&parent.id), Map::new()).await;
  h.bind("nightly-sweep", &kept.id);
  let user = CallerIdentity::Operator { session_id: None };
  h.completion
    .cancel_task(&kept.id, "user-cancel", "done", &user)
    .await
    .expect("the user cancels a bound session");
  assert_ne!(h.state(&kept.id).await, "open");
}

// ---------------------------------------------------------------------------
// The user-finished wait of a self-archive after a handed-over page
// ---------------------------------------------------------------------------

const PAGE_REPLY: &str = "[page](https://host.example/absolute_filepath/home/u/page.html)";

/// One web reply as the server stores it: the event, then the unread flag.
async fn web_reply(h: &Harness, session_id: &str, text: &str) {
  let event = json!({"type": "web_reply", "content": text});
  h.features.store.append_chat_event(session_id, event).await.expect("the reply appends");
  h.features.store.mark_unread(session_id).await.expect("the session turns unread");
}

async fn user_message(h: &Harness, session_id: &str, id: &str) {
  let message = json!({"id": id, "type": "user", "actor": "user", "content": "I have read it"});
  h.features.store.append_chat_event(session_id, message).await.expect("the message appends");
  // A turn handled it, so it is no pending input of the close.
  let handled = json!({"type": "task_input_acknowledged", "input_ids": [id]});
  h.features.store.append_chat_event(session_id, handled).await.expect("the input is handled");
}

async fn request_archive(
  h: &Harness,
  session_id: &str,
  run_id: &str,
  user_finished: bool,
) -> Result<(usize, Value), StoreError> {
  let evidence = CompletionEvidence {
    summary: "page delivered".to_string(),
    result_refs: vec![format!("run:{run_id}")],
    run_ids: vec![run_id.to_string()],
    user_finished,
    ..CompletionEvidence::default()
  };
  let request_id = format!("archive-{run_id}-{user_finished}");
  h.completion
    .archive_task(session_id, &request_id, &evidence, &agent(session_id, run_id), false)
    .await
}

/// The run's end at `ended_at`, with the recheck that the run end makes.
async fn finish_and_recheck(h: &Harness, session_id: &str, run_id: &str, ended_at: UtcDateTime) {
  finish_run_at_locked(h, session_id, run_id, ended_at).await;
  h.completion.recheck_close_requests(session_id, run_id).await.expect("the run-end recheck");
}

/// The user opens the session, as the read route does: the unread flag clears and the view rechecks the requests.
async fn read_session(h: &Harness, session_id: &str) {
  h.features.store.mark_read(session_id).await.expect("the read clears the flag");
  h.completion.recheck_newest_close_requests(session_id).await.expect("the view recheck");
}

/// A close request as a server before the user-finished wait saved it: no statement, owned by `run_id`.
async fn pending_request(h: &Harness, session_id: &str, run_id: &str, request_id: &str) {
  let request = control_events::build_control_event(
    event_types::TASK_CLOSE_REQUESTED,
    control_events::ACTOR_SYSTEM,
    session_id,
    Some(&control_events::stable_close_request_event_id(session_id, request_id)),
    None,
    [
      (event_types::REQUEST_ID.to_string(), json!(request_id)),
      (event_types::OWNER_RUN_ID.to_string(), json!(run_id)),
      ("summary".to_string(), json!("page delivered")),
      (event_types::RESULT_REFS.to_string(), json!(["report:page"])),
      (event_types::RUN_IDS.to_string(), json!([])),
    ],
  );
  let guard = h.features.store.control_lock().await;
  h.features
    .store
    .append_control_fact(&guard, session_id, request)
    .await
    .expect("the request stores");
}

async fn scan(h: &Harness) -> usize {
  archive_scanner::scan_once(&h.tasks).await.expect("the scanner round completes")
}

#[tokio::test]
async fn a_handed_over_page_refuses_the_archive_until_the_user_finishes() {
  let h = Harness::new(60);
  let session = h.create_manager("page-wait", None, Map::new()).await;
  register_live(&h, &session.id, "run-1").await;
  web_reply(&h, &session.id, PAGE_REPLY).await;

  // Without the flag the server refuses, names the `read` item and the flag, and stores no request.
  let refused = request_archive(&h, &session.id, "run-1", false).await;
  let Err(StoreError::Conflict(refusals)) = refused else {
    panic!("the archive is refused: {refused:?}")
  };
  let message = refusals.join("\n");
  assert!(message.contains("`read`") && message.contains("--user-finished"), "{message}");
  assert_eq!(h.state(&session.id).await, "open");

  // The flag needs a user message after the first handed-over page, and the refusal says to wait for it.
  let refused = request_archive(&h, &session.id, "run-1", true).await;
  let Err(StoreError::Conflict(refusals)) = refused else {
    panic!("the flag is refused: {refused:?}")
  };
  let message = refusals.join("\n");
  assert!(!message.contains("without the flag"), "{message}");
  assert!(
    message.contains("end the turn") && message.contains("--user-finished once the user says"),
    "{message}"
  );

  user_message(&h, &session.id, "finished-reading").await;
  let (status, _) = request_archive(&h, &session.id, "run-1", true).await.unwrap();
  assert_eq!(status, 202);
  finish_and_recheck(&h, &session.id, "run-1", UtcDateTime::now()).await;
  assert_eq!(h.state(&session.id).await, "open", "the reply is unread");

  read_session(&h, &session.id).await;
  assert_eq!(h.state(&session.id).await, "archived");
}

#[tokio::test]
async fn a_pending_request_from_before_the_wait_never_closes_by_time() {
  let h = Harness::new(60);
  let session = h.create_manager("page-aged", None, Map::new()).await;
  register_live(&h, &session.id, "run-1").await;
  web_reply(&h, &session.id, PAGE_REPLY).await;
  pending_request(&h, &session.id, "run-1", "archive-run-1").await;
  finish_run_at_locked(&h, &session.id, "run-1", hours_ago(24 * 30)).await;

  // The user opened the session; no opening or elapsed time closes it now.
  read_session(&h, &session.id).await;

  assert_eq!(scan(&h).await, 0);
  assert_eq!(h.state(&session.id).await, "open");

  // A restart replays the pending request; it still does not close.
  let h = h.restart();
  h.completion.recheck_newest_close_requests(&session.id).await.expect("the replay recheck");
  assert_eq!(scan(&h).await, 0);
  assert_eq!(h.state(&session.id).await, "open");
}

#[tokio::test]
async fn a_never_read_page_keeps_the_session_open_and_unread() {
  let h = Harness::new(60);
  let session = h.create_manager("page-unread", None, Map::new()).await;
  register_live(&h, &session.id, "run-1").await;
  web_reply(&h, &session.id, PAGE_REPLY).await;
  pending_request(&h, &session.id, "run-1", "archive-run-1").await;
  finish_and_recheck(&h, &session.id, "run-1", UtcDateTime::now()).await;

  assert_eq!(scan(&h).await, 0);
  assert_eq!(h.state(&session.id).await, "open");
  assert!(h.features.store.read_metadata_fresh(&session.id).unwrap().unwrap().has_unread);
}

#[tokio::test]
async fn a_page_posted_after_the_request_in_the_same_run_holds_the_close() {
  let h = Harness::new(60);
  let session = h.create_manager("page-after-request", None, Map::new()).await;
  register_live(&h, &session.id, "run-1").await;
  // Without a page, the flag's refusal advises the request without it, and the server accepts that request.
  let refused = request_archive(&h, &session.id, "run-1", true).await;
  let Err(StoreError::Conflict(refusals)) = refused else {
    panic!("the flag is refused: {refused:?}")
  };
  let message = refusals.join("\n");
  assert!(message.contains("without the flag"), "{message}");
  let (status, _) = request_archive(&h, &session.id, "run-1", false).await.unwrap();
  assert_eq!(status, 202, "no page yet: the request saves");
  web_reply(&h, &session.id, PAGE_REPLY).await;

  h.features.store.mark_read(&session.id).await.unwrap();
  finish_and_recheck(&h, &session.id, "run-1", UtcDateTime::now()).await;

  assert_eq!(h.state(&session.id).await, "open");
}

#[tokio::test]
async fn user_finished_closes_on_reading_only_after_a_user_message_about_the_page() {
  let h = Harness::new(60);
  let session = h.create_manager("user-finished", None, Map::new()).await;
  register_live(&h, &session.id, "run-1").await;
  user_message(&h, &session.id, "before-page").await;
  web_reply(&h, &session.id, PAGE_REPLY).await;
  let refused = request_archive(&h, &session.id, "run-1", true).await;
  assert!(matches!(refused, Err(StoreError::Conflict(_))), "{refused:?}");

  user_message(&h, &session.id, "after-page").await;
  let (status, _) = request_archive(&h, &session.id, "run-1", true).await.unwrap();
  assert_eq!(status, 202);
  finish_and_recheck(&h, &session.id, "run-1", UtcDateTime::now()).await;
  assert_eq!(h.state(&session.id).await, "open", "the reply is unread");

  read_session(&h, &session.id).await;
  assert_eq!(h.state(&session.id).await, "archived");
}

#[tokio::test]
async fn a_parent_approved_session_with_a_page_closes_at_the_run_end() {
  let h = Harness::new(60);
  let session = h.create_manager("parent-approved-page", None, Map::new()).await;
  let mut meta = h.features.store.read_metadata_fresh(&session.id).unwrap().unwrap();
  meta.task.get_or_insert_default().approver = TaskApprover::Parent;
  let path = h.features.store.metadata_path(&session.id);
  fs::write(path, meta.to_json_string(&h.features.hooks.metadata_slots(), true)).unwrap();
  let h = h.restart();
  register_live(&h, &session.id, "run-1").await;
  web_reply(&h, &session.id, PAGE_REPLY).await;
  request_archive(&h, &session.id, "run-1", false).await.unwrap();

  finish_and_recheck(&h, &session.id, "run-1", UtcDateTime::now()).await;

  assert_eq!(h.state(&session.id).await, "archived");
}

// ---------------------------------------------------------------------------
// What waits for the user, for an approved plan or on the Remaining list holds the idle close
// ---------------------------------------------------------------------------

async fn store_waiting(h: &Harness, session_id: &str, kind: Option<&str>) {
  let status =
    json!({"goal": null, "now": null, "waiting": [{"text": "Decide", "link": null, "kind": kind}]});
  let values = Map::from_iter([(event_types::WEB_STATUS.to_string(), status)]);
  h.features
    .store
    .update_slot_fields(session_id, event_types::WEB_REPLY, values)
    .await
    .expect("the status stores");
}

/// The session's registry with one plan, approved long before `COVERED_SINCE` when `approved`, closed when `closed`.
fn write_plan(h: &Harness, session_id: &str, approved: bool, closed: bool) {
  let registry = json!({"plans": [{
    "id": 4,
    "title": "Replace the valves",
    "versions": [{"v": 1, "file": "artifacts/plan_01.html"}],
    "takeoff": approved.then(|| json!({"v": 1, "at": "2026-07-01T00:00:00Z"})),
    "closed": closed.then(|| json!({"as": "abandoned", "at": "2026-07-02T00:00:00Z"})),
  }]});
  fs::write(h.features.store.session_dir(session_id).join("plans.json"), registry.to_string())
    .expect("the registry writes");
}

/// A harness whose dispatcher launches nothing, so an admitted wake stays pending until a test handles it.
fn idle_harness() -> Harness {
  let h = Harness::new(60);
  h.dispatcher.set_executor(None);
  h
}

fn pending_ids(h: &Harness, session_id: &str) -> Vec<String> {
  let pending = h.dispatcher.pending_inputs(session_id).expect("the pending inputs read");
  pending.iter().map(|event| event["id"].as_str().expect("an input id").to_string()).collect()
}

/// Handle `id` as the turn a wake starts does.
async fn acknowledge(h: &Harness, session_id: &str, id: &str) {
  let handled = json!({"type": "task_input_acknowledged", "input_ids": [id]});
  h.features.store.append_chat_event(session_id, handled).await.expect("the input is handled");
}

#[tokio::test]
async fn a_waiting_item_of_any_kind_defers_the_idle_close_and_wakes_nobody() {
  let h = idle_harness();
  let question = h.create_ttl("ttl-waiting", hours_ago(2)).await;
  store_waiting(&h, &question.id, None).await;
  let read = h.create_ttl("ttl-waiting-read", hours_ago(2)).await;
  store_waiting(&h, &read.id, Some("read")).await;
  let bare = h.create_ttl("ttl-no-item", hours_ago(2)).await;

  assert_eq!(scan(&h).await, 1);
  assert_eq!(h.state(&bare.id).await, "archived");
  for session in [&question.id, &read.id] {
    assert_eq!(h.state(session).await, "open");
    assert!(pending_ids(&h, session).is_empty());
  }

  // The operator's archive does not wait.
  h.completion
    .archive_subtree(&question.id, None, "closed by hand", &[], &[], &ArchiveAuthority::Operator)
    .await
    .expect("the operator archives");
  assert_eq!(h.state(&question.id).await, "archived");
}

#[tokio::test]
async fn an_approved_open_plan_holds_the_close_with_one_wake_for_each_deadline() {
  let h = idle_harness();
  let session = h.create_ttl("ttl-plan", hours_ago(3)).await;
  write_plan(&h, &session.id, true, false);
  let unapproved = h.create_ttl("ttl-unapproved-plan", hours_ago(3)).await;
  write_plan(&h, &unapproved.id, false, false);

  assert_eq!(scan(&h).await, 1);
  assert_eq!(h.state(&unapproved.id).await, "archived");
  assert_eq!(scan(&h).await, 0);
  let wakes = pending_ids(&h, &session.id);
  assert_eq!(wakes.len(), 1, "a repeated round adds no second wake: {wakes:?}");

  // The wake's turn ends, the next idle period passes, and the plan is still open.
  acknowledge(&h, &session.id, &wakes[0]).await;
  h.finish_run_at(&session.id, "wake-run", minutes_ago(90)).await;
  assert_eq!(scan(&h).await, 0);
  let next = pending_ids(&h, &session.id);
  assert_eq!(next.len(), 1);
  assert_ne!(next, wakes);

  acknowledge(&h, &session.id, &next[0]).await;
  write_plan(&h, &session.id, true, true);
  assert_eq!(scan(&h).await, 1);
  assert_eq!(h.state(&session.id).await, "archived");
}

#[tokio::test]
async fn a_session_another_home_owns_is_neither_closed_nor_woken() {
  let h = idle_harness();
  let planned = h.create_ttl("ttl-copied-plan", hours_ago(3)).await;
  write_plan(&h, &planned.id, true, false);
  let idle = h.create_ttl("ttl-copied-idle", hours_ago(3)).await;
  let other = tempfile::tempdir().unwrap();
  for session in [&planned.id, &idle.id] {
    h.finish_run_at(session, "run-1", hours_ago(3)).await;
    let mut run = h.features.store.read_run_sync(session, "run-1").unwrap().unwrap();
    run.charliebot_home = Some(other.path().display().to_string());
    let text = charliebot_store::run_records::run_record_text(&run);
    fs::write(h.features.store.run_metadata_path(session, "run-1"), text).unwrap();
  }
  let h = h.restart();
  h.dispatcher.set_executor(None);

  assert_eq!(scan(&h).await, 0);
  for session in [&planned.id, &idle.id] {
    assert_eq!(h.state(session).await, "open");
    assert!(pending_ids(&h, session).is_empty());
  }
}

#[tokio::test]
async fn a_plan_beside_another_hold_wakes_nobody() {
  let h = idle_harness();
  let waiting = h.create_ttl("ttl-plan-waiting", hours_ago(2)).await;
  write_plan(&h, &waiting.id, true, false);
  store_waiting(&h, &waiting.id, None).await;
  let triggered = h.create_ttl("ttl-plan-trigger", hours_ago(2)).await;
  write_plan(&h, &triggered.id, true, false);
  let trigger = PendingTrigger {
    id: trigger_files::fresh_uuid(),
    session_id: triggered.id.clone(),
    fire_at: UtcDateTime::now(),
    message: "wait".to_string(),
    created_at: UtcDateTime::now(),
    status: TriggerStatus::Pending,
    fired_at: None,
    watch_targets: vec![],
    fire_reason: None,
    renewed_at: Vec::new(),
  };
  trigger_files::write_trigger(&h.features.store.session_dir(&triggered.id), &trigger).unwrap();

  assert_eq!(scan(&h).await, 0);
  for session in [&waiting.id, &triggered.id] {
    assert_eq!(h.state(session).await, "open");
    assert!(pending_ids(&h, session).is_empty());
  }
}

#[tokio::test]
async fn an_unreadable_status_or_registry_holds_its_session_and_the_round_goes_on() {
  let h = idle_harness();
  let status = h.create_ttl("ttl-bad-status", hours_ago(2)).await;
  let plans = h.create_ttl("ttl-bad-plans", hours_ago(2)).await;
  let due = h.create_ttl("ttl-due", hours_ago(2)).await;
  fs::write(h.features.store.session_dir(&plans.id).join("plans.json"), "not json").unwrap();
  let metadata = h.features.store.session_dir(&status.id).join("metadata.json");
  let mut stored: Value = serde_json::from_slice(&fs::read(&metadata).unwrap()).unwrap();
  stored[event_types::WEB_STATUS] = json!("not a status");
  fs::write(&metadata, stored.to_string()).unwrap();
  let h = h.restart();
  h.dispatcher.set_executor(None);

  assert_eq!(scan(&h).await, 1);
  assert_eq!(h.state(&due.id).await, "archived");
  for session in [&status.id, &plans.id] {
    assert_eq!(h.state(session).await, "open", "{session}");
    assert!(pending_ids(&h, session).is_empty());
  }
}

async fn store_status(h: &Harness, session_id: &str, waiting: bool, remaining: &[&str]) {
  let waiting =
    if waiting { json!([{"text": "Decide", "link": null, "kind": null}]) } else { json!([]) };
  let status = json!({"goal": null, "now": null, "waiting": waiting, "remaining": remaining});
  let values = Map::from_iter([(event_types::WEB_STATUS.to_string(), status)]);
  h.features
    .store
    .update_slot_fields(session_id, event_types::WEB_REPLY, values)
    .await
    .expect("the status stores");
}

fn pending_text(h: &Harness, session_id: &str) -> String {
  let pending = h.dispatcher.pending_inputs(session_id).expect("the pending inputs read");
  pending[0]["content"].as_str().expect("the input text").to_string()
}

#[tokio::test]
async fn a_remaining_item_holds_the_close_with_one_wake_for_each_deadline() {
  let h = idle_harness();
  let session = h.create_ttl("ttl-remaining", hours_ago(3)).await;
  store_status(&h, &session.id, false, &["Publish the valve report"]).await;

  assert_eq!(scan(&h).await, 0);
  assert_eq!(scan(&h).await, 0);
  let wakes = pending_ids(&h, &session.id);
  assert_eq!(wakes.len(), 1, "a repeated round adds no second wake: {wakes:?}");
  assert!(pending_text(&h, &session.id).contains("Publish the valve report"));

  // The wake's turn ends, the next idle period passes, and the list is still filled.
  acknowledge(&h, &session.id, &wakes[0]).await;
  h.finish_run_at(&session.id, "wake-run", minutes_ago(90)).await;
  assert_eq!(scan(&h).await, 0);
  let next = pending_ids(&h, &session.id);
  assert_eq!(next.len(), 1);
  assert_ne!(next, wakes);

  acknowledge(&h, &session.id, &next[0]).await;
  store_status(&h, &session.id, false, &[]).await;
  assert_eq!(scan(&h).await, 1);
  assert_eq!(h.state(&session.id).await, "archived");
}

#[tokio::test]
async fn a_remaining_item_beside_a_plan_shares_one_wake_and_beside_other_holds_gets_none() {
  let h = idle_harness();
  let both = h.create_ttl("ttl-remaining-plan", hours_ago(2)).await;
  store_status(&h, &both.id, false, &["Publish the valve report"]).await;
  write_plan(&h, &both.id, true, false);
  let waiting = h.create_ttl("ttl-remaining-waiting", hours_ago(2)).await;
  store_status(&h, &waiting.id, true, &["Publish the valve report"]).await;
  let triggered = h.create_ttl("ttl-remaining-trigger", hours_ago(2)).await;
  store_status(&h, &triggered.id, false, &["Publish the valve report"]).await;
  let trigger = PendingTrigger {
    id: trigger_files::fresh_uuid(),
    session_id: triggered.id.clone(),
    fire_at: UtcDateTime::now(),
    message: "wait".to_string(),
    created_at: UtcDateTime::now(),
    status: TriggerStatus::Pending,
    fired_at: None,
    watch_targets: vec![],
    fire_reason: None,
    renewed_at: Vec::new(),
  };
  trigger_files::write_trigger(&h.features.store.session_dir(&triggered.id), &trigger).unwrap();

  assert_eq!(scan(&h).await, 0);
  assert_eq!(pending_ids(&h, &both.id).len(), 1);
  let text = pending_text(&h, &both.id);
  assert!(
    text.contains("Publish the valve report") && text.contains("Replace the valves"),
    "{text}"
  );
  for session in [&waiting.id, &triggered.id] {
    assert_eq!(h.state(session).await, "open");
    assert!(pending_ids(&h, session).is_empty());
  }

  // The operator's archive does not wait.
  h.completion
    .archive_subtree(&both.id, None, "closed by hand", &[], &[], &ArchiveAuthority::Operator)
    .await
    .expect("the operator archives");
  assert_eq!(h.state(&both.id).await, "archived");
}

#[tokio::test]
async fn an_archived_subtree_member_holds_nothing() {
  let h = idle_harness();
  let parent = h.create_ttl("ttl-parent", hours_ago(2)).await;
  let child = h.create_manager("archived-child", Some(&parent.id), Map::new()).await;
  store_status(&h, &child.id, true, &["Publish the valve report"]).await;
  write_plan(&h, &child.id, true, false);
  h.completion
    .archive_subtree(&child.id, None, "closed by hand", &[], &[], &ArchiveAuthority::Operator)
    .await
    .expect("the operator archives");
  for id in pending_ids(&h, &parent.id) {
    acknowledge(&h, &parent.id, &id).await;
  }

  assert_eq!(scan(&h).await, 1);
  assert_eq!(h.state(&parent.id).await, "archived");
}

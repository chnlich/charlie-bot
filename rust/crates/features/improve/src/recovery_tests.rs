use std::sync::Arc;

use charliebot_core::config::{BackendOption, CREDENTIALS_FILENAME, CharlieBotConfig};
use charliebot_core::test_support::LogCapture;
use charliebot_services::backend::{
  AgentBackend, BackendFactory, BackendTraits, BackendTypeRegistration, LaunchArgs, ResumeStyle,
  ReviewImageReads,
};
use charliebot_services::{Late, RuntimeHooks};
use charliebot_store::compact::CompactValue;
use charliebot_store::metadata::{TaskProfile, TaskSpec};
use charliebot_store::run_records::{RunKind, RunRecord};
use charliebot_store::{CreateTask, TaskCaller};
use charliebot_tasks::test_support::recovery_support::synthetic_run;
use serde_json::{Map, json};

use crate::command::{self, ImproveState, LoopStatus};
use crate::{resume, sequence};

struct NeverLaunched;

impl BackendFactory for NeverLaunched {
  fn build(
    &self,
    _option: Option<&BackendOption>,
    _cfg: &CharlieBotConfig,
    _launch: LaunchArgs,
  ) -> anyhow::Result<Box<dyn AgentBackend>> {
    anyhow::bail!("the copied-loop test launches no backend")
  }
}

fn register_synthetic_backend(hooks: &mut RuntimeHooks) {
  hooks
    .install_package("improve_recovery_test", |registry| {
      registry.backend_type(BackendTypeRegistration {
        type_name: "synthetic",
        traits: BackendTraits {
          resume: ResumeStyle::CliFlag,
          restart_reattach: false,
          preassigned_session_id: false,
          family_prefix: None,
          manual_compact: false,
          compact_hint: None,
          resume_reloads_instructions: true,
          worker_resume_reloads_instructions: false,
          review_image_reads: ReviewImageReads::None,
        },
        option_model: |_| Ok(()),
        factory: Arc::new(NeverLaunched),
        lifecycle: None,
        translate_fallback: false,
      })
    })
    .expect("the synthetic backend registers");
}

#[tokio::test]
async fn copied_iteration_keeps_its_loop_state_and_report_untouched_at_boot() {
  let home = tempfile::tempdir().expect("temporary home");
  std::fs::write(
    home.path().join(CREDENTIALS_FILENAME),
    "charliebot:\n  access_key: synthetic-access-key\n",
  )
  .expect("credentials file");
  std::fs::write(
    home.path().join("config.yaml"),
    "backends:\n  options:\n    - {id: synthetic, label: Synthetic, type: synthetic, model: model}\n",
  )
  .expect("backend config file");
  let mut hooks = RuntimeHooks::new();
  register_synthetic_backend(&mut hooks);
  let features = charliebot_services::test_home::features_over(home.path(), Arc::new(hooks));
  let tasks = charliebot_tasks::test_support::task_runtime_over(features);
  let store = &tasks.features.store;
  let parent = store
    .create_task(
      CreateTask {
        request_id: "improve-parent".to_string(),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: None,
        name: Some("Improve parent".to_string()),
        backend: Some("synthetic".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::System,
      Map::new(),
    )
    .await
    .expect("the improve parent is created");
  let loop_id = 17;
  let child = store
    .create_task(
      CreateTask {
        request_id: sequence::improve_child_request_id(loop_id),
        task_parent_id: Some(parent.id.clone()),
        profile: TaskProfile::Worker,
        task: Some(TaskSpec { goal: "synthetic loop".to_string(), ..TaskSpec::default() }),
        name: Some("Improve loop".to_string()),
        backend: Some("synthetic".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::System,
      Map::new(),
    )
    .await
    .expect("the improve child is created");
  assert_eq!(child.id, sequence::improve_child_id(&parent.id, loop_id));
  let other_home = tempfile::tempdir().expect("the source home exists");
  for (run_id, position) in [("foreign-iteration", 0), ("foreign-iteration-2", 1)] {
    let run: RunRecord = serde_json::from_value(json!({
      "id": run_id,
      "session_id": child.id.clone(),
      "kind": "iteration",
      "sequence_ref": {
        "kind": sequence::SEQUENCE_KIND,
        "owner_ref": "/source-home/loops/17",
        "position": position
      }
    }))
    .expect("the iteration record parses");
    let guard = store.control_lock().await;
    let mut run = store
      .register_run_locked(&guard, &child.id, run, None)
      .await
      .expect("the iteration registers");
    drop(guard);
    run.charliebot_home = Some(other_home.path().display().to_string());
    std::fs::write(
      store.run_metadata_path(&child.id, &run.id),
      charliebot_store::run_records::run_record_text(&run),
    )
    .expect("the copied run record is written");
  }

  let cfg = tasks.features.config.get().expect("the home config loads");
  let state = ImproveState {
    loop_id,
    goal: "synthetic loop".to_string(),
    status: LoopStatus::Running,
    work_branch: "improve/17".to_string(),
    base_branch: Some("main".to_string()),
    repo_path: "/synthetic/repo".to_string(),
    merge_back: false,
    backend: None,
    model: None,
    created_at: "2026-12-18T00:00:00Z".to_string(),
    server_pid: Some(-1),
    end_error: None,
    blocked_iteration: None,
    blocked_reason: None,
    iterations: Some(2),
  };
  command::save_loop_state(&cfg, &parent.id, &state).expect("the loop state is written");
  let active_lock = command::active_lock_path(&cfg, &parent.id);
  std::fs::write(&active_lock, "running").expect("the active loop lock is written");
  let tree = charliebot_tasks::recovery::sequence_tree(&tasks.features, &tasks.adapter)
    .expect("the sequence tree is built");
  let logs = LogCapture::default();
  let _capture = logs.install();

  resume::reconcile_interrupted_sequences(&cfg, &tree, None)
    .await
    .expect("the copied loop reconciliation completes");

  assert_eq!(command::load_loop_state(&cfg, &parent.id, loop_id).unwrap(), Some(state));
  assert!(active_lock.is_file(), "the copied loop lock remains");
  let events = store.load_all_facts(&parent.id).expect("the parent facts load");
  assert!(
    !events.iter().any(|event| {
      event.get("type").and_then(CompactValue::as_str) == Some(sequence::IMPROVE_FAILED)
    }),
    "the copied loop sends no interruption report"
  );
  let log_text = logs.text();
  let skipped: Vec<&str> =
    log_text.lines().filter(|line| line.contains("task_recovery_foreign_run")).collect();
  assert_eq!(skipped.len(), 2, "each copied iteration is logged once: {skipped:?}");
  assert!(
    skipped.iter().any(|line| line.contains(&child.id) && line.contains("foreign-iteration"))
  );
  assert!(
    skipped.iter().any(|line| line.contains(&child.id) && line.contains("foreign-iteration-2"))
  );
}

#[tokio::test]
async fn an_unreadable_loop_record_holds_back_only_its_own_loop() {
  for record in ["run", "state", "goal"] {
    let home = tempfile::tempdir().expect("temporary home");
    std::fs::write(
      home.path().join(CREDENTIALS_FILENAME),
      "charliebot:\n  access_key: synthetic-access-key\n",
    )
    .expect("credentials file");
    std::fs::write(
      home.path().join("config.yaml"),
      "backends:\n  options:\n    - {id: synthetic, label: Synthetic, type: synthetic, model: model}\n",
    )
    .expect("backend config file");
    let late = Late::new();
    let mut hooks = RuntimeHooks::new();
    register_synthetic_backend(&mut hooks);
    crate::controller::register(&mut hooks, &late).expect("the improve controller registers");
    let features = charliebot_services::test_home::features_over(home.path(), Arc::new(hooks));
    let tasks = charliebot_tasks::test_support::task_runtime_over(features);
    late.set(Arc::clone(&tasks));
    tasks.dispatch.set_executor(None);
    let store = &tasks.features.store;
    let cfg = tasks.features.config.get().expect("the home config loads");
    let (broken, healthy, cut) = ("a-broken", "b-healthy", "c-cut");
    for id in [broken, healthy, cut] {
      store
        .create_task(
          CreateTask {
            request_id: id.to_string(),
            task_parent_id: None,
            profile: TaskProfile::Manager,
            task: None,
            name: Some(id.to_string()),
            backend: Some("synthetic".to_string()),
            group: None,
            session_id: Some(id.to_string()),
          },
          TaskCaller::System,
          Map::new(),
        )
        .await
        .expect("the session is created");
    }
    let loop_id = 1;
    for parent in [broken, healthy] {
      store
        .create_task(
          CreateTask {
            request_id: sequence::improve_child_request_id(loop_id),
            task_parent_id: Some(parent.to_string()),
            profile: TaskProfile::Worker,
            task: Some(TaskSpec { goal: "synthetic loop".to_string(), ..TaskSpec::default() }),
            name: Some("Improve loop".to_string()),
            backend: Some("synthetic".to_string()),
            group: None,
            session_id: None,
          },
          TaskCaller::System,
          Map::new(),
        )
        .await
        .expect("the improve child is created");
      let state = ImproveState {
        loop_id,
        goal: "synthetic loop".to_string(),
        status: LoopStatus::Running,
        work_branch: "improve/1".to_string(),
        base_branch: None,
        repo_path: home.path().display().to_string(),
        merge_back: false,
        backend: Some("synthetic".to_string()),
        model: None,
        created_at: "2026-12-18T00:00:00Z".to_string(),
        server_pid: Some(-1),
        end_error: None,
        blocked_iteration: None,
        blocked_reason: None,
        iterations: Some(2),
      };
      command::save_loop_state(&cfg, parent, &state).expect("the loop state is written");
      std::fs::write(command::loop_goal_path(&cfg, parent, loop_id), "synthetic loop")
        .expect("the goal is written");
      std::fs::write(command::active_lock_path(&cfg, parent), "1\n").expect("the lock is written");
    }
    let broken_record = if record == "goal" {
      command::loop_goal_path(&cfg, broken, loop_id)
    } else if record == "state" {
      command::loop_dir(&cfg, broken, loop_id).join(command::STATE_FILE)
    } else {
      let child = sequence::improve_child_id(broken, loop_id);
      std::fs::create_dir_all(store.run_dir(&child, "bad")).expect("run directory");
      store.run_metadata_path(&child, "bad")
    };
    std::fs::write(&broken_record, [0xff]).expect("the record is broken");
    let run = RunRecord {
      pid: Some(999_999),
      pid_start: Some("1-1".to_string()),
      ..synthetic_run(cut, "cut-turn", RunKind::ManagerTurn)
    };
    let guard = store.control_lock().await;
    store.register_run_locked(&guard, cut, run, None).await.expect("the cut turn registers");
    drop(guard);

    charliebot_tasks::recovery::reconcile_task_tree(&tasks.features, &tasks.adapter)
      .await
      .expect("the recovery completes");

    let state = command::load_loop_state(&cfg, healthy, loop_id).unwrap().unwrap();
    assert_eq!(state.server_pid, Some(i64::from(std::process::id())), "the loop is taken over");
    let events = store.load_all_facts(cut).expect("the cut session's facts load");
    let events: Vec<_> = events.to_vec();
    assert!(
      charliebot_store::run_records::terminal_outcome(&events, "cut-turn").unwrap().is_some(),
      "the cut turn is recovered"
    );
    let inputs = tasks.dispatch.pending_inputs(broken).expect("the inputs read");
    assert_eq!(inputs.len(), 1, "the owner hears of its loop");
    assert!(std::fs::read_to_string(command::active_lock_path(&cfg, broken)).unwrap() == "1\n");
    assert_eq!(std::fs::read(&broken_record).unwrap(), [0xff]);
  }
}

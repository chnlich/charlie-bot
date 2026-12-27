//! The upward look of a stopped marked line through the real turn end: the turn queue runs the
//! `pending-wake` check inside a child manager's turn, and the parent is woken only once that
//! turn's run has ended. The turn re-attaches to a finished output log, so no process starts.

use std::sync::Arc;
use std::time::Duration;

use charliebot_backends::drivers::claude_code;
use charliebot_core::event_types::{TURN_HOOKS, WEB_STATUS};
use charliebot_services::child_env::Env;
use charliebot_services::{FeatureContext, Late, RuntimeHooks, test_home};
use charliebot_store::metadata::{SessionMetadata, TaskProfile, UtcDateTime};
use charliebot_store::{CreateTask, RunOutcome, RunOutcomeKind, TaskCaller};
use charliebot_tasks::completion::TaskCompletion;
use charliebot_tasks::master_state::{
  MasterResumeRecord, MasterResumeRequest, TaskFinishCallback, TaskRunBinding,
};
use charliebot_tasks::test_support::task_runtime_over;
use charliebot_triggers::triggers::TriggerManager;
use futures_util::future::BoxFuture;
use serde_json::{Map, json};

async fn manager(features: &FeatureContext, name: &str, parent: Option<&str>) -> SessionMetadata {
  let request = CreateTask {
    request_id: name.to_string(),
    task_parent_id: parent.map(str::to_string),
    profile: TaskProfile::Manager,
    task: None,
    name: Some(name.to_string()),
    backend: Some("fable".to_string()),
    group: None,
    session_id: None,
  };
  features.store.create_task(request, TaskCaller::Operator, Map::new()).await.unwrap()
}

#[tokio::test]
async fn a_parent_wakes_after_its_stopped_childs_turn_has_ended() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let checkout = dir.path().join("repo");
  std::fs::create_dir_all(&home).unwrap();
  std::fs::create_dir_all(checkout.join("hooks")).unwrap();
  std::fs::write(checkout.join("hooks/turn_end.json"), r#"["pending-wake"]"#).unwrap();
  let config = "backends:\n  options:\n    - id: fable\n      label: Fable\n      type: cc-claude\n      \
                model: claude-fable-5-1\n";
  std::fs::write(home.join("config.yaml"), test_home::config_with_workspace(&home, config))
    .unwrap();
  let triggers = Late::<TriggerManager>::default();
  let tasks_cell = Late::default();
  let claude = Late::default();
  let mut hooks = RuntimeHooks::new();
  claude.set(claude_code::register(&mut hooks).unwrap());
  hooks.install_package("features.web_reply", charliebot_web_reply::register).unwrap();
  hooks
    .install_package("features.cron", |hooks| charliebot_cron::register(hooks, &tasks_cell))
    .unwrap();
  hooks
    .install_package("runtime.triggers", |hooks| charliebot_triggers::register(hooks, &triggers))
    .unwrap();
  let features = test_home::features_at(&home, &checkout, Env::new(), Arc::new(hooks));
  let tasks = task_runtime_over(Arc::clone(&features));
  claude.get().bind_pool(Arc::clone(&tasks.pool)).unwrap();
  tasks_cell.set(Arc::clone(&tasks));
  triggers.set(Arc::new(TriggerManager::new(Arc::clone(&features), Arc::clone(&tasks.dispatch))));
  tasks.dispatch.set_executor(None);

  let parent = manager(&features, "parent", None).await;
  let mut marked = features.store.load_meta(&parent.id).await.unwrap().unwrap();
  marked.set_extra(WEB_STATUS, json!({"keep_improving": true, "waiting": []}));
  std::fs::write(
    features.store.metadata_path(&parent.id),
    marked.to_json_string(&features.hooks.metadata_slots(), true),
  )
  .unwrap();
  let child = manager(&features, "child", Some(&parent.id)).await;

  // The turn has already missed once, so the check at its end is the second miss.
  let input = json!({"type": "user", "id": "u1", "content": "go on"});
  features.store.append_chat_event(&child.id, input).await.unwrap();
  let block = json!({"type": TURN_HOOKS, "results": [{"name": "pending-wake", "result": "block"}]});
  features.store.append_chat_event(&child.id, block).await.unwrap();

  let run_id = "stopping-run";
  let run_dir = features.store.run_dir(&child.id, run_id);
  std::fs::create_dir_all(&run_dir).unwrap();
  let run = json!({
    "id": run_id,
    "session_id": child.id,
    "kind": "manager_turn",
    "input_event_ids": ["u1"],
    "started_at": UtcDateTime::now().to_str(),
  });
  std::fs::write(features.store.run_metadata_path(&child.id, run_id), run.to_string()).unwrap();
  let raw_log = dir.path().join("raw.ndjson");
  let stream = [
    json!({"type": "system", "subtype": "init", "session_id": "above-cc-2"}),
    json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": "Done."}]}}),
    json!({"type": "result", "subtype": "success", "is_error": false, "num_turns": 1, "result": "Done."}),
  ];
  let body: String = stream.iter().map(|event| format!("{event}\n")).collect();
  std::fs::write(&raw_log, body).unwrap();

  let dispatch = Arc::clone(&tasks.dispatch);
  let (child_id, parent_id) = (child.id.clone(), parent.id.clone());
  let finish: TaskFinishCallback =
    Arc::new(move |_, _, _, _, _| -> BoxFuture<'static, anyhow::Result<bool>> {
      let dispatch = Arc::clone(&dispatch);
      let (child_id, parent_id) = (child_id.clone(), parent_id.clone());
      Box::pin(async move {
        // The check has passed and armed the look; the turn end is still in progress.
        tokio::time::sleep(Duration::from_millis(15)).await;
        assert!(dispatch.pending_inputs(&parent_id)?.is_empty(), "woken inside the turn end");
        let outcome = RunOutcome::new(RunOutcomeKind::Success);
        dispatch.finish_run(&child_id, "stopping-run", outcome).await?;
        Ok(false)
      })
    });
  let cfg = features.config.get().unwrap();
  let option = cfg.get_backend_option("fable").unwrap().clone();
  let callbacks = tasks.queue.session_callbacks(
    Arc::clone(&features),
    TaskCompletion::with_dispatcher(Arc::clone(&features)).0,
    Arc::new(|_| Ok((false, String::new()))),
  );
  let receiver = tasks
    .queue
    .enqueue_master_resume(MasterResumeRequest {
      cfg: Arc::clone(&cfg),
      session_meta: child.clone(),
      record: MasterResumeRecord {
        pid: None,
        pid_start: None,
        started_at: UtcDateTime::now(),
        raw_log,
        native_session_id: Some("above-cc-2".to_string()),
        user_event_ids: vec!["u1".to_string()],
      },
      callbacks,
      is_alive: Arc::new(|| false),
      task_run: TaskRunBinding {
        session_id: child.id.clone(),
        run_id: run_id.to_string(),
        transport_dir: run_dir,
        fresh_native_context: false,
      },
      on_task_spawn: Arc::new(|_, _| -> BoxFuture<'static, anyhow::Result<()>> {
        Box::pin(async { Ok(()) })
      }),
      on_task_finish: finish,
      extra_env: None,
      backend_option: option,
    })
    .await
    .unwrap();
  receiver.await.unwrap().unwrap();

  tokio::time::timeout(Duration::from_secs(5), async {
    while tasks.dispatch.pending_inputs(&parent.id).unwrap().is_empty() {
      tokio::time::sleep(Duration::from_millis(5)).await;
    }
  })
  .await
  .expect("the parent is woken");
  assert_eq!(tasks.dispatch.pending_inputs(&parent.id).unwrap().len(), 1);
}

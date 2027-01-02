//! `delegate --when`: the registration gate, and what the end of the watched command does to the stored delegation.
//! Each case registers through the schedule-trigger route under a run token, watches a real process, and reads the
//! task tree and the session's inputs afterwards.

use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use charliebot_core::proc_identity::{PID_START_FIELD, read_pid_stat};
use charliebot_core::run_token::{self, RunTokenClaims};
use charliebot_core::slot::Slot;
use charliebot_services::caller_identity::CallerIdentity;
use charliebot_services::option_model::ENABLE_REVIEW_IMAGE_READS_KEY;
use charliebot_store::RunKind;
use charliebot_store::compact::CompactValue;
use charliebot_store::metadata::TaskProfile;
use charliebot_store::run_records::RunOutcomeKind;
use charliebot_store::trigger_files::{PendingTrigger, TriggerStatus};
use charliebot_tasks::completion::ArchiveAuthority;
use charliebot_tasks::test_support::recovery_support::{
  BACKEND_ID, Scripts, Stack, post_delegate, result_script, settle_until, stack_with_pool,
  task_spec_markdown,
};
use serde_json::{Value, json};
use tower::ServiceExt;

use super::super::routes;
use super::*;

const ACCESS_KEY: &str = "synthetic-access-key";
const MANAGER_RUN: &str = "manager-run";

struct Home {
  stack: Stack,
  manager: Arc<TriggerManager>,
  root: String,
  dir: tempfile::TempDir,
}

/// A stack with one root manager that has an active manager run.
async fn home() -> anyhow::Result<Home> {
  home_running((0..4).map(|n| result_script(&format!("done {n}"))).collect()).await
}

/// `home` whose launched processes run `scripts` in order.
async fn home_running(scripts: Vec<String>) -> anyhow::Result<Home> {
  let scripts = Scripts::new(scripts);
  let stack = stack_with_pool(&scripts, &[BACKEND_ID, "other"], &[BACKEND_ID]).await?;
  let root = stack.node("root", None, TaskProfile::Manager, None).await?.id;
  stack.queue_run(&root, MANAGER_RUN, RunKind::ManagerTurn).await?;
  stack.launch(&root, MANAGER_RUN, 424_242, "ps-root").await?;
  let manager = manager_of(&stack);
  Ok(Home { stack, manager, root, dir: tempfile::tempdir()? })
}

fn manager_of(stack: &Stack) -> Arc<TriggerManager> {
  let manager =
    Arc::new(TriggerManager::new(Arc::clone(&stack.features), Arc::clone(&stack.dispatch)));
  manager.bind_delegate_runtime(&stack.tasks);
  manager
}

fn body(session_id: &str) -> Value {
  json!({
    "session_id": session_id,
    "description": task_spec_markdown("## Goal\n\ncheck the thing"),
    "task_type": "quick-edit",
    "keep_worktree": false,
  })
}

fn token(session_id: &str, run_id: &str) -> String {
  let claims = RunTokenClaims {
    session_id: session_id.to_string(),
    run_id: run_id.to_string(),
    agent: "manager".to_string(),
  };
  format!("Bearer {}", run_token::sign_run_token(&claims, ACCESS_KEY).unwrap())
}

/// A watched process that sleeps, writes `code` to its exit file and ends.
fn command(dir: &Path, sleep: &str, code: i32) -> (std::process::Child, PathBuf) {
  let exit_file = dir.join(format!("exit-{sleep}-{code}"));
  let script = format!("sleep {sleep}; echo {code} > {}", exit_file.display());
  // A `--cmd` wrapper leads its own process group, which a cancel ends.
  (Command::new("/bin/sh").arg("-c").arg(script).process_group(0).spawn().unwrap(), exit_file)
}

impl Home {
  async fn post(&self, authorization: Option<String>, request: Value) -> (StatusCode, Value) {
    let mut builder = Request::post("/api/internal/schedule-trigger")
      .header(header::CONTENT_TYPE, "application/json");
    if let Some(authorization) = authorization {
      builder = builder.header(header::AUTHORIZATION, authorization);
    }
    let response = routes(&self.manager)
      .oneshot(builder.body(Body::from(request.to_string())).unwrap())
      .await
      .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
  }

  fn request(&self, pid: u32, exit_file: &Path, delay: i64, delegate: Value) -> Value {
    json!({
      "session_id": self.root,
      "delay_seconds": delay,
      "message": "wait for it",
      "watch_targets": [{
        "kind": "local_pid",
        "pid": pid,
        "exit_file": exit_file,
        "log": "log",
        (PID_START_FIELD): read_pid_stat(pid).expect("the watched process runs").pid_start,
      }],
      "delegate": delegate,
    })
  }

  /// Registers `delegate` on a command that ends with `code` after `sleep` seconds, and returns the trigger id.
  async fn register(&self, sleep: &str, code: i32, delay: i64, delegate: Value) -> String {
    let (mut child, exit_file) = command(self.dir.path(), sleep, code);
    let request = self.request(child.id(), &exit_file, delay, delegate);
    let (status, answer) = self.post(Some(token(&self.root, MANAGER_RUN)), request).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    std::thread::spawn(move || child.wait());
    answer["trigger_id"].as_str().unwrap().to_string()
  }

  async fn trigger(&self, id: &str) -> PendingTrigger {
    self.manager.load_trigger(&self.root, id).await.unwrap()
  }

  async fn settled(&self, id: &str) -> PendingTrigger {
    let path = self.manager.trigger_path(&self.root, id);
    settle_until(|| {
      Ok(charliebot_store::trigger_files::read_trigger(&path)?.status != TriggerStatus::Pending)
    })
    .await
    .unwrap();
    self.trigger(id).await
  }

  fn children(&self) -> Vec<String> {
    self.stack.store().child_ids(&self.root).unwrap()
  }

  /// The trigger inputs of the session: each one's content and whether it wakes.
  fn inputs(&self) -> Vec<(String, bool)> {
    self
      .stack
      .run_events(&self.root)
      .unwrap()
      .into_iter()
      .filter(|event| {
        event.get("type").and_then(CompactValue::as_str) == Some(event_types::SCHEDULED_TRIGGER)
      })
      .map(|event| {
        (
          event.get("content").and_then(CompactValue::as_str).unwrap().to_string(),
          !deferred_delivery::is_deferred(&event),
        )
      })
      .collect()
  }

  /// Spends the quota of option `id`.
  fn spend_quota(&self, id: &str) {
    self
      .stack
      .pool
      .record_member_failure(
        &self.stack.cfg,
        id,
        event_types::QUOTA_REASON_QUOTA_ERROR,
        "spent",
        None,
      )
      .unwrap();
  }

  /// Ends every hold on option `id`.
  fn return_quota(&self, id: &str) {
    let selector = self.stack.pool.selector(&self.stack.cfg);
    let slot = Slot { option_id: id.to_string(), account_label: None };
    for bucket in selector.buckets(&slot).unwrap() {
      selector.ledger().clear(&bucket).unwrap();
    }
  }

  /// A further registration of the same task text.
  async fn refused_registration(&self) -> (StatusCode, Value) {
    let (mut child, exit_file) = command(self.dir.path(), "30", 7);
    let request = self.request(child.id(), &exit_file, 60, body(&self.root));
    let answer = self.post(Some(token(&self.root, MANAGER_RUN)), request).await;
    child.kill().unwrap();
    child.wait().unwrap();
    answer
  }

  /// Exactly one child, and one no-wake message that links it.
  fn assert_started(&self) -> String {
    let children = self.children();
    assert_eq!(children.len(), 1, "{:?}", self.inputs());
    let inputs = self.inputs();
    assert_eq!(inputs.len(), 1, "{inputs:?}");
    assert!(inputs[0].0.contains(&session_page_path(&children[0])), "{inputs:?}");
    assert!(!inputs[0].1, "the message does not wake: {inputs:?}");
    children[0].clone()
  }

  fn assert_not_started(&self, reason: &str) {
    assert!(self.children().is_empty());
    let inputs = self.inputs();
    assert_eq!(inputs.len(), 1, "{inputs:?}");
    assert!(inputs[0].0.contains(reason) && inputs[0].1, "{inputs:?}");
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn exit_zero_starts_one_child_and_sends_one_note() {
  let home = home().await.unwrap();
  let id = home.register("0.2", 0, 60, body(&home.root)).await;

  assert_eq!(home.settled(&id).await.status, TriggerStatus::Fired);
  home.assert_started();
  assert_eq!(home.stack.run_records(&home.root).unwrap().len(), 1, "no new run of the session");
}

#[tokio::test]
#[ignore = "integration"]
async fn another_exit_the_time_limit_and_a_refused_start_wake_with_the_reason() {
  let home_exit = home().await.unwrap();
  let id = home_exit.register("0.2", 3, 60, body(&home_exit.root)).await;
  home_exit.settled(&id).await;
  home_exit.assert_not_started("exit 3");

  let slow = home().await.unwrap();
  let id = slow.register("30", 0, 1, body(&slow.root)).await;
  slow.settled(&id).await;
  slow.assert_not_started("timeout");

  let refused = home().await.unwrap();
  let mut delegate = body(&refused.root);
  delegate["backend"] = json!("other");
  let id = refused.register("1", 0, 60, delegate).await;
  let mut cfg = (*refused.stack.cfg).clone();
  cfg.backends.options.retain(|option| option.id != "other");
  refused.stack.replace_config(cfg).unwrap();
  refused.settled(&id).await;
  refused.assert_not_started("was not started");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_wait_on_a_backend_out_of_quota_is_stored_and_quota_is_judged_at_the_start() {
  for returns in [true, false] {
    let home = home().await.unwrap();
    home.spend_quota(BACKEND_ID);
    let mut delegate = body(&home.root);
    delegate["backend"] = json!("pool");
    let id = home.register("2", 0, 60, delegate).await;
    if returns {
      home.return_quota(BACKEND_ID);
    }
    home.settled(&id).await;

    if returns {
      home.assert_started();
    } else {
      home.assert_not_started("no selectable member");
    }
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn a_backend_that_can_never_take_the_task_is_refused_at_registration() {
  let home = home().await.unwrap();
  let mut cfg = (*home.stack.cfg).clone();
  for option in &mut cfg.backends.options {
    option.type_fields.insert(ENABLE_REVIEW_IMAGE_READS_KEY.into(), false.into());
  }
  home.stack.replace_config(cfg).unwrap();

  for (backend, needs_images) in [("unknown", false), ("pool", true)] {
    let (mut child, exit_file) = command(home.dir.path(), "30", 0);
    let mut delegate = body(&home.root);
    delegate["backend"] = json!(backend);
    delegate["needs_images"] = json!(needs_images);
    let request = home.request(child.id(), &exit_file, 60, delegate);
    let (status, answer) = home.post(Some(token(&home.root, MANAGER_RUN)), request).await;
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{backend}: {answer}");
  }
  assert!(home.manager.list_triggers(&home.root).await.unwrap().is_empty());
}

#[tokio::test]
#[ignore = "integration"]
async fn a_cancel_or_an_archive_before_the_end_starts_nothing_and_wakes_nobody() {
  let cancelled = home().await.unwrap();
  let id = cancelled.register("1", 0, 60, body(&cancelled.root)).await;
  assert!(cancelled.manager.cancel_trigger(&cancelled.root, &id).await.unwrap());
  tokio::time::sleep(Duration::from_millis(1500)).await;
  assert!(cancelled.children().is_empty() && cancelled.inputs().is_empty());

  let archived = home().await.unwrap();
  let id = archived.register("1", 0, 60, body(&archived.root)).await;
  archived.stack.finish(&archived.root, MANAGER_RUN, RunOutcomeKind::Success).await.unwrap();
  archived
    .stack
    .completion
    .archive_subtree(&archived.root, Some("archive"), "done", &[], &[], &ArchiveAuthority::Operator)
    .await
    .unwrap();
  assert_eq!(archived.settled(&id).await.status, TriggerStatus::Cancelled);
  assert!(archived.children().is_empty() && archived.inputs().is_empty());
}

#[tokio::test]
#[ignore = "integration"]
async fn a_cancel_after_the_claim_is_refused_and_the_start_completes() {
  let home = home().await.unwrap();
  let id = home.register("30", 0, 60, body(&home.root)).await;
  home.manager.tasks.lock().unwrap().remove(&id).unwrap().abort();
  let path = home.manager.trigger_path(&home.root, &id);
  let session_dir = home.stack.store().session_dir(&home.root);
  let mut claimed = home.manager.renewal.claim_delegate(&path, &session_dir).unwrap().unwrap();

  let error = home.manager.cancel_trigger(&home.root, &id).await.unwrap_err();
  assert!(error.is::<ClaimedStart>(), "{error:#}");

  home.manager.start_claimed_delegate(&mut claimed, None).await.unwrap();
  let child = home.assert_started();
  assert_eq!(home.stack.run_records(&child).unwrap().len(), 1);
}

#[tokio::test]
#[ignore = "integration"]
async fn a_restart_after_the_child_finished_reports_it_as_started() {
  let home = home().await.unwrap();
  let id = home.register("30", 0, 60, body(&home.root)).await;
  home.manager.tasks.lock().unwrap().remove(&id).unwrap().abort();
  let path = home.manager.trigger_path(&home.root, &id);
  let session_dir = home.stack.store().session_dir(&home.root);
  let claimed = home.manager.renewal.claim_delegate(&path, &session_dir).unwrap().unwrap();
  let started = start_stored_delegate(
    Arc::clone(&home.stack.tasks),
    home.root.clone(),
    claimed.delegate.clone().unwrap(),
  )
  .await
  .unwrap();
  let StoredDelegateStart::Started(child) = started else { panic!("{started:?}") };
  home.stack.close(&child, "finished").await.unwrap();

  let restarted = manager_of(&home.stack);
  restarted.wait_and_fire(claimed, true).await.unwrap();

  assert_eq!(home.assert_started(), child);
}

#[tokio::test]
#[ignore = "integration"]
async fn a_temporary_error_at_the_start_is_retried_into_one_child() {
  use std::os::unix::fs::PermissionsExt;
  let home = home().await.unwrap();
  let id = home.register("30", 0, 60, body(&home.root)).await;
  home.manager.tasks.lock().unwrap().remove(&id).unwrap().abort();
  let path = home.manager.trigger_path(&home.root, &id);
  let session_dir = home.stack.store().session_dir(&home.root);
  let mut claimed = home.manager.renewal.claim_delegate(&path, &session_dir).unwrap().unwrap();
  let sessions = home.stack.cfg.sessions_dir();
  let writable = std::fs::metadata(&sessions).unwrap().permissions();
  std::fs::set_permissions(&sessions, std::fs::Permissions::from_mode(0o500)).unwrap();
  let first = home.manager.start_claimed_delegate(&mut claimed, None).await;
  std::fs::set_permissions(&sessions, writable).unwrap();
  assert!(first.is_err());
  assert!(home.inputs().is_empty(), "a temporary error is no refusal");

  home.manager.start_claimed_delegate(&mut claimed, None).await.unwrap();
  home.assert_started();
}

#[tokio::test]
#[ignore = "integration"]
async fn two_waits_for_one_task_text_start_one_child_and_wake_nobody() {
  for (first_sleep, second_sleep, close_first) in
    [("1", "1", false), ("0.2", "2", false), ("0.2", "2", true)]
  {
    let home = home().await.unwrap();
    let first = home.register(first_sleep, 0, 60, body(&home.root)).await;
    let second = home.register(second_sleep, 0, 60, body(&home.root)).await;
    home.settled(&first).await;
    if close_first {
      home.stack.close(&home.children()[0], "finished").await.unwrap();
    }
    home.settled(&second).await;

    assert_eq!(home.children().len(), 1);
    let inputs = home.inputs();
    assert_eq!(inputs.len(), 2, "{inputs:?}");
    assert!(inputs.iter().all(|(_, wakes)| !wakes), "{inputs:?}");
    let (status, answer) = home.refused_registration().await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn a_failed_or_cancelled_child_holding_the_request_id_wakes_the_session() {
  for cancelled in [false, true] {
    let script = if cancelled { "sleep 30".to_string() } else { "exit 1".to_string() };
    let home = home_running(vec![script]).await.unwrap();
    let id = home.register("3", 0, 60, body(&home.root)).await;
    let router = charliebot_tasks::routes::routes(&home.stack.tasks);
    let (status, child) = post_delegate(&router, body(&home.root)).await.unwrap();
    assert_eq!(status, StatusCode::OK, "{child}");
    let child = child["session_id"].as_str().unwrap().to_string();
    let run = home.stack.run_records(&child).unwrap()[0].id.clone();
    if cancelled {
      home
        .stack
        .completion
        .cancel_task(&child, "cancel", "not wanted", &CallerIdentity::Operator)
        .await
        .unwrap();
    } else {
      home.stack.wait_terminal(&child, &run).await.unwrap();
      // The server archives a failed worker once its report lands.
      settle_until(|| Ok(home.stack.store().task_state(&child)? != "open")).await.unwrap();
    }
    home.settled(&id).await;

    assert_eq!(home.children(), vec![child.clone()]);
    let wakes: Vec<String> =
      home.inputs().into_iter().filter(|(_, wakes)| *wakes).map(|(content, _)| content).collect();
    assert_eq!(wakes.len(), 1, "{wakes:?}");
    let outcome = if cancelled { "cancelled" } else { "failed" };
    assert!(wakes[0].contains(outcome) && wakes[0].contains("--request-id"), "{wakes:?}");
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn only_the_sessions_own_manager_run_may_register_a_delegation() {
  let home = home().await.unwrap();
  let other = home.stack.node("other", None, TaskProfile::Manager, None).await.unwrap().id;
  home.stack.queue_run(&other, "other-run", RunKind::ManagerTurn).await.unwrap();
  home.stack.launch(&other, "other-run", 424_243, "ps-other").await.unwrap();
  let worker =
    home.stack.node("worker", Some(&home.root), TaskProfile::Worker, None).await.unwrap().id;
  home.stack.queue_run(&worker, "worker-run", RunKind::Work).await.unwrap();
  home.stack.launch(&worker, "worker-run", 424_244, "ps-worker").await.unwrap();
  let (mut child, exit_file) = command(home.dir.path(), "30", 0);
  let request = home.request(child.id(), &exit_file, 60, body(&home.root));

  let callers = [
    None,
    Some(format!("Bearer {ACCESS_KEY}")),
    Some(token(&other, "other-run")),
    Some(token(&worker, "worker-run")),
  ];
  for caller in callers {
    let (status, answer) = home.post(caller.clone(), request.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{caller:?} {answer}");
  }
  for (field, value) in [("force_push_branch", "b"), ("bound_task", "t")] {
    let mut refused = request.clone();
    refused["delegate"][field] = json!(value);
    let (status, answer) = home.post(Some(token(&home.root, MANAGER_RUN)), refused).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert!(answer["detail"].as_str().unwrap().contains(field), "{answer}");
  }
  assert!(home.manager.list_triggers(&home.root).await.unwrap().is_empty());
  child.kill().unwrap();
  child.wait().unwrap();
}

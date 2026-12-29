impl TriggerManager {
  fn test_probe_setup(
    mut self,
    ssh: &Path,
    sacct: &Path,
    control_dir: &Path,
    interval: Duration,
  ) -> Self {
    self.probe_programs.ssh = ssh.display().to_string();
    self.probe_programs.sacct = sacct.display().to_string();
    self.ssh_control_dir = Some(control_dir.to_path_buf());
    self.timing.remote_intervals = vec![interval];
    self.timing.remote_plateau = interval;
    self.timing.noise_max_seconds = 0;
    self.timing.sacct_interval = interval;
    self.timing.remote_sacct_grace = Duration::from_millis(100);
    self.timing.dormancy_interval = Duration::from_millis(20);
    self.held = self.held_for_tests(false, PRODUCTION_TIMING);
    self
  }

  /// The test builder with the held sessions turned on or off, at the given silence and reconnect
  /// limits.
  fn with_held_session(mut self, enabled: bool, timing: held_session::HeldTiming) -> Self {
    self.held = self.held_for_tests(enabled, timing);
    self
  }

  fn held_for_tests(&self, enabled: bool, timing: held_session::HeldTiming) -> HeldSessions {
    HeldSessions::new(
      enabled,
      held_ssh_argv(self.probe_programs.ssh.clone()),
      timing,
      &SLURM_TERMINAL_STATES,
    )
  }
}

#[path = "triggers/tests/github_watch_tests.rs"]
mod github_watch_tests;
#[path = "triggers/tests/launch_end_tests.rs"]
mod launch_end_tests;
#[path = "triggers/tests/login_watch_tests.rs"]
mod login_watch_tests;
#[path = "triggers/tests/watch_renewal_tests.rs"]
mod watch_renewal_tests;

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::{Duration, SystemTime};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use charliebot_core::config::CREDENTIALS_FILENAME;
use charliebot_core::event_types;
use charliebot_core::run_token::{self, RunTokenClaims};
use charliebot_core::test_support::LogCapture;
use charliebot_services::caller_identity::CallerIdentity;
use charliebot_services::route_claims::RouteClaims;
use charliebot_services::{FeatureContext, RuntimeHooks};
use charliebot_store::SESSION_NOT_FOUND_DETAIL;
use charliebot_store::compact::CompactValue;
use charliebot_store::metadata::{
  SessionMetadata, TaskApprover, TaskProfile, TaskSpec, UtcDateTime,
};
use charliebot_store::trigger_files::{
  self, PendingTrigger, REMOTE_PID_KIND, SLURM_JOB_KIND, TriggerStatus, WatchTarget,
};
use charliebot_store::{CreateTask, RunKind, RunRecord, TaskCaller};
use charliebot_tasks::completion::CANCELLED_TRIGGERS_FIELD;
use charliebot_tasks::completion::{
  ArchiveAuthority, CompletionEvidence, PendingTriggerCancel, PendingTriggerCancelOutcome,
  SequenceCloseOutcome,
};
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::time::{Instant, sleep, timeout};
use tower::ServiceExt;

use super::fire_log::{build_fire_log, format_suffix, seen_gone_only};
use super::model::{
  LocalPid, MAX_PENDING_TRIGGERS, PROBE_ALIVE_WORD, PROBE_DEAD_WORD, PROGRAM_SEARCHES,
  PidProbeOutcome, ProbeStatus, ROUTE_PATTERNS, RemotePid, SCHEDULE_TRIGGER_PATH, SacctReading,
  SlurmJob, TRIGGER_ID_FIELD, TriggerCreateError, TriggerManager, WaitGroup, WaitGroupOutcome,
  WaitReason, is_slurm_hold_reason,
};
use super::probe::{
  held_ssh_argv, is_zone_line, open_pidfd, pid_probe_command, pid_readback_command,
  program_available_on_path, read_slurm_probe, unsettled_target_labels,
};
use super::target_labels::still_alive_label;
use super::watch_targets::wait_groups;
use super::{MAX_TRIGGER_DELAY_SECONDS, MAX_WATCH_WAIT_SECONDS, deadline_after, routes};
use crate::end_record::{self, EndSource, RemoteTargetEnd, SLURM_TERMINAL_STATES};
use crate::held_session::{self, HeldEnd, HeldSessions, HeldTarget, PRODUCTION_TIMING};
use crate::trigger_index::{TriggerFileIdentity, TriggerIndex};

#[test]
fn matches_claims_the_trigger_routes_and_refuses_empty_or_extra_segments() {
  let claimed = ["/api/internal/schedule-trigger", "/api/internal/triggers/s/t/cancel"];
  let refused = [
    "/api/internal/schedule-trigger/",
    "/api/internal/triggers//t/cancel",
    "/api/internal/triggers/s//cancel",
    "/api/internal/triggers/s/t",
    "/api/internal/triggers/s/t/cancel/",
    "/api/internal/triggers/s/t/cancelx",
  ];
  let route_claims = RouteClaims::new(ROUTE_PATTERNS).expect("the route patterns are distinct");
  for path in claimed {
    assert!(route_claims.claims(path), "{path} should be claimed");
  }
  for path in refused {
    assert!(!route_claims.claims(path), "{path} should not be claimed");
  }
}

const SESSION_ID: &str = "synthetic-trigger-session";
const OTHER_SESSION_ID: &str = "synthetic-other-trigger-session";
const ACCESS_KEY: &str = "synthetic-access-key";
const AGENT_RUN_ID: &str = "synthetic-trigger-run";

#[test]
fn sacct_availability_searches_once_per_program_for_the_process() {
  let home = tempfile::tempdir().unwrap();
  let path_value = home.path().as_os_str();
  let before = PROGRAM_SEARCHES.load(Ordering::Relaxed);
  assert!(!program_available_on_path("synthetic-sacct-missing", Some(path_value)));
  let executable = home.path().join("synthetic-sacct");
  std::fs::write(&executable, "").unwrap();
  std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
  assert!(!program_available_on_path("synthetic-sacct-missing", Some(path_value)));
  assert_eq!(PROGRAM_SEARCHES.load(Ordering::Relaxed), before + 1);
  let other = tempfile::tempdir().unwrap();
  let other_executable = other.path().join("synthetic-sacct");
  std::fs::write(&other_executable, "").unwrap();
  std::fs::set_permissions(&other_executable, std::fs::Permissions::from_mode(0o755)).unwrap();
  assert!(program_available_on_path("synthetic-sacct", Some(other.path().as_os_str())));
  assert_eq!(PROGRAM_SEARCHES.load(Ordering::Relaxed), before + 2);
}

/// The feature context over an isolated home with no hooks registered.
fn feature_context() -> (tempfile::TempDir, Arc<FeatureContext>) {
  let home = tempfile::tempdir().expect("temporary home");
  std::fs::write(
    home.path().join(CREDENTIALS_FILENAME),
    format!("charliebot:\n  access_key: {ACCESS_KEY}\n"),
  )
  .expect("credentials file");
  let features =
    charliebot_services::test_home::features_over(home.path(), Arc::new(RuntimeHooks::new()));
  (home, features)
}

/// The task objects over `features`, built as the server builds them.
fn tasks_over(features: &Arc<FeatureContext>) -> Arc<charliebot_tasks::task_runtime::TaskRuntime> {
  charliebot_tasks::test_support::task_runtime_over(Arc::clone(features))
}

/// The dispatcher of the task objects built over `features`, with no executor: an admitted input
/// queues and no run starts, so a fired trigger reads as delivered to the queue.
fn queueing_dispatch(
  features: &Arc<FeatureContext>,
) -> Arc<charliebot_tasks::dispatch::Dispatcher> {
  let dispatch = Arc::clone(&tasks_over(features).dispatch);
  dispatch.set_executor(None);
  dispatch
}

/// A trigger manager over `features`, dispatching through the task objects built over them.
fn manager_over(features: &Arc<FeatureContext>) -> Arc<TriggerManager> {
  Arc::new(TriggerManager::new(Arc::clone(features), queueing_dispatch(features)))
}

/// The pending-trigger owner the task objects read through. The manager dispatches through those
/// objects, so the server sets it after they are built; the test sets it the same way.
struct LateCancel(std::sync::OnceLock<Arc<TriggerManager>>);

impl PendingTriggerCancel for LateCancel {
  fn cancel_pending<'a>(
    &'a self,
    session_id: &'a str,
  ) -> BoxFuture<'a, PendingTriggerCancelOutcome> {
    Box::pin(async move {
      self
        .0
        .get()
        .expect("the trigger manager is set before a completion runs")
        .cancel_pending(session_id)
        .await
    })
  }
}

/// The value form of `manager_over`, for the tests that hold the manager by value.
fn manager_value_over(features: &Arc<FeatureContext>) -> TriggerManager {
  TriggerManager::new(Arc::clone(features), queueing_dispatch(features))
}

/// The stop of every waiter a manager runs, as a server shutdown leaves them: the trigger files stay as they are.
fn stop_waiters(manager: &TriggerManager) {
  for (_, task) in manager.tasks.lock().expect("trigger task map is not poisoned").drain() {
    task.abort();
  }
}

/// Archive one task through the completion owner, as the operator's archive route does.
async fn archive_task(features: &Arc<FeatureContext>, session_id: &str) {
  let completion = Arc::clone(&tasks_over(features).completion);
  completion
    .archive_subtree(
      session_id,
      Some("synthetic-archive"),
      "archived by the user",
      &[],
      &[],
      &ArchiveAuthority::Operator,
    )
    .await
    .expect("archive task subtree");
}

fn add_session(features: &FeatureContext, session_id: &str) {
  let metadata =
    SessionMetadata::new(session_id, "Synthetic trigger session", TaskProfile::Manager);
  let directory = features.store.session_dir(session_id);
  std::fs::create_dir_all(directory.join("data")).expect("session data directory");
  std::fs::write(
    directory.join("metadata.json"),
    metadata.to_json_string(&features.hooks.metadata_slots(), true),
  )
  .expect("session metadata");
  std::fs::write(directory.join("data").join("chat_events.jsonl"), "").expect("empty event stream");
  features.store.invalidate_cache(session_id);
}

async fn add_task_node(features: &FeatureContext, session_id: &str) {
  features
    .store
    .create_task(
      CreateTask {
        request_id: format!("create-{session_id}"),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: Some(TaskSpec {
          goal: "Synthetic trigger test task".to_string(),
          repo_path: None,
          base_branch: None,
          task_type: None,
          keep_worktree: false,
          cold_read: None,
          approver: TaskApprover::User,
          improve_host: None,
          needs_images: false,
          force_push_branch: None,
        }),
        name: Some("Synthetic trigger task".to_string()),
        backend: Some("synthetic".to_string()),
        group: None,
        session_id: Some(session_id.to_string()),
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await
    .expect("create task-tree node");
}

/// The content of every scheduled input the test session holds.
fn scheduled_inputs(features: &FeatureContext) -> Vec<String> {
  features
    .store
    .load_all_facts(SESSION_ID)
    .expect("read task events")
    .iter()
    .filter(|event| {
      event.get("type").and_then(CompactValue::as_str) == Some(event_types::SCHEDULED_TRIGGER)
    })
    .map(|event| {
      event.get("content").and_then(CompactValue::as_str).expect("input content").to_string()
    })
    .collect()
}

fn probe_behavior(stdout: &str, stderr: &str, exit: i64) -> Value {
  json!({ "stdout": stdout, "stderr": stderr, "exit": exit })
}

/// The fake-probe helper of `charliebot-triggers`.
fn fake_probe_bin() -> PathBuf {
  charliebot_shell_harness::built_binary("fake_probe")
}

fn fake_manager(
  features: Arc<FeatureContext>,
  root: &Path,
  ssh_behavior: Value,
  sacct_behavior: Value,
) -> Arc<TriggerManager> {
  fake_manager_with_squeue(features, root, ssh_behavior, sacct_behavior, probe_behavior("", "", 0))
}

/// A manager with a scripted squeue, whose rows answer the pending reasons a hold test needs.
fn fake_manager_with_squeue(
  features: Arc<FeatureContext>,
  root: &Path,
  ssh_behavior: Value,
  sacct_behavior: Value,
  squeue_behavior: Value,
) -> Arc<TriggerManager> {
  Arc::new(fake_probe_manager(
    features,
    root,
    ssh_behavior,
    sacct_behavior,
    squeue_behavior,
    Duration::from_millis(2),
  ))
}

/// A manager whose probe programs are the fake helper. The remote `sacct` and `squeue` of a probe
/// find the same fakes by name on the helper's `PATH`, and the probes' interval is `interval`.
fn fake_probe_manager(
  features: Arc<FeatureContext>,
  root: &Path,
  ssh_behavior: Value,
  sacct_behavior: Value,
  squeue_behavior: Value,
  interval: Duration,
) -> TriggerManager {
  let bin = root.join("fake-bin");
  std::fs::create_dir_all(&bin).expect("fake bin directory");
  let helper = fake_probe_bin();
  for role in ["fake-ssh", "fake-sacct", "sacct", "squeue"] {
    std::os::unix::fs::symlink(&helper, bin.join(role))
      .unwrap_or_else(|error| panic!("link fake program {role}: {error}"));
  }
  let behavior = json!({
    "fake-ssh": ssh_behavior,
    "fake-sacct": sacct_behavior.clone(),
    "sacct": sacct_behavior,
    "squeue": squeue_behavior,
  });
  std::fs::write(
    bin.join("probe.json"),
    serde_json::to_vec(&behavior).expect("serialize probe behavior"),
  )
  .expect("write probe behavior");
  manager_value_over(&features).test_probe_setup(
    &bin.join("fake-ssh"),
    &bin.join("fake-sacct"),
    &root.join("synthetic-home/.ssh/controlmasters"),
    interval,
  )
}

/// How many held sessions the fake ssh has started: each one runs the held script as a `sh -c`
/// remote command.
fn held_session_starts(root: &Path) -> usize {
  let log = root.join("fake-bin/fake-ssh.argv.jsonl");
  if !log.exists() {
    return 0;
  }
  std::fs::read_to_string(log)
    .expect("read the fake ssh argv log")
    .lines()
    .filter(|line| line.contains("sh -c"))
    .count()
}

/// How many interval probes the fake ssh has run: each one names the pid's `kill -0` verdict.
fn pid_probe_runs(root: &Path) -> usize {
  let log = root.join("fake-bin/fake-ssh.argv.jsonl");
  if !log.exists() {
    return 0;
  }
  std::fs::read_to_string(log)
    .expect("read the fake ssh argv log")
    .lines()
    .filter(|line| line.contains("kill -0"))
    .count()
}

async fn wait_until(mut condition: impl FnMut() -> bool, what: &str) {
  let deadline = Instant::now() + Duration::from_secs(20);
  while !condition() {
    assert!(Instant::now() < deadline, "timed out waiting for {what}");
    sleep(Duration::from_millis(20)).await;
  }
}

async fn send(router: &Router, method: Method, path: &str, body: &str) -> Response {
  send_body(router, method, path, body.as_bytes().to_vec(), Some("application/json")).await
}

async fn send_body(
  router: &Router,
  method: Method,
  path: &str,
  body: Vec<u8>,
  content_type: Option<&str>,
) -> Response {
  let mut request = Request::builder().method(method).uri(path);
  if let Some(content_type) = content_type {
    request = request.header(header::CONTENT_TYPE, content_type);
  }
  router
    .clone()
    .oneshot(request.body(Body::from(body)).expect("request builds"))
    .await
    .expect("router handles request")
}

async fn response_json(response: Response) -> Value {
  serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.expect("response body"))
    .expect("JSON body")
}

async fn assert_validation(response: Response, error_type: &str, location: Value) {
  assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
  let body = response_json(response).await;
  assert_eq!(body["detail"][0]["type"], error_type);
  assert_eq!(body["detail"][0]["loc"], location);
}

fn utf16le_json(value: &str) -> Vec<u8> {
  let mut bytes = vec![0xFF, 0xFE];
  for unit in value.encode_utf16() {
    bytes.extend_from_slice(&unit.to_le_bytes());
  }
  bytes
}

fn near_future(seconds: i64) -> UtcDateTime {
  deadline_after(seconds).expect("deadline is representable")
}

fn pending_trigger(
  id: &str,
  session_id: &str,
  fire_at: UtcDateTime,
  targets: Vec<WatchTarget>,
) -> PendingTrigger {
  PendingTrigger {
    id: id.to_string(),
    session_id: session_id.to_string(),
    fire_at,
    message: "synthetic wake".to_string(),
    created_at: UtcDateTime::now(),
    status: TriggerStatus::Pending,
    fired_at: None,
    watch_targets: targets,
    fire_reason: None,
    renewed_at: Vec::new(),
  }
}

#[tokio::test]
async fn saved_trigger_file_holds_pretty_json_without_a_trailing_newline() {
  let (_home, features) = feature_context();
  let manager = manager_over(&features);
  let trigger =
    pending_trigger("synthetic-bytes-trigger", SESSION_ID, near_future(3600), Vec::new());
  manager.save_trigger(&trigger).await.expect("save trigger");
  let bytes =
    std::fs::read(manager.trigger_path(SESSION_ID, &trigger.id)).expect("read trigger file");
  assert_eq!(
    bytes,
    serde_json::to_string_pretty(&trigger).expect("serialize trigger").into_bytes()
  );
  let loaded = manager.load_trigger(SESSION_ID, &trigger.id).await.expect("load trigger file");
  assert_eq!(serde_json::to_value(loaded).unwrap(), serde_json::to_value(&trigger).unwrap());
}

#[test]
#[ignore = "integration"]
fn exit_read_command_hands_the_remote_shell_the_same_path() {
  let dir = tempfile::tempdir().expect("temporary directory");
  for name in ["exit code.txt", "it's done", "quote\"d", "dollar$HOME", "semi;colon"] {
    let path = dir.path().join(name);
    // The wrapper writes the exit file with `echo`, which ends in a newline. The content line ends
    // there.
    std::fs::write(&path, format!("{name}-status\n")).expect("write exit file");
    let command = end_record::exit_read_command(path.to_str().expect("UTF-8 path"))
      .expect("path has no NUL byte");
    let output =
      std::process::Command::new("sh").arg("-c").arg(&command).output().expect("sh runs");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
      end_record::exit_read(&stdout).code.as_deref(),
      Some(&format!("{name}-status")[..]),
      "command: {command}"
    );
  }
  assert!(end_record::exit_read_command("bad\0path").is_err());
}

#[test]
#[ignore = "integration"]
fn open_pidfd_opens_a_live_process_and_reports_a_reaped_one_as_esrch() {
  assert!(open_pidfd(i64::from(std::process::id())).is_ok());
  let mut child = std::process::Command::new("true").spawn().expect("true starts");
  let pid = i64::from(child.id());
  child.wait().expect("true exits");
  let error = open_pidfd(pid).expect_err("a reaped process has no pidfd");
  assert_eq!(error.raw_os_error(), Some(libc::ESRCH));
}

#[tokio::test]
#[ignore = "integration"]
async fn sixth_registration_returns_limit_detail() {
  let (_home, features) = feature_context();
  let manager = manager_over(&features);
  for index in 0..MAX_PENDING_TRIGGERS {
    manager
      .create_trigger(SESSION_ID, 3600, &format!("pending {index}"), None, None, None, true)
      .await
      .expect("pending trigger fits");
  }
  let error = manager
    .create_trigger(SESSION_ID, 3600, "one too many", None, None, None, true)
    .await
    .expect_err("the sixth trigger is refused");
  assert_eq!(
    error.to_string(),
    format!(
      "session {SESSION_ID} has 5 pending triggers (limit 5); watch several targets with one trigger: --watch A --watch B"
    )
  );
  assert_eq!(
    manager.list_triggers(SESSION_ID).await.expect("trigger list").len(),
    MAX_PENDING_TRIGGERS
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn concurrent_registrations_hold_one_create_slot() {
  let (_home, features) = feature_context();
  let manager = manager_over(&features);
  for index in 0..MAX_PENDING_TRIGGERS - 1 {
    manager
      .create_trigger(SESSION_ID, 3600, &format!("pending {index}"), None, None, None, true)
      .await
      .expect("four pending triggers fit");
  }
  let (left, right) = tokio::join!(
    manager.create_trigger(SESSION_ID, 3600, "concurrent left", None, None, None, true),
    manager.create_trigger(SESSION_ID, 3600, "concurrent right", None, None, None, true),
  );
  assert_ne!(left.is_ok(), right.is_ok());
  assert_eq!(
    manager.list_triggers(SESSION_ID).await.expect("trigger list").len(),
    MAX_PENDING_TRIGGERS
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn replacement_trigger_can_bypass_the_pending_limit() {
  let (_home, features) = feature_context();
  let manager = manager_over(&features);
  for index in 0..MAX_PENDING_TRIGGERS {
    manager
      .create_trigger(SESSION_ID, 3600, &format!("pending {index}"), None, None, None, true)
      .await
      .expect("pending trigger fits");
  }
  manager
    .create_trigger(SESSION_ID, 3600, "follow re-arm", None, None, None, false)
    .await
    .expect("follow re-arm skips the registration limit");
  assert_eq!(
    manager.list_triggers(SESSION_ID).await.expect("trigger list").len(),
    MAX_PENDING_TRIGGERS + 1
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn fired_and_cancelled_records_do_not_count_toward_the_limit() {
  let (_home, features) = feature_context();
  let manager = manager_over(&features);
  for (id, status) in [("fired", TriggerStatus::Fired), ("cancelled", TriggerStatus::Cancelled)] {
    let mut trigger = pending_trigger(id, SESSION_ID, near_future(3600), Vec::new());
    trigger.status = status;
    manager.save_trigger(&trigger).await.expect("save terminal trigger");
  }
  for index in 0..MAX_PENDING_TRIGGERS {
    manager
      .create_trigger(SESSION_ID, 3600, &format!("pending {index}"), None, None, None, true)
      .await
      .expect("terminal records do not count");
  }
  assert_eq!(
    manager.list_triggers(SESSION_ID).await.expect("trigger list").len(),
    MAX_PENDING_TRIGGERS + 2
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn recovery_starts_only_pending_trigger_waiters() {
  let (_home, features) = feature_context();
  let manager = manager_over(&features);
  for (id, status) in [
    ("synthetic-recovery-pending", TriggerStatus::Pending),
    ("synthetic-recovery-fired", TriggerStatus::Fired),
    ("synthetic-recovery-cancelled", TriggerStatus::Cancelled),
  ] {
    let mut trigger = pending_trigger(id, SESSION_ID, near_future(3600), Vec::new());
    trigger.status = status;
    manager.save_trigger(&trigger).await.expect("save recovery trigger");
  }
  manager.recover_pending().await.expect("recover pending trigger");
  {
    let tasks = manager.tasks.lock().expect("trigger task map is not poisoned");
    assert!(tasks.contains_key("synthetic-recovery-pending"));
    assert!(!tasks.contains_key("synthetic-recovery-fired"));
    assert!(!tasks.contains_key("synthetic-recovery-cancelled"));
  }
  manager
    .cancel_trigger(SESSION_ID, "synthetic-recovery-pending")
    .await
    .expect("cancel recovered waiter");
}

/// The registration cap applies only when a trigger is registered. A trigger stored with a longer
/// wait keeps its deadline and its waiter when the next boot recovers it.
#[tokio::test]
#[ignore = "integration"]
async fn recovery_keeps_a_wait_longer_than_the_registration_cap() {
  let (_home, features) = feature_context();
  let manager = manager_over(&features);
  let registered = pending_trigger(
    "synthetic-registered-long",
    SESSION_ID,
    near_future(2 * MAX_TRIGGER_DELAY_SECONDS),
    Vec::new(),
  );
  manager.save_trigger(&registered).await.expect("save the registered trigger");
  manager.recover_pending().await.expect("recover pending triggers");
  assert!(
    manager.tasks.lock().expect("trigger task map is not poisoned").contains_key(&registered.id),
    "the recovered trigger starts its waiter"
  );
  let stored =
    manager.load_trigger(SESSION_ID, &registered.id).await.expect("read the recovered trigger");
  assert_eq!(stored.status, TriggerStatus::Pending);
  assert_eq!(stored.fire_at, registered.fire_at);
  manager.cancel_trigger(SESSION_ID, &registered.id).await.expect("cancel the recovered waiter");
}

/// A trigger that a live create registered before the boot walk keeps its waiter when the walk
/// reaches it. The walk starts nothing for it, so the trigger fires once.
#[tokio::test]
async fn a_boot_walk_keeps_the_waiter_a_live_create_registered() {
  let (_home, features) = feature_context();
  let manager = manager_over(&features);
  let trigger =
    pending_trigger("synthetic-claimed-first", SESSION_ID, near_future(3600), Vec::new());
  manager.save_trigger(&trigger).await.expect("save the trigger");
  assert!(manager.start_task(trigger.clone(), false), "the live create registers the waiter first");
  let registered =
    manager.tasks.lock().expect("trigger task map is not poisoned")[&trigger.id].id();

  manager.recover_pending().await.expect("the boot walk");

  let after = manager.tasks.lock().expect("trigger task map is not poisoned")[&trigger.id].id();
  assert_eq!(after, registered, "the boot walk starts no second waiter for the trigger");
  manager.cancel_trigger(SESSION_ID, &trigger.id).await.expect("cancel the waiter");
}

/// How many pending inputs of `session_id` a trigger delivered. Each delivery admits the trigger's
/// id as the input id, which the admitted event keeps as its `id`.
fn trigger_inputs(
  dispatch: &charliebot_tasks::dispatch::Dispatcher,
  session_id: &str,
  trigger_id: &str,
) -> usize {
  dispatch
    .pending_inputs(session_id)
    .expect("read the pending inputs")
    .iter()
    .filter(|event| event.get("id").and_then(CompactValue::as_str) == Some(trigger_id))
    .count()
}

/// Waits until the trigger's waiter has ended, which is when its wake has been delivered. The
/// waiter's handle leaves the manager's map and is awaited, so the wait ends when the waiter does.
/// A waiter that has not ended within 20 s fails with the trigger's status on disk. A waiter that
/// already ended is not in the map, and the caller's assertions read what it delivered.
async fn wait_for_wake(manager: &TriggerManager, session_id: &str, trigger_id: &str) {
  let waiter = manager.tasks.lock().expect("trigger task map is not poisoned").remove(trigger_id);
  let Some(waiter) = waiter else { return };
  match timeout(Duration::from_secs(20), waiter).await {
    Ok(joined) => joined.expect("the trigger's waiter does not panic"),
    Err(_) => {
      let status = match manager.load_trigger(session_id, trigger_id).await {
        Ok(trigger) => format!("{:?}", trigger.status),
        Err(error) => format!("unreadable ({error:#})"),
      };
      panic!("the wake did not land within 20 s: the waiter still runs, file status: {status}");
    }
  }
}

/// The launch executor a server installs, as the restart test needs it. A launch reserves a run for
/// the batch it is handed, claims that batch under the control lock, and records the launch with
/// this process as the run's pid, which is what the server's executor records once its process
/// starts. A launch of a run that already has a pid does nothing. Each reservation's claimed input
/// ids are kept, so a test counts the launches of each input.
struct RecordingLaunch {
  features: Arc<FeatureContext>,
  dispatch: Weak<charliebot_tasks::dispatch::Dispatcher>,
  /// Serializes the launches, so each reads the pending inputs that the earlier launches left.
  gate: tokio::sync::Mutex<()>,
  claims: StdMutex<Vec<String>>,
}

impl RecordingLaunch {
  fn claimed(&self) -> Vec<String> {
    self.claims.lock().expect("the claim record is not poisoned").clone()
  }
}

impl charliebot_tasks::dispatch::DispatchExecutor for RecordingLaunch {
  fn launch<'a>(
    &'a self,
    session_id: &'a str,
    _pending_inputs: &'a [charliebot_store::ChatEvent],
    launch_run_id: Option<&'a str>,
  ) -> BoxFuture<'a, charliebot_store::StoreResult<Option<String>>> {
    Box::pin(async move {
      let _gate = self.gate.lock().await;
      let dispatch = self.dispatch.upgrade().expect("the dispatcher outlives its executor");
      let (run_id, batch) = match launch_run_id {
        Some(run_id) => {
          let run = self.features.store.read_run_sync(session_id, run_id)?.ok_or_else(|| {
            charliebot_store::StoreError::new(format!(
              "run {run_id} is not recorded for {session_id}"
            ))
          })?;
          if run.pid.is_some() {
            return Ok(None);
          }
          let batch = if run.input_event_ids.is_empty() {
            let guard = self.features.store.control_lock().await;
            dispatch.claim_input_batch_locked(&guard, session_id, run_id, None)?
          } else {
            run.input_event_ids
          };
          (run_id.to_string(), batch)
        }
        None => {
          let guard = self.features.store.control_lock().await;
          let Some(first) = dispatch.pending_inputs(session_id)?.first().cloned() else {
            return Ok(None);
          };
          let first_id =
            first.get("id").and_then(CompactValue::as_str).expect("the input has an id");
          let run_id = format!("recording-{first_id}");
          self
            .features
            .store
            .register_run_locked(&guard, session_id, queued_run(session_id, &run_id), None)
            .await?;
          let batch = dispatch.claim_input_batch_locked(&guard, session_id, &run_id, None)?;
          (run_id, batch)
        }
      };
      let pid = std::process::id();
      let pid_start = charliebot_core::proc_identity::read_pid_stat(pid)
        .ok_or_else(|| charliebot_store::StoreError::new("this test process has no stat file"))?
        .pid_start;
      self.features.store.record_launch(session_id, &run_id, pid, &pid_start).await?;
      self.claims.lock().expect("the claim record is not poisoned").extend(batch);
      Ok(Some(run_id))
    })
  }
}

/// A queued manager run with no inputs yet, for a launch to claim a batch into.
fn queued_run(session_id: &str, run_id: &str) -> RunRecord {
  RunRecord {
    charliebot_home: None,
    id: run_id.to_string(),
    session_id: session_id.to_string(),
    kind: RunKind::ManagerTurn,
    input_event_ids: Vec::new(),
    task_spec_hash: None,
    task_spec_ref: None,
    prompt_snapshot_ref: None,
    retry_of_run_id: None,
    review_of_run_id: None,
    backend: Some("synthetic".to_string()),
    model: None,
    native_session_id: None,
    pid: None,
    pid_start: None,
    started_at: None,
    ended_at: None,
    exit_code: None,
    error: None,
    repo_path: None,
    base_branch: None,
    branch_name: None,
    worktree_path: None,
    work_commits: None,
    review_start_sha: None,
    force_push_start_sha: None,
    sequence_ref: None,
    raw_log_ref: None,
    events_ref: None,
    result_ref: None,
    claimed_at: None,
    held_since: None,
  }
}

/// A dispatcher over `features` that launches through a [`RecordingLaunch`], and the recorder it
/// installs.
fn recording_dispatch(
  features: &Arc<FeatureContext>,
) -> (Arc<charliebot_tasks::dispatch::Dispatcher>, Arc<RecordingLaunch>) {
  record_launches(features, Arc::clone(&tasks_over(features).dispatch))
}

fn record_launches(
  features: &Arc<FeatureContext>,
  dispatch: Arc<charliebot_tasks::dispatch::Dispatcher>,
) -> (Arc<charliebot_tasks::dispatch::Dispatcher>, Arc<RecordingLaunch>) {
  let recorder = Arc::new(RecordingLaunch {
    features: Arc::clone(features),
    dispatch: Arc::downgrade(&dispatch),
    gate: tokio::sync::Mutex::new(()),
    claims: StdMutex::new(Vec::new()),
  });
  dispatch.set_executor(Some(recorder.clone()));
  (dispatch, recorder)
}

/// A restart that finds a pending dispatch, a pending report and a due trigger does each of the
/// three once. The first boot fires the trigger and delivers the report. A second boot over the
/// same home, with the first boot's waiter ended, delivers neither again and leaves each queued
/// input once.
#[tokio::test]
async fn a_restart_delivers_a_pending_report_and_a_due_trigger_once() {
  let (home, features) = feature_context();
  let parent = "restart-parent";
  let queue = "restart-queue";
  add_task_node(&features, parent).await;
  add_task_node(&features, queue).await;
  let child = features
    .store
    .create_task(
      CreateTask {
        request_id: "restart-child".to_string(),
        task_parent_id: Some(parent.to_string()),
        profile: TaskProfile::Manager,
        task: None,
        name: Some("Synthetic restart child".to_string()),
        backend: Some("synthetic".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::System,
      Map::new(),
    )
    .await
    .expect("create the report child");
  let guard = features.store.control_lock().await;
  features
    .store
    .append_control_fact(
      &guard,
      &child.id,
      json!({
        "id": "restart-close",
        "type": "task_closed",
        "outcome": "completed",
        "report_to": parent,
        "summary": "synthetic completed work",
      }),
    )
    .await
    .expect("close the report child");
  features
    .store
    .append_control_fact(&guard, parent, json!({"type": "task_closed", "outcome": "completed"}))
    .await
    .expect("close the parent");
  drop(guard);
  let follow_up = queueing_dispatch(&features)
    .admit_input(queue, event_types::USER, "a pending follow-up", "user", json!({}))
    .await
    .expect("queue the pending follow-up");
  let follow_up_id = follow_up
    .get("id")
    .and_then(CompactValue::as_str)
    .expect("the follow-up has an id")
    .to_string();
  let trigger = pending_trigger("synthetic-restart-due", queue, near_future(0), Vec::new());
  let (dispatch, first_launches) = recording_dispatch(&features);
  let manager = Arc::new(TriggerManager::new(Arc::clone(&features), Arc::clone(&dispatch)));
  manager.save_trigger(&trigger).await.expect("save the due trigger");

  // The first boot's launch steps, in their order: the trigger walk, the report walk, then the
  // queue's pending dispatch.
  manager.recover_pending().await.expect("the first boot's trigger walk");
  let delivered =
    dispatch.recover_pending_reports(&child.id).await.expect("the first boot's report walk");
  assert_eq!(delivered.len(), 1, "the first boot delivers the report");
  let report_id = delivered[0]
    .get("id")
    .and_then(CompactValue::as_str)
    .expect("the report has an id")
    .to_string();
  dispatch.dispatch_pending(queue).await.expect("the first boot's dispatch of the queue");
  wait_for_wake(&manager, queue, &trigger.id).await;
  drop(manager);
  drop(dispatch);

  let restarted =
    charliebot_services::test_home::features_over(home.path(), Arc::new(RuntimeHooks::new()));
  let (dispatch, second_launches) = recording_dispatch(&restarted);
  let manager = Arc::new(TriggerManager::new(Arc::clone(&restarted), Arc::clone(&dispatch)));
  manager.recover_pending().await.expect("the second boot's trigger walk");
  assert!(
    !manager.tasks.lock().expect("trigger task map is not poisoned").contains_key(&trigger.id),
    "a fired trigger starts no second waiter after the restart"
  );
  let redelivered =
    dispatch.recover_pending_reports(&child.id).await.expect("the second boot's report walk");
  assert!(redelivered.is_empty(), "the second boot delivers no report again");
  dispatch.dispatch_pending(queue).await.expect("the second boot's dispatch of the queue");
  let reports = restarted
    .store
    .load_all_facts_view_sync(parent)
    .expect("read the parent's facts")
    .iter()
    .filter(|event| event.get("id").and_then(CompactValue::as_str) == Some(report_id.as_str()))
    .count();
  assert_eq!(reports, 1, "the parent keeps one durable report");
  assert!(
    second_launches.claimed().is_empty(),
    "the second boot launches no input the first boot launched"
  );
  // An input is either claimed by a launch or still queued: the first run holds its process, so a
  // later input waits queued for that run's mid-turn delivery. Each input is one of the two, once.
  let claimed = [first_launches.claimed(), second_launches.claimed()].concat();
  let queued = dispatch.pending_inputs(queue).expect("read the pending inputs");
  for input_id in [follow_up_id.as_str(), trigger.id.as_str()] {
    let launches = claimed.iter().filter(|claimed_id| claimed_id.as_str() == input_id).count();
    let waiting = queued
      .iter()
      .filter(|event| event.get("id").and_then(CompactValue::as_str) == Some(input_id))
      .count();
    assert_eq!(
      launches + waiting,
      1,
      "input {input_id} is launched or queued once across the restart"
    );
  }
}

/// A launch that fails its first `failures` calls, as a session with an unreadable run record does.
struct FlakyLaunch {
  calls: AtomicUsize,
  failures: usize,
}

impl charliebot_tasks::dispatch::DispatchExecutor for FlakyLaunch {
  fn launch<'a>(
    &'a self,
    _session_id: &'a str,
    _pending_inputs: &'a [charliebot_store::ChatEvent],
    _launch_run_id: Option<&'a str>,
  ) -> BoxFuture<'a, charliebot_store::StoreResult<Option<String>>> {
    let call = self.calls.fetch_add(1, Ordering::SeqCst);
    Box::pin(async move {
      if call < self.failures {
        return Err(charliebot_store::StoreError::new("synthetic launch failure"));
      }
      Ok(None)
    })
  }
}

/// A due trigger armed over a launch that fails `failures` times, on the test clock.
async fn flaky_wake(
  failures: usize,
) -> (tempfile::TempDir, Arc<FeatureContext>, Arc<TriggerManager>, Arc<FlakyLaunch>) {
  let (home, features) = feature_context();
  add_task_node(&features, SESSION_ID).await;
  let launch = Arc::new(FlakyLaunch { calls: AtomicUsize::new(0), failures });
  let dispatch = queueing_dispatch(&features);
  dispatch.set_executor(Some(launch.clone()));
  let manager = Arc::new(TriggerManager::new(Arc::clone(&features), dispatch));
  let trigger = pending_trigger("flaky", SESSION_ID, near_future(0), Vec::new());
  manager.save_trigger(&trigger).await.expect("save the due trigger");
  tokio::time::pause();
  assert!(manager.start_task(trigger, false));
  (home, features, manager, launch)
}

#[tokio::test]
async fn a_wake_whose_first_start_fails_fires_once_on_the_next_try() {
  let (_home, features, manager, launch) = flaky_wake(1).await;
  sleep(Duration::from_secs(600)).await;
  let stored = manager.load_trigger(SESSION_ID, "flaky").await.expect("trigger");
  assert_eq!(stored.status, TriggerStatus::Fired);
  assert_eq!(launch.calls.load(Ordering::SeqCst), 2);
  assert_eq!(scheduled_inputs(&features).len(), 1);
}

#[tokio::test]
async fn a_wake_that_keeps_failing_stays_pending_until_it_is_cancelled() {
  let (_home, features, manager, launch) = flaky_wake(usize::MAX).await;
  sleep(Duration::from_secs(150)).await;
  let stored = manager.load_trigger(SESSION_ID, "flaky").await.expect("trigger");
  assert_eq!(stored.status, TriggerStatus::Pending);
  assert_eq!(launch.calls.load(Ordering::SeqCst), 3);

  assert!(manager.cancel_trigger(SESSION_ID, "flaky").await.expect("cancel"));
  sleep(Duration::from_secs(600)).await;
  assert_eq!(launch.calls.load(Ordering::SeqCst), 3);
  assert!(manager.tasks.lock().expect("trigger task map is not poisoned").is_empty());
  assert_eq!(scheduled_inputs(&features).len(), 1);
}

#[tokio::test]
async fn trigger_recovery_reads_only_pending_sessions() -> anyhow::Result<()> {
  let (_home, features) = feature_context();
  let store = &features.store;
  let manager = manager_over(&features);
  let mut trigger = pending_trigger("watch", SESSION_ID, near_future(3600), Vec::new());
  trigger.status = TriggerStatus::Fired;
  // An ended file that still lies at the top, as an older release leaves it.
  let source = manager.trigger_path(SESSION_ID, &trigger.id);
  std::fs::create_dir_all(source.parent().unwrap())?;
  std::fs::write(&source, serde_json::to_string(&trigger)?)?;
  for index in 0..300 {
    let id = format!("idle-{index}");
    let path = manager.trigger_path(&id, &trigger.id);
    std::fs::create_dir_all(path.parent().unwrap())?;
    std::fs::hard_link(&source, path)?;
    std::fs::create_dir_all(store.run_dir(&id, "old"))?;
    std::fs::write(
      store.run_metadata_path(&id, "old"),
      charliebot_store::run_records::run_record_text(&queued_run(&id, "old")),
    )?;
  }
  let before = store.run_record_read_count();
  manager.recover_pending().await?;
  assert_eq!(store.run_record_read_count(), before);
  Ok(())
}

/// A boot arms each pending trigger once and no ended one, whether the ended file was moved or a kill left it at the top.
#[tokio::test]
async fn recovery_arms_no_ended_trigger_in_either_place() -> anyhow::Result<()> {
  let (_home, features) = feature_context();
  let manager = manager_over(&features);
  for id in ["waiting", "moved", "unmoved"] {
    let mut trigger = pending_trigger(id, SESSION_ID, near_future(3600), Vec::new());
    manager.save_trigger(&trigger).await?;
    if id == "moved" {
      trigger.status = TriggerStatus::Fired;
      manager.save_trigger(&trigger).await?;
    } else if id == "unmoved" {
      trigger.status = TriggerStatus::Fired;
      std::fs::write(manager.trigger_path(SESSION_ID, id), serde_json::to_string(&trigger)?)?;
    }
  }
  manager.recover_pending().await?;
  manager.recover_pending().await?;
  let armed = manager.tasks.lock().unwrap().keys().cloned().collect::<Vec<_>>();
  assert_eq!(armed, ["waiting"]);
  assert_eq!(manager.list_triggers(SESSION_ID).await?.len(), 3);
  Ok(())
}

#[tokio::test]
async fn an_unreadable_run_record_holds_back_only_its_own_session() -> anyhow::Result<()> {
  let (_home, features) = feature_context();
  let store = &features.store;
  let manager = manager_over(&features);
  let ids = ["a", "b", "broken", "c", "d"];
  for id in ids {
    manager.save_trigger(&pending_trigger(id, id, near_future(3600), Vec::new())).await?;
  }
  std::fs::create_dir_all(store.run_dir("broken", "bad"))?;
  std::fs::write(store.run_metadata_path("broken", "bad"), "not json")?;
  assert!(manager.recover_pending().await.is_err());
  let armed = manager.tasks.lock().unwrap();
  assert!(ids.iter().all(|id| armed.contains_key(*id) == (*id != "broken")));
  Ok(())
}

fn copy_tree(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
  std::fs::create_dir_all(to)?;
  for entry in std::fs::read_dir(from)? {
    let entry = entry?;
    let target = to.join(entry.file_name());
    if entry.file_type()?.is_dir() {
      copy_tree(&entry.path(), &target)?;
    } else {
      std::fs::copy(entry.path(), target)?;
    }
  }
  Ok(())
}

#[tokio::test]
async fn copied_pending_work_waits_for_a_live_message() -> anyhow::Result<()> {
  let (_home, original) = feature_context();
  let (_copy_home, copy) = feature_context();
  let id = "copied-queue";
  add_task_node(&original, id).await;
  let guard = original.store.control_lock().await;
  original.store.register_run_locked(&guard, id, queued_run(id, "queued"), None).await?;
  drop(guard);
  queueing_dispatch(&original)
    .admit_input(id, event_types::USER, "before boot", "user", json!({}))
    .await?;
  let trigger = pending_trigger("copied-watch", id, near_future(3600), Vec::new());
  let owner = manager_over(&original);
  owner.save_trigger(&trigger).await?;
  copy_tree(&original.store.session_dir(id), &copy.store.session_dir(id))?;
  let tasks = tasks_over(&copy);
  let (dispatch, launches) = record_launches(&copy, Arc::clone(&tasks.dispatch));
  charliebot_tasks::recovery::reconcile_task_tree(&copy, &tasks.adapter).await?;
  assert!(copy.store.read_run_sync(id, "queued")?.unwrap().pid.is_none());
  let manager = Arc::new(TriggerManager::new(Arc::clone(&copy), Arc::clone(&dispatch)));
  let path = manager.trigger_path(id, &trigger.id);
  let before = std::fs::read(&path)?;
  manager.recover_pending().await?;
  assert!(manager.tasks.lock().unwrap().is_empty());
  assert_eq!(std::fs::read(path)?, before);
  assert_eq!(dispatch.pending_inputs(id)?.len(), 1);
  assert!(launches.claimed().is_empty());
  let original_tasks = tasks_over(&original);
  let (_, original_launches) = record_launches(&original, Arc::clone(&original_tasks.dispatch));
  charliebot_tasks::recovery::reconcile_task_tree(&original, &original_tasks.adapter).await?;
  assert!(original.store.read_run_sync(id, "queued")?.unwrap().pid.is_some());
  assert_eq!(original_launches.claimed().len(), 1);
  owner.recover_pending().await?;
  assert!(owner.tasks.lock().unwrap().contains_key(&trigger.id));
  dispatch.admit_input(id, event_types::USER, "after boot", "user", json!({})).await?;
  dispatch.dispatch_pending(id).await?;
  assert_eq!(launches.claimed().len(), 2);
  manager.recover_pending().await?;
  assert!(manager.tasks.lock().unwrap().contains_key(&trigger.id));
  assert!(copy.store.read_run_sync(id, "queued")?.unwrap().pid.is_none());
  Ok(())
}

/// A user message that reaches a due trigger's session before the boot walk queues ahead of the
/// wake, and the walk queues the wake once and changes neither input.
#[tokio::test]
async fn a_user_message_before_the_boot_walk_keeps_each_queued_input_once() {
  let (_home, features) = feature_context();
  let queue = "message-first-queue";
  add_task_node(&features, queue).await;
  let dispatch = queueing_dispatch(&features);
  let manager = manager_over(&features);
  let trigger = pending_trigger("synthetic-message-first", queue, near_future(0), Vec::new());
  manager.save_trigger(&trigger).await.expect("save the due trigger");
  dispatch
    .admit_input(queue, event_types::USER, "a message that arrives first", "user", json!({}))
    .await
    .expect("admit the user message");

  manager.recover_pending().await.expect("the boot walk");

  wait_for_wake(&manager, queue, &trigger.id).await;
  assert_eq!(dispatch.pending_inputs(queue).expect("read the pending inputs").len(), 2);
  assert_eq!(trigger_inputs(&dispatch, queue, &trigger.id), 1, "the wake is queued once");
}

/// The walk records the non-pending trigger files it read, and a later boot serves those rows
/// instead of opening the files. A file rewritten after its row was written no longer matches the
/// row, so the boot reads it and starts it.
#[tokio::test]
#[ignore = "integration"]
async fn the_trigger_index_serves_a_file_status_until_the_file_is_rewritten() {
  let (home, features) = feature_context();
  let manager = manager_over(&features);
  let mut filed =
    pending_trigger("synthetic-index-filed", SESSION_ID, near_future(3600), Vec::new());
  filed.status = TriggerStatus::Fired;
  // The index serves ended files that still lie at the top; a save would move this one.
  let path = trigger_files::trigger_path(&features.store.session_dir(SESSION_ID), &filed.id);
  std::fs::create_dir_all(path.parent().expect("a trigger directory")).expect("create it");
  std::fs::write(&path, serde_json::to_string(&filed).expect("serialize")).expect("file it");
  manager.recover_pending().await.expect("the recording walk");

  let file_name = format!("{}.json", filed.id);
  let stat = std::fs::metadata(&path).expect("the trigger file stats");
  let index = TriggerIndex::read(home.path());
  assert!(
    index.serves(SESSION_ID, &file_name, TriggerFileIdentity::of(&stat)),
    "the walk recorded the filed trigger"
  );

  crate::trigger_index::reset_served_count();
  manager.recover_pending().await.expect("the serving walk");
  assert!(crate::trigger_index::served_count() > 0, "the second walk served the filed file");
  assert!(
    !manager.tasks.lock().expect("trigger task map is not poisoned").contains_key(&filed.id),
    "a served file starts nothing"
  );

  // The status changes to pending by replacing the file, so the row no longer matches and the fit
  // is read.
  let mut pending = filed.clone();
  pending.status = TriggerStatus::Pending;
  pending.fire_at = near_future(3600);
  manager.save_trigger(&pending).await.expect("the trigger returns to pending");
  manager.recover_pending().await.expect("the walk after the rewrite");
  assert!(
    manager.tasks.lock().expect("trigger task map is not poisoned").contains_key(&filed.id),
    "a rewritten file is read and its pending status starts the trigger"
  );
  manager.cancel_trigger(SESSION_ID, &filed.id).await.expect("cancel the recovered waiter");
}

#[tokio::test]
async fn missing_local_pid_gets_the_gone_at_start_label() {
  let (_home, features) = feature_context();
  let manager = manager_value_over(&features);
  let trigger = pending_trigger("synthetic-gone", SESSION_ID, near_future(10), Vec::new());
  let target = LocalPid {
    kind: "local_pid".to_string(),
    pid: 1_000_000_000,
    exit_file: None,
    log: None,
    pid_start: None,
  };
  let WaitGroupOutcome { finished, still_alive, .. } =
    manager.wait_with_pidfd(&trigger, &[target]).await.expect("pidfd wait");
  assert_eq!(finished, ["1000000000 (gone at start)"]);
  assert!(still_alive.is_empty());
}

#[tokio::test]
async fn local_pid_timeout_keeps_the_live_process() {
  let (_home, features) = feature_context();
  let manager = manager_value_over(&features);
  let trigger = pending_trigger("synthetic-live", SESSION_ID, near_future(0), Vec::new());
  let target = LocalPid {
    kind: "local_pid".to_string(),
    pid: std::process::id() as i64,
    exit_file: None,
    log: None,
    pid_start: None,
  };
  let WaitGroupOutcome { finished, still_alive, .. } =
    manager.wait_with_pidfd(&trigger, std::slice::from_ref(&target)).await.expect("pidfd wait");
  assert!(finished.is_empty());
  assert_eq!(still_alive, [target.pid.to_string()]);
}

#[tokio::test]
async fn local_finished_label_reads_the_exit_file() {
  let (home, features) = feature_context();
  let manager = manager_value_over(&features);
  let exit_file = home.path().join("launch-exit");
  std::fs::write(&exit_file, "0\n").expect("exit code");
  let target = LocalPid {
    kind: "local_pid".to_string(),
    pid: 42,
    exit_file: Some(exit_file.display().to_string()),
    log: Some("/synthetic/log".to_string()),
    pid_start: None,
  };
  assert_eq!(
    manager.local_finished_label(&target, false).await.label,
    "42: exit 0, log /synthetic/log"
  );
}

#[tokio::test]
async fn missing_local_exit_file_states_no_exit_code() {
  let (_home, features) = feature_context();
  let manager = manager_value_over(&features);
  let target = LocalPid {
    kind: "local_pid".to_string(),
    pid: 42,
    exit_file: Some("/synthetic/missing-exit".to_string()),
    log: Some("/synthetic/log".to_string()),
    pid_start: None,
  };
  assert_eq!(
    manager.local_finished_label(&target, false).await.label,
    "42: exit file missing, log /synthetic/log"
  );
}

#[tokio::test]
async fn local_finished_label_without_exit_metadata_is_bare() {
  let (_home, features) = feature_context();
  let manager = manager_value_over(&features);
  let target = LocalPid {
    kind: "local_pid".to_string(),
    pid: 42,
    exit_file: None,
    log: None,
    pid_start: None,
  };
  assert_eq!(manager.local_finished_label(&target, false).await.label, "42");
}

#[test]
fn still_alive_label_keeps_the_log_path() {
  assert_eq!(still_alive_label("42", Some("/synthetic/log")), "42, log /synthetic/log");
}

#[test]
fn legacy_local_watch_target_loads_without_exit_fields() {
  let target: WatchTarget =
    serde_json::from_value(json!({ "kind": "local_pid", "pid": 42 })).expect("target");
  assert_eq!(
    target,
    WatchTarget::LocalPid { pid: 42, exit_file: None, log: None, pid_start: None }
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn schedule_route_accepts_mixed_watch_target_kinds() {
  let (home, features) = feature_context();
  add_session(&features, SESSION_ID);
  // The local pid must be alive at registration, so the test owns a live sleeper for it.
  let sleeper = spawn_sleeper();
  let local_pid = i64::from(sleeper.id());
  // The remote pid verify answers ALIVE first, then the remote Slurm verify answers its own probe.
  let ssh = json!({ "sequence": [
    probe_behavior("ALIVE\n", "", 0),
    probe_behavior("789|PENDING|0:0|\n@@charliebot-squeue@@\n@@charliebot-squeue-exit 0@@\n", "", 0),
  ] });
  let manager = fake_manager(Arc::clone(&features), home.path(), ssh, probe_behavior("", "", 0));
  let body = json!({
    "session_id": SESSION_ID,
    "delay_seconds": 30,
    "message": "mixed targets",
    "watch_targets": [
      { "kind": "local_pid", "pid": local_pid },
      { "kind": "remote_pid", "host": "synthetic-host", "pid": 456 },
      { "kind": "slurm_job", "host": "synthetic-cluster", "job_id": 789 },
    ],
  })
  .to_string();
  let response =
    send(&routes(&manager), Method::POST, "/api/internal/schedule-trigger", &body).await;
  assert_eq!(response.status(), StatusCode::OK, "{}", response_json(response).await);
  let stored = manager.list_triggers(SESSION_ID).await.expect("trigger list");
  assert_eq!(stored.len(), 1);
  assert_eq!(
    stored[0].watch_targets,
    vec![
      WatchTarget::LocalPid { pid: local_pid, exit_file: None, log: None, pid_start: None },
      WatchTarget::RemotePid {
        host: "synthetic-host".to_string(),
        pid: 456,
        exit_file: None,
        log: None,
        pid_start: None
      },
      WatchTarget::SlurmJob { host: Some("synthetic-cluster".to_string()), job_id: 789 },
    ]
  );
  end_sleeper(sleeper);
}

#[tokio::test]
#[ignore = "integration"]
async fn remote_pid_is_verified_before_its_trigger_is_saved() {
  let (home, features) = feature_context();
  let manager = fake_manager(
    Arc::clone(&features),
    home.path(),
    probe_behavior("ALIVE\n", "", 0),
    probe_behavior("", "", 0),
  );
  let target = WatchTarget::RemotePid {
    host: "synthetic-host".to_string(),
    pid: 41,
    exit_file: None,
    log: None,
    pid_start: None,
  };
  let trigger = manager
    .create_trigger(SESSION_ID, 3600, "remote wake", Some(vec![target.clone()]), None, None, true)
    .await
    .expect("ALIVE remote PID is accepted");
  assert_eq!(trigger.watch_targets, [target]);
  assert_eq!(manager.list_triggers(SESSION_ID).await.expect("trigger list"), [trigger]);
}

#[tokio::test]
#[ignore = "integration"]
async fn remote_pid_that_fails_verification_is_refused() {
  let (home, features) = feature_context();
  let manager = fake_manager(
    Arc::clone(&features),
    home.path(),
    probe_behavior("DEAD\n", "", 0),
    probe_behavior("", "", 0),
  );
  let error = manager
    .create_trigger(
      SESSION_ID,
      3600,
      "remote wake",
      Some(vec![WatchTarget::RemotePid {
        host: "synthetic-host".to_string(),
        pid: 41,
        exit_file: None,
        log: None,
        pid_start: None,
      }]),
      None,
      None,
      true,
    )
    .await
    .expect_err("DEAD remote PID is refused");
  assert_eq!(
    error.to_string(),
    "verify-on-create failed for remote watch target(s): synthetic-host:41 -> DEAD ('DEAD')"
  );
  assert!(manager.list_triggers(SESSION_ID).await.expect("trigger list").is_empty());
}

/// The registration of one local pid as a `--watch` target, with no end file.
async fn watch_local_pid(
  manager: &Arc<TriggerManager>,
  pid: u32,
) -> Result<PendingTrigger, TriggerCreateError> {
  let target =
    WatchTarget::LocalPid { pid: i64::from(pid), exit_file: None, log: None, pid_start: None };
  manager.create_trigger(SESSION_ID, 3600, "local wake", Some(vec![target]), None, None, true).await
}

/// Waits until the child has exited without being reaped, which is the zombie state.
fn wait_for_zombie(pid: u32) {
  let deadline = std::time::Instant::now() + Duration::from_secs(5);
  while charliebot_core::proc_identity::try_read_pid_stat(pid).expect("the child has a stat").state
    != "Z"
  {
    assert!(std::time::Instant::now() < deadline, "pid {pid} did not become a zombie");
    std::thread::sleep(Duration::from_millis(5));
  }
}

/// Waits until the process's short command name reads `name`.
fn wait_for_command_name(pid: u32, name: &str) {
  let deadline = std::time::Instant::now() + Duration::from_secs(5);
  while charliebot_core::proc_identity::read_command_name(pid)
    .expect("the child has a name")
    .trim_end()
    != name
  {
    assert!(std::time::Instant::now() < deadline, "pid {pid} did not show the command name {name}");
    std::thread::sleep(Duration::from_millis(5));
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn local_pid_that_has_ended_and_been_reaped_is_refused_before_it_is_saved() {
  let (_home, features) = feature_context();
  let manager = manager_over(&features);
  let mut child = std::process::Command::new("true").spawn().expect("true starts");
  let pid = child.id();
  child.wait().expect("reap the child");
  let error = watch_local_pid(&manager, pid).await.expect_err("a reaped pid is refused");
  assert!(matches!(error, TriggerCreateError::Verify(_)), "{error}");
  assert!(
    error.to_string().starts_with("verify-on-create failed for local watch target"),
    "{error}"
  );
  assert!(error.to_string().contains("gone"), "{error}");
  assert!(manager.list_triggers(SESSION_ID).await.expect("trigger list").is_empty());
}

#[tokio::test]
#[ignore = "integration"]
async fn local_pid_that_is_an_unreaped_zombie_is_refused_before_it_is_saved() {
  let (_home, features) = feature_context();
  let manager = manager_over(&features);
  let mut child =
    std::process::Command::new("sh").args(["-c", "exit 0"]).spawn().expect("sh starts");
  let pid = child.id();
  wait_for_zombie(pid);
  let error = watch_local_pid(&manager, pid).await.expect_err("a zombie pid is refused");
  assert!(error.to_string().contains("zombie"), "{error}");
  assert!(manager.list_triggers(SESSION_ID).await.expect("trigger list").is_empty());
  child.wait().expect("reap the zombie");
}

#[tokio::test]
#[ignore = "integration"]
async fn local_pid_that_is_a_launcher_wrapper_is_refused_before_it_is_saved() {
  use std::os::unix::process::CommandExt;

  let (_home, features) = feature_context();
  let manager = manager_over(&features);
  // Made a process-group leader, `setsid` forks its job and waits for it, so the pid keeps the
  // `setsid` command name.
  let mut child = std::process::Command::new("setsid")
    .args(["-w", "sh", "-c", "read -r release"])
    .process_group(0)
    .stdin(std::process::Stdio::piped())
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null())
    .spawn()
    .expect("setsid starts");
  let pid = child.id();
  wait_for_command_name(pid, "setsid");
  let error = watch_local_pid(&manager, pid).await.expect_err("a launcher pid is refused");
  assert!(error.to_string().contains("launcher"), "{error}");
  assert!(manager.list_triggers(SESSION_ID).await.expect("trigger list").is_empty());
  drop(child.stdin.take());
  child.wait().expect("reap the launcher and its released child");
}

#[tokio::test]
#[ignore = "integration"]
async fn live_local_pids_of_each_launch_shape_are_accepted() {
  let (_home, features) = feature_context();
  let manager = manager_over(&features);
  // `nohup` execs its job after the spawn returns, so the pid is watched once it reads the job's
  // command name.
  let mut launches = Vec::new();
  for (program, args, settled_name) in [
    ("sleep", vec!["600"], "sleep"),
    ("nohup", vec!["sleep", "600"], "sleep"),
    ("bash", vec!["-c", "read -r release"], "bash"),
  ] {
    let stdin =
      if program == "bash" { std::process::Stdio::piped() } else { std::process::Stdio::null() };
    let child = std::process::Command::new(program)
      .args(args)
      .stdin(stdin)
      .stdout(std::process::Stdio::null())
      .stderr(std::process::Stdio::null())
      .spawn()
      .expect("the launch starts");
    launches.push((child, settled_name));
  }
  for (child, settled_name) in launches {
    let pid = child.id();
    wait_for_command_name(pid, settled_name);
    let trigger = watch_local_pid(&manager, pid).await.expect("a live local pid is accepted");
    assert_eq!(
      trigger.watch_targets,
      [WatchTarget::LocalPid { pid: i64::from(pid), exit_file: None, log: None, pid_start: None }]
    );
    assert!(manager.cancel_trigger(SESSION_ID, &trigger.id).await.expect("cancel the trigger"));
    end_sleeper(child);
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn live_sh_held_wrapper_pid_is_accepted() {
  let (_home, features) = feature_context();
  let manager = manager_over(&features);
  let mut child = std::process::Command::new("sh")
    .args(["-c", "read -r release"])
    .stdin(std::process::Stdio::piped())
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null())
    .spawn()
    .expect("the held shell starts");
  let pid = child.id();
  wait_for_command_name(pid, "sh");
  let trigger = watch_local_pid(&manager, pid).await.expect("a live held shell pid is accepted");
  assert_eq!(
    trigger.watch_targets,
    [WatchTarget::LocalPid { pid: i64::from(pid), exit_file: None, log: None, pid_start: None }]
  );
  assert!(manager.cancel_trigger(SESSION_ID, &trigger.id).await.expect("cancel the trigger"));
  child.kill().expect("kill the held shell");
  child.wait().expect("reap the held shell");
}

/// Runs one probe command through the local shell, as the remote shell would, and returns its
/// stdout.
fn run_probe_shell(command: &str) -> String {
  let output =
    std::process::Command::new("sh").arg("-c").arg(command).output().expect("sh runs the probe");
  String::from_utf8_lossy(&output.stdout).into_owned()
}

fn last_probe_line(stdout: &str) -> &str {
  stdout.lines().last().expect("the probe prints a verdict")
}

#[test]
#[ignore = "integration"]
fn remote_probe_and_readback_answer_alive_dead_and_zombie_dead() {
  let target = |pid: u32| RemotePid {
    kind: REMOTE_PID_KIND.to_string(),
    host: "synthetic-host".to_string(),
    pid: i64::from(pid),
    exit_file: None,
    log: None,
    pid_start: None,
  };

  let sleeper = spawn_sleeper();
  let alive = sleeper.id();
  assert_eq!(
    last_probe_line(&run_probe_shell(&pid_probe_command(&target(alive), None, None))),
    PROBE_ALIVE_WORD
  );
  assert_eq!(
    last_probe_line(&run_probe_shell(&pid_readback_command(i64::from(alive), None))),
    PROBE_ALIVE_WORD
  );
  end_sleeper(sleeper);

  let mut reaped = std::process::Command::new("true").spawn().expect("true starts");
  let gone = reaped.id();
  reaped.wait().expect("reap the child");
  assert_eq!(
    last_probe_line(&run_probe_shell(&pid_probe_command(&target(gone), None, None))),
    PROBE_DEAD_WORD
  );
  assert_eq!(
    last_probe_line(&run_probe_shell(&pid_readback_command(i64::from(gone), None))),
    PROBE_DEAD_WORD
  );

  // `kill -0` succeeds for a zombie, so only the state check tells it from a live process.
  let mut zombie =
    std::process::Command::new("sh").args(["-c", "exit 0"]).spawn().expect("sh starts");
  let unreaped = zombie.id();
  wait_for_zombie(unreaped);
  assert_eq!(
    last_probe_line(&run_probe_shell(&pid_probe_command(&target(unreaped), None, None))),
    PROBE_DEAD_WORD
  );
  assert_eq!(
    last_probe_line(&run_probe_shell(&pid_readback_command(i64::from(unreaped), None))),
    PROBE_DEAD_WORD
  );
  zombie.wait().expect("reap the zombie");
}

#[test]
#[ignore = "integration"]
fn remote_probe_and_readback_fail_closed_when_process_state_is_unavailable() {
  let sleeper = spawn_sleeper();
  let pid = i64::from(sleeper.id());
  let target = RemotePid {
    kind: REMOTE_PID_KIND.to_string(),
    host: "synthetic-host".to_string(),
    pid,
    exit_file: None,
    log: None,
    pid_start: None,
  };
  for command in [pid_probe_command(&target, None, None), pid_readback_command(pid, None)] {
    let output = std::process::Command::new("/bin/sh")
      .arg("-c")
      .arg(command)
      .env("PATH", "")
      .output()
      .expect("sh runs the probe without ps on PATH");
    assert_eq!(last_probe_line(&String::from_utf8_lossy(&output.stdout)), PROBE_DEAD_WORD);
  }
  end_sleeper(sleeper);
}

#[tokio::test]
#[ignore = "integration"]
async fn remote_finished_label_reads_the_exit_file_over_ssh() {
  let (home, features) = feature_context();
  let manager = fake_manager(
    Arc::clone(&features),
    home.path(),
    probe_behavior("7\n", "", 0),
    probe_behavior("", "", 0),
  );
  let target = RemotePid {
    kind: "remote_pid".to_string(),
    host: "synthetic-host".to_string(),
    pid: 41,
    exit_file: Some("/synthetic/exit file".to_string()),
    log: Some("/synthetic/remote log".to_string()),
    pid_start: None,
  };
  let (finish, end) = manager
    .remote_finish(&target, "synthetic-trigger", &dead_probe(), time::OffsetDateTime::now_utc())
    .await;
  assert_eq!(finish.label, "synthetic-host:41: exit 7, log /synthetic/remote log");
  assert_eq!(end.end_at, None, "a static-output fake prints no date or mtime line");
}

#[tokio::test]
#[ignore = "integration"]
async fn remote_finished_label_names_a_missing_exit_file() {
  let (home, features) = feature_context();
  let manager = fake_manager(
    Arc::clone(&features),
    home.path(),
    probe_behavior("", "", 1),
    probe_behavior("", "", 0),
  );
  let target = RemotePid {
    kind: "remote_pid".to_string(),
    host: "synthetic-host".to_string(),
    pid: 41,
    exit_file: Some("/synthetic/missing-exit".to_string()),
    log: None,
    pid_start: None,
  };
  let (finish, _) = manager
    .remote_finish(&target, "synthetic-trigger", &dead_probe(), time::OffsetDateTime::now_utc())
    .await;
  assert_eq!(finish.label, "synthetic-host:41: exit file missing");
}

#[tokio::test]
#[ignore = "integration"]
async fn remote_finished_label_without_exit_metadata_is_bare() {
  let (_home, features) = feature_context();
  let manager = manager_value_over(&features);
  let target = RemotePid {
    kind: "remote_pid".to_string(),
    host: "synthetic-host".to_string(),
    pid: 41,
    exit_file: None,
    log: None,
    pid_start: None,
  };
  let (finish, end) = manager
    .remote_finish(&target, "synthetic-trigger", &dead_probe(), time::OffsetDateTime::now_utc())
    .await;
  assert_eq!(finish.label, "synthetic-host:41");
  assert_eq!(end.end_at, None, "a pid-only target without an end file records no end");
}

/// A DEAD probe outcome without any readback lines, for the label tests.
fn dead_probe() -> PidProbeOutcome {
  PidProbeOutcome {
    status: ProbeStatus::Dead,
    raw: String::new(),
    read: end_record::PidProbeRead { now_ns: None, end_ns: None },
    local_mid_ns: None,
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn remote_pid_timeout_keeps_its_log_path() {
  let (home, features) = feature_context();
  let manager = fake_manager(
    Arc::clone(&features),
    home.path(),
    probe_behavior("ALIVE\n", "", 0),
    probe_behavior("", "", 0),
  );
  let trigger = pending_trigger("synthetic-remote-live", SESSION_ID, near_future(0), Vec::new());
  let target = RemotePid {
    kind: "remote_pid".to_string(),
    host: "synthetic-host".to_string(),
    pid: 41,
    exit_file: None,
    log: Some("/synthetic/remote log".to_string()),
    pid_start: None,
  };
  let WaitGroupOutcome { finished, still_alive, .. } =
    manager.wait_with_remote_probe(&trigger, &[target]).await.expect("remote wait");
  assert!(finished.is_empty());
  assert_eq!(still_alive, ["synthetic-host:41, log /synthetic/remote log"]);
}

fn held_pid_target(pid: i64) -> RemotePid {
  RemotePid {
    kind: REMOTE_PID_KIND.to_string(),
    host: "synthetic-host".to_string(),
    pid,
    exit_file: None,
    log: None,
    pid_start: None,
  }
}

fn held_pid(pid: i64) -> HeldTarget {
  HeldTarget::Pid { host: "synthetic-host".to_string(), pid }
}

fn spawn_sleeper() -> std::process::Child {
  std::process::Command::new("sleep").arg("600").spawn().expect("spawn a live sleeper")
}

/// The kill and reap of a sleeper. A reaped pid stops answering `kill -0`, as a finished remote job
/// does.
fn end_sleeper(mut child: std::process::Child) {
  child.kill().expect("kill the sleeper");
  child.wait().expect("reap the sleeper");
}

#[test]
fn held_session_argv_opens_its_own_connection() {
  let argv = held_ssh_argv("fake-ssh".to_string())("synthetic-host", "sh -c 'true'")
    .expect("the held argv builds");
  assert_eq!(argv[0], "fake-ssh", "the held argv runs the configured program: {argv:?}");
  assert!(argv.iter().all(|arg| !arg.contains("Control")), "no ControlMaster option: {argv:?}");
  assert!(argv.contains(&"BatchMode=yes".to_string()), "the held ssh never prompts: {argv:?}");
}

const SACCT_RUNNING_ROW: &str = "473328|RUNNING|0:0|\n";
const SACCT_COMPLETED_ROW: &str = "473328|COMPLETED|0:0|2026-11-08T01:00:00\n";
/// The empty squeue section a scripted probe output carries after its sacct rows.
const SQUEUE_EMPTY_TRAILER: &str = "@@charliebot-squeue@@\n@@charliebot-squeue-exit 0@@\n";

#[tokio::test]
#[ignore = "integration"]
async fn held_end_wakes_a_pid_wait_before_its_interval_probe() {
  let (home, features) = feature_context();
  let manager = fake_probe_manager(
    Arc::clone(&features),
    home.path(),
    json!({ "run_remote": true }),
    probe_behavior("", "", 0),
    probe_behavior("", "", 0),
    Duration::from_secs(3600),
  )
  .with_held_session(true, PRODUCTION_TIMING);
  let child = spawn_sleeper();
  let pid = i64::from(child.id());
  let trigger = pending_trigger("synthetic-held-pid", SESSION_ID, near_future(3600), Vec::new());
  let killer = async {
    sleep(Duration::from_millis(300)).await;
    end_sleeper(child);
  };
  let targets = [held_pid_target(pid)];
  let (waited, ()) = tokio::join!(manager.wait_with_remote_probe(&trigger, &targets), killer);
  let WaitGroupOutcome { finished, still_alive, .. } = waited.expect("remote wait");
  assert!(still_alive.is_empty());
  assert_eq!(finished, [format!("synthetic-host:{pid}")]);
  assert!(held_session_starts(home.path()) >= 1, "a held session carried the end");
}

#[tokio::test]
#[ignore = "integration"]
async fn pid_end_reported_by_both_paths_wakes_once() {
  let (home, features) = feature_context();
  let manager = fake_probe_manager(
    Arc::clone(&features),
    home.path(),
    json!({ "run_remote": true }),
    probe_behavior("", "", 0),
    probe_behavior("", "", 0),
    Duration::from_millis(2),
  )
  .with_held_session(true, PRODUCTION_TIMING);
  let child = spawn_sleeper();
  let pid = i64::from(child.id());
  let trigger = pending_trigger("synthetic-held-both", SESSION_ID, near_future(3600), Vec::new());
  let killer = async {
    sleep(Duration::from_millis(300)).await;
    end_sleeper(child);
  };
  let targets = [held_pid_target(pid)];
  let (waited, ()) = tokio::join!(manager.wait_with_remote_probe(&trigger, &targets), killer);
  let WaitGroupOutcome { finished, .. } = waited.expect("remote wait");
  assert_eq!(finished.len(), 1, "an end that both paths report wakes the wait once");
}

#[tokio::test]
#[ignore = "integration"]
async fn held_end_wakes_a_slurm_wait_before_its_interval_probe() {
  let (home, features) = feature_context();
  let sacct = json!({
    "sequence": [
      probe_behavior(SACCT_RUNNING_ROW, "", 0),
      probe_behavior(SACCT_RUNNING_ROW, "", 0),
      probe_behavior(SACCT_COMPLETED_ROW, "", 0),
    ]
  });
  let manager = fake_probe_manager(
    Arc::clone(&features),
    home.path(),
    json!({ "run_remote": true }),
    sacct,
    probe_behavior("", "", 0),
    Duration::from_secs(3600),
  )
  .with_held_session(true, PRODUCTION_TIMING);
  let trigger = pending_trigger("synthetic-held-slurm", SESSION_ID, near_future(3600), Vec::new());
  let targets = [SlurmJob {
    kind: SLURM_JOB_KIND.to_string(),
    host: Some("synthetic-host".to_string()),
    job_id: 473328,
  }];
  let outcome = manager.wait_with_sacct(&trigger, &targets).await.expect("slurm wait");
  let (finished, still_alive) = (outcome.finished, outcome.still_alive);
  assert!(still_alive.is_empty());
  assert_eq!(finished.len(), 1, "{finished:?}");
  assert!(finished[0].starts_with("synthetic-host:slurm:473328: COMPLETED"), "{finished:?}");
}

#[tokio::test]
#[ignore = "integration"]
async fn silent_held_session_is_killed_and_reconnects() {
  let (home, features) = feature_context();
  let timing = held_session::HeldTiming {
    silence: Duration::from_millis(300),
    reconnect_pause: Duration::from_millis(50),
  };
  let manager = fake_probe_manager(
    Arc::clone(&features),
    home.path(),
    json!({ "run_remote": true }),
    probe_behavior("", "", 0),
    probe_behavior("", "", 0),
    Duration::from_secs(3600),
  )
  .with_held_session(true, timing);
  let child = spawn_sleeper();
  let pid = i64::from(child.id());
  let watch = manager.held.watch("synthetic-held-silence", vec![held_pid(pid)]);
  // The script prints its first heartbeat and then stays quiet for thirty seconds, so each session
  // goes silent.
  wait_until(|| held_session_starts(home.path()) >= 3, "reconnects after silence").await;
  drop(watch);
  end_sleeper(child);
}

#[tokio::test]
#[ignore = "integration"]
async fn reopened_session_reports_an_end_inside_the_gap() {
  let (home, features) = feature_context();
  let manager = fake_probe_manager(
    Arc::clone(&features),
    home.path(),
    json!({ "run_remote": true }),
    probe_behavior("", "", 0),
    probe_behavior("", "", 0),
    Duration::from_secs(3600),
  )
  .with_held_session(true, PRODUCTION_TIMING);
  let alive = spawn_sleeper();
  let alive_pid = i64::from(alive.id());
  let first = manager.held.watch("synthetic-held-first", vec![held_pid(alive_pid)]);
  wait_until(|| held_session_starts(home.path()) >= 1, "the first held session").await;
  // The second wait names a pid that ended before it registered. Only the reopened session's first
  // pass can report it, because the interval probe is an hour away.
  let gone = spawn_sleeper();
  let gone_pid = i64::from(gone.id());
  end_sleeper(gone);
  let mut second = manager.held.watch("synthetic-held-second", vec![held_pid(gone_pid)]);
  let end = timeout(Duration::from_secs(20), second.recv())
    .await
    .expect("the reopened session reports the end");
  assert_eq!(end, HeldEnd::Pid { host: "synthetic-host".to_string(), pid: gone_pid });
  assert!(held_session_starts(home.path()) >= 2, "the wait-set change reopened the session");
  drop(first);
  drop(second);
  end_sleeper(alive);
}

#[tokio::test]
#[ignore = "integration"]
async fn a_watch_that_names_a_reported_pid_reopens_the_session() {
  let (home, features) = feature_context();
  let manager = fake_probe_manager(
    Arc::clone(&features),
    home.path(),
    json!({ "run_remote": true }),
    probe_behavior("", "", 0),
    probe_behavior("", "", 0),
    Duration::from_secs(3600),
  )
  .with_held_session(true, PRODUCTION_TIMING);
  let alive = spawn_sleeper();
  let alive_pid = i64::from(alive.id());
  let gone = spawn_sleeper();
  let gone_pid = i64::from(gone.id());
  let mut first =
    manager.held.watch("synthetic-held-existing", vec![held_pid(alive_pid), held_pid(gone_pid)]);
  wait_until(|| held_session_starts(home.path()) >= 1, "the first held session").await;
  end_sleeper(gone);
  let end =
    timeout(Duration::from_secs(20), first.recv()).await.expect("the first watch reports the end");
  assert_eq!(end, HeldEnd::Pid { host: "synthetic-host".to_string(), pid: gone_pid });
  // A second wait names the pid the running script already reported. Only a reopened session can
  // report it again, because the running script dropped the pid from its watch set. Reusing it
  // leaves this wait to the interval probe, an hour away.
  let mut second = manager.held.watch("synthetic-held-late", vec![held_pid(gone_pid)]);
  let end = timeout(Duration::from_secs(20), second.recv())
    .await
    .expect("the reopened session reports the end");
  assert_eq!(end, HeldEnd::Pid { host: "synthetic-host".to_string(), pid: gone_pid });
  assert!(held_session_starts(home.path()) >= 2, "the late watch reopened the session");
  drop(second);
  drop(first);
  end_sleeper(alive);
}

#[tokio::test]
#[ignore = "integration"]
async fn a_resubscribed_pid_is_reported_again() {
  let (home, features) = feature_context();
  let manager = fake_probe_manager(
    Arc::clone(&features),
    home.path(),
    json!({ "run_remote": true }),
    probe_behavior("", "", 0),
    probe_behavior("", "", 0),
    Duration::from_secs(3600),
  )
  .with_held_session(true, PRODUCTION_TIMING);
  let child = spawn_sleeper();
  let pid = i64::from(child.id());
  let mut watch = manager.held.watch("synthetic-held-rearm", vec![held_pid(pid)]);
  wait_until(|| held_session_starts(home.path()) >= 1, "the held session").await;
  end_sleeper(child);
  let end = timeout(Duration::from_secs(20), watch.recv()).await.expect("the first end");
  assert_eq!(end, HeldEnd::Pid { host: "synthetic-host".to_string(), pid });
  // A readback that still finds the pid alive takes the target back, and the reopened session
  // reports it again. Without the call the watch keeps no target and only the interval probe would
  // see a later end.
  let starts = held_session_starts(home.path());
  watch.resubscribe(held_pid(pid));
  let end = timeout(Duration::from_secs(20), watch.recv())
    .await
    .expect("the reopened session reports the pid");
  assert_eq!(end, HeldEnd::Pid { host: "synthetic-host".to_string(), pid });
  assert!(held_session_starts(home.path()) > starts, "the re-armed target reopened the session");
}

#[tokio::test]
#[ignore = "integration"]
async fn startup_recovery_opens_the_held_session_at_once() {
  let (home, features) = feature_context();
  let manager = Arc::new(
    fake_probe_manager(
      Arc::clone(&features),
      home.path(),
      json!({ "run_remote": true }),
      probe_behavior("", "", 0),
      probe_behavior("", "", 0),
      Duration::from_secs(3600),
    )
    .with_held_session(true, PRODUCTION_TIMING),
  );
  let child = spawn_sleeper();
  let pid = i64::from(child.id());
  let targets = vec![WatchTarget::RemotePid {
    host: "synthetic-host".to_string(),
    pid,
    exit_file: None,
    log: None,
    pid_start: None,
  }];
  let trigger = pending_trigger("synthetic-held-recovery", SESSION_ID, near_future(3600), targets);
  manager.save_trigger(&trigger).await.expect("save the pending trigger");
  manager.recover_pending().await.expect("recover pending triggers");
  wait_until(|| held_session_starts(home.path()) >= 1, "the recovered held session").await;
  manager.cancel_trigger(SESSION_ID, &trigger.id).await.expect("cancel the recovered trigger");
  end_sleeper(child);
}

#[tokio::test]
#[ignore = "integration"]
async fn switch_off_runs_only_the_interval_probes() {
  let (home, features) = feature_context();
  let manager = fake_probe_manager(
    Arc::clone(&features),
    home.path(),
    json!({ "run_remote": true }),
    probe_behavior("", "", 0),
    probe_behavior("", "", 0),
    Duration::from_millis(2),
  )
  .with_held_session(false, PRODUCTION_TIMING);
  let child = spawn_sleeper();
  let pid = i64::from(child.id());
  let trigger =
    pending_trigger("synthetic-held-switch-off", SESSION_ID, near_future(3600), Vec::new());
  let killer = async {
    sleep(Duration::from_millis(300)).await;
    end_sleeper(child);
  };
  let targets = [held_pid_target(pid)];
  let (waited, ()) = tokio::join!(manager.wait_with_remote_probe(&trigger, &targets), killer);
  let WaitGroupOutcome { finished, .. } = waited.expect("remote wait");
  assert_eq!(finished.len(), 1);
  assert_eq!(held_session_starts(home.path()), 0, "no held session opens with the switch off");
  assert!(pid_probe_runs(home.path()) >= 1, "the interval probes carried the wait");
}

#[tokio::test]
#[ignore = "integration"]
async fn remote_slurm_terminal_state_has_the_label() {
  let (home, features) = feature_context();
  let manager = fake_manager(
    Arc::clone(&features),
    home.path(),
    probe_behavior(&format!("123|COMPLETED|0:0|\n{SQUEUE_EMPTY_TRAILER}"), "", 0),
    probe_behavior("", "", 0),
  );
  let trigger = pending_trigger("synthetic-slurm", SESSION_ID, near_future(10), Vec::new());
  let target = SlurmJob {
    kind: "slurm_job".to_string(),
    host: Some("synthetic-host".to_string()),
    job_id: 123,
  };
  let outcome = manager.wait_with_sacct(&trigger, &[target]).await.expect("remote SLURM wait");
  let (finished, still_alive) = (outcome.finished, outcome.still_alive);
  assert_eq!(finished, ["synthetic-host:slurm:123: COMPLETED 0:0"]);
  assert!(still_alive.is_empty());
}

#[tokio::test]
#[ignore = "integration"]
async fn unreachable_remote_slurm_group_reports_its_probe_error() {
  let (home, features) = feature_context();
  let manager = fake_manager(
    Arc::clone(&features),
    home.path(),
    probe_behavior("", "synthetic ssh refusal\n", 255),
    probe_behavior("", "", 0),
  );
  let trigger = pending_trigger("synthetic-slurm-dark", SESSION_ID, near_future(10), Vec::new());
  let target = SlurmJob {
    kind: "slurm_job".to_string(),
    host: Some("synthetic-host".to_string()),
    job_id: 123,
  };
  let outcome = manager.wait_with_sacct(&trigger, &[target]).await.expect("remote SLURM wait");
  let (finished, still_alive) = (outcome.finished, outcome.still_alive);
  assert!(finished.is_empty());
  assert_eq!(
    still_alive,
    ["synthetic-host:slurm:123 (unreachable 0m: sacct exit 255: synthetic ssh refusal)"]
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn local_slurm_terminal_state_has_the_label() {
  let (home, features) = feature_context();
  let manager = fake_manager(
    Arc::clone(&features),
    home.path(),
    probe_behavior("", "", 0),
    probe_behavior("123|COMPLETED|0:0|\n", "", 0),
  );
  let trigger = pending_trigger("synthetic-local-slurm", SESSION_ID, near_future(10), Vec::new());
  let target = SlurmJob { kind: "slurm_job".to_string(), host: None, job_id: 123 };
  let outcome = manager.wait_with_sacct(&trigger, &[target]).await.expect("local SLURM wait");
  let (finished, still_alive) = (outcome.finished, outcome.still_alive);
  assert_eq!(finished, ["slurm:123: COMPLETED 0:0"]);
  assert!(still_alive.is_empty());
}

#[tokio::test]
#[ignore = "integration"]
async fn held_pending_job_fires_with_slurms_reason() {
  let (home, features) = feature_context();
  let manager = fake_manager_with_squeue(
    Arc::clone(&features),
    home.path(),
    probe_behavior("", "", 0),
    probe_behavior("123|PENDING|0:0|\n", "", 0),
    probe_behavior("123|PENDING|JobHeldUser\n", "", 0),
  );
  let trigger =
    pending_trigger("synthetic-held-pending", SESSION_ID, near_future(3600), Vec::new());
  let target = SlurmJob { kind: "slurm_job".to_string(), host: None, job_id: 123 };
  let outcome = manager.wait_with_sacct(&trigger, &[target]).await.expect("local SLURM wait");
  let (finished, still_alive, held) = (outcome.finished, outcome.still_alive, outcome.held);
  assert!(finished.is_empty(), "a held job is not a finished job: {finished:?}");
  assert!(still_alive.is_empty(), "the wait ends on the hold: {still_alive:?}");
  assert_eq!(held, ["slurm:123: PENDING (JobHeldUser)"]);
}

#[tokio::test]
#[ignore = "integration"]
async fn requeued_launch_failure_reports_the_remote_hold_reason() {
  let (home, features) = feature_context();
  let manager = fake_manager(
    Arc::clone(&features),
    home.path(),
    probe_behavior(
      "123|PENDING|0:0|\n@@charliebot-squeue@@\n123|PENDING|JobLaunchFailure\n@@charliebot-squeue-exit 0@@\n",
      "",
      0,
    ),
    probe_behavior("", "", 0),
  );
  let trigger =
    pending_trigger("synthetic-launch-failure", SESSION_ID, near_future(3600), Vec::new());
  let target = SlurmJob {
    kind: "slurm_job".to_string(),
    host: Some("synthetic-host".to_string()),
    job_id: 123,
  };
  let outcome = manager.wait_with_sacct(&trigger, &[target]).await.expect("remote SLURM wait");
  let (finished, still_alive, held) = (outcome.finished, outcome.still_alive, outcome.held);
  assert!(finished.is_empty());
  assert!(still_alive.is_empty());
  assert_eq!(held, ["synthetic-host:slurm:123: PENDING (JobLaunchFailure)"]);
}

#[tokio::test]
#[ignore = "integration"]
async fn ordinary_pending_reason_keeps_waiting() {
  let (home, features) = feature_context();
  let manager = fake_manager_with_squeue(
    Arc::clone(&features),
    home.path(),
    probe_behavior("", "", 0),
    probe_behavior("123|PENDING|0:0|\n", "", 0),
    probe_behavior("123|PENDING|Priority\n", "", 0),
  );
  // The deadline is already here, so the one probe runs and the wait reports what it saw.
  let trigger =
    pending_trigger("synthetic-pending-priority", SESSION_ID, near_future(0), Vec::new());
  let target = SlurmJob { kind: "slurm_job".to_string(), host: None, job_id: 123 };
  let outcome = manager.wait_with_sacct(&trigger, &[target]).await.expect("local SLURM wait");
  let (finished, still_alive, held) = (outcome.finished, outcome.still_alive, outcome.held);
  assert!(finished.is_empty());
  assert!(held.is_empty(), "an ordinary pending reason is not a hold: {held:?}");
  assert_eq!(still_alive, ["slurm:123"]);
}

#[tokio::test]
#[ignore = "integration"]
async fn held_job_keeps_a_running_job_in_the_wake() {
  let (home, features) = feature_context();
  let manager = fake_manager_with_squeue(
    Arc::clone(&features),
    home.path(),
    probe_behavior("", "", 0),
    probe_behavior("123|PENDING|0:0|\n124|RUNNING|0:0|\n", "", 0),
    probe_behavior("123|PENDING|JobHeldAdmin\n", "", 0),
  );
  let trigger =
    pending_trigger("synthetic-held-and-running", SESSION_ID, near_future(3600), Vec::new());
  let targets = [
    SlurmJob { kind: "slurm_job".to_string(), host: None, job_id: 123 },
    SlurmJob { kind: "slurm_job".to_string(), host: None, job_id: 124 },
  ];
  let outcome = manager.wait_with_sacct(&trigger, &targets).await.expect("local SLURM wait");
  let (finished, still_alive, held) = (outcome.finished, outcome.still_alive, outcome.held);
  assert!(finished.is_empty());
  assert_eq!(held, ["slurm:123: PENDING (JobHeldAdmin)"]);
  assert_eq!(still_alive, ["slurm:124"]);
}

#[tokio::test]
#[ignore = "integration"]
async fn held_job_at_registration_is_reported() {
  let (home, features) = feature_context();
  let manager = fake_manager(
    Arc::clone(&features),
    home.path(),
    probe_behavior(
      "123|PENDING|0:0|\n@@charliebot-squeue@@\n123|PENDING|JobHeldUser\n@@charliebot-squeue-exit 0@@\n",
      "",
      0,
    ),
    probe_behavior("", "", 0),
  );
  let targets = [SlurmJob {
    kind: "slurm_job".to_string(),
    host: Some("synthetic-host".to_string()),
    job_id: 123,
  }];
  let observed =
    manager.verify_remote_slurm(&targets, "synthetic-verify").await.expect("verify held job");
  assert_eq!(
    observed.get("synthetic-host:slurm:123").and_then(Value::as_str),
    Some("PENDING (JobHeldUser)")
  );
}

#[test]
fn slurm_hold_reasons_are_named() {
  for reason in ["JobHeldUser", "JobHeldAdmin", "JobLaunchFailure"] {
    assert!(is_slurm_hold_reason(reason), "{reason}");
  }
  for reason in ["Priority", "Resources", "Dependency", "None", ""] {
    assert!(!is_slurm_hold_reason(reason), "{reason}");
  }
}

#[test]
fn a_held_reason_fires_only_a_job_that_still_waits() {
  let reading = SacctReading {
    states: HashMap::new(),
    reasons: HashMap::from([(1, "JobHeldUser".to_string())]),
    error: None,
    prefix: end_record::SacctProbePrefix { now_ns: None, zone_seconds: None },
    local_mid_ns: None,
  };
  assert_eq!(reading.held_reason(1, "PENDING"), Some("JobHeldUser"));
  assert_eq!(reading.held_reason(1, "REQUEUED"), Some("JobHeldUser"));
  assert_eq!(reading.held_reason(1, "RUNNING"), None, "a running job is still watched");
  assert_eq!(reading.held_reason(2, "PENDING"), None, "a job without a reason waits");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_held_job_ends_a_mixed_wait_before_the_live_pid() {
  let (home, features) = feature_context();
  let manager = fake_manager_with_squeue(
    Arc::clone(&features),
    home.path(),
    probe_behavior("", "", 0),
    probe_behavior("123|PENDING|0:0|\n", "", 0),
    probe_behavior("123|PENDING|JobHeldUser\n", "", 0),
  );
  let child = spawn_sleeper();
  let pid = i64::from(child.id());
  let trigger = pending_trigger(
    "synthetic-mixed-hold",
    SESSION_ID,
    near_future(3600),
    vec![
      WatchTarget::LocalPid { pid, exit_file: None, log: None, pid_start: None },
      WatchTarget::SlurmJob { host: None, job_id: 123 },
    ],
  );
  let outcome = manager.wait_for_trigger(&trigger).await.expect("mixed wait");
  end_sleeper(child);
  assert_eq!(outcome.reason, WaitReason::Held);
  assert_eq!(outcome.held, ["slurm:123: PENDING (JobHeldUser)"]);
  assert_eq!(
    outcome.still_alive,
    [pid.to_string()],
    "the live pid still waits when the hold wakes the trigger"
  );
}

#[test]
fn unsettled_target_labels_distinguishes_settled_and_waiting() {
  let targets = vec![
    WatchTarget::LocalPid { pid: 42, exit_file: None, log: None, pid_start: None },
    WatchTarget::LocalPid { pid: 43, exit_file: None, log: None, pid_start: None },
    WatchTarget::RemotePid {
      host: "host-a".to_string(),
      pid: 10,
      exit_file: None,
      log: None,
      pid_start: None,
    },
    WatchTarget::RemotePid {
      host: "host-a".to_string(),
      pid: 11,
      exit_file: None,
      log: None,
      pid_start: None,
    },
    WatchTarget::SlurmJob { host: None, job_id: 12 },
    WatchTarget::SlurmJob { host: None, job_id: 123 },
  ];
  let finished =
    vec!["42".to_string(), "host-a:10".to_string(), "slurm:123: COMPLETED 0:0".to_string()];
  let held = vec!["slurm:12: PENDING (JobHeldUser)".to_string()];
  let unsettled = unsettled_target_labels(&targets, &finished, &held);
  assert_eq!(unsettled, ["43", "host-a:11"]);
}

#[tokio::test]
#[ignore = "integration"]
async fn a_held_job_ends_a_multi_host_slurm_wait() {
  let (home, features) = feature_context();
  let manager = fake_manager(
    Arc::clone(&features),
    home.path(),
    probe_behavior(
      "123|PENDING|0:0|\n@@charliebot-squeue@@\n123|PENDING|JobHeldUser\n@@charliebot-squeue-exit 0@@\n",
      "",
      0,
    ),
    probe_behavior("456|RUNNING|0:0|\n", "", 0),
  );
  let trigger =
    pending_trigger("synthetic-multi-host-hold", SESSION_ID, near_future(3600), Vec::new());
  let targets = [
    SlurmJob {
      kind: "slurm_job".to_string(),
      host: Some("synthetic-host".to_string()),
      job_id: 123,
    },
    SlurmJob { kind: "slurm_job".to_string(), host: None, job_id: 456 },
  ];
  let outcome = manager.wait_with_sacct(&trigger, &targets).await.expect("slurm wait");
  assert_eq!(outcome.held, ["synthetic-host:slurm:123: PENDING (JobHeldUser)"]);
}

#[test]
fn slurm_probe_reads_rows_and_reasons() {
  // The remote probe leads with an epoch line and a zone line. The zone reads like a signed
  // integer.
  let stdout = "1794574841.298676920\n-0800\n1|PENDING|0:0|Unknown\n2|RUNNING|0:0|\n@@charliebot-squeue@@\n\
                  1|PENDING|JobHeldUser\n@@charliebot-squeue-exit 0@@\n";
  let probe = read_slurm_probe(stdout).expect("the probe parses");
  assert_eq!(probe.states[&1].state, "PENDING");
  assert_eq!(probe.reasons[&1], "JobHeldUser");
  assert!(!probe.reasons.contains_key(&2), "a running job states no reason");
  assert!(is_zone_line("-0800") && is_zone_line("+0530"));
  assert!(!is_zone_line("1234") && !is_zone_line("+05300"));
}

#[test]
fn slurm_probe_fails_loud_on_unreadable_output() {
  let no_marker = read_slurm_probe("1|PENDING|0:0|Unknown\n@@charliebot-squeue-exit 0@@\n")
    .expect_err("no marker");
  assert!(no_marker.contains("marker"), "{no_marker}");
  let short_row =
    read_slurm_probe("1|PENDING|0:0\n@@charliebot-squeue@@\n@@charliebot-squeue-exit 0@@\n")
      .expect_err("a sacct row names four columns");
  assert!(short_row.contains("sacct row"), "{short_row}");
  let short_squeue =
    read_slurm_probe("@@charliebot-squeue@@\n1|PENDING\n@@charliebot-squeue-exit 0@@\n")
      .expect_err("a squeue row names three columns");
  assert!(short_squeue.contains("squeue row"), "{short_squeue}");
  let squeue_failure = read_slurm_probe("@@charliebot-squeue@@\n@@charliebot-squeue-exit 127@@\n")
    .expect_err("a failed squeue is not an empty reason list");
  assert!(squeue_failure.contains("squeue exit 127"), "{squeue_failure}");
  assert!(read_slurm_probe("@@charliebot-squeue@@\n@@charliebot-squeue-exit 1@@\n").is_ok());
  let no_status = read_slurm_probe("@@charliebot-squeue@@\n").expect_err("no status line");
  assert!(no_status.contains("status line"), "{no_status}");
}

#[test]
fn a_cmd_readback_waits_for_no_recorder_file() {
  let remote = pid_readback_command(41, None);
  assert!(!remote.contains("watch-"), "a `--cmd` target has no recorder end file: {remote}");
  assert!(!remote.contains("sleep"), "a `--cmd` readback waits for nothing: {remote}");
  assert!(remote.contains("kill -0 41"), "{remote}");
}

#[test]
fn mixed_watch_groups_keep_the_first_seen_kind_order() {
  let targets = [
    WatchTarget::SlurmJob { host: None, job_id: 789 },
    WatchTarget::RemotePid {
      host: "synthetic-host".to_string(),
      pid: 456,
      exit_file: None,
      log: None,
      pid_start: None,
    },
    WatchTarget::LocalPid { pid: 1_000_000_000, exit_file: None, log: None, pid_start: None },
  ];
  let groups = wait_groups(&targets);
  assert!(matches!(
    groups.as_slice(),
    [WaitGroup::Slurm(slurm), WaitGroup::Remote(remote), WaitGroup::Local(local)]
      if slurm.len() == 1 && remote.len() == 1 && local.len() == 1
  ));
}

#[tokio::test]
#[ignore = "integration"]
async fn local_slurm_creation_fails_when_sacct_is_missing() {
  let (home, features) = feature_context();
  let bin = home.path().join("fake-bin");
  std::fs::create_dir_all(&bin).expect("fake bin directory");
  std::os::unix::fs::symlink(fake_probe_bin(), bin.join("fake-ssh")).expect("link fake ssh");
  let behavior = json!({ "fake-ssh": probe_behavior("", "", 0) });
  std::fs::write(
    bin.join("probe.json"),
    serde_json::to_vec(&behavior).expect("serialize probe behavior"),
  )
  .expect("write probe behavior");
  let manager = Arc::new(manager_value_over(&features).test_probe_setup(
    &bin.join("fake-ssh"),
    &home.path().join("missing-sacct"),
    &home.path().join("synthetic-home/.ssh/controlmasters"),
    Duration::from_millis(2),
  ));
  let error = manager
    .create_trigger(
      SESSION_ID,
      60,
      "local slurm",
      Some(vec![WatchTarget::SlurmJob { host: None, job_id: 123 }]),
      None,
      None,
      true,
    )
    .await
    .expect_err("local sacct is required");
  assert_eq!(
    error.to_string(),
    "sacct unavailable: cannot watch a SLURM job on a host without slurm"
  );
}

#[test]
fn fire_suffix_matches_outcomes() {
  assert_eq!(
    format_suffix(WaitReason::Completed, &["slurm:123: COMPLETED 0:0".to_string()], &[], &[]),
    " (finished: slurm:123: COMPLETED 0:0)"
  );
  assert_eq!(
    format_suffix(
      WaitReason::Timeout,
      &["42".to_string()],
      &[],
      &["synthetic-host:43".to_string()]
    ),
    " (finished: 42; still alive: synthetic-host:43)"
  );
  assert_eq!(
    format_suffix(WaitReason::Timeout, &[], &[], &["42".to_string()]),
    " (still alive: 42)"
  );
  assert_eq!(
    format_suffix(
      WaitReason::Held,
      &[],
      &["remote-host-b:slurm:537333: PENDING (JobLaunchFailure)".to_string()],
      &[]
    ),
    " (held: remote-host-b:slurm:537333: PENDING (JobLaunchFailure))"
  );
  assert_eq!(
    format_suffix(
      WaitReason::Held,
      &["42".to_string()],
      &["slurm:123: PENDING (JobHeldUser)".to_string()],
      &["43".to_string()]
    ),
    " (finished: 42; held: slurm:123: PENDING (JobHeldUser); still alive: 43)"
  );
}

fn install_dispatcher(
  features: &Arc<FeatureContext>,
) -> Arc<charliebot_tasks::dispatch::Dispatcher> {
  let dispatch = Arc::clone(&tasks_over(features).dispatch);
  dispatch.set_executor(None);
  dispatch
}

#[tokio::test]
#[ignore = "integration"]
async fn fire_admits_one_durable_scheduled_input_before_stamping_fired() {
  let (_home, features) = feature_context();
  add_task_node(&features, SESSION_ID).await;
  install_dispatcher(&features);
  let manager = manager_over(&features);
  let trigger =
    pending_trigger("synthetic-durable-trigger", SESSION_ID, near_future(-1), Vec::new());
  manager.save_trigger(&trigger).await.expect("save trigger");
  manager.wait_and_fire(trigger.clone(), false).await.expect("fire trigger");
  let fresh = manager.load_trigger(SESSION_ID, &trigger.id).await.expect("read fired trigger");
  assert_eq!(fresh.status, TriggerStatus::Fired);
  assert_eq!(fresh.fire_reason.as_deref(), Some("timeout"));
  let events = features.store.load_all_facts(SESSION_ID).expect("read task events");
  let scheduled = events
    .iter()
    .filter(|event| {
      event.get("type").and_then(CompactValue::as_str) == Some(event_types::SCHEDULED_TRIGGER)
    })
    .collect::<Vec<_>>();
  assert_eq!(scheduled.len(), 1);
  assert_eq!(scheduled[0].get("id").and_then(CompactValue::as_str), Some(trigger.id.as_str()));
  assert!(
    scheduled[0]
      .get("content")
      .and_then(CompactValue::as_str)
      .is_some_and(|content| content.contains("synthetic wake"))
  );
}

/// Signs a run token for run `run_id` of session `session_id` with the synthetic access key.
fn run_token(session_id: &str, run_id: &str) -> String {
  let claims = charliebot_core::run_token::RunTokenClaims {
    session_id: session_id.to_string(),
    run_id: run_id.to_string(),
    agent: "synthetic".to_string(),
  };
  charliebot_core::run_token::sign_run_token(&claims, "synthetic-access-key").expect("run token")
}

fn schedule_trigger_request(session_id: &str, token: &str) -> Request<Body> {
  Request::builder()
    .method(Method::POST)
    .uri(SCHEDULE_TRIGGER_PATH)
    .header(header::CONTENT_TYPE, "application/json")
    .header(header::AUTHORIZATION, format!("Bearer {token}"))
    .body(Body::from(
      json!({"session_id": session_id, "delay_seconds": 60, "message": "synthetic wake"})
        .to_string(),
    ))
    .expect("request builds")
}

#[tokio::test]
async fn schedule_trigger_refuses_a_run_token_whose_run_is_unknown_with_401() {
  let (_home, features) = feature_context();
  let manager = manager_over(&features);
  add_task_node(&features, "synthetic-caller").await;
  let token = run_token("synthetic-caller", "no-such-run");

  let response = routes(&manager)
    .oneshot(schedule_trigger_request("synthetic-caller", &token))
    .await
    .expect("router");

  assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn schedule_trigger_admits_a_colleague_run_that_holds_a_launched_run_record() {
  let (_home, features) = feature_context();
  let manager = manager_over(&features);
  add_task_node(&features, "synthetic-caller").await;
  let run_path = features.store.run_metadata_path("synthetic-caller", "caller-run");
  std::fs::create_dir_all(run_path.parent().expect("run directory")).expect("run directory");
  let run = json!({"id": "caller-run", "session_id": "synthetic-caller", "kind": "manager_turn", "pid": 424242, "pid_start": "1"});
  std::fs::write(&run_path, run.to_string()).expect("launched run record");
  let token = run_token("synthetic-caller", "caller-run");

  let response = routes(&manager)
    .oneshot(schedule_trigger_request("synthetic-caller", &token))
    .await
    .expect("router");

  assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn master_wake_reuses_an_existing_stable_input() {
  let (_home, features) = feature_context();
  add_task_node(&features, SESSION_ID).await;
  let dispatcher = install_dispatcher(&features);
  dispatcher
    .admit_input(
      SESSION_ID,
      event_types::AGENT_MESSAGE,
      "summon prompt",
      "agent",
      json!({ "input_id": "synthetic-existing-wake", "from_session": SESSION_ID, "from_session_name": "Synthetic" }),
    )
    .await
    .expect("persist existing wake");
  let mut request =
    charliebot_tasks::master_trigger::TriggerMasterRequest::new(SESSION_ID, "summon prompt");
  request.input_id = Some("synthetic-existing-wake");
  request.from_session = Some(SESSION_ID);
  request.from_session_name = Some("Synthetic");
  let dispatch = install_dispatcher(&features);
  charliebot_tasks::master_trigger::trigger_master(&features, &dispatch, request)
    .await
    .expect("dispatch existing wake");
  let events = features.store.load_all_facts(SESSION_ID).expect("read task events");
  assert_eq!(
    events
      .iter()
      .filter(
        |event| event.get("id").and_then(CompactValue::as_str) == Some("synthetic-existing-wake")
      )
      .count(),
    1
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn archived_session_refuses_trigger_creation_without_writing_a_record() {
  let (_home, features) = feature_context();
  add_task_node(&features, SESSION_ID).await;
  archive_task(&features, SESSION_ID).await;
  let manager = manager_over(&features);
  let error = manager
    .create_trigger(SESSION_ID, 60, "wake", None, None, None, true)
    .await
    .expect_err("archived session rejects wake");
  assert!(error.to_string().contains("target task is archived"));
  assert!(manager.list_triggers(SESSION_ID).await.expect("trigger list").is_empty());
}

#[tokio::test]
#[ignore = "integration"]
async fn archived_task_with_a_session_successor_still_refuses_trigger_creation() {
  let (_home, features) = feature_context();
  add_task_node(&features, SESSION_ID).await;
  add_task_node(&features, "synthetic-trigger-successor").await;
  archive_task(&features, SESSION_ID).await;
  let mut metadata = features
    .store
    .get_session(SESSION_ID)
    .await
    .expect("read archived target")
    .expect("target exists");
  metadata.successor_session_id = Some("synthetic-trigger-successor".to_string());
  let path = features.store.session_dir(SESSION_ID).join("metadata.json");
  std::fs::write(&path, metadata.to_json_string(&features.hooks.metadata_slots(), true))
    .expect("write successor link");
  features.store.invalidate_cache(SESSION_ID);
  let manager = manager_over(&features);
  let error = manager
    .create_trigger(SESSION_ID, 60, "wake", None, None, None, true)
    .await
    .expect_err("archived source refuses its own trigger despite a successor");
  assert!(error.to_string().contains("target task is archived"));
  assert!(
    manager
      .list_triggers("synthetic-trigger-successor")
      .await
      .expect("successor trigger list")
      .is_empty()
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn fire_time_backstop_cancels_an_archived_target() {
  let (_home, features) = feature_context();
  add_task_node(&features, SESSION_ID).await;
  let manager = manager_over(&features);
  let trigger =
    pending_trigger("synthetic-archived-trigger", SESSION_ID, near_future(0), Vec::new());
  manager.save_trigger(&trigger).await.expect("save trigger");
  archive_task(&features, SESSION_ID).await;
  manager.wait_and_fire(trigger.clone(), false).await.expect("dormant trigger retires");
  let fresh = manager.load_trigger(SESSION_ID, &trigger.id).await.expect("read cancelled trigger");
  assert_eq!(fresh.status, TriggerStatus::Cancelled);
  assert_eq!(fresh.fire_reason.as_deref(), Some("target task is archived"));
  let events = features.store.load_all_facts(SESSION_ID).expect("read task events");
  assert!(!events.iter().any(|event| event.get("type").and_then(CompactValue::as_str)
    == Some(event_types::SCHEDULED_TRIGGER)));
}

#[tokio::test]
async fn an_agent_archives_a_task_that_holds_only_a_trigger_and_the_trigger_never_fires() {
  // An agent's archive reads the plan registry, which the shared fixture hooks register.
  let home = tempfile::tempdir().expect("temporary home");
  let mut hooks = RuntimeHooks::new();
  charliebot_tasks::test_support::plan_registry::register(&mut hooks).expect("plan registry");
  let features = charliebot_services::test_home::features_over(home.path(), Arc::new(hooks));
  add_task_node(&features, SESSION_ID).await;
  let manager = manager_over(&features);
  let trigger = pending_trigger("synthetic-held-trigger", SESSION_ID, near_future(0), Vec::new());
  manager.save_trigger(&trigger).await.expect("save trigger");
  let completion = Arc::clone(&tasks_over(&features).completion);
  let authority = ArchiveAuthority::Agent { caller_task_id: "synthetic-parent".to_string() };
  completion
    .archive_subtree(SESSION_ID, Some("synthetic-archive"), "done", &[], &[], &authority)
    .await
    .expect("a pending trigger does not refuse an agent's archive");
  assert_eq!(features.store.task_state(SESSION_ID).expect("task state"), "archived");
  manager.wait_and_fire(trigger.clone(), false).await.expect("dormant trigger retires");
  let fresh = manager.load_trigger(SESSION_ID, &trigger.id).await.expect("read cancelled trigger");
  assert_eq!(fresh.status, TriggerStatus::Cancelled);
  assert!(scheduled_inputs(&features).is_empty());
}

#[tokio::test]
#[ignore = "integration"]
async fn dormancy_watchdog_carries_its_reason_to_the_cancel_record() {
  let (_home, features) = feature_context();
  add_task_node(&features, SESSION_ID).await;
  archive_task(&features, SESSION_ID).await;
  let mut manager_value = manager_value_over(&features);
  manager_value.timing.dormancy_interval = Duration::from_millis(2);
  let manager = Arc::new(manager_value);
  let trigger =
    pending_trigger("synthetic-watchdog-trigger", SESSION_ID, near_future(3600), Vec::new());
  manager.save_trigger(&trigger).await.expect("save trigger");
  manager.wait_and_fire(trigger.clone(), false).await.expect("watchdog cancels trigger");
  let fresh = manager.load_trigger(SESSION_ID, &trigger.id).await.expect("read cancelled trigger");
  assert_eq!(fresh.status, TriggerStatus::Cancelled);
  assert_eq!(fresh.fire_reason.as_deref(), Some("target task is archived"));
}

#[tokio::test]
#[ignore = "integration"]
async fn cancelling_a_worker_cancels_its_pending_triggers_and_a_fire_resumes_nothing() {
  let (_home, features) = feature_context();
  add_task_node(&features, SESSION_ID).await;
  install_dispatcher(&features);
  let late = Arc::new(LateCancel(std::sync::OnceLock::new()));
  let tasks =
    charliebot_tasks::test_support::task_runtime_with_triggers(Arc::clone(&features), late.clone());
  let manager = Arc::new(TriggerManager::new(Arc::clone(&features), Arc::clone(&tasks.dispatch)));
  assert!(late.0.set(Arc::clone(&manager)).is_ok(), "the trigger manager is set once");
  let worker = features
    .store
    .create_task(
      CreateTask {
        request_id: "create-synthetic-trigger-worker".to_string(),
        task_parent_id: Some(SESSION_ID.to_string()),
        profile: TaskProfile::Worker,
        task: Some(TaskSpec {
          goal: "Synthetic trigger worker".to_string(),
          ..TaskSpec::default()
        }),
        name: Some("Synthetic trigger worker".to_string()),
        backend: Some("synthetic".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await
    .expect("create worker task node");
  let worker_trigger = manager
    .create_trigger(&worker.id, 3600, "worker wake", None, None, None, true)
    .await
    .expect("register the worker's trigger");
  let other_trigger = manager
    .create_trigger(SESSION_ID, 3600, "manager wake", None, None, None, true)
    .await
    .expect("register the manager's trigger");
  let other_before =
    manager.load_trigger(SESSION_ID, &other_trigger.id).await.expect("read manager trigger");

  let answer = tasks
    .completion
    .cancel_task(&worker.id, "cancel-worker", "stop", &CallerIdentity::Operator)
    .await
    .expect("cancel the worker");
  assert_eq!(answer[CANCELLED_TRIGGERS_FIELD], json!([worker_trigger.id]));

  let cancelled =
    manager.load_trigger(&worker.id, &worker_trigger.id).await.expect("read worker trigger");
  assert_eq!(cancelled.status, TriggerStatus::Cancelled);
  // The fire of the trigger as it stood before the cancel finds no pending record, so it resumes
  // nothing.
  let stale_fire = pending_trigger(&worker_trigger.id, &worker.id, near_future(0), Vec::new());
  manager.wait_and_fire(stale_fire, false).await.expect("a fire after the cancel returns");
  assert_eq!(
    manager.load_trigger(&worker.id, &worker_trigger.id).await.expect("read worker trigger"),
    cancelled
  );
  let events = features.store.load_all_facts(&worker.id).expect("read worker events");
  assert!(!events.iter().any(|event| event.get("type").and_then(CompactValue::as_str)
    == Some(event_types::SCHEDULED_TRIGGER)));

  assert_eq!(
    manager.load_trigger(SESSION_ID, &other_trigger.id).await.expect("read manager trigger"),
    other_before
  );

  // The close of an ended sequence cancels its task's triggers in the same way.
  let evidence = CompletionEvidence::default();
  tasks
    .completion
    .close_sequence_child(SESSION_ID, "close", SequenceCloseOutcome::Failed, &evidence)
    .await
    .expect("close the sequence's task");
  let closed = manager.load_trigger(SESSION_ID, &other_trigger.id).await.expect("read trigger");
  assert_eq!(closed.status, TriggerStatus::Cancelled);
}

#[tokio::test]
#[ignore = "integration"]
async fn schedule_route_maps_the_pending_limit_to_422() {
  let (_home, features) = feature_context();
  add_session(&features, SESSION_ID);
  let manager = manager_over(&features);
  for index in 0..MAX_PENDING_TRIGGERS {
    manager
      .create_trigger(SESSION_ID, 3600, &format!("pending {index}"), None, None, None, true)
      .await
      .expect("pending trigger fits");
  }
  let response = send(
    &routes(&manager),
    Method::POST,
    "/api/internal/schedule-trigger",
    &format!(r#"{{"session_id":"{SESSION_ID}","delay_seconds":60,"message":"one too many"}}"#),
  )
  .await;
  assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
  assert_eq!(
    response_json(response).await["detail"],
    format!(
      "session {SESSION_ID} has 5 pending triggers (limit 5); watch several targets with one trigger: --watch A --watch B"
    )
  );
}

/// One `--cmd` watch registered and fired, its command having left `exit_code` in its exit file.
/// Its pid is gone, so the wake reads the exit file at once. The returned pair is the fired record
/// and the wake text admitted to the session.
async fn fire_cmd_watch(exit_code: &str, trigger_id: &str) -> (PendingTrigger, String) {
  let (home, features) = feature_context();
  add_task_node(&features, SESSION_ID).await;
  install_dispatcher(&features);
  let manager = manager_over(&features);
  let exit_file = home.path().join("cmd-exit");
  std::fs::write(&exit_file, format!("{exit_code}\n")).expect("exit code");
  let target = WatchTarget::LocalPid {
    pid: 1_000_000_000,
    exit_file: Some(exit_file.display().to_string()),
    log: Some("/synthetic/cmd.log".to_string()),
    pid_start: None,
  };
  let trigger = pending_trigger(trigger_id, SESSION_ID, near_future(-1), vec![target]);
  manager.save_trigger(&trigger).await.expect("save trigger");
  manager.wait_and_fire(trigger.clone(), false).await.expect("fire trigger");
  let fired = manager.load_trigger(SESSION_ID, &trigger.id).await.expect("read fired trigger");
  let events = features.store.load_all_facts(SESSION_ID).expect("read task events");
  let content = events
    .iter()
    .find(|event| {
      event.get("type").and_then(CompactValue::as_str) == Some(event_types::SCHEDULED_TRIGGER)
    })
    .and_then(|event| event.get("content"))
    .and_then(CompactValue::as_str)
    .expect("the wake is admitted to the session")
    .to_string();
  (fired, content)
}

#[tokio::test]
#[ignore = "integration"]
async fn a_cmd_watch_exiting_nonzero_wakes_as_watch_failed() {
  let (fired, content) = fire_cmd_watch("2", "synthetic-cmd-exit-2").await;
  assert_eq!(fired.fire_reason.as_deref(), Some("watch failed"));
  assert!(content.contains("[Scheduled trigger fired | watch failed]"), "{content}");
  assert!(content.contains("exit 2"), "the wake names the exit code: {content}");
  assert!(
    !content.contains("completed"),
    "a failed watch never reads as a completed job: {content}"
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn a_cmd_watch_exiting_zero_wakes_as_completed() {
  let (fired, content) = fire_cmd_watch("0", "synthetic-cmd-exit-0").await;
  assert_eq!(fired.fire_reason.as_deref(), Some("completed"));
  assert!(content.contains("[Scheduled trigger fired | completed]"), "{content}");
}

#[tokio::test]
#[ignore = "integration"]
async fn schedule_route_maps_archived_target_to_422() {
  let (_home, features) = feature_context();
  add_task_node(&features, SESSION_ID).await;
  archive_task(&features, SESSION_ID).await;
  let manager = manager_over(&features);
  let response = send(
    &routes(&manager),
    Method::POST,
    "/api/internal/schedule-trigger",
    &format!(r#"{{"session_id":"{SESSION_ID}","delay_seconds":60,"message":"wake"}}"#),
  )
  .await;
  assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
  assert_eq!(
    response_json(response).await["detail"],
    format!("session {SESSION_ID} is archived (target task is archived); trigger rejected")
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn schedule_route_maps_remote_verification_refusal_to_422() {
  let (home, features) = feature_context();
  add_session(&features, SESSION_ID);
  let manager = fake_manager(
    Arc::clone(&features),
    home.path(),
    probe_behavior("DEAD\n", "", 0),
    probe_behavior("", "", 0),
  );
  let response = send(
    &routes(&manager),
    Method::POST,
    "/api/internal/schedule-trigger",
    &format!(
      r#"{{"session_id":"{SESSION_ID}","delay_seconds":60,"message":"wake","watch_targets":[{{"kind":"remote_pid","host":"synthetic-host","pid":123}}]}}"#
    ),
  )
  .await;
  assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
  assert!(
    response_json(response).await["detail"]
      .as_str()
      .expect("refusal detail")
      .contains("synthetic-host:123 -> DEAD")
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn schedule_route_returns_trigger_id_and_fire_at() {
  let (_home, features) = feature_context();
  add_session(&features, SESSION_ID);
  let manager = manager_over(&features);
  let response = send(
    &routes(&manager),
    Method::POST,
    "/api/internal/schedule-trigger",
    &format!(r#"{{"session_id":"{SESSION_ID}","delay_seconds":3600,"message":"scheduled wake"}}"#),
  )
  .await;
  assert_eq!(response.status(), StatusCode::OK);
  let body = response_json(response).await;
  assert_eq!(body.as_object().expect("object").len(), 2);
  let id = body[TRIGGER_ID_FIELD].as_str().expect("trigger id");
  assert!(body["fire_at"].as_str().is_some());
  assert_eq!(
    manager.load_trigger(SESSION_ID, id).await.expect("saved trigger").message,
    "scheduled wake"
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn schedule_route_returns_404_for_a_missing_session() {
  let (_home, features) = feature_context();
  let manager = manager_over(&features);
  let response = send(
    &routes(&manager),
    Method::POST,
    "/api/internal/schedule-trigger",
    r#"{"session_id":"synthetic-missing-session","delay_seconds":60,"message":"wake"}"#,
  )
  .await;
  assert_eq!(response.status(), StatusCode::NOT_FOUND);
  assert_eq!(response_json(response).await["detail"], SESSION_NOT_FOUND_DETAIL);
}

#[tokio::test]
#[ignore = "integration"]
async fn schedule_route_returns_400_for_empty_targets_and_nonpositive_ids() {
  let (_home, features) = feature_context();
  add_session(&features, SESSION_ID);
  let manager = manager_over(&features);
  let router = routes(&manager);
  let cases = [
    (json!([]), "watch_targets must be non-empty when provided"),
    (json!([{ "kind": "local_pid", "pid": 0 }]), "watch_targets pids must be positive integers"),
    (
      json!([{ "kind": "remote_pid", "host": "synthetic-host", "pid": -1 }]),
      "watch_targets pids must be positive integers",
    ),
    (
      json!([{ "kind": "slurm_job", "job_id": 0 }]),
      "watch_targets slurm job_id must be a positive integer",
    ),
  ];
  for (targets, detail) in cases {
    let body =
      json!({ "session_id": SESSION_ID, "delay_seconds": 60, "message": "wake", "watch_targets": targets }).to_string();
    let response = send(&router, Method::POST, "/api/internal/schedule-trigger", &body).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(response_json(response).await["detail"], detail, "{body}");
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn schedule_route_keeps_422_validation_type_and_location() {
  let (_home, features) = feature_context();
  let manager = manager_over(&features);
  let response = send(
    &routes(&manager),
    Method::POST,
    "/api/internal/schedule-trigger",
    r#"{"session_id":"synthetic-trigger-session","delay_seconds":"tomorrow","message":"wake"}"#,
  )
  .await;
  assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
  let body = response_json(response).await;
  assert_eq!(body["detail"][0]["type"], "value_error");
  assert_eq!(body["detail"][0]["loc"], json!(["body", "delay_seconds"]));
}

/// The assertion that every `detail` entry's `type` and `loc` match `expected`, in field order.
async fn assert_validation_detail(response: Response, expected: &[(&str, Value)]) {
  assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
  let body = response_json(response).await;
  let detail = body["detail"].as_array().expect("detail list");
  assert_eq!(detail.len(), expected.len(), "{detail:?}");
  let pairs = detail.iter().zip(expected);
  for (error, (error_type, location)) in pairs {
    assert_eq!(error["type"], *error_type);
    assert_eq!(error["loc"], *location);
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn schedule_route_reports_the_first_field_error_in_field_order() {
  let (_home, features) = feature_context();
  let manager = manager_over(&features);
  // serde stops at the first failing key of the body, so the message error is the only one
  // reported.
  let response = send(
    &routes(&manager),
    Method::POST,
    "/api/internal/schedule-trigger",
    r#"{"session_id":"synthetic-trigger-session","delay_seconds":60,"message":123,"watch_targets":[{}]}"#,
  )
  .await;
  assert_validation_detail(response, &[("value_error", json!(["body", "message"]))]).await;
  let response = send(
    &routes(&manager),
    Method::POST,
    "/api/internal/schedule-trigger",
    r#"{"session_id":"synthetic-trigger-session","delay_seconds":60,"message":"wake","watch_targets":[{}]}"#,
  )
  .await;
  assert_validation_detail(response, &[("missing", json!(["body", "watch_targets", 0, "kind"]))])
    .await;
}

#[tokio::test]
#[ignore = "integration"]
async fn schedule_route_locates_a_bad_watch_target_member() {
  let (_home, features) = feature_context();
  let manager = manager_over(&features);
  let cases = [
    (r#"{"kind":"local_pid","pid":"x"}"#, [("value_error", json!(["body", "watch_targets", 0]))]),
    (
      r#"{"kind":"synthetic-unknown"}"#,
      [("value_error", json!(["body", "watch_targets", 0, "kind"]))],
    ),
    (r#"42"#, [("value_error", json!(["body", "watch_targets", 0]))]),
  ];
  for (member, expected) in cases {
    let body = format!(
      r#"{{"session_id":"synthetic-trigger-session","delay_seconds":60,"message":"wake","watch_targets":[{member}]}}"#
    );
    let response =
      send(&routes(&manager), Method::POST, "/api/internal/schedule-trigger", &body).await;
    let expected = expected.iter().map(|(kind, loc)| (*kind, loc.clone())).collect::<Vec<_>>();
    assert_validation_detail(response, &expected).await;
  }
  let response = send(
    &routes(&manager),
    Method::POST,
    "/api/internal/schedule-trigger",
    r#"{"session_id":"synthetic-trigger-session","delay_seconds":60,"message":"wake","watch_targets":"nope"}"#,
  )
  .await;
  assert_validation_detail(response, &[("value_error", json!(["body", "watch_targets"]))]).await;
}

#[tokio::test]
#[ignore = "integration"]
async fn schedule_route_drops_an_undeclared_member_key_from_the_trigger_file() {
  let (_home, features) = feature_context();
  add_session(&features, SESSION_ID);
  let manager = manager_over(&features);
  // The local pid must be alive at registration, so the test owns a live sleeper for it.
  let sleeper = spawn_sleeper();
  let pid = sleeper.id();
  let body = format!(
    r#"{{"session_id":"synthetic-trigger-session","delay_seconds":60,"message":"wake","watch_targets":[{{"kind":"local_pid","pid":{pid},"synthetic_extra":1}}]}}"#
  );
  let response =
    send(&routes(&manager), Method::POST, "/api/internal/schedule-trigger", &body).await;
  assert_eq!(response.status(), StatusCode::OK, "{}", response_json(response).await);
  let trigger_id =
    response_json(response).await[TRIGGER_ID_FIELD].as_str().expect("trigger id").to_string();
  let file =
    features.store.session_dir(SESSION_ID).join("triggers").join(format!("{trigger_id}.json"));
  let record: Value = serde_json::from_slice(&std::fs::read(&file).expect("trigger file"))
    .expect("JSON trigger file");
  assert_eq!(
    record["watch_targets"],
    json!([{ "kind": "local_pid", "pid": pid, "exit_file": Value::Null, "log": Value::Null }])
  );
  end_sleeper(sleeper);
}

#[tokio::test]
#[ignore = "integration"]
async fn schedule_route_answers_422_for_an_integer_past_the_64_bit_range() {
  let (_home, features) = feature_context();
  let manager = manager_over(&features);
  // The body is refused before the session lookup, so a missing session answers 422, not 404.
  let missing = r#"{"session_id":"synthetic-missing-session","delay_seconds":9223372036854775808,"message":"wake"}"#;
  let response =
    send(&routes(&manager), Method::POST, "/api/internal/schedule-trigger", missing).await;
  assert_validation(response, "value_error", json!(["body", "delay_seconds"])).await;
  add_session(&features, SESSION_ID);
  let bodies = [
    (
      r#"{"session_id":"synthetic-trigger-session","delay_seconds":9223372036854775808,"message":"wake"}"#,
      json!(["body", "delay_seconds"]),
    ),
    (
      r#"{"session_id":"synthetic-trigger-session","delay_seconds":60,"message":"wake","watch_targets":[{"kind":"local_pid","pid":9223372036854775808}]}"#,
      json!(["body", "watch_targets", 0]),
    ),
  ];
  for (body, location) in bodies {
    let response =
      send(&routes(&manager), Method::POST, "/api/internal/schedule-trigger", body).await;
    assert_validation(response, "value_error", location).await;
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn cancel_route_returns_not_found_and_success_answers() {
  let (_home, features) = feature_context();
  add_session(&features, SESSION_ID);
  let manager = manager_over(&features);
  let router = routes(&manager);
  let missing = send(
    &router,
    Method::POST,
    &format!("/api/internal/triggers/{SESSION_ID}/synthetic-missing-trigger/cancel"),
    "{}",
  )
  .await;
  assert_eq!(missing.status(), StatusCode::NOT_FOUND);
  assert_eq!(response_json(missing).await["detail"], "Trigger not found");
  let created = manager
    .create_trigger(SESSION_ID, 3600, "cancel me", None, None, None, true)
    .await
    .expect("create trigger");
  let cancelled = send(
    &router,
    Method::POST,
    &format!("/api/internal/triggers/{SESSION_ID}/{}/cancel", created.id),
    "{}",
  )
  .await;
  assert_eq!(cancelled.status(), StatusCode::OK);
  assert_eq!(response_json(cancelled).await, json!({ "ok": true }));
  assert_eq!(
    manager.load_trigger(SESSION_ID, &created.id).await.expect("cancelled record").status,
    TriggerStatus::Cancelled
  );
}

/// A cancel request with an optional bearer credential, as the CLI sends it under a run and the
/// operator without one.
async fn post_cancel(router: &Router, path: &str, bearer: Option<&str>) -> Response {
  let mut request = Request::builder().method(Method::POST).uri(path);
  if let Some(token) = bearer {
    request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
  }
  router
    .clone()
    .oneshot(request.body(Body::empty()).expect("request builds"))
    .await
    .expect("router handles request")
}

/// Registers a launched agent Run of `session_id` and returns the run token that binds it.
async fn register_agent_run(features: &FeatureContext, session_id: &str) -> String {
  let claims = RunTokenClaims {
    session_id: session_id.to_string(),
    run_id: AGENT_RUN_ID.to_string(),
    agent: "worker".to_string(),
  };
  let record = RunRecord {
    charliebot_home: None,
    id: AGENT_RUN_ID.to_string(),
    session_id: session_id.to_string(),
    kind: RunKind::Work,
    input_event_ids: Vec::new(),
    task_spec_hash: None,
    task_spec_ref: None,
    prompt_snapshot_ref: None,
    retry_of_run_id: None,
    review_of_run_id: None,
    backend: None,
    model: None,
    native_session_id: None,
    pid: None,
    pid_start: None,
    started_at: None,
    ended_at: None,
    exit_code: None,
    error: None,
    repo_path: None,
    base_branch: None,
    branch_name: None,
    worktree_path: None,
    work_commits: None,
    review_start_sha: None,
    force_push_start_sha: None,
    sequence_ref: None,
    raw_log_ref: None,
    events_ref: None,
    result_ref: None,
    claimed_at: None,
    held_since: None,
  };
  let guard = features.store.control_lock().await;
  features
    .store
    .register_run_locked(&guard, session_id, record, Some("synthetic run"))
    .await
    .expect("register the run");
  drop(guard);
  features
    .store
    .record_launch(session_id, AGENT_RUN_ID, 424242, "12345")
    .await
    .expect("launch the run");
  run_token::sign_run_token(&claims, ACCESS_KEY).expect("sign the run token")
}

#[tokio::test]
#[ignore = "integration"]
async fn cancel_route_refuses_a_trigger_that_is_no_longer_pending() {
  let (_home, features) = feature_context();
  add_session(&features, SESSION_ID);
  let manager = manager_over(&features);
  let router = routes(&manager);
  let cancelled = manager
    .create_trigger(SESSION_ID, 3600, "cancel me", None, None, None, true)
    .await
    .expect("create trigger");
  let path = format!("/api/internal/triggers/{SESSION_ID}/{}/cancel", cancelled.id);
  assert_eq!(post_cancel(&router, &path, None).await.status(), StatusCode::OK);
  let again = post_cancel(&router, &path, None).await;
  assert_eq!(again.status(), StatusCode::CONFLICT);
  let cancelled_detail = format!(
    "trigger {} is already cancelled: only a pending trigger can be cancelled",
    cancelled.id
  );
  assert_eq!(response_json(again).await, json!({ "detail": cancelled_detail }));

  let fired = manager
    .create_trigger(SESSION_ID, 3600, "fired first", None, None, None, true)
    .await
    .expect("create trigger");
  let mut record = manager.load_trigger(SESSION_ID, &fired.id).await.expect("read trigger");
  record.status = TriggerStatus::Fired;
  manager.save_trigger(&record).await.expect("record the fire");
  let fired_path = format!("/api/internal/triggers/{SESSION_ID}/{}/cancel", fired.id);
  let refused = post_cancel(&router, &fired_path, None).await;
  assert_eq!(refused.status(), StatusCode::CONFLICT);
  assert_eq!(
    response_json(refused).await["detail"],
    format!("trigger {} is already fired: only a pending trigger can be cancelled", fired.id)
  );
  assert_eq!(
    manager.load_trigger(SESSION_ID, &fired.id).await.expect("read trigger").status,
    TriggerStatus::Fired
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn cancel_route_refuses_an_agent_for_another_sessions_trigger() {
  let (_home, features) = feature_context();
  add_session(&features, SESSION_ID);
  add_session(&features, OTHER_SESSION_ID);
  let manager = manager_over(&features);
  let router = routes(&manager);
  let token = register_agent_run(&features, SESSION_ID).await;
  let other = manager
    .create_trigger(OTHER_SESSION_ID, 3600, "other session", None, None, None, true)
    .await
    .expect("create the other session's trigger");
  let own = manager
    .create_trigger(SESSION_ID, 3600, "own session", None, None, None, true)
    .await
    .expect("create own trigger");

  let other_path = format!("/api/internal/triggers/{OTHER_SESSION_ID}/{}/cancel", other.id);
  let refused = post_cancel(&router, &other_path, Some(&token)).await;
  assert_eq!(refused.status(), StatusCode::FORBIDDEN);
  assert_eq!(
    response_json(refused).await,
    json!({ "detail": "an agent may only cancel its own session's triggers" })
  );
  assert_eq!(
    manager.load_trigger(OTHER_SESSION_ID, &other.id).await.expect("read other trigger").status,
    TriggerStatus::Pending
  );

  let own_path = format!("/api/internal/triggers/{SESSION_ID}/{}/cancel", own.id);
  assert_eq!(post_cancel(&router, &own_path, Some(&token)).await.status(), StatusCode::OK);
  let cancelled = manager.load_trigger(SESSION_ID, &own.id).await.expect("read own trigger");
  assert_eq!(cancelled.status, TriggerStatus::Cancelled);
  // The fire of the trigger as it stood before the cancel finds no pending record, so it wakes
  // nothing.
  let stale_fire = pending_trigger(&own.id, SESSION_ID, near_future(0), Vec::new());
  manager.wait_and_fire(stale_fire, false).await.expect("a fire after the cancel returns");
  assert_eq!(manager.load_trigger(SESSION_ID, &own.id).await.expect("read own trigger"), cancelled);

  // The operator caller carries no run token, and it still cancels a pending trigger of any
  // session.
  assert_eq!(post_cancel(&router, &other_path, None).await.status(), StatusCode::OK);
  assert_eq!(
    manager.load_trigger(OTHER_SESSION_ID, &other.id).await.expect("read other trigger").status,
    TriggerStatus::Cancelled
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn schedule_route_returns_observed_remote_slurm_state() {
  let (home, features) = feature_context();
  add_session(&features, SESSION_ID);
  let manager = fake_manager(
    Arc::clone(&features),
    home.path(),
    probe_behavior(&format!("123|RUNNING|0:0|\n{SQUEUE_EMPTY_TRAILER}"), "", 0),
    probe_behavior("", "", 0),
  );
  let response = send(
    &routes(&manager),
    Method::POST,
    "/api/internal/schedule-trigger",
    &format!(r#"{{"session_id":"{SESSION_ID}","delay_seconds":3600,"message":"wake","watch_targets":[{{"kind":"slurm_job","host":"synthetic-host","job_id":123}}]}}"#),
  )
  .await;
  assert_eq!(response.status(), StatusCode::OK);
  let body = response_json(response).await;
  assert_eq!(body["watch_probe"]["synthetic-host:slurm:123"], "RUNNING");
}

#[tokio::test]
#[ignore = "integration"]
async fn schedule_trigger_model_accepts_utf16_and_forbids_extra_fields() {
  let (_home, features) = feature_context();
  add_session(&features, SESSION_ID);
  let manager = manager_over(&features);
  let router = routes(&manager);
  let path = "/api/internal/schedule-trigger";
  let valid =
    format!(r#"{{"session_id":"{SESSION_ID}","delay_seconds":3600,"message":"synthetic wake"}}"#);
  assert_eq!(send(&router, Method::POST, path, &valid).await.status(), StatusCode::OK);
  assert_eq!(
    send_body(&router, Method::POST, path, utf16le_json(&valid), Some("application/json"))
      .await
      .status(),
    StatusCode::OK
  );
  assert_validation(
    send(
      &router,
      Method::POST,
      path,
      &format!(
        r#"{{"session_id":"{SESSION_ID}","delay_seconds":60,"message":"wake","extra":true}}"#
      ),
    )
    .await,
    "extra_forbidden",
    json!(["body", "extra"]),
  )
  .await;
}

#[tokio::test]
#[ignore = "integration"]
async fn schedule_trigger_body_errors_precede_session_lookup() {
  let (_home, features) = feature_context();
  let manager = manager_over(&features);
  let router = routes(&manager);
  let path = "/api/internal/schedule-trigger";
  assert_validation(
    send_body(&router, Method::POST, path, Vec::new(), Some("application/json")).await,
    "missing",
    json!(["body"]),
  )
  .await;
  assert_validation(
    send_body(
      &router,
      Method::POST,
      path,
      br#"{"session_id":"synthetic-session","delay_seconds":60,"message":"wake"}"#.to_vec(),
      Some("text/plain"),
    )
    .await,
    "model_attributes_type",
    json!(["body"]),
  )
  .await;
  assert_validation(
    send_body(&router, Method::POST, path, b"{".to_vec(), Some("application/json")).await,
    "json_invalid",
    json!(["body"]),
  )
  .await;
  assert_validation(
    send_body(&router, Method::POST, path, b"[]".to_vec(), Some("application/json")).await,
    "value_error",
    json!(["body"]),
  )
  .await;

  let wrong_types = [
    (
      r#"{"session_id":1,"delay_seconds":60,"message":"wake"}"#,
      "value_error",
      json!(["body", "session_id"]),
    ),
    (
      r#"{"session_id":"synthetic-session","delay_seconds":"soon","message":"wake"}"#,
      "value_error",
      json!(["body", "delay_seconds"]),
    ),
    (
      r#"{"session_id":"synthetic-session","delay_seconds":60,"message":1}"#,
      "value_error",
      json!(["body", "message"]),
    ),
    (
      r#"{"session_id":"synthetic-session","delay_seconds":60,"message":"wake","watch_targets":"wrong"}"#,
      "value_error",
      json!(["body", "watch_targets"]),
    ),
    (
      r#"{"session_id":"synthetic-session","delay_seconds":60,"message":"wake","watch_targets":[{"kind":"local_pid","pid":"bad"}]}"#,
      "value_error",
      json!(["body", "watch_targets", 0]),
    ),
  ];
  for (body, error_type, location) in wrong_types {
    assert_validation(send(&router, Method::POST, path, body).await, error_type, location).await;
  }
  for (body, location) in [
    (r#"{"delay_seconds":60,"message":"wake"}"#, json!(["body", "session_id"])),
    (r#"{"session_id":"synthetic-session","message":"wake"}"#, json!(["body", "delay_seconds"])),
    (r#"{"session_id":"synthetic-session","delay_seconds":60}"#, json!(["body", "message"])),
  ] {
    assert_validation(send(&router, Method::POST, path, body).await, "missing", location).await;
  }

  let malformed_missing_session = r#"{"session_id":"synthetic-missing-session""#;
  assert_validation(
    send(&router, Method::POST, path, malformed_missing_session).await,
    "json_invalid",
    json!(["body"]),
  )
  .await;
}

// ---- End-time readback: parsers and clock math ----

#[test]
fn epoch_and_zone_parsing_cover_the_forms_the_readbacks_print() {
  assert_eq!(end_record::parse_epoch_ns("1700000000.500000000"), Some(1_700_000_000_500_000_000));
  assert_eq!(end_record::parse_epoch_ns("1700000000.5"), Some(1_700_000_000_500_000_000));
  assert_eq!(end_record::parse_epoch_ns("7"), None, "an exit code is no epoch");
  assert_eq!(end_record::parse_epoch_ns("COMPLETED"), None);
  assert_eq!(end_record::parse_epoch_ns(""), None);
  assert_eq!(end_record::zone_seconds("+0000"), Some(0));
  assert_eq!(end_record::zone_seconds("-0700"), Some(-25_200));
  assert_eq!(end_record::zone_seconds("123|RUNNING|0:0"), None);
  assert_eq!(end_record::zone_seconds(""), None, "a blank line states no zone");
  assert_eq!(end_record::end_source_label(None), "none");
  assert_eq!(end_record::end_source_label(Some(EndSource::SacctEnd)), "sacct_end");
  assert_eq!(end_record::end_source_label(Some(EndSource::ExitFileMtime)), "exit_file_mtime");
  assert_eq!(end_record::end_source_label(Some(EndSource::EndRecorder)), "end_recorder");
}

#[test]
fn sacct_end_converts_the_local_zone_value_to_a_remote_epoch() {
  let expected = |text: &str| {
    OffsetDateTime::parse(text, &Rfc3339)
      .expect("the expected instant parses")
      .unix_timestamp_nanos()
  };
  assert_eq!(
    end_record::sacct_end_remote_ns("2026-11-03T09:12:29", 0).unwrap(),
    expected("2026-11-03T09:12:29Z")
  );
  assert_eq!(
    end_record::sacct_end_remote_ns("2026-11-03T09:12:29", -25_200).unwrap(),
    expected("2026-11-03T16:12:29Z")
  );
  assert_eq!(end_record::sacct_end_remote_ns("Unknown", 0), None, "a running job states no end");
  assert_eq!(end_record::sacct_end_remote_ns("", 0), None);
}

#[test]
fn pid_probe_read_takes_the_date_and_end_lines_between_it_and_the_verdict() {
  let read = end_record::pid_probe_read("1700000100.0\n1700000060.5\nDEAD\n");
  assert_eq!(read.now_ns, Some(1_700_000_100_000_000_000));
  assert_eq!(read.end_ns, Some(1_700_000_060_500_000_000));
  let read = end_record::pid_probe_read("1700000100.0\nALIVE\n");
  assert_eq!(read.now_ns, Some(1_700_000_100_000_000_000));
  assert_eq!(read.end_ns, None);
  let read = end_record::pid_probe_read("ALIVE\n");
  assert_eq!(read.now_ns, None, "a probe without the read prefix states no clock");
  assert_eq!(read.end_ns, None);
  // A DEAD probe whose verdict failed prints the shell's kill error between the date line and the
  // verdict.
  let read = end_record::pid_probe_read("1700000100.0\nbash: kill: (41) - No such process\nDEAD\n");
  assert_eq!(read.now_ns, Some(1_700_000_100_000_000_000));
  assert_eq!(read.end_ns, None);
}

#[test]
fn exit_read_keeps_the_whole_stdout_as_the_code_without_a_date_line() {
  // A static-output fake prints only the exit file, which is all the exit read ever printed.
  let read = end_record::exit_read("7\n");
  assert_eq!(read.code.as_deref(), Some("7"));
  assert_eq!(read.mtime_ns, None);
  assert_eq!(read.now_ns, None);
  let read = end_record::exit_read("1700000100.0\n7\n1700000060.5\n");
  assert_eq!(read.code.as_deref(), Some("7"));
  assert_eq!(read.mtime_ns, Some(1_700_000_060_500_000_000));
  assert_eq!(read.now_ns, Some(1_700_000_100_000_000_000));
  // A missing exit file prints only the date line.
  let read = end_record::exit_read("1700000100.0\n");
  assert_eq!(read.code, None);
  assert_eq!(read.mtime_ns, None);
}

#[test]
fn the_offset_math_places_the_remote_end_on_the_server_clock() {
  let started = SystemTime::UNIX_EPOCH + Duration::from_millis(1_000_000_000_000);
  let ended = started + Duration::from_millis(700);
  let mid = end_record::local_midpoint_ns(started, ended).expect("post-epoch instants convert");
  assert_eq!(mid, 1_000_000_000_000_000_000 + 350_000_000);
  let remote_now = mid + 400_000_000; // the remote clock is 400 ms ahead
  let seen_gone = OffsetDateTime::from_unix_timestamp(1).expect("a fixed instant");
  let end = end_record::reading(
    1_700_000_060_500_000_000,
    remote_now,
    mid,
    EndSource::EndRecorder,
    seen_gone,
  )
  .expect("the reading converts");
  assert_eq!(end.clock_offset_ms, Some(400));
  // end_server = end_remote − offset.
  assert_eq!(end.end_at.unwrap().unix_timestamp_nanos(), 1_700_000_060_500_000_000 - 400_000_000);
}

#[test]
fn recorder_command_detaches_like_the_cmd_launcher_and_bounds_itself() {
  let command = end_record::recorder_command(41, "abc-123", 3600);
  assert!(
    command.contains("setsid sh -c 'timeout 3600 tail --pid=41 -f /dev/null"),
    "bounded by the trigger's max wait: {command}"
  );
  assert!(command.contains("</dev/null >/dev/null 2>&1 &"), "fully detached: {command}");
  assert!(
    command.contains("$HOME/charliebot_runs/watch-abc-123/41.end"),
    "end file under the remote home: {command}"
  );
  assert!(command.ends_with("; "), "the probe verdict follows the recorder: {command}");
  let probe = format!("{command}kill -0 41 2>&1 && echo ALIVE || echo DEAD");
  assert!(
    probe.lines().last().expect("one line").ends_with("echo DEAD"),
    "verdict stays last: {probe}"
  );
  assert_eq!(
    end_record::end_file_word("abc-123", 41),
    "\"$HOME/charliebot_runs/watch-abc-123/41.end\""
  );
}

// ---- End-time readback: the fire log ----

#[test]
fn fire_log_takes_the_latest_end_and_lags_from_creation_when_the_end_precedes_it() {
  let trigger = pending_trigger(
    "synthetic-fire-log",
    SESSION_ID,
    near_future(10),
    vec![WatchTarget::RemotePid {
      host: "synthetic-host".to_string(),
      pid: 41,
      exit_file: None,
      log: None,
      pid_start: None,
    }],
  );
  let created = trigger.created_at.into_inner();
  let seen_gone = |offset: time::Duration| created + offset;
  let early = RemoteTargetEnd {
    end_at: Some(created - time::Duration::seconds(5)),
    source: Some(EndSource::SacctEnd),
    clock_offset_ms: Some(10),
    seen_gone_at: seen_gone(time::Duration::seconds(1)),
  };
  let late = RemoteTargetEnd {
    end_at: Some(created + time::Duration::seconds(30)),
    source: Some(EndSource::EndRecorder),
    clock_offset_ms: Some(20),
    seen_gone_at: seen_gone(time::Duration::seconds(31)),
  };
  let fired_at = UtcDateTime::from(created + time::Duration::seconds(60));
  let log = build_fire_log(&trigger, fired_at, &[early, late], false);
  let end = log.end.expect("the latest end wins");
  assert_eq!(end.source, EndSource::EndRecorder);
  assert_eq!(end.clock_offset_ms, 20);
  assert_eq!(end.end_at, created + time::Duration::seconds(30));
  assert_eq!(end.lag_ms, 30_000);
  assert_eq!(log.seen_gone_at, Some(created + time::Duration::seconds(31)));
  assert!(!log.recovered);
  assert!((log.wait_s - 60.0).abs() < 0.001);
  // No recorded end: the end-derived fields stay absent and the label reads none.
  let seen = seen_gone_only(created);
  let log = build_fire_log(&trigger, fired_at, &[seen], true);
  assert!(log.end.is_none());
  assert_eq!(end_record::end_source_label(log.end.as_ref().map(|end| end.source)), "none");
  assert_eq!(log.seen_gone_at, Some(created));
  assert!(log.recovered);
  let log = build_fire_log(&trigger, fired_at, &[], false);
  assert!(
    log.end.is_none() && log.seen_gone_at.is_none(),
    "a timeout fire with nothing seen gone logs neither"
  );
}

#[test]
fn fire_log_lags_from_the_fire_moment_for_every_end_source() {
  let trigger = pending_trigger(
    "synthetic-fire-log-source",
    SESSION_ID,
    near_future(10),
    vec![WatchTarget::RemotePid {
      host: "synthetic-host".to_string(),
      pid: 41,
      exit_file: None,
      log: None,
      pid_start: None,
    }],
  );
  let created = trigger.created_at.into_inner();
  // The job ended 4 s after registration, the server learned it 8 s later, and the wake fired 38 s
  // after that.
  let seen_gone_at = created + time::Duration::seconds(12);
  let fired_at = UtcDateTime::from(created + time::Duration::seconds(50));
  for source in [EndSource::SacctEnd, EndSource::ExitFileMtime, EndSource::EndRecorder] {
    let end = RemoteTargetEnd {
      end_at: Some(created + time::Duration::seconds(4)),
      source: Some(source),
      clock_offset_ms: Some(7),
      seen_gone_at,
    };
    let log = build_fire_log(&trigger, fired_at, &[end], false);
    let fields = log.end.expect("the recorded end is logged");
    assert_eq!(fields.source, source);
    assert_eq!(fields.lag_ms, 46_000, "{source} lags from the fire moment, not from seen_gone_at");
  }
}

#[test]
fn fire_log_counts_a_wait_registered_after_the_end_from_the_registration() {
  let trigger = pending_trigger(
    "synthetic-fire-log-early-end",
    SESSION_ID,
    near_future(10),
    vec![WatchTarget::RemotePid {
      host: "synthetic-host".to_string(),
      pid: 41,
      exit_file: None,
      log: None,
      pid_start: None,
    }],
  );
  let created = trigger.created_at.into_inner();
  let end = RemoteTargetEnd {
    end_at: Some(created - time::Duration::seconds(30)),
    source: Some(EndSource::SacctEnd),
    clock_offset_ms: Some(7),
    seen_gone_at: created - time::Duration::seconds(29),
  };
  let log = build_fire_log(
    &trigger,
    UtcDateTime::from(created + time::Duration::seconds(20)),
    &[end],
    false,
  );
  let fields = log.end.expect("the recorded end is logged");
  assert_eq!(fields.lag_ms, 20_000, "an end before the registration lags from the registration");
}

// ---- End-time readback: scripted ssh sequences ----

/// The fixed end instant a scripted sequence writes, far before any test's creation time, as one
/// epoch.ns line.
const SCRIPTED_END_NS: i128 = 1_700_000_060_500_000_000;

/// The same instant as the epoch.ns line the recorder writes.
fn scripted_end_line() -> String {
  format!("{}.500000000", SCRIPTED_END_NS / 1_000_000_000)
}

fn sequence(entries: serde_json::Value) -> Value {
  json!({ "sequence": entries })
}

fn scripted_manager(
  features: Arc<FeatureContext>,
  root: &Path,
  ssh_sequence: Value,
  sacct_sequence: Value,
) -> Arc<TriggerManager> {
  fake_manager(features, root, sequence(ssh_sequence), sequence(sacct_sequence))
}

fn fake_calls(root: &Path, role: &str) -> usize {
  std::fs::read_to_string(root.join("fake-bin").join(format!("{role}.calls")))
    .expect("the fake recorded its call count")
    .trim()
    .parse()
    .expect("the call count parses")
}

/// One JSON array of argv per invocation of the fake program.
fn fake_argv(root: &Path, role: &str) -> Vec<Vec<String>> {
  std::fs::read_to_string(root.join("fake-bin").join(format!("{role}.argv.jsonl")))
    .expect("the fake recorded its argv")
    .lines()
    .map(|line| serde_json::from_str(line).expect("an argv line parses"))
    .collect()
}

fn log_line_count(text: &str, line: &str) -> usize {
  text.lines().filter(|logged| logged.contains(line)).count()
}

/// One `key=value` field of the rendered log text, up to the next space or newline.
fn log_field(text: &str, field: &str) -> String {
  let start =
    text.find(&format!("{field}=")).expect("the log line names the field") + field.len() + 1;
  let rest = &text[start..];
  let end = rest.find([' ', '\n']).unwrap_or(rest.len());
  rest[..end].to_string()
}

async fn wait_until_fired(manager: &Arc<TriggerManager>, trigger_id: &str) -> PendingTrigger {
  for _ in 0..500 {
    sleep(Duration::from_millis(10)).await;
    if let Ok(trigger) = manager.load_trigger(SESSION_ID, trigger_id).await
      && trigger.status == TriggerStatus::Fired
    {
      return trigger;
    }
  }
  panic!("trigger {trigger_id} never fired");
}

/// The wait until the capture holds one trigger's `trigger_fired` line. `stamp_fired` writes the
/// Fired record before it emits that line, so a test that read the capture the moment the record
/// turned Fired could still miss it.
async fn wait_for_fire_line(log: &LogCapture, trigger_id: &str) {
  for _ in 0..500 {
    if log.text().lines().any(|line| line.contains("trigger_fired") && line.contains(trigger_id)) {
      return;
    }
    sleep(Duration::from_millis(10)).await;
  }
  panic!("the trigger_fired line for {trigger_id} never appeared; captured:\n{}", log.text());
}

/// A scripted pid-only wake, end to end. The verify ssh starts the end recorder, the probes wake on
/// the ALIVE→DEAD transition, and the DEAD probe reads the end file back in the same ssh.
#[tokio::test]
#[ignore = "integration"]
async fn scripted_remote_pid_wake_wakes_and_logs_the_recorded_end() {
  let (home, features) = feature_context();
  add_task_node(&features, SESSION_ID).await;
  install_dispatcher(&features);
  let end_line = scripted_end_line();
  let ssh_sequence = json!([
    { "stdout": "ALIVE\n", "stderr": "", "exit": 0 },
    { "stdout": "$NOW_NS\nALIVE\n", "stderr": "", "exit": 0 },
    { "stdout": format!("$NOW_NS\n{end_line}\nDEAD\n"), "stderr": "", "exit": 0 },
  ]);
  let manager = scripted_manager(Arc::clone(&features), home.path(), ssh_sequence, json!([]));
  let log = LogCapture::default();
  let _capture = log.install();

  let trigger = manager
    .create_trigger(
      SESSION_ID,
      3600,
      "scripted wake",
      Some(vec![WatchTarget::RemotePid {
        host: "synthetic-host".to_string(),
        pid: 41,
        exit_file: None,
        log: None,
        pid_start: None,
      }]),
      None,
      None,
      true,
    )
    .await
    .expect("the scripted wake registers");
  let fired = wait_until_fired(&manager, &trigger.id).await;
  assert_eq!(
    fired.fire_reason.as_deref(),
    Some("completed"),
    "the wait that wakes today still wakes"
  );

  // ssh processes per wake: the same 3 the before build starts (1 verify + 2 probe rounds), each
  // logged once.
  assert_eq!(fake_calls(home.path(), "fake-ssh"), 3);
  let started_lines = log_line_count(&log.text(), "remote_ssh_started");
  assert_eq!(started_lines, 3, "{}", log.text());
  let purposes: Vec<String> = log
    .text()
    .lines()
    .filter(|line| line.contains("remote_ssh_started"))
    .map(|line| log_field(line, "purpose"))
    .collect();
  assert_eq!(purposes, ["verify", "probe", "probe"], "{}", log.text());
  assert_eq!(
    fake_argv(home.path(), "fake-ssh").len(),
    3,
    "every logged start names one ssh process"
  );

  // The recorder rode the verify ssh, and the end readback rode the DEAD probe: no extra ssh per
  // wake.
  let argv = fake_argv(home.path(), "fake-ssh");
  let verify_command = argv[0].last().expect("the remote command");
  assert!(verify_command.contains(&format!("watch-{}/41.end", trigger.id)), "{verify_command}");
  assert!(verify_command.contains("setsid sh -c 'timeout 3600 tail --pid=41"), "{verify_command}");
  let dead_command = argv[2].last().expect("the remote command");
  assert!(
    dead_command.contains(&format!("cat \"$HOME/charliebot_runs/watch-{}/41.end\"", trigger.id)),
    "{dead_command}"
  );
  assert!(
    dead_command.contains(&format!("rm -f \"$HOME/charliebot_runs/watch-{}/41.end\"", trigger.id)),
    "{dead_command}"
  );

  // The trigger_fired line carries the new fields, and the end converts by the offset it measured
  // in the same ssh.
  wait_for_fire_line(&log, &trigger.id).await;
  let text = log.text();
  let fired_lines: Vec<&str> = text
    .lines()
    .filter(|line| line.contains("trigger_fired") && line.contains(&trigger.id))
    .collect();
  assert_eq!(fired_lines.len(), 1, "{text}");
  let line = fired_lines[0];
  for field in [
    "remote_end_at=",
    "end_source=end_recorder",
    "lag_ms=",
    "clock_offset_ms=",
    "seen_gone_at=",
    "recovered=false",
    "wait_s=",
  ] {
    assert!(line.contains(field), "missing {field}: {line}");
  }
  let offset_ms: i128 =
    log_field(line, "clock_offset_ms").parse().expect("the offset is an integer");
  let remote_end_at = log_field(line, "remote_end_at");
  let end_ns = OffsetDateTime::parse(&remote_end_at, &Rfc3339)
    .expect("the end instant parses")
    .unix_timestamp_nanos();
  assert_eq!(end_ns, SCRIPTED_END_NS - offset_ms * 1_000_000);
  let lag_ms: i64 = log_field(line, "lag_ms").parse().expect("the lag is an integer");
  assert!(
    lag_ms >= 0,
    "the job ended before the trigger was created, so the lag runs from creation: {line}"
  );
  let wait_s: f64 = log_field(line, "wait_s").parse().expect("the wait is a float");
  assert!(wait_s > 0.0, "{line}");
}

/// The same scripted wake after boot recovery: the waiter the recovery started logs
/// `recovered=true`.
#[tokio::test]
#[ignore = "integration"]
async fn a_recovered_remote_wake_logs_recovered_true() {
  let (home, features) = feature_context();
  add_task_node(&features, SESSION_ID).await;
  install_dispatcher(&features);
  let ssh_sequence = json!([
    { "stdout": "$NOW_NS\nALIVE\n", "stderr": "", "exit": 0 },
    { "stdout": format!("$NOW_NS\n{}\nDEAD\n", scripted_end_line()), "stderr": "", "exit": 0 },
  ]);
  let manager = scripted_manager(Arc::clone(&features), home.path(), ssh_sequence, json!([]));
  let trigger = pending_trigger(
    "synthetic-recovered-remote",
    SESSION_ID,
    near_future(60),
    vec![WatchTarget::RemotePid {
      host: "synthetic-host".to_string(),
      pid: 41,
      exit_file: None,
      log: None,
      pid_start: None,
    }],
  );
  manager.save_trigger(&trigger).await.expect("save the pending trigger");
  let log = LogCapture::default();
  let _capture = log.install();
  manager.recover_pending().await.expect("recover pending triggers");
  let fired = wait_until_fired(&manager, &trigger.id).await;
  assert_eq!(fired.fire_reason.as_deref(), Some("completed"));
  wait_for_fire_line(&log, &trigger.id).await;
  let text = log.text();
  let line = text
    .lines()
    .find(|line| line.contains("trigger_fired") && line.contains(&trigger.id))
    .expect("the fire logged");
  assert!(line.contains("recovered=true"), "{line}");
  assert!(line.contains("end_source=end_recorder"), "{line}");
}

/// A scripted remote slurm wake: the sacct readback ssh that answers the terminal state also
/// carries the clock and zone lines the `End` conversion reads.
#[tokio::test]
#[ignore = "integration"]
async fn scripted_remote_slurm_wake_reads_the_sacct_end() {
  let (home, features) = feature_context();
  let end_raw = "2026-11-03T09:12:29";
  let ssh_sequence = json!([
    { "stdout": format!("$NOW_NS\n+0000\n123|RUNNING|0:0|\n{SQUEUE_EMPTY_TRAILER}"), "stderr": "", "exit": 0 },
    {
      "stdout": format!("$NOW_NS\n+0000\n123|COMPLETED|0:0|{end_raw}\n{SQUEUE_EMPTY_TRAILER}"),
      "stderr": "",
      "exit": 0
    },
  ]);
  let manager = scripted_manager(Arc::clone(&features), home.path(), ssh_sequence, json!([]));
  let trigger =
    pending_trigger("synthetic-scripted-slurm", SESSION_ID, near_future(10), Vec::new());
  let log = LogCapture::default();
  let _capture = log.install();
  let target = SlurmJob {
    kind: "slurm_job".to_string(),
    host: Some("synthetic-host".to_string()),
    job_id: 123,
  };
  let outcome = manager.wait_with_sacct(&trigger, &[target]).await.expect("remote SLURM wait");
  let (finished, still_alive, ends) = (outcome.finished, outcome.still_alive, outcome.remote_ends);
  assert_eq!(finished, ["synthetic-host:slurm:123: COMPLETED 0:0"]);
  assert!(still_alive.is_empty());
  assert_eq!(
    fake_calls(home.path(), "fake-ssh"),
    2,
    "one ssh per probe round, as the before build starts"
  );
  assert_eq!(log_line_count(&log.text(), "remote_ssh_started"), 2, "{}", log.text());
  assert_eq!(ends.len(), 1);
  let end = &ends[0];
  assert_eq!(end.source, Some(EndSource::SacctEnd));
  let expected_utc = OffsetDateTime::parse("2026-11-03T09:12:29Z", &Rfc3339)
    .expect("the end instant parses")
    .unix_timestamp_nanos();
  let offset_ms = i128::from(end.clock_offset_ms.expect("the readback measured an offset"));
  assert_eq!(
    end.end_at.expect("the end converts").unix_timestamp_nanos(),
    expected_utc - offset_ms * 1_000_000
  );
}

/// A scripted `--cmd` wake: the exit read it pays anyway also reads the file's mtime as the end
/// instant.
#[tokio::test]
#[ignore = "integration"]
async fn scripted_remote_cmd_wake_reads_the_exit_file_mtime() {
  let (home, features) = feature_context();
  let ssh_sequence = json!([
    { "stdout": "ALIVE\n", "stderr": "", "exit": 0 },
    { "stdout": "DEAD\n", "stderr": "", "exit": 0 },
    { "stdout": "$NOW_NS\n7\n1700000060.500000000\n", "stderr": "", "exit": 0 },
  ]);
  let manager = scripted_manager(Arc::clone(&features), home.path(), ssh_sequence, json!([]));
  let trigger = pending_trigger("synthetic-scripted-cmd", SESSION_ID, near_future(10), Vec::new());
  let log = LogCapture::default();
  let _capture = log.install();
  let target = RemotePid {
    kind: "remote_pid".to_string(),
    host: "synthetic-host".to_string(),
    pid: 41,
    exit_file: Some("/synthetic/exit".to_string()),
    log: None,
    pid_start: None,
  };
  let WaitGroupOutcome { finished, still_alive, remote_ends: ends, .. } =
    manager.wait_with_remote_probe(&trigger, &[target]).await.expect("remote wait");
  assert_eq!(finished, ["synthetic-host:41: exit 7"]);
  assert!(still_alive.is_empty());
  // ssh processes per wake: the same 3 the before build starts (2 probe rounds + 1 exit read).
  assert_eq!(fake_calls(home.path(), "fake-ssh"), 3);
  assert_eq!(log_line_count(&log.text(), "remote_ssh_started"), 3, "{}", log.text());
  assert!(ends[0].source == Some(EndSource::ExitFileMtime));
  let offset_ms = i128::from(ends[0].clock_offset_ms.expect("the readback measured an offset"));
  assert_eq!(
    ends[0].end_at.expect("the end converts").unix_timestamp_nanos(),
    1_700_000_060_500_000_000 - offset_ms * 1_000_000
  );
  let purposes: Vec<String> = log
    .text()
    .lines()
    .filter(|line| line.contains("remote_ssh_started"))
    .map(|line| log_field(line, "purpose"))
    .collect();
  assert_eq!(purposes, ["probe", "probe", "readback"], "{}", log.text());
}

/// A scripted pid-only wake whose recorder left no end file: the fire is untouched and the warning
/// names the trigger, and the line reads `end_source=none` without the end-derived fields.
#[tokio::test]
#[ignore = "integration"]
async fn a_dead_probe_without_an_end_file_warns_and_fires_without_end_fields() {
  let (home, features) = feature_context();
  add_task_node(&features, SESSION_ID).await;
  install_dispatcher(&features);
  let ssh_sequence = json!([
    { "stdout": "ALIVE\n", "stderr": "", "exit": 0 },
    { "stdout": "$NOW_NS\nALIVE\n", "stderr": "", "exit": 0 },
    { "stdout": "$NOW_NS\nDEAD\n", "stderr": "", "exit": 0 },
  ]);
  let manager = scripted_manager(Arc::clone(&features), home.path(), ssh_sequence, json!([]));
  let log = LogCapture::default();
  let _capture = log.install();
  let trigger = manager
    .create_trigger(
      SESSION_ID,
      3600,
      "wake without an end file",
      Some(vec![WatchTarget::RemotePid {
        host: "synthetic-host".to_string(),
        pid: 41,
        exit_file: None,
        log: None,
        pid_start: None,
      }]),
      None,
      None,
      true,
    )
    .await
    .expect("the scripted wake registers");
  let fired = wait_until_fired(&manager, &trigger.id).await;
  assert_eq!(
    fired.fire_reason.as_deref(),
    Some("completed"),
    "the missing end file never blocks the fire"
  );
  wait_for_fire_line(&log, &trigger.id).await;
  let text = log.text();
  let warning =
    text.lines().find(|line| line.contains("remote_end_read_failed")).expect("the warning logged");
  assert!(warning.contains(&trigger.id), "{warning}");
  let line = text.lines().find(|line| line.contains("trigger_fired")).expect("the fire logged");
  assert!(line.contains("end_source=none"), "{line}");
  for absent in ["remote_end_at=", "lag_ms=", "clock_offset_ms="] {
    assert!(!line.contains(absent), "{absent} must be absent: {line}");
  }
  assert!(line.contains("seen_gone_at="), "the server did see the target gone: {line}");
}

#[tokio::test]
async fn an_unreadable_trigger_file_wakes_its_open_session_once() -> anyhow::Result<()> {
  let (_home, features) = feature_context();
  let manager = manager_over(&features);
  let (open, archived) = (SESSION_ID, "archived-wait");
  add_task_node(&features, open).await;
  add_task_node(&features, archived).await;
  archive_task(&features, archived).await;
  let text = r#"{"id":"future","watch_targets":[{"kind":"future_kind"}]}"#;
  for session_id in [open, archived] {
    manager
      .save_trigger(&pending_trigger("watched", session_id, near_future(3600), Vec::new()))
      .await?;
    std::fs::write(manager.trigger_path(session_id, "future"), text)?;
  }
  let ended = r#"{"id":"ended","status":"fired","watch_targets":[{"kind":"future_kind"}]}"#;
  std::fs::write(manager.trigger_path(open, "ended"), ended)?;

  manager.recover_pending().await?;
  stop_waiters(&manager);
  manager.recover_pending().await?;

  let inputs = scheduled_inputs(&features);
  assert_eq!(inputs.len(), 1, "{inputs:?}");
  assert!(inputs[0].contains("Trigger future "), "{inputs:?}");
  assert!(manager.tasks.lock().unwrap().contains_key("watched"));
  assert_eq!(std::fs::read_to_string(manager.trigger_path(open, "future"))?, text);
  let facts = features.store.load_all_facts(archived)?;
  assert!(!facts.iter().any(|event| {
    event.get("type").and_then(CompactValue::as_str) == Some(event_types::SCHEDULED_TRIGGER)
  }));
  Ok(())
}

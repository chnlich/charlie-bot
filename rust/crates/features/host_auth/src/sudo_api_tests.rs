use std::ffi::OsString;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request as HttpRequest};
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::credentials::load_credentials;
use charliebot_core::hot_reload::HotReload;
use charliebot_core::run_token::{self, RunTokenClaims};
use charliebot_registry::backend::{
  AgentBackend, BackendFactory, BackendTraits, BackendTypeRegistration, LaunchArgs, ResumeStyle,
};
use charliebot_registry::sequence::SequenceCompletion;
use charliebot_registry::store_hooks::store_hooks;
use charliebot_registry::{Registry, RegistryError, StartupState};
use charliebot_store::metadata::TaskProfile;
use charliebot_store::run_records::{RunKind, RunRecord};
use charliebot_store::{CreateTask, Store, TaskCaller};
use charliebot_tasks::completion::TaskCompletion;
use charliebot_tasks::dispatch::{DispatchExecutor, Dispatcher, RunFinishedCompletion};
use futures_util::FutureExt;
use serde_json::Map;
use serde_json::Value;
use tempfile::TempDir;
use tokio::sync::Notify;
use tower::ServiceExt;

use super::*;
use crate::sudo_request::{CreateRequest, SUDO_DEFAULT_TIMEOUT_SEC, SUDO_MAX_TIMEOUT_SEC, fingerprint};

const HOST: &str = "blanc";
const COMMAND: &str = "swapon --show";

const TEST_BACKEND: &str = "sudo-test-backend";

/// A backend type that no session launches: the fixture only needs a session node that the store accepts.
struct NeverBuilt;

impl BackendFactory for NeverBuilt {
  fn build(
    &self,
    _option: Option<&BackendOption>,
    _cfg: &CharlieBotConfig,
    _launch: LaunchArgs,
  ) -> anyhow::Result<Box<dyn AgentBackend>> {
    anyhow::bail!("the sudo test backend is never launched")
  }
}

fn register_test_backend(registry: &mut Registry) -> Result<(), RegistryError> {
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
    },
    option_model: |_| Ok(()),
    factory: Arc::new(NeverBuilt),
    lifecycle: None,
    translate_fallback: false,
  })
}

/// A temporary home with `host_auth.sudo_hosts` set, a store, and one manager session that the requests name.
struct Fixture {
  home: TempDir,
  features: Arc<FeatureContext>,
  session: String,
}

async fn fixture() -> Fixture {
  fixture_with_whitelist(true).await
}

async fn fixture_with_whitelist(whitelisted: bool) -> Fixture {
  let home = tempfile::tempdir().expect("a temporary home");
  std::fs::write(home.path().join("credentials.yaml"), "charliebot:\n  access_key: test-key\n").expect("credentials");
  let sudo_hosts = if whitelisted { format!("  sudo_hosts: [{HOST}]\n") } else { String::new() };
  std::fs::write(
      home.path().join("config.yaml"),
      format!("host_auth:\n{sudo_hosts}backends:\n  options:\n    - {{id: {TEST_BACKEND}, label: Synthetic, type: synthetic, model: model-a}}\n"),
    )
    .expect("config");
  let mut registry = Registry::new();
  registry.register_package("features.host_auth", crate::register).expect("the package registers");
  registry.register_package("test.backend", register_test_backend).expect("the test backend registers");
  let registry = Arc::new(registry);
  let cfg = registry.load_config(home.path()).expect("the config loads");
  let store =
    Arc::new(Store::new(cfg, registry.metadata_slots(), store_hooks(Arc::clone(&registry))).expect("the store opens"));
  let config_registry = Arc::clone(&registry);
  let config_home = home.path().to_path_buf();
  let config = Arc::new(HotReload::new(
    home.path().join("config.yaml"),
    "sudo_test_config_reload_failed",
    Box::new(move || config_registry.load_config(&config_home)),
  ));
  let credential_home = home.path().to_path_buf();
  let credentials = Arc::new(HotReload::new(
    home.path().join("credentials.yaml"),
    "sudo_test_credentials_reload_failed",
    Box::new(move || load_credentials(&credential_home)),
  ));
  let session = store
    .create_task(
      CreateTask {
        request_id: "sudo-test".to_string(),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: None,
        name: Some("sudo-test".to_string()),
        backend: Some(TEST_BACKEND.to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::System,
      Map::new(),
    )
    .await
    .expect("a session node")
    .id;
  let features =
    Arc::new(FeatureContext { config, credentials, store, registry, startup: Arc::new(StartupState::default()) });
  Fixture { home, features, session }
}

struct HomeEnv {
  charliebot_home: Option<OsString>,
}

impl Drop for HomeEnv {
  fn drop(&mut self) {
    // SAFETY: every test that changes the process home holds the shared host-auth test lock.
    unsafe {
      match self.charliebot_home.take() {
        Some(value) => std::env::set_var(charliebot_core::home::CHARLIEBOT_HOME_ENV, value),
        None => std::env::remove_var(charliebot_core::home::CHARLIEBOT_HOME_ENV),
      }
    }
  }
}

fn use_home(home: &Path) -> HomeEnv {
  let previous = HomeEnv { charliebot_home: std::env::var_os(charliebot_core::home::CHARLIEBOT_HOME_ENV) };
  // SAFETY: every test that changes the process home holds the shared host-auth test lock.
  unsafe { std::env::set_var(charliebot_core::home::CHARLIEBOT_HOME_ENV, home) };
  previous
}

fn api_request(method: Method, path: &str, payload: Value, token: Option<&str>) -> HttpRequest<Body> {
  let mut request =
    HttpRequest::builder().method(method).uri(path).header(axum::http::header::CONTENT_TYPE, "application/json");
  if let Some(token) = token {
    request = request.header(axum::http::header::AUTHORIZATION, format!("Bearer {token}"));
  }
  request.body(Body::from(payload.to_string())).expect("the HTTP request builds")
}

async fn response_value(response: Response) -> (StatusCode, Value) {
  let status = response.status();
  let bytes = to_bytes(response.into_body(), usize::MAX).await.expect("the response body reads");
  (status, serde_json::from_slice(&bytes).expect("the response body is JSON"))
}

async fn launched_token(fixture: &Fixture) -> String {
  let claims = RunTokenClaims {
    session_id: fixture.session.clone(),
    run_id: "sudo-test-run".to_string(),
    agent: "worker".to_string(),
  };
  let run = RunRecord {
    id: claims.run_id.clone(),
    session_id: claims.session_id.clone(),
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
    sequence_ref: None,
    raw_log_ref: None,
    events_ref: None,
    result_ref: None,
    claimed_at: None,
  };
  let guard = fixture.features.store.control_lock().await;
  fixture
    .features
    .store
    .register_run_locked(&guard, &fixture.session, run, Some("sudo API auth test"))
    .await
    .expect("the run registers");
  drop(guard);
  fixture
    .features
    .store
    .record_launch(&fixture.session, &claims.run_id, 424242, "12345")
    .await
    .expect("the run launches");
  run_token::sign_run_token(&claims, "test-key").expect("the run token signs")
}

fn create_payload(session_id: &str) -> Value {
  json!({
    "session_id": session_id,
    "host": HOST,
    "command": COMMAND,
    "reason": "check swap",
    "rollback": "read only",
  })
}

#[derive(Clone, Debug, PartialEq)]
struct Launch {
  session_id: String,
  input_types: Vec<String>,
}

#[derive(Default)]
struct WakeRecorder(Mutex<Vec<Launch>>);

impl WakeRecorder {
  fn launches(&self) -> Vec<Launch> {
    self.0.lock().expect("the wake log mutex is not poisoned").clone()
  }
}

impl DispatchExecutor for WakeRecorder {
  fn launch<'a>(
    &'a self,
    session_id: &'a str,
    pending_inputs: &'a [charliebot_store::ChatEvent],
    _launch_run_id: Option<&'a str>,
  ) -> BoxFuture<'a, charliebot_store::StoreResult<Option<String>>> {
    Box::pin(async move {
      let input_types = pending_inputs
        .iter()
        .map(|event| {
          event.get("type").and_then(charliebot_store::compact::CompactValue::as_str).unwrap_or_default().to_string()
        })
        .collect();
      self
        .0
        .lock()
        .expect("the wake log mutex is not poisoned")
        .push(Launch { session_id: session_id.to_string(), input_types });
      Ok(Some("synthetic-wake-run".to_string()))
    })
  }
}

fn install_wake_recorder(features: &Arc<FeatureContext>) -> Arc<WakeRecorder> {
  let completion = Arc::new(TaskCompletion::new(Arc::clone(features)));
  let sequence: Arc<dyn SequenceCompletion> = completion.clone();
  let run: Arc<dyn RunFinishedCompletion> = completion;
  let dispatcher = Dispatcher::new(Arc::clone(&features.store), Arc::clone(features), sequence, run);
  let recorder = Arc::new(WakeRecorder::default());
  dispatcher.set_executor(Some(recorder.clone()));
  features.startup.insert(dispatcher).expect("the dispatcher registers");
  recorder
}

static EXECUTOR_STARTED: LazyLock<Notify> = LazyLock::new(Notify::new);
static EXECUTOR_RELEASE: LazyLock<Notify> = LazyLock::new(Notify::new);

fn held_verbatim_success(_record: SudoRecord, password: ZeroizingBytes) -> BoxFuture<'static, anyhow::Result<Outcome>> {
  async move {
    let password_is_verbatim = password.as_bytes() == b"  preserve  ";
    EXECUTOR_STARTED.notify_one();
    EXECUTOR_RELEASE.notified().await;
    anyhow::ensure!(password_is_verbatim, "the route changed the password bytes");
    Ok(Outcome { exit_code: Some(0), output_summary: "command completed\n".to_string() })
  }
  .boxed()
}

/// A pending request written to the fixture's home, expiring `expires_in_sec` from now (negative: already expired).
fn pending(fixture: &Fixture, expires_in_sec: i64) -> SudoRecord {
  let settings = HostAuthConfig { sudo_hosts: vec![HOST.to_string()], ..HostAuthConfig::default() };
  let request = CreateRequest {
    session_id: fixture.session.clone(),
    host: HOST.to_string(),
    command: COMMAND.to_string(),
    reason: "check swap".to_string(),
    rollback: "read only".to_string(),
    change_ticket: None,
    timeout_sec: None,
  };
  let now = timestamps::utc_now();
  let mut record = new_record(request, &settings, now, new_id()).expect("the request is valid");
  record.expires_at = rfc3339(now + time::Duration::seconds(expires_in_sec));
  store::write(fixture.home.path(), &record).expect("the request writes");
  record
}

/// How many session messages the lifecycle wrote for the fixture's session.
fn messages(fixture: &Fixture) -> usize {
  let events = fixture.features.store.load_all_facts_view_sync(&fixture.session).expect("the session events read");
  events
    .iter()
    .filter(|event| event["type"] == event_types::AGENT_MESSAGE && event[event_types::FROM_SESSION_NAME] == SENDER)
    .count()
}

fn finished_ok(_record: SudoRecord, _password: ZeroizingBytes) -> BoxFuture<'static, anyhow::Result<Outcome>> {
  async { Ok(Outcome { exit_code: Some(0), output_summary: "swap: none\n".to_string() }) }.boxed()
}

fn wrong_password(_record: SudoRecord, password: ZeroizingBytes) -> BoxFuture<'static, anyhow::Result<Outcome>> {
  async move {
    let answer = if password.as_bytes() == b"right" { 0 } else { 1 };
    Ok(Outcome { exit_code: Some(answer), output_summary: "wrong\n".to_string() })
  }
  .boxed()
}

fn status_of(fixture: &Fixture, id: &str) -> Status {
  store::read(fixture.home.path(), id).expect("the record reads").expect("the record exists").status
}

/// Waits until the record leaves `running`, so the spawned executor's write is visible.
async fn settled(fixture: &Fixture, id: &str) -> SudoRecord {
  for _ in 0..200 {
    let record = store::read(fixture.home.path(), id).expect("the record reads").expect("the record exists");
    if record.status != Status::Running && messages(fixture) == 1 {
      return record;
    }
    tokio::time::sleep(Duration::from_millis(10)).await;
  }
  panic!("the request {id} did not finish and notify its session");
}

/// One approval of the fixture's request. A refusal comes back as its status code.
async fn approve_with(fixture: &Fixture, id: &str, password: &str, run: RunFn) -> Result<SudoRecord, StatusCode> {
  let expected = fingerprint(HOST, COMMAND);
  let answer = start_execution(
    &fixture.features,
    fixture.home.path(),
    id,
    ZeroizingBytes::new(password.as_bytes().to_vec()),
    &expected,
    run,
  )
  .await
  .expect("the approval runs");
  answer.map_err(|response| response.status())
}

#[tokio::test]
async fn an_approval_runs_detached_writes_done_and_wakes_the_session_once() {
  let fixture = fixture().await;
  let record = pending(&fixture, 1800);
  let started = approve_with(&fixture, &record.id, "pw-secret", finished_ok).await.expect("the approval is accepted");
  assert_eq!(started.status, Status::Running, "the 202 answer carries the running record");
  let done = settled(&fixture, &record.id).await;
  assert_eq!(done.status, Status::Done);
  assert_eq!(done.exit_code, Some(0));
  assert_eq!(done.output_summary.as_deref(), Some("swap: none\n"));
  assert_eq!(messages(&fixture), 1, "one session message for the finished request");
  let on_disk = std::fs::read(fixture.home.path().join(store::DIR_NAME).join(format!("{}.json", record.id)))
    .expect("the file reads");
  assert!(!String::from_utf8_lossy(&on_disk).contains("pw-secret"), "the password is never persisted");
}

#[tokio::test]
async fn the_http_routes_enforce_run_token_scope_and_create_contract() {
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let fixture = fixture().await;
  let _home_env = use_home(fixture.home.path());
  let token = launched_token(&fixture).await;
  let router = routes(&fixture.features);

  let created = router
    .clone()
    .oneshot(api_request(Method::POST, REQUESTS_PATH, create_payload(&fixture.session), Some(&token)))
    .await
    .expect("create route answers");
  let (status, value) = response_value(created).await;
  assert_eq!(status, StatusCode::CREATED);
  assert_eq!(value["sha256"], fingerprint(HOST, COMMAND));
  assert_eq!(value["timeout_sec"], SUDO_DEFAULT_TIMEOUT_SEC);
  assert_eq!(value["status"], "pending");
  let id = value["id"].as_str().expect("the response has an id");
  assert_eq!(value["url"], sudo_request_link(id));
  let stored = store::read(fixture.home.path(), id).expect("the record reads").expect("the request exists");
  let created_at = timestamps::parse(&stored.created_at).expect("created_at parses");
  let expires_at = timestamps::parse(&stored.expires_at).expect("expires_at parses");
  assert_eq!((expires_at - created_at).whole_seconds(), SUDO_REQUEST_TTL_SEC as i64);

  let foreign_create = router
    .clone()
    .oneshot(api_request(Method::POST, REQUESTS_PATH, create_payload("another-session"), Some(&token)))
    .await
    .expect("cross-session create answers");
  assert_eq!(foreign_create.status(), StatusCode::FORBIDDEN);

  let foreign_list = router
    .clone()
    .oneshot(api_request(
      Method::GET,
      "/api/host-auth/sudo-requests?session_id=another-session",
      json!({}),
      Some(&token),
    ))
    .await
    .expect("cross-session list answers");
  assert_eq!(foreign_list.status(), StatusCode::FORBIDDEN);

  let body = json!({"password": "ignored", "expected_sha256": value["sha256"]});
  let approve = router
    .clone()
    .oneshot(api_request(Method::POST, &format!("{REQUESTS_PATH}/{id}/approve"), body, Some(&token)))
    .await
    .expect("agent approve answers");
  assert_eq!(approve.status(), StatusCode::FORBIDDEN);

  let reject = router
    .clone()
    .oneshot(api_request(
      Method::POST,
      &format!("{REQUESTS_PATH}/{id}/reject"),
      json!({"reason": "not allowed"}),
      Some(&token),
    ))
    .await
    .expect("agent reject answers");
  assert_eq!(reject.status(), StatusCode::FORBIDDEN);

  let unknown = router
    .oneshot(api_request(Method::POST, REQUESTS_PATH, create_payload("unknown-session"), None))
    .await
    .expect("unknown-session create answers");
  assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn an_empty_default_whitelist_refuses_an_http_create() {
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let fixture = fixture_with_whitelist(false).await;
  let _home_env = use_home(fixture.home.path());
  let response = routes(&fixture.features)
    .oneshot(api_request(Method::POST, REQUESTS_PATH, create_payload(&fixture.session), None))
    .await
    .expect("create route answers");
  let (status, _) = response_value(response).await;
  assert_eq!(status, StatusCode::BAD_REQUEST);
  assert!(store::list(fixture.home.path()).expect("the request directory reads").is_empty());
}

#[tokio::test]
async fn the_http_create_validates_timeout_and_change_ticket() {
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let fixture = fixture().await;
  let _home_env = use_home(fixture.home.path());
  let router = routes(&fixture.features);

  for timeout_sec in [0, SUDO_MAX_TIMEOUT_SEC + 1] {
    let mut payload = create_payload(&fixture.session);
    payload["timeout_sec"] = json!(timeout_sec);
    let response = router
      .clone()
      .oneshot(api_request(Method::POST, REQUESTS_PATH, payload, None))
      .await
      .expect("invalid timeout create answers");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "timeout {timeout_sec} is refused");
  }

  let mut reboot = create_payload(&fixture.session);
  reboot["command"] = json!("reboot");
  let missing_ticket = router
    .clone()
    .oneshot(api_request(Method::POST, REQUESTS_PATH, reboot.clone(), None))
    .await
    .expect("missing ticket create answers");
  assert_eq!(missing_ticket.status(), StatusCode::BAD_REQUEST);

  reboot["change_ticket"] = json!("CHG-2026-1184");
  reboot["timeout_sec"] = json!(SUDO_MAX_TIMEOUT_SEC);
  let accepted = router
    .clone()
    .oneshot(api_request(Method::POST, REQUESTS_PATH, reboot, None))
    .await
    .expect("ticketed create answers");
  let (status, value) = response_value(accepted).await;
  assert_eq!(status, StatusCode::CREATED);
  let id = value["id"].as_str().expect("the response has an id");
  let stored = store::read(fixture.home.path(), id).expect("the record reads").expect("the record exists");
  assert_eq!(stored.timeout_sec, SUDO_MAX_TIMEOUT_SEC);
  assert_eq!(stored.change_ticket.as_deref(), Some("CHG-2026-1184"));
}

#[tokio::test]
async fn a_list_expires_an_old_request_and_wakes_its_session_once() {
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let fixture = fixture().await;
  let _home_env = use_home(fixture.home.path());
  let wakes = install_wake_recorder(&fixture.features);
  let due = pending(&fixture, -1);

  let response = routes(&fixture.features)
    .oneshot(api_request(Method::GET, REQUESTS_PATH, json!({}), None))
    .await
    .expect("list route answers");
  let (status, value) = response_value(response).await;
  assert_eq!(status, StatusCode::OK);
  assert_eq!(value["requests"][0]["status"], "expired");
  assert_eq!(status_of(&fixture, &due.id), Status::Expired);

  expire_due_in(&fixture.features, fixture.home.path()).await.expect("a later poll does not fail");
  assert_eq!(messages(&fixture), 1);
  assert_eq!(
    wakes.launches(),
    [Launch { session_id: fixture.session.clone(), input_types: vec![event_types::AGENT_MESSAGE.to_string()] }]
  );
}

#[tokio::test]
async fn a_dropped_http_response_does_not_cancel_the_running_executor() {
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let fixture = fixture().await;
  let _home_env = use_home(fixture.home.path());
  let record = pending(&fixture, 1800);
  let response = routes_with_runner(&fixture.features, held_verbatim_success)
    .oneshot(api_request(
      Method::POST,
      &format!("{REQUESTS_PATH}/{}/approve", record.id),
      json!({"password": "  preserve  ", "expected_sha256": record.sha256}),
      None,
    ))
    .await
    .expect("approve route answers");
  let (status, value) = response_value(response).await;
  assert_eq!(status, StatusCode::ACCEPTED);
  assert_eq!(value["status"], "running");
  assert_eq!(status_of(&fixture, &record.id), Status::Running);

  tokio::time::timeout(Duration::from_secs(1), EXECUTOR_STARTED.notified())
    .await
    .expect("the executor starts while the accepted response is already gone");
  EXECUTOR_RELEASE.notify_one();
  let done = settled(&fixture, &record.id).await;
  assert_eq!(done.status, Status::Done);
  assert_eq!(messages(&fixture), 1);
  let event_text = fixture
    .features
    .store
    .load_all_facts_view_sync(&fixture.session)
    .expect("session events read")
    .iter()
    .find(|event| event["type"] == event_types::AGENT_MESSAGE && event[event_types::FROM_SESSION_NAME] == SENDER)
    .expect("the command result wakes the session")["content"]
    .as_str()
    .expect("the event content is text")
    .to_string();
  assert!(!event_text.contains("preserve"), "the password is not emitted to chat");
}

#[tokio::test]
async fn concurrent_http_approvals_return_one_202_and_one_409() {
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let fixture = fixture().await;
  let _home_env = use_home(fixture.home.path());
  let record = pending(&fixture, 1800);
  let router = routes_with_runner(&fixture.features, held_verbatim_success);
  let approve = || {
    api_request(
      Method::POST,
      &format!("{REQUESTS_PATH}/{}/approve", record.id),
      json!({"password": "  preserve  ", "expected_sha256": record.sha256}),
      None,
    )
  };

  let (first, second) = tokio::join!(router.clone().oneshot(approve()), router.oneshot(approve()));
  let first = first.expect("first approval answers");
  let second = second.expect("second approval answers");
  let (accepted, conflict) = if first.status() == StatusCode::ACCEPTED { (first, second) } else { (second, first) };
  let (status, value) = response_value(accepted).await;
  assert_eq!(status, StatusCode::ACCEPTED);
  assert_eq!(value["status"], "running");
  assert_eq!(conflict.status(), StatusCode::CONFLICT);

  tokio::time::timeout(Duration::from_secs(1), EXECUTOR_STARTED.notified())
    .await
    .expect("only the accepted route starts the executor");
  EXECUTOR_RELEASE.notify_one();
  settled(&fixture, &record.id).await;
  assert_eq!(messages(&fixture), 1);
}

#[tokio::test]
async fn a_wrong_password_ends_failed_after_one_attempt() {
  let fixture = fixture().await;
  let record = pending(&fixture, 1800);
  approve_with(&fixture, &record.id, "wrong", wrong_password).await.expect("the approval is accepted");
  let failed = settled(&fixture, &record.id).await;
  assert_eq!(failed.status, Status::Failed, "strict single attempt: no return to pending");
  assert_eq!(failed.exit_code, Some(1));
  assert_eq!(messages(&fixture), 1);
}

#[tokio::test]
async fn a_second_approval_is_refused_with_conflict_and_the_command_runs_once() {
  let fixture = fixture().await;
  let record = pending(&fixture, 1800);
  approve_with(&fixture, &record.id, "pw", finished_ok).await.expect("the first approval runs");
  let second = approve_with(&fixture, &record.id, "pw", finished_ok).await.expect_err("the second is refused");
  assert_eq!(second, StatusCode::CONFLICT);
  settled(&fixture, &record.id).await;
}

#[tokio::test]
async fn concurrent_approvals_let_exactly_one_execute() {
  let fixture = fixture().await;
  let record = pending(&fixture, 1800);
  let (first, second) = tokio::join!(
    approve_with(&fixture, &record.id, "pw", finished_ok),
    approve_with(&fixture, &record.id, "pw", finished_ok),
  );
  assert_eq!([first.is_ok(), second.is_ok()].iter().filter(|accepted| **accepted).count(), 1);
  settled(&fixture, &record.id).await;
  assert_eq!(messages(&fixture), 1);
}

#[tokio::test]
async fn a_mismatched_fingerprint_is_refused_and_the_request_stays_pending() {
  let fixture = fixture().await;
  let record = pending(&fixture, 1800);
  let refusal = start_execution(
    &fixture.features,
    fixture.home.path(),
    &record.id,
    ZeroizingBytes::new(b"pw".to_vec()),
    "0".repeat(64).as_str(),
    finished_ok,
  )
  .await
  .expect("the check runs")
  .expect_err("a changed fingerprint is refused");
  assert_eq!(refusal.status(), StatusCode::CONFLICT);
  assert_eq!(status_of(&fixture, &record.id), Status::Pending);
}

#[tokio::test]
async fn an_expired_request_is_refused_and_notified_once_even_when_swept_again() {
  let fixture = fixture().await;
  let record = pending(&fixture, -5);
  let refusal = approve_with(&fixture, &record.id, "pw", finished_ok).await.expect_err("an expired request is refused");
  assert_eq!(refusal, StatusCode::CONFLICT);
  assert_eq!(status_of(&fixture, &record.id), Status::Expired);
  expire_due_in(&fixture.features, fixture.home.path()).await.expect("the sweep runs");
  assert_eq!(messages(&fixture), 1, "one expiry message in total");
}

#[tokio::test]
async fn the_poller_sweep_expires_a_due_request_and_wakes_the_session_once() {
  let fixture = fixture().await;
  let wakes = install_wake_recorder(&fixture.features);
  let due = pending(&fixture, -1);
  let open = pending(&fixture, 1800);
  expire_due_in(&fixture.features, fixture.home.path()).await.expect("the sweep runs");
  expire_due_in(&fixture.features, fixture.home.path()).await.expect("a second sweep runs");
  assert_eq!(status_of(&fixture, &due.id), Status::Expired);
  assert_eq!(status_of(&fixture, &open.id), Status::Pending, "a request inside its TTL is left alone");
  assert_eq!(messages(&fixture), 1);
  assert_eq!(
    wakes.launches(),
    [Launch { session_id: fixture.session.clone(), input_types: vec![event_types::AGENT_MESSAGE.to_string()] }]
  );
}

#[tokio::test]
async fn a_running_record_left_by_a_restart_is_interrupted_and_announced_once() {
  let fixture = fixture().await;
  let wakes = install_wake_recorder(&fixture.features);
  let mut record = pending(&fixture, 1800);
  record.status = Status::Running;
  store::write(fixture.home.path(), &record).expect("the running record writes");
  recover_interrupted_in(&fixture.features, fixture.home.path()).await.expect("the recovery runs");
  recover_interrupted_in(&fixture.features, fixture.home.path()).await.expect("a second recovery runs");
  assert_eq!(status_of(&fixture, &record.id), Status::Interrupted);
  assert_eq!(messages(&fixture), 1);
  assert_eq!(
    wakes.launches(),
    [Launch { session_id: fixture.session.clone(), input_types: vec![event_types::AGENT_MESSAGE.to_string()] }]
  );
}

#[tokio::test]
async fn a_rejection_ends_the_request_and_a_second_decision_is_refused() {
  let fixture = fixture().await;
  let record = pending(&fixture, 1800);
  let rejected = match reject_locked(&fixture.features, fixture.home.path(), &record.id, Some("not tonight"))
    .await
    .expect("the rejection runs")
  {
    Ok(record) => record,
    Err(response) => panic!("the first rejection was refused with {}", response.status()),
  };
  assert_eq!(rejected.status, Status::Rejected);
  let again = reject_locked(&fixture.features, fixture.home.path(), &record.id, None)
    .await
    .expect("the second rejection runs")
    .expect_err("a rejected request takes no second decision");
  assert_eq!(again.status(), StatusCode::CONFLICT);
  assert_eq!(messages(&fixture), 1);
}

#[test]
fn the_listing_hides_a_request_that_ended_over_a_day_ago_and_deletes_one_over_a_week() {
  let home = tempfile::tempdir().expect("a temporary home");
  let now = timestamps::utc_now();
  let settings = HostAuthConfig { sudo_hosts: vec![HOST.to_string()], ..HostAuthConfig::default() };
  let make = |finished_days_ago: i64| {
    let request = CreateRequest {
      session_id: "s".to_string(),
      host: HOST.to_string(),
      command: COMMAND.to_string(),
      reason: "r".to_string(),
      rollback: "r".to_string(),
      change_ticket: None,
      timeout_sec: None,
    };
    let mut record = new_record(request, &settings, now, new_id()).expect("valid");
    record.status = Status::Done;
    record.finished_at = Some(rfc3339(now - time::Duration::days(finished_days_ago)));
    store::write(home.path(), &record).expect("writes");
    record
  };
  let recent = make(0);
  let stale = make(2);
  let expired_file = make(8);
  let shown = visible(home.path(), None, now).expect("the listing reads");
  let ids: Vec<&str> = shown.iter().map(|record| record.id.as_str()).collect();
  assert!(ids.contains(&recent.id.as_str()));
  assert!(!ids.contains(&stale.id.as_str()), "a request ended two days ago is not listed");
  assert!(store::read(home.path(), &expired_file.id).expect("reads").is_none(), "a week-old file is deleted");
}

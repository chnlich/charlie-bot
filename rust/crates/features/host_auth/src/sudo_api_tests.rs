use std::ffi::OsString;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request as HttpRequest};
use charliebot_agents::backend_pool::build_pool;
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::run_token::{self, CALLER_SESSION_HEADER, RunTokenClaims};
use charliebot_core::text_repr::sha256_hex;
use charliebot_services::backend::{
  AgentBackend, BackendFactory, BackendTraits, BackendTypeRegistration, LaunchArgs, ResumeStyle,
  ReviewImageReads,
};
use charliebot_services::{HookError, Late, RuntimeHooks, test_home};
use charliebot_session_api::build_handles;
use charliebot_store::compact::CompactValue;
use charliebot_store::metadata::TaskProfile;
use charliebot_store::run_records::{RunKind, RunRecord};
use charliebot_store::{ChatEvent, CreateTask, StoreResult, TaskCaller};
use charliebot_tasks::dispatch::DispatchExecutor;
use charliebot_tasks::task_runtime::TaskRuntime;
use futures_util::FutureExt;
use serde_json::Map;
use serde_json::Value;
use tempfile::TempDir;
use tokio::sync::Notify;
use tower::ServiceExt;

use super::*;
use crate::sudo_request::{
  CreateRequest, SUDO_DEFAULT_TIMEOUT_SEC, SUDO_MAX_TIMEOUT_SEC, fingerprint,
};

const HOST: &str = "host-a";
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

fn register_test_backend(registry: &mut RuntimeHooks) -> Result<(), HookError> {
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
    factory: Arc::new(NeverBuilt),
    lifecycle: None,
    translate_fallback: false,
  })
}

/// A temporary home with `host_auth.sudo_hosts` set, a store, and one manager session that the requests name.
struct Fixture {
  home: TempDir,
  features: Arc<FeatureContext>,
  tasks: Arc<TaskRuntime>,
  session: String,
}

async fn fixture() -> Fixture {
  fixture_with_whitelist(true).await
}

async fn fixture_with_whitelist(whitelisted: bool) -> Fixture {
  let home = tempfile::tempdir().expect("a temporary home");
  std::fs::write(home.path().join("credentials.yaml"), "charliebot:\n  access_key: test-key\n")
    .expect("credentials");
  let sudo_hosts = if whitelisted { format!("  sudo_hosts: [{HOST}]\n") } else { String::new() };
  std::fs::write(
      home.path().join("config.yaml"),
      format!("host_auth:\n{sudo_hosts}backends:\n  options:\n    - {{id: {TEST_BACKEND}, label: Synthetic, type: synthetic, model: model-a}}\n"),
    )
    .expect("config");
  let tasks = Late::default();
  let mut registry = RuntimeHooks::new();
  registry
    .install_package("features.host_auth", |hooks| crate::register(hooks, &tasks))
    .expect("the package registers");
  registry
    .install_package("test.backend", register_test_backend)
    .expect("the test backend registers");
  let features = test_home::features_over(home.path(), Arc::new(registry));
  let handles = build_handles(
    Arc::clone(&features),
    build_pool(home.path(), Arc::clone(&features.hooks), false),
  );
  tasks.set(Arc::clone(&handles.tasks));
  let session = features
    .store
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
  Fixture { home, features, tasks: Arc::clone(&handles.tasks), session }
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
  let previous =
    HomeEnv { charliebot_home: std::env::var_os(charliebot_core::home::CHARLIEBOT_HOME_ENV) };
  // SAFETY: every test that changes the process home holds the shared host-auth test lock.
  unsafe { std::env::set_var(charliebot_core::home::CHARLIEBOT_HOME_ENV, home) };
  previous
}

fn api_request(
  method: Method,
  path: &str,
  payload: Value,
  token: Option<&str>,
) -> HttpRequest<Body> {
  let mut request = HttpRequest::builder()
    .method(method)
    .uri(path)
    .header(axum::http::header::CONTENT_TYPE, "application/json");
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
    charliebot_home: None,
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
    review_start_sha: None,
    force_push_start_sha: None,
    sequence_ref: None,
    raw_log_ref: None,
    events_ref: None,
    result_ref: None,
    claimed_at: None,
    held_since: None,
    output_keys: Vec::new(),
    extra: Map::new(),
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
    pending_inputs: &'a [ChatEvent],
    _launch_run_id: Option<&'a str>,
  ) -> BoxFuture<'a, StoreResult<Option<String>>> {
    Box::pin(async move {
      let input_types = pending_inputs
        .iter()
        .map(|event| {
          event.get("type").and_then(CompactValue::as_str).unwrap_or_default().to_string()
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

fn install_wake_recorder(tasks: &TaskRuntime) -> Arc<WakeRecorder> {
  let recorder = Arc::new(WakeRecorder::default());
  tasks.dispatch.set_executor(Some(recorder.clone()));
  recorder
}

static EXECUTOR_STARTED: LazyLock<Notify> = LazyLock::new(Notify::new);
static EXECUTOR_RELEASE: LazyLock<Notify> = LazyLock::new(Notify::new);

fn held_verbatim_success(
  _record: SudoRecord,
  password: ZeroizingBytes,
) -> BoxFuture<'static, anyhow::Result<Outcome>> {
  async move {
    let password_is_verbatim = password.as_bytes() == b"  preserve  ";
    EXECUTOR_STARTED.notify_one();
    EXECUTOR_RELEASE.notified().await;
    anyhow::ensure!(password_is_verbatim, "the route changed the password bytes");
    Ok(Outcome { exit_code: Some(0), output_summary: "command completed\n".to_string() })
  }
  .boxed()
}

/// A pending request written to the fixture's home, created `created_hours_ago` hours before now and carrying the
/// `legacy_expires_at` a record from before the expiry removal may hold (none for a new record).
fn pending_at(
  fixture: &Fixture,
  created_hours_ago: i64,
  legacy_expires_at: Option<String>,
) -> SudoRecord {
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
  let now = timestamps::utc_now() - time::Duration::hours(created_hours_ago);
  let mut record = new_record(request, &settings, now, new_id()).expect("the request is valid");
  record.expires_at = legacy_expires_at;
  store::write(fixture.home.path(), &record).expect("the request writes");
  record
}

/// A new pending request, created now.
fn pending(fixture: &Fixture) -> SudoRecord {
  pending_at(fixture, 0, None)
}

/// How many session messages the lifecycle wrote for the fixture's session.
fn messages(fixture: &Fixture) -> usize {
  let events = fixture
    .features
    .store
    .load_all_facts_view_sync(&fixture.session)
    .expect("the session events read");
  events
    .iter()
    .filter(|event| {
      event["type"] == event_types::AGENT_MESSAGE && event[event_types::FROM_SESSION_NAME] == SENDER
    })
    .count()
}

fn finished_ok(
  _record: SudoRecord,
  _password: ZeroizingBytes,
) -> BoxFuture<'static, anyhow::Result<Outcome>> {
  async { Ok(Outcome { exit_code: Some(0), output_summary: "swap: none\n".to_string() }) }.boxed()
}

/// The ids of the requests that `recorded` ran, over every test of this process.
static RECORDED_RUNS: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn recorded(
  record: SudoRecord,
  _password: ZeroizingBytes,
) -> BoxFuture<'static, anyhow::Result<Outcome>> {
  RECORDED_RUNS.lock().expect("the run log mutex is not poisoned").push(record.id);
  async { Ok(Outcome { exit_code: Some(0), output_summary: "recorded\n".to_string() }) }.boxed()
}

fn recorded_runs(id: &str) -> usize {
  let runs = RECORDED_RUNS.lock().expect("the run log mutex is not poisoned");
  runs.iter().filter(|run| *run == id).count()
}

/// The fingerprint that the page shows for one request: the list route's.
async fn shown_fingerprint(router: &Router, id: &str) -> String {
  let response = router
    .clone()
    .oneshot(api_request(Method::GET, REQUESTS_PATH, json!({}), None))
    .await
    .expect("list route answers");
  let (status, value) = response_value(response).await;
  assert_eq!(status, StatusCode::OK);
  let requests = value["requests"].as_array().expect("the requests are a list");
  let request = requests.iter().find(|request| request["id"] == id).expect("the request is listed");
  request["sha256"].as_str().expect("the request has a fingerprint").to_string()
}

/// The status of an approval that the page sends with the fingerprint it showed.
async fn approve_shown(router: &Router, id: &str, shown: &str) -> StatusCode {
  let approval = api_request(
    Method::POST,
    &format!("{REQUESTS_PATH}/{id}/approve"),
    json!({"password": "pw", "expected_sha256": shown}),
    None,
  );
  router.clone().oneshot(approval).await.expect("approve route answers").status()
}

/// Rewrites one field of a stored request, as any process of the server's user can, and leaves the rest as it was.
fn rewrite_stored(fixture: &Fixture, id: &str, field: &str, value: Value) {
  let path = fixture.home.path().join(store::DIR_NAME).join(format!("{id}.json"));
  let mut stored: Value =
    serde_json::from_slice(&std::fs::read(&path).expect("the record file reads"))
      .expect("the record file is JSON");
  stored[field] = value;
  std::fs::write(&path, stored.to_string()).expect("the record file writes");
}

fn wrong_password(
  _record: SudoRecord,
  password: ZeroizingBytes,
) -> BoxFuture<'static, anyhow::Result<Outcome>> {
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
    let record =
      store::read(fixture.home.path(), id).expect("the record reads").expect("the record exists");
    if record.status != Status::Running && messages(fixture) == 1 {
      return record;
    }
    tokio::time::sleep(Duration::from_millis(10)).await;
  }
  panic!("the request {id} did not finish and notify its session");
}

/// One approval of the fixture's request. A refusal comes back as its status code.
async fn approve_with(
  fixture: &Fixture,
  id: &str,
  password: &str,
  run: RunFn,
) -> Result<SudoRecord, StatusCode> {
  let expected = fingerprint(HOST, COMMAND, SUDO_DEFAULT_TIMEOUT_SEC);
  let answer = start_execution(
    &fixture.features,
    &fixture.tasks.dispatch,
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
  let record = pending(&fixture);
  let started = approve_with(&fixture, &record.id, "pw-secret", finished_ok)
    .await
    .expect("the approval is accepted");
  assert_eq!(started.status, Status::Running, "the 202 answer carries the running record");
  let done = settled(&fixture, &record.id).await;
  assert_eq!(done.status, Status::Done);
  assert_eq!(done.exit_code, Some(0));
  assert_eq!(done.output_summary.as_deref(), Some("swap: none\n"));
  assert_eq!(messages(&fixture), 1, "one session message for the finished request");
  let on_disk =
    std::fs::read(fixture.home.path().join(store::DIR_NAME).join(format!("{}.json", record.id)))
      .expect("the file reads");
  assert!(
    !String::from_utf8_lossy(&on_disk).contains("pw-secret"),
    "the password is never persisted"
  );
}

fn test_routes(fixture: &Fixture, run: RunFn) -> Router {
  routes_with_runner(&fixture.features, &fixture.tasks.dispatch, run, needs_password)
}

fn needs_password(_: &str) -> BoxFuture<'_, anyhow::Result<Option<i32>>> {
  async { Ok(Some(1)) }.boxed()
}

#[tokio::test]
async fn a_required_password_or_failed_probe_keeps_the_request_pending_until_input() {
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let probes: [ProbeFn; 3] = [
    needs_password,
    |_| async { anyhow::bail!("offline") }.boxed(),
    |_| std::future::pending().boxed(),
  ];
  for probe in probes {
    let fixture = fixture().await;
    let _home_env = use_home(fixture.home.path());
    let router = routes_with_runner(&fixture.features, &fixture.tasks.dispatch, recorded, probe);
    let create = api_request(Method::POST, REQUESTS_PATH, create_payload(&fixture.session), None);
    tokio::time::pause();
    let (status, value) = response_value(router.clone().oneshot(create).await.unwrap()).await;
    tokio::time::resume();
    assert_eq!(status, StatusCode::CREATED);
    let id = value["id"].as_str().unwrap();
    let path = format!("{REQUESTS_PATH}/{id}/approve");
    for (password, expected) in [("", StatusCode::BAD_REQUEST), ("pw", StatusCode::ACCEPTED)] {
      assert_eq!(status_of(&fixture, id), Status::Pending);
      let body = json!({"password": password, "expected_sha256": value["sha256"]});
      let request = api_request(Method::POST, &path, body, None);
      assert_eq!(router.clone().oneshot(request).await.unwrap().status(), expected);
    }
    assert_eq!(settled(&fixture, id).await.status, Status::Done);
    assert_eq!(recorded_runs(id), 1);
  }
}

#[tokio::test]
async fn the_http_routes_enforce_run_token_scope_and_create_contract() {
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let fixture = fixture().await;
  let _home_env = use_home(fixture.home.path());
  let token = launched_token(&fixture).await;
  let router = routes_with_runner(&fixture.features, &fixture.tasks.dispatch, recorded, |host| {
    assert_eq!(host, HOST);
    async { Ok(Some(0)) }.boxed()
  });

  let created = router
    .clone()
    .oneshot(api_request(
      Method::POST,
      REQUESTS_PATH,
      create_payload(&fixture.session),
      Some(&token),
    ))
    .await
    .expect("create route answers");
  let (status, value) = response_value(created).await;
  assert_eq!(status, StatusCode::CREATED);
  assert_eq!(value["sha256"], fingerprint(HOST, COMMAND, SUDO_DEFAULT_TIMEOUT_SEC));
  assert_eq!(value["timeout_sec"], SUDO_DEFAULT_TIMEOUT_SEC);
  assert_eq!(value["status"], "pending");
  let id = value["id"].as_str().expect("the response has an id");
  assert_eq!(value["url"], sudo_request_link(id));
  assert!(value.get("expires_at").is_none(), "the create answer names no expiry");
  let stored_text =
    std::fs::read_to_string(fixture.home.path().join(store::DIR_NAME).join(format!("{id}.json")))
      .expect("the record file reads");
  assert!(!stored_text.contains("expires_at"), "a new record is stored without expires_at");
  let stored =
    store::read(fixture.home.path(), id).expect("the record reads").expect("the request exists");
  assert!(stored.expires_at.is_none());
  assert!(stored.passwordless);
  let mut legacy = serde_json::to_value(&stored).unwrap();
  legacy.as_object_mut().unwrap().remove("passwordless");
  assert!(!serde_json::from_value::<SudoRecord>(legacy).unwrap().passwordless);

  // The run's token, and the access key from a process of the session: neither one acts for another session or decides.
  let approval = json!({"password": "", "expected_sha256": value["sha256"]});
  for (method, path, payload) in [
    (Method::POST, REQUESTS_PATH.to_string(), create_payload("another-session")),
    (Method::GET, format!("{REQUESTS_PATH}?session_id=another-session"), json!({})),
    (Method::POST, format!("{REQUESTS_PATH}/{id}/approve"), approval),
    (Method::POST, format!("{REQUESTS_PATH}/{id}/reject"), json!({"reason": "not allowed"})),
  ] {
    let by_run = api_request(method.clone(), &path, payload.clone(), Some(&token));
    let mut by_session = api_request(method, &path, payload, None);
    let session = fixture.session.parse().expect("a session id is a header value");
    by_session.headers_mut().insert(CALLER_SESSION_HEADER, session);
    for request in [by_run, by_session] {
      let answer = router.clone().oneshot(request).await.expect("the route answers");
      assert_eq!(answer.status(), StatusCode::FORBIDDEN, "{path}");
    }
  }
  assert_eq!(status_of(&fixture, id), Status::Pending);

  for password in ["\n", "\r", "\0", ""] {
    let body = json!({"password": password, "expected_sha256": value["sha256"]});
    let request = api_request(Method::POST, &format!("{REQUESTS_PATH}/{id}/approve"), body, None);
    let response = router.clone().oneshot(request).await.unwrap();
    let expected = if password.is_empty() { StatusCode::ACCEPTED } else { StatusCode::BAD_REQUEST };
    assert_eq!(response.status(), expected);
  }
  assert_eq!(settled(&fixture, id).await.status, Status::Done);
  assert_eq!(recorded_runs(id), 1);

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
  let response = test_routes(&fixture, recorded)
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
  let router = test_routes(&fixture, recorded);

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
  let stored =
    store::read(fixture.home.path(), id).expect("the record reads").expect("the record exists");
  assert_eq!(stored.timeout_sec, SUDO_MAX_TIMEOUT_SEC);
  assert_eq!(stored.change_ticket.as_deref(), Some("CHG-2026-1184"));
}

#[tokio::test]
async fn a_pending_request_older_than_a_day_stays_pending_in_the_listing() {
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let fixture = fixture().await;
  let _home_env = use_home(fixture.home.path());
  let wakes = install_wake_recorder(&fixture.tasks);
  let old = pending_at(&fixture, 25, None);
  let legacy =
    pending_at(&fixture, 2, Some(rfc3339(timestamps::utc_now() - time::Duration::hours(1))));

  let response = test_routes(&fixture, recorded)
    .oneshot(api_request(Method::GET, REQUESTS_PATH, json!({}), None))
    .await
    .expect("list route answers");
  let (status, value) = response_value(response).await;
  assert_eq!(status, StatusCode::OK);
  let listed: Vec<&str> = value["requests"]
    .as_array()
    .expect("the requests are a list")
    .iter()
    .map(|request| request["status"].as_str().expect("a status"))
    .collect();
  assert_eq!(listed, ["pending", "pending"]);
  assert_eq!(status_of(&fixture, &old.id), Status::Pending);
  assert_eq!(status_of(&fixture, &legacy.id), Status::Pending);
  assert!(is_pending(&old.id).expect("the pending check reads"));
  assert!(is_pending(&legacy.id).expect("the pending check reads"));
  assert!(wakes.launches().is_empty(), "a listing wakes no session");
}

#[tokio::test]
async fn an_old_pending_request_still_approves_and_wakes_its_session_once() {
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let fixture = fixture().await;
  let _home_env = use_home(fixture.home.path());
  let wakes = install_wake_recorder(&fixture.tasks);
  let old =
    pending_at(&fixture, 25, Some(rfc3339(timestamps::utc_now() - time::Duration::hours(1))));

  let response = test_routes(&fixture, finished_ok)
    .oneshot(api_request(
      Method::POST,
      &format!("{REQUESTS_PATH}/{}/approve", old.id),
      json!({"password": "pw", "expected_sha256": old.sha256}),
      None,
    ))
    .await
    .expect("approve route answers");
  let (status, value) = response_value(response).await;
  assert_eq!(status, StatusCode::ACCEPTED);
  assert_eq!(value["status"], "running");
  let done = settled(&fixture, &old.id).await;
  assert_eq!(done.status, Status::Done);
  assert_eq!(
    wakes.launches(),
    [Launch {
      session_id: fixture.session.clone(),
      input_types: vec![event_types::AGENT_MESSAGE.to_string()]
    }]
  );
}

#[tokio::test]
async fn an_old_pending_request_still_rejects_and_wakes_its_session_once() {
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let fixture = fixture().await;
  let _home_env = use_home(fixture.home.path());
  let wakes = install_wake_recorder(&fixture.tasks);
  let old =
    pending_at(&fixture, 25, Some(rfc3339(timestamps::utc_now() - time::Duration::hours(1))));

  let response = test_routes(&fixture, recorded)
    .oneshot(api_request(
      Method::POST,
      &format!("{REQUESTS_PATH}/{}/reject", old.id),
      json!({"reason": "not today"}),
      None,
    ))
    .await
    .expect("reject route answers");
  let (status, value) = response_value(response).await;
  assert_eq!(status, StatusCode::OK);
  assert_eq!(value["status"], "rejected");
  assert_eq!(status_of(&fixture, &old.id), Status::Rejected);
  assert_eq!(messages(&fixture), 1);
  assert_eq!(wakes.launches().len(), 1, "the session is woken once");
}

#[tokio::test]
async fn a_legacy_expired_record_stays_in_history_and_is_not_pending() {
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let fixture = fixture().await;
  let _home_env = use_home(fixture.home.path());
  let now = timestamps::utc_now();
  let mut legacy = pending_at(&fixture, 2, Some(rfc3339(now - time::Duration::hours(1))));
  legacy.status = Status::Expired;
  legacy.finished_at = Some(rfc3339(now - time::Duration::hours(1)));
  store::write(fixture.home.path(), &legacy).expect("the legacy record writes");

  let response = test_routes(&fixture, recorded)
    .oneshot(api_request(Method::GET, REQUESTS_PATH, json!({}), None))
    .await
    .expect("list route answers");
  let (status, value) = response_value(response).await;
  assert_eq!(status, StatusCode::OK);
  assert_eq!(value["requests"][0]["id"], legacy.id.as_str());
  assert_eq!(value["requests"][0]["status"], "expired");
  assert!(!is_pending(&legacy.id).expect("the pending check reads"));
  let refusal = approve_with(&fixture, &legacy.id, "pw", finished_ok)
    .await
    .expect_err("an expired record takes no decision");
  assert_eq!(refusal, StatusCode::CONFLICT);
  assert_eq!(messages(&fixture), 0, "a legacy expired record wakes no session");
}

#[tokio::test]
async fn a_dropped_http_response_does_not_cancel_the_running_executor() {
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let fixture = fixture().await;
  let _home_env = use_home(fixture.home.path());
  let record = pending(&fixture);
  let response = test_routes(&fixture, held_verbatim_success)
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
    .find(|event| {
      event["type"] == event_types::AGENT_MESSAGE && event[event_types::FROM_SESSION_NAME] == SENDER
    })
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
  let record = pending(&fixture);
  let router = test_routes(&fixture, held_verbatim_success);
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
  let (accepted, conflict) =
    if first.status() == StatusCode::ACCEPTED { (first, second) } else { (second, first) };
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
  let record = pending(&fixture);
  approve_with(&fixture, &record.id, "wrong", wrong_password)
    .await
    .expect("the approval is accepted");
  let failed = settled(&fixture, &record.id).await;
  assert_eq!(failed.status, Status::Failed, "strict single attempt: no return to pending");
  assert_eq!(failed.exit_code, Some(1));
  assert_eq!(messages(&fixture), 1);
}

#[tokio::test]
async fn a_second_approval_is_refused_with_conflict_and_the_command_runs_once() {
  let fixture = fixture().await;
  let record = pending(&fixture);
  approve_with(&fixture, &record.id, "pw", finished_ok).await.expect("the first approval runs");
  let second =
    approve_with(&fixture, &record.id, "pw", finished_ok).await.expect_err("the second is refused");
  assert_eq!(second, StatusCode::CONFLICT);
  settled(&fixture, &record.id).await;
}

#[tokio::test]
async fn concurrent_approvals_let_exactly_one_execute() {
  let fixture = fixture().await;
  let record = pending(&fixture);
  let (first, second) = tokio::join!(
    approve_with(&fixture, &record.id, "pw", finished_ok),
    approve_with(&fixture, &record.id, "pw", finished_ok),
  );
  assert_eq!([first.is_ok(), second.is_ok()].iter().filter(|accepted| **accepted).count(), 1);
  settled(&fixture, &record.id).await;
  assert_eq!(messages(&fixture), 1);
}

#[tokio::test]
async fn a_request_that_changed_after_the_page_showed_it_stays_pending_and_runs_nothing() {
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let fixture = fixture().await;
  let _home_env = use_home(fixture.home.path());
  let router = test_routes(&fixture, recorded);
  for (field, value) in [
    ("command", json!("swapoff --all")),
    ("host", json!("host-b")),
    ("timeout_sec", json!(SUDO_MAX_TIMEOUT_SEC)),
  ] {
    let id = pending(&fixture).id;
    let shown = shown_fingerprint(&router, &id).await;
    rewrite_stored(&fixture, &id, field, value);
    assert_eq!(approve_shown(&router, &id, &shown).await, StatusCode::CONFLICT, "{field}");
    assert_eq!(status_of(&fixture, &id), Status::Pending, "{field}");
    assert_eq!(recorded_runs(&id), 0, "{field}");
    assert_ne!(shown_fingerprint(&router, &id).await, shown, "the page redraws a changed {field}");
  }

  // A request stored before the time limit was part of the fingerprint. A page still open from then sends the stored
  // value, and the list shows the request with its new one.
  let id = pending(&fixture).id;
  let stored_before = sha256_hex(&format!("{HOST}\n{COMMAND}"));
  rewrite_stored(&fixture, &id, "sha256", json!(stored_before));
  assert_eq!(approve_shown(&router, &id, &stored_before).await, StatusCode::CONFLICT);
  assert_eq!((status_of(&fixture, &id), recorded_runs(&id)), (Status::Pending, 0));
  let shown = shown_fingerprint(&router, &id).await;
  assert_eq!(approve_shown(&router, &id, &shown).await, StatusCode::ACCEPTED);
  assert_eq!(settled(&fixture, &id).await.status, Status::Done);
  assert_eq!(recorded_runs(&id), 1);
}

#[tokio::test]
async fn a_running_record_left_by_a_restart_is_interrupted_and_announced_once() {
  let fixture = fixture().await;
  let wakes = install_wake_recorder(&fixture.tasks);
  let mut record = pending(&fixture);
  record.status = Status::Running;
  store::write(fixture.home.path(), &record).expect("the running record writes");
  recover_interrupted_in(&fixture.features, &fixture.tasks.dispatch, fixture.home.path())
    .await
    .expect("the recovery runs");
  recover_interrupted_in(&fixture.features, &fixture.tasks.dispatch, fixture.home.path())
    .await
    .expect("a second recovery runs");
  assert_eq!(status_of(&fixture, &record.id), Status::Interrupted);
  assert_eq!(messages(&fixture), 1);
  assert_eq!(
    wakes.launches(),
    [Launch {
      session_id: fixture.session.clone(),
      input_types: vec![event_types::AGENT_MESSAGE.to_string()]
    }]
  );
}

#[tokio::test]
async fn a_rejection_ends_the_request_and_a_second_decision_is_refused() {
  let fixture = fixture().await;
  let record = pending(&fixture);
  let rejected = match reject_locked(
    &fixture.features,
    &fixture.tasks.dispatch,
    fixture.home.path(),
    &record.id,
    Some("not tonight"),
  )
  .await
  .expect("the rejection runs")
  {
    Ok(record) => record,
    Err(response) => panic!("the first rejection was refused with {}", response.status()),
  };
  assert_eq!(rejected.status, Status::Rejected);
  let again = reject_locked(
    &fixture.features,
    &fixture.tasks.dispatch,
    fixture.home.path(),
    &record.id,
    None,
  )
  .await
  .expect("the second rejection runs")
  .expect_err("a rejected request takes no second decision");
  assert_eq!(again.status(), StatusCode::CONFLICT);
  assert_eq!(messages(&fixture), 1);
}

#[tokio::test]
async fn the_listing_hides_old_requests_and_only_startup_prunes_them() {
  let fixture = fixture().await;
  let home = &fixture.home;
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
  assert!(store::read(home.path(), &expired_file.id).expect("reads").is_some());
  recover_interrupted_in(&fixture.features, &fixture.tasks.dispatch, home.path())
    .await
    .expect("startup scans the history");
  assert!(store::read(home.path(), &stale.id).expect("reads").is_some());
  assert!(
    store::read(home.path(), &expired_file.id).expect("reads").is_none(),
    "a week-old file is deleted"
  );
}

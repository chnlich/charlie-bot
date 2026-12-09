//! Slack test fixtures backed by the store, and a local Slack Web API and Socket Mode fake.

use std::collections::BTreeMap;
use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::ws::Message as AxumMessage;
use axum::extract::{Query, State, WebSocketUpgrade};
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, serve};
use charliebot_core::config::BackendOption;
use charliebot_core::credentials::load_credentials;
use charliebot_core::hot_reload::HotReload;
use charliebot_registry::colleague_gate::WakeGate;
use charliebot_registry::store_hooks::store_hooks;
use charliebot_registry::{FeatureContext, Registry, RegistryError, StartupState};
use charliebot_store::listener_files::{self, ListenerFile};
use charliebot_store::metadata::{SessionMetadata, TaskProfile};
use charliebot_store::{CreateTask, Store, TaskCaller};
use charliebot_tasks::completion::TaskCompletion;
use charliebot_tasks::dispatch::{DispatchExecutor, Dispatcher};
use charliebot_triggers::triggers::TriggerManager;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::Notify;

use crate::platforms::slack::slack_client::SlackClient;

/// A wake gate that reads Slack through the given fake client, so the production wake check runs against the fake. Its
/// check applies the same follow-label test as the production gate.
pub(crate) struct FixedClientWakeGate(pub(crate) Arc<SlackClient>);

impl WakeGate for FixedClientWakeGate {
  fn admits_wake<'a>(
    &'a self,
    features: &'a FeatureContext,
    session_id: &'a str,
    label: &'a str,
  ) -> BoxFuture<'a, bool> {
    Box::pin(async move {
      !label.starts_with(crate::platforms::slack::thread_contract::SLACK.follow_trigger_prefix)
        || crate::platforms::slack::colleague::admit_follow_wake_with(features, &self.0, session_id).await
    })
  }
}

/// The pending inputs that every manager wake hands to an agent executor.
#[derive(Default)]
pub(crate) struct RecordingExecutor {
  pub launches: Mutex<Vec<(String, Vec<Value>)>>,
}

impl DispatchExecutor for RecordingExecutor {
  fn launch<'a>(
    &'a self,
    session_id: &'a str,
    pending_inputs: &'a [charliebot_store::ChatEvent],
    _launch_run_id: Option<&'a str>,
  ) -> BoxFuture<'a, charliebot_store::StoreResult<Option<String>>> {
    Box::pin(async move {
      self
        .launches
        .lock()
        .expect("the test launch log is never poisoned")
        .push((session_id.to_string(), pending_inputs.iter().map(|event| event.to_value()).collect()));
      Ok(None)
    })
  }
}

/// A store, dispatcher, trigger manager and config over a temporary synthetic home.
pub(crate) struct Home {
  _dir: TempDir,
  pub features: Arc<FeatureContext>,
  pub executor: Arc<RecordingExecutor>,
  owner_dms: Arc<Mutex<Vec<String>>>,
}

pub(crate) struct RecordedOwnerDms(Arc<Mutex<Vec<String>>>);

/// A Slack ts at the current time plus `offset` in its six fraction digits. The backfill window reads a thread's newest
/// message as its time, so a backfill test whose thread must be taken names its replies with this.
pub(crate) fn recent_ts(offset: u32) -> String {
  let secs =
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).expect("the clock is after 1970").as_secs();
  format!("{secs}.{offset:06}")
}

pub(crate) fn record_owner_dm<'a>(
  features: &'a FeatureContext,
  text: &'a str,
) -> BoxFuture<'a, anyhow::Result<String>> {
  Box::pin(async move {
    features
      .startup
      .require::<RecordedOwnerDms>()?
      .0
      .lock()
      .expect("the owner DM recorder is never poisoned")
      .push(text.to_string());
    Ok("synthetic-owner-dm-ts".to_string())
  })
}

/// The Slack package's registration with the owner DM recorder, so a test reads the DMs the gate sends.
pub(crate) fn register_for_test(registry: &mut Registry) -> Result<(), RegistryError> {
  crate::platforms::slack::entry::register_with_owner_dm(registry, record_owner_dm)
}

impl Home {
  pub(crate) fn new() -> Self {
    let dir = tempfile::tempdir().expect("the synthetic home exists");
    std::fs::write(
      dir.path().join("config.yaml"),
      "server:\n  public_url: https://charlie.synthetic.test\nslack:\n  allowed_user_ids:\n    - U_ALLOWED\n  colleague_user_ids:\n    - U_COLLEAGUE\n",
    )
    .expect("the synthetic config writes");
    std::fs::write(
      dir.path().join("credentials.yaml"),
      "slack:\n  bot_token: synthetic-bot\n  app_token: synthetic-app\n",
    )
    .expect("the synthetic credentials write");
    // A running home has its sessions directory from server start; the thread backfill reads it on every connect.
    std::fs::create_dir_all(dir.path().join("sessions")).expect("the synthetic sessions directory exists");

    let mut registry = charliebot_registry::Registry::new();
    registry.register_package("runtime.tasks", charliebot_tasks::register).expect("the task slots register");
    registry.register_package("features.chat_threads", crate::register).expect("the thread archive config registers");
    registry.register_package("features.slack", register_for_test).expect("the Slack package registers");
    let registry = Arc::new(registry);
    let mut loaded = registry.load_config(dir.path()).expect("the synthetic Slack config loads");
    loaded.backends.options.push(BackendOption {
      id: "synthetic-slack".to_string(),
      label: "Synthetic Slack".to_string(),
      model: "synthetic-model".to_string(),
      prompt_overlay: None,
      billing: None,
      backend_type: "synthetic".to_string(),
      type_fields: Default::default(),
      visible: true,
    });
    loaded.backends.calls = [(
      charliebot_core::config::CallClass::NewSession,
      charliebot_core::config::CallTarget::Backend("synthetic-slack".to_string()),
    )]
    .into_iter()
    .collect();
    let config_reload = loaded.clone();
    let config = Arc::new(HotReload::new(
      loaded.config_file(),
      "slack_test_config_reload_failed",
      Box::new(move || Ok(config_reload.clone())),
    ));
    let store = Arc::new(
      Store::new(loaded, registry.metadata_slots(), store_hooks(Arc::clone(&registry))).expect("the store opens"),
    );
    let credential_home = dir.path().to_path_buf();
    let credentials = Arc::new(HotReload::new(
      dir.path().join("credentials.yaml"),
      "slack_test_credentials_reload_failed",
      Box::new(move || load_credentials(&credential_home)),
    ));
    let owner_dms = Arc::new(Mutex::new(Vec::new()));
    let startup = Arc::new(StartupState::default());
    startup.insert(RecordedOwnerDms(Arc::clone(&owner_dms))).expect("the owner DM recorder inserts once");
    let features = Arc::new(FeatureContext { config, credentials, store, registry, startup });

    let executor = Arc::new(RecordingExecutor::default());
    features.startup.insert(TaskCompletion::new(Arc::clone(&features))).expect("task completion inserts once");
    let completion = features.startup.require::<TaskCompletion>().expect("task completion is present");
    let sequence: Arc<dyn charliebot_registry::sequence::SequenceCompletion> = completion.clone();
    let run: Arc<dyn charliebot_tasks::dispatch::RunFinishedCompletion> = completion;
    let dispatcher = Dispatcher::new(Arc::clone(&features.store), Arc::clone(&features), sequence, run);
    let dyn_executor: Arc<dyn DispatchExecutor> = executor.clone();
    dispatcher.set_executor(Some(dyn_executor));
    features.startup.insert(dispatcher).expect("dispatcher inserts once");
    features
      .startup
      .insert(Arc::new(TriggerManager::new(Arc::clone(&features))))
      .expect("trigger manager inserts once");

    Self { _dir: dir, features, executor, owner_dms }
  }

  pub(crate) async fn thread_session(&self, session_id: &str, thread_ts: &str) -> SessionMetadata {
    let request = CreateTask {
      request_id: format!("slack-thread-{session_id}"),
      task_parent_id: None,
      profile: TaskProfile::Manager,
      task: None,
      name: Some(format!("Slack session {session_id}")),
      backend: None,
      group: None,
      session_id: Some(session_id.to_string()),
    };
    let slots = Map::from_iter([(
      "slack_origin".to_string(),
      json!({"team_id": "T_TEST", "channel_id": "C_TEST", "thread_ts": thread_ts}),
    )]);
    let meta =
      self.features.store.create_task(request, TaskCaller::System, slots).await.expect("the thread session creates");
    // The summon that starts a thread session listens to its thread, as the summon path does.
    self.listen_thread(session_id, thread_ts, None).await;
    meta
  }

  /// The listener file of the Slack thread `thread_ts` (channel `C_TEST` of `T_TEST`) for the session, read up to `point`.
  pub(crate) async fn listen_thread(&self, session_id: &str, thread_ts: &str, point: Option<&str>) {
    let home = crate::listener::arrival::home_of(&self.features).expect("the home resolves");
    let file = ListenerFile {
      session_id: session_id.to_string(),
      label: format!("Slack thread {thread_ts}"),
      read_points: point.map(|point| BTreeMap::from([(thread_ts.to_string(), point.to_string())])).unwrap_or_default(),
    };
    let guard = self.features.store.control_lock().await;
    listener_files::write_listener(&home, "slack", &format!("T_TEST-C_TEST-{thread_ts}"), &file, &guard)
      .expect("the listener file writes");
  }

  /// The read point of the Slack thread `thread_ts` as its listener file holds it.
  pub(crate) fn read_point(&self, thread_ts: &str) -> Option<String> {
    let home = crate::listener::arrival::home_of(&self.features).expect("the home resolves");
    listener_files::read_listener(&home, "slack", &format!("T_TEST-C_TEST-{thread_ts}"))
      .expect("the listener file reads")
      .and_then(|file| file.read_points.get(thread_ts).cloned())
  }

  pub(crate) fn launches(&self) -> Vec<(String, Vec<Value>)> {
    self.executor.launches.lock().expect("the test launch log is never poisoned").clone()
  }

  pub(crate) fn owner_dms(&self) -> Vec<String> {
    self.owner_dms.lock().expect("the owner DM recorder is never poisoned").clone()
  }
}

#[derive(Clone, Copy)]
pub(crate) enum SocketPlan {
  Disconnect,
  Drop,
  /// Sends one Socket Mode frame after hello, then holds the connection.
  Deliver(&'static str),
  Hold,
}

#[derive(Default)]
pub(crate) struct FakeState {
  calls: Mutex<Vec<(String, String, Value)>>,
  thread_messages: Mutex<Vec<Value>>,
  channel_history: Mutex<Vec<Value>>,
  user_names: Mutex<BTreeMap<String, String>>,
  member_pages: Mutex<Vec<Vec<String>>>,
  members_error: Mutex<Option<Value>>,
  replies_error: Mutex<Option<Value>>,
  replies_error_on_call: AtomicUsize,
  replies_http_status: AtomicUsize,
  replies_calls: AtomicUsize,
  posts: Mutex<Vec<Value>>,
  plans: Mutex<VecDeque<SocketPlan>>,
  open_failures: AtomicUsize,
  open_calls: AtomicUsize,
  no_reaction: AtomicBool,
  accepted_post_failure_once: AtomicBool,
  fail_post_keys: Mutex<HashSet<String>>,
  socket_connections: AtomicUsize,
  socket_times: Mutex<Vec<Instant>>,
  connected: Notify,
  socket_url: Mutex<Option<String>>,
}

/// A local Slack HTTP and Socket Mode fake for SlackClient and reconnect-loop tests.
pub(crate) struct FakeApi {
  pub client: Arc<SlackClient>,
  pub state: Arc<FakeState>,
  /// The fake's Web API base URL, which a test home inserts as the features' `ApiEndpoint`.
  pub endpoint: String,
  task: tokio::task::JoinHandle<()>,
}

impl FakeApi {
  pub(crate) async fn start(plans: &[SocketPlan]) -> Self {
    let state = Arc::new(FakeState::default());
    state.plans.lock().expect("the test socket plan is never poisoned").extend(plans.iter().copied());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("the local Slack fake binds");
    let address = listener.local_addr().expect("the local Slack fake has an address");
    let api_base = format!("http://{address}/api/");
    let socket_url = format!("ws://{address}/socket");
    let app = Router::new()
      .route("/api/apps.connections.open", post(open_connection))
      .route("/api/auth.test", post(auth_test))
      .route("/api/chat.postMessage", post(post_message))
      .route("/api/reactions.add", post(reaction))
      .route("/api/reactions.remove", post(reaction))
      .route("/api/conversations.replies", get(thread_replies))
      .route("/api/conversations.history", get(channel_history))
      .route("/api/conversations.members", get(channel_members))
      .route("/api/conversations.info", get(channel_info))
      .route("/api/users.info", get(user_info))
      .route("/socket", get(socket))
      .with_state(Arc::clone(&state));
    let task = tokio::spawn(async move {
      serve(listener, app).await.expect("the local Slack fake serves");
    });
    let http = charliebot_compat::http_client::client(&charliebot_compat::http_client::Settings {
      https_proxy: None,
      no_proxy: Some("127.0.0.1,localhost".to_string()),
      cert_file: None,
    })
    .expect("the local Slack test HTTP client builds");
    let client = Arc::new(SlackClient::with_client(
      http,
      "synthetic-bot".to_string(),
      "synthetic-app".to_string(),
      api_base.clone(),
    ));
    state.socket_url.lock().expect("socket url slot is never poisoned").replace(socket_url);
    Self { client, state, endpoint: api_base, task }
  }

  pub(crate) fn set_open_failures(&self, failures: usize) {
    self.state.open_failures.store(failures, Ordering::SeqCst);
  }

  pub(crate) fn set_no_reaction(&self) {
    self.state.no_reaction.store(true, Ordering::SeqCst);
  }

  pub(crate) fn set_accepted_post_failure_once(&self) {
    self.state.accepted_post_failure_once.store(true, Ordering::SeqCst);
  }

  pub(crate) fn set_thread_messages(&self, messages: Vec<Value>) {
    *self.state.thread_messages.lock().expect("the fake thread is never poisoned") = messages;
  }

  /// The display name `users.info` answers for `user`; a user with none is answered `user_not_found`.
  pub(crate) fn set_user_display_name(&self, user: &str, name: &str) {
    self
      .state
      .user_names
      .lock()
      .expect("the fake user names are never poisoned")
      .insert(user.to_string(), name.to_string());
  }

  /// The channel's top-level history (`conversations.history`), as the Web API lists it, newest first.
  pub(crate) fn set_channel_history(&self, messages: Vec<Value>) {
    *self.state.channel_history.lock().expect("the fake channel history is never poisoned") = messages;
  }

  /// The channel's member pages, read in cursor order. Page `n` answers the cursor `page-n`.
  pub(crate) fn set_member_pages(&self, pages: &[&[&str]]) {
    *self.state.member_pages.lock().expect("the fake member pages are never poisoned") =
      pages.iter().map(|page| page.iter().map(|id| id.to_string()).collect()).collect();
  }

  pub(crate) fn set_members_error(&self, error: Value) {
    *self.state.members_error.lock().expect("the member error slot is never poisoned") = Some(error);
  }

  pub(crate) fn set_replies_unreadable(&self) {
    self.set_replies_error(json!({"ok": false, "error": "channel_not_found"}));
  }

  pub(crate) fn set_replies_error(&self, error: Value) {
    *self.state.replies_error.lock().expect("the replies error slot is never poisoned") = Some(error);
    self.state.replies_error_on_call.store(0, Ordering::SeqCst);
  }

  pub(crate) fn set_replies_error_on_call(&self, call: usize, error: Value) {
    *self.state.replies_error.lock().expect("the replies error slot is never poisoned") = Some(error);
    self.state.replies_error_on_call.store(call, Ordering::SeqCst);
  }

  pub(crate) fn calls(&self) -> Vec<(String, String, Value)> {
    self.state.calls.lock().expect("the fake call log is never poisoned").clone()
  }

  pub(crate) fn posts(&self) -> Vec<Value> {
    self.state.posts.lock().expect("the fake post log is never poisoned").clone()
  }

  pub(crate) async fn wait_for_sockets(&self, count: usize) {
    tokio::time::timeout(Duration::from_secs(5), async {
      while self.state.socket_connections.load(Ordering::SeqCst) < count {
        self.state.connected.notified().await;
      }
    })
    .await
    .expect("the expected Socket Mode connection arrives");
  }

  pub(crate) fn open_calls(&self) -> usize {
    self.state.open_calls.load(Ordering::SeqCst)
  }

  pub(crate) fn socket_times(&self) -> Vec<Instant> {
    self.state.socket_times.lock().expect("the socket clock log is never poisoned").clone()
  }
}

impl Drop for FakeApi {
  fn drop(&mut self) {
    self.task.abort();
  }
}

impl FakeState {
  fn record(&self, method: &str, path: &str, body: Value) {
    self.calls.lock().expect("the fake call log is never poisoned").push((method.to_string(), path.to_string(), body));
  }
}

async fn open_connection(State(state): State<Arc<FakeState>>) -> Response {
  state.open_calls.fetch_add(1, Ordering::SeqCst);
  let failures = state.open_failures.load(Ordering::SeqCst);
  if failures > 0 && state.open_calls.load(Ordering::SeqCst) <= failures {
    state.record("POST", "/api/apps.connections.open", Value::Null);
    return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"ok": false, "error": "seeded_failure"}))).into_response();
  }
  state.record("POST", "/api/apps.connections.open", Value::Null);
  let url = state
    .socket_url
    .lock()
    .expect("socket url slot is never poisoned")
    .clone()
    .expect("socket URL is set before requests are served");
  Json(json!({"ok": true, "url": url})).into_response()
}

async fn auth_test(State(state): State<Arc<FakeState>>) -> Json<Value> {
  state.record("POST", "/api/auth.test", Value::Null);
  Json(json!({"ok": true, "team_id": "T_TEST", "user_id": "U_BOT", "bot_id": "B_BOT"}))
}

async fn post_message(State(state): State<Arc<FakeState>>, Json(body): Json<Value>) -> Response {
  state.record("POST", "/api/chat.postMessage", body.clone());
  state.posts.lock().expect("the fake post log is never poisoned").push(body.clone());
  let key = body.pointer("/metadata/event_payload/key").and_then(Value::as_str).unwrap_or_default();
  let ts = format!("1700000000.{:06}", state.posts.lock().expect("the fake post log is never poisoned").len());
  let mut message = json!({
    "ts": ts,
    "user": "U_BOT",
    "bot_id": "B_BOT",
    "text": body["text"],
    "metadata": body["metadata"],
  });
  state.thread_messages.lock().expect("the fake thread is never poisoned").push(message.clone());
  let should_fail = state.fail_post_keys.lock().expect("the keyed post failures are never poisoned").contains(key)
    || state.accepted_post_failure_once.swap(false, Ordering::SeqCst);
  if should_fail {
    return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"ok": false, "error": "synthetic response timeout"})))
      .into_response();
  }
  message["ok"] = json!(true);
  Json(json!({"ok": true, "message": message, "ts": ts})).into_response()
}

async fn reaction(State(state): State<Arc<FakeState>>, request: Request<Body>) -> Response {
  let path = request.uri().path().to_string();
  let bytes = to_bytes(request.into_body(), usize::MAX).await.expect("the reaction request body reads");
  let body: Value = serde_json::from_slice(&bytes).expect("the reaction request is JSON");
  state.record("POST", &path, body);
  if path == "/api/reactions.remove" && state.no_reaction.load(Ordering::SeqCst) {
    Json(json!({"ok": false, "error": "no_reaction"})).into_response()
  } else {
    Json(json!({"ok": true})).into_response()
  }
}

/// The channel's history at or after `oldest`, as the Web API answers it: one page, no cursor.
async fn channel_history(
  State(state): State<Arc<FakeState>>,
  Query(query): Query<std::collections::HashMap<String, String>>,
) -> Json<Value> {
  state.record("GET", "/api/conversations.history", json!(query));
  let oldest: f64 = query.get("oldest").and_then(|oldest| oldest.parse().ok()).unwrap_or(0.0);
  let messages: Vec<Value> = state
    .channel_history
    .lock()
    .expect("the fake channel history is never poisoned")
    .iter()
    .filter(|message| {
      message.get("ts").and_then(Value::as_str).and_then(|ts| ts.parse::<f64>().ok()).is_some_and(|ts| ts >= oldest)
    })
    .cloned()
    .collect();
  Json(json!({"ok": true, "messages": messages, "has_more": false, "response_metadata": {"next_cursor": ""}}))
}

async fn thread_replies(
  State(state): State<Arc<FakeState>>,
  Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
  state.record("GET", "/api/conversations.replies", json!(query));
  let call = state.replies_calls.fetch_add(1, Ordering::SeqCst) + 1;
  let status = state.replies_http_status.load(Ordering::SeqCst);
  if status != 0 {
    return (
      StatusCode::from_u16(status as u16).expect("the synthetic status is valid"),
      "synthetic transport failure",
    )
      .into_response();
  }
  let failure_call = state.replies_error_on_call.load(Ordering::SeqCst);
  let error = state.replies_error.lock().expect("the replies error slot is never poisoned").clone();
  if let Some(error) = error.filter(|_| failure_call == 0 || failure_call == call) {
    return Json(error).into_response();
  }
  let messages = state.thread_messages.lock().expect("the fake thread is never poisoned").clone();
  Json(json!({"ok": true, "messages": messages, "has_more": false})).into_response()
}

async fn channel_members(
  State(state): State<Arc<FakeState>>,
  Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
  state.record("GET", "/api/conversations.members", json!(query));
  if let Some(error) = state.members_error.lock().expect("the member error slot is never poisoned").clone() {
    return Json(error).into_response();
  }
  let pages = state.member_pages.lock().expect("the fake member pages are never poisoned").clone();
  let index = query.get("cursor").and_then(|cursor| cursor.strip_prefix("page-")?.parse::<usize>().ok()).unwrap_or(0);
  let members = pages.get(index).cloned().unwrap_or_default();
  let next_cursor = if index + 1 < pages.len() { format!("page-{}", index + 1) } else { String::new() };
  Json(json!({"ok": true, "members": members, "response_metadata": {"next_cursor": next_cursor}})).into_response()
}

async fn channel_info(
  State(state): State<Arc<FakeState>>,
  Query(query): Query<std::collections::HashMap<String, String>>,
) -> Json<Value> {
  state.record("GET", "/api/conversations.info", json!(query));
  Json(json!({"ok": true, "channel": {"id": query.get("channel"), "name": "synthetic-room"}}))
}

async fn user_info(
  State(state): State<Arc<FakeState>>,
  Query(query): Query<std::collections::HashMap<String, String>>,
) -> Json<Value> {
  state.record("GET", "/api/users.info", json!(query));
  let user = query.get("user").cloned().unwrap_or_default();
  let name = state.user_names.lock().expect("the fake user names are never poisoned").get(&user).cloned();
  match name {
    Some(name) => Json(json!({"ok": true, "user": {"id": user, "profile": {"display_name": name}}})),
    None => Json(json!({"ok": false, "error": "user_not_found"})),
  }
}

async fn socket(State(state): State<Arc<FakeState>>, upgrade: WebSocketUpgrade) -> Response {
  upgrade
    .on_upgrade(move |mut websocket| async move {
      state.socket_connections.fetch_add(1, Ordering::SeqCst);
      state.socket_times.lock().expect("the socket clock log is never poisoned").push(Instant::now());
      state.connected.notify_one();
      websocket
        .send(AxumMessage::Text(r#"{"type":"hello","num_connections":1}"#.into()))
        .await
        .expect("the hello frame sends");
      let plan =
        state.plans.lock().expect("the test socket plan is never poisoned").pop_front().unwrap_or(SocketPlan::Hold);
      match plan {
        SocketPlan::Disconnect => {
          websocket
            .send(AxumMessage::Text(r#"{"type":"disconnect"}"#.into()))
            .await
            .expect("the disconnect frame sends");
          while websocket.recv().await.is_some() {}
        }
        SocketPlan::Drop => drop(websocket),
        SocketPlan::Deliver(frame) => {
          websocket.send(AxumMessage::Text(frame.into())).await.expect("the event frame sends");
          while websocket.recv().await.is_some() {}
        }
        SocketPlan::Hold => while websocket.recv().await.is_some() {},
      }
    })
    .into_response()
}

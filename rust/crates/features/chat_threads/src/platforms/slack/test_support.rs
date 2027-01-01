//! Slack test fixtures backed by the store, and a local Slack Web API and Socket Mode fake.

use std::collections::BTreeMap;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Deref;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::ws::Message as AxumMessage;
use axum::extract::{Form, Path, Query, State, WebSocketUpgrade};
use axum::http::header::AUTHORIZATION;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, serve};
use charliebot_compat::http_client::Settings;
use charliebot_core::event_types;
use charliebot_services::{HookError, Late, RuntimeHooks};
use charliebot_session_api::Handles;
use charliebot_store::TaskCaller;
use charliebot_store::metadata::SessionMetadata;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::channel_harness::{ChannelHome, HomeSpec, record_owner_dm};
use crate::platforms::slack::slack_client::SlackClient;
use crate::platforms::slack::thread_contract::SLACK;

/// A Slack ts at the current time plus `offset` in its six fraction digits. The backfill window reads a thread's newest
/// message as its time, so a backfill test whose thread must be taken names its replies with this.
pub(crate) fn recent_ts(offset: u32) -> String {
  let secs = SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .expect("the clock is after 1970")
    .as_secs();
  format!("{secs}.{offset:06}")
}

/// Waits until `predicate` holds, for the side effects a handled event starts on its own task.
pub(crate) async fn wait_until(mut predicate: impl FnMut() -> bool) {
  tokio::time::timeout(Duration::from_secs(5), async {
    while !predicate() {
      tokio::task::yield_now().await;
    }
  })
  .await
  .expect("the asynchronous side effect arrives");
}

/// The Slack package's registration with the owner DM recorder, so a test reads the DMs the gate sends.
fn register_for_test(
  registry: &mut RuntimeHooks,
  handles: &Late<Handles>,
) -> Result<(), HookError> {
  crate::platforms::slack::entry::register_with_owner_dm(registry, handles, record_owner_dm)
}

const CREDENTIALS: &str = "slack:\n  bot_token: synthetic-bot\n  app_token: synthetic-app\n";

/// The Slack test home: the channel harness with the Slack package registered, and the thread listener helpers.
pub(crate) struct Home(ChannelHome);

impl Deref for Home {
  type Target = ChannelHome;

  fn deref(&self) -> &ChannelHome {
    &self.0
  }
}

impl Home {
  /// A home with the Slack config (one allowed user and one colleague), the Slack credentials, and task dispatch.
  pub(crate) fn new() -> Self {
    Self::build(None, CREDENTIALS)
  }

  /// The same home, with its Slack clients calling the fake's Web API: the production wake gate reads the fake too.
  pub(crate) fn with_api(api: &FakeApi) -> Self {
    Self::build(Some(api.endpoint.clone()), CREDENTIALS)
  }

  /// [`Self::with_api`] with another `credentials.yaml`.
  pub(crate) fn with_credentials(api: &FakeApi, credentials: &str) -> Self {
    Self::build(Some(api.endpoint.clone()), credentials)
  }

  fn build(api_base: Option<String>, credentials: &str) -> Self {
    Self(ChannelHome::new(HomeSpec {
      config: "server:\n  public_url: https://charlie.synthetic.test\nslack:\n  allowed_user_ids:\n    - U_ALLOWED\n"
        .to_string(),
      credentials: Some(credentials.to_string()),
      package: "features.slack",
      register: register_for_test,
      backend: "synthetic-slack",
      route_sessions: true,
      caller: TaskCaller::System,
      api_base: api_base.map(|base| (crate::platforms::slack::config::NAME, base)),
    }))
  }

  /// A Slack thread session that listens to its thread `thread_ts` (channel `C_TEST` of `T_TEST`), as the summon path
  /// does.
  pub(crate) async fn thread_session(&self, session_id: &str, thread_ts: &str) -> SessionMetadata {
    let origin = json!({"team_id": "T_TEST", "channel_id": "C_TEST", "thread_ts": thread_ts});
    let meta = self.origin_session(&SLACK, session_id, origin).await;
    self.listen_thread(session_id, thread_ts, None).await;
    meta
  }

  /// The listener file of the Slack thread `thread_ts` (channel `C_TEST` of `T_TEST`) for the session, read up to `point`.
  pub(crate) async fn listen_thread(&self, session_id: &str, thread_ts: &str, point: Option<&str>) {
    let read_points = point
      .map(|point| BTreeMap::from([(thread_ts.to_string(), point.to_string())]))
      .unwrap_or_default();
    self
      .listen(
        &SLACK,
        &format!("T_TEST-C_TEST-{thread_ts}"),
        session_id,
        &format!("Slack thread {thread_ts}"),
        read_points,
      )
      .await;
  }

  /// The read point of the Slack thread `thread_ts` as its listener file holds it.
  pub(crate) fn read_point(&self, thread_ts: &str) -> Option<String> {
    self
      .listener(&SLACK, &format!("T_TEST-C_TEST-{thread_ts}"))
      .and_then(|file| file.read_points.get(thread_ts).cloned())
  }

  /// Stores `sender`'s summon `mention_ts` in the thread `thread_ts` as the session's log holds it, so the reply gate
  /// reads its answered message from the session.
  pub(crate) async fn store_summon(
    &self,
    session_id: &str,
    thread_ts: &str,
    mention_ts: &str,
    sender: &str,
  ) {
    let summon = json!({
      "type": event_types::AGENT_MESSAGE,
      "content": SLACK.summon_line,
      "slack": {"channel_id": "C_TEST", "thread_ts": thread_ts, "mention_ts": mention_ts, "sender_user_id": sender},
    });
    crate::test_support::store_claimed_summon(&self.features, session_id, summon, "summon-run")
      .await;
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
  replies_dropped: AtomicUsize,
  history_dropped_channel: Mutex<Option<String>>,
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
  origin: Mutex<Option<String>>,
  files_issued: AtomicUsize,
  files_refused: AtomicBool,
  share_refused: AtomicBool,
  delete_refused: AtomicBool,
  identity_refused: AtomicBool,
  rejected_post_keys: Mutex<HashSet<String>>,
  uploads: Mutex<Vec<(String, Vec<u8>)>>,
  replies_statuses: Mutex<VecDeque<u16>>,
  info_error: Mutex<Option<Value>>,
  info_hangs: AtomicBool,
}

/// A local Slack HTTP and Socket Mode fake for SlackClient and reconnect-loop tests.
pub(crate) struct FakeApi {
  pub client: Arc<SlackClient>,
  pub state: Arc<FakeState>,
  /// The fake's Web API base URL, which a test home built `with_api` calls in place of Slack's.
  pub endpoint: String,
  task: JoinHandle<()>,
}

impl FakeApi {
  pub(crate) async fn start(plans: &[SocketPlan]) -> Self {
    let state = Arc::new(FakeState::default());
    state
      .plans
      .lock()
      .expect("the test socket plan is never poisoned")
      .extend(plans.iter().copied());
    // The configured operator is a member of every channel the fake serves, unless a test sets the members.
    *state.member_pages.lock().expect("the fake member pages are never poisoned") =
      vec![vec!["U_ALLOWED".to_string()]];
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("the local Slack fake binds");
    let address = listener.local_addr().expect("the local Slack fake has an address");
    let api_base = format!("http://{address}/api/");
    let socket_url = format!("ws://{address}/socket");
    let app = Router::new()
      .route("/api/apps.connections.open", post(open_connection))
      .route("/api/auth.test", get(auth_test).post(auth_test))
      .route("/api/chat.postMessage", post(post_message))
      .route("/api/chat.delete", post(delete_message))
      .route("/api/reactions.add", post(reaction))
      .route("/api/reactions.remove", post(reaction))
      .route("/api/conversations.replies", get(thread_replies))
      .route("/api/conversations.history", get(channel_history))
      .route("/api/conversations.members", get(channel_members))
      .route("/api/conversations.info", get(channel_info))
      .route("/api/conversations.open", post(conversations_open))
      .route("/api/users.info", get(user_info))
      .route("/api/files.getUploadURLExternal", post(get_upload_url))
      .route("/api/files.completeUploadExternal", post(complete_upload))
      .route("/upload/{file_id}", post(upload_bytes))
      .route("/socket", get(socket))
      .with_state(Arc::clone(&state));
    let task = tokio::spawn(async move {
      serve(listener, app).await.expect("the local Slack fake serves");
    });
    let http = charliebot_compat::http_client::client(&Settings {
      https_proxy: None,
      no_proxy: Some("127.0.0.1,localhost".to_string()),
      cert_file: None,
    })
    .expect("the local Slack test HTTP client builds");
    let client = Arc::new(SlackClient::with_client(
      http,
      "synthetic-bot".to_string(),
      "synthetic-app".to_string(),
      Some("synthetic-user".to_string()),
      api_base.clone(),
    ));
    state.socket_url.lock().expect("socket url slot is never poisoned").replace(socket_url);
    state
      .origin
      .lock()
      .expect("origin slot is never poisoned")
      .replace(format!("http://{address}"));
    Self { client, state, endpoint: api_base, task }
  }

  pub(crate) fn set_open_failures(&self, failures: usize) {
    self.state.open_failures.store(failures, Ordering::SeqCst);
  }

  /// Drops the connection of the first `calls` `conversations.replies` requests unanswered, a transport failure.
  pub(crate) fn drop_replies(&self, calls: usize) {
    self.state.replies_dropped.store(calls, Ordering::SeqCst);
  }

  /// Drops the connection of every `conversations.history` request of `channel` unanswered.
  pub(crate) fn drop_history_of(&self, channel: &str) {
    *self.state.history_dropped_channel.lock().expect("the dropped channel is never poisoned") =
      Some(channel.to_string());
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

  /// The display name the user token's `users.info` answers for `user`; a user with none is answered `user_not_found`.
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
    *self.state.channel_history.lock().expect("the fake channel history is never poisoned") =
      messages;
  }

  /// The channel's member pages, read in cursor order. Page `n` answers the cursor `page-n`.
  pub(crate) fn set_member_pages(&self, pages: &[&[&str]]) {
    *self.state.member_pages.lock().expect("the fake member pages are never poisoned") =
      pages.iter().map(|page| page.iter().map(|id| id.to_string()).collect()).collect();
  }

  pub(crate) fn set_members_error(&self, error: Value) {
    *self.state.members_error.lock().expect("the member error slot is never poisoned") =
      Some(error);
  }

  /// The HTTP statuses that the next `conversations.replies` requests answer, one each.
  pub(crate) fn fail_replies_once(&self, statuses: &[u16]) {
    self.state.replies_statuses.lock().expect("the statuses are never poisoned").extend(statuses);
  }

  /// `conversations.info` answers `error`.
  pub(crate) fn set_info_error(&self, error: &str) {
    *self.state.info_error.lock().expect("the info error is never poisoned") =
      Some(json!({"ok": false, "error": error}));
  }

  /// `conversations.info` never answers.
  pub(crate) fn hang_info(&self) {
    self.state.info_hangs.store(true, Ordering::SeqCst);
  }

  pub(crate) fn set_replies_unreadable(&self) {
    self.set_replies_error(json!({"ok": false, "error": "channel_not_found"}));
  }

  pub(crate) fn set_replies_error(&self, error: Value) {
    *self.state.replies_error.lock().expect("the replies error slot is never poisoned") =
      Some(error);
    self.state.replies_error_on_call.store(0, Ordering::SeqCst);
  }

  /// Makes the `call`th `conversations.replies` request of the fake's life answer `error`; the others read the thread.
  pub(crate) fn set_replies_error_on_call(&self, call: usize, error: Value) {
    *self.state.replies_error.lock().expect("the replies error slot is never poisoned") =
      Some(error);
    self.state.replies_error_on_call.store(call, Ordering::SeqCst);
  }

  pub(crate) fn calls(&self) -> Vec<(String, String, Value)> {
    self.state.calls.lock().expect("the fake call log is never poisoned").clone()
  }

  /// Makes every file call answer `missing_scope`, as a bot token without `files:write` does.
  pub(crate) fn set_files_missing_scope(&self) {
    self.state.files_refused.store(true, Ordering::SeqCst);
  }

  /// Makes `files.completeUploadExternal` answer `not_in_channel`, so the pictures are not shared into the thread.
  pub(crate) fn set_share_refused(&self, refused: bool) {
    self.state.share_refused.store(refused, Ordering::SeqCst);
  }

  /// Makes `auth.test` answer `invalid_auth`, so the bot identity cannot be looked up.
  pub(crate) fn set_identity_refused(&self) {
    self.state.identity_refused.store(true, Ordering::SeqCst);
  }

  /// Makes `chat.delete` answer `cant_delete_message`, so a posted text stays in the thread.
  pub(crate) fn set_delete_refused(&self) {
    self.state.delete_refused.store(true, Ordering::SeqCst);
  }

  pub(crate) fn clear_rejected_post_keys(&self) {
    self
      .state
      .rejected_post_keys
      .lock()
      .expect("the rejected post keys are never poisoned")
      .clear();
  }

  /// Makes `chat.postMessage` refuse the post with this key: the refused post reaches the thread in no form.
  pub(crate) fn reject_post_key(&self, post_key: &str) {
    self
      .state
      .rejected_post_keys
      .lock()
      .expect("the rejected post keys are never poisoned")
      .insert(post_key.to_string());
  }

  /// The messages the fake thread holds, in the order Slack lists them.
  pub(crate) fn thread(&self) -> Vec<Value> {
    self.state.thread_messages.lock().expect("the fake thread is never poisoned").clone()
  }

  /// The bytes each upload POST carried, by file id, in upload order.
  pub(crate) fn uploads(&self) -> Vec<(String, Vec<u8>)> {
    self.state.uploads.lock().expect("the fake upload log is never poisoned").clone()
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
    self.calls.lock().expect("the fake call log is never poisoned").push((
      method.to_string(),
      path.to_string(),
      body,
    ));
  }

  /// The answer a file call gets when the fake refuses files or the call's token is not the bot's, and `None` when the
  /// call may proceed.
  fn files_refusal(&self, headers: &HeaderMap) -> Option<Response> {
    if self.files_refused.load(Ordering::SeqCst) {
      return Some(
        Json(json!({"ok": false, "error": "missing_scope", "needed": "files:write"}))
          .into_response(),
      );
    }
    let bot = headers.get(AUTHORIZATION).and_then(|value| value.to_str().ok());
    if bot != Some("Bearer synthetic-bot") {
      return Some(Json(json!({"ok": false, "error": "invalid_auth"})).into_response());
    }
    None
  }
}

async fn get_upload_url(
  State(state): State<Arc<FakeState>>,
  headers: HeaderMap,
  Form(form): Form<BTreeMap<String, String>>,
) -> Response {
  state.record("POST", "/api/files.getUploadURLExternal", json!(form));
  if let Some(refusal) = state.files_refusal(&headers) {
    return refusal;
  }
  let number = state.files_issued.fetch_add(1, Ordering::SeqCst) + 1;
  let file_id = format!("F{number:04}");
  let origin = state
    .origin
    .lock()
    .expect("origin slot is never poisoned")
    .clone()
    .expect("origin is set before requests are served");
  Json(json!({"ok": true, "upload_url": format!("{origin}/upload/{file_id}"), "file_id": file_id}))
    .into_response()
}

/// The pre-signed upload URL's receiver: it keeps the picture's bytes under the file id and needs no token.
async fn upload_bytes(
  State(state): State<Arc<FakeState>>,
  Path(file_id): Path<String>,
  request: Request<Body>,
) -> Response {
  let bytes = to_bytes(request.into_body(), usize::MAX).await.expect("the upload body reads");
  state.record("POST", &format!("/upload/{file_id}"), json!({"length": bytes.len()}));
  state
    .uploads
    .lock()
    .expect("the fake upload log is never poisoned")
    .push((file_id, bytes.to_vec()));
  (StatusCode::OK, "OK - uploaded").into_response()
}

async fn complete_upload(
  State(state): State<Arc<FakeState>>,
  headers: HeaderMap,
  Form(form): Form<BTreeMap<String, String>>,
) -> Response {
  state.record("POST", "/api/files.completeUploadExternal", json!(form));
  if let Some(refusal) = state.files_refusal(&headers) {
    return refusal;
  }
  if state.share_refused.load(Ordering::SeqCst) {
    return Json(json!({"ok": false, "error": "not_in_channel"})).into_response();
  }
  let files: Vec<Value> = serde_json::from_str::<Vec<Value>>(&form["files"])
    .expect("the files field is a JSON array")
    .iter()
    .map(|file| {
      let id = file["id"].as_str().expect("each shared file names its id");
      json!({"id": id, "permalink": format!("https://files.example.test/{id}")})
    })
    .collect();
  // A shared file is a file message the bot posts in the thread. It carries no metadata, so no post key marks it.
  let mut thread = state.thread_messages.lock().expect("the fake thread is never poisoned");
  let ts = format!("1700000001.{:06}", thread.len() + 1);
  thread.push(json!({
    "ts": ts,
    "user": "U_BOT",
    "bot_id": "B_BOT",
    "subtype": "file_share",
    "text": "",
    "files": files,
  }));
  drop(thread);
  Json(json!({"ok": true, "files": files})).into_response()
}

/// `chat.delete` removes the message at `ts` from the fake thread. It answers `message_not_found` for a ts the thread
/// does not hold.
async fn delete_message(State(state): State<Arc<FakeState>>, Json(body): Json<Value>) -> Response {
  state.record("POST", "/api/chat.delete", body.clone());
  if state.delete_refused.load(Ordering::SeqCst) {
    return Json(json!({"ok": false, "error": "cant_delete_message"})).into_response();
  }
  let mut thread = state.thread_messages.lock().expect("the fake thread is never poisoned");
  let before = thread.len();
  thread.retain(|message| message["ts"] != body["ts"]);
  if thread.len() == before {
    return Json(json!({"ok": false, "error": "message_not_found"})).into_response();
  }
  Json(json!({"ok": true, "channel": body["channel"], "ts": body["ts"]})).into_response()
}

async fn open_connection(State(state): State<Arc<FakeState>>) -> Response {
  state.open_calls.fetch_add(1, Ordering::SeqCst);
  let failures = state.open_failures.load(Ordering::SeqCst);
  if failures > 0 && state.open_calls.load(Ordering::SeqCst) <= failures {
    state.record("POST", "/api/apps.connections.open", Value::Null);
    return (
      StatusCode::SERVICE_UNAVAILABLE,
      Json(json!({"ok": false, "error": "seeded_failure"})),
    )
      .into_response();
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

async fn auth_test(State(state): State<Arc<FakeState>>, headers: HeaderMap) -> Json<Value> {
  state.record("POST", "/api/auth.test", Value::Null);
  if state.identity_refused.load(Ordering::SeqCst) {
    return Json(json!({"ok": false, "error": "invalid_auth"}));
  }
  // The user token authenticates as the operator.
  let bearer = headers.get(AUTHORIZATION).and_then(|value| value.to_str().ok());
  if bearer == Some("Bearer synthetic-user") {
    return Json(json!({"ok": true, "team_id": "T_TEST", "user_id": "U_ALLOWED"}));
  }
  Json(json!({"ok": true, "team_id": "T_TEST", "user_id": "U_BOT", "bot_id": "B_BOT"}))
}

async fn post_message(State(state): State<Arc<FakeState>>, Json(body): Json<Value>) -> Response {
  state.record("POST", "/api/chat.postMessage", body.clone());
  state.posts.lock().expect("the fake post log is never poisoned").push(body.clone());
  let key = body.pointer("/metadata/event_payload/key").and_then(Value::as_str).unwrap_or_default();
  if state
    .rejected_post_keys
    .lock()
    .expect("the rejected post keys are never poisoned")
    .contains(key)
  {
    return (
      StatusCode::INTERNAL_SERVER_ERROR,
      Json(json!({"ok": false, "error": "synthetic refusal"})),
    )
      .into_response();
  }
  let ts = format!(
    "1700000000.{:06}",
    state.posts.lock().expect("the fake post log is never poisoned").len()
  );
  let mut message = json!({
    "ts": ts,
    "user": "U_BOT",
    "bot_id": "B_BOT",
    "text": body["text"],
    "metadata": body["metadata"],
  });
  if let Some(thread_ts) = body.get("thread_ts") {
    message["thread_ts"] = thread_ts.clone();
  }
  state.thread_messages.lock().expect("the fake thread is never poisoned").push(message.clone());
  let should_fail =
    state.fail_post_keys.lock().expect("the keyed post failures are never poisoned").contains(key)
      || state.accepted_post_failure_once.swap(false, Ordering::SeqCst);
  if should_fail {
    return (
      StatusCode::INTERNAL_SERVER_ERROR,
      Json(json!({"ok": false, "error": "synthetic response timeout"})),
    )
      .into_response();
  }
  message["ok"] = json!(true);
  Json(json!({"ok": true, "message": message, "ts": ts})).into_response()
}

async fn reaction(State(state): State<Arc<FakeState>>, request: Request<Body>) -> Response {
  let path = request.uri().path().to_string();
  let bytes =
    to_bytes(request.into_body(), usize::MAX).await.expect("the reaction request body reads");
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
  Query(query): Query<HashMap<String, String>>,
) -> Json<Value> {
  state.record("GET", "/api/conversations.history", json!(query));
  let dropped =
    state.history_dropped_channel.lock().expect("the dropped channel is never poisoned").clone();
  assert!(
    dropped.is_none() || query.get("channel") != dropped.as_ref(),
    "synthetic dropped connection"
  );
  let oldest: f64 = query.get("oldest").and_then(|oldest| oldest.parse().ok()).unwrap_or(0.0);
  let messages: Vec<Value> = state
    .channel_history
    .lock()
    .expect("the fake channel history is never poisoned")
    .iter()
    .filter(|message| {
      message
        .get("ts")
        .and_then(Value::as_str)
        .and_then(|ts| ts.parse::<f64>().ok())
        .is_some_and(|ts| ts >= oldest)
    })
    .cloned()
    .collect();
  Json(
    json!({"ok": true, "messages": messages, "has_more": false, "response_metadata": {"next_cursor": ""}}),
  )
}

async fn thread_replies(
  State(state): State<Arc<FakeState>>,
  Query(query): Query<HashMap<String, String>>,
) -> Response {
  state.record("GET", "/api/conversations.replies", json!(query));
  let call = state.replies_calls.fetch_add(1, Ordering::SeqCst) + 1;
  // The handler's panic closes the connection with no response.
  assert!(call > state.replies_dropped.load(Ordering::SeqCst), "synthetic dropped connection");
  let once = state.replies_statuses.lock().expect("the statuses are never poisoned").pop_front();
  let status = once.map_or_else(|| state.replies_http_status.load(Ordering::SeqCst), usize::from);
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
  let mut messages =
    state.thread_messages.lock().expect("the fake thread is never poisoned").clone();
  // A message that names a thread is read in that thread alone.
  messages.retain(|message| {
    message["thread_ts"]
      .as_str()
      .is_none_or(|thread| query.get("ts").is_some_and(|ts| ts == thread))
  });
  Json(json!({"ok": true, "messages": messages, "has_more": false})).into_response()
}

async fn channel_members(
  State(state): State<Arc<FakeState>>,
  Query(query): Query<HashMap<String, String>>,
) -> Response {
  state.record("GET", "/api/conversations.members", json!(query));
  // A bot token without `im:read` cannot list a direct message's members.
  if query.get("channel").is_some_and(|channel| channel.starts_with('D')) {
    return Json(json!({"ok": false, "error": "missing_scope", "needed": "im:read"}))
      .into_response();
  }
  if let Some(error) =
    state.members_error.lock().expect("the member error slot is never poisoned").clone()
  {
    return Json(error).into_response();
  }
  let pages = state.member_pages.lock().expect("the fake member pages are never poisoned").clone();
  let index = query
    .get("cursor")
    .and_then(|cursor| cursor.strip_prefix("page-")?.parse::<usize>().ok())
    .unwrap_or(0);
  let members = pages.get(index).cloned().unwrap_or_default();
  let next_cursor =
    if index + 1 < pages.len() { format!("page-{}", index + 1) } else { String::new() };
  Json(json!({"ok": true, "members": members, "response_metadata": {"next_cursor": next_cursor}}))
    .into_response()
}

/// `conversations.open` answers the channel `D_TEST` for any user set: the existing channel, as Slack answers it.
async fn conversations_open(
  State(state): State<Arc<FakeState>>,
  Json(body): Json<Value>,
) -> Json<Value> {
  state.record("POST", "/api/conversations.open", body);
  Json(json!({"ok": true, "channel": {"id": "D_TEST"}}))
}

async fn channel_info(
  State(state): State<Arc<FakeState>>,
  Query(query): Query<HashMap<String, String>>,
) -> Json<Value> {
  state.record("GET", "/api/conversations.info", json!(query));
  if state.info_hangs.load(Ordering::SeqCst) {
    std::future::pending::<()>().await;
  }
  if let Some(error) = state.info_error.lock().expect("the info error is never poisoned").clone() {
    return Json(error);
  }
  let id = query.get("channel").cloned().unwrap_or_default();
  // A `D` id is a direct message, which Slack answers with its other member and no name.
  if id.starts_with('D') {
    return Json(json!({"ok": true, "channel": {"id": id, "is_im": true, "user": "U_PEER"}}));
  }
  Json(json!({"ok": true, "channel": {"id": id, "name": "synthetic-room", "is_member": true}}))
}

/// `users.info` as the workspace answers it: the bot token lacks `users:read` (`missing_scope`), and the operator's user
/// token reads the names the fake holds.
async fn user_info(
  State(state): State<Arc<FakeState>>,
  headers: HeaderMap,
  Query(query): Query<HashMap<String, String>>,
) -> Json<Value> {
  state.record("GET", "/api/users.info", json!(query));
  let bearer = headers.get(AUTHORIZATION).and_then(|value| value.to_str().ok());
  if bearer == Some("Bearer synthetic-bot") {
    return Json(json!({"ok": false, "error": "missing_scope"}));
  }
  let user = query.get("user").cloned().unwrap_or_default();
  let name =
    state.user_names.lock().expect("the fake user names are never poisoned").get(&user).cloned();
  match name {
    Some(name) => {
      Json(json!({"ok": true, "user": {"id": user, "profile": {"display_name": name}}}))
    }
    None => Json(json!({"ok": false, "error": "user_not_found"})),
  }
}

async fn socket(State(state): State<Arc<FakeState>>, upgrade: WebSocketUpgrade) -> Response {
  upgrade
    .on_upgrade(move |mut websocket| async move {
      state.socket_connections.fetch_add(1, Ordering::SeqCst);
      state
        .socket_times
        .lock()
        .expect("the socket clock log is never poisoned")
        .push(Instant::now());
      state.connected.notify_one();
      websocket
        .send(AxumMessage::Text(r#"{"type":"hello","num_connections":1}"#.into()))
        .await
        .expect("the hello frame sends");
      let plan = state
        .plans
        .lock()
        .expect("the test socket plan is never poisoned")
        .pop_front()
        .unwrap_or(SocketPlan::Hold);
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

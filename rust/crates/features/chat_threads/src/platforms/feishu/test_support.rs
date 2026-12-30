//! A loopback stand-in for the Feishu Open API. Each request except the tenant-token call is answered by the test's
//! handler and recorded, so a test checks the calls the client made and the answers it read. A [`Home`] is the
//! store-backed feature context the listener tests run against.

use std::collections::BTreeMap;
use std::ops::Deref;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderValue, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use charliebot_compat::http_client::{self, Settings};
use charliebot_services::{HookError, Late, RuntimeHooks};
use charliebot_session_api::Handles;
use charliebot_store::TaskCaller;
use serde_json::{Map, Value, json};
use tokio::net::TcpListener;

use crate::channel_harness::{ChannelHome, HomeSpec, record_owner_dm};
use crate::platforms::feishu::client::FeishuClient;
use crate::platforms::feishu::thread_contract::FEISHU;

const TOKEN_PATH: &str = "/open-apis/auth/v3/tenant_access_token/internal";
pub const TEST_BACKEND: &str = "synthetic-feishu-test";

/// One request the stub received.
#[derive(Clone, Debug)]
pub struct Recorded {
  pub method: String,
  /// The request target: the path with its query string, as sent.
  pub target: String,
  /// The JSON body, or `Value::Null` when the request had none.
  pub body: Value,
}

/// One canned answer: a status, a content type, and the body bytes.
pub struct Answer {
  pub status: u16,
  pub content_type: &'static str,
  pub body: Vec<u8>,
}

impl Answer {
  /// A 200 answer whose body is `value` as JSON.
  pub fn json(value: Value) -> Self {
    Answer { status: 200, content_type: "application/json", body: value.to_string().into_bytes() }
  }
}

/// A running stub. It serves until its test's runtime ends, not until this value drops: work that a test left running may
/// still call it. Its port stays bound for the process, so a call to a stopped stub would connect, wait out the client's
/// timeout, and hold the process-wide tenant token lock against every other test meanwhile.
pub struct Stub {
  pub base_url: String,
  pub requests: Arc<Mutex<Vec<Recorded>>>,
}

/// The Feishu test home: the channel harness with the Feishu package registered, and the topic and group helpers.
pub struct Home(ChannelHome);

impl Deref for Home {
  type Target = ChannelHome;

  fn deref(&self) -> &ChannelHome {
    &self.0
  }
}

impl Home {
  /// A home whose config allows one person, with the Feishu app credentials and task dispatch.
  pub fn new() -> Self {
    Self::build(None)
  }

  /// The same home, with its Feishu clients calling the stub's Open API at `base_url`.
  pub fn with_api(stub: &Stub) -> Self {
    Self::build(Some(stub.base_url.clone()))
  }

  fn build(api_base: Option<String>) -> Self {
    Self(ChannelHome::new(HomeSpec {
      config:
        "server:\n  public_url: https://charlie.synthetic.test\nfeishu:\n  allowed_users:\n    ou_0000000000000000000000000000000000000001: tester\n"
          .to_string(),
      credentials: Some("feishu:\n  app_id: cli_synthetic\n  app_secret: s\n".to_string()),
      package: "features.feishu",
      register: register_for_test,
      backend: TEST_BACKEND,
      route_sessions: true,
      caller: TaskCaller::Operator,
      api_base: api_base.map(|base| (crate::platforms::feishu::package::NAME, base)),
    }))
  }

  /// The creation of a Feishu-origin manager session. With a read point, its listener file holds the read point.
  pub async fn thread_session(
    &self,
    session_id: &str,
    origin: Value,
    read_point: Option<&str>,
  ) -> String {
    let slots = Map::from_iter([(
      crate::platforms::feishu::metadata::FEISHU_ORIGIN.to_string(),
      origin.clone(),
    )]);
    let meta = self.create_session(session_id, "Feishu test session", slots).await;
    if let Some(read_point) = read_point {
      let key = (FEISHU.listener.key_of)(&origin).expect("the origin names a place");
      let thread = (FEISHU.listener.thread_of)(&origin).expect("the origin names a thread");
      let read_points = BTreeMap::from([(thread, read_point.to_string())]);
      self.listen(&FEISHU, &key, &meta.id, "Feishu test session", read_points).await;
    }
    meta.id
  }

  /// Stores the summon `mention_id` of the topic `root` in the group `chat_id` as the session's log holds it, so the reply
  /// gate reads its answered message from the session.
  pub async fn store_summon(&self, session_id: &str, chat_id: &str, root: &str, mention_id: &str) {
    let summon = json!({
      "type": charliebot_core::event_types::AGENT_MESSAGE,
      "content": FEISHU.summon_line,
      (FEISHU.name): {"chat_id": chat_id, "root_id": root, "mention_id": mention_id},
    });
    crate::test_support::store_claimed_summon(&self.features, session_id, summon, "summon-run")
      .await;
  }

  /// The read point of the session's topic as its listener file holds it; None when the file or the point is absent.
  pub async fn read_point(&self, session_id: &str) -> Option<String> {
    self.origin_read_point(&FEISHU, session_id).await
  }
}

/// A stub on a loopback port. It answers the tenant-token call itself, and every other request with `handler`. A
/// request is recorded before its answer is written, so the test reads it once the client returns.
pub async fn serve(handler: impl Fn(&Recorded) -> Answer + Send + Sync + 'static) -> Stub {
  let handler = Arc::new(handler);
  let requests = Arc::new(Mutex::new(Vec::new()));
  let recorded = Arc::clone(&requests);
  let app = Router::new().fallback(move |request: Request<Body>| {
    let handler = Arc::clone(&handler);
    let recorded = Arc::clone(&recorded);
    async move {
      let request = Recorded::read(request).await;
      let answer = if request.target.starts_with(TOKEN_PATH) {
        Answer::json(json!({"code": 0, "tenant_access_token": "t-synthetic", "expire": 7200}))
      } else {
        let answer = handler(&request);
        recorded.lock().expect("the request log is never poisoned").push(request);
        answer
      };
      answer.into_response()
    }
  });
  let listener = bind_for_the_process();
  let address = listener.local_addr().expect("the listener has an address");
  tokio::spawn(async move { axum::serve(listener, app).await.expect("the Feishu stub serves") });
  Stub { base_url: format!("http://{address}"), requests }
}

/// A loopback listener whose port no later stub of this process gets, so no later stub has this one's base URL.
/// The process keeps bot identities by base URL and app id, and `cargo test` runs every test in one process.
fn bind_for_the_process() -> TcpListener {
  static HELD: Mutex<Vec<std::net::TcpListener>> = Mutex::new(Vec::new());
  let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("the loopback port binds");
  listener.set_nonblocking(true).expect("the listener turns nonblocking");
  let held = listener.try_clone().expect("the listener clones");
  HELD.lock().expect("the held listeners are never poisoned").push(held);
  TcpListener::from_std(listener).expect("the runtime takes the listener")
}

impl Recorded {
  async fn read(request: Request<Body>) -> Self {
    let (parts, body) = request.into_parts();
    let bytes = to_bytes(body, usize::MAX).await.expect("the request body reads");
    let body = if bytes.is_empty() {
      Value::Null
    } else {
      serde_json::from_slice(&bytes).expect("the body is JSON")
    };
    let target =
      parts.uri.path_and_query().map_or_else(|| parts.uri.path().to_string(), ToString::to_string);
    Self { method: parts.method.to_string(), target, body }
  }
}

impl IntoResponse for Answer {
  fn into_response(self) -> Response {
    let mut response = Response::new(Body::from(self.body));
    *response.status_mut() = StatusCode::from_u16(self.status).expect("a test status is valid");
    response.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static(self.content_type));
    response
  }
}

/// The Feishu package's registration for the channel harness: the production registration, with the harness's owner DM
/// recorder.
fn register_for_test(
  registry: &mut RuntimeHooks,
  handles: &Late<Handles>,
) -> Result<(), HookError> {
  crate::platforms::feishu::register(registry, handles)?;
  registry.owner_dm(record_owner_dm)
}

/// A client of the stub at `base_url`.
pub fn client(base_url: &str, app_id: &str) -> FeishuClient {
  let http = http_client::client(&Settings::from_env()).expect("the HTTP client builds");
  FeishuClient::new(http, base_url, app_id, "synthetic-secret")
}

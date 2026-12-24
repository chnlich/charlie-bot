//! Fixtures for the Discord tests: a loopback server that answers as Discord's REST API does, and a feature context over a
//! temporary home with this package registered. The client runs over real HTTP, so each request it sends is recorded.

use std::collections::{BTreeMap, HashMap};
use std::ops::Deref;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use charliebot_services::{HookError, Late, RuntimeHooks};
use charliebot_session_api::Handles;
use charliebot_store::TaskCaller;
use serde_json::{Map, Value, json};
use tokio::net::TcpListener;

use crate::channel_harness::{ChannelHome, HomeSpec, record_owner_dm};
use crate::platforms::discord::thread_contract::DISCORD;

/// One request a fake Discord server received.
#[derive(Clone, Debug)]
pub struct Recorded {
  pub method: Method,
  /// The path under the server's root, `/api/v10/...` for the REST calls.
  pub path: String,
  /// The query string as the client wrote it.
  pub query: HashMap<String, String>,
  pub headers: HeaderMap,
  pub body: Vec<u8>,
}

impl Recorded {
  async fn read(request: Request<Body>) -> Self {
    let (parts, body) = request.into_parts();
    let body = to_bytes(body, usize::MAX).await.expect("the request body reads");
    let query = parts
      .uri
      .query()
      .unwrap_or_default()
      .split('&')
      .filter_map(|pair| pair.split_once('='))
      .map(|(name, value)| (name.to_string(), value.to_string()));
    Self {
      method: parts.method,
      path: parts.uri.path().to_string(),
      query: query.collect(),
      headers: parts.headers,
      body: body.to_vec(),
    }
  }

  /// The request body as JSON.
  pub fn json(&self) -> Value {
    serde_json::from_slice(&self.body).expect("the request body is JSON")
  }
}

/// One answer a fake Discord server gives.
pub struct Reply {
  status: StatusCode,
  body: Vec<u8>,
}

impl Reply {
  pub fn json(status: u16, body: Value) -> Self {
    Self {
      status: StatusCode::from_u16(status).expect("a test status is valid"),
      body: body.to_string().into_bytes(),
    }
  }

  pub fn empty(status: u16) -> Self {
    Self { status: StatusCode::from_u16(status).expect("a test status is valid"), body: Vec::new() }
  }
}

impl IntoResponse for Reply {
  fn into_response(self) -> Response {
    let mut response = Response::new(Body::from(self.body));
    *response.status_mut() = self.status;
    response
  }
}

/// The Discord API base (`http://127.0.0.1:<port>/api/v10`) of a loopback server that answers with `responder`.
pub async fn serve(responder: impl Fn(&Recorded) -> Reply + Send + Sync + 'static) -> String {
  let responder = Arc::new(responder);
  let app = Router::new().fallback(move |request: Request<Body>| {
    let responder = Arc::clone(&responder);
    async move { responder(&Recorded::read(request).await) }
  });
  let listener = TcpListener::bind("127.0.0.1:0").await.expect("a loopback port binds");
  let address = listener.local_addr().expect("the listener has an address");
  tokio::spawn(async move { axum::serve(listener, app).await.expect("the fake Discord serves") });
  format!("http://{address}/api/v10")
}

/// The synthetic account the test config maps to a person.
pub const ALLOWED_USER: &str = "700000000000000001";
pub const ALLOWED_PERSON: &str = "tester";
pub const OTHER_USER: &str = "700000000000000002";
/// The DM channel the fake opens with any user.
pub const OPERATOR_DM_CHANNEL: &str = "900000000000000060";
pub const TEST_TOKEN: &str = "test-bot-token";
const FIXTURE_BACKEND: &str = "fixture";

/// The state of the Discord fake a route test drives: channels, the bot's identity and guilds, and what it recorded.
pub struct FakeDiscord {
  /// Channel id to its messages, oldest first.
  pub channels: HashMap<String, Vec<Value>>,
  /// Channel objects returned by GET /channels/{channel_id}.
  pub channel_objects: HashMap<String, Value>,
  /// Channels whose reads answer 403.
  pub hidden: Vec<String>,
  /// Channel-message reads whose channel does not exist answer Discord's 404.
  pub missing_channels: Vec<String>,
  pub user: Value,
  pub application: Value,
  pub guilds: Value,
  pub gateway_url: Option<String>,
  /// Posted messages as (channel id, content).
  pub posts: Vec<(String, String)>,
  /// Bodies sent to POST /channels/{channel_id}/messages.
  pub post_bodies: Vec<Value>,
  /// Messages accepted by nonce, so the fake server can model Discord's enforce_nonce behavior.
  pub nonce_messages: HashMap<String, Value>,
  /// Accepted posts whose HTTP response is failed, for retry cases.
  pub accepted_post_failures_remaining: usize,
  /// Started threads as (parent channel, source message, thread name).
  pub started_threads: Vec<(String, String, String)>,
  /// Each request as the server saw it: method, path and query.
  pub calls: Vec<String>,
  /// A message that lands in a channel right after its first read answers.
  pub landing: Option<(String, Value)>,
}

impl FakeDiscord {
  /// The fake's answer to one request.
  pub fn answer(&mut self, request: &Recorded) -> Reply {
    let mut pairs: Vec<String> =
      request.query.iter().map(|(name, value)| format!("{name}={value}")).collect();
    pairs.sort();
    let query = pairs.join("&");
    self.calls.push(format!(
      "{} {}{}",
      request.method,
      request.path,
      if query.is_empty() { String::new() } else { format!("?{query}") }
    ));
    let parts: Vec<&str> = request.path.split('/').collect();
    match (request.method.as_str(), parts.as_slice()) {
      ("GET", ["", "api", "v10", "gateway", "bot"]) => Reply::json(
        200,
        json!({"url": self.gateway_url.as_deref().unwrap_or("wss://gateway.discord.gg")}),
      ),
      ("GET", ["", "api", "v10", "users", "@me"]) => Reply::json(200, self.user.clone()),
      ("GET", ["", "api", "v10", "applications", "@me"]) => {
        Reply::json(200, self.application.clone())
      }
      ("GET", ["", "api", "v10", "users", "@me", "guilds"]) => {
        Reply::json(200, self.guilds.clone())
      }
      // The guild's owner is a synthetic user, and every user is a member whose `@everyone` role grants VIEW_CHANNEL
      // (1 << 10), so the operator is present in each channel the fake serves.
      ("GET", ["", "api", "v10", "guilds", guild]) => {
        Reply::json(200, json!({"id": *guild, "owner_id": "synthetic-owner"}))
      }
      ("GET", ["", "api", "v10", "guilds", guild, "roles"]) => {
        Reply::json(200, json!([{"id": *guild, "permissions": "1024"}]))
      }
      ("GET", ["", "api", "v10", "guilds", _, "members", user]) => {
        Reply::json(200, json!({"user": {"id": *user}, "roles": []}))
      }
      ("GET", ["", "api", "v10", "channels", channel]) => {
        self.channel_objects.get(*channel).map_or_else(
          || Reply::json(404, json!({"code": 10003, "message": "Unknown Channel"})),
          |value| Reply::json(200, value.clone()),
        )
      }
      ("GET", ["", "api", "v10", "channels", channel, "messages", message]) => {
        if self.hidden.iter().any(|hidden| hidden == channel) {
          return Reply::json(403, json!({"code": 50001, "message": "Missing Access"}));
        }
        match self.find_message(channel, message) {
          Some(message) => Reply::json(200, message),
          None => Reply::json(404, json!({"code": 10008, "message": "Unknown Message"})),
        }
      }
      ("GET", ["", "api", "v10", "channels", channel, "messages"]) => {
        self.read_messages(channel, &request.query)
      }
      ("POST", ["", "api", "v10", "channels", channel, "messages"]) => {
        let body = request.json();
        self.post_bodies.push(body.clone());
        let content = body["content"].as_str().unwrap_or_default().to_string();
        if let Some(nonce) = body.get("nonce").and_then(Value::as_str)
          && let Some(existing) = self.nonce_messages.get(nonce)
        {
          return Reply::json(200, existing.clone());
        }
        let mut message = json!({
          "id": format!("900000000000000{:03}", self.posts.len() + 100),
          "channel_id": channel,
          "content": content,
          "author": {
            "id": self.user["id"],
            "username": self.user["username"],
            "bot": true,
          },
          "timestamp": "2099-01-01T00:00:00Z",
        });
        // A direct message carries the type and reference a chain is read by.
        if *channel == OPERATOR_DM_CHANNEL {
          let reference = body.get("message_reference");
          message["type"] = json!(if reference.is_some() { 19 } else { 0 });
          if let Some(reference) = reference {
            message["message_reference"] = json!({"message_id": reference["message_id"]});
          }
        }
        self.posts.push((channel.to_string(), content.clone()));
        self.channels.entry(channel.to_string()).or_default().push(message.clone());
        if let Some(nonce) = body.get("nonce").and_then(Value::as_str) {
          self.nonce_messages.insert(nonce.to_string(), message.clone());
        }
        if self.accepted_post_failures_remaining > 0 {
          self.accepted_post_failures_remaining -= 1;
          return Reply::json(500, json!({"code": 0, "message": "synthetic response timeout"}));
        }
        Reply::json(200, message)
      }
      ("POST", ["", "api", "v10", "channels", _, "messages", _, "threads"]) => {
        let body = request.json();
        self.started_threads.push((
          parts[4].to_string(),
          parts[6].to_string(),
          body["name"].as_str().unwrap().to_string(),
        ));
        Reply::json(201, json!({"id": "900000000000000003", "type": 11, "name": body["name"]}))
      }
      (
        "PUT" | "DELETE",
        ["", "api", "v10", "channels", _, "messages", _, "reactions", _, "@me"],
      ) => Reply::empty(204),
      ("POST", ["", "api", "v10", "users", "@me", "channels"]) => {
        Reply::json(200, json!({"id": OPERATOR_DM_CHANNEL, "type": 1}))
      }
      _ => Reply::json(404, json!({"code": 0, "message": "404: Not Found"})),
    }
  }

  fn find_message(&self, channel: &str, message_id: &str) -> Option<Value> {
    self.channels.get(channel)?.iter().find(|message| message["id"] == message_id).cloned()
  }

  /// Discord's read of a channel: the newest `limit` messages without `after`, else the first `limit` above it.
  fn read_messages(&mut self, channel: &str, query: &HashMap<String, String>) -> Reply {
    if self.missing_channels.iter().any(|missing| missing == channel) {
      return Reply::json(404, json!({"code": 10003, "message": "Unknown Channel"}));
    }
    if self.hidden.iter().any(|hidden| hidden == channel) {
      return Reply::json(403, json!({"code": 50001, "message": "Missing Access"}));
    }
    let limit: usize = query["limit"].parse().expect("the limit is a number");
    let messages = self.channels.get(channel).cloned().unwrap_or_default();
    let page = match query.get("after") {
      None => messages[messages.len().saturating_sub(limit)..].to_vec(),
      Some(after) => {
        let floor: u64 = after.parse().expect("the after id is a number");
        messages
          .into_iter()
          .filter(|message| message["id"].as_str().unwrap().parse::<u64>().unwrap() > floor)
          .take(limit)
          .collect()
      }
    };
    if let Some((landing_channel, _)) = &self.landing
      && landing_channel == channel
    {
      let (_, message) = self.landing.take().expect("the landing message is pending");
      self.channels.entry(channel.to_string()).or_default().push(message);
    }
    Reply::json(200, Value::Array(page))
  }
}

/// A channel-harness home with this package registered, and a fake Discord server behind its API endpoint.
pub struct Home {
  home: ChannelHome,
  pub api: String,
  pub discord: Arc<Mutex<FakeDiscord>>,
}

impl Deref for Home {
  type Target = ChannelHome;

  fn deref(&self) -> &ChannelHome {
    &self.home
  }
}

impl Home {
  /// A home whose config allows `ALLOWED_USER` and whose credentials hold `TEST_TOKEN` when `token`.
  pub async fn new(token: bool) -> Self {
    Self::create_home(token, false).await
  }

  /// A home with credentials and a second platform package, Slack, so one session can listen on both.
  pub async fn new_with_slack() -> Self {
    Self::create_home(true, true).await
  }

  /// A home for listener cases with no followed sessions or task dispatch.
  pub async fn new_without_thread_runtime(token: bool) -> Self {
    Self::create_home(token, false).await
  }

  async fn create_home(token: bool, with_slack: bool) -> Self {
    let fake_discord = FakeDiscord {
      channels: HashMap::new(),
      channel_objects: HashMap::new(),
      hidden: Vec::new(),
      missing_channels: Vec::new(),
      user: json!({"id": "600000000000000001", "username": "synthetic-bot"}),
      application: Value::Null,
      guilds: Value::Null,
      gateway_url: None,
      posts: Vec::new(),
      post_bodies: Vec::new(),
      nonce_messages: HashMap::new(),
      accepted_post_failures_remaining: 0,
      started_threads: Vec::new(),
      calls: Vec::new(),
      landing: None,
    };
    let discord = Arc::new(Mutex::new(fake_discord));
    let fake = Arc::clone(&discord);
    let api =
      serve(move |request| fake.lock().expect("the fake lock is never poisoned").answer(request))
        .await;
    let mut config = format!(
      "server:\n  public_url: https://charlie.synthetic.test\ndiscord:\n  allowed_users:\n    \"{ALLOWED_USER}\": {ALLOWED_PERSON}\n"
    );
    let mut credentials = token.then(|| format!("discord:\n  bot_token: {TEST_TOKEN}\n"));
    if with_slack {
      config.push_str("slack:\n  allowed_user_ids:\n    - U_ALLOWED\n");
      if let Some(credentials) = &mut credentials {
        credentials.push_str("slack:\n  bot_token: synthetic-bot\n  app_token: synthetic-app\n");
      }
    }
    let home = ChannelHome::new(HomeSpec {
      config,
      credentials,
      package: "features.discord",
      register: if with_slack { register_with_slack } else { register_for_test },
      backend: FIXTURE_BACKEND,
      route_sessions: true,
      caller: TaskCaller::Operator,
      api_base: Some((crate::platforms::discord::config::NAME, api.clone())),
    });
    Self { home, api, discord }
  }

  /// The routes of this package, answering on the fake's API base.
  pub fn router(&self) -> Router {
    crate::platforms::discord::api::routes_at(&self.handles, &self.api)
  }

  /// A Discord-origin manager session `session_id` (or a generated id) listening to `thread`, with an optional read
  /// point. A summon claims its thread's listener, so the session always holds the thread's file.
  pub async fn thread_session(
    &self,
    session_id: &str,
    origin: Value,
    read_point: Option<&str>,
  ) -> String {
    let slots = Map::from_iter([("discord_origin".to_string(), origin.clone())]);
    let meta = self.create_session(session_id, "discord session", slots).await;
    let key = (DISCORD.listener.key_of)(&origin).expect("the origin names a place");
    let thread = (DISCORD.listener.thread_of)(&origin).expect("the origin names a thread");
    let read_points = read_point
      .map_or_else(BTreeMap::new, |read_point| BTreeMap::from([(thread, read_point.to_string())]));
    self.listen(&DISCORD, &key, &meta.id, "discord session", read_points).await;
    meta.id
  }

  /// The read point of the session's thread as its listener file holds it; None when the file or the point is absent.
  pub async fn read_point(&self, session_id: &str) -> Option<String> {
    self.origin_read_point(&DISCORD, session_id).await
  }

  /// The recorded state of the fake Discord server.
  pub fn fake(&self) -> MutexGuard<'_, FakeDiscord> {
    self.discord.lock().expect("the fake lock is never poisoned")
  }
}

/// A Discord message as the REST API writes it: number `i` fixes the id and the timestamp, so ids of different digit
/// counts never string-sort.
#[derive(Clone)]
pub struct Msg {
  i: u64,
  id: Option<String>,
  content: String,
  author: String,
  bot: bool,
  global_name: Option<String>,
  attachments: Vec<String>,
}

impl Msg {
  /// A plain message from an allowed account, numbered `i`.
  pub fn new(i: u64, content: &str) -> Self {
    Self {
      i,
      id: None,
      content: content.to_string(),
      author: ALLOWED_USER.to_string(),
      bot: false,
      global_name: None,
      attachments: Vec::new(),
    }
  }

  /// The message's id, when it is not `snowflake(i)` (a thread's starter takes the thread's id).
  pub fn id(mut self, id: &str) -> Self {
    self.id = Some(id.to_string());
    self
  }

  pub fn by(mut self, author: &str) -> Self {
    self.author = author.to_string();
    self
  }

  pub fn bot(mut self) -> Self {
    self.bot = true;
    self
  }

  pub fn global_name(mut self, name: &str) -> Self {
    self.global_name = Some(name.to_string());
    self
  }

  pub fn attachment(mut self, url: &str) -> Self {
    self.attachments.push(url.to_string());
    self
  }

  pub fn value(&self) -> Value {
    let mut author =
      json!({"id": self.author, "username": "plain-name", "global_name": self.global_name});
    if self.bot {
      author["bot"] = json!(true);
    }
    json!({
      "id": self.id.clone().unwrap_or_else(|| snowflake(self.i)),
      "author": author,
      "timestamp": format!("2026-08-26T00:00:{:02}Z", self.i),
      "content": self.content,
      "attachments": self.attachments.iter().map(|url| json!({"url": url})).collect::<Vec<_>>(),
      "type": 0,
    })
  }
}

/// The synthetic snowflake `900000000000000000 + i`.
pub fn snowflake(i: u64) -> String {
  (900000000000000000 + i).to_string()
}

/// A Snowflake id `offset` after the current time, which the backfill window reads as recent.
pub(crate) fn recent_snowflake(offset: u64) -> String {
  let now_millis =
    SystemTime::now().duration_since(UNIX_EPOCH).expect("the clock is after 1970").as_millis()
      as u64;
  (((now_millis - 1_420_070_400_000) << 22) + offset).to_string()
}

/// The Discord package's registration for the channel harness: the production registration, with the harness's owner DM
/// recorder.
fn register_for_test(
  registry: &mut RuntimeHooks,
  handles: &Late<Handles>,
) -> Result<(), HookError> {
  crate::platforms::discord::register(registry, handles)?;
  registry.owner_dm(record_owner_dm)
}

fn register_with_slack(
  registry: &mut RuntimeHooks,
  handles: &Late<Handles>,
) -> Result<(), HookError> {
  crate::platforms::discord::register(registry, handles)?;
  crate::platforms::slack::entry::register_with_owner_dm(registry, handles, record_owner_dm)
}

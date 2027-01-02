//! Loopback gateway peers and listener behavior cases for the Discord feature.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::channel_service::ReplyBot;
use crate::thread_entry::NO_REPLY_NOTICE;
use crate::thread_entry::reply_check::{THREAD_REPLY_ENTRY, check_thread_reply};
use crate::unit_fixtures::long_ago;
use axum::Router;
use axum::extract::State;
use axum::extract::ws::{
  CloseFrame as AxumCloseFrame, Message as AxumMessage, WebSocket, WebSocketUpgrade,
};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::serve::ListenerExt;
use charliebot_compat::http_client::{self, Settings};
use charliebot_compat::ws_client;
use charliebot_core::event_types;
use charliebot_services::Late;
use charliebot_services::turn::TurnContribution;
use charliebot_services::turn::{CheckResult, TurnInput};
use charliebot_store::ChatEvent;
use charliebot_store::compact::CompactValue;
use charliebot_store::metadata::{SessionStatus, UtcDateTime};
use charliebot_store::trigger_files::TriggerStatus;
use futures_util::SinkExt;
use reqwest::Client;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use super::{
  Bot, ConnectionExit, DISCORD, DM_NOTICE, DiscordThreadAdapter, FOLLOW_TRIGGER_PREFIX,
  HeartbeatSchedule, Instant, READ_COMMAND, ThreadAdapter, handle_message_create, is_closed,
  reconnect_backoff_after_drop, run_connection, run_listener_loop,
  run_listener_loop_with_initial_backoff, stop_reason, summon_session_id, thread_name,
};
use crate::driver::ChannelDriver;
use crate::listener_connection::{Backoff, socket_options};
use crate::platforms::discord::discord_client::{DiscordClient, message_content_intent_enabled};
use crate::platforms::discord::driver::DiscordDriver;
use crate::platforms::discord::test_support::{
  ALLOWED_USER, Home, OTHER_USER, TEST_TOKEN, recent_snowflake,
};
use crate::turn_contribution::ChannelTurn;
use charliebot_tasks::archive_scanner;
use charliebot_tasks::session_archive::{self, ArchiveMode};

const GUILD: &str = "900000000000000010";
const PARENT: &str = "900000000000000020";
const THREAD: &str = "900000000000000030";
const MENTION: &str = "900000000000000040";
const BOT_USER: &str = "600000000000000001";
const DM_CHANNEL: &str = "900000000000000050";

/// A Snowflake id `offset` after the current time. The backfill window reads a thread's newest message as its time, so

#[derive(Clone)]
struct GatewayScript {
  interval_ms: u64,
  after_identify: Vec<Value>,
  close_after_identify: Option<u16>,
  acknowledge_heartbeats: bool,
  close_after_heartbeats: Option<(usize, u16)>,
}

struct GatewayState {
  scripts: Mutex<VecDeque<GatewayScript>>,
  connections: AtomicUsize,
  received: Mutex<Vec<Vec<Value>>>,
}

struct Gateway {
  url: String,
  state: Arc<GatewayState>,
  task: JoinHandle<()>,
}

impl Gateway {
  async fn start(scripts: Vec<GatewayScript>) -> Self {
    let state = Arc::new(GatewayState {
      scripts: Mutex::new(VecDeque::new()),
      connections: AtomicUsize::new(0),
      received: Mutex::new(Vec::new()),
    });
    state.scripts.lock().unwrap().extend(scripts);
    let app = Router::new()
      .route("/gateway", get(upgrade_gateway))
      .route("/gateway/", get(upgrade_gateway))
      .with_state(Arc::clone(&state));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let listener = listener.tap_io(|stream| stream.set_nodelay(true).unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Self { url: format!("ws://{address}/gateway"), state, task }
  }

  fn received(&self) -> Vec<Vec<Value>> {
    self.state.received.lock().unwrap().clone()
  }
}

impl Drop for Gateway {
  fn drop(&mut self) {
    self.task.abort();
  }
}

async fn upgrade_gateway(
  State(state): State<Arc<GatewayState>>,
  upgrade: WebSocketUpgrade,
) -> Response {
  let script = state.scripts.lock().unwrap().pop_front().expect("a gateway script is queued");
  upgrade.on_upgrade(move |socket| serve_gateway(socket, state, script)).into_response()
}

async fn serve_gateway(mut socket: WebSocket, state: Arc<GatewayState>, script: GatewayScript) {
  let connection = state.connections.fetch_add(1, Ordering::SeqCst);
  state.received.lock().unwrap().push(Vec::new());
  socket
    .send(AxumMessage::Text(
      json!({"op": 10, "d": {"heartbeat_interval": script.interval_ms}}).to_string().into(),
    ))
    .await
    .unwrap();
  while let Some(Ok(message)) = socket.recv().await {
    match message {
      AxumMessage::Text(text) => {
        let value: Value = serde_json::from_str(&text).unwrap();
        state.received.lock().unwrap()[connection].push(value.clone());
        match value.get("op").and_then(Value::as_u64) {
          Some(2) => {
            for payload in &script.after_identify {
              socket.send(AxumMessage::Text(payload.to_string().into())).await.unwrap();
            }
            if let Some(code) = script.close_after_identify {
              close_gateway(&mut socket, code).await;
              return;
            }
          }
          Some(1) => {
            let heartbeats = state.received.lock().unwrap()[connection]
              .iter()
              .filter(|payload| payload.get("op").and_then(Value::as_u64) == Some(1))
              .count();
            if script.acknowledge_heartbeats {
              socket
                .send(AxumMessage::Text(json!({"op": 11, "d": null}).to_string().into()))
                .await
                .unwrap();
            }
            if let Some((target, code)) = script.close_after_heartbeats
              && heartbeats >= target
            {
              close_gateway(&mut socket, code).await;
              return;
            }
          }
          _ => {}
        }
      }
      AxumMessage::Close(frame) => {
        state.received.lock().unwrap()[connection].push(json!({
          "close_code": frame.as_ref().map(|close| close.code),
        }));
        socket.flush().await.unwrap();
        return;
      }
      AxumMessage::Ping(payload) => socket.send(AxumMessage::Pong(payload)).await.unwrap(),
      AxumMessage::Pong(_) | AxumMessage::Binary(_) => {}
    }
  }
}

async fn close_gateway(socket: &mut WebSocket, code: u16) {
  socket
    .send(AxumMessage::Close(Some(AxumCloseFrame {
      code,
      reason: "synthetic gateway close".into(),
    })))
    .await
    .unwrap();
  tokio::time::timeout(Duration::from_secs(1), async {
    while let Some(Ok(message)) = socket.recv().await {
      if matches!(message, AxumMessage::Close(_)) {
        socket.flush().await.unwrap();
        return;
      }
    }
  })
  .await
  .expect("the client answers the close frame");
}

async fn wait_for(mut condition: impl FnMut() -> bool) {
  tokio::time::timeout(Duration::from_secs(2), async {
    while !condition() {
      tokio::time::sleep(Duration::from_millis(5)).await;
    }
  })
  .await
  .expect("the expected Discord side effect arrives");
}

fn settings() -> Settings {
  Settings { https_proxy: None, no_proxy: Some("127.0.0.1,localhost".to_string()), cert_file: None }
}

fn http_client() -> Client {
  http_client::client(&settings()).unwrap()
}

fn discord_client(home: &Home) -> Arc<DiscordClient> {
  Arc::new(DiscordClient::new(http_client(), home.api.clone(), TEST_TOKEN.to_string()))
}

fn ready(sequence: u64) -> Value {
  json!({"op": 0, "s": sequence, "t": "READY", "d": {"user": {"id": BOT_USER}}})
}

fn message(id: &str, channel: &str) -> Value {
  json!({
    "id": id,
    "guild_id": GUILD,
    "channel_id": channel,
    "author": {"id": ALLOWED_USER, "username": "synthetic-user", "bot": false},
    "type": 0,
    "content": format!("<@{BOT_USER}> plan the release"),
    "timestamp": "2026-08-26T00:00:00Z",
    "mentions": [{"id": BOT_USER}],
  })
}

fn origin(thread_id: &str) -> Value {
  json!({"guild_id": GUILD, "parent_channel_id": PARENT, "thread_id": thread_id})
}

fn thread_message(id: &str, user: &str, bot: bool, content: &str) -> Value {
  json!({
    "id": id,
    "channel_id": THREAD,
    "author": {"id": user, "username": "synthetic-user", "bot": bot},
    "content": content,
    "type": 0,
    "timestamp": "2026-08-26T00:00:01Z",
  })
}

fn configure_gateway(home: &Home, gateway: &Gateway, flags: u64) {
  let mut fake = home.fake();
  fake.application = json!({"id": BOT_USER, "flags": flags});
  fake.guilds = json!([]);
  fake.gateway_url = Some(gateway.url.clone());
}

async fn run_one_connection(home: &Home, gateway: &Gateway) -> anyhow::Result<ConnectionExit> {
  let (sender, receiver) = ws_client::connect(&gateway.url, &socket_options(), &settings()).await?;
  let result = run_connection(
    &sender,
    receiver,
    TEST_TOKEN,
    &home.handles,
    discord_client(home),
    &mut Default::default(),
  )
  .await;
  let close_result = sender.close().await;
  if let Err(error) = close_result
    && !is_closed(&error)
  {
    return Err(error.into());
  }
  result
}

#[tokio::test]
async fn test_identify_carries_token_and_intents() {
  let home = Home::new(true).await;
  let gateway = Gateway::start(vec![GatewayScript {
    interval_ms: 60_000,
    after_identify: Vec::new(),
    close_after_identify: Some(4004),
    acknowledge_heartbeats: false,
    close_after_heartbeats: None,
  }])
  .await;
  configure_gateway(&home, &gateway, 1 << 18);
  assert!(matches!(
    run_one_connection(&home, &gateway).await.unwrap(),
    ConnectionExit::Stopped { code: 4004 }
  ));
  let identify = &gateway.received()[0][0];
  assert_eq!(identify["op"], 2);
  assert_eq!(identify["d"]["token"], TEST_TOKEN);
  assert_eq!(identify["d"]["intents"], 37377);
  assert_eq!(identify["d"]["properties"]["browser"], "charlie-bot");
  assert_eq!(identify["d"]["properties"]["device"], "charlie-bot");
}

/// The heartbeat timer runs on the paused clock and fires when the test advances it, after the client's answer to a
/// server heartbeat request has shown that it read the sequenced dispatch before. No beat then waits for an ack that
/// has a time limit.
#[tokio::test]
async fn test_heartbeat_carries_the_last_seq() {
  let home = Home::new(true).await;
  let interval = Duration::from_secs(3600);
  let gateway = Gateway::start(vec![GatewayScript {
    interval_ms: interval.as_millis() as u64,
    after_identify: vec![ready(7), json!({"op": 1})],
    close_after_identify: None,
    acknowledge_heartbeats: false,
    close_after_heartbeats: Some((2, 4004)),
  }])
  .await;
  configure_gateway(&home, &gateway, 1 << 18);
  let heartbeats = || -> Vec<Value> {
    let received = gateway.received();
    received.first().into_iter().flatten().filter(|payload| payload["op"] == 1).cloned().collect()
  };
  let (sender, receiver) =
    ws_client::connect(&gateway.url, &socket_options(), &settings()).await.unwrap();
  tokio::time::pause();
  // A running blocking task keeps the paused clock from advancing by itself while the sockets are idle.
  let (release, held) = std::sync::mpsc::channel::<()>();
  let clock_hold = tokio::task::spawn_blocking(move || held.recv_timeout(Duration::from_secs(4)));
  let mut retry = Default::default();
  let connection =
    run_connection(&sender, receiver, TEST_TOKEN, &home.handles, discord_client(&home), &mut retry);
  let advance = async {
    let started = std::time::Instant::now();
    while heartbeats().is_empty() {
      assert!(
        started.elapsed() < Duration::from_secs(2),
        "the client answers the server heartbeat"
      );
      tokio::task::yield_now().await;
    }
    tokio::time::advance(interval).await;
  };

  let (exit, ()) = tokio::join!(connection, advance);

  drop(release);
  let _ = clock_hold.await.unwrap();
  assert!(matches!(exit.unwrap(), ConnectionExit::Stopped { code: 4004 }));
  assert_eq!(heartbeats(), vec![json!({"op": 1, "d": 7}); 2]);
}

#[test]
fn acknowledged_heartbeats_keep_beating_one_interval_apart() {
  let interval = Duration::from_millis(15);
  let first_deadline = Instant::now();
  let mut heartbeat = HeartbeatSchedule::new(interval, first_deadline);
  let mut deadline = first_deadline;
  for _ in 0..3 {
    assert_eq!(heartbeat.deadline(), deadline);
    assert!(heartbeat.begin());
    heartbeat.sent_at(deadline);
    heartbeat.acknowledge();
    deadline += interval;
  }
  assert_eq!(heartbeat.deadline(), deadline);
  assert!(heartbeat.begin());
  heartbeat.sent_at(deadline);
  assert!(!heartbeat.begin());
}

#[tokio::test]
async fn test_server_op1_is_answered_at_once() {
  let home = Home::new(true).await;
  let mut script = GatewayScript {
    interval_ms: 60_000,
    after_identify: vec![ready(7), json!({"op": 1})],
    close_after_identify: None,
    acknowledge_heartbeats: false,
    close_after_heartbeats: None,
  };
  script.interval_ms = 3_600_000;
  script.acknowledge_heartbeats = true;
  script.close_after_heartbeats = Some((1, 4004));
  let gateway = Gateway::start(vec![script]).await;
  configure_gateway(&home, &gateway, 1 << 18);
  assert!(matches!(
    run_one_connection(&home, &gateway).await.unwrap(),
    ConnectionExit::Stopped { code: 4004 }
  ));
  let received = gateway.received();
  assert!(received[0].iter().any(|payload| payload == &json!({"op": 1, "d": 7})));
}

#[tokio::test]
async fn test_missing_ack_closes_and_reconnects() {
  let home = Home::new(true).await;
  let mut missed = GatewayScript {
    interval_ms: 60_000,
    after_identify: vec![ready(2)],
    close_after_identify: None,
    acknowledge_heartbeats: false,
    close_after_heartbeats: None,
  };
  missed.interval_ms = 10;
  let stop = GatewayScript {
    interval_ms: 60_000,
    after_identify: Vec::new(),
    close_after_identify: Some(4004),
    acknowledge_heartbeats: false,
    close_after_heartbeats: None,
  };
  let gateway = Gateway::start(vec![missed, stop]).await;
  configure_gateway(&home, &gateway, 1 << 18);
  tokio::time::timeout(
    Duration::from_secs(4),
    run_listener_loop_with_initial_backoff(
      Arc::clone(&home.handles),
      discord_client(&home),
      TEST_TOKEN.to_string(),
      settings(),
      Duration::ZERO,
    ),
  )
  .await
  .unwrap()
  .unwrap();
  let received = gateway.received();
  assert_eq!(received.len(), 2);
  assert!(received[0].iter().any(|payload| payload["op"] == 1));
  assert!(received[0].iter().any(|payload| payload["close_code"] == 4000));
  assert!(received.iter().all(|connection| connection[0]["op"] == 2));
}

async fn assert_gateway_op_ends_connection_and_reconnects(op: u64) {
  let initial_backoff = Duration::from_secs(1);
  let mut ready = Backoff::at_delay(initial_backoff, Duration::from_secs(32));
  reconnect_backoff_after_drop(&mut ready, true);
  assert_eq!(ready.delay(), initial_backoff, "READY resets the reconnect backoff");
  let mut idle = Backoff::at_delay(initial_backoff, Duration::from_secs(32));
  reconnect_backoff_after_drop(&mut idle, false);
  assert_eq!(idle.delay(), Duration::from_secs(32));

  let home = Home::new(true).await;
  let first = GatewayScript {
    interval_ms: 60_000,
    after_identify: vec![json!({"op": op})],
    close_after_identify: None,
    acknowledge_heartbeats: false,
    close_after_heartbeats: None,
  };
  let second = GatewayScript {
    interval_ms: 60_000,
    after_identify: Vec::new(),
    close_after_identify: Some(4004),
    acknowledge_heartbeats: false,
    close_after_heartbeats: None,
  };
  let gateway = Gateway::start(vec![first, second]).await;
  configure_gateway(&home, &gateway, 1 << 18);
  tokio::time::timeout(
    Duration::from_secs(4),
    run_listener_loop_with_initial_backoff(
      Arc::clone(&home.handles),
      discord_client(&home),
      TEST_TOKEN.to_string(),
      settings(),
      Duration::ZERO,
    ),
  )
  .await
  .unwrap()
  .unwrap();
  let received = gateway.received();
  assert_eq!(received.len(), 2, "gateway op {op} reconnects");
  assert!(received.iter().all(|connection| connection[0]["op"] == 2));
}

#[tokio::test]
async fn test_op7_ends_the_connection_and_reconnects() {
  assert_gateway_op_ends_connection_and_reconnects(7).await;
}

#[tokio::test]
async fn test_op9_ends_the_connection_and_reconnects() {
  assert_gateway_op_ends_connection_and_reconnects(9).await;
}

#[tokio::test]
async fn test_stop_close_code_stops_without_reconnecting() {
  let code = 4004;
  let home = Home::new(true).await;
  let gateway = Gateway::start(vec![GatewayScript {
    interval_ms: 60_000,
    after_identify: Vec::new(),
    close_after_identify: Some(code),
    acknowledge_heartbeats: false,
    close_after_heartbeats: None,
  }])
  .await;
  configure_gateway(&home, &gateway, 1 << 18);
  tokio::time::timeout(
    Duration::from_secs(2),
    run_listener_loop(
      Arc::clone(&home.handles),
      discord_client(&home),
      TEST_TOKEN.to_string(),
      settings(),
    ),
  )
  .await
  .unwrap()
  .unwrap();
  assert_eq!(gateway.state.connections.load(Ordering::SeqCst), 1);
  assert!(stop_reason(code).is_some());
}

#[test]
fn test_stop_close_codes_are_recognized() {
  for code in [4004, 4010, 4011, 4012, 4013, 4014] {
    assert!(stop_reason(code).is_some(), "close code {code}");
  }
}

#[test]
fn a_thread_session_id_is_the_namespaced_uuid_of_its_guild_and_thread() {
  assert_eq!(summon_session_id(GUILD, THREAD), "caa093b4-f2e6-5bf1-86ea-b9b347285993");
}

#[tokio::test]
async fn test_ready_runs_the_backfill_per_connection() {
  let home = Home::new(true).await;
  let mut script = GatewayScript {
    interval_ms: 60_000,
    after_identify: vec![ready(2)],
    close_after_identify: None,
    acknowledge_heartbeats: false,
    close_after_heartbeats: None,
  };
  script.close_after_identify = Some(4004);
  let gateway = Gateway::start(vec![script]).await;
  configure_gateway(&home, &gateway, 1 << 18);
  let sid = summon_session_id(GUILD, THREAD);
  home.thread_session(&sid, origin(THREAD), Some("500000000000000000")).await;
  let recent = recent_snowflake(1);
  home.fake().channels.insert(
    THREAD.to_string(),
    vec![thread_message(&recent, ALLOWED_USER, false, "synthetic follow")],
  );
  tokio::time::timeout(
    Duration::from_secs(2),
    run_listener_loop(
      Arc::clone(&home.handles),
      discord_client(&home),
      TEST_TOKEN.to_string(),
      settings(),
    ),
  )
  .await
  .unwrap()
  .unwrap();
  let manager = home.handles.triggers.clone();
  assert!(manager.list_triggers(&sid).await.unwrap().iter().any(|trigger| {
    trigger.status == TriggerStatus::Pending && trigger.message == "discord-thread-follow"
  }));
}

#[tokio::test]
async fn test_message_create_reaches_the_handler_and_survives_its_errors() {
  let home = Home::new(true).await;
  let failed = json!({
    "id": "900000000000000060", "guild_id": GUILD, "channel_id": "900000000000000061",
    "author": {"id": ALLOWED_USER}, "type": 0, "content": "<@600000000000000001> ignored",
    "mentions": [{"id": BOT_USER}],
  });
  let dm = json!({
    "id": "900000000000000062", "channel_id": DM_CHANNEL, "author": {"id": ALLOWED_USER}, "type": 0,
    "content": "<@600000000000000001> hello", "mentions": [{"id": BOT_USER}],
  });
  let mut script = GatewayScript {
    interval_ms: 60_000,
    after_identify: vec![
      ready(2),
      json!({"op": 0, "s": 3, "t": "MESSAGE_CREATE", "d": failed}),
      json!({"op": 0, "s": 4, "t": "MESSAGE_CREATE", "d": dm}),
    ],
    close_after_identify: None,
    acknowledge_heartbeats: false,
    close_after_heartbeats: None,
  };
  script.close_after_identify = Some(4004);
  let gateway = Gateway::start(vec![script]).await;
  configure_gateway(&home, &gateway, 1 << 18);
  tokio::time::timeout(
    Duration::from_secs(2),
    run_listener_loop(
      Arc::clone(&home.handles),
      discord_client(&home),
      TEST_TOKEN.to_string(),
      settings(),
    ),
  )
  .await
  .unwrap()
  .unwrap();
  assert!(
    home
      .fake()
      .posts
      .iter()
      .any(|(channel, content)| channel == DM_CHANNEL && content == DM_NOTICE)
  );
}

#[tokio::test]
async fn test_preflight_intent_off_returns_before_connecting() {
  let home = Home::new(true).await;
  let gateway = Gateway::start(vec![GatewayScript {
    interval_ms: 60_000,
    after_identify: Vec::new(),
    close_after_identify: None,
    acknowledge_heartbeats: false,
    close_after_heartbeats: None,
  }])
  .await;
  configure_gateway(&home, &gateway, 0);
  tokio::time::timeout(
    Duration::from_secs(1),
    run_listener_loop(
      Arc::clone(&home.handles),
      discord_client(&home),
      TEST_TOKEN.to_string(),
      settings(),
    ),
  )
  .await
  .unwrap()
  .unwrap();
  assert_eq!(gateway.state.connections.load(Ordering::SeqCst), 0);
  assert!(!message_content_intent_enabled(0));
}

#[tokio::test]
async fn test_preflight_logs_missing_permission_names_and_keeps_running() {
  let home = Home::new(true).await;
  let gateway = Gateway::start(vec![GatewayScript {
    interval_ms: 60_000,
    after_identify: Vec::new(),
    close_after_identify: Some(4004),
    acknowledge_heartbeats: false,
    close_after_heartbeats: None,
  }])
  .await;
  configure_gateway(&home, &gateway, 1 << 18);
  let permissions = crate::platforms::discord::discord_client::REQUIRED_PERMISSIONS
    .iter()
    .filter(|(name, _)| *name != "ADD_REACTIONS")
    .fold(0_u64, |bits, (_, bit)| bits | bit);
  home.fake().guilds =
    json!([{"id": GUILD, "name": "synthetic-guild", "permissions": permissions.to_string()}]);
  tokio::time::timeout(
    Duration::from_secs(2),
    run_listener_loop(
      Arc::clone(&home.handles),
      discord_client(&home),
      TEST_TOKEN.to_string(),
      settings(),
    ),
  )
  .await
  .unwrap()
  .unwrap();
  assert_eq!(gateway.state.connections.load(Ordering::SeqCst), 1);
  assert_eq!(
    crate::platforms::discord::discord_client::missing_permissions(permissions),
    ["ADD_REACTIONS"]
  );
}

#[tokio::test]
async fn test_text_channel_summon_starts_thread_and_session() {
  let home = Home::new(true).await;
  home
    .fake()
    .channel_objects
    .insert(PARENT.to_string(), json!({"id": PARENT, "type": 0, "name": "general"}));
  let sid = handle_message_create(
    &message(MENTION, PARENT),
    &home.handles,
    discord_client(&home),
    BOT_USER,
  )
  .await
  .unwrap()
  .unwrap();
  wait_for(|| home.fake().calls.iter().any(|call| call.contains("/reactions/"))).await;
  let meta = home.features.store.get_session(&sid).await.unwrap().unwrap();
  assert_eq!(sid, summon_session_id(GUILD, "900000000000000003"));
  assert_eq!(meta.extra["discord_origin"], origin("900000000000000003"));
  assert_eq!(meta.group.as_deref(), Some("Discord #general"));
  let events = home
    .features
    .store
    .load_chat_events_sync(&sid)
    .unwrap()
    .iter()
    .map(ChatEvent::to_value)
    .collect::<Vec<_>>();
  let summon = events.iter().find(|event| event["type"] == event_types::AGENT_MESSAGE).unwrap();
  assert_eq!(summon["content"], format!("<@{BOT_USER}> plan the release"));
  assert_eq!(
    summon["discord"],
    json!({
      "guild_id": GUILD,
      "channel_id": PARENT,
      "thread_id": "900000000000000003",
      "mention_id": MENTION,
      "sender_user_id": ALLOWED_USER,
      "sender_role": "operator",
    })
  );
  let fake = home.fake();
  let calls = &fake.calls;
  assert!(calls.iter().any(|call| call.contains(&format!("/messages/{MENTION}/threads"))));
  assert!(
    calls
      .iter()
      .any(|call| call.contains("PUT /api/v10/channels/") && call.contains("/reactions/"))
  );
  assert_eq!(
    fake.started_threads,
    [(PARENT.to_string(), MENTION.to_string(), "plan the release".to_string())]
  );
}

#[test]
fn test_contract_part_names_the_read_command_and_the_summon_mark() {
  let contract = crate::platforms::discord::thread_contract::thread_contract_part();
  assert!(contract.contains(READ_COMMAND));
  assert!(contract.contains("summon: true"));
  assert!(contract.contains(FOLLOW_TRIGGER_PREFIX));
  assert!(contract.contains("这批新消息已作为本轮的输入送达"));
  assert!(contract.contains("线程里的其余消息用"));
  assert!(contract.contains("--thread <MESSAGE_ID>"));
}

#[test]
fn test_thread_name_keeps_the_thread_name_format() {
  assert_eq!(thread_name("a<@1>b"), "ab");
  assert_eq!(thread_name("<@١٢>x"), "x");
  assert_eq!(thread_name("hi\u{1c}<@1>there"), "hi there");
  assert_eq!(thread_name("<@1> <@!2>"), "CharlieBot");
  assert_eq!(thread_name(&format!("<@1>{}", "é".repeat(90))), "é".repeat(80));
}

#[tokio::test]
async fn test_thread_summon_binds_the_thread_and_labels_from_the_parent() {
  let home = Home::new(true).await;
  home.fake().channel_objects.insert(
    THREAD.to_string(),
    json!({"id": THREAD, "type": 11, "name": "release-thread", "parent_id": PARENT}),
  );
  home
    .fake()
    .channel_objects
    .insert(PARENT.to_string(), json!({"id": PARENT, "type": 0, "name": "general"}));
  let sid = handle_message_create(
    &message(MENTION, THREAD),
    &home.handles,
    discord_client(&home),
    BOT_USER,
  )
  .await
  .unwrap()
  .unwrap();
  assert_eq!(sid, summon_session_id(GUILD, THREAD));
  let meta = home.features.store.get_session(&sid).await.unwrap().unwrap();
  assert_eq!(meta.extra["discord_origin"], origin(THREAD));
  let summon = home
    .features
    .store
    .load_chat_events_sync(&sid)
    .unwrap()
    .iter()
    .map(ChatEvent::to_value)
    .find(|event| event["type"] == event_types::AGENT_MESSAGE)
    .unwrap();
  assert_eq!(summon["discord"]["channel_id"], THREAD);
  assert_eq!(summon["discord"]["thread_id"], THREAD);
  assert!(!home.fake().calls.iter().any(|call| call.contains("/threads")));
}

#[tokio::test]
async fn test_duplicate_summon_reuses_and_keeps_an_archived_session_archived() {
  let home = Home::new(true).await;
  home
    .fake()
    .channel_objects
    .insert(PARENT.to_string(), json!({"id": PARENT, "type": 0, "name": "general"}));
  let client = discord_client(&home);
  let summon = message(MENTION, PARENT);
  let first = handle_message_create(&summon, &home.handles, Arc::clone(&client), BOT_USER)
    .await
    .unwrap()
    .unwrap();
  let second = handle_message_create(&summon, &home.handles, Arc::clone(&client), BOT_USER)
    .await
    .unwrap()
    .unwrap();
  home.features.store.archive_session(&first).await.unwrap();
  let third =
    handle_message_create(&summon, &home.handles, client, BOT_USER).await.unwrap().unwrap();
  assert_eq!(first, second);
  assert_eq!(second, third);
  assert_eq!(
    home.features.store.get_session(&first).await.unwrap().unwrap().status,
    SessionStatus::Archived
  );
  assert_eq!(home.features.store.load_session_metas(None).unwrap().len(), 1);
  assert_eq!(
    home
      .features
      .store
      .load_chat_events_sync(&first)
      .unwrap()
      .iter()
      .filter(|event| event["type"] == event_types::AGENT_MESSAGE)
      .count(),
    1
  );
}

#[tokio::test]
async fn test_concurrent_duplicate_discord_message_create_accepts_one_thread_summon() {
  let home = Home::new(true).await;
  home.fake().channel_objects.insert(
    THREAD.to_string(),
    json!({"id": THREAD, "type": 11, "name": "release-thread", "parent_id": PARENT}),
  );
  home
    .fake()
    .channel_objects
    .insert(PARENT.to_string(), json!({"id": PARENT, "type": 0, "name": "general"}));
  let client = discord_client(&home);
  let summon = message(MENTION, THREAD);
  let (first, second) = tokio::join!(
    handle_message_create(&summon, &home.handles, Arc::clone(&client), BOT_USER),
    handle_message_create(&summon, &home.handles, Arc::clone(&client), BOT_USER),
  );
  let first = first.unwrap().unwrap();
  let second = second.unwrap().unwrap();

  assert_eq!(first, second);
  let events = home.features.store.load_chat_events_sync(&first).unwrap();
  let summons: Vec<_> = events
    .iter()
    .filter(|event| event["type"] == event_types::AGENT_MESSAGE && event.get("discord").is_some())
    .collect();
  assert_eq!(summons.len(), 1);
  assert_eq!(summons[0]["request_id"], format!("discord-mention:{MENTION}"));

  wait_for(|| home.fake().calls.iter().any(|call| call.contains("/reactions/"))).await;
  let fake = home.fake();
  assert_eq!(fake.calls.iter().filter(|call| call.contains("/reactions/")).count(), 1);
  assert!(fake.started_threads.is_empty());
}

#[tokio::test]
async fn test_discord_accepted_post_timeout_retries_with_one_nonce_keyed_post() {
  // The retry delay is the code's own. The small value stands in for the production [1 s, 4 s].
  let _retry_delays = crate::test_support::keyed_post_retry_delays_for_test([Duration::ZERO; 2]);
  let home = Home::new(true).await;
  home
    .fake()
    .channel_objects
    .insert(PARENT.to_string(), json!({"id": PARENT, "type": 0, "name": "general"}));
  let sid = summoned_discord_session(&home).await;
  home.fake().accepted_post_failures_remaining = 1;
  let bot = Bot::new(Arc::clone(&home.handles), home.api.clone());

  let result = bot.post_reply(&sid, "accepted before the response failed").await.unwrap();

  assert_eq!(result["posted"], true);
  let fake = home.fake();
  assert_eq!(fake.posts, [(THREAD.to_string(), "accepted before the response failed".to_string())]);
  assert_eq!(fake.post_bodies.len(), 2);
  assert_eq!(fake.post_bodies[0]["nonce"], fake.post_bodies[1]["nonce"]);
  assert_eq!(fake.post_bodies[0]["enforce_nonce"], true);
  assert_eq!(fake.post_bodies[1]["enforce_nonce"], true);
}

#[tokio::test]
async fn test_existing_bot_content_blocks_a_post_without_nonce_deduplication() {
  let home = Home::new(true).await;
  home
    .fake()
    .channel_objects
    .insert(PARENT.to_string(), json!({"id": PARENT, "type": 0, "name": "general"}));
  let sid = summoned_discord_session(&home).await;
  let text = "the reply already present in the thread";
  home.fake().channels.insert(
    THREAD.to_string(),
    vec![
      summon_message(),
      json!({
        "id": "900000000000000101",
        "channel_id": THREAD,
        "content": text,
        "author": {"id": BOT_USER, "username": "synthetic-bot", "bot": true},
        "type": 0,
        "timestamp": "2099-01-01T00:00:00Z",
      }),
    ],
  );
  let bot = Bot::new(Arc::clone(&home.handles), home.api.clone());

  let result = bot.post_reply(&sid, text).await.unwrap();

  assert_eq!(result["posted"], true);
  assert!(home.fake().posts.is_empty());
}

#[tokio::test]
async fn test_disallowed_user_and_bot_author_create_nothing() {
  let home = Home::new(true).await;
  let client = discord_client(&home);
  let disallowed = json!({
    "id": MENTION, "guild_id": GUILD, "channel_id": PARENT, "author": {"id": OTHER_USER},
    "type": 0, "content": "<@600000000000000001> hi", "mentions": [{"id": BOT_USER}],
  });
  let bot = json!({
    "id": MENTION, "guild_id": GUILD, "channel_id": PARENT, "author": {"id": ALLOWED_USER, "bot": true},
    "type": 0, "content": "<@600000000000000001> hi", "mentions": [{"id": BOT_USER}],
  });
  assert!(
    handle_message_create(&disallowed, &home.handles, Arc::clone(&client), BOT_USER)
      .await
      .unwrap()
      .is_none()
  );
  assert!(handle_message_create(&bot, &home.handles, client, BOT_USER).await.unwrap().is_none());
  assert!(home.fake().calls.is_empty());
  assert!(home.features.store.load_session_metas(None).unwrap().is_empty());
}

#[tokio::test]
async fn test_allowed_dm_mention_gets_the_notice_only() {
  let home = Home::new(true).await;
  let mut payload = message(MENTION, DM_CHANNEL);
  payload.as_object_mut().unwrap().remove("guild_id");
  assert!(
    handle_message_create(&payload, &home.handles, discord_client(&home), BOT_USER)
      .await
      .unwrap()
      .is_none()
  );
  assert_eq!(home.fake().posts, [(DM_CHANNEL.to_string(), DM_NOTICE.to_string())]);
  assert!(home.features.store.load_session_metas(None).unwrap().is_empty());
}

#[tokio::test]
async fn test_unmentioned_message_arms_follow_and_compares_ids_as_integers() {
  let home = Home::new(true).await;
  home.fake().channel_objects.insert(
    THREAD.to_string(),
    json!({"id": THREAD, "type": 11, "name": "release-thread", "parent_id": PARENT}),
  );
  let sid = summon_session_id(GUILD, THREAD);
  home.thread_session(&sid, origin(THREAD), Some("999")).await;
  let recent = recent_snowflake(100);
  home.fake().channels.insert(
    THREAD.to_string(),
    vec![thread_message(&recent, ALLOWED_USER, false, "the follow-up")],
  );
  let mut payload = message(&recent, THREAD);
  payload["mentions"] = json!([]);
  payload["content"] = json!("the follow-up");
  assert_eq!(
    handle_message_create(&payload, &home.handles, discord_client(&home), BOT_USER).await.unwrap(),
    Some(sid.clone())
  );
  let manager = home.handles.triggers.clone();
  let triggers = manager.list_triggers(&sid).await.unwrap();
  let follow = triggers.iter().find(|trigger| trigger.status == TriggerStatus::Pending).unwrap();
  assert_eq!(follow.message, "discord-thread-follow");
}

#[tokio::test]
async fn test_archived_session_skips_an_unmentioned_message() {
  let home = Home::new(true).await;
  home.fake().channel_objects.insert(
    THREAD.to_string(),
    json!({"id": THREAD, "type": 11, "name": "release-thread", "parent_id": PARENT}),
  );
  home
    .fake()
    .channel_objects
    .insert(PARENT.to_string(), json!({"id": PARENT, "type": 0, "name": "general"}));
  let sid = summon_session_id(GUILD, THREAD);
  home.thread_session(&sid, origin(THREAD), None).await;
  home.features.store.archive_session(&sid).await.unwrap();
  let mut payload = message("1000000000000000100", THREAD);
  payload["author"]["id"] = json!(OTHER_USER);
  payload["mentions"] = json!([]);
  payload["content"] = json!("the follow-up");
  assert_eq!(
    handle_message_create(&payload, &home.handles, discord_client(&home), BOT_USER).await.unwrap(),
    None
  );
  assert_eq!(
    home.features.store.get_session(&sid).await.unwrap().unwrap().status,
    SessionStatus::Archived
  );
  let manager = home.handles.triggers.clone();
  assert!(manager.list_triggers(&sid).await.unwrap().is_empty());
}

#[tokio::test]
async fn test_ttl_archived_thread_skips_an_unmentioned_follow_up_and_a_mention_reopens_it_with_the_follow_up()
 {
  // Recent ids: the backfill window reads a thread by its newest message, and a reopen catches up only inside it.
  let follow_id = recent_snowflake(35);
  let mention_id = recent_snowflake(40);
  let home = Home::new(true).await;
  home.fake().channel_objects.insert(
    THREAD.to_string(),
    json!({"id": THREAD, "type": 11, "name": "release-thread", "parent_id": PARENT}),
  );
  home
    .fake()
    .channel_objects
    .insert(PARENT.to_string(), json!({"id": PARENT, "type": 0, "name": "general"}));
  let sid = summon_session_id(GUILD, THREAD);
  home.thread_session(&sid, origin(THREAD), Some("999")).await;
  session_archive::write_fields(&home.features.store, &sid, "ttl", Some(long_ago())).await.unwrap();
  assert_eq!(archive_scanner::scan_once(&home.handles.tasks).await.unwrap(), 1);
  assert_eq!(home.features.store.task_state(&sid).unwrap(), "archived");

  let mut follow = message(&follow_id, THREAD);
  follow["author"]["id"] = json!(OTHER_USER);
  follow["mentions"] = json!([]);
  follow["content"] = json!("the follow-up");
  assert_eq!(
    handle_message_create(&follow, &home.handles, discord_client(&home), BOT_USER).await.unwrap(),
    None
  );
  let manager = home.handles.triggers.clone();
  assert!(manager.list_triggers(&sid).await.unwrap().is_empty());

  home.fake().channels.insert(
    THREAD.to_string(),
    vec![
      thread_message(&follow_id, OTHER_USER, false, "the follow-up"),
      thread_message(&mention_id, ALLOWED_USER, false, "plan the release"),
    ],
  );
  let accepted = handle_message_create(
    &message(&mention_id, THREAD),
    &home.handles,
    discord_client(&home),
    BOT_USER,
  )
  .await
  .unwrap();

  assert_eq!(accepted, Some(sid.clone()));
  assert_eq!(home.features.store.task_state(&sid).unwrap(), "open");
  let meta = home.features.store.get_session(&sid).await.unwrap().unwrap();
  assert_eq!(session_archive::mode_of(&meta).unwrap(), ArchiveMode::Ttl);
  let stored: String = home
    .features
    .store
    .load_chat_events_sync(&sid)
    .unwrap()
    .iter()
    .map(|event| event.to_value().to_string())
    .collect();
  assert!(stored.contains("the follow-up"), "{stored}");

  // The reopening `@` is stored once, as a mention; the follow-up it overtook landed first as a plain arrival.
  let events = home.events(&sid);
  let at = |id: &str| {
    events
      .iter()
      .position(|event| event[DISCORD.name]["message_id"].as_str() == Some(id))
      .unwrap_or_else(|| panic!("{id} is stored: {events:?}"))
  };
  let (follow_at, mention_at) = (at(&follow_id), at(&mention_id));
  assert!(follow_at < mention_at, "the follow-up lands before the @: {events:?}");
  let follow = &events[follow_at];
  assert_eq!(follow[DISCORD.name]["listener_arrival"].as_str(), Some("thread"), "{follow}");
  assert!(follow[DISCORD.name].get("mention_id").is_none(), "{follow}");
  let mentions: Vec<&Value> = events
    .iter()
    .filter(|event| event[DISCORD.name]["message_id"].as_str() == Some(mention_id.as_str()))
    .collect();
  assert_eq!(mentions.len(), 1, "the @ is stored once: {events:?}");
  assert_eq!(
    mentions[0][DISCORD.name]["listener_arrival"].as_str(),
    Some("mention"),
    "{mentions:?}"
  );
  assert_eq!(
    mentions[0][DISCORD.name]["mention_id"].as_str(),
    Some(mention_id.as_str()),
    "{mentions:?}"
  );
  assert_eq!(mentions[0][DISCORD.name]["sender_role"].as_str(), Some("operator"), "{mentions:?}");
}

#[tokio::test]
async fn test_the_reopening_mention_counts_for_the_reply_check_and_its_ack_clears_after_the_reply()
{
  // Recent ids: the backfill window reads a thread by its newest message, and a reopen catches up only inside it.
  let follow_id = recent_snowflake(35);
  let mention_id = recent_snowflake(40);
  let home = Home::new(true).await;
  home.fake().channel_objects.insert(
    THREAD.to_string(),
    json!({"id": THREAD, "type": 11, "name": "release-thread", "parent_id": PARENT}),
  );
  home
    .fake()
    .channel_objects
    .insert(PARENT.to_string(), json!({"id": PARENT, "type": 0, "name": "general"}));
  let sid = summon_session_id(GUILD, THREAD);
  home.thread_session(&sid, origin(THREAD), Some("999")).await;
  session_archive::write_fields(&home.features.store, &sid, "ttl", Some(long_ago())).await.unwrap();
  assert_eq!(archive_scanner::scan_once(&home.handles.tasks).await.unwrap(), 1);

  let mut follow = message(&follow_id, THREAD);
  follow["author"]["id"] = json!(OTHER_USER);
  follow["mentions"] = json!([]);
  follow["content"] = json!("the follow-up");
  assert_eq!(
    handle_message_create(&follow, &home.handles, discord_client(&home), BOT_USER).await.unwrap(),
    None
  );
  home.fake().channels.insert(
    THREAD.to_string(),
    vec![
      thread_message(&follow_id, OTHER_USER, false, "the follow-up"),
      thread_message(&mention_id, ALLOWED_USER, false, "plan the release"),
    ],
  );
  let accepted = handle_message_create(
    &message(&mention_id, THREAD),
    &home.handles,
    discord_client(&home),
    BOT_USER,
  )
  .await
  .unwrap();
  assert_eq!(accepted, Some(sid.clone()));

  // The round claims the catch-up's arrivals, the `@` among them.
  let events = home.events(&sid);
  let event_id = |id: &str| {
    events
      .iter()
      .find(|event| event[DISCORD.name]["message_id"].as_str() == Some(id))
      .and_then(|event| event["id"].as_str())
      .expect("the message is stored")
      .to_string()
  };
  let (follow_event, mention_event) = (event_id(&follow_id), event_id(&mention_id));
  home.launch_run(
    &sid,
    "run-reopen",
    &[&follow_event, &mention_event],
    &UtcDateTime::now().to_str(),
  );
  let check = |home: &Home| {
    let turn = charliebot_tasks::session_turn::current_turn(&home.features, &sid).unwrap();
    let input = TurnInput {
      session_id: sid.clone(),
      run_id: "run-reopen".to_string(),
      colleague_read_only: false,
      parent_approved: false,
      exit_code: 0,
      continuation_failed: false,
      status: Value::Null,
      status_checked_at: None,
      status_checks: true,
      last_input_provenance: None,
      turn,
    };
    check_thread_reply(&DISCORD, &input).unwrap()
  };
  assert!(
    matches!(check(&home), CheckResult::Block(_)),
    "the reopening @ is the turn's summon the reply check counts"
  );

  let bot = Bot::new(Arc::clone(&home.handles), home.api.clone());
  let posted = bot.post_reply(&sid, "the answer").await.unwrap();
  assert_eq!(posted["posted"], json!(true));
  wait_for(|| {
    home.fake().calls.iter().any(|call| {
      call.starts_with("DELETE") && call.contains("reactions") && call.contains(&mention_id)
    })
  })
  .await;
  assert!(matches!(check(&home), CheckResult::Pass), "the reply answers the @");
}

#[tokio::test]
async fn test_read_thread_pages_two_calls_and_keeps_bot_messages() {
  let home = Home::new(true).await;
  let humans: Vec<Value> = (0..101)
    .map(|index| {
      thread_message(&format!("500000000000000{index:03}"), ALLOWED_USER, false, "human")
    })
    .collect();
  let mut messages = humans.clone();
  messages.push(thread_message("500000000000000500", OTHER_USER, true, "noise"));
  messages.sort_by_key(|message| {
    crate::platforms::discord::discord_client::snowflake_key(message["id"].as_str().unwrap())
  });
  home.fake().channels.insert(THREAD.to_string(), messages);
  let adapter = DiscordThreadAdapter::with_client(
    Bot::new(Arc::clone(&home.handles), home.api.clone()),
    (*discord_client(&home)).clone(),
  );
  let config = home.features.config.get().unwrap();
  let messages = adapter.read_thread(&origin(THREAD), &config).await.unwrap();
  assert_eq!(messages.len(), 102);
  assert_eq!(messages.iter().filter(|message| message.bot_id.is_some()).count(), 1);
  {
    let fake = home.fake();
    let calls = &fake.calls;
    assert_eq!(calls.iter().filter(|call| call.contains("/messages?")).count(), 2);
  }

  let all = adapter.read_thread(&origin(THREAD), &config).await.unwrap();
  let bot_post =
    all.iter().find(|message| message.id == "500000000000000500").expect("the bot's post is read");
  assert_eq!(
    bot_post.bot_id.as_deref(),
    Some(OTHER_USER),
    "a bot author's post carries the bot marker"
  );
  assert!(
    all
      .iter()
      .filter(|message| message.id != "500000000000000500")
      .all(|message| message.bot_id.is_none())
  );
}

/// A thread listing that already holds its starter answers it once, with no read of the starter in the parent channel.
#[tokio::test]
async fn test_read_for_reply_keeps_a_listed_starter_once_without_a_parent_read() {
  let home = Home::new(true).await;
  home
    .fake()
    .channels
    .insert(THREAD.to_string(), vec![thread_message(THREAD, ALLOWED_USER, false, "starter")]);
  let adapter = DiscordThreadAdapter::with_client(
    Bot::new(Arc::clone(&home.handles), home.api.clone()),
    (*discord_client(&home)).clone(),
  );
  let config = home.features.config.get().unwrap();

  let messages = adapter.read_for_reply(&origin(THREAD), &config).await.unwrap();

  assert_eq!(messages.iter().filter(|message| message.id == THREAD).count(), 1);
  let starter_read = format!("GET /api/v10/channels/{PARENT}/messages/{THREAD}");
  assert_eq!(home.fake().calls.iter().filter(|call| **call == starter_read).count(), 0);
}

async fn discord_session(home: &Home) -> String {
  let sid = summon_session_id(GUILD, THREAD);
  home.thread_session(&sid, origin(THREAD), None).await;
  sid
}

/// The summon `MENTION` from an allowed account, as the thread holds it.
fn summon_message() -> Value {
  json!({
    "id": MENTION,
    "channel_id": THREAD,
    "content": "summon",
    "author": {"id": ALLOWED_USER, "username": "synthetic-user"},
    "timestamp": "2099-01-01T00:00:00Z",
    "type": 0,
  })
}

/// A session the summon `MENTION` made in the thread. The summon is stored and the thread holds it, so the reply gate
/// reads its answered message from the session.
async fn summoned_discord_session(home: &Home) -> String {
  let sid = discord_session(home).await;
  let summon = json!({
    "type": event_types::AGENT_MESSAGE,
    "content": DISCORD.summon_line,
    "discord": {"guild_id": GUILD, "channel_id": THREAD, "thread_id": THREAD, "mention_id": MENTION},
  });
  crate::test_support::store_claimed_summon(&home.features, &sid, summon, "summon-run").await;
  home.fake().channels.insert(THREAD.to_string(), vec![summon_message()]);
  sid
}

#[tokio::test]
async fn test_post_reply_posts_a_published_url_byte_identical() {
  let home = Home::new(true).await;
  home
    .fake()
    .channel_objects
    .insert(PARENT.to_string(), json!({"id": PARENT, "type": 0, "name": "general"}));
  let sid = summoned_discord_session(&home).await;
  let text = "see https://example.test/Ab3dEf6hIj8kLm1nOp2q/page.html for details";
  let bot = Bot::new(Arc::clone(&home.handles), home.api.clone());
  let readback = bot.post_reply(&sid, text).await.unwrap();
  assert_eq!(readback["text"], text);
  assert_eq!(home.fake().posts[0], (THREAD.to_string(), text.to_string()));
}

#[tokio::test]
async fn test_post_reply_names_an_application_route_link_for_the_operator() {
  let home = Home::new(true).await;
  home
    .fake()
    .channel_objects
    .insert(PARENT.to_string(), json!({"id": PARENT, "type": 0, "name": "general"}));
  let sid = summoned_discord_session(&home).await;
  let port = home.features.config.get().unwrap().server.port;
  let url = format!("http://127.0.0.1:{port}/diff");
  let bot = Bot::new(Arc::clone(&home.handles), home.api.clone());
  let readback = bot.post_reply(&sid, &format!("open {url}")).await.unwrap();
  assert!(readback["operator_only_note"].as_str().unwrap().contains(&url));
}

#[tokio::test]
async fn test_post_reply_refuses_422_and_posts_nothing_on_a_file_server_link() {
  let home = Home::new(true).await;
  let sid = discord_session(&home).await;
  let bot = Bot::new(Arc::clone(&home.handles), home.api.clone());
  for link in [
    "http://localhost:18650/absolute_filepath/home/u/artifacts/page.html",
    "https://charliebot.example/absolute_filepath/home/u/artifacts/page.html",
    "https://charliebot.example/absolute_filepath/home/u/caf%C3%A9/page.html?q=1#frag",
  ] {
    let error = bot.post_reply(&sid, &format!("see {link} for details")).await.unwrap_err();
    assert_eq!(error.status.as_u16(), 422);
    assert!(error.to_string().contains(link));
    assert!(error.to_string().contains("charliebot publish"));
  }
  assert!(home.fake().posts.is_empty());
  assert!(
    home
      .features
      .store
      .load_chat_events_sync(&sid)
      .unwrap()
      .iter()
      .all(|event| event.get("type").and_then(CompactValue::as_str)
        != Some(crate::platforms::discord::event_types::DISCORD_REPLY))
  );
}

#[test]
fn test_thread_check_blocks_a_summon_round_without_a_reply_then_notices_the_second_miss() {
  let block =
    json!({"guild_id": GUILD, "channel_id": PARENT, "thread_id": THREAD, "mention_id": MENTION});
  let summon = json!({"type": event_types::AGENT_MESSAGE, "id": "summon-1", "timestamp": "2026-01-01T00:00:01Z",
    "content": DISCORD.summon_line, "discord": block, "received_at": "2026-01-01T00:00:01Z"});
  let mut input = TurnInput {
    session_id: "discord-session".to_string(),
    run_id: "synthetic-run".to_string(),
    colleague_read_only: false,
    parent_approved: false,
    exit_code: 0,
    continuation_failed: false,
    status: Value::Null,
    status_checked_at: None,
    status_checks: true,
    last_input_provenance: None,
    turn: vec![summon],
  };
  let first = check_thread_reply(&DISCORD, &input).unwrap();
  assert!(matches!(first, CheckResult::Block(_)), "{first:?}");

  input.turn.push(json!({"type": event_types::TURN_HOOKS, "id": "record-1",
    "results": [{"name": THREAD_REPLY_ENTRY, "result": "block", "reason": "r"}]}));
  assert_eq!(
    check_thread_reply(&DISCORD, &input).unwrap(),
    CheckResult::Notice(NO_REPLY_NOTICE.to_string())
  );
}

#[tokio::test]
async fn test_applies_to_turn_claims_only_a_discord_thread_session() {
  let home = Home::new(true).await;
  let handles = Late::default();
  handles.set(Arc::clone(&home.handles));
  let sid = discord_session(&home).await;
  let meta = home.features.store.get_session(&sid).await.unwrap().unwrap();
  assert!(
    ChannelTurn::<DiscordDriver>::new(handles.clone())
      .applies_to_turn(&home.features, &meta)
      .unwrap()
  );

  let plain = home.plain_session("plain-session").await.id;
  let plain_meta = home.features.store.get_session(&plain).await.unwrap().unwrap();
  assert!(
    !ChannelTurn::<DiscordDriver>::new(handles.clone())
      .applies_to_turn(&home.features, &plain_meta)
      .unwrap()
  );
}

#[test]
fn the_discord_platform_name_is_a_thread_platform_key() {
  // The platform name is a thread-platform key.
  assert!(event_types::THREAD_PLATFORM_KEYS.contains(&DISCORD.name));
}

#[tokio::test]
async fn a_reopened_session_with_no_discord_place_reads_no_credential() {
  // No bot token is configured, and the session listens to no Discord place: the reopen has nothing to catch up.
  let home = Home::new(false).await;
  let plain = home.plain_session("plain-reopened").await.id;

  <DiscordDriver as ChannelDriver>::session_reopened(
    Arc::clone(&home.handles),
    &plain,
    "unarchive",
  )
  .await
  .expect("a session with no Discord place does not need the bot token");
  assert!(home.fake().calls.is_empty(), "the reopen makes no Discord request for it");
}

#[tokio::test]
async fn a_reopened_session_with_a_discord_place_fails_loudly_without_a_token() {
  let home = Home::new(false).await;
  let sid = discord_session(&home).await;

  let error = <DiscordDriver as ChannelDriver>::session_reopened(
    Arc::clone(&home.handles),
    &sid,
    "unarchive",
  )
  .await
  .expect_err("a session that listens to a Discord place cannot catch up without the bot token");
  assert!(error.to_string().contains("bot_token"), "the error names the missing token: {error}");
}

#[tokio::test]
async fn one_request_id_posts_once_in_each_discord_thread_it_is_sent_to() {
  const OTHER: &str = "900000000000000031";
  let home = Home::new(true).await;
  home
    .fake()
    .channel_objects
    .insert(PARENT.to_string(), json!({"id": PARENT, "type": 0, "name": "general"}));
  let sid = discord_session(&home).await;
  for thread in [THREAD, OTHER] {
    let key = (DISCORD.listener.key_of)(&origin(thread)).expect("the origin names a place");
    let read_points = [(thread.to_string(), thread.to_string())].into();
    home.listen(&DISCORD, &key, &sid, "thread", read_points).await;
  }
  for thread in [THREAD, OTHER] {
    let root = json!({"id": thread, "channel_id": thread, "content": "root",
      "author": {"id": ALLOWED_USER, "username": "synthetic-user"},
      "timestamp": "2099-01-01T00:00:00Z", "type": 0});
    home.fake().channels.insert(thread.to_string(), vec![root]);
  }
  let bot = Bot::new(Arc::clone(&home.handles), home.api.clone());
  let send = async |thread: &str| {
    bot
      .post_reply_with_caller_context(
        &sid,
        "the answer",
        Some(thread),
        Some("reply-run"),
        None,
        None,
        None,
      )
      .await
      .unwrap()
  };

  send(THREAD).await;
  let check = crate::thread_entry::check_reply_to_thread(
    &bot.adapter(),
    &home.handles,
    &sid,
    "the answer",
    Some(OTHER),
    None,
    Some("reply-run"),
  )
  .await
  .unwrap();
  assert_eq!(check.get("posted"), None, "{check}");
  send(OTHER).await;
  send(THREAD).await;

  let threads: Vec<String> = home.fake().posts.iter().map(|post| post.0.clone()).collect();
  assert_eq!(threads, [THREAD, OTHER]);
}

/// A reply whose language differs from the thread's is held (422 `wrong_language`) and posts nothing; the same reply
/// with `keep_language` posts, its reason on the stored event.
#[tokio::test]
async fn a_reply_in_another_language_is_held_and_keep_language_posts() {
  let home = Home::new(true).await;
  home
    .fake()
    .channel_objects
    .insert(PARENT.to_string(), json!({"id": PARENT, "type": 0, "name": "general"}));
  let sid = summon_session_id(GUILD, THREAD);
  home.thread_session(&sid, origin(THREAD), Some("900000000000000041")).await;
  let summon = json!({
    "type": event_types::AGENT_MESSAGE,
    "content": DISCORD.summon_line,
    "discord": {"guild_id": GUILD, "channel_id": THREAD, "thread_id": THREAD, "mention_id": MENTION},
  });
  crate::test_support::store_claimed_summon(&home.features, &sid, summon, "summon-run").await;
  home.fake().channels.insert(
    THREAD.to_string(),
    vec![
      summon_message(),
      thread_message(
        "900000000000000041",
        ALLOWED_USER,
        false,
        "please check the deploy status for me",
      ),
    ],
  );
  let bot = Bot::new(Arc::clone(&home.handles), home.api.clone());
  let reply = "部署已经完成，所有检查都通过了，请查收。";

  let held = bot
    .post_reply_with_caller_context(&sid, reply, None, None, None, None, None)
    .await
    .unwrap_err();
  assert_eq!(held.status.as_u16(), 422);
  let crate::thread_entry::ThreadDetail::Structured(detail) = &held.detail else {
    panic!("the hold names its code: {held}")
  };
  assert_eq!(detail["error"], "wrong_language");
  assert_eq!(detail["expected"], "en");
  assert!(home.fake().posts.is_empty(), "no reply reaches Discord");

  bot
    .post_reply_with_caller_context(
      &sid,
      reply,
      None,
      None,
      None,
      None,
      Some("the operator reads both languages"),
    )
    .await
    .expect("--keep-language posts the reply as written");
  assert_eq!(home.fake().posts.len(), 1);
}

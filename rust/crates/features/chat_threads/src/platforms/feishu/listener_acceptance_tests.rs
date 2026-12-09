//! The acceptance cases of a Feishu listened place: a whole group, a topic, the session's own posts, an `@` in a group, the
//! backfill window at connect, the batch wake, a bot's post under the turn rule, and the attach of a link. Each case feeds
//! the listener the `im.message.receive_v1` event the long connection delivers (`event::classify`, then
//! `listener_intake::route_inbound`), and the Open API answers the stub serves. Create times that the backfill window reads are
//! the current time (`recent_millis`); an old topic's composite is a fixed 2023 time, which the window does not reach.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::listener::arrival::home_of;
use crate::listener::attach::attach;
use crate::listener::own_post;
use crate::listener::reply::stored_message_id;
use crate::listener::turn;
use crate::thread_base::ThreadAdapter;
use crate::thread_entry::follow_wake_label;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use charliebot_compat::http_client;
use charliebot_core::run_token::RunTokenClaims;
use charliebot_registry::caller::CallerIdentity;
use charliebot_registry::colleague_gate::refuse_colleague_work;
use charliebot_store::listener_files::{self, ListenerFile};
use charliebot_store::metadata::{TaskProfile, UtcDateTime};
use charliebot_store::trigger_files::TriggerStatus;
use charliebot_store::{CreateTask, TaskCaller};
use charliebot_triggers::triggers::TriggerManager;
use serde_json::{Map, Value, json};
use tower::ServiceExt;

use crate::platforms::feishu::adapter::{Bot, FeishuThreadAdapter};
use crate::platforms::feishu::api_base::ApiEndpoint;
use crate::platforms::feishu::client::FeishuClient;
use crate::platforms::feishu::event::{self, RECEIVE_EVENT};
use crate::platforms::feishu::listener_intake::{backfill_on_connect, route_inbound};
use crate::platforms::feishu::test_support::{Answer, Home, Stub, TEST_BACKEND, serve};
use crate::platforms::feishu::thread_contract::FEISHU;

const TENANT: &str = "tk_synthetic";
const CHAT: &str = "oc_synthetic_room";
/// The bot's open_id, which a mention in the event names.
const BOT_OPEN: &str = "ou_synthetic_bot";
const MEMBER: &str = "ou_synthetic_member";
const COLLEAGUE: &str = "ou_synthetic_stranger";
/// An alert app that posts into the places.
const ALERT_APP: &str = "cli_synthetic_alert";
/// The root and thread of a topic that a session listens to.
const ROOT: &str = "om_synthetic_root";
const TOPIC_THREAD: &str = "omt_synthetic_topic";
/// The root and thread of a topic with recent messages, which a session listens to for the backfill.
const RECENT_ROOT: &str = "om_synthetic_recent";
const RECENT_THREAD: &str = "omt_synthetic_recent";
/// The root and thread of a topic with only old messages, which a session listens to for the backfill.
const OLD_ROOT: &str = "om_synthetic_old";
const OLD_THREAD: &str = "omt_synthetic_old";
/// The listener file key of the whole group.
const GROUP_KEY: &str = "tk_synthetic-oc_synthetic_room";
/// A composite id from 2023: older than the backfill window.
const OLD_COMPOSITE: &str = "1700000000000-om_synthetic_root";

/// The current time in milliseconds plus `offset`, as Feishu's create time, which the window reads as recent.
fn recent_millis(offset: u64) -> String {
  let now = UtcDateTime::now().into_inner().unix_timestamp_nanos() / 1_000_000;
  (now as u64 + offset).to_string()
}

/// A group message's fields as Feishu's event carries them. It is a topic's reply when `topic` names its root and thread,
/// and it `@`s the bot when `at_bot` is set.
fn message(message_id: &str, create_time: &str, topic: Option<(&str, &str)>, text: &str, at_bot: bool) -> Value {
  let content = if at_bot { format!("@_user_1 {text}") } else { text.to_string() };
  let mentions =
    if at_bot { json!([{"key": "@_user_1", "id": {"open_id": BOT_OPEN}, "name": "CharlieBot"}]) } else { json!([]) };
  let mut message = json!({
    "message_id": message_id,
    "chat_id": CHAT,
    "chat_type": "group",
    "create_time": create_time,
    "message_type": "text",
    "content": json!({"text": content}).to_string(),
    "mentions": mentions,
  });
  if let Some((root, thread)) = topic {
    message["root_id"] = json!(root);
    message["thread_id"] = json!(thread);
  }
  message
}

/// The envelope of an event from `sender` (`sender_type`, keyed `sender_key`) that carries `message`.
fn envelope(sender_type: &str, sender_key: &str, sender: &str, message: Value) -> Value {
  json!({
    "schema": "2.0",
    "header": {"event_id": "ev_synthetic", "event_type": RECEIVE_EVENT, "tenant_key": TENANT},
    "event": {
      "sender": {"sender_id": {sender_key: sender}, "sender_type": sender_type},
      "message": message,
    },
  })
}

/// A person's group message.
fn person(sender: &str, message: Value) -> Value {
  envelope("user", "open_id", sender, message)
}

/// An alert app's group message.
fn app(message: Value) -> Value {
  envelope("app", "app_id", ALERT_APP, message)
}

/// The Open API client the listener reads through, on the stub's base.
fn client(stub: &Stub) -> FeishuClient {
  let http = http_client::client(&http_client::Settings::from_env()).expect("the HTTP client builds");
  FeishuClient::new(http, stub.base_url.clone(), "cli_acceptance", "synthetic-secret")
}

/// Routes one event as the long connection does: classified against the bot, then routed to the shared core.
async fn route(home: &Home, stub: &Stub, payload: &Value) -> Option<String> {
  let inbound = event::classify(payload, BOT_OPEN).expect("the event classifies");
  let adapter: Arc<dyn ThreadAdapter> = Arc::new(FeishuThreadAdapter::with_client(
    Bot::new(Arc::clone(&home.features), stub.base_url.clone()),
    client(stub),
  ));
  route_inbound(&adapter, &home.features, &client(stub), &BTreeMap::new(), inbound).await.expect("the event routes")
}

/// A stub that answers every Open API call with an empty success.
async fn empty_stub() -> Stub {
  serve(|_| Answer::json(json!({"code": 0, "data": {}}))).await
}

/// A session that listens to no place yet.
async fn plain_session(home: &Home, session_id: &str) {
  let request = CreateTask {
    request_id: format!("plain-{session_id}"),
    task_parent_id: None,
    profile: TaskProfile::Manager,
    task: None,
    name: Some(format!("session {session_id}")),
    backend: Some(TEST_BACKEND.to_string()),
    group: None,
    session_id: Some(session_id.to_string()),
  };
  home.features.store.create_task(request, TaskCaller::System, Map::new()).await.expect("the session is created");
}

/// Writes the listener file of the whole group for `session_id`, with its top-level read point when given.
async fn listen_group(home: &Home, session_id: &str, read_point: Option<&str>) {
  plain_session(home, session_id).await;
  let root = home_of(&home.features).expect("the home resolves");
  let read_points = read_point.map(|point| BTreeMap::from([(String::new(), point.to_string())])).unwrap_or_default();
  let file = ListenerFile { session_id: session_id.to_string(), label: "Feishu release room".to_string(), read_points };
  let guard = home.features.store.control_lock().await;
  listener_files::write_listener(&root, FEISHU.name, GROUP_KEY, &file, &guard).expect("the group listener writes");
}

/// Writes the listener file of the topic `root` for `session_id`, with its read point when given, as an attach writes it.
/// The session opened no `@` in the topic, so its roster does not gate the topic's messages.
async fn listen_topic(home: &Home, session_id: &str, root: &str, read_point: Option<&str>) {
  plain_session(home, session_id).await;
  let file_root = home_of(&home.features).expect("the home resolves");
  let read_points = read_point.map(|point| BTreeMap::from([(root.to_string(), point.to_string())])).unwrap_or_default();
  let file = ListenerFile { session_id: session_id.to_string(), label: "Feishu topic".to_string(), read_points };
  let guard = home.features.store.control_lock().await;
  listener_files::write_listener(&file_root, FEISHU.name, &format!("{GROUP_KEY}-{root}"), &file, &guard)
    .expect("the topic listener writes");
}

/// The chat log of `session_id`, as one string.
fn stored(home: &Home, session_id: &str) -> String {
  home
    .features
    .store
    .load_chat_events_sync(session_id)
    .expect("the chat log reads")
    .iter()
    .map(|event| event.to_value().to_string())
    .collect()
}

/// The stored event whose content ends with `text`: an arrival's content is its author's id, then the text.
fn stored_event(home: &Home, session_id: &str, text: &str) -> Value {
  home
    .features
    .store
    .load_chat_events_sync(session_id)
    .expect("the chat log reads")
    .iter()
    .map(|event| event.to_value())
    .find(|value| value.get("content").and_then(Value::as_str).is_some_and(|content| content.ends_with(text)))
    .unwrap_or_else(|| panic!("{text:?} is stored for {session_id}: {}", stored(home, session_id)))
}

/// Writes the manager run record of a turn that received `input_id`: the input is claimed, as a round claims it.
fn receive_input(home: &Home, session_id: &str, run_id: &str, input_id: &str) {
  let path = home.features.store.run_metadata_path(session_id, run_id);
  std::fs::create_dir_all(path.parent().expect("the run record has a parent")).expect("the run directory");
  let run = json!({
    "id": run_id,
    "session_id": session_id,
    "kind": "manager_turn",
    "input_event_ids": [input_id],
    "started_at": UtcDateTime::now().to_str(),
  });
  std::fs::write(&path, run.to_string()).expect("the run record writes");
}

/// The pending follow wakes of `session_id`.
async fn pending_follow_wakes(home: &Home, session_id: &str) -> usize {
  let manager = home.features.startup.require::<Arc<TriggerManager>>().expect("the trigger manager is registered");
  manager
    .list_triggers(session_id)
    .await
    .expect("the triggers list")
    .iter()
    .filter(|trigger| trigger.status == TriggerStatus::Pending && trigger.message == follow_wake_label(&FEISHU))
    .count()
}

/// One topic message in the Open API's `thread_messages` shape: its id, its create time, its topic thread and its text.
fn thread_item(message_id: &str, create_time: &str, thread: &str, text: &str) -> Value {
  json!({
    "message_id": message_id,
    "create_time": create_time,
    "thread_id": thread,
    "chat_id": CHAT,
    "sender": {"id": MEMBER, "sender_type": "user"},
    "msg_type": "text",
    "body": {"content": json!({"text": text}).to_string()},
  })
}

#[tokio::test]
async fn a_group_listener_takes_top_level_posts_bot_posts_and_topic_replies_no_listener_holds() {
  let home = Home::new();
  let stub = empty_stub().await;
  listen_group(&home, "s-group", None).await;
  let events = [
    person(MEMBER, message("om_synthetic_top", &recent_millis(1), None, "top-level post", false)),
    app(message("om_synthetic_bot", &recent_millis(2), None, "bot post", false)),
    person(
      MEMBER,
      message(
        "om_synthetic_reply",
        &recent_millis(3),
        Some((OLD_ROOT, OLD_THREAD)),
        "reply in an unlistened topic",
        false,
      ),
    ),
  ];

  for payload in &events {
    assert_eq!(route(&home, &stub, payload).await.as_deref(), Some("s-group"), "{payload}");
  }
  let stored = stored(&home, "s-group");
  for text in ["top-level post", "bot post", "reply in an unlistened topic"] {
    assert!(stored.contains(text), "{text} lands in the group listener: {stored}");
  }
}

#[tokio::test]
async fn a_group_listener_replies_in_the_named_message_thread_without_a_session_origin() {
  let home = Home::new();
  listen_group(&home, "s-group-reply", None).await;
  let stub = serve(|request| match (request.method.as_str(), request.target.as_str()) {
    ("GET", "/open-apis/im/v1/messages/om_synthetic_root") => {
      Answer::json(json!({"code": 0, "data": {"items": [{"message_id": "om_synthetic_root"}]}}))
    }
    ("GET", target) if target.starts_with("/open-apis/im/v1/chats/oc_synthetic_room/members") => Answer::json(json!({
      "code": 0,
      "data": {"items": [{"member_id": "ou_0000000000000000000000000000000000000001"}], "has_more": false}
    })),
    ("POST", "/open-apis/im/v1/messages/om_synthetic_root/reply") => {
      Answer::json(json!({"code": 0, "data": {"message_id": "om_synthetic_reply"}}))
    }
    _ => Answer::json(json!({"code": 99991672, "msg": "unexpected request"})),
  })
  .await;
  let router = crate::platforms::feishu::api::routes_at(&home.features, &stub.base_url);
  let request = Request::builder()
    .method(Method::POST)
    .uri("/api/internal/feishu/reply")
    .header(header::CONTENT_TYPE, "application/json")
    .body(Body::from(
      json!({"session_id": "s-group-reply", "text": "the answer", "thread": "om_synthetic_root"}).to_string(),
    ))
    .expect("the request builds");

  let response = router.oneshot(request).await.expect("the router answers");
  let status = response.status();
  let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("the body reads");
  let body: Value = serde_json::from_slice(&bytes).expect("the answer is JSON");

  assert_eq!(status, StatusCode::OK, "{body}");
  let requests = stub.requests.lock().expect("the request log is not poisoned");
  assert!(requests.iter().any(|request| {
    request.method == "POST" && request.target == "/open-apis/im/v1/messages/om_synthetic_root/reply"
  }));
}

#[tokio::test]
async fn a_group_listener_reply_leaves_another_session_origin_unchanged() {
  let home = Home::new();
  let session_id = "s-group-reply-with-origin";
  listen_group(&home, session_id, None).await;
  let origin = json!({"tenant_key": TENANT, "chat_id": "oc_original_room", "root_id": "om_original_root"});
  home
    .features
    .store
    .update_slot_fields_at(
      session_id,
      FEISHU.name,
      Map::from_iter([(crate::platforms::feishu::metadata::FEISHU_ORIGIN.to_string(), origin.clone())]),
      UtcDateTime::now(),
    )
    .await
    .expect("the original Feishu origin is stored")
    .expect("the session exists");
  let stub = serve(|request| match (request.method.as_str(), request.target.as_str()) {
    ("GET", "/open-apis/im/v1/messages/om_synthetic_root") => {
      Answer::json(json!({"code": 0, "data": {"items": [{"message_id": "om_synthetic_root"}]}}))
    }
    ("GET", target) if target.starts_with("/open-apis/im/v1/chats/oc_synthetic_room/members") => Answer::json(json!({
      "code": 0,
      "data": {"items": [{"member_id": "ou_0000000000000000000000000000000000000001"}], "has_more": false}
    })),
    ("POST", "/open-apis/im/v1/messages/om_synthetic_root/reply") => {
      Answer::json(json!({"code": 0, "data": {"message_id": "om_synthetic_reply"}}))
    }
    ("GET", "/open-apis/im/v1/messages/om_original_root") => Answer::json(json!({
      "code": 0,
      "data": {"items": [{"message_id": "om_original_root", "thread_id": "omt_original_thread"}]}
    })),
    _ => Answer::json(json!({"code": 99991672, "msg": "unexpected request"})),
  })
  .await;
  let router = crate::platforms::feishu::api::routes_at(&home.features, &stub.base_url);
  let request = Request::builder()
    .method(Method::POST)
    .uri("/api/internal/feishu/reply")
    .header(header::CONTENT_TYPE, "application/json")
    .body(Body::from(
      json!({"session_id": session_id, "text": "the answer", "thread": "om_synthetic_root"}).to_string(),
    ))
    .expect("the request builds");

  let response = router.oneshot(request).await.expect("the router answers");
  assert_eq!(response.status(), StatusCode::OK);
  let session =
    home.features.store.get_session(session_id).await.expect("the session reads").expect("the session exists");

  assert_eq!(session.extra(crate::platforms::feishu::metadata::FEISHU_ORIGIN), Some(&origin));
  assert!(
    !stub
      .requests
      .lock()
      .expect("the request log is not poisoned")
      .iter()
      .any(|request| request.target == "/open-apis/im/v1/messages/om_original_root")
  );
}

#[tokio::test]
async fn a_listened_place_skips_its_sessions_own_posts_and_takes_another_sessions() {
  let home = Home::new();
  let stub = empty_stub().await;
  listen_group(&home, "s-group", None).await;
  // A post's id is recorded once it is sent, and the echo names it.
  own_post::record_post(&home.features, &FEISHU, "om_synthetic_own", "s-group").await.expect("the own post records");
  own_post::record_post(&home.features, &FEISHU, "om_synthetic_other", "s-other").await.expect("the post records");
  let own = app(message("om_synthetic_own", &recent_millis(1), None, "my own reply", false));
  let other = app(message("om_synthetic_other", &recent_millis(2), None, "another session's post", false));

  assert_eq!(route(&home, &stub, &own).await, None, "the session's own post never wakes it");
  assert_eq!(route(&home, &stub, &other).await.as_deref(), Some("s-group"));
  let stored = stored(&home, "s-group");
  assert!(!stored.contains("my own reply"), "the session's own post is not taken: {stored}");
  assert!(stored.contains("another session's post"), "another session's post is taken: {stored}");
}

#[tokio::test]
async fn an_at_in_a_listened_group_lands_in_the_listener_and_opens_no_session() {
  let home = Home::new();
  let stub = empty_stub().await;
  listen_group(&home, "s-group", None).await;
  let sessions_before = home.features.store.load_session_metas(None).unwrap().len();
  let mention = person(MEMBER, message("om_synthetic_at", &recent_millis(10), None, "please answer", true));

  assert_eq!(route(&home, &stub, &mention).await.as_deref(), Some("s-group"), "the listening session answers the @");
  assert_eq!(home.features.store.load_session_metas(None).unwrap().len(), sessions_before, "no session opens");
  assert!(stored(&home, "s-group").contains("please answer"), "the @ lands in the listener");
}

#[tokio::test]
async fn a_topic_listener_backfills_at_connect_only_when_its_newest_message_is_in_the_window() {
  let home = Home::new();
  let fresh = recent_millis(10);
  let stub = serve(move |request| {
    // A topic's root names its thread (`GET .../messages/{root}`); the thread's messages are listed by thread id.
    let root_answer = |root: &str, thread: &str| {
      Answer::json(json!({"code": 0, "data": {"items": [{"message_id": root, "thread_id": thread}]}}))
    };
    if request.target.contains(&format!("/messages/{RECENT_ROOT}")) {
      root_answer(RECENT_ROOT, RECENT_THREAD)
    } else if request.target.contains(&format!("/messages/{OLD_ROOT}")) {
      root_answer(OLD_ROOT, OLD_THREAD)
    } else if request.target.contains(RECENT_THREAD) {
      let items = vec![thread_item("om_synthetic_fresh", &fresh, RECENT_THREAD, "recent reply")];
      Answer::json(json!({"code": 0, "data": {"items": items, "has_more": false}}))
    } else if request.target.contains(OLD_THREAD) {
      let items = vec![thread_item("om_synthetic_stale", "1700000000100", OLD_THREAD, "old reply")];
      Answer::json(json!({"code": 0, "data": {"items": items, "has_more": false}}))
    } else {
      Answer::json(json!({"code": 0, "data": {"items": [], "has_more": false}}))
    }
  })
  .await;
  home.features.startup.insert(ApiEndpoint(stub.base_url.clone())).expect("the endpoint inserts once");
  listen_topic(&home, "s-recent", RECENT_ROOT, Some(OLD_COMPOSITE)).await;
  listen_topic(&home, "s-old", OLD_ROOT, Some(OLD_COMPOSITE)).await;

  let landed = backfill_on_connect(&home.features, client(&stub)).await.unwrap();

  assert_eq!(landed, 1, "only the topic whose newest message is in the window lands");
  assert!(stored(&home, "s-recent").contains("recent reply"), "the recent topic is backfilled");
  assert!(!stored(&home, "s-old").contains("old reply"), "a topic older than the window is not backfilled");
}

#[tokio::test]
async fn a_batch_of_topic_messages_arms_one_wake_and_an_own_post_arms_none() {
  let home = Home::new();
  let stub = empty_stub().await;
  listen_topic(&home, "s-batch", ROOT, Some(OLD_COMPOSITE)).await;
  listen_topic(&home, "s-quiet", OLD_ROOT, Some(OLD_COMPOSITE)).await;
  own_post::record_post(&home.features, &FEISHU, "om_synthetic_quiet_own", "s-quiet").await.expect("the post records");

  for offset in [20, 21, 22] {
    let id = format!("om_synthetic_batch_{offset}");
    let payload =
      person(MEMBER, message(&id, &recent_millis(offset), Some((ROOT, TOPIC_THREAD)), "a colleague's message", false));
    assert_eq!(route(&home, &stub, &payload).await.as_deref(), Some("s-batch"));
  }
  let own = app(message(
    "om_synthetic_quiet_own",
    &recent_millis(30),
    Some((OLD_ROOT, OLD_THREAD)),
    "the session's own reply",
    false,
  ));
  assert_eq!(route(&home, &stub, &own).await, None);

  assert_eq!(pending_follow_wakes(&home, "s-batch").await, 1, "a batch arms one wake");
  assert_eq!(pending_follow_wakes(&home, "s-quiet").await, 0, "an own post arms no wake");
}

#[tokio::test]
async fn a_bot_post_in_a_topic_no_person_wrote_in_stores_its_marker_and_is_a_full_turn() {
  let home = Home::new();
  let stub = empty_stub().await;
  listen_topic(&home, "s-alert", ROOT, Some(OLD_COMPOSITE)).await;
  turn::gate_step(Arc::clone(&home.features)).await.expect("the listener turn gate registers");
  let post = app(message("om_synthetic_alert", &recent_millis(1), Some((ROOT, TOPIC_THREAD)), "alert fired", false));

  assert_eq!(route(&home, &stub, &post).await.as_deref(), Some("s-alert"));

  let stored_post = stored_event(&home, "s-alert", "alert fired");
  assert_eq!(stored_post[FEISHU.name]["bot_id"], ALERT_APP, "the arrival stores the bot marker: {stored_post}");
  let input_id = stored_post["id"].as_str().expect("the stored post has an id");
  receive_input(&home, "s-alert", "run-alert", input_id);
  let caller = CallerIdentity::Agent {
    claims: RunTokenClaims {
      session_id: "s-alert".to_string(),
      run_id: "run-alert".to_string(),
      agent: "synthetic".to_string(),
    },
  };
  assert!(refuse_colleague_work(&home.features, &caller).await.is_none(), "a bot-started full turn is admitted");
}

#[tokio::test]
async fn a_bot_post_in_a_topic_a_colleague_wrote_in_makes_the_run_read_only() {
  let home = Home::new();
  let stub = empty_stub().await;
  listen_topic(&home, "s-colleague", ROOT, Some(OLD_COMPOSITE)).await;
  turn::gate_step(Arc::clone(&home.features)).await.expect("the listener turn gate registers");
  let note = person(
    COLLEAGUE,
    message("om_synthetic_note", &recent_millis(1), Some((ROOT, TOPIC_THREAD)), "a colleague's note", false),
  );
  assert_eq!(route(&home, &stub, &note).await.as_deref(), Some("s-colleague"));
  let post = app(message("om_synthetic_alert", &recent_millis(2), Some((ROOT, TOPIC_THREAD)), "alert fired", false));
  assert_eq!(route(&home, &stub, &post).await.as_deref(), Some("s-colleague"));

  let stored_post = stored_event(&home, "s-colleague", "alert fired");
  let input_id = stored_post["id"].as_str().expect("the stored post has an id");
  receive_input(&home, "s-colleague", "run-colleague", input_id);
  let caller = CallerIdentity::Agent {
    claims: RunTokenClaims {
      session_id: "s-colleague".to_string(),
      run_id: "run-colleague".to_string(),
      agent: "synthetic".to_string(),
    },
  };
  assert!(
    refuse_colleague_work(&home.features, &caller).await.is_some(),
    "a colleague's message in the topic makes the bot-started run read-only"
  );
}

#[tokio::test]
async fn a_feishu_link_attaches_its_group_and_a_malformed_link_is_refused_by_name() {
  let home = Home::new();
  let stub = serve(|request| {
    if request.target.contains("/chats/") {
      Answer::json(json!({"code": 0, "data": {"tenant_key": TENANT, "name": "Release room"}}))
    } else {
      Answer::json(json!({"code": 0, "data": {"items": [], "has_more": false}}))
    }
  })
  .await;
  home.features.startup.insert(ApiEndpoint(stub.base_url.clone())).expect("the endpoint inserts once");
  plain_session(&home, "s-attach").await;

  attach(&home.features, "s-attach", &format!("https://ws.feishu.cn/messenger/?openChatId={CHAT}"), None, false)
    .await
    .expect("the group link attaches");
  let file_root = home_of(&home.features).expect("the home resolves");
  let file = listener_files::read_listener(&file_root, FEISHU.name, GROUP_KEY).expect("the listener file reads");
  assert_eq!(file.expect("the group's listener file exists").session_id, "s-attach");

  let refused =
    attach(&home.features, "s-attach", "https://ws.feishu.cn/messenger/?openChatId=xx_synthetic", None, false)
      .await
      .expect_err("a malformed link is refused");
  assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
  assert!(refused.to_string().contains("the Feishu link names no chat"), "{refused}");
}

#[tokio::test]
async fn a_stored_topic_message_is_found_under_the_feishu_thread_key() {
  let home = Home::new();
  let stub = empty_stub().await;
  listen_topic(&home, "s-key", ROOT, Some(OLD_COMPOSITE)).await;
  let id = "om_synthetic_key";
  let create_time = recent_millis(40);
  let payload = person(MEMBER, message(id, &create_time, Some((ROOT, TOPIC_THREAD)), "a stored topic reply", false));
  assert_eq!(route(&home, &stub, &payload).await.as_deref(), Some("s-key"));

  // The stored block names the topic by `root_id`, the key the Feishu listener reads the thread by. Its message id is
  // the composite of the create time and the Feishu message id, as the listener stores it.
  let event = stored_event(&home, "s-key", "a stored topic reply");
  assert_eq!(stored_message_id(&FEISHU, &event, ROOT), Some(format!("{create_time}-{id}")));
}

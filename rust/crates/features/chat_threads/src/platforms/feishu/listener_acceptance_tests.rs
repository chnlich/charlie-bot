//! The acceptance cases of a Feishu listened place: a whole group, a topic, the session's own posts, an `@` in a group, the
//! backfill window at connect, the batch wake, a bot's post under the turn rule, and the attach of a link. Each case feeds
//! the listener the `im.message.receive_v1` event the long connection delivers (`event::classify`, then
//! `listener_intake::route_inbound`), and the Open API answers the stub serves. Create times that the backfill window reads are
//! the current time (`recent_millis`); an old topic's composite is a fixed 2023 time, which the window does not reach.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use crate::channel_harness::read_points;
use crate::listener::arrival::home_of;
use crate::listener::attach::attach;
use crate::listener::own_post;
use crate::listener::reply::stored_message_id;
use crate::listener::turn::is_read_only;
use crate::thread_base::ThreadAdapter;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use charliebot_compat::http_client::{self, Settings};
use charliebot_core::test_support::LogCapture;
use charliebot_store::listener_files;
use charliebot_store::metadata::UtcDateTime;
use indexmap::IndexMap;
use serde_json::{Map, Value, json};
use tower::ServiceExt;

use crate::platforms::feishu::adapter::{Bot, FeishuThreadAdapter, summon_session_id};
use crate::platforms::feishu::client::FeishuClient;
use crate::platforms::feishu::driver::FeishuDriver;
use crate::platforms::feishu::event::{self, RECEIVE_EVENT};
use crate::platforms::feishu::listener_intake::{
  backfill_on_connect, catch_up_session, route_inbound,
};
use crate::platforms::feishu::test_support::{Answer, Home, Stub, serve};
use crate::platforms::feishu::thread_contract::FEISHU;
use crate::turn_contribution::ChannelTurn;
use charliebot_core::RepoRoot;
use charliebot_services::Late;
use charliebot_services::turn::TurnContribution;
use charliebot_store::metadata::{SessionMetadata, TaskProfile};

const TENANT: &str = "tk_synthetic";
const CHAT: &str = "oc_synthetic_room";
/// The bot's open_id, which a mention in the event names.
const BOT_OPEN: &str = "ou_synthetic_bot";
const MEMBER: &str = "ou_synthetic_member";
const COLLEAGUE: &str = "ou_synthetic_stranger";
/// The open_id `feishu.allowed_users` lists: the only sender who may summon.
const ALLOWED_USER: &str = "ou_0000000000000000000000000000000000000001";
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
fn message(
  message_id: &str,
  create_time: &str,
  topic: Option<(&str, &str)>,
  text: &str,
  at_bot: bool,
) -> Value {
  let content = if at_bot { format!("@_user_1 {text}") } else { text.to_string() };
  let mentions = if at_bot {
    json!([{"key": "@_user_1", "id": {"open_id": BOT_OPEN}, "name": "CharlieBot"}])
  } else {
    json!([])
  };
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
  let http = http_client::client(&Settings::from_env()).expect("the HTTP client builds");
  FeishuClient::new(http, stub.base_url.clone(), "cli_acceptance", "synthetic-secret")
}

/// Routes one event as the long connection does: classified against the bot, then routed to the shared core.
async fn route(home: &Home, stub: &Stub, payload: &Value) -> Option<String> {
  route_inner(home, stub, payload, &IndexMap::new()).await.expect("the event routes")
}

/// The same route with `allowed` as the operator map the unlistened-summon gate reads, keeping the route's error.
async fn route_inner(
  home: &Home,
  stub: &Stub,
  payload: &Value,
  allowed: &IndexMap<String, String>,
) -> anyhow::Result<Option<String>> {
  let inbound = event::classify(payload, BOT_OPEN).expect("the event classifies");
  let adapter: Arc<dyn ThreadAdapter> = Arc::new(FeishuThreadAdapter::with_client(
    Bot::new(Arc::clone(&home.handles), stub.base_url.clone()),
    client(stub),
  ));
  route_inbound(&adapter, &home.handles, allowed, inbound).await
}

/// The operator map the unlistened-summon gate reads: the one listed person's open_id.
fn allowed_users() -> IndexMap<String, String> {
  IndexMap::from([(ALLOWED_USER.to_string(), "Owner".to_string())])
}

/// A stub that answers every Open API call with an empty success.
async fn empty_stub() -> Stub {
  serve(|_| Answer::json(json!({"code": 0, "data": {}}))).await
}

/// Writes the listener file of the whole group for `session_id`, with its top-level read point when given.
async fn listen_group(home: &Home, session_id: &str, read_point: Option<&str>) {
  home.plain_session(session_id).await;
  home
    .listen(&FEISHU, GROUP_KEY, session_id, "Feishu release room", read_points("", read_point))
    .await;
}

/// Writes the listener file of the topic `root` for `session_id`, with its read point when given, as an attach writes it.
/// The session opened no `@` in the topic, so the topic's messages are taken as they arrive.
async fn listen_topic(home: &Home, session_id: &str, root: &str, read_point: Option<&str>) {
  home.plain_session(session_id).await;
  let key = format!("{GROUP_KEY}-{root}");
  home.listen(&FEISHU, &key, session_id, "Feishu topic", read_points(root, read_point)).await;
}

#[tokio::test]
async fn group_and_manual_topic_listeners_get_the_full_reply_contract() {
  let home = Home::new();
  listen_group(&home, "s-group", None).await;
  listen_topic(&home, "s-topic", OLD_ROOT, None).await;
  let config = home.features.config.get().expect("the config loads");
  let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
    .ancestors()
    .nth(4)
    .expect("the crate is under the checkout");
  let repo = RepoRoot::new(Some(repo_root.to_path_buf().into_os_string()))
    .expect("the checkout root is valid");
  let turn = ChannelTurn::<FeishuDriver>::new(Late::default());

  let group = SessionMetadata::new("s-group", "Feishu release room", TaskProfile::Manager);
  let group_segments = turn
    .instruction_segments(&group, "manager_turn", &config, &repo)
    .expect("the whole-group listener contract builds");
  assert_eq!(group_segments.len(), 2);
  assert!(group_segments[0].text.contains(&format!("chat `{CHAT}`")));
  assert!(group_segments[0].text.contains("--thread <MESSAGE_ID>"));
  assert!(group_segments[0].text.contains("操作者的提及形式是 `@tester`"));
  assert!(
    group_segments[0]
      .sources
      .iter()
      .any(|source| source.source_ref == "prompts/feishu_reply_scope.md")
  );
  assert!(
    group_segments[1]
      .sources
      .iter()
      .any(|source| source.source_ref == "prompts/thread_reply_format.md")
  );

  let topic = SessionMetadata::new("s-topic", "Feishu topic", TaskProfile::Manager);
  let topic_segments = turn
    .instruction_segments(&topic, "manager_turn", &config, &repo)
    .expect("the manual topic listener contract builds");
  assert_eq!(topic_segments.len(), 2);
  assert!(topic_segments[0].text.contains("操作者的提及形式是 `@tester`"));
  assert!(
    topic_segments[0]
      .sources
      .iter()
      .any(|source| source.source_ref == "prompts/feishu_reply_scope.md")
  );
  assert!(
    topic_segments[1]
      .sources
      .iter()
      .any(|source| source.source_ref == "prompts/thread_reply_format.md")
  );
}

/// One topic message in the Open API's `thread_messages` shape: its id, its create time, its topic thread and its text.
/// The group's top-level post `ROOT`, as the listener that took it stores it: a person's message in the topic, claimed by
/// the round it started, so the reply gate reads it as read.
async fn store_taken_root(home: &Home, session_id: &str) {
  let root = json!({
    "type": "agent_message",
    "content": "summon",
    "feishu": {"chat_id": CHAT, "root_id": ROOT, "message_id": "1700000000000-om_synthetic_root", "sender_user_id": MEMBER},
  });
  crate::test_support::store_claimed_summon(home.features.as_ref(), session_id, root, "root-run")
    .await;
}

/// A top-level root message from a member, as the root read returns it before any reply creates its thread.
fn root_item(message_id: &str) -> Value {
  json!({
    "message_id": message_id,
    "create_time": "1700000000000",
    "chat_id": CHAT,
    "sender": {"id": MEMBER, "sender_type": "user"},
    "msg_type": "text",
    "body": {"content": json!({"text": "summon"}).to_string()},
  })
}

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
  let stored = home.stored("s-group");
  for text in ["top-level post", "bot post", "reply in an unlistened topic"] {
    assert!(stored.contains(text), "{text} lands in the group listener: {stored}");
  }
}

#[tokio::test]
async fn a_group_listener_replies_in_the_named_message_thread_without_a_session_origin() {
  let home = Home::new();
  listen_group(&home, "s-group-reply", None).await;
  store_taken_root(&home, "s-group-reply").await;
  let stub = serve(|request| match (request.method.as_str(), request.target.as_str()) {
    ("GET", "/open-apis/im/v1/messages/om_synthetic_root") => {
      Answer::json(json!({"code": 0, "data": {"items": [root_item(ROOT)]}}))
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
  let router = crate::platforms::feishu::api::routes_at(&home.handles, &stub.base_url);
  let request = Request::builder()
    .method(Method::POST)
    .uri("/api/internal/feishu/reply")
    .header(header::CONTENT_TYPE, "application/json")
    .body(Body::from(
      json!({"session_id": "s-group-reply", "text": "the answer", "thread": "om_synthetic_root"})
        .to_string(),
    ))
    .expect("the request builds");

  let response = router.oneshot(request).await.expect("the router answers");
  let status = response.status();
  let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("the body reads");
  let body: Value = serde_json::from_slice(&bytes).expect("the answer is JSON");

  assert_eq!(status, StatusCode::OK, "{body}");
  let requests = stub.requests.lock().expect("the request log is not poisoned");
  assert!(requests.iter().any(|request| {
    request.method == "POST"
      && request.target == "/open-apis/im/v1/messages/om_synthetic_root/reply"
  }));
}

#[tokio::test]
async fn a_group_listener_reply_leaves_another_session_origin_unchanged() {
  let home = Home::new();
  let session_id = "s-group-reply-with-origin";
  listen_group(&home, session_id, None).await;
  store_taken_root(&home, session_id).await;
  let origin =
    json!({"tenant_key": TENANT, "chat_id": "oc_original_room", "root_id": "om_original_root"});
  home
    .features
    .store
    .update_slot_fields_at(
      session_id,
      FEISHU.name,
      Map::from_iter([(
        crate::platforms::feishu::metadata::FEISHU_ORIGIN.to_string(),
        origin.clone(),
      )]),
      UtcDateTime::now(),
    )
    .await
    .expect("the original Feishu origin is stored")
    .expect("the session exists");
  let stub = serve(|request| match (request.method.as_str(), request.target.as_str()) {
    ("GET", "/open-apis/im/v1/messages/om_synthetic_root") => {
      Answer::json(json!({"code": 0, "data": {"items": [root_item(ROOT)]}}))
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
  let router = crate::platforms::feishu::api::routes_at(&home.handles, &stub.base_url);
  let request = Request::builder()
    .method(Method::POST)
    .uri("/api/internal/feishu/reply")
    .header(header::CONTENT_TYPE, "application/json")
    .body(Body::from(
      json!({"session_id": session_id, "text": "the answer", "thread": "om_synthetic_root"})
        .to_string(),
    ))
    .expect("the request builds");

  let response = router.oneshot(request).await.expect("the router answers");
  assert_eq!(response.status(), StatusCode::OK);
  let session = home
    .features
    .store
    .get_session(session_id)
    .await
    .expect("the session reads")
    .expect("the session exists");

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
  own_post::record_post(&home.features, &FEISHU, "om_synthetic_own", "s-group")
    .await
    .expect("the own post records");
  own_post::record_post(&home.features, &FEISHU, "om_synthetic_other", "s-other")
    .await
    .expect("the post records");
  let own = app(message("om_synthetic_own", &recent_millis(1), None, "my own reply", false));
  let other =
    app(message("om_synthetic_other", &recent_millis(2), None, "another session's post", false));

  assert_eq!(route(&home, &stub, &own).await, None, "the session's own post never wakes it");
  assert_eq!(route(&home, &stub, &other).await.as_deref(), Some("s-group"));
  let stored = home.stored("s-group");
  assert!(!stored.contains("my own reply"), "the session's own post is not taken: {stored}");
  assert!(stored.contains("another session's post"), "another session's post is taken: {stored}");
}

#[tokio::test]
async fn an_at_in_a_listened_group_lands_in_the_listener_and_opens_no_session() {
  let home = Home::new();
  let stub = empty_stub().await;
  listen_group(&home, "s-group", None).await;
  let sessions_before = home.features.store.load_session_metas(None).unwrap().len();
  let mention =
    person(MEMBER, message("om_synthetic_at", &recent_millis(10), None, "please answer", true));

  assert_eq!(
    route(&home, &stub, &mention).await.as_deref(),
    Some("s-group"),
    "the listening session answers the @"
  );
  assert_eq!(
    home.features.store.load_session_metas(None).unwrap().len(),
    sessions_before,
    "no session opens"
  );
  assert!(home.stored("s-group").contains("please answer"), "the @ lands in the listener");
  // The stored @ is a summons: its mention key and the sender's role travel with it. MEMBER is not an allowed user, so
  // the group member's @ is another person's summons.
  let stored = home.stored_event("s-group", "please answer");
  assert_eq!(stored[FEISHU.name]["mention_id"], stored[FEISHU.name]["message_id"], "{stored}");
  assert_eq!(stored[FEISHU.name]["sender_role"], "other", "{stored}");
}

#[tokio::test]
async fn an_arriving_message_carries_the_bot_name_and_the_turn_preamble_states_it() {
  let home = Home::new();
  let stub = serve(|request| {
    if request.target.contains("/bot/v3/info") {
      Answer::json(
        json!({"code": 0, "data": {"bot": {"open_id": BOT_OPEN, "app_name": "BotName"}}}),
      )
    } else {
      Answer::json(json!({"code": 0, "data": {}}))
    }
  })
  .await;
  listen_group(&home, "s-group", None).await;
  let mention =
    person(MEMBER, message("om_synthetic_at", &recent_millis(10), None, "please answer", true));

  assert_eq!(route(&home, &stub, &mention).await.as_deref(), Some("s-group"));
  let stored = home.stored_event("s-group", "please answer");
  assert_eq!(stored[FEISHU.name]["bot_name"], "BotName", "{stored}");

  let meta = SessionMetadata::new("s-group", "Feishu release room", TaskProfile::Manager);
  let turn = ChannelTurn::<FeishuDriver>::new(Late::default());
  let preamble =
    turn.input_preamble(&meta, &stored).expect("the input states the sender role and the bot name");
  assert!(preamble.contains("BotName"), "{preamble}");
  assert!(preamble.contains("@BotName"), "{preamble}");
}

#[tokio::test]
async fn a_summon_opens_a_session_carrying_the_bot_name_and_member_names() {
  let home = Home::new();
  let mention_time = recent_millis(10);
  let mention_item = thread_item("om_synthetic_at", &mention_time, TOPIC_THREAD, "please answer");
  let thread_page = json!({
    "code": 0,
    "data": {"items": [
      thread_item("om_synthetic_root", "1700000000000", TOPIC_THREAD, "root words"),
      thread_item("om_synthetic_early", "1700000001000", TOPIC_THREAD, "earlier words"),
      mention_item.clone(),
    ], "has_more": false},
  });
  let stub = serve(move |request| {
    if request.target.contains("/bot/v3/info") {
      Answer::json(
        json!({"code": 0, "data": {"bot": {"open_id": BOT_OPEN, "app_name": "BotName"}}}),
      )
    } else if request.target.contains("/members") {
      Answer::json(json!({
        "code": 0,
        "data": {"items": [
          {"member_id": MEMBER, "member_id_type": "open_id", "name": "Member Name"},
          {"member_id": ALLOWED_USER, "member_id_type": "open_id", "name": "Owner"},
        ], "has_more": false},
      }))
    } else if request.target.contains("container_id_type=thread") {
      Answer::json(thread_page.clone())
    } else {
      Answer::json(json!({"code": 0, "data": {}}))
    }
  })
  .await;
  let mention = person(
    ALLOWED_USER,
    message("om_synthetic_at", &mention_time, Some((ROOT, TOPIC_THREAD)), "please answer", true),
  );
  // The session the summon resolves already exists, so the accept takes the existing-session path: this home's config
  // routes no backend for a session create.
  let origin =
    json!({"tenant_key": TENANT, "chat_id": CHAT, "root_id": ROOT, "thread_id": TOPIC_THREAD});
  let session_id = summon_session_id(TENANT, CHAT, ROOT);
  home.thread_session(&session_id, origin, None).await;

  let session = route_inner(&home, &stub, &mention, &allowed_users())
    .await
    .expect("the event routes")
    .expect("the summon opens a session");
  let stored = home.stored(&session);
  assert!(stored.contains("\"bot_name\":\"BotName\""), "{stored}");
  assert!(stored.contains("Member Name: root words"), "{stored}");
  assert!(stored.contains("Member Name: earlier words"), "{stored}");
}

#[tokio::test]
async fn an_unlisted_persons_at_in_an_unlistened_group_is_dropped_without_a_session() {
  let home = Home::new();
  // A listener on another chat lets accept_mention run and decline this chat's @.
  home.plain_session("s-other").await;
  home
    .listen(
      &FEISHU,
      "tk_synthetic-oc_synthetic_other",
      "s-other",
      "Feishu other room",
      read_points("", None),
    )
    .await;
  // The deterministic session of this @ already exists, so the drop must not re-enter it either.
  let session_id = summon_session_id(TENANT, CHAT, "om_synthetic_at");
  let origin = json!({"tenant_key": TENANT, "chat_id": CHAT, "root_id": "om_synthetic_at"});
  home.thread_session(&session_id, origin, None).await;
  let stored_before = home.stored(&session_id);
  let sessions_before = home.features.store.load_session_metas(None).unwrap().len();
  // The stub's member list holds the listed person: membership in the group alone cannot admit the sender.
  let stub = serve(|request| {
    if request.target.contains("/members") {
      Answer::json(json!({
        "code": 0,
        "data": {"items": [
          {"member_id": COLLEAGUE, "member_id_type": "open_id", "name": "Colleague"},
          {"member_id": ALLOWED_USER, "member_id_type": "open_id", "name": "Owner"},
        ], "has_more": false},
      }))
    } else {
      Answer::json(json!({"code": 0, "data": {}}))
    }
  })
  .await;
  let mention =
    person(COLLEAGUE, message("om_synthetic_at", &recent_millis(10), None, "please answer", true));

  assert_eq!(
    route_inner(&home, &stub, &mention, &allowed_users()).await.unwrap(),
    None,
    "an unlisted sender's @ in an unlistened group is dropped"
  );
  assert_eq!(
    home.features.store.load_session_metas(None).unwrap().len(),
    sessions_before,
    "no session opens"
  );
  assert_eq!(home.stored(&session_id), stored_before, "the existing session takes nothing");
  assert!(stub.requests.lock().unwrap().is_empty(), "the drop reads nothing and posts nothing");
}

#[tokio::test]
async fn a_topic_listener_backfills_at_connect_only_when_its_newest_message_is_in_the_window() {
  let fresh = recent_millis(10);
  let stub = serve(move |request| {
    // A topic's root names its thread (`GET .../messages/{root}`); the thread's messages are listed by thread id.
    let root_answer = |root: &str, thread: &str| {
      Answer::json(json!({"code": 0, "data": {"items": [
        {"message_id": root, "thread_id": thread, "create_time": "1700000000000"},
      ]}}))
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
  let home = Home::with_api(&stub);
  listen_topic(&home, "s-recent", RECENT_ROOT, Some(OLD_COMPOSITE)).await;
  listen_topic(&home, "s-old", OLD_ROOT, Some(OLD_COMPOSITE)).await;

  let landed =
    backfill_on_connect(&home.handles, client(&stub), &mut Default::default()).await.unwrap();

  assert_eq!(landed, 1, "only the topic whose newest message is in the window lands");
  assert!(home.stored("s-recent").contains("recent reply"), "the recent topic is backfilled");
  assert!(
    !home.stored("s-old").contains("old reply"),
    "a topic older than the window is not backfilled"
  );
}

#[tokio::test]
async fn a_batch_of_topic_messages_arms_one_wake_and_an_own_post_arms_none() {
  let home = Home::new();
  let stub = empty_stub().await;
  listen_topic(&home, "s-batch", ROOT, Some(OLD_COMPOSITE)).await;
  listen_topic(&home, "s-quiet", OLD_ROOT, Some(OLD_COMPOSITE)).await;
  own_post::record_post(&home.features, &FEISHU, "om_synthetic_quiet_own", "s-quiet")
    .await
    .expect("the post records");

  for offset in [20, 21, 22] {
    let id = format!("om_synthetic_batch_{offset}");
    let payload = person(
      MEMBER,
      message(
        &id,
        &recent_millis(offset),
        Some((ROOT, TOPIC_THREAD)),
        "a colleague's message",
        false,
      ),
    );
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

  assert_eq!(home.pending_follow_wakes(&FEISHU, "s-batch").await, 1, "a batch arms one wake");
  assert_eq!(home.pending_follow_wakes(&FEISHU, "s-quiet").await, 0, "an own post arms no wake");
}

#[tokio::test]
async fn a_bot_post_in_a_topic_no_person_wrote_in_stores_its_marker_and_is_a_full_turn() {
  let home = Home::new();
  let stub = empty_stub().await;
  listen_topic(&home, "s-alert", ROOT, Some(OLD_COMPOSITE)).await;
  let post = app(message(
    "om_synthetic_alert",
    &recent_millis(1),
    Some((ROOT, TOPIC_THREAD)),
    "alert fired",
    false,
  ));

  assert_eq!(route(&home, &stub, &post).await.as_deref(), Some("s-alert"));

  let stored_post = home.stored_event("s-alert", "alert fired");
  assert_eq!(
    stored_post[FEISHU.name]["bot_id"], ALERT_APP,
    "the arrival stores the bot marker: {stored_post}"
  );
  let input_id = stored_post["id"].as_str().expect("the stored post has an id");
  home.receive_input("s-alert", "run-alert", input_id);
  assert!(
    !is_read_only(&home.features, "s-alert", "run-alert").await.unwrap(),
    "a bot-started full turn is not read-only"
  );
}

#[tokio::test]
async fn a_bot_post_in_a_topic_a_colleague_wrote_in_stays_a_full_turn() {
  let home = Home::new();
  let stub = empty_stub().await;
  listen_topic(&home, "s-colleague", ROOT, Some(OLD_COMPOSITE)).await;
  let note = person(
    COLLEAGUE,
    message(
      "om_synthetic_note",
      &recent_millis(1),
      Some((ROOT, TOPIC_THREAD)),
      "a colleague's note",
      false,
    ),
  );
  assert_eq!(route(&home, &stub, &note).await.as_deref(), Some("s-colleague"));
  let post = app(message(
    "om_synthetic_alert",
    &recent_millis(2),
    Some((ROOT, TOPIC_THREAD)),
    "alert fired",
    false,
  ));
  assert_eq!(route(&home, &stub, &post).await.as_deref(), Some("s-colleague"));

  let stored_post = home.stored_event("s-colleague", "alert fired");
  let input_id = stored_post["id"].as_str().expect("the stored post has an id");
  home.receive_input("s-colleague", "run-colleague", input_id);
  assert!(
    !is_read_only(&home.features, "s-colleague", "run-colleague").await.unwrap(),
    "a colleague's message the run does not take as input leaves the bot-started run a full turn"
  );
}

#[tokio::test]
async fn a_feishu_link_attaches_its_group_and_a_malformed_link_is_refused_by_name() {
  let stub = serve(|request| {
    if request.target.contains("/chats/") {
      Answer::json(json!({"code": 0, "data": {"tenant_key": TENANT, "name": "Release room"}}))
    } else {
      Answer::json(json!({"code": 0, "data": {"items": [], "has_more": false}}))
    }
  })
  .await;
  let home = Home::with_api(&stub);
  home.plain_session("s-attach").await;

  attach(
    &home.handles,
    "s-attach",
    &format!("https://ws.feishu.cn/messenger/?openChatId={CHAT}"),
    None,
    false,
    false,
  )
  .await
  .expect("the group link attaches");
  let file_root = home_of(&home.features).expect("the home resolves");
  let file = listener_files::read_listener(&file_root, FEISHU.name, GROUP_KEY)
    .expect("the listener file reads");
  assert_eq!(file.expect("the group's listener file exists").session_id, "s-attach");

  let refused = attach(
    &home.handles,
    "s-attach",
    "https://ws.feishu.cn/messenger/?openChatId=xx_synthetic",
    None,
    false,
    false,
  )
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
  let payload = person(
    MEMBER,
    message(id, &create_time, Some((ROOT, TOPIC_THREAD)), "a stored topic reply", false),
  );
  assert_eq!(route(&home, &stub, &payload).await.as_deref(), Some("s-key"));

  // The stored block names the topic by `root_id`, the key the Feishu listener reads the thread by. Its message id is
  // the composite of the create time and the Feishu message id, as the listener stores it.
  let event = home.stored_event("s-key", "a stored topic reply");
  assert_eq!(stored_message_id(&FEISHU, &event, ROOT), Some(format!("{create_time}-{id}")));
}

#[tokio::test]
async fn a_message_from_a_sender_of_unknown_type_in_a_listened_group_logs_its_refusal_line() {
  let home = Home::new();
  listen_group(&home, "s-group", None).await;
  let capture = LogCapture::default();
  let _guard = capture.install();
  let payload = envelope(
    "anonymous",
    "open_id",
    MEMBER,
    message("om_synthetic_anonymous", &recent_millis(1), None, "from an unknown sender", false),
  );

  crate::platforms::feishu::listener_intake::log_unknown_sender(&home.features, &payload)
    .expect("the refusal logs");

  let lines: Vec<String> = capture
    .text()
    .lines()
    .filter(|line| line.contains("feishu_intake_decision"))
    .map(str::to_string)
    .collect();
  assert_eq!(lines.len(), 1, "one line per refused message: {lines:?}");
  let line = &lines[0];
  assert!(line.contains("INFO"), "{line}");
  assert!(line.contains("session=s-group"), "{line}");
  assert!(line.contains(&format!("place={GROUP_KEY} ")), "{line}");
  assert!(line.contains("message_id=om_synthetic_anonymous"), "{line}");
  assert!(line.contains("result=unknown_sender"), "{line}");
}

/// A stub whose topic `TOPIC_THREAD` lists `items`.
async fn topic_stub(items: Vec<Value>) -> Stub {
  serve(move |request| {
    if request.target.contains("container_id_type=thread") {
      Answer::json(json!({"code": 0, "data": {"items": items, "has_more": false}}))
    } else if request.target.contains("/members")
      || request.target.contains("container_id_type=chat")
    {
      Answer::json(json!({"code": 0, "data": {"items": [], "has_more": false}}))
    } else if request.target.ends_with("/messages/om_synthetic_at") {
      // A top-level message has no topic thread yet.
      Answer::json(json!({"code": 0, "data": {"items": [{"message_id": "om_synthetic_at"}]}}))
    } else {
      Answer::json(json!({"code": 0, "data": {}}))
    }
  })
  .await
}

/// The archived group listener `s-group` under an archived parent, with the read points it is given.
async fn listen_archived_group(home: &Home, points: BTreeMap<String, String>) {
  home.archived_under_archived_parent("s-group").await;
  home.listen(&FEISHU, GROUP_KEY, "s-group", "Feishu release room", points).await;
}

#[tokio::test]
async fn an_at_outside_its_threads_opens_a_new_session_and_leaves_an_archived_group_listener_archived()
 {
  for in_topic in [false, true] {
    let mention_time = recent_millis(10);
    let stub = topic_stub(vec![
      thread_item("om_synthetic_early", "1700000001000", TOPIC_THREAD, "earlier human message"),
      thread_item("om_synthetic_at", &mention_time, TOPIC_THREAD, "please answer"),
    ])
    .await;
    let home = Home::with_api(&stub);
    listen_archived_group(&home, read_points(ROOT, Some("1700000001000-om_synthetic_early"))).await;
    let topic = in_topic.then_some((ROOT, TOPIC_THREAD));
    let payload =
      person(ALLOWED_USER, message("om_synthetic_at", &mention_time, topic, "please answer", true));

    let session = route_inner(&home, &stub, &payload, &allowed_users())
      .await
      .expect("the event routes")
      .expect("the summon takes the @");

    assert_ne!(session, "s-group", "in_topic={in_topic}");
    assert_eq!(home.archived_with_parent("s-group"), (true, true), "in_topic={in_topic}");
    assert!(!home.stored("s-group").contains("please answer"), "in_topic={in_topic}");
    let stored = home.stored(&session);
    assert_eq!(in_topic, stored.contains("earlier human message"), "{stored}");
    if !in_topic {
      let file = home.listener(&FEISHU, GROUP_KEY).expect("the group listener stays");
      assert_eq!(
        file.read_points.get("om_synthetic_at"),
        Some(&format!("{mention_time}-om_synthetic_at")),
        "the answered @ is read for the group listener"
      );
    }
  }
}

/// A home whose archived group listener posted in the topic `ROOT`, with the stub that lists the topic.
async fn archived_listener_with_its_topic() -> (Home, Stub) {
  let stub =
    topic_stub(vec![thread_item("om_synthetic_post", "1700000001000", TOPIC_THREAD, "an answer")])
      .await;
  let home = Home::with_api(&stub);
  listen_archived_group(&home, read_points("", None)).await;
  own_post::record_post(&home.features, &FEISHU, "om_synthetic_post", "s-group")
    .await
    .expect("the own post records");
  (home, stub)
}

#[tokio::test]
async fn an_at_in_its_own_topic_reopens_an_archived_group_listener() {
  let (home, stub) = archived_listener_with_its_topic().await;
  let topic = Some((ROOT, TOPIC_THREAD));
  let payload =
    person(MEMBER, message("om_synthetic_at", &recent_millis(10), topic, "please answer", true));

  assert_eq!(route(&home, &stub, &payload).await.as_deref(), Some("s-group"));
  assert_eq!(home.archived_with_parent("s-group"), (false, false));
  assert!(home.stored("s-group").contains("please answer"));
}

#[tokio::test]
async fn only_the_operators_message_in_its_own_topic_reopens_an_archived_group_listener() {
  let (home, stub) = archived_listener_with_its_topic().await;
  let topic = Some((ROOT, TOPIC_THREAD));
  let other = person(
    MEMBER,
    message("om_synthetic_other", &recent_millis(10), topic, "from a colleague", false),
  );
  assert_eq!(route(&home, &stub, &other).await, None);
  assert_eq!(home.archived_with_parent("s-group"), (true, true));

  let operator = person(
    ALLOWED_USER,
    message("om_synthetic_operator", &recent_millis(20), topic, "from the operator", false),
  );
  assert_eq!(route(&home, &stub, &operator).await.as_deref(), Some("s-group"));
  assert_eq!(home.archived_with_parent("s-group"), (false, false));
  assert!(home.stored("s-group").contains("from the operator"));
}

#[tokio::test]
async fn a_group_catch_up_lands_no_topic_reply_from_before_the_attach_and_every_later_one() {
  let at = |offset_secs: i64| {
    let now = UtcDateTime::now().into_inner().unix_timestamp_nanos() / 1_000_000;
    (i64::try_from(now).expect("the time fits") + offset_secs * 1000).to_string()
  };
  let (early, late, top) = (at(-3600), at(60), at(120));
  let reply = |id: &str, time: &str, text: &str| {
    let mut item = thread_item(id, time, TOPIC_THREAD, text);
    item["root_id"] = json!(ROOT);
    item
  };
  // The topic's root is from 2023, and the group's list holds only what the window reaches.
  let root_post = thread_item(ROOT, "1700000000000", TOPIC_THREAD, "old root");
  let early_reply = reply("om_synthetic_early", &early, "early reply");
  // The topic's messages oldest first, and the group's messages newest first.
  let lists =
    Arc::new(Mutex::new((vec![root_post, early_reply.clone()], vec![early_reply.clone()])));
  let served = Arc::clone(&lists);
  let stub = serve(move |request| {
    let (topic, group) = &*served.lock().unwrap();
    let data = if request.target.contains("/chats/") {
      json!({"tenant_key": TENANT, "name": "Release room"})
    } else if request.target.contains(&format!("/messages/{ROOT}")) {
      json!({"items": [{"message_id": ROOT, "thread_id": TOPIC_THREAD}]})
    } else if request.target.contains("/messages/om_synthetic_top") {
      json!({"items": [group[0]]})
    } else if request.target.contains(TOPIC_THREAD) {
      json!({"items": topic, "has_more": false})
    } else {
      json!({"items": group, "has_more": false})
    };
    Answer::json(json!({"code": 0, "data": data}))
  })
  .await;
  let home = Home::with_api(&stub);
  home.plain_session("s-late").await;
  let link = format!("https://ws.feishu.cn/messenger/?openChatId={CHAT}");
  attach(&home.handles, "s-late", &link, Some("feishu"), false, false).await.unwrap();

  backfill_on_connect(&home.handles, client(&stub), &mut Default::default()).await.unwrap();
  home.features.store.archive_session("s-late").await.unwrap();
  home.features.store.unarchive_session("s-late").await.unwrap();
  catch_up_session(&home.handles, "s-late", "unarchive").await.unwrap();
  let stored = home.stored("s-late");
  assert!(!stored.contains("early reply") && !stored.contains("old root"), "{stored}");

  // The newer top-level post lands first and moves the group's read point past the reply.
  {
    let late_reply = reply("om_synthetic_late", &late, "late reply");
    let mut top_post = thread_item("om_synthetic_top", &top, "", "newer top post");
    top_post.as_object_mut().expect("an item is an object").remove("thread_id");
    let mut lists = lists.lock().unwrap();
    lists.0.push(late_reply.clone());
    lists.1 = vec![top_post, late_reply, early_reply];
  }
  backfill_on_connect(&home.handles, client(&stub), &mut Default::default()).await.unwrap();
  backfill_on_connect(&home.handles, client(&stub), &mut Default::default()).await.unwrap();
  let stored = home.stored("s-late");
  assert_eq!(stored.matches("late reply").count(), 1, "{stored}");
  assert!(stored.contains("newer top post") && !stored.contains("early reply"), "{stored}");
}

#[tokio::test]
async fn an_elone_moves_a_group_and_a_topic_and_the_successor_answers_in_their_thread() {
  let home = Home::new();
  let stub = serve(|request| match (request.method.as_str(), request.target.as_str()) {
    ("GET", "/open-apis/im/v1/messages/om_synthetic_root") => {
      Answer::json(json!({"code": 0, "data": {"items": [root_item(ROOT)]}}))
    }
    ("GET", target) if target.starts_with("/open-apis/im/v1/chats/oc_synthetic_room/members") => Answer::json(json!({
      "code": 0,
      "data": {"items": [{"member_id": "ou_0000000000000000000000000000000000000001"}], "has_more": false}
    })),
    ("POST", "/open-apis/im/v1/messages/om_synthetic_root/reply") => {
      Answer::json(json!({"code": 0, "data": {"message_id": "om_synthetic_reply"}}))
    }
    _ => Answer::json(json!({"code": 0, "data": {}})),
  })
  .await;
  // The group has passed the 2023 root that the reply answers.
  listen_group(&home, "s-source", Some("1700000000001-om_synthetic_floor")).await;
  let topic_key = format!("{GROUP_KEY}-{OLD_ROOT}");
  home.listen(&FEISHU, &topic_key, "s-source", "Feishu topic", read_points(OLD_ROOT, None)).await;

  let next = home.elone_all("s-source").await;

  for key in [GROUP_KEY, topic_key.as_str()] {
    assert_eq!(home.listener(&FEISHU, key).expect("the place").session_id, next);
  }
  let top =
    person(MEMBER, message("om_synthetic_top", &recent_millis(1), None, "to the group", false));
  let in_topic = person(
    MEMBER,
    message(
      "om_synthetic_more",
      &recent_millis(2),
      Some((OLD_ROOT, OLD_THREAD)),
      "to the topic",
      false,
    ),
  );
  for payload in [&top, &in_topic] {
    assert_eq!(route(&home, &stub, payload).await.as_deref(), Some(next.as_str()), "{payload}");
  }
  assert_eq!(home.replaced("s-source").await, (Some(next.clone()), true));

  home.receive_pending(&next);
  let request = Request::builder()
    .method(Method::POST)
    .uri("/api/internal/feishu/reply")
    .header(header::CONTENT_TYPE, "application/json")
    .body(Body::from(
      json!({"session_id": next, "text": "the answer", "thread": "om_synthetic_root"}).to_string(),
    ))
    .expect("the request builds");
  let response = crate::platforms::feishu::api::routes_at(&home.handles, &stub.base_url)
    .oneshot(request)
    .await
    .expect("the router answers");

  let status = response.status();
  let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("the body reads");
  assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));
  let requests = stub.requests.lock().expect("the request log is not poisoned");
  assert!(requests.iter().any(|request| {
    request.method == "POST"
      && request.target == "/open-apis/im/v1/messages/om_synthetic_root/reply"
  }));
}

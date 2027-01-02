//! The cases of a new group message (`charliebot feishu reply --chat`): the send through the internal route and the
//! reply core, the place it registers, the replies that reach that place through the gateway event intake, and the
//! refusals that post nothing. The stub keeps every message of every group in one list, drops a repeated `uuid` as Feishu
//! does, and opens a topic on a root when a reply asks for one.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request as HttpRequest, StatusCode, header};
use charliebot_store::listener_files;
use charliebot_store::metadata::UtcDateTime;
use indexmap::IndexMap;
use serde_json::{Map, Value, json};
use tower::ServiceExt;

use crate::channel_service::ReplyBot;
use crate::listener::arrival::home_of;
use crate::platforms::feishu::adapter::{Bot, FeishuThreadAdapter, composite_id};
use crate::platforms::feishu::event::{self, RECEIVE_EVENT};
use crate::platforms::feishu::listener_intake::route_inbound;
use crate::platforms::feishu::listener_platform::resolve_link;
use crate::platforms::feishu::metadata::FEISHU_ORIGIN;
use crate::platforms::feishu::test_support::{Answer, Home, Recorded, Stub, serve};
use crate::platforms::feishu::thread_contract::FEISHU;
use crate::test_support::keyed_post_retry_delays_for_test;
use crate::thread_base::{ThreadAdapter, ThreadReplyError, load_chat_events};
use crate::thread_entry::{self, Request};
use crate::thread_event::ThreadEventData;
use charliebot_store::reply_order;

const TENANT: &str = "tk_synthetic";
const GROUP: &str = "oc_synthetic_group";
const OTHER_GROUP: &str = "oc_synthetic_other_group";
/// A group the bot is not in: its member read answers Feishu's code for that.
const OUTSIDE: &str = "oc_synthetic_outside";
/// A group the bot is in that holds nobody from `feishu.allowed_users`.
const STRANGERS: &str = "oc_synthetic_strangers";
/// A group whose member read passes and whose send answers Feishu's code for a bot outside the group.
const LEFT: &str = "oc_synthetic_left";
const OPERATOR: &str = "ou_0000000000000000000000000000000000000001";
const MEMBER: &str = "ou_synthetic_member";
const MEMBER_NAME: &str = "Synthetic Member";
const APP: &str = "cli_synthetic";
const BOT_OPEN: &str = "ou_synthetic_bot";
const SESSION: &str = "s-group-asker";
const LINK: &str = "https://charliebot.example/absolute_filepath/home/u/page.html";

#[derive(Default)]
struct Fake {
  messages: Vec<Value>,
  /// The message each `uuid` posted, which a repeat of the `uuid` answers again.
  uuids: HashMap<String, Value>,
  /// How many thread replies still fail before one passes.
  failing_replies: usize,
}

type Shared = Arc<Mutex<Fake>>;

struct Group {
  home: Home,
  stub: Stub,
  fake: Shared,
}

fn now_millis() -> u64 {
  (UtcDateTime::now().into_inner().unix_timestamp_nanos() / 1_000_000) as u64
}

fn ok(data: Value) -> Answer {
  Answer::json(json!({"code": 0, "data": data}))
}

fn refusal(code: i64, message: &str) -> Answer {
  Answer::json(json!({"code": code, "msg": message}))
}

fn text_of(message: &Value) -> String {
  let content: Value = serde_json::from_str(message["body"]["content"].as_str().unwrap()).unwrap();
  content["text"].as_str().unwrap().to_string()
}

impl Fake {
  fn find(&self, id: &str) -> Option<&Value> {
    self.messages.iter().find(|message| message["message_id"] == id)
  }

  /// A new message in `chat`, newer than every message the chat holds.
  fn push(
    &mut self,
    chat: &str,
    sender: &str,
    text: &str,
    root: Option<&str>,
    thread: Option<&str>,
  ) -> Value {
    let newest = self
      .messages
      .iter()
      .filter_map(|held| held["create_time"].as_str()?.parse::<u64>().ok())
      .max();
    let millis = now_millis().max(newest.map_or(0, |newest| newest + 1));
    let sender_type = if sender == APP { "app" } else { "user" };
    let id = format!("om_synthetic_{}", self.messages.len());
    let mut message = json!({
      "message_id": id,
      "chat_id": chat,
      "create_time": millis.to_string(),
      "msg_type": "text",
      "sender": {"id": sender, "sender_type": sender_type, "tenant_key": TENANT},
      "body": {"content": json!({"text": text}).to_string()},
    });
    if let Some(root) = root {
      message["root_id"] = json!(root);
    }
    if let Some(thread) = thread {
      message["thread_id"] = json!(thread);
    }
    self.messages.push(message.clone());
    message
  }

  /// The bot's post under `uuid`, or the post an earlier request under it made.
  fn post_once(&mut self, uuid: &str, post: impl FnOnce(&mut Self) -> Value) -> Answer {
    if let Some(message) = self.uuids.get(uuid) {
      return ok(message.clone());
    }
    let message = post(self);
    self.uuids.insert(uuid.to_string(), message.clone());
    ok(message)
  }

  /// A reply to `target`; `reply_in_thread` opens a topic on the root.
  fn reply(&mut self, target: &str, body: &Value) -> Value {
    let held = self.find(target).cloned().expect("a reply answers a stored message");
    let root = held["root_id"].as_str().unwrap_or(target).to_string();
    let chat = held["chat_id"].as_str().unwrap().to_string();
    let thread = (body["reply_in_thread"] == true).then(|| format!("omt_{root}"));
    if let Some(thread) = &thread {
      for message in &mut self.messages {
        if message["message_id"] == root.as_str() {
          message["thread_id"] = json!(thread);
        }
      }
    }
    let content: Value = serde_json::from_str(body["content"].as_str().unwrap()).unwrap();
    let text = content["text"].as_str().unwrap().to_string();
    self.push(&chat, APP, &text, Some(&root), thread.as_deref())
  }

  fn list(&self, query: &str) -> Answer {
    let mut items: Vec<Value> = if query.contains("container_id_type=thread") {
      self
        .messages
        .iter()
        .filter(|message| {
          message["thread_id"].as_str().is_some_and(|thread| query.contains(thread))
        })
        .cloned()
        .collect()
    } else {
      // The main chat leaves out a topic's replies; a plain quote reply stays in it.
      self
        .messages
        .iter()
        .filter(|message| query.contains(message["chat_id"].as_str().unwrap()))
        .filter(|message| message["thread_id"].is_null() || message["root_id"].is_null())
        .cloned()
        .collect()
    };
    items.sort_by_key(|message| message["create_time"].as_str().unwrap().to_string());
    if query.contains("ByCreateTimeDesc") {
      items.reverse();
    }
    ok(json!({"items": items, "has_more": false}))
  }
}

fn members(chat: &str) -> Answer {
  let member = json!({"member_id": MEMBER, "name": MEMBER_NAME});
  match chat {
    OUTSIDE => refusal(232011, "the bot is not in the chat"),
    STRANGERS => ok(json!({"items": [member], "has_more": false})),
    _ => ok(
      json!({"items": [{"member_id": OPERATOR, "name": "Synthetic Operator"}, member], "has_more": false}),
    ),
  }
}

fn answer(fake: &Shared, request: &Recorded) -> Answer {
  let mut fake = fake.lock().unwrap();
  let (path, query) = request.target.split_once('?').unwrap_or((&request.target, ""));
  let method = request.method.as_str();
  if path == "/open-apis/bot/v3/info" {
    return ok(json!({"bot": {"open_id": BOT_OPEN, "app_name": "SyntheticBot"}}));
  }
  if let Some(rest) = path.strip_prefix("/open-apis/im/v1/chats/") {
    return match rest.split_once('/') {
      Some((chat, "members")) => members(chat),
      _ => ok(json!({"name": "Synthetic Group", "tenant_key": TENANT})),
    };
  }
  let Some(rest) = path.strip_prefix("/open-apis/im/v1/messages") else {
    return refusal(99991672, "unexpected request");
  };
  let parts: Vec<&str> = rest.trim_start_matches('/').split('/').collect();
  match (method, parts.as_slice()) {
    ("POST", [""]) => {
      assert!(query.contains("receive_id_type=chat_id"), "{query}");
      let chat = request.body["receive_id"].as_str().unwrap().to_string();
      if chat == LEFT {
        return refusal(230002, "the bot is not in the chat");
      }
      let text = text_of(&json!({"body": {"content": request.body["content"]}}));
      fake.post_once(request.body["uuid"].as_str().unwrap(), |fake| {
        fake.push(&chat, APP, &text, None, None)
      })
    }
    ("POST", [target, "reply"]) => {
      if fake.failing_replies > 0 {
        fake.failing_replies -= 1;
        return refusal(99991400, "synthetic outage");
      }
      let target = target.to_string();
      fake.post_once(request.body["uuid"].as_str().unwrap(), |fake| {
        fake.reply(&target, &request.body)
      })
    }
    ("GET", [""]) => fake.list(query),
    ("GET", [id]) => match fake.find(id) {
      Some(message) => ok(json!({"items": [message]})),
      None => refusal(230001, "no such message"),
    },
    ("GET", [_, "reactions"]) => ok(json!({"items": [], "has_more": false})),
    ("POST", [_, "reactions"]) => ok(json!({"reaction_id": "r_synthetic"})),
    _ => refusal(99991672, "unexpected request"),
  }
}

impl Group {
  async fn start() -> Self {
    let fake = Shared::default();
    let served = Arc::clone(&fake);
    let stub = serve(move |request| answer(&served, request)).await;
    let home = Home::with_api(&stub);
    home.plain_session(SESSION).await;
    Self { home, stub, fake }
  }

  fn bot(&self) -> Bot {
    Bot::new(Arc::clone(&self.home.handles), self.stub.base_url.clone())
  }

  /// The new group message of `SESSION`, under the run's request id `request_id`.
  async fn post(
    &self,
    chat: &str,
    text: &str,
    request_id: Option<&str>,
  ) -> Result<Value, ThreadReplyError> {
    let request = Request {
      session_id: SESSION,
      text,
      request_id,
      run_started_at: None,
      agent_session: None,
      keep_language: None,
    };
    self.bot().post_new_message_with_caller_context(request, chat).await
  }

  /// The sends of new top-level messages the stub received, with the group each names.
  fn sends(&self) -> Vec<Recorded> {
    let requests = self.stub.requests.lock().unwrap();
    requests
      .iter()
      .filter(|request| {
        request.method == "POST" && request.target.starts_with("/open-apis/im/v1/messages?")
      })
      .cloned()
      .collect()
  }

  /// The thread replies the stub received.
  fn replies(&self) -> Vec<Recorded> {
    let requests = self.stub.requests.lock().unwrap();
    requests.iter().filter(|request| request.target.ends_with("/reply")).cloned().collect()
  }

  /// Every Feishu listener file of the home, by key.
  fn listener_keys(&self) -> Vec<String> {
    let home = home_of(&self.home.features).unwrap();
    listener_files::listener_keys(&home, FEISHU.name).unwrap()
  }

  /// A person's message in `GROUP`, stored where the reads see it, as the event the long connection delivers.
  fn write(
    &self,
    sender: &str,
    text: &str,
    root: Option<&str>,
    topic: bool,
    at_bot: bool,
  ) -> Value {
    let mut fake = self.fake.lock().unwrap();
    let thread = root.filter(|_| topic).map(|root| format!("omt_{root}"));
    if let Some(thread) = &thread {
      for message in &mut fake.messages {
        if Some(message["message_id"].as_str().unwrap()) == root {
          message["thread_id"] = json!(thread);
        }
      }
    }
    let content = if at_bot { format!("@_user_1 {text}") } else { text.to_string() };
    let stored = fake.push(GROUP, sender, &content, root, thread.as_deref());
    let mentions = if at_bot {
      json!([{"key": "@_user_1", "id": {"open_id": BOT_OPEN}, "name": "SyntheticBot"}])
    } else {
      json!([])
    };
    let mut message = json!({
      "message_id": stored["message_id"],
      "chat_id": GROUP,
      "chat_type": "group",
      "create_time": stored["create_time"],
      "message_type": "text",
      "content": stored["body"]["content"],
      "mentions": mentions,
    });
    if let Some(root) = root {
      message["root_id"] = json!(root);
    }
    if let Some(thread) = thread {
      message["thread_id"] = json!(thread);
    }
    json!({
      "schema": "2.0",
      "header": {"event_id": "ev_synthetic", "event_type": RECEIVE_EVENT, "tenant_key": TENANT},
      "event": {"sender": {"sender_id": {"open_id": sender}, "sender_type": "user"}, "message": message},
    })
  }

  /// Routes one event as the long connection does; returns the session that took it.
  async fn receive(&self, payload: &Value) -> Option<String> {
    let inbound = event::classify(payload, BOT_OPEN).expect("the event classifies");
    let adapter: Arc<dyn ThreadAdapter> = Arc::new(FeishuThreadAdapter::new(self.bot()));
    let allowed = IndexMap::from([(OPERATOR.to_string(), "tester".to_string())]);
    route_inbound(&adapter, &self.home.handles, &allowed, inbound).await.expect("the event routes")
  }

  /// A reply of `SESSION` below the root `root`.
  async fn answer(&self, root: &str, text: &str) -> Result<Value, ThreadReplyError> {
    self
      .bot()
      .post_reply_with_caller_context(SESSION, text, Some(root), None, None, None, None)
      .await
  }
}

fn sent_text(request: &Recorded) -> String {
  text_of(&json!({"body": {"content": request.body["content"]}}))
}

#[tokio::test]
async fn a_group_post_sends_one_message_and_listens_to_its_topic_alone() {
  let group = Group::start().await;
  let router = crate::platforms::feishu::api::routes_at(&group.home.handles, &group.stub.base_url);
  let request = HttpRequest::builder()
    .method(Method::POST)
    .uri("/api/internal/feishu/reply")
    .header(header::CONTENT_TYPE, "application/json")
    .body(Body::from(
      json!({"session_id": SESSION, "text": "which version?", "chat": GROUP}).to_string(),
    ))
    .unwrap();

  let response = router.oneshot(request).await.unwrap();
  let status = response.status();
  let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
  let readback: Value = serde_json::from_slice(&bytes).unwrap();

  assert_eq!(status, StatusCode::OK, "{readback}");
  let sends = group.sends();
  assert_eq!(sends.len(), 1);
  assert_eq!(sends[0].body["receive_id"], GROUP);
  // The group gets the session's text alone: no session line.
  assert_eq!(sent_text(&sends[0]), "which version?");
  let root = readback["message_id"].as_str().expect("the readback names the message").to_string();
  assert!(root.starts_with("om_"), "{readback}");
  assert_eq!(group.listener_keys(), [format!("{TENANT}-{GROUP}-{root}")]);
  let file = group.home.listener(&FEISHU, &format!("{TENANT}-{GROUP}-{root}")).unwrap();
  assert_eq!(file.session_id, SESSION);
  assert_eq!(file.label, format!("Feishu Synthetic Group topic {root}"));
  let created =
    group.fake.lock().unwrap().find(&root).unwrap()["create_time"].as_str().unwrap().to_string();
  assert_eq!(file.read_points.get(&root), Some(&composite_id(&created, &root)));
  let meta = group.home.meta(SESSION).await;
  assert!(
    meta.extra(FEISHU_ORIGIN).is_none_or(Value::is_null),
    "the session's origin stays as it was"
  );
}

#[tokio::test]
async fn replies_to_the_new_message_reach_the_session_and_its_reply_posts_below_the_root() {
  let group = Group::start().await;
  let sessions = group.home.features.store.load_session_metas(None).unwrap().len();
  let root = group.post(GROUP, "which version?", None).await.unwrap()["message_id"]
    .as_str()
    .unwrap()
    .to_string();

  let topic = group.write(MEMBER, "in the topic", Some(&root), true, false);
  assert_eq!(group.receive(&topic).await.as_deref(), Some(SESSION));
  let quote = group.write(MEMBER, "the new one", Some(&root), false, false);
  assert_eq!(group.receive(&quote).await.as_deref(), Some(SESSION));
  assert!(
    group.home.pending_follow_wakes(&FEISHU, SESSION).await > 0,
    "the replies wake the session"
  );
  let mention = group.write(OPERATOR, "and the date?", Some(&root), false, true);
  assert_eq!(group.receive(&mention).await.as_deref(), Some(SESSION), "the @ opens no new session");
  let summons = group.home.stored_event(SESSION, "and the date?");
  assert!(summons[FEISHU.name].get(FEISHU.mention_key).is_some(), "the @ is a summons: {summons}");
  let unrelated = group.write(MEMBER, "lunch?", None, false, false);
  assert_eq!(group.receive(&unrelated).await, None);

  let stored = group.home.stored(SESSION);
  for text in ["in the topic", "the new one", "and the date?"] {
    assert!(stored.contains(text), "{text} is stored: {stored}");
  }
  assert!(!stored.contains("lunch?"));
  let sessions_after = group.home.features.store.load_session_metas(None).unwrap().len();
  assert_eq!(sessions_after, sessions, "no other session opens");

  // The session's turn receives the stored replies, as its wake does.
  group.home.receive_pending(SESSION);
  group.answer(&root, "the new one, from Monday").await.expect("the reply passes the gate");
  let replies = group.replies();
  assert_eq!(replies.len(), 1);
  assert_eq!(replies[0].target, format!("/open-apis/im/v1/messages/{root}/reply"));
  assert_eq!(replies[0].body["reply_in_thread"], true);
  let events = load_chat_events(&group.home.features, SESSION).await.unwrap();
  let summon = events
    .iter()
    .find(|event| event.text_field("content").is_some_and(|text| text.contains("and the date?")));
  let block =
    summon.and_then(|event| event.field_value(FEISHU.name)).expect("the summon is stored");
  assert_eq!(
    block["root_id"],
    root.as_str(),
    "the reply in the topic answers the quote-reply summon"
  );
}

#[tokio::test]
async fn a_plain_quote_reply_that_no_event_delivered_holds_the_next_reply() {
  let group = Group::start().await;
  let root = group.post(GROUP, "which version?", None).await.unwrap()["message_id"]
    .as_str()
    .unwrap()
    .to_string();
  group.write(MEMBER, "the new one", Some(&root), false, false);

  let refused = group.answer(&root, "noted").await.unwrap_err();

  assert_eq!(refused.status, StatusCode::PRECONDITION_FAILED, "{refused}");
  assert!(group.replies().is_empty());
}

#[tokio::test]
async fn listening_to_the_new_message_reads_the_same_place_with_its_quote_replies_behind_it() {
  let group = Group::start().await;
  let root = group.post(GROUP, "which version?", None).await.unwrap()["message_id"]
    .as_str()
    .unwrap()
    .to_string();
  let quote = group.write(MEMBER, "the new one", Some(&root), false, false);
  let link = format!("https://ws.feishu.cn/messenger/?openChatId={GROUP}&messageId={root}");

  let place = resolve_link(&group.home.features, &link).await.unwrap().unwrap();

  assert_eq!(place.key, format!("{TENANT}-{GROUP}-{root}"));
  assert_eq!(place.label, format!("Feishu Synthetic Group topic {root}"));
  let message = &quote["event"]["message"];
  let newest =
    composite_id(message["create_time"].as_str().unwrap(), message["message_id"].as_str().unwrap());
  assert_eq!(place.newest, Some(newest), "an old quote reply is not unread after listening");
}

#[tokio::test]
async fn another_sessions_agent_may_not_post_to_a_group() {
  let group = Group::start().await;
  let request = Request {
    session_id: SESSION,
    text: "which version?",
    request_id: None,
    run_started_at: None,
    agent_session: Some("s-other-agent"),
    keep_language: None,
  };

  let refused = group.bot().post_new_message_with_caller_context(request, GROUP).await.unwrap_err();

  assert_eq!(refused.status, StatusCode::FORBIDDEN, "{refused}");
  assert!(group.sends().is_empty());
  assert!(group.listener_keys().is_empty());
}

#[tokio::test]
async fn a_long_text_posts_its_first_part_in_the_group_and_the_rest_in_the_topic() {
  let group = Group::start().await;
  let text = format!("{}\n\n{}", "a".repeat(20_000), "b".repeat(20_000));

  let readback = group.post(GROUP, &text, None).await.unwrap();

  assert_eq!(readback["chunks"], 2);
  let sends = group.sends();
  assert_eq!(sends.len(), 1);
  assert!(sent_text(&sends[0]).starts_with('a'));
  let replies = group.replies();
  assert_eq!(replies.len(), 1);
  assert!(replies[0].target.contains(readback["message_id"].as_str().unwrap()));
  assert!(sent_text(&replies[0]).starts_with('b'));
}

#[tokio::test]
async fn a_members_name_is_sent_as_a_mention() {
  let group = Group::start().await;

  group.post(GROUP, &format!("@{MEMBER_NAME} which version?"), None).await.unwrap();

  assert!(sent_text(&group.sends()[0]).contains(&format!("<at user_id=\"{MEMBER}\">")));
}

#[tokio::test]
async fn a_file_server_link_is_refused_in_a_group_with_other_people() {
  let group = Group::start().await;

  let refused = group.post(GROUP, &format!("the page: {LINK}"), None).await.unwrap_err();

  assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
  assert!(group.sends().is_empty());
  assert!(group.listener_keys().is_empty());
}

#[tokio::test]
async fn the_check_asks_for_a_cold_read_keyed_by_the_group() {
  let group = Group::start().await;
  let adapter = group.bot().adapter();

  let check = thread_entry::check_reply_to_thread(
    &adapter,
    &group.home.handles,
    SESSION,
    "which version?",
    None,
    Some(GROUP),
    None,
  )
  .await
  .unwrap();

  assert_eq!(check["read_required"], true, "{check}");
  assert_eq!(check["target"], format!("feishu:{GROUP}"));
  assert!(group.sends().is_empty(), "the check posts nothing");
}

#[tokio::test]
async fn a_bot_outside_the_group_and_a_group_without_an_allowed_person_are_refused() {
  let group = Group::start().await;
  for chat in [OUTSIDE, LEFT, STRANGERS] {
    let refused = group.post(chat, "which version?", Some("run-refused")).await.unwrap_err();
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{chat}: {refused}");
  }

  assert!(group.fake.lock().unwrap().messages.is_empty(), "no message posts");
  assert!(group.listener_keys().is_empty());
  assert!(!group.home.stored(SESSION).contains("which version?"), "no reply is stored");
}

#[tokio::test]
async fn a_repeat_posts_once_even_after_a_failure_and_two_groups_get_one_message_each() {
  let _delays = keyed_post_retry_delays_for_test([Duration::ZERO, Duration::ZERO]);
  let group = Group::start().await;
  let text = format!("{}\n\n{}", "a".repeat(20_000), "b".repeat(20_000));
  group.fake.lock().unwrap().failing_replies = 3;

  let failed = group.post(GROUP, &text, Some("run-1")).await.unwrap_err();
  let first = group.post(GROUP, &text, Some("run-1")).await.unwrap();
  let again = group.post(GROUP, &text, Some("run-1")).await.unwrap();
  let other = group.post(OTHER_GROUP, &text, Some("run-1")).await.unwrap();

  let root = first["message_id"].as_str().unwrap();
  assert!(failed.to_string().contains(root), "the failure names the posted message: {failed}");
  assert_eq!(again["message_id"], root);
  assert_ne!(other["message_id"], root);
  let fake = group.fake.lock().unwrap();
  let posted_in =
    |chat: &str| fake.messages.iter().filter(|message| message["chat_id"] == chat).count();
  assert_eq!(posted_in(GROUP), 2, "one message and its second part");
  assert_eq!(posted_in(OTHER_GROUP), 2);
}

#[tokio::test]
async fn a_post_leaves_a_summon_of_another_thread_unanswered_and_its_origin_unchanged() {
  let group = Group::start().await;
  let origin = json!({"tenant_key": TENANT, "chat_id": GROUP, "root_id": "om_synthetic_summon"});
  group
    .home
    .features
    .store
    .update_slot_fields_at(
      SESSION,
      FEISHU.name,
      Map::from_iter([(FEISHU_ORIGIN.to_string(), origin.clone())]),
      UtcDateTime::now(),
    )
    .await
    .unwrap()
    .unwrap();
  group
    .home
    .store_summon(SESSION, GROUP, "om_synthetic_summon", "1699999998000-om_synthetic_summon")
    .await;

  let readback = group.post(GROUP, "a new question", None).await.unwrap();

  assert_ne!(readback["message_id"], "om_synthetic_summon");
  assert_eq!(group.home.meta(SESSION).await.extra(FEISHU_ORIGIN), Some(&origin));
  let features = &group.home.features;
  let events = load_chat_events(features, SESSION).await.unwrap();
  let receipts = reply_order::running_receipts(&features.store, SESSION, &events).unwrap();
  let [receipt] = receipts.as_slice() else { panic!("the summon's run received it: {receipts:?}") };
  let summon = events
    .iter()
    .find(|event| event.text_field("id") == Some(receipt.input_event_id.as_str()))
    .unwrap();
  let block = summon.field_value(FEISHU.name).unwrap();
  assert!(
    !thread_entry::replied(&FEISHU, receipt, &block, events.as_slice()).unwrap(),
    "the summon stays unanswered"
  );
  let requests = group.stub.requests.lock().unwrap();
  assert!(
    requests.iter().all(|request| !request.target.contains("reactions")),
    "the summon's ack stays lit"
  );
}

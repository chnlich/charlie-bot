//! Feishu's fixture for the shared operator-DM scenarios (`listener/operator_dm_scenarios.rs`), and the cases of its
//! reply chains. The stub keeps every message of every one-to-one chat in one list, and refuses the member read of a
//! one-to-one chat.

use std::sync::{Arc, Mutex};

use indexmap::IndexMap;
use serde_json::{Value, json};

use crate::channel_harness::ChannelHome;
use crate::listener::operator_dm_scenarios::{DmFixture, Posted, Sender, operator_dm_scenarios};
use crate::platforms::feishu::adapter::{Bot, FeishuThreadAdapter, composite_id};
use crate::platforms::feishu::event::{self, RECEIVE_EVENT};
use crate::platforms::feishu::listener_intake::route_inbound;
use crate::platforms::feishu::test_support::{Answer, Home, Recorded, Stub, serve};
use crate::platforms::feishu::thread_contract::FEISHU;
use crate::thread_base::{ThreadAdapter, ThreadPlatform};
use crate::thread_entry;
use charliebot_store::metadata::UtcDateTime;

const DM_CHAT: &str = "oc_dm_operator";
const OTHER_CHAT: &str = "oc_dm_other";
const OPERATOR: &str = "ou_0000000000000000000000000000000000000001";
const PERSON: &str = "ou_synthetic_person";
const APP: &str = "cli_synthetic";
const TOPIC: &str = "omt_dm_topic";
const TENANT: &str = "tk_synthetic";

type Messages = Arc<Mutex<Vec<Value>>>;

struct FeishuDm {
  home: Home,
  stub: Stub,
  messages: Messages,
}

fn now_millis() -> u64 {
  (UtcDateTime::now().into_inner().unix_timestamp_nanos() / 1_000_000) as u64
}

/// The `om_` id of an id that may carry its creation time.
fn om(id: &str) -> &str {
  FEISHU.id_key.bare(id)
}

/// One message as the Open API returns it.
fn item(id: &str, chat: &str, sender: &str, millis: u64, text: &str, root: Option<&str>) -> Value {
  let sender_type = if sender == APP { "app" } else { "user" };
  let mut item = json!({
    "message_id": id,
    "chat_id": chat,
    "create_time": millis.to_string(),
    "msg_type": "text",
    "sender": {"id": sender, "sender_type": sender_type, "tenant_key": TENANT},
    "body": {"content": json!({"text": text}).to_string()},
  });
  if let Some(root) = root {
    item["root_id"] = json!(root);
  }
  item
}

fn find(messages: &[Value], id: &str) -> Option<Value> {
  messages.iter().find(|message| message["message_id"] == id).cloned()
}

/// Stores a message the bot sends, under the next `om_bot_` id.
fn bot_message(messages: &mut Vec<Value>, chat: &str, body: &Value, root: Option<&str>) -> Value {
  let content: Value = serde_json::from_str(body["content"].as_str().unwrap()).unwrap();
  let id = format!("om_bot_{}", messages.len());
  let text = content["text"].as_str().unwrap();
  // The bot's post is newer than every message already in the chat, a delivered one included.
  let newest =
    messages.iter().filter_map(|held| held["create_time"].as_str()?.parse::<u64>().ok()).max();
  let millis = now_millis().max(newest.map_or(0, |newest| newest + 1));
  let message = item(&id, chat, APP, millis, text, root);
  messages.push(message.clone());
  message
}

fn answer(messages: &Messages, request: &Recorded) -> Answer {
  let mut messages = messages.lock().unwrap();
  let (path, query) = request.target.split_once('?').unwrap_or((&request.target, ""));
  let ok = |data: Value| Answer::json(json!({"code": 0, "data": data}));
  let rest = path.strip_prefix("/open-apis/im/v1/messages").unwrap_or("unknown");
  match (request.method.as_str(), rest.trim_start_matches('/').split_once('/')) {
    ("POST", None) if rest.is_empty() => {
      assert_eq!(request.body["receive_id"], OPERATOR);
      ok(bot_message(&mut messages, DM_CHAT, &request.body, None))
    }
    ("POST", Some((target, "reply"))) => {
      let target = find(&messages, target).expect("a reply answers a stored message");
      let root = target["root_id"].as_str().or(target["message_id"].as_str()).unwrap().to_string();
      let chat = target["chat_id"].as_str().unwrap().to_string();
      ok(bot_message(&mut messages, &chat, &request.body, Some(&root)))
    }
    ("GET", None) if rest.is_empty() => {
      let mut items: Vec<Value> = messages
        .iter()
        .filter(|message| {
          // A topic is its own container, and the chat listing leaves out its replies.
          if query.contains("container_id_type=thread") {
            message["thread_id"].as_str().is_some_and(|thread| query.contains(thread))
          } else {
            (message["thread_id"].is_null() || message["root_id"].is_null())
              && query.contains(message["chat_id"].as_str().unwrap())
          }
        })
        .cloned()
        .collect();
      items.sort_by_key(|message| message["create_time"].as_str().unwrap().to_string());
      items.reverse();
      ok(json!({"items": items, "has_more": false}))
    }
    ("GET", None) => match find(&messages, rest.trim_start_matches('/')) {
      Some(message) => ok(json!({"items": [message]})),
      None => Answer::json(json!({"code": 230002, "msg": "no such message"})),
    },
    _ => Answer::json(json!({"code": 232011, "msg": "not served for a one-to-one chat"})),
  }
}

impl FeishuDm {
  /// Stores a person's message and delivers its event.
  async fn event(
    &self,
    channel: &str,
    sender: &str,
    id: &str,
    text: &str,
    root: Option<&str>,
    parent: Option<&str>,
  ) -> Option<String> {
    let (millis, id) = id.split_once('-').expect("a delivered id carries its time");
    let root = root.map(om);
    let message = item(id, channel, sender, millis.parse().unwrap(), text, root);
    {
      let mut messages = self.messages.lock().unwrap();
      messages.retain(|held| held["message_id"] != id);
      messages.push(message);
    }
    self.route(channel, sender, millis, id, text, root, parent, None).await
  }

  /// Delivers the event of one message.
  #[allow(clippy::too_many_arguments)]
  async fn route(
    &self,
    channel: &str,
    sender: &str,
    millis: &str,
    id: &str,
    text: &str,
    root: Option<&str>,
    parent: Option<&str>,
    topic: Option<&str>,
  ) -> Option<String> {
    let mut event = json!({
      "message_id": id,
      "chat_id": channel,
      "chat_type": "p2p",
      "create_time": millis,
      "message_type": "text",
      "content": json!({"text": text}).to_string(),
    });
    if let Some(root) = root {
      event["root_id"] = json!(root);
      event["parent_id"] = json!(parent.map_or(root, om));
    }
    if let Some(topic) = topic {
      event["thread_id"] = json!(topic);
    }
    let payload = json!({
      "header": {"event_type": RECEIVE_EVENT, "tenant_key": TENANT},
      "event": {"sender": {"sender_id": {"open_id": sender}, "sender_type": "user"}, "message": event},
    });
    let inbound = event::classify(&payload, "ou_synthetic_bot").expect("the event classifies");
    let allowed = IndexMap::from([(OPERATOR.to_string(), "tester".to_string())]);
    route_inbound(&self.adapter(), &self.home.handles, &allowed, inbound)
      .await
      .expect("the event is handled")
  }

  async fn reply(&self, session_id: &str, text: &str, request_id: &str) {
    thread_entry::post_reply_to_thread(
      &self.adapter(),
      &self.home.handles,
      session_id,
      text,
      None,
      Some(request_id),
      None,
      &[],
      None,
    )
    .await
    .expect("the reply posts");
  }
}

impl DmFixture for FeishuDm {
  async fn start() -> Self {
    let messages = Messages::default();
    let served = Arc::clone(&messages);
    let stub = serve(move |request| answer(&served, request)).await;
    let home = Home::with_api(&stub);
    Self { home, stub, messages }
  }

  fn home(&self) -> &ChannelHome {
    &self.home
  }

  fn platform(&self) -> &'static ThreadPlatform {
    &FEISHU
  }

  fn adapter(&self) -> Arc<dyn ThreadAdapter> {
    Arc::new(FeishuThreadAdapter::new(Bot::new(
      Arc::clone(&self.home.handles),
      self.stub.base_url.clone(),
    )))
  }

  fn dm_channel(&self) -> String {
    DM_CHAT.to_string()
  }

  fn other_dm_channel(&self) -> String {
    OTHER_CHAT.to_string()
  }

  fn listener_key(&self, root: &str) -> String {
    format!("{TENANT}-{DM_CHAT}.dm-{}", om(root))
  }

  fn origin_of(&self, root: &str) -> Value {
    json!({"tenant_key": TENANT, "chat_id": format!("{DM_CHAT}.dm"), "root_id": om(root)})
  }

  fn posted(&self) -> Vec<Posted> {
    let messages = self.messages.lock().unwrap();
    let composite = |message: &Value| {
      composite_id(
        message["create_time"].as_str().unwrap(),
        message["message_id"].as_str().unwrap(),
      )
    };
    messages
      .iter()
      .filter(|message| message["sender"]["sender_type"] == "app")
      .map(|message| {
        let content: Value =
          serde_json::from_str(message["body"]["content"].as_str().unwrap()).unwrap();
        Posted {
          channel: message["chat_id"].as_str().unwrap().to_string(),
          text: content["text"].as_str().unwrap().to_string(),
          root: message["root_id"].as_str().map(|root| composite(&find(&messages, root).unwrap())),
          id: composite(message),
        }
      })
      .collect()
  }

  fn message_id(&self, offset: u32) -> String {
    composite_id(
      &(now_millis() / 1000 * 1000 + 5000 + u64::from(offset % 1000)).to_string(),
      &format!("om_in_{offset}"),
    )
  }

  async fn deliver(
    &self,
    channel: &str,
    sender: Sender,
    id: &str,
    text: &str,
    root: Option<&str>,
  ) -> Option<String> {
    let sender = match sender {
      Sender::Operator => OPERATOR,
      Sender::Person => PERSON,
    };
    self.event(channel, sender, id, text, root, None).await
  }

  fn hold_unread(&self, root: &str, id: &str, text: &str) {
    let (millis, id) = id.split_once('-').expect("an unread id carries its time");
    let mut messages = self.messages.lock().unwrap();
    messages.retain(|message| message["message_id"] == om(root));
    messages.push(item(id, DM_CHAT, OPERATOR, millis.parse().unwrap(), text, Some(om(root))));
  }
}

operator_dm_scenarios!(FeishuDm);

#[tokio::test]
async fn a_failure_after_the_post_names_the_posted_message() {
  for (missing, names_id) in [
    ("/message_id", false),
    ("/create_time", true),
    ("/chat_id", true),
    ("/sender/tenant_key", true),
  ] {
    let stub = serve(move |request| {
      let mut message = item("om_posted", DM_CHAT, APP, 1, "q", None);
      let (parent, name) = missing.rsplit_once('/').unwrap();
      message.pointer_mut(parent).unwrap().as_object_mut().unwrap().remove(name);
      assert_eq!(request.method, "POST");
      Answer::json(json!({"code": 0, "data": message}))
    })
    .await;
    let home = Home::with_api(&stub);
    let adapter = FeishuThreadAdapter::new(Bot::new(Arc::clone(&home.handles), &stub.base_url));

    let error = adapter.open_operator_dm("q", "key#1", "s-dm").await.unwrap_err().to_string();

    assert!(error.contains("posted"), "{missing}: {error}");
    assert_eq!(error.contains("om_posted"), names_id, "{missing}: {error}");
  }
}

#[tokio::test]
async fn an_answer_in_a_topic_of_the_dm_reaches_the_chains_session() {
  let (fixture, root) = started().await;

  let id = fixture.message_id(1);
  let (millis, id) = id.split_once('-').unwrap();
  let mut answered =
    item(id, DM_CHAT, OPERATOR, millis.parse().unwrap(), "in the topic", Some(om(&root)));
  answered["thread_id"] = json!(TOPIC);
  {
    let mut messages = fixture.messages.lock().unwrap();
    // "Reply in topic" opens a topic on the root, so the root names it too.
    messages[0]["thread_id"] = json!(TOPIC);
    messages.push(answered);
  }
  let landed = fixture
    .route(DM_CHAT, OPERATOR, millis, id, "in the topic", Some(om(&root)), None, Some(TOPIC))
    .await;

  assert_eq!(landed.as_deref(), Some("s-dm"));
  assert!(fixture.home.stored("s-dm").contains("in the topic"));
}

#[tokio::test]
async fn an_empty_allowed_users_refuses_the_reply_and_posts_nothing() {
  let (fixture, _) = started().await;
  fixture.home.plain_session("s-new").await;
  let home = fixture.home.features.config.get().unwrap().charliebot_home.clone();
  std::fs::write(home.join("config.yaml"), "feishu:\n  allowed_users: {}\n").unwrap();

  for (session, request) in [("s-new", "opening"), ("s-dm", "in-place")] {
    let refused = thread_entry::post_reply_to_thread(
      &fixture.adapter(),
      &fixture.home.handles,
      session,
      "anyone?",
      None,
      Some(request),
      None,
      &[],
      None,
    )
    .await;
    assert!(refused.is_err(), "{session}");
  }
  assert_eq!(fixture.posted().len(), 1, "only the earlier root is posted");
}

/// A home whose session `s-dm` has started its operator DM, and the root message's id.
async fn started() -> (FeishuDm, String) {
  let fixture = FeishuDm::start().await;
  fixture.home.plain_session("s-dm").await;
  fixture.reply("s-dm", "the question", "start").await;
  let root = fixture.posted()[0].id.clone();
  (fixture, root)
}

#[tokio::test]
async fn an_answer_to_the_bots_second_post_in_a_chain_reaches_the_session() {
  let (fixture, root) = started().await;
  fixture.reply("s-dm", "a follow-up", "second").await;
  let second = fixture.posted()[1].id.clone();

  let landed = fixture
    .event(DM_CHAT, OPERATOR, &fixture.message_id(1), "to the second", Some(&root), Some(&second))
    .await;

  assert_eq!(landed.as_deref(), Some("s-dm"));
  assert!(fixture.home.stored("s-dm").contains("to the second"));
}

#[tokio::test]
async fn an_answer_to_the_operators_own_message_in_a_chain_reaches_the_session() {
  let (fixture, root) = started().await;
  let first = fixture.message_id(1);
  fixture.event(DM_CHAT, OPERATOR, &first, "first thought", Some(&root), None).await;

  let landed = fixture
    .event(DM_CHAT, OPERATOR, &fixture.message_id(2), "and more", Some(&root), Some(&first))
    .await;

  assert_eq!(landed.as_deref(), Some("s-dm"));
  assert!(fixture.home.stored("s-dm").contains("and more"));
}

#[tokio::test]
async fn two_sessions_with_places_in_one_chat_receive_only_their_own_answers() {
  let (fixture, root_a) = started().await;
  fixture.home.plain_session("s-other").await;
  fixture.reply("s-other", "another question", "other-start").await;
  let root_b = fixture.posted()[1].id.clone();

  let a =
    fixture.event(DM_CHAT, OPERATOR, &fixture.message_id(1), "for a", Some(&root_a), None).await;
  let b =
    fixture.event(DM_CHAT, OPERATOR, &fixture.message_id(2), "for b", Some(&root_b), None).await;

  assert_eq!((a.as_deref(), b.as_deref()), (Some("s-dm"), Some("s-other")));
  let (stored_a, stored_b) = (fixture.home.stored("s-dm"), fixture.home.stored("s-other"));
  assert!(stored_a.contains("for a") && !stored_a.contains("for b"), "{stored_a}");
  assert!(stored_b.contains("for b") && !stored_b.contains("for a"), "{stored_b}");
}

#[tokio::test]
async fn the_session_an_answer_starts_replies_in_the_chain() {
  let fixture = FeishuDm::start().await;
  let dm =
    fixture.adapter().open_operator_dm("report", "report#1", "s-gone").await.unwrap().unwrap();
  let id = fixture.message_id(1);
  let session = fixture.event(DM_CHAT, OPERATOR, &id, "thanks", Some(&dm.root_id), None).await;
  let session = session.expect("a session starts");

  let inputs: Vec<String> = fixture
    .home
    .events(&session)
    .iter()
    .filter(|event| event["type"] == "agent_message")
    .map(|event| event["id"].as_str().unwrap().to_string())
    .collect();
  let inputs: Vec<&str> = inputs.iter().map(String::as_str).collect();
  fixture.home.launch_run(&session, "run-1", &inputs, &UtcDateTime::now().to_str());

  // The reply entry also records a topic id for a summoned thread; a direct-message chain has none.
  let bot = Bot::new(Arc::clone(&fixture.home.handles), fixture.stub.base_url.clone());
  bot
    .post_reply_with_caller_context(&session, "done", None, None, None, None)
    .await
    .expect("the reply posts");
}

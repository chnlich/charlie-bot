//! Feishu's fixture for the shared operator-DM scenarios (`listener/operator_dm_scenarios.rs`), and the cases of its
//! reply chains. The stub keeps every message of every one-to-one chat in one list, and refuses the member read of a
//! one-to-one chat.

use std::sync::{Arc, Mutex};

use indexmap::IndexMap;
use serde_json::{Value, json};

use crate::channel_harness::ChannelHome;
use crate::channel_service::ReplyBot;
use crate::listener::operator_dm_scenarios::{
  DmFixture, Posted, Sender, launch, operator_dm_scenarios, send, started,
};
use crate::platforms::feishu::adapter::{Bot, FeishuThreadAdapter, composite_id};
use crate::platforms::feishu::event::{self, RECEIVE_EVENT};
use crate::platforms::feishu::listener_intake::route_inbound;
use crate::platforms::feishu::test_support::{Answer, Home, Recorded, Stub, serve};
use crate::platforms::feishu::thread_contract::FEISHU;
use crate::thread_base::{ThreadAdapter, ThreadPlatform};
use charliebot_store::metadata::UtcDateTime;

const DM_CHAT: &str = "oc_dm_operator";
const OPERATOR: &str = "ou_0000000000000000000000000000000000000001";
const APP: &str = "cli_synthetic";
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
  fn bot(&self) -> Bot {
    Bot::new(Arc::clone(&self.home.handles), self.stub.base_url.clone())
  }
}

impl DmFixture for FeishuDm {
  const PLATFORM: &'static ThreadPlatform = &FEISHU;
  const DM_CHANNEL: &'static str = DM_CHAT;
  const OTHER_DM_CHANNEL: &'static str = "oc_dm_other";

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

  fn adapter(&self) -> Arc<dyn ThreadAdapter> {
    Arc::new(FeishuThreadAdapter::new(self.bot()))
  }

  fn listener_key(root: &str) -> String {
    format!("{TENANT}-{DM_CHAT}.dm-{}", om(root))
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

  fn write(
    &self,
    channel: &str,
    sender: Sender,
    id: &str,
    text: &str,
    answered: Option<&str>,
  ) -> Value {
    let sender = match sender {
      Sender::Operator => OPERATOR,
      Sender::Person => "ou_synthetic_person",
    };
    let (millis, id) = id.split_once('-').expect("a written id carries its time");
    let mut messages = self.messages.lock().unwrap();
    // A message names the root of the chain it answers in, whichever message of it is answered.
    let held = answered.and_then(|answered| find(&messages, om(answered)));
    let root = held.as_ref().and_then(|held| held["root_id"].as_str()).or(answered.map(om));
    let message = item(id, channel, sender, millis.parse().unwrap(), text, root);
    messages.retain(|held| held["message_id"] != id);
    messages.push(message.clone());
    message
  }

  async fn receive(&self, mut message: Value) -> Option<String> {
    let sender = message["sender"]["id"].take();
    message["chat_type"] = json!("p2p");
    message["message_type"] = message["msg_type"].take();
    message["content"] = message["body"]["content"].take();
    let payload = json!({
      "header": {"event_type": RECEIVE_EVENT, "tenant_key": TENANT},
      "event": {"sender": {"sender_id": {"open_id": sender}, "sender_type": "user"}, "message": message},
    });
    let inbound = event::classify(&payload, "ou_synthetic_bot").expect("the event classifies");
    let allowed = IndexMap::from([(OPERATOR.to_string(), "tester".to_string())]);
    route_inbound(&self.adapter(), &self.home.handles, &allowed, inbound)
      .await
      .expect("the event is handled")
  }
}

operator_dm_scenarios!(FeishuDm);
operator_dm_scenarios!(FeishuDm, two_sessions_in_one_dm_keep_their_answers_apart);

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

/// "Reply in topic" opens a topic on the root, so the root and the answer both name it.
#[tokio::test]
async fn an_answer_in_a_topic_of_the_dm_reaches_the_chains_session() {
  let (fixture, root) = started::<FeishuDm>().await;
  let id = fixture.message_id(1);
  let mut message =
    fixture.write(DM_CHAT, Sender::Operator, &id, "in the topic", Some(root.as_str()));
  message["thread_id"] = json!("omt_dm_topic");
  for held in fixture.messages.lock().unwrap().iter_mut() {
    held["thread_id"] = json!("omt_dm_topic");
  }

  assert_eq!(fixture.receive(message).await.as_deref(), Some("s-dm"));

  assert!(fixture.home.stored("s-dm").contains("in the topic"));
}

#[tokio::test]
async fn an_empty_allowed_users_refuses_the_reply_and_posts_nothing() {
  let (fixture, _) = started::<FeishuDm>().await;
  fixture.home.plain_session("s-new").await;
  let home = fixture.home.features.config.get().unwrap().charliebot_home.clone();
  std::fs::write(home.join("config.yaml"), "feishu:\n  allowed_users: {}\n").unwrap();

  for session in ["s-new", "s-dm"] {
    send(&fixture, session, "anyone?", "refused").await.expect_err(session);
  }

  assert_eq!(fixture.posted().len(), 1, "only the earlier root is posted");
}

/// The reply entry also records a topic id for a summoned thread; a direct-message chain has none.
#[tokio::test]
async fn the_session_an_answer_starts_replies_in_the_chain() {
  let fixture = FeishuDm::start().await;
  let root = fixture.open("report", "s-gone").await.root_id;
  let session = fixture.answer(&root, &fixture.message_id(1), "thanks").await;
  let session = session.expect("a session starts");
  launch(&fixture, &session);

  let bot = fixture.bot();
  bot
    .post_reply_with_caller_context(&session, "done", None, None, None, None, None)
    .await
    .expect("the reply posts");
}

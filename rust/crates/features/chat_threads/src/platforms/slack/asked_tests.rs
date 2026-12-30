//! `asked_by` drafts end to end: the draft routes over the Slack sender and a fake Slack. A message that the operator
//! asked for goes out without a click; any other event is refused and nothing is posted. The asked-by route also answers
//! what the operator was looking at, and only what is older than their words.

use std::fs::File;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, Uri, header};
use axum::{Json, Router};
use charliebot_agents::test_scripted::{ScriptRecord, TOOL_LESS_TYPE, register_scripted_types};
use charliebot_core::event_types;
use charliebot_core::run_token::CALLER_SESSION_HEADER;
use charliebot_services::test_home::features_over;
use charliebot_services::{FeatureContext, Late, RuntimeHooks};
use charliebot_store::control_events::{ACTOR_AGENT, ACTOR_USER, build_control_event};
use charliebot_store::metadata::TaskProfile;
use charliebot_store::waiting_item_id::item_id;
use charliebot_store::{CreateTask, TaskCaller};
use charliebot_tasks::task_runtime::TaskRuntime;
use charliebot_tasks::test_support::task_runtime_over;
use serde_json::{Map, Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tower::ServiceExt;

use super::{config, draft};

const BACKEND: &str = "synthetic-backend";
const KEY: &str = "synthetic-access-key";
const BODY: &str = "[AI auto reply] Please grant access to the synthetic room.";

struct Harness {
  _home: TempDir,
  features: Arc<FeatureContext>,
  tasks: Arc<TaskRuntime>,
  /// The arguments of the send tool's calls.
  posts: Arc<Mutex<Vec<Value>>>,
}

impl Harness {
  async fn start() -> Self {
    let posts = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&posts);
    let slack = Router::new().fallback(move |uri: Uri, body: String| {
      let recorded = Arc::clone(&recorded);
      async move {
        Json(match uri.path().rsplit('/').next().unwrap_or_default() {
          "auth.test" => json!({"ok": true, "user_id": "U_OPERATOR"}),
          "conversations.open" => json!({"ok": true, "channel": {"id": "D1"}}),
          "mcp" => {
            let call: Value = serde_json::from_str(&body).unwrap();
            recorded.lock().unwrap().push(call["params"]["arguments"].clone());
            let context = json!({"message_context": {"message_ts": "1700000000.000200"}});
            json!({"jsonrpc": "2.0", "id": 1, "result": {"content": [{"type": "text", "text": context.to_string()}]}})
          }
          _ => json!({"ok": false, "error": "not_scripted"}),
        })
      }
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/api/", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, slack).await.unwrap() });

    let home = tempfile::tempdir().unwrap();
    let config = format!(
      "slack:\n  allowed_user_ids: [U_OPERATOR]\nbackends:\n  options:\n    - {{id: {BACKEND}, label: B, type: \
       {TOOL_LESS_TYPE}, model: scripted}}\n"
    );
    std::fs::write(home.path().join("config.yaml"), config).unwrap();
    std::fs::write(
      home.path().join("credentials.yaml"),
      format!("charliebot:\n  access_key: {KEY}\nslack:\n  user_token: synthetic-user\n"),
    )
    .unwrap();
    let mut hooks = RuntimeHooks::new();
    hooks.install_package("features.taste", charliebot_taste::register).unwrap();
    let late = Late::new();
    hooks
      .install_package("features.drafts", |hooks| charliebot_drafts::register(hooks, &late))
      .unwrap();
    let unused = Arc::new(|_: &_| anyhow::bail!("this test calls no model"));
    register_scripted_types(&mut hooks, unused, Arc::new(ScriptRecord::default())).unwrap();
    hooks.config_section(config::section()).unwrap();
    hooks
      .draft_platform(
        config::NAME,
        draft::platform_factory_over(base.clone(), format!("{base}mcp")),
      )
      .unwrap();
    let features = features_over(home.path(), Arc::new(hooks));
    let tasks = task_runtime_over(Arc::clone(&features));
    late.set(Arc::clone(&tasks));
    Harness { _home: home, features, tasks, posts }
  }

  async fn session(&self, name: &str) -> String {
    let task = CreateTask {
      request_id: name.to_string(),
      task_parent_id: None,
      profile: TaskProfile::Manager,
      task: None,
      name: Some(name.to_string()),
      backend: Some(BACKEND.to_string()),
      group: None,
      session_id: None,
    };
    self.features.store.create_task(task, TaskCaller::System, Map::new()).await.unwrap().id
  }

  /// Appends one event and returns its number in the session.
  async fn append(&self, session: &str, event: Value) -> u64 {
    let number = self.features.store.load_chat_events_sync(session).unwrap().len();
    self.features.store.append_chat_event(session, event).await.unwrap();
    number as u64
  }

  /// A message typed on the web page.
  async fn typed(&self, session: &str, mode: Option<&str>) -> u64 {
    self.wrote(session, "Send the access request to the room.", mode).await
  }

  async fn wrote(&self, session: &str, text: &str, mode: Option<&str>) -> u64 {
    let content = ("content".to_string(), json!(text));
    let mode = mode.map(|mode| (event_types::INPUT_MODE.to_string(), json!(mode)));
    let payload = std::iter::once(content).chain(mode);
    self
      .append(
        session,
        build_control_event(event_types::USER, ACTOR_USER, session, None, None, payload),
      )
      .await
  }

  /// A chat message whose sender the server recorded as `role`, or an agent message without a platform block.
  async fn arrived(&self, session: &str, role: Option<&str>, text: &str) -> u64 {
    let block = role.map(|role| ("slack".to_string(), json!({"sender_role": role})));
    let payload = std::iter::once(("content".to_string(), json!(text))).chain(block);
    self
      .append(
        session,
        build_control_event(event_types::AGENT_MESSAGE, ACTOR_AGENT, session, None, None, payload),
      )
      .await
  }

  /// One POST with the access key, as `caller`'s process.
  async fn post(&self, caller: &str, path: &str, body: Value) -> (StatusCode, Value) {
    let router = self
      .features
      .hooks
      .routers()
      .iter()
      .fold(Router::new(), |router, route| router.merge((route.build)(&self.features)));
    let request = Request::post(path)
      .header(header::CONTENT_TYPE, "application/json")
      .header(header::AUTHORIZATION, format!("Bearer {KEY}"))
      .header(CALLER_SESSION_HEADER, caller)
      .body(Body::from(body.to_string()))
      .unwrap();
    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
  }

  async fn asked(
    &self,
    caller: &str,
    session: &str,
    event: u64,
    target: &Value,
  ) -> (StatusCode, Value) {
    let body =
      json!({"session_id": session, "platform": "slack", "target": target, "asked_by": event});
    self.post(caller, "/api/internal/drafts/asked-by", body).await
  }

  async fn register(
    &self,
    session: &str,
    event: u64,
    target: &Value,
    text: &str,
  ) -> (StatusCode, Value) {
    let body = json!({
      "session_id": session, "platform": "slack", "target": target, "body": text, "asked_by": event,
    });
    self.post(session, "/api/internal/drafts", body).await
  }

  async fn send(&self, session: &str, draft_id: &str) -> (StatusCode, Value) {
    self.post(session, &format!("/api/sessions/{session}/drafts/{draft_id}/send"), json!({})).await
  }

  /// The block of the asked-by route for `event`: each message as its `from` and its text.
  async fn block(
    &self,
    session: &str,
    event: u64,
    replaces: Option<&str>,
  ) -> Vec<(String, String)> {
    let body = json!({
      "session_id": session, "platform": "slack", "target": {"channel": "C1"}, "asked_by": event,
      "replaces": replaces,
    });
    let (status, value) = self.post(session, "/api/internal/drafts/asked-by", body).await;
    assert_eq!(status, StatusCode::OK, "{value}");
    let text = |message: &Value, field: &str| message[field].as_str().unwrap().to_string();
    let messages = value["messages"].as_array().unwrap();
    messages.iter().map(|message| (text(message, "from"), text(message, "text"))).collect()
  }

  /// A card with `text`, as a session registers it, and its id.
  async fn card(&self, session: &str, text: &str) -> String {
    let body = json!({
      "session_id": session, "platform": "slack", "target": {"channel": "C1"}, "body": text,
    });
    let (status, draft) = self.post(session, "/api/internal/drafts", body).await;
    assert_eq!(status, StatusCode::OK, "{draft}");
    draft["draft_id"].as_str().unwrap().to_string()
  }

  /// A page with a link, a folded part and parts that are no text; its file-server address.
  fn page(&self, name: &str) -> String {
    let path = self._home.path().join(name);
    std::fs::write(
      &path,
      "<style>p{color:red}</style><p>For <a href=\"https://chat.example/D1?a=1&amp;b=2\">Ada</a>:</p>\
       <details><summary>Draft</summary><p>The room is open.</p></details><script>let x;</script>",
    )
    .unwrap();
    format!("/absolute_filepath{}", path.display())
  }

  fn posts(&self) -> Vec<Value> {
    self.posts.lock().unwrap().clone()
  }
}

/// Each target shape, asked for on the web page (`typed`) or in a chat place: one post, and no second one.
async fn assert_asked_message_is_sent_once(typed: bool) {
  for target in [
    json!({"channel": "C1"}),
    json!({"users": ["U1"]}),
    json!({"users": ["U1", "U2"]}),
    json!({"channel": "C1", "thread": "1700000000.000100"}),
  ] {
    let harness = Harness::start().await;
    let session = harness.session("asked").await;
    let event = if typed {
      harness.typed(&session, None).await
    } else {
      harness.arrived(&session, Some("operator"), "Send the access request to the room.").await
    };

    let (status, words) = harness.asked(&session, &session, event, &target).await;
    assert_eq!(status, StatusCode::OK, "{words}");
    assert!(words["messages"].to_string().contains("Send the access request"), "{words}");

    if let Some(thread) = target["thread"].as_str() {
      assert!(words["place"].as_str().unwrap().contains(thread), "{words}");
    }
    let (status, draft) = harness.register(&session, event, &target, BODY).await;
    assert_eq!(status, StatusCode::OK, "{draft}");
    let (status, sent) = harness.send(&session, draft["draft_id"].as_str().unwrap()).await;
    assert_eq!(status, StatusCode::OK, "{sent}");
    assert_eq!(harness.posts().len(), 1, "{target} typed={typed}: {sent}");
    assert_eq!(harness.posts()[0]["message"], BODY);
    let stored = harness.features.store.load_chat_events_sync(&session).unwrap();
    assert!(
      stored.iter().any(|stored| stored.to_value()["asked_by"] == json!(event)),
      "the draft keeps the event it rests on"
    );

    let mut retry = target.clone();
    if let Some(users) = retry.get_mut("users").and_then(Value::as_array_mut) {
      users.reverse();
    }
    let (_, again) = harness.register(&session, event, &retry, BODY).await;
    let (_, held) = harness.send(&session, again["draft_id"].as_str().unwrap()).await;
    assert_eq!(held["outcome"], "held", "{held}");
    assert_eq!(harness.posts().len(), 1, "the same body to the same place goes out once");
  }
}

#[tokio::test]
async fn a_message_the_operator_typed_is_sent_once_without_a_click() {
  assert_asked_message_is_sent_once(true).await;
}

#[tokio::test]
async fn a_message_the_operator_posted_in_chat_is_sent_once_without_a_click() {
  assert_asked_message_is_sent_once(false).await;
}

#[tokio::test]
async fn an_event_that_is_not_the_operators_own_message_sends_nothing() {
  let harness = Harness::start().await;
  let session = harness.session("refused").await;
  let other = harness.session("other").await;
  let text = "Send the access request to the room.";
  let mut events = vec![
    harness.arrived(&session, None, text).await,
    harness.arrived(&session, Some("other"), text).await,
    harness.arrived(&session, Some("bot"), text).await,
    harness.arrived(&session, Some("operator"), "[AI reply, reviewed by Op] send it").await,
    harness.typed(&session, Some("talk")).await,
  ];
  let copied = build_control_event(
    event_types::USER,
    ACTOR_USER,
    &other,
    None,
    None,
    [("content".to_string(), json!(text))],
  );
  events.push(harness.append(&session, copied).await);
  events.push(9999);
  let target = json!({"channel": "C1"});

  for event in events {
    let (status, value) = harness.asked(&session, &session, event, &target).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "event {event}: {value}");
    let (status, value) = harness.register(&session, event, &target, BODY).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "event {event}: {value}");
  }
  let real = harness.typed(&session, None).await;
  let (status, value) = harness.asked(&other, &session, real, &target).await;
  assert_eq!(status, StatusCode::FORBIDDEN, "another session's caller: {value}");
  assert!(harness.posts().is_empty());
  assert!(
    harness
      .tasks
      .features
      .store
      .load_chat_events_sync(&session)
      .unwrap()
      .iter()
      .all(|stored| stored.to_value()["type"] != event_types::DRAFT_REGISTERED)
  );
}

/// The text of [`Harness::page`].
const PAGE_TEXT: &str = "For [Ada](<https://chat.example/D1?a=1&b=2>):\nDraft\nThe room is open.";

fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
  expected.iter().map(|(from, text)| (from.to_string(), text.to_string())).collect()
}

fn comment(page: &str) -> String {
  format!("[Artifact comments · {page}] (1)\n\n1. ▸ Draft\n   ↳ send it")
}

fn answer(session: &str, item: &str) -> String {
  format!(
    "[Status · Waiting on you]\n\n1. ▸ Waiting on you · session {session} · item {item} · since \
     2026-01-01T00:00:00Z\n   ↳ Reply\n   ↳ send it"
  )
}

#[tokio::test]
async fn the_block_keeps_four_messages_on_each_side_with_the_page_directly_before_the_named_one() {
  let harness = Harness::start().await;
  let session = harness.session("block").await;
  let page = harness.page("page.html");
  let kinds = ["web_reply", "slack_reply", "discord_reply", "feishu_reply", "web_reply"];
  let reply = |index: usize| json!({"type": kinds[index], "content": format!("reply {index}")});
  for index in 0..5 {
    harness.append(&session, reply(index)).await;
  }
  let words = comment(&page);
  let event = harness.wrote(&session, &words, None).await;
  for index in 0..5 {
    harness.append(&session, reply(index)).await;
  }

  assert_eq!(
    harness.block(&session, event, None).await,
    pairs(&[
      ("session", "reply 1"),
      ("session", "reply 2"),
      ("session", "reply 3"),
      ("session", "reply 4"),
      ("page", PAGE_TEXT),
      ("operator", &words),
      ("session", "reply 0"),
      ("session", "reply 1"),
      ("session", "reply 2"),
      ("session", "reply 3"),
    ])
  );
}

#[tokio::test]
async fn an_answer_brings_its_item_as_it_was_the_replaced_card_and_the_linked_page() {
  let harness = Harness::start().await;
  let session = harness.session("answer").await;
  let link = harness.page("item.html");
  let status = |text: &str| {
    let items = [
      json!({"text": "Another item", "link": "/absolute_filepath/none.html"}),
      json!({"text": text, "context": "It goes to the room.", "link": link}),
    ];
    json!({"type": "web_status", "content": "Status updated", "web_status": {"waiting": items}})
  };
  let card = harness.card(&session, "The room is open.").await;
  harness.append(&session, status("Send the message?")).await;
  let words = answer(&session, &item_id("Send the message?", "It goes to the room.", &link));
  let event = harness.wrote(&session, &words, None).await;
  harness.append(&session, status("A later item")).await;

  let block = harness.block(&session, event, Some(&card)).await;
  let card_text = "Slack channel C1\n\nThe room is open.";
  assert_eq!(
    block[block.len() - 4..],
    pairs(&[
      ("waiting item", "Send the message?\nIt goes to the room."),
      ("draft card", card_text),
      ("page", PAGE_TEXT),
      ("operator", &words),
    ])
  );

  let later = answer(&session, &item_id("A later item", "It goes to the room.", &link));
  let earlier_event = harness.wrote(&session, &later, None).await;
  harness.append(&session, status("Send the message?")).await;
  let block = harness.block(&session, earlier_event, None).await;
  assert!(block.contains(&("waiting item".into(), "A later item\nIt goes to the room.".into())));
}

#[tokio::test]
async fn what_is_newer_than_the_words_or_not_of_the_session_is_left_out() {
  let harness = Harness::start().await;
  let session = harness.session("newer").await;
  let other = harness.session("elsewhere").await;
  let foreign = harness.card(&other, "Another session's text.").await;
  // The page file is newer than these words. A modification time set back does not hide that.
  let page = harness.page("page.html");
  let old = SystemTime::UNIX_EPOCH;
  let file = File::options().write(true).open(harness._home.path().join("page.html"));
  file.unwrap().set_modified(old).unwrap();
  let words = comment(&page);
  let mut event = build_control_event(
    event_types::USER,
    ACTOR_USER,
    &session,
    None,
    None,
    [("content".to_string(), json!(words))],
  );
  event["timestamp"] = json!("2026-01-01T00:00:00+00:00");
  let event = harness.append(&session, event).await;
  let later = harness.card(&session, "A later text.").await;

  for replaces in [&later, &foreign] {
    assert_eq!(
      harness.block(&session, event, Some(replaces)).await,
      pairs(&[("operator", &words), ("draft card", "A later text.")])
    );
  }

  // A page that is gone, or that is no HTML, leaves the words alone too.
  std::fs::write(harness._home.path().join("notes.txt"), "send it").unwrap();
  let notes = format!("/absolute_filepath{}", harness._home.path().join("notes.txt").display());
  for page in ["/absolute_filepath/synthetic/gone.html", notes.as_str()] {
    let event = harness.wrote(&session, &comment(page), None).await;
    let block = harness.block(&session, event, None).await;
    assert!(block.iter().all(|(from, _)| from != "page"), "{page}: {block:?}");
  }
}

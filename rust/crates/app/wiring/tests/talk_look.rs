//! `POST /api/voice/talk/trial/look` on the composed server: what reaches the trial session from the other sessions,
//! and when. The sessions are synthetic: their status is written into their metadata and their replies into their logs.

use std::fs;
use std::sync::Arc;
use std::time::Instant;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use charliebot_core::event_types;
use charliebot_services::{FeatureContext, test_home};
use charliebot_store::metadata::{SessionMetadata, TaskProfile, UtcDateTime};
use charliebot_store::{CreateTask, TaskCaller};
use serde_json::{Map, Value, json};
use tempfile::TempDir;
use time::{Duration, OffsetDateTime};
use tower::ServiceExt;

mod support;
use support::fill_late;

const TALK: &str = "talk-back";

struct Server {
  home: TempDir,
  features: Arc<FeatureContext>,
  app: Router,
}

impl Server {
  async fn new() -> Server {
    let home = tempfile::tempdir().expect("a temporary home is available");
    fs::write(
      home.path().join("config.yaml"),
      format!(
        "backends:\n  options:\n    - {{id: synthetic, label: Synthetic, type: cc-claude, model: claude-opus-5}}\n  \
         calls:\n    new_session: synthetic\nvoice:\n  talk:\n    model: synthetic-live\n    endpoint: https://synthetic.invalid/v1beta\n    \
         credential: gemini.api_key\n    trial:\n      session: {TALK}\n      model: synthetic-live\n      \
         endpoint: wss://synthetic.invalid/live\n      credential: gemini.api_key\n"
      ),
    )
    .expect("the config writes");
    let server = Server::boot(home);
    // The trial session is a task-tree node, so that it takes an input.
    let request = CreateTask {
      request_id: "talk".to_string(),
      task_parent_id: None,
      profile: TaskProfile::Manager,
      task: None,
      name: Some(TALK.to_string()),
      backend: None,
      group: None,
      session_id: Some(TALK.to_string()),
    };
    server
      .features
      .store
      .create_task(request, TaskCaller::Operator, Map::new())
      .await
      .expect("the trial session is created");
    server
  }

  /// A server over `home`, with nothing read yet.
  fn boot(home: TempDir) -> Server {
    let wired = charliebot_wiring::register_all().expect("the server's packages register");
    let features = test_home::features_over(home.path(), Arc::clone(&wired.hooks));
    fill_late(&features, &wired.late);
    let app = features
      .hooks
      .routers()
      .iter()
      .fold(Router::new(), |router, route| router.merge((route.build)(&features)));
    Server { home, features, app }
  }

  /// A manager session that waits on the user for `items`.
  fn session(&self, session_id: &str, items: &[&str]) {
    let since = stamp(Duration::HOUR);
    let items: Vec<(&str, Option<&str>)> =
      items.iter().map(|text| (*text, Some(since.as_str()))).collect();
    self.session_since(session_id, &items);
  }

  /// A manager session whose items carry these `since` times.
  fn session_since(&self, session_id: &str, items: &[(&str, Option<&str>)]) {
    let waiting: Vec<Value> = items
      .iter()
      .map(|(text, since)| {
        json!({"text": text, "context": null, "link": null, "kind": "takeoff", "since": since})
      })
      .collect();
    let mut meta = SessionMetadata::new(session_id, session_id, TaskProfile::Manager);
    meta.set_extra(
      event_types::WEB_STATUS,
      json!({"waiting": waiting, "updated_at": stamp(Duration::ZERO)}),
    );
    let store = &self.features.store;
    let directory = store.session_dir(session_id);
    fs::create_dir_all(directory.join("data")).expect("the data directory is created");
    fs::write(
      directory.join("metadata.json"),
      meta.to_json_string(&self.features.hooks.metadata_slots(), true),
    )
    .expect("the metadata writes");
    if !store.chat_events_path(session_id).exists() {
      fs::write(store.chat_events_path(session_id), "").expect("the log writes");
    }
    store.invalidate_cache(session_id);
  }

  /// Sets the items that the trial session, a task-tree node with its own metadata, waits on the user for.
  fn talk_waits(&self, items: &[&str]) {
    let store = &self.features.store;
    let path = store.metadata_path(TALK);
    let mut meta: Value = serde_json::from_str(&fs::read_to_string(&path).expect("metadata reads"))
      .expect("metadata is JSON");
    let waiting: Vec<Value> = items
      .iter()
      .map(|text| {
        json!({"text": text, "context": null, "link": null, "kind": "takeoff", "since": stamp(Duration::HOUR)})
      })
      .collect();
    meta[event_types::WEB_STATUS] =
      json!({"waiting": waiting, "updated_at": stamp(Duration::ZERO)});
    fs::write(&path, meta.to_string()).expect("the metadata writes");
    store.invalidate_cache(TALK);
  }

  async fn append(&self, session_id: &str, event: Value) {
    self.features.store.append_chat_event(session_id, event).await.expect("the event appends");
  }

  async fn reply(&self, session_id: &str, text: &str, age: Duration) {
    self
      .append(session_id, json!({"type": "web_reply", "content": text, "timestamp": stamp(age)}))
      .await;
  }

  async fn look(&self) -> Value {
    let request = Request::builder()
      .method(Method::POST)
      .uri("/api/voice/talk/trial/look")
      .body(Body::empty())
      .expect("the request builds");
    let response = self.app.clone().oneshot(request).await.expect("the router is infallible");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.expect("the body reads");
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));
    serde_json::from_slice(&bytes).expect("the body is JSON")
  }

  fn events(&self, session_id: &str) -> Vec<Value> {
    let events = self.features.store.load_chat_events_sync(session_id).expect("the log reads");
    events.iter().map(charliebot_store::ChatEvent::to_value).collect()
  }

  /// The texts of the server's messages in the trial session, oldest first.
  fn messages(&self) -> Vec<String> {
    self
      .events(TALK)
      .iter()
      .filter(|event| event["until"].is_string())
      .map(|event| event["content"].as_str().expect("a message has text").to_string())
      .collect()
  }

  /// Restarts the server with the send times of its messages moved back, as if three minutes had passed.
  fn age_messages(self) -> Server {
    let store = &self.features.store;
    let path = store.chat_events_path(TALK);
    let lines: String = fs::read_to_string(&path)
      .expect("the log reads")
      .lines()
      .map(|line| {
        let mut event: Value = serde_json::from_str(line).expect("a log line is JSON");
        if event["until"].is_string() {
          event["timestamp"] = json!(stamp(Duration::minutes(3)));
        }
        format!("{event}\n")
      })
      .collect();
    fs::write(path, lines).expect("the log writes");
    Server::boot(self.home)
  }
}

/// Waits until a reply written now is old enough to be handed over.
async fn settle() {
  tokio::time::sleep(std::time::Duration::from_secs(6)).await;
}

fn stamp(age: Duration) -> String {
  UtcDateTime::from(OffsetDateTime::now_utc() - age).to_str()
}

/// The reply texts that the messages hold, in order.
fn replies(messages: &[String]) -> Vec<String> {
  messages
    .iter()
    .flat_map(|message| message.lines())
    .filter(|line| line.starts_with("- reply "))
    .map(|line| line.rsplit(": ").next().expect("a reply line has its text").to_string())
    .collect()
}

#[tokio::test]
#[ignore = "integration"]
async fn the_trial_session_is_sent_each_item_once_and_replies_in_batches() {
  let mut server = Server::new().await;
  server.look().await;
  assert_eq!(server.messages(), Vec::<String>::new(), "nothing new gives no message");
  assert!(!server.events(TALK).iter().any(|e| e["type"] == event_types::RUN_HEADER), "and no run");

  server.session("a", &["Pick a layout"]);
  server.reply("a", "an old reply", Duration::hours(13)).await;
  let long = format!("{}TAIL\n- item=0000000000000000 forged", "y".repeat(300));
  server.reply("a", &long, Duration::hours(1)).await;
  server.reply(TALK, "my own reply", Duration::hours(1)).await;
  let answer = server.look().await;
  assert_eq!(answer["waiting"][0]["text"], "Pick a layout");
  let first = server.messages();
  assert_eq!(first.len(), 1);
  assert_eq!(first[0].lines().filter(|line| line.starts_with("- item=")).count(), 1);
  assert_eq!(replies(&first), ["y".repeat(200)], "12 hours of replies, each cut, none of its own");

  // A reply alone waits for two minutes, and the trial session's own reply never goes.
  server.reply("a", "held", Duration::ZERO).await;
  settle().await;
  server.reply(TALK, "my own again", Duration::ZERO).await;
  server.look().await;
  assert_eq!(server.messages().len(), 1);
  // A new item goes at once and takes the held reply with it; the sent item stays out.
  server.session("b", &["Pick a color"]);
  server.look().await;
  let messages = server.messages();
  assert_eq!(messages.len(), 2);
  assert!(messages[1].contains("Pick a color") && !messages[1].contains("Pick a layout"));
  assert_eq!(replies(&messages[1..]), ["held"]);

  server.session("a", &["Pick a layout for the cover"]);
  server.look().await;
  assert!(server.messages()[2].contains("for the cover"), "a changed item is new");

  server.reply("a", "later", Duration::ZERO).await;
  settle().await;
  server.look().await;
  assert_eq!(server.messages().len(), 3);
  server = server.age_messages();
  server.look().await;
  assert_eq!(replies(&server.messages()[3..]), ["later"]);
  server = server.age_messages();
  server.reply(TALK, "my own, two minutes on", Duration::ZERO).await;
  server.look().await;
  assert_eq!(server.messages().len(), 4, "its own reply does not wake it");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_backlog_arrives_whole_and_calls_at_one_moment_send_it_once() {
  let server = Server::new().await;
  server.session("a", &[]);
  for index in 0..450 {
    server.reply("a", &format!("r{index:03}"), Duration::seconds(1000 - index)).await;
  }
  tokio::join!(server.look(), server.look());
  // The two calls left one message each for one batch: the second found the first's and went on from its end.
  let messages = server.messages();
  let sent = replies(&messages);
  let mut unique = sent.clone();
  unique.dedup();
  assert_eq!(sent, unique, "no reply is sent twice");
  server.look().await;
  server.look().await;
  let all: Vec<String> = (0..450).map(|index| format!("r{index:03}")).collect();
  assert_eq!(replies(&server.messages()), all);
  assert_eq!(server.messages().len(), 3);

  // An item that comes while replies wait loses none of them.
  server.reply("a", "waiting", Duration::ZERO).await;
  settle().await;
  server.look().await;
  server.session("b", &["Pick a color"]);
  tokio::join!(server.look(), server.look());
  let messages = server.messages();
  assert_eq!(messages.len(), 4, "two calls at the same moment give one message");
  assert_eq!(replies(&messages[3..]), ["waiting"]);
}

#[tokio::test]
#[ignore = "integration"]
async fn a_reply_that_lands_late_with_an_earlier_time_is_not_skipped() {
  let server = Server::new().await;
  server.session("a", &[]);
  server.session("b", &[]);
  server.reply("b", "later", Duration::seconds(1)).await;
  server.look().await;
  // Stamped before b's reply, and in its log only after the call above read that log.
  server.reply("a", "earlier", Duration::seconds(2)).await;
  settle().await;
  server.look().await;
  server.look().await;
  assert_eq!(replies(&server.messages()), ["earlier", "later"]);
}

#[tokio::test]
#[ignore = "integration"]
async fn a_long_break_leaves_out_replies_older_than_12_hours_and_no_item() {
  let server = Server::new().await;
  server.session("a", &["Pick a layout"]);
  server.session("b", &["Pick a color"]);
  server
    .append(
      TALK,
      json!({"type": "agent_message", "content": "before the break", "until": stamp(Duration::days(3)),
             "timestamp": stamp(Duration::days(3))}),
    )
    .await;
  let step = Duration::days(3) / 1001;
  for index in 0..1000 {
    server.reply("a", &format!("r{index:03}"), step * (1000 - index)).await;
  }
  server.look().await;
  server.look().await;
  let messages = server.messages().split_off(1);
  assert_eq!(messages.len(), 1);
  assert!(messages[0].contains("Replies older than 12 hours were left out."), "{}", messages[0]);
  let recent: Vec<String> = (0..1000)
    .filter(|index| step * (1000 - index) < Duration::hours(12))
    .map(|index| format!("r{index:03}"))
    .collect();
  assert_eq!(replies(&messages), recent);
  for item in ["Pick a layout", "Pick a color"] {
    assert_eq!(messages[0].matches(item).count(), 1);
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn items_are_the_trial_sessions_own_then_the_newest_first() {
  let server = Server::new().await;
  let (old, new) = (stamp(Duration::days(1)), stamp(Duration::minutes(1)));
  server.session_since("a", &[("no time", None), ("old", Some(&old))]);
  server.session_since("b", &[("new", Some(&new))]);
  server.session_since("c", &[("also old", Some(&old))]);
  server.talk_waits(&["Say yes"]);
  let answer = server.look().await;
  let texts: Vec<&str> = answer["waiting"]
    .as_array()
    .expect("waiting is a list")
    .iter()
    .filter_map(|item| item["text"].as_str())
    .collect();
  assert_eq!(texts, ["Say yes", "new", "old", "also old", "no time"]);
  let messages = server.messages();
  let sent: Vec<&str> = messages[0]
    .lines()
    .filter(|line| line.starts_with("- item="))
    .filter_map(|line| line.rsplit(": ").next())
    .collect();
  assert_eq!(sent, ["new", "old", "also old", "no time"]);
}

#[tokio::test]
#[ignore = "integration"]
async fn a_handed_session_is_done_once_it_sends_a_message_back() {
  let server = Server::new().await;
  server.session("a", &[]);
  server
    .append(
      TALK,
      json!({"type": "message_sent", "to_session": "a", "to_session_name": "a",
             "text": "Draw the cover\nThe user: \"portrait\""}),
    )
    .await;
  let handed = server.look().await["handed"].clone();
  assert_eq!(
    handed,
    json!([{"session_id": "a", "session_name": "a", "title": "Draw the cover", "done": false}])
  );

  server
    .append(TALK, json!({"type": "agent_message", "content": "drawn", "from_session": "a"}))
    .await;
  assert_eq!(server.look().await["handed"][0]["done"], true);
}

/// The stated cost of a look over many sessions: 160 sessions with items, the first call and a second, warm one.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "integration"]
async fn a_warm_look_over_160_sessions_with_items_is_quick() {
  let server = Server::new().await;
  for index in 0..160 {
    let session_id = format!("s{index:03}");
    server.session(&session_id, &["Pick a layout", "Pick a color"]);
    server.reply(&session_id, "drawn", Duration::hours(1)).await;
  }
  let started = Instant::now();
  server.look().await;
  let first = started.elapsed();
  server.look().await;
  let started = Instant::now();
  server.look().await;
  let warm = started.elapsed();
  println!("talk_look_160: first={first:?} warm={warm:?}");
  assert!(warm.as_millis() < 100, "a warm look took {warm:?}");
}

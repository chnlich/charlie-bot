//! The cron handler's tests: each run over a fake Slack and a scripted backend, with the clock given to the run. The fake
//! answers the pipeline's reads from the shared test double and accepts the operator's posts; an injection lands between
//! the decision and the send, so each race of the send check is run for real.

use std::collections::HashMap;
use std::fs;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::extract::{Query, State};
use axum::http::header::RETRY_AFTER;
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use charliebot_agents::test_scripted::{ScriptRecord, TOOL_LESS_TYPE, register_scripted_types};
use charliebot_core::event_types::{
  AUTO_REPLY_HELD, AUTO_REPLY_SEEN, AUTO_REPLY_SKIPPED, DRAFT_FAILED, DRAFT_REGISTERED, DRAFT_SENT,
};
use charliebot_core::reply_to::Place as ReplyPlace;
use charliebot_services::test_home::features_over;
use charliebot_services::{FeatureContext, Late, RuntimeHooks};
use charliebot_store::control_events::{ACTOR_FIELD, ACTOR_SYSTEM};
use charliebot_store::metadata::TaskProfile;
use charliebot_store::{ChatEvent, CreateTask, TaskCaller};
use charliebot_tasks::task_runtime::TaskRuntime;
use charliebot_tasks::test_support::task_runtime_over;
use serde_json::{Map, Value, json};
use tempfile::TempDir;
use tokio::sync::Notify;

use super::super::fixed_text;
use super::super::tests::{
  COLLEAGUE, OPERATOR, OPERATOR_NAME, PUBLIC_MARK, Place, Script, SlackWorld, base_world, message,
  place, responder, search_match, search_reply, thread_reply,
};
use super::super::ts::SlackTs;
use charliebot_services::AutoReplyStatus;

use super::{HANDLER, Status, gate, guard, log, run_at};
use crate::platforms::slack::{config, draft};

/// The clock of every run: a Tuesday morning in UTC.
const NOW: i64 = 1_765_900_000;
/// A session id of its own for each harness, so the tests never share a burst's claim.
fn next_session() -> String {
  static NEXT: AtomicU64 = AtomicU64::new(1);
  format!("session-under-test-{}", NEXT.fetch_add(1, Ordering::SeqCst))
}
const BOUND_FILE: &str = "bound-sessions.txt";
const PUBLIC_CHANNEL: &str = "C0TESTOPEN";
const PRIVATE_CHANNEL: &str = "C0TESTPRIVATE";
const DM_CHANNEL: &str = "D0TESTPLAIN";
/// A person who posts in the workspace but asks no question: the author of a thread root that the asker replies to.
const OTHER_PERSON: &str = "U0TESTOTHER";
const TOKEN: &str = "xoxp-test-user-token";
/// The default setting of `slack.auto_send_places`: the field is left out of the config file.
const DEFAULT_PLACES: Option<&[&str]> = None;

/// The fake Slack of the handler: the shared double's reads, the two trigger searches and the material search, the
/// operator's posts, and the injections that run when the decision asks its first question.
type AfterRegister = Box<dyn FnOnce(&mut SlackWorld) + Send>;

#[derive(Default)]
struct Slack {
  session: String,
  world: Mutex<SlackWorld>,
  triggers: Mutex<Vec<Value>>,
  material: Vec<Value>,
  posted: Mutex<Vec<Value>>,
  counter: AtomicU64,
  /// The next post is accepted by Slack but answered with an error: a stop between the post and the log write.
  fail_next_post_response: AtomicBool,
  /// The next conversation read is answered 429 with this many seconds of Retry-After.
  rate_limit_next_conversation_read: Mutex<Option<u64>>,
  /// Every conversation history and replies read is answered with a server error while the flag is set.
  fail_conversation_reads: AtomicBool,
  /// The first conversation read after a draft is registered is answered with a server error: the send check fails
  /// after the draft is written, so the draft stays unsent.
  fail_reads_after_register: AtomicBool,
  /// Holds the decision's first material search until the interim sentence is posted, so the decision is still
  /// pending when the interim time comes, whatever the timer does.
  hold_material_search: AtomicBool,
  /// Released by the interim sentence's post.
  interim_posted: Notify,
  /// Runs once, on the first read after the run registers a draft: the send check's first read.
  after_register: Mutex<Option<AfterRegister>>,
  features: Mutex<Option<Arc<FeatureContext>>>,
}

impl Slack {
  /// A workspace in which each `(message, search hit)` pair is a question to the operator.
  fn with_asks(asks: Vec<(Value, Value)>) -> Self {
    let mut world = base_world();
    world.users.insert(
      COLLEAGUE.to_string(),
      json!({"team_id": "T_TEST_HOME", "is_restricted": false, "is_ultra_restricted": false, "profile": {"display_name": "Colleague Test"}}),
    );
    world
      .channels
      .insert(PUBLIC_CHANNEL.to_string(), place(Place::Open, PUBLIC_CHANNEL, Some("test-room")));
    world.channels.insert(
      PRIVATE_CHANNEL.to_string(),
      place(Place::Private, PRIVATE_CHANNEL, Some("test-private")),
    );
    world.channels.insert(DM_CHANNEL.to_string(), place(PLAIN_DM, DM_CHANNEL, None));
    let mut triggers = Vec::new();
    for (question, hit) in asks {
      world.messages.push(question);
      triggers.push(hit);
    }
    let material = vec![search_match(
      &place(Place::Open, PUBLIC_CHANNEL, Some("test-room")),
      &ts_ago(7200),
      COLLEAGUE,
      &format!("The release notes are in the test wiki. {PUBLIC_MARK}"),
    )];
    Slack {
      session: next_session(),
      world: Mutex::new(world),
      triggers: Mutex::new(triggers),
      material,
      ..Default::default()
    }
  }

  /// A later question to the operator: its message and its search hit, found by the next run's trigger search.
  fn add_ask(&self, (question, hit): (Value, Value)) {
    self.world.lock().expect("the world is not poisoned").messages.push(question);
    self.triggers.lock().expect("the trigger list is not poisoned").push(hit);
  }

  /// Runs the pending injection when the session log shows a registered draft: the send check reads Slack next.
  fn inject_once_registered(&self) {
    let failing = self.fail_reads_after_register.load(Ordering::SeqCst);
    if !failing && self.after_register.lock().expect("the slot is not poisoned").is_none() {
      return;
    }
    let features = self.features.lock().expect("the slot is not poisoned").clone();
    let features = features.expect("the harness sets its features before the run");
    let events = features.store.load_chat_events_sync(&self.session).expect("the chat log reads");
    if !events.iter().any(|event| event.to_value()["type"] == DRAFT_REGISTERED) {
      return;
    }
    if failing {
      self.fail_reads_after_register.store(false, Ordering::SeqCst);
      self.fail_conversation_reads.store(true, Ordering::SeqCst);
    }
    let injection = self.after_register.lock().expect("the slot is not poisoned").take();
    if let Some(injection) = injection {
      injection(&mut self.world.lock().expect("the world is not poisoned"));
    }
  }

  fn search(&self, query: &HashMap<String, String>) -> Value {
    let text = query.get("query").map(String::as_str).unwrap_or_default();
    let channel_of = |hit: &Value| hit["channel"]["id"].as_str().unwrap_or_default().to_string();
    let triggers = self.triggers.lock().expect("the trigger list is not poisoned").clone();
    let hits: Vec<Value> = if text.starts_with("from:") {
      self.operator_posts()
    } else if text.starts_with("to:me") {
      triggers.iter().filter(|hit| channel_of(hit).starts_with('D')).cloned().collect()
    } else if text.contains("<@") {
      triggers.iter().filter(|hit| !channel_of(hit).starts_with('D')).cloned().collect()
    } else {
      self.material.clone()
    };
    json!({"ok": true, "messages": {"matches": hits, "paging": {"pages": 1}}})
  }

  /// The operator's posts in the workspace, as the operator's search returns them: a thread reply names its thread in
  /// its permalink.
  fn operator_posts(&self) -> Vec<Value> {
    let world = self.world.lock().expect("the world is not poisoned");
    world
      .messages
      .iter()
      .filter(|message| message["user"] == OPERATOR)
      .map(|message| {
        let place = json!({"id": message["channel"]});
        let ts = message["ts"].as_str().expect("the message has a ts");
        let text = message["text"].as_str().expect("the message has text");
        match message["thread_ts"].as_str() {
          Some(root) => search_reply(&place, ts, root, OPERATOR, text),
          None => search_match(&place, ts, OPERATOR, text),
        }
      })
      .collect()
  }

  fn post(&self, body: &str) -> Value {
    let post: Value = serde_json::from_str(body).expect("the post body is JSON");
    let channel = post["channel"].as_str().expect("the post names its channel").to_string();
    let n = self.counter.fetch_add(1, Ordering::SeqCst) + 1;
    let ts = format!("{}.{n:06}", NOW - 30);
    let mut posted = json!({"type": "message", "channel": channel, "ts": ts, "user": OPERATOR, "text": post["text"]});
    if let Some(root) = post["thread_ts"].as_str() {
      posted["thread_ts"] = json!(root);
    }
    self.world.lock().expect("the world is not poisoned").messages.push(posted.clone());
    self.posted.lock().expect("the post log is not poisoned").push(posted);
    if gate::is_interim(post["text"].as_str().unwrap_or_default()) {
      self.interim_posted.notify_one();
    }
    if self.fail_next_post_response.swap(false, Ordering::SeqCst) {
      return json!({"ok": false, "error": "internal_error"});
    }
    json!({"ok": true, "channel": channel, "ts": ts})
  }
}

async fn handle(
  State(slack): State<Arc<Slack>>,
  uri: Uri,
  Query(query): Query<HashMap<String, String>>,
  body: String,
) -> Response {
  let method = uri.path().trim_start_matches("/api/").to_string();
  if method == "chat.postMessage" {
    return Json(slack.post(&body)).into_response();
  }
  slack
    .world
    .lock()
    .expect("the world is not poisoned")
    .requests
    .lock()
    .expect("the log")
    .push(method.clone());
  slack.inject_once_registered();
  let limit = if method.starts_with("conversations.") {
    slack.rate_limit_next_conversation_read.lock().expect("the slot is not poisoned").take()
  } else {
    None
  };
  if let Some(seconds) = limit {
    let headers = [(RETRY_AFTER, seconds.to_string())];
    let limited = json!({"ok": false, "error": "ratelimited"});
    return (StatusCode::TOO_MANY_REQUESTS, headers, Json(limited)).into_response();
  }
  if (method == "conversations.history" || method == "conversations.replies")
    && slack.fail_conversation_reads.load(Ordering::SeqCst)
  {
    let failed = json!({"ok": false, "error": "internal_error"});
    return (StatusCode::INTERNAL_SERVER_ERROR, Json(failed)).into_response();
  }
  if method == "search.messages" {
    let text = query.get("query").map(String::as_str).unwrap_or_default();
    if slack.hold_material_search.load(Ordering::SeqCst) && is_material_query(text) {
      slack.hold_material_search.store(false, Ordering::SeqCst);
      // The decision waits here until the interim sentence is posted. The timeout only ends the wait in a run that
      // posts no interim sentence; the test then fails on its posts.
      let _posted =
        tokio::time::timeout(Duration::from_secs(5), slack.interim_posted.notified()).await;
    }
    return Json(slack.search(&query)).into_response();
  }
  let world = slack.world.lock().expect("the world is not poisoned");
  Json(world.answer(&method, &query)).into_response()
}

/// Whether a search is the material search of a decision: neither a trigger search, nor the operator's own posts.
fn is_material_query(text: &str) -> bool {
  !(text.starts_with("to:me") || text.starts_with("from:") || text.contains("<@"))
}

async fn serve(slack: &Arc<Slack>) -> String {
  let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind a loopback port");
  let address = listener.local_addr().expect("the listener has an address");
  let router = Router::new().fallback(handle).with_state(Arc::clone(slack));
  tokio::spawn(async move {
    axum::serve(listener, router).await.expect("the fake serves its requests")
  });
  format!("http://{address}")
}

/// The cron task file's binding: the bound session is the one that the test home lists in its bound-sessions file.
fn bound_sessions(features: &FeatureContext, handler: &str) -> anyhow::Result<Vec<String>> {
  if handler != HANDLER {
    return Ok(Vec::new());
  }
  let home = features.config.get()?.charliebot_home.clone();
  let text = fs::read_to_string(home.join(BOUND_FILE))?;
  Ok(text.lines().filter(|line| !line.trim().is_empty()).map(str::to_string).collect())
}

/// A test home: the config with the given automatic-send places (or the default), the cron binding, and one session.
struct Harness {
  _dir: TempDir,
  slack: Arc<Slack>,
  features: Arc<FeatureContext>,
  tasks: Arc<TaskRuntime>,
}

impl Harness {
  async fn start(places: Option<&[&str]>, bound: bool, slack: Slack) -> Self {
    let session = slack.session.clone();
    let dir = tempfile::tempdir().expect("the test home exists");
    fs::write(dir.path().join("config.yaml"), config_yaml(places)).expect("the config writes");
    fs::write(dir.path().join("credentials.yaml"), format!("slack:\n  user_token: {TOKEN}\n"))
      .expect("the credentials write");
    fs::write(dir.path().join(BOUND_FILE), if bound { session.as_str() } else { "" })
      .expect("the binding writes");
    let slack = Arc::new(slack);
    let base = format!("{}/api/", serve(&slack).await);
    let mut hooks = RuntimeHooks::new();
    hooks
      .install_package("features.taste", charliebot_taste::register)
      .expect("the taste package registers");
    let drafts_tasks = Late::new();
    hooks
      .install_package("features.drafts", |hooks| charliebot_drafts::register(hooks, &drafts_tasks))
      .expect("the drafts package registers");
    let record = Arc::new(ScriptRecord::default());
    register_scripted_types(&mut hooks, responder(Script::answering(true)), record)
      .expect("the scripted backend registers");
    hooks.config_section(config::section()).expect("the slack section registers");
    hooks
      .draft_platform(config::NAME, draft::platform_factory_over(base.clone()))
      .expect("the draft platform registers");
    hooks.set_api_base_override(config::NAME, base).expect("the API base registers");
    hooks.handler_sessions(bound_sessions).expect("the binding reader registers");
    let features = features_over(dir.path(), Arc::new(hooks));
    features
      .store
      .create_task(
        CreateTask {
          request_id: format!("session-{session}"),
          task_parent_id: None,
          profile: TaskProfile::Manager,
          task: None,
          name: Some("handler test session".to_string()),
          backend: Some("writer-model".to_string()),
          group: None,
          session_id: Some(session.clone()),
        },
        TaskCaller::System,
        Map::new(),
      )
      .await
      .expect("the session is created");
    *slack.features.lock().expect("the slot is not poisoned") = Some(Arc::clone(&features));
    let tasks = task_runtime_over(Arc::clone(&features));
    drafts_tasks.set(Arc::clone(&tasks));
    Harness { _dir: dir, slack, features, tasks }
  }

  /// One run at the controlled clock.
  async fn run(&self) -> String {
    run_at(&self.features, &self.tasks, SlackTs::from_secs(NOW)).await.expect("the run completes")
  }

  fn events(&self) -> Vec<Value> {
    self
      .features
      .store
      .load_chat_events_sync(&self.slack.session)
      .expect("the chat log reads")
      .iter()
      .map(ChatEvent::to_value)
      .collect()
  }

  fn count(&self, kind: &str) -> usize {
    self.events().iter().filter(|event| event["type"] == kind).count()
  }

  fn log(&self) -> log::Log {
    log::read(&self.features, &self.slack.session).expect("the handler log reads")
  }

  fn posted(&self) -> Vec<Value> {
    self.slack.posted.lock().expect("the post log is not poisoned").clone()
  }

  fn requests(&self) -> Vec<String> {
    self
      .slack
      .world
      .lock()
      .expect("the world is not poisoned")
      .requests
      .lock()
      .expect("the log")
      .clone()
  }

  /// Runs `injection` between the registration of the draft and the send check's first read of Slack.
  fn inject_before_send(&self, injection: impl FnOnce(&mut SlackWorld) + Send + 'static) {
    *self.slack.after_register.lock().expect("the slot is not poisoned") =
      Some(Box::new(injection));
  }

  /// The record the run wrote for the burst whose last message is `ts` in `channel`.
  fn record_sent(&self, channel: &str, ts: &str) -> bool {
    let key: log::Key = (channel.to_string(), ts.parse().expect("the ts parses"));
    let log = self.log();
    match record_of(&log, &key).map(|record| &record.outcome) {
      Some(log::Outcome::Draft { draft_id, .. }) => log.is_sent(draft_id),
      _ => false,
    }
  }
}

const PLAIN_DM: Place = Place::Dm { with: COLLEAGUE, org_shared: false, shared: false };

fn config_yaml(places: Option<&[&str]>) -> String {
  let places = match places {
    Some(listed) => format!("slack:\n  auto_send_places: [{}]\n", listed.join(", ")),
    None => String::new(),
  };
  format!(
    r#"ui:
  user_name: "{OPERATOR_NAME}"
timezone: UTC
{places}backends:
  options:
    - {{id: writer-model, label: Writer, type: {TOOL_LESS_TYPE}, model: scripted}}
    - {{id: probe-model, label: Probe, type: {TOOL_LESS_TYPE}, model: scripted}}
  pools:
    - {{id: thread, label: Thread, rule: rotate, members: [writer-model]}}
    - {{id: probe, label: Probe, rule: rotate, members: [probe-model]}}
  calls:
    thread: thread
    probe: probe
"#
  )
}

/// The timestamp `secs` seconds before the run's clock, in Slack's form.
fn ts_ago(secs: i64) -> String {
  format!("{}.000100", NOW - secs)
}

/// A question to the operator in `channel`, sent `ago` seconds before the run: the message and its search hit.
fn ask(conversation: &Value, channel: &str, ago: i64, text: &str) -> (Value, Value) {
  let ts = ts_ago(ago);
  (message(channel, &ts, COLLEAGUE, text), search_match(conversation, &ts, COLLEAGUE, text))
}

fn mention(ago: i64) -> (Value, Value) {
  let text = format!("<@{OPERATOR}> what are the release notes?");
  ask(&place(Place::Open, PUBLIC_CHANNEL, Some("test-room")), PUBLIC_CHANNEL, ago, &text)
}

fn dm_question(ago: i64) -> (Value, Value) {
  ask(&place(PLAIN_DM, DM_CHANNEL, None), DM_CHANNEL, ago, "what are the release notes?")
}

/// The operator's post in the public channel of the mention, as the operator's own top-level message.
fn operator_post(channel: &str, ago: i64, text: &str) -> Value {
  message(channel, &ts_ago(ago), OPERATOR, text)
}

#[tokio::test]
async fn a_public_mention_unanswered_for_ten_minutes_is_sent_once_and_recorded() {
  let harness = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![mention(660)])).await;
  harness.run().await;
  let posted = harness.posted();
  assert_eq!(posted.len(), 1, "one labelled reply goes out");
  assert!(fixed_text::is_ai_reply(posted[0]["text"].as_str().expect("the post has text")));
  assert!(harness.record_sent(PUBLIC_CHANNEL, &ts_ago(660)), "the draft is recorded as sent");
  assert_eq!(harness.count(DRAFT_REGISTERED), 1);
  assert_eq!(harness.count(DRAFT_SENT), 1);
}

#[tokio::test]
async fn a_conversation_read_answered_429_runs_again_and_the_burst_is_still_decided() {
  let slack = Slack::with_asks(vec![mention(660)]);
  *slack.rate_limit_next_conversation_read.lock().expect("the slot is not poisoned") = Some(0);
  let harness = Harness::start(DEFAULT_PLACES, true, slack).await;
  harness.run().await;
  assert_eq!(harness.posted().len(), 1, "the burst is decided after the 429 read runs again");
  assert_eq!(harness.count(DRAFT_SENT), 1);
  let requests = harness.requests();
  let limited = requests
    .iter()
    .position(|method| method.starts_with("conversations."))
    .expect("the run reads a conversation");
  assert_eq!(requests[limited], requests[limited + 1], "the read that got 429 is sent again");
}

#[tokio::test]
async fn a_burst_whose_draft_was_sent_is_not_read_again_on_the_next_run() {
  let harness = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![mention(660)])).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_SENT), 1);
  let before = harness.requests().len();
  harness.run().await;
  let later: Vec<String> = harness.requests().into_iter().skip(before).collect();
  assert!(later.iter().all(|method| !method.starts_with("conversations.")), "{later:?}");
  assert_eq!(harness.posted().len(), 1);
}

#[tokio::test]
async fn a_burst_that_cannot_be_read_for_an_hour_gets_one_undecided_row_and_no_reply() {
  let slack = Slack::with_asks(vec![mention(3700)]);
  slack.fail_conversation_reads.store(true, Ordering::SeqCst);
  let harness = Harness::start(DEFAULT_PLACES, true, slack).await;
  harness.run().await;
  assert!(harness.posted().is_empty(), "a burst that was never read is not answered");
  assert_eq!(harness.count(DRAFT_REGISTERED), 0);
  let key: log::Key = (PUBLIC_CHANNEL.to_string(), ts_ago(3700).parse().expect("the ts parses"));
  let row = harness.log();
  let record = record_of(&row, &key).expect("the operator gets a row for the burst");
  assert!(matches!(&record.outcome, log::Outcome::Skipped { reason } if reason == "undecided"));
  let before = harness.events();
  harness.run().await;
  assert_eq!(harness.events(), before, "the row is written once");
}

#[tokio::test]
async fn a_burst_that_cannot_be_read_within_the_hour_is_tried_again_by_the_next_run() {
  let slack = Slack::with_asks(vec![mention(900)]);
  slack.fail_conversation_reads.store(true, Ordering::SeqCst);
  let harness = Harness::start(DEFAULT_PLACES, true, slack).await;
  let before = harness.events();
  harness.run().await;
  assert_eq!(harness.events(), before, "a read error within the hour writes nothing");
  assert!(harness.posted().is_empty());
  harness.slack.fail_conversation_reads.store(false, Ordering::SeqCst);
  harness.run().await;
  assert_eq!(harness.posted().len(), 1, "the next run decides the burst");
  assert_eq!(harness.count(DRAFT_SENT), 1);
}

#[tokio::test]
async fn a_dm_and_a_private_channel_are_drafted_under_the_default_config_and_sent_when_listed() {
  for (channel, listed, question) in [
    (DM_CHANNEL, "dm", dm_question(660)),
    (
      PRIVATE_CHANNEL,
      "private_channel",
      ask(&place(Place::Private, PRIVATE_CHANNEL, None), PRIVATE_CHANNEL, 660, "release notes?"),
    ),
  ] {
    let held = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![question.clone()])).await;
    held.run().await;
    assert!(held.posted().is_empty(), "{channel} is a draft under the default config");
    assert!(!held.record_sent(channel, &ts_ago(660)));
    let sent = Harness::start(Some(&[listed]), true, Slack::with_asks(vec![question])).await;
    sent.run().await;
    assert_eq!(sent.posted().len(), 1, "{channel} is sent once its place is listed");
  }
}

#[tokio::test]
async fn an_operator_answer_between_the_decision_and_the_send_sends_nothing() {
  let harness = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![mention(660)])).await;
  harness.inject_before_send(|world| {
    world.messages.push(operator_post(
      PUBLIC_CHANNEL,
      90,
      &format!("<@{COLLEAGUE}> I will take this one."),
    ));
  });
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the decision reached the send check");
  assert!(harness.posted().is_empty(), "the operator answered after the burst");
  assert_eq!(harness.count(DRAFT_SENT), 0);

  let threaded = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![mention(660)])).await;
  threaded.inject_before_send(|world| {
    world.messages.push(thread_reply(
      PUBLIC_CHANNEL,
      &ts_ago(80),
      &ts_ago(660),
      OPERATOR,
      "On it.",
    ));
  });
  threaded.run().await;
  assert_eq!(threaded.count(DRAFT_REGISTERED), 1, "the decision reached the send check");
  assert!(threaded.posted().is_empty(), "the operator answered in the burst's thread");
}

#[tokio::test]
async fn an_edited_or_deleted_question_before_the_send_sends_nothing_and_is_not_read_again() {
  let edited = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![mention(660)])).await;
  edited.inject_before_send(|world| {
    let question =
      world.messages.iter_mut().find(|m| m["ts"] == ts_ago(660)).expect("the question is there");
    question["text"] = json!("an edited question");
  });
  edited.run().await;
  assert_eq!(edited.count(DRAFT_REGISTERED), 1, "the decision reached the send check");
  assert!(edited.posted().is_empty(), "the question changed before the send");
  assert_eq!(edited.count(AUTO_REPLY_HELD), 1, "the held draft is marked");
  let before = conversation_reads(&edited);
  edited.run().await;
  assert_eq!(conversation_reads(&edited) - before, 0, "a held draft is not read again");
  assert!(edited.posted().is_empty(), "a later run sends nothing");

  let deleted = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![mention(660)])).await;
  deleted.inject_before_send(|world| world.messages.retain(|m| m["ts"] != ts_ago(660)));
  deleted.run().await;
  assert_eq!(deleted.count(DRAFT_REGISTERED), 1, "the decision reached the send check");
  assert!(deleted.posted().is_empty(), "the question is gone before the send");
  assert_eq!(deleted.count(AUTO_REPLY_HELD), 1, "the held draft is marked");
}

#[tokio::test]
async fn a_fourth_automatic_reply_in_one_conversation_on_one_day_stays_a_draft() {
  let harness = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![mention(660)])).await;
  {
    let mut world = harness.slack.world.lock().expect("the world is not poisoned");
    for ago in [900, 800, 700] {
      let text = fixed_text::marked(&format!("earlier reply {ago}"));
      world.messages.push(operator_post(PUBLIC_CHANNEL, ago, &text));
    }
  }
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the decision reached the send check");
  assert!(harness.posted().is_empty(), "three automatic replies already went out today");
  assert!(!harness.record_sent(PUBLIC_CHANNEL, &ts_ago(660)));
}

#[tokio::test]
async fn automatic_replies_in_a_thread_begun_on_an_earlier_day_count_toward_the_daily_cap() {
  let root = ts_ago(30 * 3600);
  let question_ts = ts_ago(660);
  let conversation = place(Place::Open, PUBLIC_CHANNEL, Some("test-room"));
  let text = format!("<@{OPERATOR}> what are the release notes?");
  let question = thread_reply(PUBLIC_CHANNEL, &question_ts, &root, COLLEAGUE, &text);
  let hit = search_reply(&conversation, &question_ts, &root, COLLEAGUE, &text);
  let harness = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![(question, hit)])).await;
  {
    let mut world = harness.slack.world.lock().expect("the world is not poisoned");
    world.messages.push(message(PUBLIC_CHANNEL, &root, COLLEAGUE, "a thread begun earlier"));
    for ago in [900, 800, 700] {
      let reply = fixed_text::marked(&format!("earlier thread reply {ago}"));
      world.messages.push(thread_reply(PUBLIC_CHANNEL, &ts_ago(ago), &root, OPERATOR, &reply));
    }
  }
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the decision reached the send check");
  assert!(harness.posted().is_empty(), "three automatic replies went out today in the thread");
  assert!(!harness.record_sent(PUBLIC_CHANNEL, &root));
}

#[tokio::test]
async fn an_interim_sentence_waits_for_room_under_the_daily_cap() {
  let harness = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![mention(901)])).await;
  {
    let mut world = harness.slack.world.lock().expect("the world is not poisoned");
    for ago in [300, 250, 200] {
      let text = fixed_text::marked(&format!("earlier reply {ago}"));
      world.messages.push(operator_post(PUBLIC_CHANNEL, ago, &text));
    }
  }
  harness.run().await;
  assert!(harness.posted().is_empty(), "the cap holds the interim sentence as well as the answer");
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the answer stays a draft");
}

#[tokio::test]
async fn a_stop_between_the_post_and_the_log_write_leads_to_one_post_after_the_restart() {
  let harness = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![mention(660)])).await;
  harness.slack.fail_next_post_response.store(true, Ordering::SeqCst);
  harness.run().await;
  assert_eq!(harness.posted().len(), 1, "Slack took the post");
  assert!(!harness.record_sent(PUBLIC_CHANNEL, &ts_ago(660)), "the log holds no sent mark yet");

  harness.run().await;
  assert_eq!(harness.posted().len(), 1, "the restart finds the post and sends nothing");
  assert!(harness.record_sent(PUBLIC_CHANNEL, &ts_ago(660)), "the draft is shown as answered");
  assert_eq!(harness.count(DRAFT_FAILED), 1);
}

#[tokio::test]
async fn a_burst_of_61_minutes_is_drafted_and_a_burst_of_25_hours_is_ignored() {
  let drafted = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![mention(3660)])).await;
  drafted.run().await;
  assert!(drafted.posted().is_empty(), "past 60 minutes a burst is a draft only");
  assert_eq!(drafted.count(DRAFT_REGISTERED), 1);
  let after_first = drafted.events();
  drafted.run().await;
  assert!(drafted.posted().is_empty(), "a later run does not send the old draft either");
  assert_eq!(drafted.events(), after_first, "a later run over the same burst writes nothing");

  let ignored =
    Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![mention(25 * 3600)])).await;
  let before = ignored.events();
  ignored.run().await;
  assert!(ignored.posted().is_empty());
  assert_eq!(ignored.events(), before, "an ignored burst writes nothing");
}

#[tokio::test]
async fn a_decision_over_fifteen_minutes_posts_the_interim_sentence_once_and_then_the_answer() {
  // A burst 901 seconds old has no wait left before the interim sentence. The decision's material search waits for
  // that sentence, so the decision is still pending when the interim time comes, and the run never races the timer.
  let harness = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![mention(901)])).await;
  harness.slack.hold_material_search.store(true, Ordering::SeqCst);
  harness.run().await;
  let posted = harness.posted();
  assert_eq!(posted.len(), 2, "the interim sentence, then the answer");
  assert!(gate::is_interim(posted[0]["text"].as_str().expect("the post has text")));
  assert!(fixed_text::is_ai_reply(posted[1]["text"].as_str().expect("the post has text")));
  assert!(!gate::is_interim(posted[1]["text"].as_str().expect("the post has text")));
}

#[tokio::test]
async fn a_run_without_news_leaves_the_session_log_byte_for_byte_the_same() {
  let harness = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![mention(660)])).await;
  harness.run().await;
  assert_eq!(
    harness.posted().len(),
    1,
    "the first run sends, so the second has a sent record to read"
  );
  let before = serde_json::to_string(&harness.events()).expect("the log serializes");
  let news = harness.run().await;
  assert!(news.is_empty(), "the second run has nothing new");
  assert_eq!(serde_json::to_string(&harness.events()).expect("the log serializes"), before);
}

#[tokio::test]
async fn the_operators_own_answer_writes_one_seen_mark_and_an_automatic_reply_writes_none() {
  let harness =
    Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![dm_question(660)])).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the question has an open row");
  assert_eq!(harness.count(AUTO_REPLY_SEEN), 0);

  let automatic = fixed_text::marked("a reply by the program");
  harness.slack.world.lock().expect("the world is not poisoned").messages.push(message(
    DM_CHANNEL,
    &ts_ago(100),
    OPERATOR,
    &automatic,
  ));
  harness.run().await;
  assert_eq!(harness.count(AUTO_REPLY_SEEN), 0, "an automatic reply is not the operator's answer");

  harness.slack.world.lock().expect("the world is not poisoned").messages.push(operator_post(
    DM_CHANNEL,
    50,
    "I am on it.",
  ));
  harness.run().await;
  harness.run().await;
  assert_eq!(
    harness.count(AUTO_REPLY_SEEN),
    1,
    "one mark for the operator's answer, however many runs"
  );
}

#[tokio::test]
async fn with_the_cron_task_disabled_nothing_is_searched_decided_or_sent() {
  let harness = Harness::start(DEFAULT_PLACES, false, Slack::with_asks(vec![mention(660)])).await;
  let before = harness.events();
  let news = harness.run().await;
  assert!(news.is_empty());
  assert!(!harness.requests().iter().any(|method| method == "search.messages"), "no search runs");
  assert!(harness.posted().is_empty());
  assert_eq!(harness.events(), before);
}

#[tokio::test]
async fn the_list_page_reads_the_binding_and_the_places_as_they_are_now() {
  let on =
    Harness::start(Some(&["public_channel", "dm"]), true, Slack::with_asks(Vec::new())).await;
  let state = Status.automatic(&on.features, &on.slack.session).expect("the state reads");
  assert!(state.enabled);
  assert!(matches!(state.places.as_slice(), [ReplyPlace::PublicChannel, ReplyPlace::Dm]));

  let off = Harness::start(Some(&["public_channel"]), false, Slack::with_asks(Vec::new())).await;
  let state = Status.automatic(&off.features, &off.slack.session).expect("the state reads");
  assert!(!state.enabled);
}

#[test]
fn one_burst_holds_one_claim_at_a_time() {
  let at = SlackTs::from_secs(NOW);
  let first = guard::claim("session-a", PUBLIC_CHANNEL, at).expect("the first claim is granted");
  assert!(guard::claim("session-a", PUBLIC_CHANNEL, at).is_none(), "a second run skips the burst");
  drop(first);
  assert!(
    guard::claim("session-a", PUBLIC_CHANNEL, at).is_some(),
    "the burst is free once the run ends"
  );
}

/// The conversation reads the harness has seen so far: every history, replies and channel read.
/// The last record of `key` in the log.
fn record_of<'a>(log: &'a log::Log, key: &log::Key) -> Option<&'a log::Record> {
  log.records().filter(|record| record.channel == key.0 && record.ts == key.1).last()
}

fn conversation_reads(harness: &Harness) -> usize {
  harness.requests().iter().filter(|method| method.starts_with("conversations.")).count()
}

/// A DM question sent `ago` seconds before the run, with the text it carries.
fn dm_text(ago: i64, text: &str) -> (Value, Value) {
  ask(&place(PLAIN_DM, DM_CHANNEL, None), DM_CHANNEL, ago, text)
}

#[tokio::test]
async fn a_run_with_nothing_new_reads_no_conversation_for_decided_dm_messages() {
  let questions = vec![dm_text(660, "first question"), dm_text(640, "second question")];
  let harness = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(questions)).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the first run decides the burst");
  let before = conversation_reads(&harness);
  harness.run().await;
  assert_eq!(conversation_reads(&harness) - before, 0, "a covered trigger is not read again");
}

#[tokio::test]
async fn a_run_with_nothing_new_reads_no_conversation_for_a_private_mention_with_an_unsent_draft() {
  let conversation = place(Place::Private, PRIVATE_CHANNEL, Some("test-private"));
  let question = format!("<@{OPERATOR}> what are the release notes?");
  let slack = Slack::with_asks(vec![ask(&conversation, PRIVATE_CHANNEL, 660, &question)]);
  let harness = Harness::start(DEFAULT_PLACES, true, slack).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the first run drafts the reply");
  assert_eq!(harness.count(DRAFT_SENT), 0, "a private channel is not sent by itself by default");
  let before = conversation_reads(&harness);
  harness.run().await;
  assert_eq!(
    conversation_reads(&harness) - before,
    0,
    "an unsent draft outside automatic places is not read"
  );
}

#[tokio::test]
async fn a_run_with_nothing_new_reads_no_conversation_for_a_thread_reply_trigger() {
  let conversation = place(Place::Open, PUBLIC_CHANNEL, Some("test-room"));
  let root = ts_ago(900);
  let question = format!("<@{OPERATOR}> what are the release notes?");
  let mut slack = Slack::with_asks(Vec::new());
  slack.world.get_mut().expect("the world is not poisoned").messages.push(message(
    PUBLIC_CHANNEL,
    &root,
    OTHER_PERSON,
    "a thread about the release",
  ));
  slack.add_ask((
    thread_reply(PUBLIC_CHANNEL, &ts_ago(660), &root, COLLEAGUE, &question),
    search_reply(&conversation, &ts_ago(660), &root, COLLEAGUE, &question),
  ));
  let harness = Harness::start(DEFAULT_PLACES, true, slack).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the first run decides the thread's burst");
  let before = conversation_reads(&harness);
  harness.run().await;
  assert_eq!(conversation_reads(&harness) - before, 0, "a covered thread reply is not read again");
}

#[tokio::test]
async fn a_top_level_operator_post_is_no_answer_to_a_thread_row_and_costs_no_read() {
  let conversation = place(Place::Open, PUBLIC_CHANNEL, Some("test-room"));
  let root = ts_ago(900);
  let question = format!("<@{OPERATOR}> what are the release notes?");
  let mut slack = Slack::with_asks(Vec::new());
  slack.world.get_mut().expect("the world is not poisoned").messages.push(message(
    PUBLIC_CHANNEL,
    &root,
    OTHER_PERSON,
    "a thread about the release",
  ));
  slack.add_ask((
    thread_reply(PUBLIC_CHANNEL, &ts_ago(660), &root, COLLEAGUE, &question),
    search_reply(&conversation, &ts_ago(660), &root, COLLEAGUE, &question),
  ));
  // No automatic place: the thread's draft stays unsent, so the row is open and the operator search reaches it.
  let none: &[&str] = &[];
  let harness = Harness::start(Some(none), true, slack).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the first run decides the thread's burst");
  harness.slack.world.lock().expect("the world is not poisoned").messages.push(operator_post(
    PUBLIC_CHANNEL,
    300,
    "a note at the top level of the channel",
  ));
  let before = conversation_reads(&harness);
  harness.run().await;
  assert_eq!(
    conversation_reads(&harness) - before,
    0,
    "a top-level post is no answer to a thread row, so the row's thread is not read"
  );
  assert_eq!(harness.count(AUTO_REPLY_SEEN), 0, "the thread row is not marked seen");
}

#[tokio::test]
async fn a_trigger_older_than_a_day_costs_no_read_on_any_run() {
  let harness = Harness::start(
    DEFAULT_PLACES,
    true,
    Slack::with_asks(vec![dm_text(88_000, "an old question")]),
  )
  .await;
  harness.run().await;
  harness.run().await;
  assert_eq!(conversation_reads(&harness), 0, "a trigger past its 24 hours is not read");
  assert_eq!(harness.count(DRAFT_REGISTERED), 0);
}

#[tokio::test]
async fn five_open_rows_with_no_operator_answer_cost_no_read_on_the_next_run() {
  let questions: Vec<(Value, Value)> =
    (0..5).map(|n| dm_text(700 + 1000 * n, &format!("question {n}"))).collect();
  let none: &[&str] = &[];
  let harness = Harness::start(Some(none), true, Slack::with_asks(questions)).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 5, "each burst is decided and left unsent");
  let before = conversation_reads(&harness);
  harness.run().await;
  assert_eq!(conversation_reads(&harness) - before, 0, "no open row is read without an answer");
}

#[tokio::test]
async fn an_operator_answer_before_the_decision_writes_one_seen_row_and_no_later_read() {
  let slack = Slack::with_asks(vec![dm_text(660, "what are the release notes?")]);
  slack.world.lock().expect("the world is not poisoned").messages.push(operator_post(
    DM_CHANNEL,
    600,
    "I will take this one.",
  ));
  let harness = Harness::start(DEFAULT_PLACES, true, slack).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 0, "the operator answered before the decision");
  assert_eq!(harness.count(AUTO_REPLY_SKIPPED), 1, "the burst gets one row");
  assert_eq!(harness.count(AUTO_REPLY_SEEN), 1, "the row is marked seen");
  assert!(harness.posted().is_empty(), "the operator answered, so nothing is posted");
  let before = conversation_reads(&harness);
  harness.run().await;
  assert_eq!(conversation_reads(&harness) - before, 0, "the covered burst is not read again");
}

#[tokio::test]
async fn a_bot_post_that_mentions_the_operator_is_never_read() {
  let (mut bot_message, mut bot_hit) = dm_text(660, "a notice from a bot");
  bot_message["bot_id"] = json!("B0TESTBOT");
  bot_hit["bot_id"] = json!("B0TESTBOT");
  let harness =
    Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![(bot_message, bot_hit)])).await;
  harness.run().await;
  harness.run().await;
  assert_eq!(conversation_reads(&harness), 0, "a bot's post is not a question, so no run reads it");
  assert_eq!(harness.count(DRAFT_REGISTERED), 0);
  assert_eq!(harness.count(AUTO_REPLY_SKIPPED), 0, "a bot's post gets no row");
}

#[tokio::test]
async fn a_dm_posted_after_a_decided_burst_starts_a_new_decision() {
  let harness =
    Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![dm_text(660, "first question")]))
      .await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1);
  harness.slack.add_ask(dm_text(620, "a later question"));
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 2, "the later message is a trigger of its own");
}

#[tokio::test]
async fn two_bursts_with_identical_text_in_one_dm_are_each_decided() {
  let text = "what are the release notes?";
  let harness =
    Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![dm_text(640, text)])).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1);
  harness.slack.add_ask(dm_text(3000, text));
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 2, "the earlier burst, still undecided, is decided");
}

#[tokio::test]
async fn an_unsent_draft_in_an_automatic_place_inside_the_window_is_sent_on_the_next_run() {
  let slack = Slack::with_asks(vec![dm_text(660, "what are the release notes?")]);
  slack.fail_reads_after_register.store(true, Ordering::SeqCst);
  let harness = Harness::start(Some(&["dm"]), true, slack).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the first run registers the draft");
  assert_eq!(harness.count(DRAFT_SENT), 0, "the send check fails, so the draft stays unsent");
  harness.slack.fail_conversation_reads.store(false, Ordering::SeqCst);
  harness.run().await;
  assert_eq!(harness.count(DRAFT_SENT), 1, "the next run checks the draft again and sends it");
  assert_eq!(harness.posted().len(), 1);
}

#[tokio::test]
async fn an_operator_reply_in_an_unrelated_thread_marks_no_row_and_the_held_draft_still_sends() {
  let slack = Slack::with_asks(vec![mention(660)]);
  slack.fail_reads_after_register.store(true, Ordering::SeqCst);
  let harness = Harness::start(DEFAULT_PLACES, true, slack).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the first run registers the draft");
  assert_eq!(harness.count(DRAFT_SENT), 0, "the send check fails, so the draft stays unsent");
  {
    let mut world = harness.slack.world.lock().expect("the world is not poisoned");
    let root = ts_ago(3000);
    world.messages.push(message(
      PUBLIC_CHANNEL,
      &root,
      OTHER_PERSON,
      "an older thread about the release",
    ));
    world.messages.push(thread_reply(
      PUBLIC_CHANNEL,
      &ts_ago(400),
      &root,
      OPERATOR,
      "a note in that thread",
    ));
  }
  // The send check still fails in the second run, so the draft is open when the run's seen pass looks at the row.
  harness.run().await;
  assert_eq!(harness.count(DRAFT_SENT), 0, "the send check still fails");
  assert_eq!(
    harness.count(AUTO_REPLY_SEEN),
    0,
    "a thread that no message of the burst began is no answer to a top-level row"
  );
  harness.slack.fail_conversation_reads.store(false, Ordering::SeqCst);
  harness.run().await;
  assert_eq!(harness.count(DRAFT_SENT), 1, "the held draft is still sent on the next run");
  assert_eq!(harness.posted().len(), 1);
}

#[tokio::test]
async fn an_operator_answer_marks_each_open_row_at_top_level_and_in_its_thread() {
  let none: &[&str] = &[];
  let conversation = place(Place::Open, PUBLIC_CHANNEL, Some("test-room"));
  let root = ts_ago(900);
  let question = format!("<@{OPERATOR}> what are the release notes?");
  let mut slack = Slack::with_asks(vec![mention(660)]);
  slack.world.get_mut().expect("the world is not poisoned").messages.push(message(
    PUBLIC_CHANNEL,
    &root,
    OTHER_PERSON,
    "a thread about the release",
  ));
  slack.add_ask((
    thread_reply(PUBLIC_CHANNEL, &ts_ago(680), &root, COLLEAGUE, &question),
    search_reply(&conversation, &ts_ago(680), &root, COLLEAGUE, &question),
  ));
  let harness = Harness::start(Some(none), true, slack).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 2, "both bursts are decided and left unsent");
  {
    let slack = &harness.slack;
    let mut world = slack.world.lock().expect("the world is not poisoned");
    world.messages.push(operator_post(PUBLIC_CHANNEL, 300, "the release notes are linked above"));
    world.messages.push(thread_reply(
      PUBLIC_CHANNEL,
      &ts_ago(300),
      &root,
      OPERATOR,
      "the thread's answer",
    ));
  }
  harness.run().await;
  assert_eq!(harness.count(AUTO_REPLY_SEEN), 2, "each open row gets its seen mark");
}

#[tokio::test]
async fn a_429_with_a_long_retry_after_ends_the_run_and_the_next_run_decides_the_burst() {
  let slack = Slack::with_asks(vec![mention(660)]);
  *slack.rate_limit_next_conversation_read.lock().expect("the slot is not poisoned") = Some(600);
  let harness = Harness::start(DEFAULT_PLACES, true, slack).await;
  harness.run().await;
  assert_eq!(
    harness.count(DRAFT_REGISTERED),
    0,
    "the run does not wait out a 600-second Retry-After"
  );
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the next run decides the burst");
}

#[tokio::test]
async fn an_operator_answer_before_a_channel_burst_grows_settles_the_row_without_a_read() {
  let none: &[&str] = &[];
  let harness = Harness::start(Some(none), true, Slack::with_asks(vec![mention(660)])).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the question is decided");
  {
    let mut world = harness.slack.world.lock().expect("the world is not poisoned");
    world.messages.push(operator_post(PUBLIC_CHANNEL, 400, "I will look into it"));
    world.messages.push(message(PUBLIC_CHANNEL, &ts_ago(390), COLLEAGUE, "one more detail"));
  }
  let before = conversation_reads(&harness);
  harness.run().await;
  assert_eq!(
    conversation_reads(&harness) - before,
    0,
    "the operator's answer is read from the search"
  );
  assert_eq!(harness.count(AUTO_REPLY_SEEN), 1, "the operator's answer marks the row");
  let before = conversation_reads(&harness);
  harness.run().await;
  assert_eq!(
    conversation_reads(&harness) - before,
    0,
    "a run with nothing new reads no conversation"
  );
  assert_eq!(harness.count(AUTO_REPLY_SEEN), 1, "the mark is written once");
}

#[tokio::test]
async fn an_operator_answer_before_a_dm_burst_grows_settles_the_row_and_the_later_message_gets_its_own_decision()
 {
  let none: &[&str] = &[];
  let harness =
    Harness::start(Some(none), true, Slack::with_asks(vec![dm_text(660, "first question")])).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the first question is decided");
  harness.slack.world.lock().expect("the world is not poisoned").messages.push(operator_post(
    DM_CHANNEL,
    650,
    "I will look into it",
  ));
  harness.slack.add_ask(dm_text(620, "a follow-up"));
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 2, "the follow-up gets its own decision");
  assert_eq!(
    harness.count(AUTO_REPLY_SEEN),
    1,
    "the operator's answer marks the first question's row"
  );
  let before = conversation_reads(&harness);
  harness.run().await;
  assert_eq!(
    conversation_reads(&harness) - before,
    0,
    "a run with nothing new reads no conversation"
  );
  assert_eq!(harness.count(AUTO_REPLY_SEEN), 1, "the mark is written once");
}

#[tokio::test]
async fn an_operator_reply_in_a_thread_burst_settles_the_row_without_a_read() {
  let conversation = place(Place::Open, PUBLIC_CHANNEL, Some("test-room"));
  let root = ts_ago(900);
  let question = format!("<@{OPERATOR}> what are the release notes?");
  let mut slack = Slack::with_asks(Vec::new());
  slack.world.get_mut().expect("the world is not poisoned").messages.push(message(
    PUBLIC_CHANNEL,
    &root,
    OTHER_PERSON,
    "a thread about the release",
  ));
  slack.add_ask((
    thread_reply(PUBLIC_CHANNEL, &ts_ago(660), &root, COLLEAGUE, &question),
    search_reply(&conversation, &ts_ago(660), &root, COLLEAGUE, &question),
  ));
  let none: &[&str] = &[];
  let harness = Harness::start(Some(none), true, slack).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the question is decided");
  {
    let mut world = harness.slack.world.lock().expect("the world is not poisoned");
    world.messages.push(thread_reply(
      PUBLIC_CHANNEL,
      &ts_ago(650),
      &root,
      OPERATOR,
      "I will look into it",
    ));
    world.messages.push(thread_reply(
      PUBLIC_CHANNEL,
      &ts_ago(640),
      &root,
      COLLEAGUE,
      "more detail",
    ));
  }
  let before = conversation_reads(&harness);
  harness.run().await;
  assert_eq!(
    conversation_reads(&harness) - before,
    0,
    "the operator's reply is read from the search"
  );
  assert_eq!(harness.count(AUTO_REPLY_SEEN), 1, "the operator's reply marks the thread row");
  let before = conversation_reads(&harness);
  harness.run().await;
  assert_eq!(
    conversation_reads(&harness) - before,
    0,
    "a run with nothing new reads no conversation"
  );
  assert_eq!(harness.count(AUTO_REPLY_SEEN), 1, "the mark is written once");
}

#[tokio::test]
async fn a_reply_in_a_thread_begun_yesterday_counts_toward_the_daily_cap_with_replies_today() {
  let root = ts_ago(30 * 3600);
  let harness = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![mention(660)])).await;
  {
    let mut world = harness.slack.world.lock().expect("the world is not poisoned");
    for ago in [900, 800] {
      let text = fixed_text::marked(&format!("earlier reply {ago}"));
      world.messages.push(operator_post(PUBLIC_CHANNEL, ago, &text));
    }
    world.messages.push(message(PUBLIC_CHANNEL, &root, COLLEAGUE, "a thread begun yesterday"));
    let reply = fixed_text::marked("earlier thread reply");
    world.messages.push(thread_reply(PUBLIC_CHANNEL, &ts_ago(700), &root, OPERATOR, &reply));
  }
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the decision reached the send check");
  assert!(
    harness.posted().is_empty(),
    "three automatic replies went out today, one in yesterday's thread"
  );
}

#[tokio::test]
async fn an_automatic_reply_sent_earlier_in_a_run_counts_toward_the_daily_cap() {
  let root = ts_ago(2000);
  let conversation = place(Place::Open, PUBLIC_CHANNEL, Some("test-room"));
  let question_ts = ts_ago(660);
  let text = format!("<@{OPERATOR}> what are the release notes?");
  let slack = Slack::with_asks(vec![mention(1300)]);
  slack.add_ask((
    thread_reply(PUBLIC_CHANNEL, &question_ts, &root, COLLEAGUE, &text),
    search_reply(&conversation, &question_ts, &root, COLLEAGUE, &text),
  ));
  let harness = Harness::start(DEFAULT_PLACES, true, slack).await;
  {
    let mut world = harness.slack.world.lock().expect("the world is not poisoned");
    world.messages.push(message(PUBLIC_CHANNEL, &root, COLLEAGUE, "a thread begun earlier"));
    for ago in [1500, 1400] {
      let reply = fixed_text::marked(&format!("earlier reply {ago}"));
      world.messages.push(operator_post(PUBLIC_CHANNEL, ago, &reply));
    }
  }
  harness.run().await;
  let replies: Vec<Value> = harness
    .posted()
    .into_iter()
    .filter(|post| !gate::is_interim(post["text"].as_str().unwrap_or_default()))
    .collect();
  assert_eq!(
    replies.len(),
    1,
    "the first burst's reply is the third of the day, so the thread burst holds"
  );
  assert_eq!(harness.count(DRAFT_REGISTERED), 2, "both bursts are decided");
}

#[tokio::test]
async fn an_operator_reply_inside_a_thread_burst_costs_no_read_on_later_runs() {
  let conversation = place(Place::Open, PUBLIC_CHANNEL, Some("test-room"));
  let root = ts_ago(900);
  let question = format!("<@{OPERATOR}> what are the release notes?");
  let mut slack = Slack::with_asks(Vec::new());
  {
    let world = slack.world.get_mut().expect("the world is not poisoned");
    world.messages.push(message(PUBLIC_CHANNEL, &root, OTHER_PERSON, "a thread about the release"));
    world.messages.push(thread_reply(
      PUBLIC_CHANNEL,
      &ts_ago(650),
      &root,
      OPERATOR,
      "I will look into it",
    ));
    world.messages.push(thread_reply(
      PUBLIC_CHANNEL,
      &ts_ago(640),
      &root,
      COLLEAGUE,
      "more detail",
    ));
  }
  slack.add_ask((
    thread_reply(PUBLIC_CHANNEL, &ts_ago(660), &root, COLLEAGUE, &question),
    search_reply(&conversation, &ts_ago(660), &root, COLLEAGUE, &question),
  ));
  let none: &[&str] = &[];
  let harness = Harness::start(Some(none), true, slack).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the burst is decided");
  let before = conversation_reads(&harness);
  harness.run().await;
  harness.run().await;
  assert_eq!(
    conversation_reads(&harness) - before,
    0,
    "the operator's reply comes before the burst's last message, so no later run reads the thread"
  );
}

#[tokio::test]
async fn a_held_automatic_draft_the_operator_answered_costs_no_read_on_later_runs() {
  let harness = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![mention(660)])).await;
  harness.inject_before_send(|world| {
    world.messages.push(operator_post(
      PUBLIC_CHANNEL,
      90,
      &format!("<@{COLLEAGUE}> I will take this one."),
    ));
  });
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the decision reached the send check");
  assert!(harness.posted().is_empty(), "the operator answered after the burst");
  assert_eq!(harness.count(AUTO_REPLY_SEEN), 1, "the operator's answer marks the row");
  let before = conversation_reads(&harness);
  harness.run().await;
  harness.run().await;
  assert_eq!(
    conversation_reads(&harness) - before,
    0,
    "the row is answered, so the held draft is not checked against the conversation again"
  );
  assert!(harness.posted().is_empty());
}

#[tokio::test]
async fn a_held_automatic_draft_over_the_daily_cap_costs_no_read_on_later_runs() {
  let harness = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![mention(660)])).await;
  {
    let mut world = harness.slack.world.lock().expect("the world is not poisoned");
    for ago in [900, 800, 700] {
      let text = fixed_text::marked(&format!("earlier reply {ago}"));
      world.messages.push(operator_post(PUBLIC_CHANNEL, ago, &text));
    }
  }
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the decision reached the send check");
  assert!(harness.posted().is_empty(), "three automatic replies already went out today");
  let before = conversation_reads(&harness);
  harness.run().await;
  harness.run().await;
  assert_eq!(
    conversation_reads(&harness) - before,
    0,
    "the day's count only grows, so the held draft is not checked against the conversation again"
  );
}

#[tokio::test]
async fn an_operator_answer_to_a_top_level_burst_that_ends_in_its_own_thread_costs_no_read() {
  let mut slack = Slack::with_asks(vec![mention(900)]);
  slack.world.get_mut().expect("the world is not poisoned").messages.push(thread_reply(
    PUBLIC_CHANNEL,
    &ts_ago(700),
    &ts_ago(900),
    COLLEAGUE,
    "more detail",
  ));
  let harness = Harness::start(DEFAULT_PLACES, true, slack).await;
  harness.inject_before_send(|world| {
    world.messages.push(operator_post(
      PUBLIC_CHANNEL,
      600,
      &format!("<@{COLLEAGUE}> I will take this one."),
    ));
  });
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the decision reached the send check");
  assert!(harness.posted().is_empty(), "the operator answered after the burst");
  assert_eq!(
    harness.count(AUTO_REPLY_SEEN),
    1,
    "the operator's top-level answer marks the row, the burst's last message being its reply"
  );
  let before = conversation_reads(&harness);
  harness.run().await;
  harness.run().await;
  assert_eq!(
    conversation_reads(&harness) - before,
    0,
    "the row is answered, so the held draft is not checked against the conversation again"
  );
  assert!(harness.posted().is_empty());
}

#[tokio::test]
async fn an_operator_reply_in_the_thread_of_a_top_level_message_settles_a_burst_that_ends_in_a_reply()
 {
  let none: &[&str] = &[];
  let mut slack = Slack::with_asks(vec![mention(900)]);
  {
    let world = slack.world.get_mut().expect("the world is not poisoned");
    world.messages.push(message(PUBLIC_CHANNEL, &ts_ago(800), COLLEAGUE, "a second note"));
    world.messages.push(thread_reply(
      PUBLIC_CHANNEL,
      &ts_ago(700),
      &ts_ago(900),
      COLLEAGUE,
      "more detail",
    ));
  }
  let harness = Harness::start(Some(none), true, slack).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the burst is decided");
  harness.slack.world.lock().expect("the world is not poisoned").messages.push(thread_reply(
    PUBLIC_CHANNEL,
    &ts_ago(600),
    &ts_ago(800),
    OPERATOR,
    "I will look into it",
  ));
  let before = conversation_reads(&harness);
  harness.run().await;
  assert_eq!(
    conversation_reads(&harness) - before,
    0,
    "the operator's answer is read from the search"
  );
  assert_eq!(
    harness.count(AUTO_REPLY_SEEN),
    1,
    "the operator's reply in the thread of a burst message marks the row"
  );
}

#[tokio::test]
async fn a_thread_begun_by_another_person_after_a_top_level_row_is_no_answer_to_it() {
  let none: &[&str] = &[];
  let harness = Harness::start(Some(none), true, Slack::with_asks(vec![mention(900)])).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the question is decided");
  {
    let mut world = harness.slack.world.lock().expect("the world is not poisoned");
    world.messages.push(message(PUBLIC_CHANNEL, &ts_ago(500), OTHER_PERSON, "an unrelated note"));
    world.messages.push(thread_reply(
      PUBLIC_CHANNEL,
      &ts_ago(450),
      &ts_ago(500),
      OPERATOR,
      "I will look into it",
    ));
  }
  let before = conversation_reads(&harness);
  harness.run().await;
  assert_eq!(
    conversation_reads(&harness) - before,
    0,
    "the operator's reply is read from the search"
  );
  assert_eq!(
    harness.count(AUTO_REPLY_SEEN),
    0,
    "a thread that no message of the burst began, begun after the decision, is no answer to a top-level row"
  );
  let before = conversation_reads(&harness);
  harness.run().await;
  assert_eq!(
    conversation_reads(&harness) - before,
    0,
    "a run with nothing new reads no conversation"
  );
  assert_eq!(harness.count(AUTO_REPLY_SEEN), 0, "the row stays open and no mark is written");
}

#[tokio::test]
async fn a_thread_question_after_an_edit_to_its_burst_gets_its_own_decision() {
  let conversation = place(Place::Open, PUBLIC_CHANNEL, Some("test-room"));
  let root = ts_ago(900);
  let first = format!("<@{OPERATOR}> what are the release notes?");
  let second = format!("<@{OPERATOR}> and when do they ship?");
  let mut slack = Slack::with_asks(Vec::new());
  slack.world.get_mut().expect("the world is not poisoned").messages.push(message(
    PUBLIC_CHANNEL,
    &root,
    OTHER_PERSON,
    "a thread about the release",
  ));
  slack.add_ask((
    thread_reply(PUBLIC_CHANNEL, &ts_ago(660), &root, COLLEAGUE, &first),
    search_reply(&conversation, &ts_ago(660), &root, COLLEAGUE, &first),
  ));
  let harness = Harness::start(DEFAULT_PLACES, true, slack).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_SENT), 1, "the first question is answered in the thread");
  {
    let mut world = harness.slack.world.lock().expect("the world is not poisoned");
    let question =
      world.messages.iter_mut().find(|m| m["ts"] == ts_ago(660)).expect("the question is there");
    question["text"] = json!("an edited first question");
  }
  harness.slack.add_ask((
    thread_reply(PUBLIC_CHANNEL, &ts_ago(620), &root, COLLEAGUE, &second),
    search_reply(&conversation, &ts_ago(620), &root, COLLEAGUE, &second),
  ));
  harness.run().await;
  assert_eq!(
    harness.count(DRAFT_REGISTERED),
    2,
    "the second question, which the edit left outside the first record's text, is decided"
  );
  let before = conversation_reads(&harness);
  harness.run().await;
  assert_eq!(
    conversation_reads(&harness) - before,
    0,
    "once decided, the second question is not read again"
  );
}

#[tokio::test]
async fn a_second_thread_question_after_a_decided_burst_gets_its_own_decision() {
  let conversation = place(Place::Open, PUBLIC_CHANNEL, Some("test-room"));
  let root = ts_ago(2400);
  let first = format!("<@{OPERATOR}> what are the release notes?");
  let second = format!("<@{OPERATOR}> and when do they ship?");
  let mut slack = Slack::with_asks(Vec::new());
  slack.world.get_mut().expect("the world is not poisoned").messages.push(message(
    PUBLIC_CHANNEL,
    &root,
    OTHER_PERSON,
    "a thread about the release",
  ));
  slack.add_ask((
    thread_reply(PUBLIC_CHANNEL, &ts_ago(2000), &root, COLLEAGUE, &first),
    search_reply(&conversation, &ts_ago(2000), &root, COLLEAGUE, &first),
  ));
  let harness = Harness::start(DEFAULT_PLACES, true, slack).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_SENT), 1, "the first question is answered in the thread");
  harness.slack.add_ask((
    thread_reply(PUBLIC_CHANNEL, &ts_ago(900), &root, COLLEAGUE, &second),
    search_reply(&conversation, &ts_ago(900), &root, COLLEAGUE, &second),
  ));
  harness.run().await;
  assert_eq!(
    harness.count(DRAFT_REGISTERED),
    2,
    "the second question, a burst of its own in the same thread, is decided"
  );
  let before = conversation_reads(&harness);
  harness.run().await;
  assert_eq!(
    conversation_reads(&harness) - before,
    0,
    "a run with nothing new reads no conversation"
  );
}

/// Burst 1 in a thread is answered by the operator before it is decided, so its row is seen. Burst 2 comes later in the
/// same thread, and its first automatic send fails. The next run sends burst 2's draft; burst 1 stays seen.
#[tokio::test]
async fn a_later_thread_burst_whose_first_send_failed_is_sent_by_the_next_run() {
  let conversation = place(Place::Open, PUBLIC_CHANNEL, Some("test-room"));
  let root = ts_ago(4000);
  let first = format!("<@{OPERATOR}> what are the release notes?");
  let second = format!("<@{OPERATOR}> and when do they ship?");
  let mut slack = Slack::with_asks(Vec::new());
  slack.world.get_mut().expect("the world is not poisoned").messages.push(message(
    PUBLIC_CHANNEL,
    &root,
    OTHER_PERSON,
    "a thread about the release",
  ));
  slack.add_ask((
    thread_reply(PUBLIC_CHANNEL, &ts_ago(1800), &root, COLLEAGUE, &first),
    search_reply(&conversation, &ts_ago(1800), &root, COLLEAGUE, &first),
  ));
  let harness = Harness::start(DEFAULT_PLACES, true, slack).await;
  harness.slack.world.lock().expect("the world is not poisoned").messages.push(thread_reply(
    PUBLIC_CHANNEL,
    &ts_ago(1500),
    &root,
    OPERATOR,
    "I will look into it",
  ));
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 0, "the operator answered the first burst");
  assert_eq!(harness.count(AUTO_REPLY_SEEN), 1, "the first burst's row is marked seen");

  harness.slack.add_ask((
    thread_reply(PUBLIC_CHANNEL, &ts_ago(900), &root, COLLEAGUE, &second),
    search_reply(&conversation, &ts_ago(900), &root, COLLEAGUE, &second),
  ));
  harness.slack.fail_reads_after_register.store(true, Ordering::SeqCst);
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the second burst is decided");
  assert_eq!(harness.count(DRAFT_SENT), 0, "its first send fails, so the draft stays unsent");

  harness.slack.fail_conversation_reads.store(false, Ordering::SeqCst);
  harness.run().await;
  assert_eq!(harness.count(DRAFT_SENT), 1, "the next run sends the second burst's draft");
  assert_eq!(harness.posted().len(), 1);
  let first_burst: SlackTs = ts_ago(1800).parse().expect("the ts parses");
  assert!(harness.log().is_seen(&(PUBLIC_CHANNEL.to_string(), first_burst)), "burst 1 stays seen");
  harness.run().await;
  assert_eq!(harness.count(DRAFT_SENT), 1, "a sent draft is not sent again");
}

/// A mark that an earlier build wrote under the thread parent's time is still read.
#[tokio::test]
async fn a_mark_an_earlier_build_wrote_under_the_thread_parent_is_still_read() {
  let harness = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(Vec::new())).await;
  let root = ts_ago(4000);
  for kind in [AUTO_REPLY_SEEN, AUTO_REPLY_HELD] {
    harness
      .features
      .store
      .persist_and_broadcast(
        &harness.slack.session,
        json!({
          "type": kind,
          "id": uuid::Uuid::new_v4().to_string(),
          ACTOR_FIELD: ACTOR_SYSTEM,
          "channel": PUBLIC_CHANNEL,
          "ts": root,
        }),
      )
      .await
      .expect("the legacy mark writes");
  }
  let key = (PUBLIC_CHANNEL.to_string(), root.parse::<SlackTs>().expect("the ts parses"));
  let log = harness.log();
  assert!(log.is_seen(&key), "the earlier build's seen mark is read");
  assert!(log.is_held(&key), "the earlier build's held mark is read");
}

#[tokio::test]
async fn an_unreadable_thread_follow_up_gets_one_undecided_row_and_keeps_the_earlier_record() {
  let conversation = place(Place::Open, PUBLIC_CHANNEL, Some("test-room"));
  let root = ts_ago(4700);
  let first = format!("<@{OPERATOR}> what are the release notes?");
  let second = format!("<@{OPERATOR}> and when do they ship?");
  let mut slack = Slack::with_asks(Vec::new());
  slack.world.get_mut().expect("the world is not poisoned").messages.push(message(
    PUBLIC_CHANNEL,
    &root,
    OTHER_PERSON,
    "a thread about the release",
  ));
  slack.add_ask((
    thread_reply(PUBLIC_CHANNEL, &ts_ago(4500), &root, COLLEAGUE, &first),
    search_reply(&conversation, &ts_ago(4500), &root, COLLEAGUE, &first),
  ));
  let harness = Harness::start(DEFAULT_PLACES, true, slack).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the first question is decided");
  harness.slack.add_ask((
    thread_reply(PUBLIC_CHANNEL, &ts_ago(3700), &root, COLLEAGUE, &second),
    search_reply(&conversation, &ts_ago(3700), &root, COLLEAGUE, &second),
  ));
  harness.slack.fail_conversation_reads.store(true, Ordering::SeqCst);
  harness.run().await;
  let key: log::Key = (PUBLIC_CHANNEL.to_string(), root.parse().expect("the ts parses"));
  let row = harness.log();
  let record = record_of(&row, &key).expect("the second question gets a row");
  assert!(matches!(&record.outcome, log::Outcome::Skipped { reason } if reason == "undecided"));
  let first_ts = ts_ago(4500).parse().expect("the ts parses");
  assert!(
    row.covering(PUBLIC_CHANNEL, first_ts).is_some(),
    "the first question's record still covers its message"
  );
  let before = conversation_reads(&harness);
  harness.run().await;
  assert_eq!(
    conversation_reads(&harness) - before,
    0,
    "the row ends the reads of the second question"
  );
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "no second decision is written");
}

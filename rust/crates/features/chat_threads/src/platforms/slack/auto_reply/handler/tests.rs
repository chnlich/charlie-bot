//! The cron handler's tests: each run over a fake Slack and a scripted backend, with the clock given to the run. The fake
//! answers the pipeline's reads from the shared test double and accepts the operator's posts; an injection lands between
//! the decision and the send, so each race of the send check is run for real.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::extract::{Query, State};
use axum::http::header::{AUTHORIZATION, RETRY_AFTER};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use charliebot_agents::test_scripted::{
  Responder, ScriptRecord, ScriptedCall, TOOL_LESS_TYPE, register_scripted_types,
};
use charliebot_core::event_types::{
  AUTO_REPLY_HELD, AUTO_REPLY_SEEN, AUTO_REPLY_SKIPPED, DRAFT_FAILED, DRAFT_REGISTERED, DRAFT_SENT,
};
use charliebot_core::reply_to::Place as ReplyPlace;
use charliebot_services::test_home::features_over;
use charliebot_services::{FeatureContext, Late, RuntimeHooks};
use charliebot_store::control_events::{ACTOR_FIELD, ACTOR_SYSTEM};
use charliebot_store::metadata::TaskProfile;
use charliebot_store::{ChatEvent, CreateTask, TaskCaller};
use charliebot_tasks::prompts::SLACK_AUTO_REPLY_WRITE;
use charliebot_tasks::task_runtime::TaskRuntime;
use charliebot_tasks::test_support::task_runtime_over;
use futures_util::FutureExt;
use serde_json::{Map, Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::{Notify, OnceCell};
use tokio::time::Instant;
use uuid::Uuid;

use super::super::burst_read;
use super::super::fixed_text::{self, Language};
use super::super::message::MessageRef;
use super::super::pipeline::Pipeline;
use super::super::tests::{
  COLLEAGUE, OPERATOR, OPERATOR_NAME, PUBLIC_MARK, Place, Script, SlackWorld, base_world,
  json_block, marked, message, place, responder, search_match, search_reply, thread_reply,
};
use super::super::ts::SlackTs;
use super::context::Run;
use super::log::{Key, Log, Outcome, Record, SkippedRow};
use charliebot_core::auto_reply_row::RowReason;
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
/// The bot token the run reads the bot's own user id with.
const BOT_TOKEN: &str = "xoxb-test-bot-token";
/// The bot's own user id, as `auth.test` reports it for the bot token.
const BOT_USER: &str = "U0TESTBOT";
const BOT_ID: &str = "B0TESTBOT";
/// A user of another app: its posts reach the trigger search in the same live form, under its own user id.
const OTHER_BOT: &str = "U0TESTOTHERBOT";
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
  /// The parent's time of each thread that was read.
  threads_read: Mutex<Vec<String>>,
  counter: AtomicU64,
  /// The next post is accepted by Slack but answered with an error: a stop between the post and the log write.
  fail_next_post_response: AtomicBool,
  fail_material_search: AtomicBool,
  slow_audience: AtomicBool,
  /// The text the next post is stored and returned with, where Slack's form of it differs from what was sent.
  stored_as: Mutex<Option<String>>,
  /// The next conversation read is answered 429 with this many seconds of Retry-After.
  rate_limit_next_conversation_read: Mutex<Option<u64>>,
  /// Every conversation history and replies read is answered 429, with a wait too long for the run, while the flag is
  /// set.
  fail_conversation_reads: AtomicBool,
  /// Sets `fail_conversation_reads` at the first conversation read after a draft is registered: the send check fails
  /// after the draft is written, so the draft stays unsent.
  fail_reads_after_register: AtomicBool,
  /// Holds the decision's first material search until the interim sentence is posted, so the decision is still
  /// pending when the interim time comes, whatever the timer does.
  hold_material_search: AtomicBool,
  /// Released by the interim sentence's post.
  interim_posted: Notify,
  /// Runs once, on the decision's first material search: the decision is still running.
  during_decision: Mutex<Option<AfterRegister>>,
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
      json!({"team_id": "T_TEST_HOME", "is_restricted": false, "is_ultra_restricted": false, "is_app_user": true, "profile": {"display_name": "Colleague Test"}}),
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
    if let Some(text) = self.stored_as.lock().expect("the slot is not poisoned").take() {
      posted["text"] = json!(text);
    }
    if let Some(root) = post["thread_ts"].as_str() {
      posted["thread_ts"] = json!(root);
    }
    self.world.lock().expect("the world is not poisoned").messages.push(posted.clone());
    self.posted.lock().expect("the post log is not poisoned").push(posted);
    if is_interim(&post) {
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
  headers: HeaderMap,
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
  if method == "conversations.replies" {
    let root = query.get("ts").expect("a thread read names its parent").clone();
    slack.threads_read.lock().expect("the list is not poisoned").push(root);
  }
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
    let headers = [(RETRY_AFTER, "600")];
    let refused = json!({"ok": false, "error": "ratelimited"});
    return (StatusCode::TOO_MANY_REQUESTS, headers, Json(refused)).into_response();
  }
  if method == "users.info" && slack.slow_audience.swap(false, Ordering::SeqCst) {
    // Let an already due timer fire while the audience is still unknown.
    tokio::time::pause();
    tokio::time::advance(Duration::from_millis(10)).await;
    tokio::task::yield_now().await;
    tokio::time::resume();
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
    if is_material_query(text) && slack.fail_material_search.swap(false, Ordering::SeqCst) {
      return Json(json!({"ok": false, "error": "internal_error"})).into_response();
    }
    let injection = if is_material_query(text) {
      slack.during_decision.lock().expect("the slot is not poisoned").take()
    } else {
      None
    };
    if let Some(injection) = injection {
      injection(&mut slack.world.lock().expect("the world is not poisoned"));
    }
    return Json(slack.search(&query)).into_response();
  }
  // `auth.test` names the caller: the bot token is the bot, and every other token the shared double's operator.
  if method == "auth.test" && bearer_is(&headers, BOT_TOKEN) {
    return Json(
      json!({"ok": true, "user_id": BOT_USER, "bot_id": BOT_ID, "team_id": "T_TEST_HOME"}),
    )
    .into_response();
  }
  let world = slack.world.lock().expect("the world is not poisoned");
  Json(world.answer(&method, &query)).into_response()
}

/// Whether the request's bearer token is `token`.
fn bearer_is(headers: &HeaderMap, token: &str) -> bool {
  headers
    .get(AUTHORIZATION)
    .and_then(|value| value.to_str().ok())
    .is_some_and(|value| value.strip_prefix("Bearer ") == Some(token))
}

/// Whether a search is the material search of a decision: neither a trigger search, nor the operator's own posts.
fn is_material_query(text: &str) -> bool {
  !(text.starts_with("to:me") || text.starts_with("from:") || text.contains("<@"))
}

async fn serve(slack: &Arc<Slack>) -> String {
  let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind a loopback port");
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
  /// Every model call the scripted backend answered, for tests that read what a prompt carried.
  record: Arc<ScriptRecord>,
}

impl Harness {
  async fn start(places: Option<&[&str]>, bound: bool, slack: Slack) -> Self {
    Self::start_with(Script::answering(true), places, bound, slack).await
  }

  /// A harness whose models answer as `script` says.
  async fn start_with(script: Script, places: Option<&[&str]>, bound: bool, slack: Slack) -> Self {
    Self::start_responding(responder(script), places, bound, slack).await
  }

  async fn start_responding(
    respond: Arc<Responder>,
    places: Option<&[&str]>,
    bound: bool,
    slack: Slack,
  ) -> Self {
    let session = slack.session.clone();
    let dir = tempfile::tempdir().expect("the test home exists");
    fs::write(dir.path().join("config.yaml"), config_yaml(places)).expect("the config writes");
    fs::write(
      dir.path().join("credentials.yaml"),
      format!("slack:\n  user_token: {TOKEN}\n  bot_token: {BOT_TOKEN}\n"),
    )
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
    register_scripted_types(&mut hooks, respond, Arc::clone(&record))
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
    Harness { _dir: dir, slack, features, tasks, record }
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

  fn log(&self) -> Log {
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

  /// Runs `injection` while the decision is running.
  fn inject_during_decision(&self, injection: impl FnOnce(&mut SlackWorld) + Send + 'static) {
    *self.slack.during_decision.lock().expect("the slot is not poisoned") =
      Some(Box::new(injection));
  }

  /// The record the run wrote for the burst whose last message is `ts` in `channel`.
  fn record_sent(&self, channel: &str, ts: &str) -> bool {
    let key: Key = (channel.to_string(), ts.parse().expect("the ts parses"));
    let log = self.log();
    match record_of(&log, &key).map(|record| &record.outcome) {
      Some(Outcome::Draft { draft_id, .. }) => log.is_sent(draft_id),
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
    - {{id: writer-model, label: Writer, type: {TOOL_LESS_TYPE}, billing: payg, model: scripted}}
    - {{id: probe-model, label: Probe, type: {TOOL_LESS_TYPE}, billing: payg, model: scripted}}
  pools:
    - {{id: thread, label: Thread, members: [writer-model]}}
    - {{id: cold_read, label: Cold read, members: [probe-model]}}
  calls:
    thread: thread
    cold_read: cold_read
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

/// Whether a post is the interim sentence in the test operator's name.
fn is_interim(post: &Value) -> bool {
  gate::is_interim(post["text"].as_str().unwrap_or_default(), OPERATOR_NAME)
}

/// Puts an emoji of `user` on the message sent at `ts`.
fn react(world: &mut SlackWorld, ts: &str, user: &str) {
  let message = world.messages.iter_mut().find(|m| m["ts"] == ts).expect("the message is there");
  message["reactions"] = json!([{"name": "eyes", "users": [user], "count": 1}]);
}

#[tokio::test]
async fn a_burst_is_due_thirty_minutes_after_its_last_message() {
  let harness = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![mention(3000)])).await;
  let asked: SlackTs = ts_ago(3000).parse().expect("the ts parses");
  let run = |age| run_at(&harness.features, &harness.tasks, asked.plus_secs(age));
  run(29 * 60).await.expect("the run completes");
  assert_eq!(harness.count(DRAFT_REGISTERED), 0);
  run(30 * 60).await.expect("the run completes");
  assert_eq!(harness.count(DRAFT_REGISTERED), 1);
}

#[tokio::test]
async fn two_messages_fifteen_minutes_apart_get_one_reply_due_after_the_second() {
  let slack = Slack::with_asks(vec![
    dm_text(2800, "what are the release notes?"),
    dm_text(1900, "and the date?"),
  ]);
  let harness = Harness::start(Some(&["dm"]), true, slack).await;
  let second: SlackTs = ts_ago(1900).parse().expect("the ts parses");
  run_at(&harness.features, &harness.tasks, second.plus_secs(29 * 60)).await.expect("the run");
  assert_eq!(harness.count(DRAFT_REGISTERED), 0, "the first message alone is not a burst");
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1);
  assert_eq!(harness.posted().len(), 1);
  assert!(harness.record_sent(DM_CHANNEL, &ts_ago(1900)));
}

#[tokio::test]
async fn an_emoji_of_the_operator_on_any_message_of_a_burst_stops_the_reply() {
  let agos = [2100, 2000, 1900];
  let asks = || agos.iter().map(|ago| dm_text(*ago, "what are the release notes?")).collect();
  for ago in agos {
    for (user, replies) in [(OPERATOR, 0), (OTHER_PERSON, 1)] {
      let slack = Slack::with_asks(asks());
      react(&mut slack.world.lock().expect("the world is not poisoned"), &ts_ago(ago), user);
      let harness = Harness::start(Some(&["dm"]), true, slack).await;
      harness.run().await;
      assert_eq!(harness.count(DRAFT_REGISTERED), replies, "{user} on the message {ago}s old");
      assert_eq!(harness.posted().len(), replies, "{user} on the message {ago}s old");
    }
  }
}

#[tokio::test]
async fn an_emoji_that_arrives_while_the_decision_runs_or_before_the_send_stops_the_reply() {
  let deciding = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![mention(1860)])).await;
  deciding.inject_during_decision(|world| react(world, &ts_ago(1860), OPERATOR));
  deciding.run().await;
  assert_eq!(deciding.count(DRAFT_REGISTERED), 0);
  assert!(deciding.posted().is_empty());
  deciding.run().await;
  assert_eq!(deciding.count(DRAFT_REGISTERED), 0);
  assert!(deciding.posted().is_empty());

  let sending = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![mention(1860)])).await;
  sending.inject_before_send(|world| react(world, &ts_ago(1860), OPERATOR));
  sending.run().await;
  assert_eq!(sending.count(DRAFT_REGISTERED), 1, "the decision reached the send check");
  assert!(sending.posted().is_empty());
  assert_eq!(sending.count(AUTO_REPLY_HELD), 1, "the hold is final");
  let before = conversation_reads(&sending);
  sending.run().await;
  assert_eq!(conversation_reads(&sending), before, "a held draft is not tried again");
  assert!(sending.posted().is_empty());
}

/// Calls the interim sentence's check outside a run's decision, in one run, for each public-channel message sent `agos`
/// seconds before the clock.
async fn post_interim_in_one_run(harness: &Harness, agos: &[i64]) {
  let cfg = harness.features.config.get().expect("the config reads");
  let pipeline = Pipeline::open_with(
    &cfg,
    Arc::clone(&harness.features.hooks),
    &harness.features.services.agent_base.values,
    Arc::clone(&harness.tasks.pool),
  )
  .await
  .expect("the pipeline opens");
  let run = Run {
    features: &harness.features,
    session: &harness.slack.session,
    now: SlackTs::from_secs(NOW),
    started: Instant::now(),
    pipeline: &pipeline,
    searched: OnceCell::new(),
    bot_user: OnceCell::new(),
    posted: Mutex::new(Vec::new()),
    triggers: &[],
    interims: Default::default(),
    handled: Mutex::default(),
  };
  for &ago in agos {
    let reference = MessageRef {
      channel: PUBLIC_CHANNEL.to_string(),
      ts: ts_ago(ago).parse().expect("the ts parses"),
      thread_ts: None,
    };
    let burst = burst_read::read(pipeline.slack(), &reference, run.now, false)
      .await
      .expect("the burst reads")
      .expect("the message is a person's");
    gate::post_interim(&run, &burst, ReplyPlace::PublicChannel, Language::English)
      .await
      .expect("the interim check runs");
  }
}

#[tokio::test]
async fn an_operator_post_that_would_hold_the_answer_holds_the_interim_sentence() {
  let interim = fixed_text::marked(fixed_text::checking(Language::English), OPERATOR_NAME);
  // A post that does not name the asker, and this burst's own sentence from an earlier run.
  for (text, ago) in [("thanks, all", 100), (interim.as_str(), 30)] {
    let harness = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![mention(2101)])).await;
    let post = operator_post(PUBLIC_CHANNEL, ago, text);
    harness.slack.world.lock().expect("the world is not poisoned").messages.push(post);
    post_interim_in_one_run(&harness, &[2101]).await;
    assert!(harness.posted().is_empty(), "{text}");
  }
}

#[tokio::test]
async fn an_emoji_before_the_interim_point_stops_the_interim_sentence() {
  let harness = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![mention(2100)])).await;
  react(
    &mut harness.slack.world.lock().expect("the world is not poisoned"),
    &ts_ago(2100),
    OPERATOR,
  );
  post_interim_in_one_run(&harness, &[2100]).await;
  assert!(harness.posted().is_empty());
  react(
    &mut harness.slack.world.lock().expect("the world is not poisoned"),
    &ts_ago(2100),
    OTHER_PERSON,
  );
  post_interim_in_one_run(&harness, &[2100]).await;
  assert_eq!(harness.posted().len(), 1);
}

/// The four kinds of post that answer `question`, each under `opening`.
async fn assert_every_post_opens_with(question: &str, language: Language, opening: &str) {
  let answer = "The release notes are in the test wiki.";
  let text = format!("<@{OPERATOR}> {question}");
  let conversation = place(Place::Open, PUBLIC_CHANNEL, Some("test-room"));
  let asked = || vec![ask(&conversation, PUBLIC_CHANNEL, 2101, &text)];
  let posts = [
    (
      Script::answering_a_part(),
      format!("{answer}\n{}", fixed_text::rest_over(language, OPERATOR_NAME)),
    ),
    (Script::handing_over(), fixed_text::hand_over(language, OPERATOR_NAME)),
  ];
  for (script, body) in posts {
    let slack = Slack::with_asks(asked());
    let harness = Harness::start_with(script, DEFAULT_PLACES, true, slack).await;
    harness.run().await;
    let posted = harness.posted();
    assert_eq!(posted.last().expect("a reply goes out")["text"], format!("{opening}\n\n{body}"));
  }

  // The interim sentence goes out, then the send check fails, so the answer waits for the next run.
  let slack = Slack::with_asks(asked());
  slack.hold_material_search.store(true, Ordering::SeqCst);
  slack.fail_reads_after_register.store(true, Ordering::SeqCst);
  let harness = Harness::start(DEFAULT_PLACES, true, slack).await;
  harness.run().await;
  assert_eq!(harness.posted().len(), 1);
  harness.slack.fail_conversation_reads.store(false, Ordering::SeqCst);
  harness.run().await;
  harness.run().await;
  let texts: Vec<Value> = harness.posted().iter().map(|post| post["text"].clone()).collect();
  let interim = format!("{opening}\n\n{}", fixed_text::checking(language));
  assert_eq!(texts, [json!(interim), json!(format!("{opening}\n\n{answer}"))]);
}

/// The opening line of every post: English, inside square brackets, the same whatever language the message has.
fn opening() -> String {
  format!("[AI auto reply: {OPERATOR_NAME} has not responded for over 30 minutes]")
}

#[tokio::test]
async fn every_post_to_a_chinese_message_opens_with_the_same_line() {
  assert_every_post_opens_with("发布说明在哪里？", Language::Chinese, &opening()).await;
}

#[tokio::test]
async fn every_post_to_an_english_message_opens_with_the_same_line() {
  assert_every_post_opens_with("where are the release notes?", Language::English, &opening()).await;
}

#[tokio::test]
async fn a_public_mention_unanswered_for_thirty_minutes_is_sent_once_and_recorded() {
  let harness = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![mention(1860)])).await;
  harness.run().await;
  let posted = harness.posted();
  assert_eq!(posted.len(), 1, "one labelled reply goes out");
  assert!(fixed_text::is_ai_reply(posted[0]["text"].as_str().expect("the post has text")));
  assert!(harness.record_sent(PUBLIC_CHANNEL, &ts_ago(1860)), "the draft is recorded as sent");
  assert_eq!(harness.count(DRAFT_REGISTERED), 1);
  assert_eq!(harness.count(DRAFT_SENT), 1);
}

#[tokio::test]
async fn a_conversation_read_answered_429_runs_again_and_the_burst_is_still_decided() {
  let slack = Slack::with_asks(vec![mention(1860)]);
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
  let harness = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![mention(1860)])).await;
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
  let key: Key = (PUBLIC_CHANNEL.to_string(), ts_ago(3700).parse().expect("the ts parses"));
  let row = harness.log();
  let record = record_of(&row, &key).expect("the operator gets a row for the burst");
  assert!(matches!(&record.outcome, Outcome::Skipped { reason } if reason == "undecided"));
  let before = harness.events();
  harness.run().await;
  assert_eq!(harness.events(), before, "the row is written once");
}

#[tokio::test]
async fn a_burst_that_cannot_be_read_within_the_hour_is_tried_again_by_the_next_run() {
  let slack = Slack::with_asks(vec![mention(1860)]);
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
    (DM_CHANNEL, "dm", dm_question(1860)),
    (
      PRIVATE_CHANNEL,
      "private_channel",
      ask(&place(Place::Private, PRIVATE_CHANNEL, None), PRIVATE_CHANNEL, 1860, "release notes?"),
    ),
  ] {
    let held = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![question.clone()])).await;
    held.run().await;
    assert!(held.posted().is_empty(), "{channel} is a draft under the default config");
    assert!(!held.record_sent(channel, &ts_ago(1860)));
    let sent = Harness::start(Some(&[listed]), true, Slack::with_asks(vec![question])).await;
    sent.run().await;
    assert_eq!(sent.posted().len(), 1, "{channel} is sent once its place is listed");
  }
}

#[tokio::test]
async fn an_operator_answer_between_the_decision_and_the_send_sends_nothing() {
  let harness = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![mention(1860)])).await;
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

  let threaded = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![mention(1860)])).await;
  threaded.inject_before_send(|world| {
    world.messages.push(thread_reply(
      PUBLIC_CHANNEL,
      &ts_ago(80),
      &ts_ago(1860),
      OPERATOR,
      "On it.",
    ));
  });
  threaded.run().await;
  assert_eq!(threaded.count(DRAFT_REGISTERED), 1, "the decision reached the send check");
  assert!(threaded.posted().is_empty(), "the operator answered in the burst's thread");
}

#[tokio::test]
async fn an_edited_or_deleted_question_before_the_send_sends_nothing_and_costs_at_most_one_read() {
  let edited = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![mention(1860)])).await;
  edited.inject_before_send(|world| {
    let question =
      world.messages.iter_mut().find(|m| m["ts"] == ts_ago(1860)).expect("the question is there");
    question["text"] = json!("an edited question");
  });
  edited.run().await;
  assert_eq!(edited.count(DRAFT_REGISTERED), 1, "the decision reached the send check");
  assert!(edited.posted().is_empty(), "the question changed before the send");
  assert_eq!(edited.count(AUTO_REPLY_HELD), 1, "the held draft is marked");
  let before = conversation_reads(&edited);
  edited.run().await;
  assert!(
    conversation_reads(&edited) - before <= 1,
    "a held draft is not read again; only the seen pass's emoji check reads the open row"
  );
  assert!(edited.posted().is_empty(), "a later run sends nothing");

  let deleted = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![mention(1860)])).await;
  deleted.inject_before_send(|world| world.messages.retain(|m| m["ts"] != ts_ago(1860)));
  deleted.run().await;
  assert_eq!(deleted.count(DRAFT_REGISTERED), 1, "the decision reached the send check");
  assert!(deleted.posted().is_empty(), "the question is gone before the send");
  assert_eq!(deleted.count(AUTO_REPLY_HELD), 1, "the held draft is marked");
}

#[tokio::test]
async fn a_fourth_automatic_reply_in_one_conversation_on_one_day_stays_a_draft() {
  let harness = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![mention(1860)])).await;
  {
    let mut world = harness.slack.world.lock().expect("the world is not poisoned");
    for ago in [2100, 2000, 1900] {
      let text = marked(&format!("earlier reply {ago}"));
      world.messages.push(operator_post(PUBLIC_CHANNEL, ago, &text));
    }
  }
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the decision reached the send check");
  assert!(harness.posted().is_empty(), "three automatic replies already went out today");
  assert!(!harness.record_sent(PUBLIC_CHANNEL, &ts_ago(1860)));
}

#[tokio::test]
async fn automatic_replies_in_a_thread_begun_on_an_earlier_day_count_toward_the_daily_cap() {
  let root = ts_ago(30 * 3600);
  let question_ts = ts_ago(1860);
  let conversation = place(Place::Open, PUBLIC_CHANNEL, Some("test-room"));
  let text = format!("<@{OPERATOR}> what are the release notes?");
  let question = thread_reply(PUBLIC_CHANNEL, &question_ts, &root, COLLEAGUE, &text);
  let hit = search_reply(&conversation, &question_ts, &root, COLLEAGUE, &text);
  let harness = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![(question, hit)])).await;
  {
    let mut world = harness.slack.world.lock().expect("the world is not poisoned");
    world.messages.push(message(PUBLIC_CHANNEL, &root, COLLEAGUE, "a thread begun earlier"));
    for ago in [2100, 2000, 1900] {
      let reply = marked(&format!("earlier thread reply {ago}"));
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
  let harness = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![mention(2101)])).await;
  {
    let mut world = harness.slack.world.lock().expect("the world is not poisoned");
    for ago in [2400, 2300, 2200] {
      let text = marked(&format!("earlier reply {ago}"));
      world.messages.push(operator_post(PUBLIC_CHANNEL, ago, &text));
    }
  }
  harness.run().await;
  assert!(harness.posted().is_empty(), "the cap holds the interim sentence as well as the answer");
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the answer stays a draft");
}

#[tokio::test]
async fn an_interim_sentence_does_not_count_toward_the_daily_cap() {
  let harness = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![mention(1860)])).await;
  {
    let mut world = harness.slack.world.lock().expect("the world is not poisoned");
    for ago in [2100, 2000] {
      let text = marked(&format!("earlier reply {ago}"));
      world.messages.push(operator_post(PUBLIC_CHANNEL, ago, &text));
    }
    let interim = fixed_text::marked(fixed_text::checking(Language::English), OPERATOR_NAME);
    world.messages.push(operator_post(PUBLIC_CHANNEL, 1900, &interim));
  }
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the decision reached the send check");
  assert_eq!(harness.posted().len(), 1, "two replies and an interim leave room under the cap");
}

#[tokio::test]
async fn a_stop_between_the_post_and_the_log_write_leads_to_one_post_after_the_restart() {
  let harness = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![mention(1860)])).await;
  harness.slack.fail_next_post_response.store(true, Ordering::SeqCst);
  harness.run().await;
  assert_eq!(harness.posted().len(), 1, "Slack took the post");
  assert!(!harness.record_sent(PUBLIC_CHANNEL, &ts_ago(1860)), "the log holds no sent mark yet");

  harness.run().await;
  assert_eq!(harness.posted().len(), 1, "the restart finds the post and sends nothing");
  assert!(harness.record_sent(PUBLIC_CHANNEL, &ts_ago(1860)), "the draft is shown as answered");
  assert_eq!(harness.count(DRAFT_FAILED), 1);
}

#[tokio::test]
async fn a_lost_post_answer_is_found_when_slack_returns_links_and_entities_rewritten() {
  let reply = "Notes: https://e.com/a, https://e.com/s?x=1&y=2 & <b> (https://e.com/b).";
  let returned =
    "Notes: <https://e.com/a>, <https://e.com/s?x=1&amp;y=2> &amp; &lt;b&gt; (<https://e.com/b>).";
  let slack = Slack::with_asks(vec![mention(1860)]);
  *slack.stored_as.lock().expect("the slot is not poisoned") = Some(marked(returned));
  slack.fail_next_post_response.store(true, Ordering::SeqCst);
  let harness = Harness::start_with(Script::replying(reply), DEFAULT_PLACES, true, slack).await;
  harness.run().await;
  assert_eq!(harness.posted().len(), 1, "Slack took the post");
  assert!(!harness.record_sent(PUBLIC_CHANNEL, &ts_ago(1860)), "the log holds no sent mark yet");

  harness.run().await;
  assert_eq!(harness.posted().len(), 1, "the restart finds the post and sends nothing");
  assert!(harness.record_sent(PUBLIC_CHANNEL, &ts_ago(1860)), "the draft is shown as answered");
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
async fn a_decision_over_35_minutes_posts_the_interim_sentence_once_and_then_the_answer() {
  // A burst 2101 seconds old has no wait left before the interim sentence. The decision's material search waits for
  // that sentence, so the decision is still pending when the interim time comes, and the run never races the timer.
  let harness = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![mention(2101)])).await;
  harness.slack.hold_material_search.store(true, Ordering::SeqCst);
  let news = harness.run().await;
  let key = format!("{PUBLIC_CHANNEL} {}", ts_ago(2101));
  assert_eq!(news, format!("{key}: interim sent\n{key}: sent"));
  let posted = harness.posted();
  assert_eq!(posted.len(), 2, "the interim sentence, then the answer");
  assert!(is_interim(&posted[0]));
  assert!(fixed_text::is_ai_reply(posted[1]["text"].as_str().expect("the post has text")));
  assert!(!is_interim(&posted[1]));
}

#[tokio::test]
async fn another_bursts_earlier_interim_in_the_channel_does_not_stop_this_one() {
  let slack = Slack::with_asks(vec![mention(2101)]);
  // Posted when the burst under test was 2001 seconds old, so it was for another asker.
  let other = fixed_text::marked(fixed_text::checking(Language::English), OPERATOR_NAME);
  slack.world.lock().expect("the world is not poisoned").messages.push(operator_post(
    PUBLIC_CHANNEL,
    100,
    &other,
  ));
  slack.hold_material_search.store(true, Ordering::SeqCst);
  let harness = Harness::start(DEFAULT_PLACES, true, slack).await;
  harness.run().await;
  let posted = harness.posted();
  assert_eq!(posted.len(), 2, "the interim sentence, then the answer");
  assert!(is_interim(&posted[0]));
}

#[tokio::test]
async fn two_askers_in_one_channel_each_get_the_interim_in_one_run() {
  let second = "U_SECOND";
  let public = place(Place::Open, PUBLIC_CHANNEL, Some("test-room"));
  let text = format!("<@{OPERATOR}> where is the rollout plan?");
  let ts = ts_ago(2102);
  let ask_of_second =
    (message(PUBLIC_CHANNEL, &ts, second, &text), search_match(&public, &ts, second, &text));
  let mut slack = Slack::with_asks(vec![mention(2101), ask_of_second]);
  let users = &mut slack.world.get_mut().expect("the world is not poisoned").users;
  let colleague = users[COLLEAGUE].clone();
  users.insert(second.to_string(), colleague);
  let harness = Harness::start(DEFAULT_PLACES, true, slack).await;
  post_interim_in_one_run(&harness, &[2102, 2101]).await;
  assert_eq!(harness.posted().iter().filter(|post| is_interim(post)).count(), 2);
}

#[tokio::test]
async fn a_run_without_news_leaves_the_session_log_byte_for_byte_the_same() {
  let harness = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![mention(1860)])).await;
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
    Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![dm_question(1860)])).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the question has an open row");
  assert_eq!(harness.count(AUTO_REPLY_SEEN), 0);

  let automatic = marked("a reply by the program");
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
  let harness = Harness::start(DEFAULT_PLACES, false, Slack::with_asks(vec![mention(1860)])).await;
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
fn record_of<'a>(log: &'a Log, key: &Key) -> Option<&'a Record> {
  log.records().filter(|record| record.channel == key.0 && record.ts == key.1).last()
}

fn conversation_reads(harness: &Harness) -> usize {
  harness.requests().iter().filter(|method| method.starts_with("conversations.")).count()
}

/// A DM question sent `ago` seconds before the run, with the text it carries.
fn dm_text(ago: i64, text: &str) -> (Value, Value) {
  ask(&place(PLAIN_DM, DM_CHANNEL, None), DM_CHANNEL, ago, text)
}

/// `user`'s post `ago` seconds before the run in `channel`, as a conversation read returns a bot's post, with its
/// search hit in the live form: the hit names `user` and carries no bot fields.
fn bot_post(
  user: &str,
  bot_id: &str,
  channel: &str,
  conversation: &Value,
  ago: i64,
  text: &str,
) -> (Value, Value) {
  let ts = ts_ago(ago);
  let mut post = message(channel, &ts, user, text);
  post["bot_id"] = json!(bot_id);
  post["app_id"] = json!("A0TESTAPP");
  post["bot_profile"] = json!({"name": "test-bot"});
  (post, search_match(conversation, &ts, user, text))
}

/// A colleague's reply in the thread of `root` in `channel`, sent `ago` seconds before the run, with its search hit:
/// the trigger of a thread burst.
fn thread_ask(
  channel: &str,
  conversation: &Value,
  ago: i64,
  root: &str,
  text: &str,
) -> (Value, Value) {
  (
    thread_reply(channel, &ts_ago(ago), root, COLLEAGUE, text),
    search_reply(conversation, &ts_ago(ago), root, COLLEAGUE, text),
  )
}

#[tokio::test]
async fn a_run_with_nothing_new_costs_at_most_one_read_for_decided_dm_messages() {
  let questions = vec![dm_text(1860, "first question"), dm_text(1840, "second question")];
  let harness = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(questions)).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the first run decides the burst");
  let before = conversation_reads(&harness);
  harness.run().await;
  assert!(
    conversation_reads(&harness) - before <= 1,
    "a covered trigger is not read again; only the seen pass's emoji check reads the open row"
  );
}

#[tokio::test]
async fn a_run_with_nothing_new_costs_at_most_one_read_for_a_private_mention_with_an_unsent_draft()
{
  let conversation = place(Place::Private, PRIVATE_CHANNEL, Some("test-private"));
  let question = format!("<@{OPERATOR}> what are the release notes?");
  let slack = Slack::with_asks(vec![ask(&conversation, PRIVATE_CHANNEL, 1860, &question)]);
  let harness = Harness::start(DEFAULT_PLACES, true, slack).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the first run drafts the reply");
  assert_eq!(harness.count(DRAFT_SENT), 0, "a private channel is not sent by itself by default");
  let before = conversation_reads(&harness);
  harness.run().await;
  assert!(
    conversation_reads(&harness) - before <= 1,
    "an unsent draft outside automatic places is not read again; only the seen pass's emoji check reads it"
  );
}

#[tokio::test]
async fn a_run_with_nothing_new_reads_no_conversation_for_a_thread_reply_trigger() {
  let conversation = place(Place::Open, PUBLIC_CHANNEL, Some("test-room"));
  let root = ts_ago(2100);
  let question = format!("<@{OPERATOR}> what are the release notes?");
  let mut slack = Slack::with_asks(Vec::new());
  slack.world.get_mut().expect("the world is not poisoned").messages.push(message(
    PUBLIC_CHANNEL,
    &root,
    OTHER_PERSON,
    "a thread about the release",
  ));
  slack.add_ask((
    thread_reply(PUBLIC_CHANNEL, &ts_ago(1860), &root, COLLEAGUE, &question),
    search_reply(&conversation, &ts_ago(1860), &root, COLLEAGUE, &question),
  ));
  let harness = Harness::start(DEFAULT_PLACES, true, slack).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the first run decides the thread's burst");
  let before = conversation_reads(&harness);
  harness.run().await;
  assert_eq!(conversation_reads(&harness) - before, 0, "a covered thread reply is not read again");
}

#[tokio::test]
async fn a_top_level_operator_post_is_no_answer_to_a_thread_row() {
  let conversation = place(Place::Open, PUBLIC_CHANNEL, Some("test-room"));
  let root = ts_ago(2100);
  let question = format!("<@{OPERATOR}> what are the release notes?");
  let mut slack = Slack::with_asks(Vec::new());
  slack.world.get_mut().expect("the world is not poisoned").messages.push(message(
    PUBLIC_CHANNEL,
    &root,
    OTHER_PERSON,
    "a thread about the release",
  ));
  slack.add_ask((
    thread_reply(PUBLIC_CHANNEL, &ts_ago(1860), &root, COLLEAGUE, &question),
    search_reply(&conversation, &ts_ago(1860), &root, COLLEAGUE, &question),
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
  assert!(
    conversation_reads(&harness) - before <= 1,
    "a top-level post is no answer to a thread row; only the seen pass's emoji check reads the row's thread"
  );
  assert_eq!(harness.count(AUTO_REPLY_SEEN), 0, "the thread row is not marked seen");
}

#[tokio::test]
async fn a_top_level_post_of_the_operator_answers_a_dm_thread_burst() {
  let conversation = place(PLAIN_DM, DM_CHANNEL, None);
  let root = ts_ago(2100);
  let question = "what does the chart show?";
  let mut slack = Slack::with_asks(Vec::new());
  slack.world.get_mut().expect("the world is not poisoned").messages.push(operator_post(
    DM_CHANNEL,
    2100,
    "the quarterly numbers",
  ));
  slack.add_ask(thread_ask(DM_CHANNEL, &conversation, 1860, &root, question));
  // The operator answers at the top level of the direct message, 21 seconds after the thread message.
  slack.world.get_mut().expect("the world is not poisoned").messages.push(operator_post(
    DM_CHANNEL,
    1839,
    "the revenue line is the one that matters",
  ));
  let harness = Harness::start(DEFAULT_PLACES, true, slack).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 0, "no draft for an answered burst");
  assert_eq!(harness.count(AUTO_REPLY_SKIPPED), 1, "the burst gets one row");
  assert_eq!(harness.count(AUTO_REPLY_SEEN), 1, "the row is marked seen");
  assert!(harness.posted().is_empty(), "the operator answered, so nothing is posted");
  let key: Key = (DM_CHANNEL.to_string(), root.parse().expect("the ts parses"));
  let log = harness.log();
  let record = record_of(&log, &key).expect("the row is written");
  assert!(matches!(&record.outcome, Outcome::Skipped { reason } if reason == "no_reply"));
}

#[tokio::test]
async fn a_top_level_post_of_the_operator_answers_a_group_dm_thread_burst() {
  let group = "G0TESTMPIM";
  let conversation = place(Place::Mpim, group, None);
  let root = ts_ago(2100);
  let question = format!("<@{OPERATOR}> what does the chart show?");
  let mut slack = Slack::with_asks(Vec::new());
  {
    let world = slack.world.get_mut().expect("the world is not poisoned");
    world.channels.insert(group.to_string(), place(Place::Mpim, group, None));
    world.messages.push(operator_post(group, 2100, "the quarterly numbers"));
  }
  slack.add_ask(thread_ask(group, &conversation, 1860, &root, &question));
  slack.world.get_mut().expect("the world is not poisoned").messages.push(operator_post(
    group,
    1839,
    "the revenue line is the one that matters",
  ));
  let harness = Harness::start(DEFAULT_PLACES, true, slack).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 0, "no draft for an answered burst");
  assert_eq!(harness.count(AUTO_REPLY_SKIPPED), 1, "the burst gets one row");
  assert_eq!(harness.count(AUTO_REPLY_SEEN), 1, "the row is marked seen");
  assert!(harness.posted().is_empty(), "the operator answered, so nothing is posted");
  let key: Key = (group.to_string(), root.parse().expect("the ts parses"));
  let log = harness.log();
  let record = record_of(&log, &key).expect("the row is written");
  assert!(matches!(&record.outcome, Outcome::Skipped { reason } if reason == "no_reply"));
}

#[tokio::test]
async fn a_top_level_post_is_no_answer_to_a_private_channel_thread_burst() {
  let conversation = place(Place::Private, PRIVATE_CHANNEL, Some("test-private"));
  let root = ts_ago(2100);
  let question = format!("<@{OPERATOR}> what does the chart show?");
  let mut slack = Slack::with_asks(Vec::new());
  slack.world.get_mut().expect("the world is not poisoned").messages.push(message(
    PRIVATE_CHANNEL,
    &root,
    OTHER_PERSON,
    "a thread about the chart",
  ));
  slack.add_ask(thread_ask(PRIVATE_CHANNEL, &conversation, 1860, &root, &question));
  slack.world.get_mut().expect("the world is not poisoned").messages.push(operator_post(
    PRIVATE_CHANNEL,
    1839,
    "the revenue line is the one that matters",
  ));
  let harness = Harness::start(DEFAULT_PLACES, true, slack).await;
  harness.run().await;
  assert_eq!(
    harness.count(DRAFT_REGISTERED),
    1,
    "a channel's thread burst is answered in its thread only, so the draft is written"
  );
  assert_eq!(harness.count(DRAFT_SENT), 0, "a private channel is not sent by itself by default");
  assert_eq!(
    harness.count(AUTO_REPLY_SEEN),
    0,
    "the top-level post is no answer to the thread row"
  );
  assert!(harness.posted().is_empty());
}

#[tokio::test]
async fn a_dm_thread_burst_reads_the_top_level_into_the_conversation_it_is_judged_in() {
  let conversation = place(PLAIN_DM, DM_CHANNEL, None);
  let root = ts_ago(4000);
  let question = "what does the red line show?";
  let mut slack = Slack::with_asks(Vec::new());
  {
    let world = slack.world.get_mut().expect("the world is not poisoned");
    world.messages.push(message(DM_CHANNEL, &ts_ago(5000), COLLEAGUE, "morning all"));
    world.messages.push(operator_post(DM_CHANNEL, 4000, "here is the chart"));
    world.messages.push(operator_post(DM_CHANNEL, 3000, "I will annotate it"));
  }
  slack.add_ask(thread_ask(DM_CHANNEL, &conversation, 1860, &root, question));
  let harness = Harness::start(DEFAULT_PLACES, true, slack).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "no later post of the operator's: one draft");
  let classify = harness
    .record
    .calls()
    .into_iter()
    .find(|call| call.prompt.contains("CONVERSATION (JSON data):"))
    .expect("the classifier read the conversation");
  let conversation = json_block(&classify.prompt, "CONVERSATION");
  let texts: Vec<&str> = conversation
    .as_array()
    .expect("the conversation is a list")
    .iter()
    .map(|item| item["text"].as_str().expect("each item has text"))
    .collect();
  let expected = [
    "U_TEST_COLLEAGUE: morning all",
    "operator: here is the chart",
    "operator: I will annotate it",
    "U_TEST_COLLEAGUE: what does the red line show?",
  ];
  assert_eq!(
    texts, expected,
    "the thread and the top level of the same window, in time order, each once"
  );
  let write = harness
    .record
    .calls()
    .into_iter()
    .find(|call| call.system.starts_with(SLACK_AUTO_REPLY_WRITE))
    .expect("the writer read the material");
  let material = json_block(&write.prompt, "MATERIAL");
  let material_texts: Vec<&str> = material
    .as_array()
    .expect("the material is a list")
    .iter()
    .map(|item| item["text"].as_str().expect("each item has text"))
    .collect();
  for text in expected {
    assert_eq!(
      material_texts.iter().filter(|held| **held == text).count(),
      1,
      "the writer's material holds {text} once"
    );
  }
}

#[tokio::test]
async fn a_top_level_post_of_the_operator_holds_an_unsent_dm_thread_draft_for_good() {
  let conversation = place(PLAIN_DM, DM_CHANNEL, None);
  let root = ts_ago(2100);
  let question = "what does the chart show?";
  let mut slack = Slack::with_asks(Vec::new());
  slack.world.get_mut().expect("the world is not poisoned").messages.push(operator_post(
    DM_CHANNEL,
    2100,
    "the quarterly numbers",
  ));
  slack.add_ask(thread_ask(DM_CHANNEL, &conversation, 1860, &root, question));
  slack.fail_reads_after_register.store(true, Ordering::SeqCst);
  let harness = Harness::start(Some(&["dm"]), true, slack).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the first run registers the draft");
  assert_eq!(harness.count(DRAFT_SENT), 0, "the send check fails, so the draft stays unsent");
  harness.slack.world.lock().expect("the world is not poisoned").messages.push(operator_post(
    DM_CHANNEL,
    100,
    "I will take this one.",
  ));
  harness.slack.fail_conversation_reads.store(false, Ordering::SeqCst);
  harness.run().await;
  assert_eq!(harness.count(DRAFT_SENT), 0, "the operator's top-level post holds the draft");
  assert_eq!(harness.count(AUTO_REPLY_HELD), 1, "the hold is final");
  assert_eq!(harness.count(AUTO_REPLY_SEEN), 1, "the row is marked seen");
  assert!(harness.posted().is_empty());
  let before = conversation_reads(&harness);
  harness.run().await;
  assert_eq!(conversation_reads(&harness) - before, 0, "a held draft is not tried again");
}

#[tokio::test]
async fn an_ai_reply_of_the_operator_at_the_top_level_is_no_answer_to_a_dm_thread_burst() {
  let conversation = place(PLAIN_DM, DM_CHANNEL, None);
  let root = ts_ago(2100);
  let question = "what does the chart show?";
  let mut slack = Slack::with_asks(Vec::new());
  slack.world.get_mut().expect("the world is not poisoned").messages.push(operator_post(
    DM_CHANNEL,
    2100,
    "the quarterly numbers",
  ));
  slack.add_ask(thread_ask(DM_CHANNEL, &conversation, 1860, &root, question));
  let automatic = marked("I will take this one.");
  slack.world.get_mut().expect("the world is not poisoned").messages.push(message(
    DM_CHANNEL,
    &ts_ago(1839),
    OPERATOR,
    &automatic,
  ));
  let harness = Harness::start(DEFAULT_PLACES, true, slack).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "an AI reply is no answer: the draft is written");
  assert_eq!(harness.count(AUTO_REPLY_SEEN), 0, "the AI reply marks no row");
  assert!(harness.posted().is_empty());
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
async fn five_open_rows_with_no_operator_answer_cost_at_most_one_read_on_the_next_run() {
  let questions: Vec<(Value, Value)> =
    (0..5).map(|n| dm_text(1900 + 2000 * n, &format!("question {n}"))).collect();
  let none: &[&str] = &[];
  let harness = Harness::start(Some(none), true, Slack::with_asks(questions)).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 5, "each burst is decided and left unsent");
  let before = conversation_reads(&harness);
  harness.run().await;
  assert!(
    conversation_reads(&harness) - before <= 1,
    "five open rows still cost at most one conversation read"
  );
}

#[tokio::test]
async fn an_operator_emoji_on_a_covered_message_closes_an_open_sensitive_row_at_top_level() {
  let slack = Slack::with_asks(vec![dm_text(1860, "what are the release notes?")]);
  let harness = Harness::start_with(Script::sensitive(), DEFAULT_PLACES, true, slack).await;
  harness.run().await;
  let key: Key = (DM_CHANNEL.to_string(), ts_ago(1860).parse().expect("the ts parses"));
  let log = harness.log();
  let record = record_of(&log, &key).expect("the burst gets a row");
  assert!(matches!(&record.outcome, Outcome::Skipped { reason } if reason == "sensitive"));
  assert_eq!(harness.count(AUTO_REPLY_SEEN), 0);

  react(
    &mut harness.slack.world.lock().expect("the world is not poisoned"),
    &ts_ago(1860),
    OPERATOR,
  );
  harness.run().await;
  assert_eq!(harness.count(AUTO_REPLY_SEEN), 1, "the operator's emoji marks the row");
  harness.run().await;
  assert_eq!(harness.count(AUTO_REPLY_SEEN), 1, "the mark is written once");
}

#[tokio::test]
async fn an_operator_emoji_on_a_covered_reply_closes_an_open_row_in_a_thread() {
  let conversation = place(Place::Open, PUBLIC_CHANNEL, Some("test-room"));
  let root = ts_ago(2100);
  let question = format!("<@{OPERATOR}> what are the release notes?");
  let mut slack = Slack::with_asks(Vec::new());
  slack.world.get_mut().expect("the world is not poisoned").messages.push(message(
    PUBLIC_CHANNEL,
    &root,
    OTHER_PERSON,
    "a thread about the release",
  ));
  slack.add_ask((
    thread_reply(PUBLIC_CHANNEL, &ts_ago(1860), &root, COLLEAGUE, &question),
    search_reply(&conversation, &ts_ago(1860), &root, COLLEAGUE, &question),
  ));
  let none: &[&str] = &[];
  let harness = Harness::start(Some(none), true, slack).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the thread's burst is decided and left unsent");
  assert_eq!(harness.count(AUTO_REPLY_SEEN), 0);

  react(
    &mut harness.slack.world.lock().expect("the world is not poisoned"),
    &ts_ago(1860),
    OPERATOR,
  );
  harness.run().await;
  assert_eq!(
    harness.count(AUTO_REPLY_SEEN),
    1,
    "the operator's emoji on the covered reply marks the row"
  );
  harness.run().await;
  assert_eq!(harness.count(AUTO_REPLY_SEEN), 1, "the mark is written once");
}

#[tokio::test]
async fn an_emoji_of_another_person_or_on_an_uncovered_message_leaves_the_row_open() {
  let slack =
    Slack::with_asks(vec![dm_text(1900, "first question"), dm_text(1860, "second question")]);
  let none: &[&str] = &[];
  let harness = Harness::start(Some(none), true, slack).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the burst is decided and left unsent");
  {
    let mut world = harness.slack.world.lock().expect("the world is not poisoned");
    world.messages.push(message(
      DM_CHANNEL,
      &ts_ago(1880),
      OTHER_PERSON,
      "a note the row does not cover",
    ));
    react(&mut world, &ts_ago(1900), OTHER_PERSON);
    react(&mut world, &ts_ago(1880), OPERATOR);
  }
  harness.run().await;
  assert_eq!(harness.count(AUTO_REPLY_SEEN), 0, "neither emoji closes the row");
  react(
    &mut harness.slack.world.lock().expect("the world is not poisoned"),
    &ts_ago(1860),
    OPERATOR,
  );
  harness.run().await;
  assert_eq!(
    harness.count(AUTO_REPLY_SEEN),
    1,
    "the operator's emoji on a covered message closes the row"
  );
}

#[tokio::test]
async fn an_emoji_on_a_reply_in_a_top_level_burst_closes_the_row() {
  let slack = Slack::with_asks(vec![dm_text(1900, "release notes?")]);
  slack.world.lock().expect("the lock is not poisoned").messages.push(thread_reply(
    DM_CHANNEL,
    &ts_ago(1860),
    &ts_ago(1900),
    COLLEAGUE,
    "for today",
  ));
  let harness = Harness::start_with(Script::sensitive(), DEFAULT_PLACES, true, slack).await;
  harness.run().await;
  assert_eq!(harness.count(AUTO_REPLY_SEEN), 0);
  react(
    &mut harness.slack.world.lock().expect("the lock is not poisoned"),
    &ts_ago(1860),
    OPERATOR,
  );
  for _ in 0..2 {
    let before = conversation_reads(&harness);
    harness.run().await;
    assert!(conversation_reads(&harness) - before <= 1);
  }
  assert_eq!(harness.count(AUTO_REPLY_SEEN), 1);
}

#[tokio::test]
async fn open_rows_are_checked_for_an_operator_emoji_one_read_a_run_in_rotation() {
  let conversation = place(Place::Open, PUBLIC_CHANNEL, Some("test-room"));
  let mut slack = Slack::with_asks(Vec::new());
  for n in 0..4 {
    let root = ts_ago(2100 + 2000 * n);
    let ago = 1860 + 2000 * n;
    let question = format!("<@{OPERATOR}> question {n}");
    slack.world.get_mut().expect("the world is not poisoned").messages.push(message(
      PUBLIC_CHANNEL,
      &root,
      OTHER_PERSON,
      &format!("thread {n}"),
    ));
    slack.add_ask((
      thread_reply(PUBLIC_CHANNEL, &ts_ago(ago), &root, COLLEAGUE, &question),
      search_reply(&conversation, &ts_ago(ago), &root, COLLEAGUE, &question),
    ));
  }
  let none: &[&str] = &[];
  let harness = Harness::start(Some(none), true, slack).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 4, "each thread's burst is decided and left unsent");
  assert_eq!(harness.count(AUTO_REPLY_SEEN), 0);
  // Keep all rows open. A clock-based index would revisit only two of the four threads.
  let start = harness.slack.threads_read.lock().expect("the lock is not poisoned").len();
  for offset in [120, 240, 360, 480] {
    let before = conversation_reads(&harness);
    run_at(&harness.features, &harness.tasks, SlackTs::from_secs(NOW + offset))
      .await
      .expect("the run completes");
    assert_eq!(conversation_reads(&harness) - before, 1);
  }
  {
    let reads = harness.slack.threads_read.lock().expect("the lock is not poisoned");
    assert_eq!(reads[start..].iter().collect::<BTreeSet<_>>().len(), 4);
  }
  {
    let mut world = harness.slack.world.lock().expect("the world is not poisoned");
    for n in 0..4 {
      react(&mut world, &ts_ago(1860 + 2000 * n), OPERATOR);
    }
  }

  for n in 1..=4 {
    let before = conversation_reads(&harness);
    run_at(&harness.features, &harness.tasks, SlackTs::from_secs(NOW + 480 + n * 120))
      .await
      .expect("the run completes");
    assert_eq!(conversation_reads(&harness) - before, 1);
    assert_eq!(harness.count(AUTO_REPLY_SEEN), n as usize);
  }
  let before = harness.slack.threads_read.lock().expect("the list is not poisoned").len();
  run_at(&harness.features, &harness.tasks, SlackTs::from_secs(NOW + 1020))
    .await
    .expect("the run completes");
  assert_eq!(
    harness.slack.threads_read.lock().expect("the list is not poisoned")[before..].len(),
    0,
    "no row is open, so the run reads no conversation for the check"
  );
  assert_eq!(harness.count(AUTO_REPLY_SEEN), 4);
}

#[tokio::test]
async fn a_429_on_the_emoji_read_leaves_the_row_open_and_the_run_reports_its_other_news() {
  let none: &[&str] = &[];
  let slack = Slack::with_asks(vec![
    dm_text(3900, "the older question"),
    dm_text(1900, "the newer question"),
  ]);
  let harness = Harness::start(Some(none), true, slack).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 2, "both bursts are decided and left unsent");
  harness.slack.world.lock().expect("the world is not poisoned").messages.push(operator_post(
    DM_CHANNEL,
    3700,
    "I will take this one.",
  ));
  *harness.slack.rate_limit_next_conversation_read.lock().expect("the slot is not poisoned") =
    Some(600);
  let news = harness.run().await;
  assert!(news.contains(": seen"), "the written answer's mark is still reported: {news:?}");
  assert_eq!(harness.count(AUTO_REPLY_SEEN), 1, "only the written answer marks a row");
  let newer: Key = (DM_CHANNEL.to_string(), ts_ago(1900).parse().expect("the ts parses"));
  assert!(!harness.log().is_seen(&newer), "the refused read leaves the row open");
}

#[tokio::test]
async fn an_operator_answer_before_the_decision_writes_one_seen_row_and_no_later_read() {
  let slack = Slack::with_asks(vec![dm_text(1860, "what are the release notes?")]);
  slack.world.lock().expect("the world is not poisoned").messages.push(operator_post(
    DM_CHANNEL,
    1800,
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
  let (mut bot_message, mut bot_hit) = dm_text(1860, "a notice from a bot");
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
async fn the_bots_own_post_in_the_live_search_form_is_never_read() {
  let slack = Slack::with_asks(vec![bot_post(
    BOT_USER,
    BOT_ID,
    DM_CHANNEL,
    &place(PLAIN_DM, DM_CHANNEL, None),
    3720,
    "a notice from the bot",
  )]);
  // The bot's user object resolves a name, so a row attempt on the base commit writes one.
  slack.world.lock().expect("the world is not poisoned").users.insert(
    BOT_USER.to_string(),
    json!({"team_id": "T_TEST_HOME", "is_bot": true, "profile": {"display_name": "CharlieBot"}}),
  );
  slack.fail_conversation_reads.store(true, Ordering::SeqCst);
  let harness = Harness::start(DEFAULT_PLACES, true, slack).await;
  harness.run().await;
  harness.run().await;
  assert_eq!(conversation_reads(&harness), 0, "the bot's own post costs no conversation read");
  assert_eq!(harness.count(DRAFT_REGISTERED), 0);
  assert_eq!(harness.count(AUTO_REPLY_SKIPPED), 0, "the bot's own post gets no row");
}

#[tokio::test]
async fn another_apps_bot_post_with_an_unread_burst_gets_no_row() {
  let slack = Slack::with_asks(vec![bot_post(
    OTHER_BOT,
    "B0OTHERBOT",
    DM_CHANNEL,
    &place(PLAIN_DM, DM_CHANNEL, None),
    3720,
    "a notice from another app",
  )]);
  // The other app's user object tells a bot user, and resolves a name for the row a base commit writes.
  slack.world.lock().expect("the world is not poisoned").users.insert(
    OTHER_BOT.to_string(),
    json!({"team_id": "T_TEST_HOME", "is_restricted": false, "is_ultra_restricted": false, "is_bot": true, "profile": {"display_name": "Other App"}}),
  );
  slack.fail_conversation_reads.store(true, Ordering::SeqCst);
  let harness = Harness::start(DEFAULT_PLACES, true, slack).await;
  harness.run().await;
  assert!(conversation_reads(&harness) > 0, "the burst is read before the row is refused");
  assert_eq!(harness.count(DRAFT_REGISTERED), 0);
  assert_eq!(harness.count(AUTO_REPLY_SKIPPED), 0, "a bot user's unread burst gets no row");
}

#[tokio::test]
async fn a_persons_question_beside_the_bots_post_in_one_group_dm_still_gets_its_reply() {
  const MPIM: &str = "G0TESTMPIM";
  let conversation = place(Place::Mpim, MPIM, None);
  let bot_ask = bot_post(BOT_USER, BOT_ID, MPIM, &conversation, 1950, "a notice from the bot");
  let question = format!("<@{OPERATOR}> what are the release notes?");
  let slack = Slack::with_asks(vec![bot_ask, ask(&conversation, MPIM, 1900, &question)]);
  slack
    .world
    .lock()
    .expect("the world is not poisoned")
    .channels
    .insert(MPIM.to_string(), conversation);
  let harness = Harness::start(Some(&["group_dm"]), true, slack).await;
  harness.run().await;
  assert_eq!(harness.count(AUTO_REPLY_SKIPPED), 0, "the bot's post gets no row");
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the person's question is drafted");
  assert_eq!(harness.posted().len(), 1, "the reply is sent: a group DM is an automatic place here");
  assert_eq!(harness.posted()[0]["channel"], MPIM, "the reply goes to the group DM");
}

#[tokio::test]
async fn a_dm_posted_after_a_decided_burst_starts_a_new_decision() {
  let harness =
    Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![dm_text(1860, "first question")]))
      .await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1);
  harness.slack.add_ask(dm_text(1820, "a later question"));
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 2, "the later message is a trigger of its own");
}

#[tokio::test]
async fn two_bursts_with_identical_text_in_one_dm_are_each_decided() {
  let text = "what are the release notes?";
  let harness =
    Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![dm_text(1840, text)])).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1);
  harness.slack.add_ask(dm_text(4200, text));
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 2, "the earlier burst, still undecided, is decided");
}

#[tokio::test]
async fn an_unsent_draft_in_an_automatic_place_inside_the_window_is_sent_on_the_next_run() {
  let slack = Slack::with_asks(vec![dm_text(1860, "what are the release notes?")]);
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
  let slack = Slack::with_asks(vec![mention(1860)]);
  slack.fail_reads_after_register.store(true, Ordering::SeqCst);
  let harness = Harness::start(DEFAULT_PLACES, true, slack).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the first run registers the draft");
  assert_eq!(harness.count(DRAFT_SENT), 0, "the send check fails, so the draft stays unsent");
  {
    let mut world = harness.slack.world.lock().expect("the world is not poisoned");
    let root = ts_ago(4200);
    world.messages.push(message(
      PUBLIC_CHANNEL,
      &root,
      OTHER_PERSON,
      "an older thread about the release",
    ));
    world.messages.push(thread_reply(
      PUBLIC_CHANNEL,
      &ts_ago(1600),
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
  let root = ts_ago(2100);
  let question = format!("<@{OPERATOR}> what are the release notes?");
  let mut slack = Slack::with_asks(vec![mention(1860)]);
  slack.world.get_mut().expect("the world is not poisoned").messages.push(message(
    PUBLIC_CHANNEL,
    &root,
    OTHER_PERSON,
    "a thread about the release",
  ));
  slack.add_ask((
    thread_reply(PUBLIC_CHANNEL, &ts_ago(1880), &root, COLLEAGUE, &question),
    search_reply(&conversation, &ts_ago(1880), &root, COLLEAGUE, &question),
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
  let slack = Slack::with_asks(vec![mention(1860)]);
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
  let harness = Harness::start(Some(none), true, Slack::with_asks(vec![mention(1860)])).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the question is decided");
  {
    let mut world = harness.slack.world.lock().expect("the world is not poisoned");
    world.messages.push(operator_post(PUBLIC_CHANNEL, 1600, "I will look into it"));
    world.messages.push(message(PUBLIC_CHANNEL, &ts_ago(1590), COLLEAGUE, "one more detail"));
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
    Harness::start(Some(none), true, Slack::with_asks(vec![dm_text(1860, "first question")])).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the first question is decided");
  harness.slack.world.lock().expect("the world is not poisoned").messages.push(operator_post(
    DM_CHANNEL,
    1850,
    "I will look into it",
  ));
  harness.slack.add_ask(dm_text(1820, "a follow-up"));
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 2, "the follow-up gets its own decision");
  assert_eq!(
    harness.count(AUTO_REPLY_SEEN),
    1,
    "the operator's answer marks the first question's row"
  );
  let before = conversation_reads(&harness);
  harness.run().await;
  assert!(
    conversation_reads(&harness) - before <= 1,
    "a run with nothing new reads no conversation but the open row's emoji check"
  );
  assert_eq!(harness.count(AUTO_REPLY_SEEN), 1, "the mark is written once");
}

#[tokio::test]
async fn an_operator_reply_in_a_thread_burst_settles_the_row_without_a_read() {
  let conversation = place(Place::Open, PUBLIC_CHANNEL, Some("test-room"));
  let root = ts_ago(2100);
  let question = format!("<@{OPERATOR}> what are the release notes?");
  let mut slack = Slack::with_asks(Vec::new());
  slack.world.get_mut().expect("the world is not poisoned").messages.push(message(
    PUBLIC_CHANNEL,
    &root,
    OTHER_PERSON,
    "a thread about the release",
  ));
  slack.add_ask((
    thread_reply(PUBLIC_CHANNEL, &ts_ago(1860), &root, COLLEAGUE, &question),
    search_reply(&conversation, &ts_ago(1860), &root, COLLEAGUE, &question),
  ));
  let none: &[&str] = &[];
  let harness = Harness::start(Some(none), true, slack).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the question is decided");
  {
    let mut world = harness.slack.world.lock().expect("the world is not poisoned");
    world.messages.push(thread_reply(
      PUBLIC_CHANNEL,
      &ts_ago(1850),
      &root,
      OPERATOR,
      "I will look into it",
    ));
    world.messages.push(thread_reply(
      PUBLIC_CHANNEL,
      &ts_ago(1840),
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
  let harness = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![mention(1860)])).await;
  {
    let mut world = harness.slack.world.lock().expect("the world is not poisoned");
    for ago in [2100, 2000] {
      let text = marked(&format!("earlier reply {ago}"));
      world.messages.push(operator_post(PUBLIC_CHANNEL, ago, &text));
    }
    world.messages.push(message(PUBLIC_CHANNEL, &root, COLLEAGUE, "a thread begun yesterday"));
    let reply = marked("earlier thread reply");
    world.messages.push(thread_reply(PUBLIC_CHANNEL, &ts_ago(1900), &root, OPERATOR, &reply));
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
  let root = ts_ago(5000);
  let conversation = place(Place::Open, PUBLIC_CHANNEL, Some("test-room"));
  let question_ts = ts_ago(1860);
  let text = format!("<@{OPERATOR}> what are the release notes?");
  let slack = Slack::with_asks(vec![mention(2500)]);
  slack.add_ask((
    thread_reply(PUBLIC_CHANNEL, &question_ts, &root, COLLEAGUE, &text),
    search_reply(&conversation, &question_ts, &root, COLLEAGUE, &text),
  ));
  let harness = Harness::start(DEFAULT_PLACES, true, slack).await;
  {
    let mut world = harness.slack.world.lock().expect("the world is not poisoned");
    world.messages.push(message(PUBLIC_CHANNEL, &root, COLLEAGUE, "a thread begun earlier"));
    for ago in [2700, 2600] {
      let reply = marked(&format!("earlier reply {ago}"));
      world.messages.push(operator_post(PUBLIC_CHANNEL, ago, &reply));
    }
  }
  harness.run().await;
  let replies: Vec<Value> = harness.posted().into_iter().filter(|post| !is_interim(post)).collect();
  assert_eq!(
    replies.len(),
    1,
    "the first burst's reply is the third of the day, so the thread burst holds"
  );
  assert_eq!(harness.count(DRAFT_REGISTERED), 2, "both bursts are decided");
}

#[tokio::test]
async fn an_operator_reply_inside_a_thread_burst_costs_at_most_one_read_a_run_on_later_runs() {
  let conversation = place(Place::Open, PUBLIC_CHANNEL, Some("test-room"));
  let root = ts_ago(2100);
  let question = format!("<@{OPERATOR}> what are the release notes?");
  let mut slack = Slack::with_asks(Vec::new());
  {
    let world = slack.world.get_mut().expect("the world is not poisoned");
    world.messages.push(message(PUBLIC_CHANNEL, &root, OTHER_PERSON, "a thread about the release"));
    world.messages.push(thread_reply(
      PUBLIC_CHANNEL,
      &ts_ago(1850),
      &root,
      OPERATOR,
      "I will look into it",
    ));
    world.messages.push(thread_reply(
      PUBLIC_CHANNEL,
      &ts_ago(1840),
      &root,
      COLLEAGUE,
      "more detail",
    ));
  }
  slack.add_ask((
    thread_reply(PUBLIC_CHANNEL, &ts_ago(1860), &root, COLLEAGUE, &question),
    search_reply(&conversation, &ts_ago(1860), &root, COLLEAGUE, &question),
  ));
  let none: &[&str] = &[];
  let harness = Harness::start(Some(none), true, slack).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the burst is decided");
  let before = conversation_reads(&harness);
  harness.run().await;
  harness.run().await;
  assert!(
    conversation_reads(&harness) - before <= 2,
    "the operator's reply comes before the burst's last message, so each later run reads the row's thread at most once, for the emoji check"
  );
}

#[tokio::test]
async fn a_held_automatic_draft_the_operator_answered_costs_no_read_on_later_runs() {
  let harness = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![mention(1860)])).await;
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
async fn a_held_automatic_draft_over_the_daily_cap_costs_at_most_one_read_a_run() {
  let harness = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(vec![mention(1860)])).await;
  {
    let mut world = harness.slack.world.lock().expect("the world is not poisoned");
    for ago in [2100, 2000, 1900] {
      let text = marked(&format!("earlier reply {ago}"));
      world.messages.push(operator_post(PUBLIC_CHANNEL, ago, &text));
    }
  }
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the decision reached the send check");
  assert!(harness.posted().is_empty(), "three automatic replies already went out today");
  let before = conversation_reads(&harness);
  harness.run().await;
  harness.run().await;
  assert!(
    conversation_reads(&harness) - before <= 2,
    "the day's count only grows, so the held draft is not checked against the conversation again; each run reads it at most once, for the emoji check"
  );
}

#[tokio::test]
async fn an_operator_answer_to_a_top_level_burst_that_ends_in_its_own_thread_costs_no_read() {
  let mut slack = Slack::with_asks(vec![mention(2100)]);
  slack.world.get_mut().expect("the world is not poisoned").messages.push(thread_reply(
    PUBLIC_CHANNEL,
    &ts_ago(1900),
    &ts_ago(2100),
    COLLEAGUE,
    "more detail",
  ));
  let harness = Harness::start(DEFAULT_PLACES, true, slack).await;
  harness.inject_before_send(|world| {
    world.messages.push(operator_post(
      PUBLIC_CHANNEL,
      1800,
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
  let mut slack = Slack::with_asks(vec![mention(2100)]);
  {
    let world = slack.world.get_mut().expect("the world is not poisoned");
    world.messages.push(message(PUBLIC_CHANNEL, &ts_ago(2000), COLLEAGUE, "a second note"));
    world.messages.push(thread_reply(
      PUBLIC_CHANNEL,
      &ts_ago(1900),
      &ts_ago(2100),
      COLLEAGUE,
      "more detail",
    ));
  }
  let harness = Harness::start(Some(none), true, slack).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the burst is decided");
  harness.slack.world.lock().expect("the world is not poisoned").messages.push(thread_reply(
    PUBLIC_CHANNEL,
    &ts_ago(1800),
    &ts_ago(2000),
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
  let harness = Harness::start(Some(none), true, Slack::with_asks(vec![mention(2100)])).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the question is decided");
  {
    let mut world = harness.slack.world.lock().expect("the world is not poisoned");
    world.messages.push(message(PUBLIC_CHANNEL, &ts_ago(1700), OTHER_PERSON, "an unrelated note"));
    world.messages.push(thread_reply(
      PUBLIC_CHANNEL,
      &ts_ago(1650),
      &ts_ago(1700),
      OPERATOR,
      "I will look into it",
    ));
  }
  let before = conversation_reads(&harness);
  harness.run().await;
  assert!(
    conversation_reads(&harness) - before <= 1,
    "the operator's reply is read from the search; only the seen pass's emoji check reads the open row"
  );
  assert_eq!(
    harness.count(AUTO_REPLY_SEEN),
    0,
    "a thread that no message of the burst began, begun after the decision, is no answer to a top-level row"
  );
  let before = conversation_reads(&harness);
  harness.run().await;
  assert!(
    conversation_reads(&harness) - before <= 1,
    "a run with nothing new reads no conversation but the open row's emoji check"
  );
  assert_eq!(harness.count(AUTO_REPLY_SEEN), 0, "the row stays open and no mark is written");
}

#[tokio::test]
async fn a_thread_question_after_an_edit_to_its_burst_gets_its_own_decision() {
  let conversation = place(Place::Open, PUBLIC_CHANNEL, Some("test-room"));
  let root = ts_ago(2100);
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
    thread_reply(PUBLIC_CHANNEL, &ts_ago(1860), &root, COLLEAGUE, &first),
    search_reply(&conversation, &ts_ago(1860), &root, COLLEAGUE, &first),
  ));
  let harness = Harness::start(DEFAULT_PLACES, true, slack).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_SENT), 1, "the first question is answered in the thread");
  {
    let mut world = harness.slack.world.lock().expect("the world is not poisoned");
    let question =
      world.messages.iter_mut().find(|m| m["ts"] == ts_ago(1860)).expect("the question is there");
    question["text"] = json!("an edited first question");
  }
  harness.slack.add_ask((
    thread_reply(PUBLIC_CHANNEL, &ts_ago(1820), &root, COLLEAGUE, &second),
    search_reply(&conversation, &ts_ago(1820), &root, COLLEAGUE, &second),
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
  let root = ts_ago(3600);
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
    thread_reply(PUBLIC_CHANNEL, &ts_ago(3200), &root, COLLEAGUE, &first),
    search_reply(&conversation, &ts_ago(3200), &root, COLLEAGUE, &first),
  ));
  let harness = Harness::start(DEFAULT_PLACES, true, slack).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_SENT), 1, "the first question is answered in the thread");
  harness.slack.add_ask((
    thread_reply(PUBLIC_CHANNEL, &ts_ago(2100), &root, COLLEAGUE, &second),
    search_reply(&conversation, &ts_ago(2100), &root, COLLEAGUE, &second),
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
    thread_reply(PUBLIC_CHANNEL, &ts_ago(3000), &root, COLLEAGUE, &first),
    search_reply(&conversation, &ts_ago(3000), &root, COLLEAGUE, &first),
  ));
  let harness = Harness::start(DEFAULT_PLACES, true, slack).await;
  harness.slack.world.lock().expect("the world is not poisoned").messages.push(thread_reply(
    PUBLIC_CHANNEL,
    &ts_ago(2700),
    &root,
    OPERATOR,
    "I will look into it",
  ));
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 0, "the operator answered the first burst");
  assert_eq!(harness.count(AUTO_REPLY_SEEN), 1, "the first burst's row is marked seen");

  harness.slack.add_ask((
    thread_reply(PUBLIC_CHANNEL, &ts_ago(1860), &root, COLLEAGUE, &second),
    search_reply(&conversation, &ts_ago(1860), &root, COLLEAGUE, &second),
  ));
  harness.slack.fail_reads_after_register.store(true, Ordering::SeqCst);
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the second burst is decided");
  assert_eq!(harness.count(DRAFT_SENT), 0, "its first send fails, so the draft stays unsent");

  harness.slack.fail_conversation_reads.store(false, Ordering::SeqCst);
  harness.run().await;
  assert_eq!(harness.count(DRAFT_SENT), 1, "the next run sends the second burst's draft");
  assert_eq!(harness.posted().len(), 1);
  let first_burst: SlackTs = ts_ago(3000).parse().expect("the ts parses");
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
          "id": Uuid::new_v4().to_string(),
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
  let key: Key = (PUBLIC_CHANNEL.to_string(), root.parse().expect("the ts parses"));
  let row = harness.log();
  let record = record_of(&row, &key).expect("the second question gets a row");
  assert!(matches!(&record.outcome, Outcome::Skipped { reason } if reason == "undecided"));
  let first_ts = ts_ago(4500).parse().expect("the ts parses");
  assert!(
    row.covering(PUBLIC_CHANNEL, first_ts).is_some(),
    "the first question's record still covers its message"
  );
  let before = conversation_reads(&harness);
  harness.run().await;
  assert!(
    conversation_reads(&harness) - before <= 1,
    "the row ends the decision reads of the second question; the seen pass's emoji check reads the open row at most once"
  );
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "no second decision is written");
}

/// Twenty-three top-level DM questions of one person, two minutes apart, the last one `ago` seconds before the run.
fn long_burst(ago: i64) -> Vec<(Value, Value)> {
  (0..23).map(|n| dm_text(ago + (22 - n) * 120, &format!("question {n}"))).collect()
}

fn requests_of(harness: &Harness, method: &str) -> usize {
  harness.requests().iter().filter(|request| *request == method).count()
}

#[tokio::test]
async fn a_long_answered_burst_is_read_once_and_gets_one_row() {
  let mut history_reads = Vec::new();
  for asks in [long_burst(1860), long_burst(1860).split_off(22)] {
    let slack = Slack::with_asks(asks);
    slack
      .world
      .lock()
      .expect("the world is not poisoned")
      .messages
      .push(operator_post(DM_CHANNEL, 1000, "done"));
    let harness = Harness::start(DEFAULT_PLACES, true, slack).await;
    harness.run().await;
    assert_eq!(harness.count(AUTO_REPLY_SKIPPED), 1);
    assert_eq!(harness.count(AUTO_REPLY_SEEN), 1);
    assert_eq!(requests_of(&harness, "conversations.replies"), 0);
    history_reads.push(requests_of(&harness, "conversations.history"));
  }
  assert_eq!(history_reads[0], history_reads[1], "23 triggers read the history as often as one");
}

#[tokio::test]
async fn a_long_unanswered_burst_gets_one_draft() {
  let harness = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(long_burst(1860))).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1);
  assert_eq!(harness.count(AUTO_REPLY_SKIPPED), 0);
  assert_eq!(requests_of(&harness, "conversations.replies"), 0);
}

#[tokio::test]
async fn only_the_messages_with_replies_have_their_threads_read() {
  let asks = long_burst(1860);
  let roots: Vec<String> = [3, 9]
    .map(|n: usize| asks[n].0["ts"].as_str().expect("the question has a ts").to_string())
    .to_vec();
  let slack = Slack::with_asks(asks);
  for (n, root) in roots.iter().enumerate() {
    let reply =
      thread_reply(DM_CHANNEL, &ts_ago(1850 - n as i64), root, COLLEAGUE, &format!("reply {n}"));
    slack.world.lock().expect("the world is not poisoned").messages.push(reply);
  }
  let harness = Harness::start(DEFAULT_PLACES, true, slack).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1);
  let text = harness
    .events()
    .iter()
    .find(|event| event["type"] == DRAFT_REGISTERED)
    .map(|event| event["reply_to"]["text"].clone())
    .expect("the draft names its burst");
  let mut expected: Vec<String> = (0..23).map(|n| format!("question {n}")).collect();
  expected.extend(["reply 0".to_string(), "reply 1".to_string()]);
  assert_eq!(text, json!(expected.join("\n")));
  let read: BTreeSet<String> =
    harness.slack.threads_read.lock().expect("the list is not poisoned").iter().cloned().collect();
  assert_eq!(read, roots.into_iter().collect());
}

#[tokio::test]
async fn a_trigger_that_the_runs_record_covers_gets_no_row_when_reads_are_refused_after_it() {
  let asks = vec![dm_text(3720, "first question"), dm_text(3700, "second question")];
  let slack = Slack::with_asks(asks);
  slack.fail_reads_after_register.store(true, Ordering::SeqCst);
  let harness = Harness::start(DEFAULT_PLACES, true, slack).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1);
  assert_eq!(harness.count(AUTO_REPLY_SKIPPED), 0);
}

#[tokio::test]
async fn a_long_burst_that_slack_refuses_for_over_an_hour_gets_one_undecided_row() {
  let slack = Slack::with_asks(long_burst(3700));
  slack.fail_conversation_reads.store(true, Ordering::SeqCst);
  let harness = Harness::start(DEFAULT_PLACES, true, slack).await;
  harness.run().await;
  harness.run().await;
  assert_eq!(harness.count(AUTO_REPLY_SKIPPED), 1);
  assert_eq!(
    requests_of(&harness, "conversations.history"),
    3,
    "one refused burst read, and the seen pass's emoji check tries the open row's history once a run, refused too"
  );
}

async fn assert_silent_burst(slack: Slack, script: Script, expected: &str) {
  slack.slow_audience.store(true, Ordering::SeqCst);
  let harness = Harness::start_with(script, DEFAULT_PLACES, true, slack).await;
  harness.run().await;
  assert!(harness.posted().is_empty());
  let key = (PUBLIC_CHANNEL.to_string(), ts_ago(2101).parse().expect("the ts parses"));
  let log = harness.log();
  let record = record_of(&log, &key).expect("the skipped burst gets a row");
  assert!(matches!(&record.outcome, Outcome::Skipped { reason } if reason == expected));
}

#[tokio::test]
async fn an_external_asker_gets_no_interim() {
  let mut slack = Slack::with_asks(vec![mention(2101)]);
  slack
    .world
    .get_mut()
    .expect("the world is not poisoned")
    .users
    .get_mut(COLLEAGUE)
    .expect("the asker exists")["team_id"] = json!("T_OTHER");
  assert_silent_burst(slack, Script::answering(true), "external").await;
}

#[tokio::test]
async fn an_unknown_audience_gets_no_interim() {
  let mut slack = Slack::with_asks(vec![mention(2101)]);
  let channel = slack
    .world
    .get_mut()
    .expect("the world is not poisoned")
    .channels
    .get_mut(PUBLIC_CHANNEL)
    .expect("the channel exists");
  channel.as_object_mut().expect("a channel object").remove("is_ext_shared");
  assert_silent_burst(slack, Script::answering(true), "external").await;
}

#[tokio::test]
async fn a_sensitive_message_gets_no_interim() {
  assert_silent_burst(Slack::with_asks(vec![mention(2101)]), Script::sensitive(), "sensitive")
    .await;
}

#[tokio::test]
async fn a_message_needing_no_reply_gets_no_interim() {
  assert_silent_burst(Slack::with_asks(vec![mention(2101)]), Script::no_reply(), "no_reply").await;
}

#[tokio::test]
async fn a_failed_classifier_leaves_no_post_or_record_and_the_next_run_answers() {
  let first = AtomicBool::new(true);
  let answer = responder(Script::answering(true));
  let respond = Arc::new(move |call: &ScriptedCall| {
    if first.swap(false, Ordering::SeqCst) {
      anyhow::bail!("classifier unavailable");
    }
    answer(call)
  });
  let slack = Slack::with_asks(vec![mention(2101)]);
  let harness = Harness::start_responding(respond, DEFAULT_PLACES, true, slack).await;
  assert!(harness.run().await.is_empty());
  assert!(harness.posted().is_empty());
  let key = (PUBLIC_CHANNEL.to_string(), ts_ago(2101).parse().expect("the ts parses"));
  assert!(record_of(&harness.log(), &key).is_none());
  harness.run().await;
  assert!(harness.record_sent(PUBLIC_CHANNEL, &ts_ago(2101)));
}

#[tokio::test]
async fn a_failed_decision_reports_its_interim_and_the_retry_posts_only_the_answer() {
  let slack = Slack::with_asks(vec![mention(2101)]);
  slack.hold_material_search.store(true, Ordering::SeqCst);
  slack.fail_material_search.store(true, Ordering::SeqCst);
  let harness = Harness::start(DEFAULT_PLACES, true, slack).await;
  let key = format!("{PUBLIC_CHANNEL} {}", ts_ago(2101));
  assert_eq!(harness.run().await, format!("{key}: interim sent"));
  assert_eq!(harness.run().await, format!("{key}: sent"));
  let posts = harness.posted();
  assert_eq!(posts.len(), 2);
  assert!(is_interim(&posts[0]));
  assert!(!is_interim(&posts[1]));
}

#[tokio::test]
async fn reaching_an_hour_during_classification_stops_the_interim() {
  let slack = Slack::with_asks(vec![mention(2101)]);
  let first = AtomicBool::new(true);
  let answer = responder(Script::answering(true));
  let respond = Arc::new(move |call: &ScriptedCall| {
    if first.swap(false, Ordering::SeqCst) {
      // Advance between Slack reads so their own deadlines stay intact. The clock moves before
      // advance yields. The fixture starts at 2100 whole seconds because its ts ends in .000100.
      tokio::time::pause();
      let _ = FutureExt::now_or_never(tokio::time::advance(Duration::from_secs(1500)));
      tokio::time::resume();
    }
    answer(call)
  });
  let harness = Harness::start_responding(respond, DEFAULT_PLACES, true, slack).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1);
  assert!(!harness.posted().iter().any(is_interim));
}

#[tokio::test]
async fn a_failed_audience_read_leaves_no_post_or_record_and_the_next_run_answers() {
  let mut slack = Slack::with_asks(vec![mention(2101)]);
  let user = slack
    .world
    .get_mut()
    .expect("the world is not poisoned")
    .users
    .remove(COLLEAGUE)
    .expect("the asker exists");
  let harness = Harness::start(DEFAULT_PLACES, true, slack).await;
  assert!(harness.run().await.is_empty());
  assert!(harness.posted().is_empty());
  assert_eq!(harness.log().records().count(), 0);
  harness
    .slack
    .world
    .lock()
    .expect("the world is not poisoned")
    .users
    .insert(COLLEAGUE.into(), user);
  harness.run().await;
  assert!(harness.record_sent(PUBLIC_CHANNEL, &ts_ago(2101)));
}

/// Writes a sensitive row whose record time is `ts` and that covers the message at `covered`.
async fn write_row(harness: &Harness, ts: &str, covered: &str) -> Key {
  let covered: SlackTs = covered.parse().expect("the ts parses");
  log::write_skipped(
    &harness.features,
    &harness.slack.session,
    SkippedRow {
      channel: PUBLIC_CHANNEL,
      ts: ts.parse().expect("the ts parses"),
      asker: COLLEAGUE,
      text: "what are the release notes?",
      place: ReplyPlace::PublicChannel,
      reason: RowReason::Sensitive,
      covered: &[covered],
    },
  )
  .await
  .expect("the row writes");
  (PUBLIC_CHANNEL.to_string(), covered)
}

#[tokio::test]
async fn a_thread_row_is_marked_seen_by_its_last_covered_messages_age_not_its_roots() {
  const DAY: i64 = 24 * 3600;
  let (root, covered) = (ts_ago(8 * DAY), ts_ago(2 * DAY));
  for by_emoji in [false, true] {
    let harness = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(Vec::new())).await;
    {
      let mut world = harness.slack.world.lock().expect("the world is not poisoned");
      world.messages.push(message(PUBLIC_CHANNEL, &root, OTHER_PERSON, "an old thread"));
      world.messages.push(thread_reply(PUBLIC_CHANNEL, &covered, &root, COLLEAGUE, "notes?"));
      if by_emoji {
        react(&mut world, &covered, OPERATOR);
      } else {
        let ts = ts_ago(3600);
        world.messages.push(thread_reply(PUBLIC_CHANNEL, &ts, &root, OPERATOR, "attached"));
      }
    }
    let key = write_row(&harness, &root, &covered).await;
    harness.run().await;
    assert!(harness.log().is_seen(&key), "by emoji: {by_emoji}");
  }
}

#[tokio::test]
async fn a_row_whose_last_covered_message_is_over_a_week_old_is_left_alone() {
  let covered = ts_ago(8 * 24 * 3600);
  let harness = Harness::start(DEFAULT_PLACES, true, Slack::with_asks(Vec::new())).await;
  {
    let mut world = harness.slack.world.lock().expect("the world is not poisoned");
    world.messages.push(message(PUBLIC_CHANNEL, &covered, COLLEAGUE, "notes?"));
    react(&mut world, &covered, OPERATOR);
    world.messages.push(operator_post(PUBLIC_CHANNEL, 3600, "attached"));
  }
  let key = write_row(&harness, &covered, &covered).await;
  harness.run().await;
  assert!(!harness.log().is_seen(&key));
}

/// An agent session's own reply in the operator's name.
const AGENT_REPLY: &str = "[AI auto reply] The notes are on the test wiki.";

fn push(harness: &Harness, message: Value) {
  harness.slack.world.lock().expect("the world is not poisoned").messages.push(message);
}

fn assert_answered_without_a_draft(harness: &Harness) {
  assert_eq!(harness.count(DRAFT_REGISTERED), 0, "no draft for an answered burst");
  assert!(harness.posted().is_empty(), "no reply and no interim sentence");
  assert_eq!(harness.count(AUTO_REPLY_SKIPPED), 1, "the burst gets one row");
  assert_eq!(harness.count(AUTO_REPLY_SEEN), 1, "the row is not open");
}

#[tokio::test]
async fn an_agent_reply_in_a_dm_thread_answers_its_burst() {
  let conversation = place(PLAIN_DM, DM_CHANNEL, None);
  let root = ts_ago(3600);
  let mut slack = Slack::with_asks(Vec::new());
  let world = slack.world.get_mut().expect("the world is not poisoned");
  world.messages.push(operator_post(DM_CHANNEL, 3600, "the build notes"));
  slack.add_ask(thread_ask(DM_CHANNEL, &conversation, 1860, &root, "where are the notes?"));
  let world = slack.world.get_mut().expect("the world is not poisoned");
  world.messages.push(thread_reply(DM_CHANNEL, &ts_ago(1320), &root, OPERATOR, AGENT_REPLY));
  let harness = Harness::start(DEFAULT_PLACES, true, slack).await;
  harness.run().await;
  assert_answered_without_a_draft(&harness);
}

#[tokio::test]
async fn an_agent_reply_in_the_thread_of_a_top_level_message_answers_its_burst() {
  let slack = Slack::with_asks(vec![mention(1860)]);
  slack.world.lock().expect("the world is not poisoned").messages.push(thread_reply(
    PUBLIC_CHANNEL,
    &ts_ago(1320),
    &ts_ago(1860),
    OPERATOR,
    AGENT_REPLY,
  ));
  let harness = Harness::start(DEFAULT_PLACES, true, slack).await;
  harness.run().await;
  assert_answered_without_a_draft(&harness);
}

#[tokio::test]
async fn an_agent_post_at_the_top_level_leaves_a_held_draft_and_an_open_row() {
  let slack = Slack::with_asks(vec![dm_question(1860)]);
  slack.world.lock().expect("the world is not poisoned").messages.push(operator_post(
    DM_CHANNEL,
    1320,
    AGENT_REPLY,
  ));
  let harness = Harness::start(Some(&["dm"]), true, slack).await;
  harness.run().await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1);
  assert_eq!(harness.count(AUTO_REPLY_HELD), 1, "the send check holds the draft");
  assert!(harness.posted().is_empty());
  assert_eq!(harness.count(AUTO_REPLY_SEEN), 0, "the row stays open");
}

#[tokio::test]
async fn an_agent_reply_closes_a_row_that_the_automatic_reply_leaves_open() {
  let slack = Slack::with_asks(vec![mention(1860)]);
  let root = ts_ago(1860);
  // An interim sentence already in the burst's thread stops no decision.
  let interim = fixed_text::marked(fixed_text::checking(Language::English), OPERATOR_NAME);
  slack.world.lock().expect("the world is not poisoned").messages.push(thread_reply(
    PUBLIC_CHANNEL,
    &ts_ago(100),
    &root,
    OPERATOR,
    &interim,
  ));
  let none: &[&str] = &[];
  let harness = Harness::start_with(Script::needs_operator(), Some(none), true, slack).await;
  harness.run().await;
  assert_eq!(harness.count(DRAFT_REGISTERED), 1, "the burst is decided");
  push(
    &harness,
    thread_reply(PUBLIC_CHANNEL, &ts_ago(90), &root, OPERATOR, &marked("I passed it on.")),
  );
  harness.run().await;
  assert_eq!(harness.count(AUTO_REPLY_SEEN), 0, "the automatic reply's own posts close no row");
  push(&harness, thread_reply(PUBLIC_CHANNEL, &ts_ago(80), &root, OPERATOR, AGENT_REPLY));
  harness.run().await;
  assert_eq!(harness.count(AUTO_REPLY_SEEN), 1, "the agent's reply closes the row");
}

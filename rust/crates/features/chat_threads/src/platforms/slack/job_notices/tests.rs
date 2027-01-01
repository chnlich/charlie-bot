//! The handler against a fake Slack and a temporary session store.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::{Query, State};
use axum::routing::{get, post};
use axum::{Json, Router, serve};
use charliebot_core::event_types;
use charliebot_store::CreateTask;
use charliebot_store::TaskCaller;
use charliebot_store::layout;
use charliebot_store::metadata::TaskProfile;
use charliebot_tasks::completion::ArchiveAuthority;
use serde_json::{Map, Value, json};
use tokio::net::TcpListener;

use super::{STATE_FILE, run};
use crate::channel_harness::{ChannelHome, HomeSpec};
use crate::platforms::slack::{config, entry};

const BOT: &str = "U_ALERTS";
const PERSON: &str = "U_PERSON";
const ACCOUNT: &str = "sam.doe";

#[derive(Default)]
struct Slack {
  posts: Vec<Value>,
  link_pause: Option<Arc<tokio::sync::Barrier>>,
  replies: HashMap<String, Vec<Value>>,
  /// `(thread, text)` of each reply the handler posted.
  sent: Vec<(String, String)>,
}

type Shared = Arc<Mutex<Slack>>;

async fn history(
  State(slack): State<Shared>,
  Query(query): Query<HashMap<String, String>>,
) -> Json<Value> {
  let slack = slack.lock().unwrap();
  let messages: Vec<&Value> =
    slack.posts.iter().rev().filter(|post| post["ts"].as_str() > Some(&query["oldest"])).collect();
  Json(json!({"ok": true, "messages": messages}))
}

async fn replies(
  State(slack): State<Shared>,
  Query(query): Query<HashMap<String, String>>,
) -> Json<Value> {
  let messages = slack.lock().unwrap().replies.get(&query["ts"]).cloned().unwrap_or_default();
  Json(json!({"ok": true, "messages": messages}))
}

async fn permalink(
  State(slack): State<Shared>,
  Query(query): Query<HashMap<String, String>>,
) -> Json<Value> {
  let pause = slack.lock().unwrap().link_pause.take();
  if let Some(pause) = pause {
    pause.wait().await;
    pause.wait().await;
  }
  Json(json!({"ok": true, "permalink": format!("https://slack.test/{}", query["message_ts"])}))
}

async fn post_message(State(slack): State<Shared>, Json(body): Json<Value>) -> Json<Value> {
  let mut slack = slack.lock().unwrap();
  let thread = body["thread_ts"].as_str().unwrap().to_string();
  slack.sent.push((thread.clone(), body["text"].as_str().unwrap().to_string()));
  slack
    .replies
    .entry(thread)
    .or_default()
    .push(json!({"text": body["text"], "metadata": body["metadata"]}));
  Json(json!({"ok": true, "ts": "9.9"}))
}

struct World {
  home: ChannelHome,
  slack: Shared,
  /// The ts of the next post: after the handler's first fire, which starts at the present.
  next: u32,
  started: u64,
}

impl World {
  async fn new() -> Self {
    let slack = Shared::default();
    let router = Router::new()
      .route("/conversations.history", get(history))
      .route("/conversations.replies", get(replies))
      .route("/chat.getPermalink", get(permalink))
      .route("/chat.postMessage", post(post_message))
      .with_state(slack.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/", listener.local_addr().unwrap());
    tokio::spawn(async move { serve(listener, router).await.unwrap() });
    let home = ChannelHome::new(HomeSpec {
      config: "{}\n".to_string(),
      credentials: Some("slack:\n  bot_token: synthetic-bot\n".to_string()),
      package: "features.slack",
      register: entry::register,
      backend: "synthetic-slack",
      route_sessions: true,
      caller: TaskCaller::System,
      api_base: Some((config::NAME, base)),
    });
    let started = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() - 600;
    let world = World { home, slack, next: 1, started };
    assert_eq!(world.fire(Duration::from_secs(started)).await, "");
    world
  }

  async fn fire(&self, at: Duration) -> String {
    let args: Map<String, Value> = serde_json::from_value(
      json!({"channel": "C_ALERTS", "bot": BOT, "account": ACCOUNT, "person": PERSON}),
    )
    .unwrap();
    run(self.home.features.clone(), &self.home.handles, args, UNIX_EPOCH + at).await.unwrap()
  }

  async fn fire_now(&self) -> String {
    self.fire(SystemTime::now().duration_since(UNIX_EPOCH).unwrap()).await
  }

  fn post(&mut self, text: &str) -> String {
    let ts = format!("{}.{:06}", self.started + u64::from(self.next), self.next);
    self.next += 1;
    self.slack.lock().unwrap().posts.push(json!({"ts": ts, "user": BOT, "text": text}));
    ts
  }

  fn idle(&mut self, id: &str, owner: &str) -> String {
    self.post(&format!(
      ":warning: · *east-k8s* · `#{id}` · {owner} · GPUs went idle (hang) · idle since 02:37"
    ))
  }

  fn failed(&mut self, owner: &str, ids: &[&str]) -> String {
    let ts = self.post(&format!(
      ":rotating_light: *{} jobs failed* · {owner} · east-k8s · 3.0 GPU-h",
      ids.len()
    ));
    let lines: Vec<String> =
      ids.iter().map(|id| format!("• *east-k8s* `#{id}` train — FAILED · 1 GPUs")).collect();
    let reply =
      json!({"user": BOT, "attachments": [{"blocks": [{"text": {"text": lines.join("\n")}}]}]});
    self.slack.lock().unwrap().replies.insert(ts.clone(), vec![reply]);
    ts
  }

  /// A manager session whose run log holds the submit output of each of `jobs`.
  async fn submitter(&self, session_id: &str, jobs: &[&str]) {
    self.home.plain_session(session_id).await;
    self.submits(session_id, jobs);
  }

  fn submits(&self, session_id: &str, jobs: &[&str]) {
    let dir = self.home.features.config.get().unwrap().sessions_dir().join(session_id);
    let run = layout::run_dir(&dir, "run-1");
    fs::create_dir_all(&run).unwrap();
    let lines: String =
      jobs.iter().map(|id| format!("{{\"content\":\"Run ID: east-k8s-{id}\\n\"}}\n")).collect();
    fs::write(run.join("agent.raw.ndjson"), lines).unwrap();
    let chat_log = layout::chat_events_path(&dir);
    assert!(chat_log.is_file() || fs::write(chat_log, "").is_ok());
  }

  /// The contents of the wakes stored in the session.
  fn wakes(&self, session_id: &str) -> Vec<String> {
    (self.home.events(session_id).iter())
      .filter(|event| event["type"] == event_types::SCHEDULED_TRIGGER)
      .map(|event| event["content"].as_str().unwrap().to_string())
      .collect()
  }

  fn sent(&self) -> BTreeMap<String, String> {
    let sent = self.slack.lock().unwrap().sent.clone();
    assert_eq!(
      sent.len(),
      sent.iter().map(|(thread, _)| thread).collect::<std::collections::HashSet<_>>().len()
    );
    sent.into_iter().collect()
  }
}

#[tokio::test]
async fn a_submitter_that_closes_during_link_lookup_gets_a_thread_mention() {
  let mut world = World::new().await;
  world.submitter("trainer", &["7001"]).await;
  let ts = world.idle("7001", ACCOUNT);
  let pause = Arc::new(tokio::sync::Barrier::new(2));
  world.slack.lock().unwrap().link_pause = Some(pause.clone());
  let close = async {
    pause.wait().await;
    let closed = json!({"id": "close-trainer", "type": "task_closed", "outcome": "completed"});
    world.home.features.store.persist_and_broadcast("trainer", closed).await.unwrap();
    pause.wait().await;
  };
  tokio::join!(world.fire_now(), close);
  assert!(world.wakes("trainer").is_empty());
  assert_eq!(world.sent()[&ts], "<@U_PERSON> job #7001 on east-k8s: its session is closed");
}

#[tokio::test]
async fn a_muted_idle_post_wakes_its_one_submitter_once() {
  let mut world = World::new().await;
  world.submitter("trainer", &["7001"]).await;
  // A longer id that starts the same is another job.
  world.submitter("other", &["70010"]).await;
  world.idle("7001", ACCOUNT);
  let log = world.fire_now().await;
  assert!(log.ends_with("job #7001 on east-k8s: woke session trainer"), "{log}");
  assert_eq!(world.fire_now().await, "");
  assert_eq!(world.wakes("trainer").len(), 1);
  assert!(world.wakes("trainer")[0].contains("Job: #7001 on east-k8s"));
  assert!(world.wakes("other").is_empty());
  assert!(world.sent().is_empty());
}

#[tokio::test]
async fn a_failure_post_wakes_each_submitter_with_its_own_job() {
  let mut world = World::new().await;
  world.submitter("first", &["7001"]).await;
  world.submitter("second", &["7002"]).await;
  world.failed(&format!("<@{PERSON}>"), &["7001", "7002"]);
  world.fire_now().await;
  for (session, own, other) in [("first", "#7001", "#7002"), ("second", "#7002", "#7001")] {
    let wakes = world.wakes(session);
    assert_eq!(wakes.len(), 1, "{session}");
    assert!(wakes[0].contains(own) && !wakes[0].contains(other), "{}", wakes[0]);
  }
  assert!(world.sent().is_empty());
}

#[tokio::test]
async fn a_muted_post_that_no_session_can_take_is_told_in_its_thread() {
  let mut world = World::new().await;
  world.submitter("gone", &["7002"]).await;
  world.home.plain_session("parent").await;
  let child = CreateTask {
    request_id: "child".to_string(),
    task_parent_id: Some("parent".to_string()),
    profile: TaskProfile::Manager,
    task: None,
    name: Some("child".to_string()),
    backend: Some("synthetic-slack".to_string()),
    group: None,
    session_id: Some("child".to_string()),
  };
  world.home.features.store.create_task(child, TaskCaller::System, Map::new()).await.unwrap();
  world.submits("child", &["7003"]);
  world.submitter("one", &["7004"]).await;
  world.submitter("two", &["7004"]).await;
  let completion = &world.home.handles.tasks.completion;
  completion
    .archive_subtree(
      "gone",
      Some("archive-gone"),
      "archived by the user",
      &[],
      &[],
      &ArchiveAuthority::Operator,
    )
    .await
    .unwrap();
  let closed = json!({"id": "close-parent", "type": "task_closed", "outcome": "completed"});
  world.home.features.store.persist_and_broadcast("parent", closed).await.unwrap();

  let posts: Vec<String> =
    ["7001", "7002", "7003", "7004"].iter().map(|id| world.idle(id, ACCOUNT)).collect();
  world.fire_now().await;

  let sent = world.sent();
  let reasons = [
    "no session submitted it",
    "its session is archived",
    "under a closed parent",
    "several sessions submitted it",
  ];
  for (ts, reason) in posts.iter().zip(reasons) {
    assert!(
      sent[ts].starts_with(&format!("<@{PERSON}>")) && sent[ts].contains(reason),
      "{}",
      sent[ts]
    );
  }
  for session in ["gone", "child", "one", "two"] {
    assert!(world.wakes(session).is_empty(), "{session}");
  }
}

#[tokio::test]
async fn posts_that_need_no_handling_change_nothing() {
  let mut world = World::new().await;
  world.submitter("trainer", &["7001"]).await;
  // Nobody was found, and the post's own mention already told the person.
  world.idle("7009", &format!("<@{PERSON}>"));
  world.post(&format!(
    ":warning: · *east-k8s* · `#7001` · {ACCOUNT} · Idle GPUs (waste) · kill 11:30 unless exempted"
  ));
  world.idle("7001", "kim.roe");
  let other_author = world.idle("7001", ACCOUNT);
  world.slack.lock().unwrap().posts.last_mut().unwrap()["user"] = json!("U_SESSION");
  world.post(&format!("{ACCOUNT} see #7001 ({other_author})"));
  world.fire_now().await;
  assert!(world.wakes("trainer").is_empty());
  assert!(world.sent().is_empty());
}

#[tokio::test]
async fn a_post_handled_again_after_a_lost_position_wakes_and_replies_once() {
  let mut world = World::new().await;
  world.submitter("trainer", &["7001"]).await;
  world.idle("7001", ACCOUNT);
  world.idle("7002", ACCOUNT);
  let state = world.home.features.config.get().unwrap().charliebot_home.join(STATE_FILE);
  let before = fs::read_to_string(&state).unwrap();
  world.fire_now().await;
  fs::write(&state, before).unwrap();
  world.fire_now().await;
  assert_eq!(world.wakes("trainer").len(), 1);
  assert_eq!(world.sent().len(), 1);
}

#[tokio::test]
async fn a_failure_post_waits_for_its_job_list() {
  let mut world = World::new().await;
  world.submitter("trainer", &["7001"]).await;
  let ts = world.failed(ACCOUNT, &["7001"]);
  let list = world.slack.lock().unwrap().replies.remove(&ts).unwrap();
  let soon = Duration::from_secs(world.started + 60);
  assert_eq!(world.fire(soon).await, "");
  world.slack.lock().unwrap().replies.insert(ts, list);
  world.fire(soon).await;
  assert_eq!(world.wakes("trainer").len(), 1);
}

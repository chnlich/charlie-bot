//! The handler against a fake Slack and a temporary session store.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::{Query, State};
use axum::routing::{get, post};
use axum::{Json, Router, serve};
use charliebot_agents::transport::follow::{DEFAULT_BUFFER_LIMIT, tail_follow_events};
use charliebot_core::event_types;
use charliebot_store::CreateTask;
use charliebot_store::TaskCaller;
use charliebot_store::layout;
use charliebot_store::metadata::{TaskProfile, TaskSpec};
use charliebot_store::run_records::{RAW_LOG_NAME, RunOutcome, RunOutcomeKind};
use charliebot_store::write_faults::inject_run_record_write_fault;
use charliebot_tasks::completion::ArchiveAuthority;
use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};
use tokio::net::TcpListener;
use tokio::sync::Barrier;

use super::{STATE_FILE, run, submit_output};
use crate::channel_harness::{ChannelHome, HomeSpec};
use crate::platforms::slack::{config, entry};

const BOT: &str = "U_ALERTS";
const PERSON: &str = "U_PERSON";
const ACCOUNT: &str = "sam.doe";
const FALLBACK: &str = "fallback";

#[derive(Default)]
struct Slack {
  posts: Vec<Value>,
  link_pause: Option<Arc<Barrier>>,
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
    world.home.plain_session(FALLBACK).await;
    assert_eq!(world.fire(Duration::from_secs(started)).await.unwrap(), "");
    world
  }

  async fn fire(&self, at: Duration) -> anyhow::Result<String> {
    let args: Map<String, Value> = serde_json::from_value(json!({
      "channel": "C_ALERTS", "bot": BOT, "account": ACCOUNT, "person": PERSON,
      "fallback": FALLBACK
    }))
    .unwrap();
    run(self.home.features.clone(), &self.home.handles, args, UNIX_EPOCH + at).await
  }

  async fn fire_now(&self) -> anyhow::Result<String> {
    self.fire(SystemTime::now().duration_since(UNIX_EPOCH).unwrap()).await
  }

  fn post(&mut self, text: &str) -> String {
    let ts = format!("{}.{:06}", self.started + u64::from(self.next), self.next);
    self.next += 1;
    self.slack.lock().unwrap().posts.push(json!({"ts": ts, "user": BOT, "text": text}));
    ts
  }

  /// A one-job warning line. `owner` is the alert bot's owner field: the mention, the login, or `@login`.
  fn warn(&mut self, id: &str, owner: &str, rule: &str, deadline: &str) -> String {
    self.post(&format!(":warning: · *east-k8s* · `#{id}` · {owner} · {rule} · {deadline}"))
  }

  fn idle(&mut self, id: &str, owner: &str) -> String {
    self.warn(id, owner, "GPUs went idle (hang)", "idle since 02:37")
  }

  /// A single stop notice. `owner` is the owner field of its first line; `reason` is the last line the
  /// alert bot adds when it finds the stop worth telling.
  fn stop(&mut self, owner: &str, envelope: &str, reason: Option<&str>) -> String {
    let mut text = format!(
      ":recycle: *Reclaimed on east-k8s*: {owner}'s job *job-{envelope}* (envelope {envelope}, attempt 0) (1 GPUs, 1 pod, after 1 min running).\nTeam t, queue `q-east`."
    );
    if let Some(reason) = reason {
      text.push_str(&format!("\n{reason}"));
    }
    self.post(&text)
  }

  /// A stop list. Each entry is `(owner, envelope, reason)`.
  fn storm(&mut self, entries: &[(&str, &str, &str)]) -> String {
    let mut text = format!(
      ":rotating_light: *{} jobs evicted by KAI on east-k8s* within one poll.",
      entries.len()
    );
    for (owner, envelope, reason) in entries {
      text.push_str(&format!(
        "\n• reclaim: *job-{envelope}* (envelope {envelope}, attempt 0) of {owner}, 1 GPUs, 1 pod. {reason}"
      ));
    }
    self.post(&text)
  }

  fn failed(&mut self, owner: &str, ids: &[&str]) -> String {
    self.failed_count(owner, ids.len(), ids)
  }

  /// A failure post that counts `count` jobs while its thread lists `ids`.
  fn failed_count(&mut self, owner: &str, count: usize, ids: &[&str]) -> String {
    let ts = self
      .post(&format!(":rotating_light: *{count} jobs failed* · {owner} · east-k8s · 3.0 GPU-h"));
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
    self.submits(session_id, jobs).await;
  }

  async fn submits(&self, session_id: &str, jobs: &[&str]) {
    let output: String =
      jobs.iter().map(|id| format!("{{\"content\":\"Run ID: east-k8s-{id}\\n\"}}\n")).collect();
    let raw = self.run_output(session_id, &output).await;
    self.follow(session_id, &raw).await;
    let done = RunOutcome::new(RunOutcomeKind::Success);
    self.home.features.store.record_finish(session_id, "run-1", done).await.unwrap();
  }

  /// The raw log of the session's run `run-1`, holding `output`.
  async fn run_output(&self, session_id: &str, output: &str) -> PathBuf {
    let store = &self.home.features.store;
    let record = serde_json::from_value(json!({"id": "run-1", "session_id": session_id})).unwrap();
    let guard = store.control_lock().await;
    store.register_run_locked(&guard, session_id, record, None).await.unwrap();
    drop(guard);
    let raw = store.run_dir(session_id, "run-1").join(RAW_LOG_NAME);
    fs::write(&raw, output).unwrap();
    let dir = self.home.features.config.get().unwrap().sessions_dir().join(session_id);
    let chat_log = layout::chat_events_path(&dir);
    assert!(chat_log.is_file() || fs::write(chat_log, "").is_ok());
    raw
  }

  /// The server's follow of the run's raw log, from its start.
  async fn follow(&self, session_id: &str, raw: &Path) {
    let recorder = self.home.features.key_recorder(session_id, "run-1");
    tail_follow_events(
      raw,
      |event| Ok(vec![event]),
      |_| async { Ok(()) },
      || false,
      None,
      recorder.as_ref(),
      0,
      Duration::from_secs(30),
      DEFAULT_BUFFER_LIMIT,
      Duration::from_millis(1),
    )
    .await
    .unwrap();
  }

  fn output_keys(&self, session_id: &str) -> Vec<String> {
    let run = self.home.features.store.read_run_sync(session_id, "run-1").unwrap();
    run.unwrap().output_keys
  }

  /// The `*Job:*` card a warning's thread reply carries, as the alert bot posts it.
  fn job_card(&self, ts: &str, id: &str, name: &str) {
    let text = format!("*Job:* `{id}` {name} · L1 · 1 GPUs");
    let reply = json!({"user": BOT, "attachments": [{"blocks": [{"text": {"text": text}}]}]});
    self.slack.lock().unwrap().replies.insert(ts.to_string(), vec![reply]);
  }

  /// A launch record of the session whose recorded command is `cmd`, written at `at`.
  fn launch(&self, session_id: &str, tag: &str, at: SystemTime, cmd: &str) {
    let dir = self
      .home
      .features
      .config
      .get()
      .unwrap()
      .sessions_dir()
      .join(session_id)
      .join("launches")
      .join(tag);
    fs::create_dir_all(&dir).unwrap();
    let record = json!({
      "launch_id": tag, "session_id": session_id, "host": "test", "pid": 1, "cwd": "~",
      "cmd": cmd, "started_at": rfc3339(at), "log": "/x/log", "exit_file": "/x/exit",
    });
    fs::write(dir.join("metadata.json"), record.to_string()).unwrap();
  }

  /// A trigger record of the session whose wake message is `message`, written at `at`.
  fn trigger(&self, session_id: &str, tag: &str, at: SystemTime, message: &str, ended: bool) {
    let dir =
      self.home.features.config.get().unwrap().sessions_dir().join(session_id).join("triggers");
    let dir = if ended { dir.join("ended") } else { dir };
    fs::create_dir_all(&dir).unwrap();
    let record = json!({
      "id": tag, "session_id": session_id, "fire_at": rfc3339(at), "message": message,
      "created_at": rfc3339(at), "status": "pending", "fired_at": null, "watch_targets": [],
    });
    fs::write(dir.join(format!("{tag}.json")), record.to_string()).unwrap();
  }

  /// A worker session under the manager `parent`.
  async fn worker(&self, session_id: &str, parent: &str) {
    let request = CreateTask {
      request_id: format!("session-{session_id}"),
      task_parent_id: Some(parent.to_string()),
      profile: TaskProfile::Worker,
      task: Some(TaskSpec { goal: "the worker's task".to_string(), ..TaskSpec::default() }),
      name: Some(format!("session {session_id}")),
      backend: Some("synthetic-slack".to_string()),
      group: None,
      session_id: Some(session_id.to_string()),
    };
    self
      .home
      .features
      .store
      .create_task(request, TaskCaller::System, Map::new())
      .await
      .expect("the worker session is created");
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
    assert_eq!(sent.len(), sent.iter().map(|(thread, _)| thread).collect::<HashSet<_>>().len());
    sent.into_iter().collect()
  }
}

#[tokio::test]
async fn warnings_with_a_mention_or_the_plain_login_wake_the_submitter_with_the_deadline() {
  let mut world = World::new().await;
  world.submitter("first", &["7001"]).await;
  world.submitter("second", &["7002"]).await;
  world.submitter("third", &["7003"]).await;
  world.warn("7001", &format!("<@{PERSON}>"), "Idle GPUs (waste)", "kill 11:30 unless exempted");
  world.warn("7002", ACCOUNT, "Low efficiency", "recheck 12:00");
  // A rule the handler does not know yet still counts: the shape is what matters.
  world.warn("7003", ACCOUNT, "A rule added later", "soon");
  world.fire_now().await.unwrap();
  for (session, deadline) in
    [("first", "kill 11:30"), ("second", "recheck 12:00"), ("third", "soon")]
  {
    let wakes = world.wakes(session);
    assert_eq!(wakes.len(), 1, "{session}");
    assert!(wakes[0].contains(deadline), "{}", wakes[0]);
    // The clock times carry no zone, so the wake names when the post was made.
    assert!(wakes[0].contains("\nPosted: ") && wakes[0].contains(" UTC ("), "{}", wakes[0]);
  }
  assert!(world.wakes(FALLBACK).is_empty());
  assert!(world.sent().is_empty());
}

#[tokio::test]
async fn a_stop_with_a_reason_and_a_stop_list_wake_the_account_jobs_only() {
  let mut world = World::new().await;
  world.submitter("trainer", &["3068162", "3069001"]).await;
  let mention = format!("<@{PERSON}>");
  let at_account = format!("@{ACCOUNT}");
  world.stop(mention.as_str(), "3068162", Some("This attempt used 12 GPU-hours (at least 8)."));
  world.storm(&[
    (at_account.as_str(), "3069001", "This is the job's 5th stop today (UTC)."),
    ("@other.user", "3069002", "GPU-hours for this attempt are unknown."),
    (ACCOUNT, "3069003", "This attempt used 9.5 GPU-hours (at least 8)."),
  ]);
  world.fire_now().await.unwrap();
  let trainer = world.wakes("trainer");
  assert_eq!(trainer.len(), 2);
  assert!(trainer[0].contains("#3068162 on east-k8s"), "{}", trainer[0]);
  assert!(trainer[0].contains("12 GPU-hours"), "{}", trainer[0]);
  assert!(trainer[1].contains("#3069001 on east-k8s"), "{}", trainer[1]);
  assert!(trainer[1].contains("5th stop"), "{}", trainer[1]);
  let fallback = world.wakes(FALLBACK);
  assert_eq!(fallback.len(), 1);
  assert!(fallback[0].contains("#3069003 on east-k8s"), "{}", fallback[0]);
  assert!(fallback[0].contains("no session submitted it"), "{}", fallback[0]);
  assert!(world.sent().is_empty());
}

#[tokio::test]
async fn stops_without_a_reason_and_other_owners_posts_wake_nobody() {
  let mut world = World::new().await;
  world.submitter("trainer", &["3068162"]).await;
  // A stop the bot did not find worth telling.
  world.stop(ACCOUNT, "3068162", None);
  // Stops that name another account.
  world.stop("@other.user", "3068163", Some("GPU-hours for this attempt are unknown."));
  world.storm(&[("@other.user", "3068164", "This is the job's 5th stop today (UTC).")]);
  world.fire_now().await.unwrap();
  assert!(world.wakes("trainer").is_empty());
  assert!(world.wakes(FALLBACK).is_empty());
  assert!(world.sent().is_empty());
}

#[tokio::test]
async fn posts_no_session_can_take_wake_the_fallback_once_each() {
  let mut world = World::new().await;
  let mention = format!("<@{PERSON}>");
  // No session submitted it.
  world.idle("7001", ACCOUNT);
  // Its one session is archived.
  world.submitter("gone", &["7002"]).await;
  // Its session sits under a closed parent.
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
  world.submits("child", &["7003"]).await;
  // Several sessions submitted it.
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

  world.idle("7002", ACCOUNT);
  world.idle("7003", ACCOUNT);
  world.idle("7004", ACCOUNT);
  // A post that still carries the @ goes to the fallback the same way.
  world.idle("7005", mention.as_str());

  world.fire_now().await.unwrap();

  let wakes = world.wakes(FALLBACK);
  assert_eq!(wakes.len(), 5, "{wakes:?}");
  let expected = [
    ("#7001", "no session submitted it"),
    ("#7002", "its session is archived"),
    ("#7003", "under a closed parent"),
    ("#7004", "several sessions submitted it"),
    ("#7005", "no session submitted it"),
  ];
  for (wake, (job, reason)) in wakes.iter().zip(expected) {
    assert!(wake.contains(job) && wake.contains(reason), "{wake}");
  }
  assert!(wakes[3].contains("one") && wakes[3].contains("two"), "{}", wakes[3]);
  for session in ["gone", "child", "one", "two"] {
    assert!(world.wakes(session).is_empty(), "{session}");
  }
  assert!(world.sent().is_empty());
}

#[tokio::test]
async fn an_archived_fallback_fails_the_run_until_it_reopens() {
  let mut world = World::new().await;
  world.idle("7001", ACCOUNT);
  let completion = &world.home.handles.tasks.completion;
  completion
    .archive_subtree(
      FALLBACK,
      Some("archive-fallback"),
      "archived",
      &[],
      &[],
      &ArchiveAuthority::Operator,
    )
    .await
    .unwrap();
  let state = world.home.features.config.get().unwrap().charliebot_home.join(STATE_FILE);
  let before = fs::read_to_string(&state).unwrap();
  let error = world.fire_now().await.unwrap_err();
  assert!(error.to_string().contains(FALLBACK), "{error}");
  // The position stays before the post, and nothing reached Slack.
  assert_eq!(fs::read_to_string(&state).unwrap(), before);
  assert!(world.wakes(FALLBACK).is_empty());
  assert!(world.sent().is_empty());

  completion.restore_chain(FALLBACK, "restore-fallback", "reopened").await.unwrap();
  world.fire_now().await.unwrap();
  assert_eq!(world.wakes(FALLBACK).len(), 1);
  world.fire_now().await.unwrap();
  assert_eq!(world.wakes(FALLBACK).len(), 1);
}

#[tokio::test]
async fn a_submitter_that_closes_during_link_lookup_wakes_the_fallback() {
  let mut world = World::new().await;
  world.submitter("trainer", &["7001"]).await;
  world.idle("7001", ACCOUNT);
  let pause = Arc::new(Barrier::new(2));
  world.slack.lock().unwrap().link_pause = Some(pause.clone());
  let close = async {
    pause.wait().await;
    let closed = json!({"id": "close-trainer", "type": "task_closed", "outcome": "completed"});
    world.home.features.store.persist_and_broadcast("trainer", closed).await.unwrap();
    pause.wait().await;
  };
  let (fired, ()) = tokio::join!(world.fire_now(), close);
  fired.unwrap();
  assert!(world.wakes("trainer").is_empty());
  let fallback = world.wakes(FALLBACK);
  assert_eq!(fallback.len(), 1);
  assert!(fallback[0].contains("its session is closed"), "{}", fallback[0]);
  assert!(world.sent().is_empty());
}

#[tokio::test]
async fn a_muted_idle_post_wakes_its_one_submitter_once() {
  let mut world = World::new().await;
  world.submitter("trainer", &["7001"]).await;
  // A longer id that starts the same is another job.
  world.submitter("other", &["70010"]).await;
  world.idle("7001", ACCOUNT);
  let log = world.fire_now().await.unwrap();
  assert!(log.ends_with("job #7001 on east-k8s: woke session trainer"), "{log}");
  assert_eq!(world.fire_now().await.unwrap(), "");
  assert_eq!(world.wakes("trainer").len(), 1);
  assert!(world.wakes("trainer")[0].contains("Job: #7001 on east-k8s"));
  assert!(world.wakes("other").is_empty());
  assert!(world.wakes(FALLBACK).is_empty());
  assert!(world.sent().is_empty());
}

#[tokio::test]
async fn a_failure_post_wakes_each_submitter_with_its_own_job() {
  let mut world = World::new().await;
  world.submitter("first", &["7001"]).await;
  world.submitter("second", &["7002"]).await;
  world.failed(&format!("<@{PERSON}>"), &["7001", "7002"]);
  world.fire_now().await.unwrap();
  for (session, own, other) in [("first", "#7001", "#7002"), ("second", "#7002", "#7001")] {
    let wakes = world.wakes(session);
    assert_eq!(wakes.len(), 1, "{session}");
    assert!(wakes[0].contains(own) && !wakes[0].contains(other), "{}", wakes[0]);
  }
  assert!(world.wakes(FALLBACK).is_empty());
  assert!(world.sent().is_empty());
}

#[tokio::test]
async fn a_failure_post_sends_the_jobs_it_does_not_list_to_the_fallback() {
  let mut world = World::new().await;
  world.submitter("trainer", &["7001"]).await;
  // The post counts two jobs; its thread lists one. The post is old enough that the list is final.
  world.failed_count(ACCOUNT, 2, &["7001"]);
  world.fire_now().await.unwrap();
  assert_eq!(world.wakes("trainer").len(), 1);
  let fallback = world.wakes(FALLBACK);
  assert_eq!(fallback.len(), 1);
  assert!(fallback[0].contains("not listed"), "{}", fallback[0]);
  assert!(world.sent().is_empty());
}

#[tokio::test]
async fn posts_that_need_no_handling_change_nothing() {
  let mut world = World::new().await;
  world.submitter("trainer", &["7001"]).await;
  // Posts that name another account.
  world.idle("7001", "kim.roe");
  world.failed("kim.roe", &["7001"]);
  // A post by another author.
  let other_author = world.idle("7001", ACCOUNT);
  world.slack.lock().unwrap().posts.last_mut().unwrap()["user"] = json!("U_SESSION");
  // Text that is not an alert shape.
  world.post(&format!("{ACCOUNT} see #7001 ({other_author})"));
  world.fire_now().await.unwrap();
  for session in ["trainer", FALLBACK] {
    assert!(world.wakes(session).is_empty(), "{session}");
  }
  assert!(world.sent().is_empty());
}

#[tokio::test]
async fn a_post_handled_again_after_a_lost_position_wakes_once() {
  let mut world = World::new().await;
  world.submitter("trainer", &["7001"]).await;
  world.idle("7001", ACCOUNT);
  world.idle("7002", ACCOUNT);
  let state = world.home.features.config.get().unwrap().charliebot_home.join(STATE_FILE);
  let before = fs::read_to_string(&state).unwrap();
  world.fire_now().await.unwrap();
  fs::write(&state, before).unwrap();
  world.fire_now().await.unwrap();
  assert_eq!(world.wakes("trainer").len(), 1);
  assert_eq!(world.wakes(FALLBACK).len(), 1);
  assert!(world.sent().is_empty());
}

#[tokio::test]
async fn a_failure_post_waits_for_its_job_list() {
  let mut world = World::new().await;
  world.submitter("trainer", &["7001"]).await;
  let ts = world.failed(ACCOUNT, &["7001"]);
  let list = world.slack.lock().unwrap().replies.remove(&ts).unwrap();
  let soon = Duration::from_secs(world.started + 60);
  assert_eq!(world.fire(soon).await.unwrap(), "");
  world.slack.lock().unwrap().replies.insert(ts, list);
  world.fire(soon).await.unwrap();
  assert_eq!(world.wakes("trainer").len(), 1);
}

fn rfc3339(at: SystemTime) -> String {
  DateTime::<Utc>::from(at).to_rfc3339()
}

/// A record time before every post the world makes: the posts sit about ten minutes in the past.
fn before_posts() -> SystemTime {
  SystemTime::now() - Duration::from_secs(700)
}

#[tokio::test]
async fn launch_and_trigger_records_name_the_session_the_submit_output_missed() {
  let mut world = World::new().await;
  // 7001: no run record names it; a trigger record names the run id.
  world.home.plain_session("watcher").await;
  world.trigger("watcher", "t1", before_posts(), "watch east-k8s-7001 ended", true);
  // 7002: a launch record names the job file; the warning's thread names the job.
  world.home.plain_session("runner").await;
  world.launch("runner", "l1", before_posts(), "bash $F/run.sh stars/train-x.star");
  world.idle("7001", ACCOUNT);
  let ts = world.idle("7002", ACCOUNT);
  world.job_card(&ts, "7002", "train-x");
  world.fire_now().await.unwrap();
  assert_eq!(world.wakes("watcher").len(), 1);
  assert!(world.wakes("watcher")[0].contains("#7001 on east-k8s"));
  assert_eq!(world.wakes("runner").len(), 1);
  assert!(world.wakes("runner")[0].contains("#7002 on east-k8s"));
  assert!(world.wakes(FALLBACK).is_empty());
  assert!(world.sent().is_empty());
}

#[tokio::test]
async fn two_sessions_whose_records_name_the_job_send_it_to_the_fallback() {
  let mut world = World::new().await;
  for session in ["one", "two"] {
    world.home.plain_session(session).await;
    world.launch(session, "l1", before_posts(), "bash stars/train-x.star");
  }
  let ts = world.idle("7002", ACCOUNT);
  world.job_card(&ts, "7002", "train-x");
  world.fire_now().await.unwrap();
  let fallback = world.wakes(FALLBACK);
  assert_eq!(fallback.len(), 1);
  assert!(fallback[0].contains("several sessions' records name it"), "{}", fallback[0]);
  assert!(fallback[0].contains("one") && fallback[0].contains("two"), "{}", fallback[0]);
  for session in ["one", "two"] {
    assert!(world.wakes(session).is_empty(), "{session}");
  }
  assert!(world.sent().is_empty());
}

#[tokio::test]
async fn a_record_written_after_the_alert_is_ignored() {
  let mut world = World::new().await;
  world.home.plain_session("late").await;
  // The record's own time is after the post's, though its file is new.
  world.launch(
    "late",
    "l1",
    SystemTime::now() - Duration::from_secs(60),
    "bash stars/train-x.star",
  );
  let ts = world.idle("7002", ACCOUNT);
  world.job_card(&ts, "7002", "train-x");
  world.fire_now().await.unwrap();
  assert!(world.wakes("late").is_empty());
  let fallback = world.wakes(FALLBACK);
  assert_eq!(fallback.len(), 1);
  assert!(fallback[0].contains("no session submitted it"), "{}", fallback[0]);
  assert!(world.sent().is_empty());
}

#[tokio::test]
async fn an_ended_worker_sends_the_job_to_its_open_parent() {
  let mut world = World::new().await;
  world.home.plain_session("manager").await;
  world.worker("worker1", "manager").await;
  world.worker("worker2", "manager").await;
  world.home.plain_session("other-manager").await;
  world.worker("worker3", "other-manager").await;
  world.launch("worker1", "l1", before_posts(), "bash stars/train-x.star");
  world.launch("worker2", "l1", before_posts(), "bash stars/train-y.star");
  world.launch("worker3", "l1", before_posts(), "bash stars/train-z.star");
  let store = &world.home.features.store;
  for (worker, outcome) in [("worker1", "completed"), ("worker2", "completed")] {
    store
      .persist_and_broadcast(
        worker,
        json!({"id": format!("close-{worker}"), "type": "task_closed", "outcome": outcome}),
      )
      .await
      .unwrap();
  }
  let ts1 = world.idle("7001", ACCOUNT);
  world.job_card(&ts1, "7001", "train-x");
  let ts2 = world.idle("7002", ACCOUNT);
  world.job_card(&ts2, "7002", "train-y");
  // worker3 still runs: it takes the wake itself.
  let ts3 = world.idle("7003", ACCOUNT);
  world.job_card(&ts3, "7003", "train-z");
  world.fire_now().await.unwrap();
  // worker1 and worker2 ended: their open parent takes each job in its own post's wake.
  let manager = world.wakes("manager");
  assert_eq!(manager.len(), 2, "{manager:?}");
  assert!(manager[0].contains("#7001 on east-k8s"), "{}", manager[0]);
  assert!(manager[1].contains("#7002 on east-k8s"), "{}", manager[1]);
  // worker3 is open: the wake path accepts a running worker.
  assert_eq!(world.wakes("worker3").len(), 1);
  assert!(world.wakes("worker3")[0].contains("#7003 on east-k8s"));
  assert!(world.wakes("other-manager").is_empty());
  for worker in ["worker1", "worker2"] {
    assert!(world.wakes(worker).is_empty(), "{worker}");
  }
  assert!(world.wakes(FALLBACK).is_empty());
  assert!(world.sent().is_empty());
}

#[tokio::test]
async fn an_ended_worker_with_a_closed_parent_goes_to_the_fallback() {
  let mut world = World::new().await;
  world.home.plain_session("manager").await;
  world.worker("worker1", "manager").await;
  world.launch("worker1", "l1", before_posts(), "bash stars/train-x.star");
  let store = &world.home.features.store;
  for session in ["worker1", "manager"] {
    store
      .persist_and_broadcast(
        session,
        json!({"id": format!("close-{session}"), "type": "task_closed", "outcome": "completed"}),
      )
      .await
      .unwrap();
  }
  let ts = world.idle("7001", ACCOUNT);
  world.job_card(&ts, "7001", "train-x");
  world.fire_now().await.unwrap();
  assert!(world.wakes("worker1").is_empty());
  assert!(world.wakes("manager").is_empty());
  let fallback = world.wakes(FALLBACK);
  assert_eq!(fallback.len(), 1);
  assert!(fallback[0].contains("its session is closed"), "{}", fallback[0]);
  assert!(fallback[0].contains("worker1") && fallback[0].contains("manager"), "{}", fallback[0]);
  assert!(world.sent().is_empty());
}

#[tokio::test]
async fn a_record_with_the_run_id_outranks_one_with_only_the_job_name() {
  let mut world = World::new().await;
  world.home.plain_session("by-id").await;
  world.home.plain_session("by-name").await;
  world.trigger("by-id", "t1", before_posts(), "watch east-k8s-7002 ended", false);
  world.launch("by-name", "l1", before_posts(), "bash stars/train-x.star");
  let ts = world.idle("7002", ACCOUNT);
  world.job_card(&ts, "7002", "train-x");
  world.fire_now().await.unwrap();
  assert_eq!(world.wakes("by-id").len(), 1);
  assert!(world.wakes("by-name").is_empty());
  assert!(world.wakes(FALLBACK).is_empty());
}

#[test]
fn each_raw_output_format_gives_the_printed_job_keys() {
  let keys = |line: &str| submit_output::job_keys(line.as_bytes());
  for line in [
    // A CLI's tool result, a relayed server event and an ACP update each carry the output as a JSON string.
    r#"{"type":"user","message":{"content":[{"type":"tool_result","content":"Run ID: east-k8s-12\nQueued"}]}}"#,
    r#"{"type":"session.next.tool.success","data":{"content":[{"text":"Run ID: east-k8s-12"}]}}"#,
    r#"{"method":"session/update","params":{"update":{"rawOutput":"run east-k8s-12 is in your queue."}}}"#,
    "Run ID: east-k8s-12",
  ] {
    assert_eq!(keys(line), ["east-k8s-12"], "{line}");
  }
  assert!(keys(r#"{"content":"Run ID: pending"}"#).is_empty());
  assert!(submit_output::names("east-k8s-12-0", "east-k8s-12"));
  assert!(!submit_output::names("east-k8s-123", "east-k8s-12"));
}

#[tokio::test]
async fn a_submit_split_over_two_reads_is_recorded_once_across_a_replay() {
  let world = World::new().await;
  world.home.plain_session("trainer").await;
  // The follow reads 64 KiB at a time: the printed key straddles the first boundary.
  let output = format!("{{\"content\":\"{}Run ID: east-k8s-7001\"}}\n", "x".repeat(64 * 1024 - 22));
  let raw = world.run_output("trainer", &output).await;
  world.follow("trainer", &raw).await;
  assert_eq!(world.output_keys("trainer"), ["east-k8s-7001"]);

  // A server that stopped before its cursor write reads the line again.
  let writes = inject_run_record_write_fault(&world.home.features.store, false, 1, 28);
  world.follow("trainer", &raw).await;
  assert_eq!(world.output_keys("trainer"), ["east-k8s-7001"]);
  drop(writes);
}

#[tokio::test]
async fn a_failed_record_write_leaves_the_follow_running() {
  let world = World::new().await;
  world.home.plain_session("trainer").await;
  let raw = world
    .run_output(
      "trainer",
      "{\"content\":\"Run ID: east-k8s-7001\"}\n{\"content\":\"Run ID: east-k8s-7002\"}\n",
    )
    .await;
  let fault = inject_run_record_write_fault(&world.home.features.store, false, 1, 28);
  world.follow("trainer", &raw).await;
  drop(fault);
  assert_eq!(world.output_keys("trainer"), ["east-k8s-7002"]);
}

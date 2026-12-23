//! The `model_switch` field of the bootstrap and usage answers, over events and run records as the product stores them.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;

use axum::extract::{Path as AxumPath, State};
use charliebot_store::metadata::TaskProfile;
use charliebot_store::run_records::{RUN_EVENTS_NAME, RunRecord};
use charliebot_store::{CreateTask, TaskCaller};
use serde_json::{Map, Value, json};

use super::session_usage;
use super::tests::bootstrap_body;
use crate::test_support::{answer, feature_context_with_auto};
use crate::{Handles, SessionRouteState};

const CONFIG: &str = "\
backends:
  options:
    - {id: opus, label: CC · Opus, type: synthetic, model: claude-opus-5-6, billing: subscription}
    - {id: opus-ext, label: CC · Opus · ext, type: synthetic, model: claude-opus-5-6, billing: subscription}
    - {id: swe, label: Devin · SWE, type: synthetic, model: swe-pro, billing: subscription}
    - {id: swe-ext, label: Devin · SWE · ext, type: synthetic, model: swe-pro, billing: subscription}
  pools:
    - id: auto
      label: Auto
      rule: priority
      members: [opus, opus-ext, swe, swe-ext]
";

struct Session {
  handles: Arc<Handles>,
  id: String,
}

impl Session {
  async fn new(handles: &Arc<Handles>, profile: TaskProfile, name: &str) -> Self {
    let request = CreateTask {
      request_id: name.to_string(),
      task_parent_id: None,
      profile,
      task: (profile == TaskProfile::Worker)
        .then(|| serde_json::from_value(json!({"goal": "do the work"})).unwrap()),
      name: Some(name.to_string()),
      backend: Some("auto".to_string()),
      group: None,
      session_id: None,
    };
    let store = &handles.features.store;
    let meta = store.create_task(request, TaskCaller::System, Map::new()).await.unwrap();
    Self { handles: Arc::clone(handles), id: meta.id }
  }

  async fn event(&self, minute: u32, mut event: Value) {
    event["timestamp"] = json!(at(minute));
    self.handles.features.store.append_chat_event(&self.id, event).await.unwrap();
  }

  async fn failover(&self, minute: u32, from: &str, to: &str) {
    let event = json!({"type": "quota_failover", "set": "auto", "from": from, "to": to});
    self.event(minute, event).await;
  }

  /// A started run on the option `backend`, as a turn start records it.
  async fn run(&self, minute: u32, backend: &str) {
    let store = &self.handles.features.store;
    let model = self
      .handles
      .features
      .config
      .get()
      .unwrap()
      .get_backend_option(backend)
      .unwrap()
      .model
      .clone();
    let kind =
      if store.read_metadata_fresh(&self.id).unwrap().unwrap().profile == TaskProfile::Worker {
        "work"
      } else {
        "manager_turn"
      };
    let run: RunRecord = serde_json::from_value(json!({"id": format!("run-{minute}"),
      "session_id": self.id, "kind": kind, "backend": backend, "model": model,
      "started_at": at(minute)}))
    .unwrap();
    let guard = store.control_lock().await;
    store.register_run_locked(&guard, &self.id, run, None).await.unwrap();
  }

  /// Writes a line into a run's own event log, where a worker's detector writes its notice.
  fn run_log(&self, run_minute: u32, minute: u32, mut event: Value) -> std::path::PathBuf {
    event["timestamp"] = json!(at(minute));
    let store = &self.handles.features.store;
    let path = store.run_dir(&self.id, &format!("run-{run_minute}")).join(RUN_EVENTS_NAME);
    let mut body = fs::read_to_string(&path).unwrap_or_default();
    body.push_str(&format!("{event}\n"));
    fs::write(&path, body).unwrap();
    path
  }

  async fn usage(&self) -> Value {
    let (status, body) = answer(
      session_usage(
        State(Arc::clone(&self.handles.features)),
        State(SessionRouteState(Arc::clone(&self.handles))),
        AxumPath(self.id.clone()),
      )
      .await,
    )
    .await;
    assert!(status.is_success(), "{body}");
    body["model_switch"].clone()
  }

  /// The field both answers carry, as the names it switches between, or `None` for no switch.
  async fn switch(&self) -> Option<(String, String)> {
    let usage = self.usage().await;
    let body = bootstrap_body(&self.handles, &self.id, false).await;
    let bootstrap: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(bootstrap["model_switch"], usage, "both answers carry the same field");
    (!usage.is_null()).then(|| {
      assert_eq!(usage["role"], "model_fallback_notice");
      (
        usage["configured_model"].as_str().unwrap().to_string(),
        usage["served_models"][0].as_str().unwrap().to_string(),
      )
    })
  }
}

fn at(minute: u32) -> String {
  format!("2030-01-01T{:02}:{:02}:00+00:00", minute / 60, minute % 60)
}

fn pair(from: &str, to: &str) -> Option<(String, String)> {
  Some((from.to_string(), to.to_string()))
}

/// The notice a Claude process's detector writes.
fn refusal(subagent: bool) -> Value {
  let mut notice = json!({"type": "model_fallback_notice", "backend": "opus",
    "configured_model": "claude-opus-5-6", "served_models": ["claude-opus-4-8"],
    "reason": "safeguard refusal"});
  if subagent {
    notice["subagent"] = json!(true);
  }
  notice
}

#[tokio::test]
async fn a_manager_s_switch_stays_until_a_later_turn_runs_on_another_model() {
  let (_home, handles) = feature_context_with_auto(CONFIG);

  let refused = Session::new(&handles, TaskProfile::Manager, "refused").await;
  refused.run(1, "opus").await;
  assert_eq!(refused.switch().await, None);
  refused.event(2, refusal(false)).await;
  assert_eq!(refused.switch().await, pair("claude-opus-5-6", "claude-opus-4-8"));
  refused.run(3, "opus").await;
  assert_eq!(refused.switch().await, None, "the next turn starts on the configured model");

  let pooled = Session::new(&handles, TaskProfile::Manager, "pooled").await;
  pooled.run(1, "opus").await;
  pooled.failover(2, "opus", "swe").await;
  pooled.run(3, "swe").await;
  assert_eq!(pooled.switch().await, pair("CC · Opus", "Devin · SWE"));
  pooled.failover(4, "swe", "swe-ext").await;
  pooled.run(5, "swe-ext").await;
  assert_eq!(pooled.switch().await, pair("CC · Opus", "Devin · SWE"), "another login of the model");
  pooled.failover(6, "swe-ext", "opus").await;
  pooled.run(7, "opus").await;
  assert_eq!(pooled.switch().await, pair("Devin · SWE · ext", "CC · Opus"));

  // The own backend is out and a default pool member answers: no event marks the return.
  let fallback = Session::new(&handles, TaskProfile::Manager, "fallback").await;
  let notice = json!({"type": "model_fallback_notice", "content": "Auto is out of quota.",
    "configured_model": "Auto", "served_models": ["Devin · SWE"]});
  fallback.event(1, notice).await;
  fallback.run(2, "swe").await;
  assert_eq!(fallback.switch().await, pair("Auto", "Devin · SWE"));
  fallback.run(3, "opus").await;
  assert_eq!(fallback.switch().await, None);
  fallback.run(4, "swe").await;
  assert_eq!(fallback.switch().await, None, "a switch that was left does not come back");
}

#[tokio::test]
async fn notices_that_switch_no_model_of_the_main_conversation_are_no_switch() {
  let (_home, handles) = feature_context_with_auto(CONFIG);
  let session = Session::new(&handles, TaskProfile::Manager, "quiet").await;
  session.event(1, refusal(true)).await;
  session.failover(2, "opus", "opus-ext").await;
  let login = json!({"type": "model_fallback_notice", "content": "CC · Opus is out.",
    "configured_model": "CC · Opus", "served_models": ["CC · Opus · ext"]});
  session.event(3, login).await;
  let waiting = json!({"type": "model_fallback_notice", "content": "All out. This message waits."});
  session.event(4, waiting).await;
  assert_eq!(session.switch().await, None);
}

#[tokio::test]
async fn a_switch_older_than_the_first_page_is_in_both_answers_and_a_repeat_reads_no_log() {
  let (_home, handles) = feature_context_with_auto(CONFIG);
  let session = Session::new(&handles, TaskProfile::Manager, "long").await;
  session.failover(1, "opus", "swe").await;
  // More messages than the first page holds (`BOOTSTRAP_MESSAGE_LIMIT`).
  for minute in 2..62 {
    session.event(minute, json!({"type": "user", "content": format!("message {minute}")})).await;
  }
  assert_eq!(session.switch().await, pair("CC · Opus", "Devin · SWE"));

  let store = &handles.features.store;
  let log = store.chat_events_path(&session.id);
  fs::set_permissions(&log, fs::Permissions::from_mode(0o000)).unwrap();
  let walks = store.history_fact_walk_count();
  assert!(!session.usage().await.is_null());
  assert_eq!(store.history_fact_walk_count(), walks);
  fs::set_permissions(&log, fs::Permissions::from_mode(0o600)).unwrap();
}

#[tokio::test]
async fn a_worker_s_switches_come_from_its_session_log_and_its_runs_logs() {
  let (_home, handles) = feature_context_with_auto(CONFIG);
  let pooled = Session::new(&handles, TaskProfile::Worker, "pooled-worker").await;
  pooled.run(1, "opus").await;
  pooled.failover(2, "opus", "swe").await;
  pooled.run(3, "swe").await;
  assert_eq!(pooled.switch().await, pair("CC · Opus", "Devin · SWE"));
  pooled.run(4, "opus").await;
  assert_eq!(pooled.switch().await, None);

  let refused = Session::new(&handles, TaskProfile::Worker, "refused-worker").await;
  refused.run(1, "opus").await;
  refused.run_log(1, 2, refusal(true));
  assert_eq!(refused.switch().await, None);
  let log = refused.run_log(1, 3, refusal(false));
  assert_eq!(refused.switch().await, pair("claude-opus-5-6", "claude-opus-4-8"));
  // A repeat answer does not open the run's log again.
  fs::set_permissions(&log, fs::Permissions::from_mode(0o000)).unwrap();
  assert!(!refused.usage().await.is_null());
  fs::set_permissions(&log, fs::Permissions::from_mode(0o600)).unwrap();
  refused.run(4, "opus").await;
  assert_eq!(refused.switch().await, None);
}

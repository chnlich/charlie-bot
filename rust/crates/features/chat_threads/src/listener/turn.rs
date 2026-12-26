//! The session listener's turn rule: whether a run is read-only.
//!
//! A run is read-only when its current inputs carry a chat message from a person other than the operator. A chat message
//! is a platform block of the stored event; a block with a bot marker is a bot's, a block with the operator's sender is
//! the operator's, and any other block is a person's. Every other run is a full turn: a web message, a scheduled trigger,
//! a child report, an agent message, and a bot's post, whatever the thread history holds. The rule reads only the run's
//! input events, so it scans no history and reads no platform live.

use std::sync::Arc;

use anyhow::{Context, Result};
use charliebot_core::event_types::SENDER_USER_ID;
use charliebot_services::FeatureContext;
use charliebot_services::hooks::ColleagueGate;
use charliebot_services::listener::ListenerPlatform;
use futures_util::future::BoxFuture;
use serde_json::Value;

use crate::listener::arrival::BOT_ID;
use crate::thread_event::ThreadEventData;

/// Whether the chat message `block` stores on `platform` is a person's message: neither a bot's nor the operator's. A
/// block with no sender and no bot marker is a person's.
fn is_person_message(platform: &dyn ListenerPlatform, block: &Value) -> Result<bool> {
  if block.get(BOT_ID).is_some_and(|bot| !bot.is_null()) {
    return Ok(false);
  }
  let Some(sender) = block.get(SENDER_USER_ID).and_then(Value::as_str) else {
    return Ok(true);
  };
  Ok(!platform.is_operator(sender)?)
}

/// The stored event with id `event_id`, found by a walk that parses only the stored lines that name that id.
fn stored_event(
  features: &FeatureContext,
  session_id: &str,
  event_id: &str,
) -> Result<Option<Value>> {
  let needle = serde_json::to_string(event_id)?;
  let event =
    features.store.visit_stored_events_from_end(session_id, needle.as_bytes(), |event| {
      let value = event.event_value();
      (value.get("id").and_then(Value::as_str) == Some(event_id)).then_some(value)
    })?;
  Ok(event)
}

/// Whether run `run_id` of `session_id` is read-only: one of its input events is a person's chat message on a listened
/// platform.
pub async fn is_read_only(
  features: &FeatureContext,
  session_id: &str,
  run_id: &str,
) -> Result<bool> {
  let run =
    features.store.read_run_sync(session_id, run_id)?.context("the run record is missing")?;
  let platforms: Vec<(&'static str, Arc<dyn ListenerPlatform>)> =
    features.hooks.listener_platforms().collect();
  for input in &run.input_event_ids {
    let event = stored_event(features, session_id, input)?.with_context(|| {
      format!("run {run_id} claims input {input}, which session {session_id} does not hold")
    })?;
    for (name, platform) in &platforms {
      let Some(block) = event.get(*name).filter(|block| block.is_object()) else {
        continue;
      };
      if is_person_message(platform.as_ref(), block)? {
        return Ok(true);
      }
    }
  }
  Ok(false)
}

/// The session listener's colleague gate: the turn rule, applied to every platform's inputs.
pub(crate) struct ListenerTurnGate;

impl ColleagueGate for ListenerTurnGate {
  fn run_read_only<'a>(
    &'a self,
    features: &'a FeatureContext,
    session_id: &'a str,
    run_id: &'a str,
  ) -> BoxFuture<'a, bool> {
    Box::pin(async move {
      match is_read_only(features, session_id, run_id).await {
        Ok(read_only) => read_only,
        Err(error) => {
          tracing::error!(
            event = "listener_turn_check_failed",
            session = session_id,
            run = run_id,
            error = %format!("{error:#}"),
          );
          true
        }
      }
    })
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use charliebot_agents::backend_pool::build_pool;
  use charliebot_core::event_types;
  use charliebot_services::listener::{ListenerPlace, ListenerPlatform, ResolvedPlace};
  use charliebot_services::{FeatureContext, Late, RuntimeHooks, test_home};
  use charliebot_session_api::build_handles;
  use charliebot_store::metadata::{TaskApprover, TaskProfile, TaskSpec};
  use charliebot_store::{CreateTask, TaskCaller};
  use futures_util::future::BoxFuture;
  use serde_json::{Map, Value, json};
  use tempfile::TempDir;

  use super::*;
  use crate::listener::place::{split_key, str_field};

  const OPERATOR: &str = "U_OPERATOR";
  const COLLEAGUE: &str = "U_COLLEAGUE";
  const ACCESS_KEY: &str = "synthetic-access-key";
  const SESSION: &str = "turn-session";
  const CHANNEL: &str = "C";
  const THREAD_A: &str = "A";

  /// A stand-in chat platform under the block name `turnchat`, whose operator is `OPERATOR`.
  struct TurnChat;

  static TURN_CHAT_PLACE: ListenerPlace = ListenerPlace {
    key_of: thread_key,
    channel_key_of: no_place,
    thread_of: thread_field,
    origin_of_key: thread_origin,
    thread_origin_in_channel: no_thread_origin,
  };

  /// The fixture's channel place names no channel key.
  fn no_place(_origin: &Value) -> Option<String> {
    None
  }

  /// The thread a block names in its `thread` field.
  fn thread_field(block: &Value) -> Option<String> {
    str_field(block, "thread")
  }

  /// The listener key of the thread `origin` names: the channel and the thread id, joined by `-`.
  fn thread_key(origin: &Value) -> Option<String> {
    str_field(origin, "thread").map(|thread| format!("{CHANNEL}-{thread}"))
  }

  /// The thread origin that a listener key names. A whole-channel key has one part, so it names no thread.
  fn thread_origin(key: &str) -> Option<Value> {
    split_key(key, 2).map(|parts| json!({"thread": parts[1]}))
  }

  fn no_thread_origin(_key: &str, _thread: &str) -> Option<Value> {
    None
  }

  impl ListenerPlatform for TurnChat {
    fn place(&self) -> &'static ListenerPlace {
      &TURN_CHAT_PLACE
    }

    fn origin_field(&self) -> &'static str {
      "turnchat_origin"
    }

    fn resolve_link<'a>(
      &'a self,
      _link: &'a str,
    ) -> BoxFuture<'a, Option<anyhow::Result<ResolvedPlace>>> {
      Box::pin(async { None })
    }

    fn wake_prefix(&self) -> &'static str {
      "turnchat-follow"
    }

    fn wake_label(&self) -> String {
      "turnchat-follow".to_string()
    }

    fn session_reopened<'a>(
      &'a self,
      _session_id: &'a str,
      _request_id: &'a str,
    ) -> BoxFuture<'a, anyhow::Result<()>> {
      Box::pin(async { Ok(()) })
    }

    fn is_operator(&self, sender: &str) -> anyhow::Result<bool> {
      Ok(sender == OPERATOR)
    }
  }

  /// A synthetic home with a task node for the session, so a run record can be launched over it.
  struct Home {
    _dir: TempDir,
    features: Arc<FeatureContext>,
  }

  impl Home {
    async fn new() -> Self {
      let dir = tempfile::tempdir().expect("temporary home");
      std::fs::write(
        dir.path().join("credentials.yaml"),
        format!("charliebot:\n  access_key: {ACCESS_KEY}\n"),
      )
      .expect("credentials file");
      let late_tasks = Late::default();
      let mut registry = RuntimeHooks::new();
      registry
        .install_package("runtime.tasks", |hooks| charliebot_tasks::register(hooks, &late_tasks))
        .expect("the task slots register");
      registry
        .listener_platform("turnchat", Arc::new(TurnChat))
        .expect("the turnchat listener registers once");
      registry
        .set_colleague_gate(Arc::new(ListenerTurnGate))
        .expect("the colleague gate installs once");
      let features = test_home::features_over(dir.path(), Arc::new(registry));
      let pool = build_pool(dir.path(), Arc::clone(&features.hooks), false);
      let handles = build_handles(Arc::clone(&features), pool);
      late_tasks.set(Arc::clone(&handles.tasks));
      add_task_node(&features).await;
      Self { _dir: dir, features }
    }

    /// Store `events` in the session, then write run `run_id` over the input ids `inputs`.
    async fn launch_run(&self, run_id: &str, events: Vec<Value>, inputs: &[&str]) {
      for event in events {
        self.features.store.append_chat_event(SESSION, event).await.expect("the event appends");
      }
      let run_path = self.features.store.run_metadata_path(SESSION, run_id);
      std::fs::create_dir_all(run_path.parent().expect("a run directory has a parent"))
        .expect("the run directory");
      let record = json!({
        "id": run_id,
        "session_id": SESSION,
        "kind": "manager_turn",
        "pid": 424242,
        "pid_start": "1",
        "input_event_ids": inputs,
      });
      std::fs::write(&run_path, record.to_string()).expect("the run record");
    }
  }

  async fn add_task_node(features: &FeatureContext) {
    features
      .store
      .create_task(
        CreateTask {
          request_id: format!("create-{SESSION}"),
          task_parent_id: None,
          profile: TaskProfile::Manager,
          task: Some(TaskSpec {
            goal: "Synthetic listener turn task".to_string(),
            repo_path: None,
            base_branch: None,
            task_type: None,
            keep_worktree: false,
            cold_read: None,
            approver: TaskApprover::User,
            improve_host: None,
            needs_images: false,
            force_push_branch: None,
          }),
          name: Some("Synthetic listener turn task".to_string()),
          backend: Some("synthetic".to_string()),
          group: None,
          session_id: Some(SESSION.to_string()),
        },
        TaskCaller::Operator,
        Map::new(),
      )
      .await
      .expect("the synthetic task node is created");
  }

  /// The operator's `@` mention in thread `thread`.
  fn operator_mention(id: &str, thread: &str) -> Value {
    json!({"id": id, "type": "agent_message",
      "turnchat": {"message_id": id, "thread": thread, "sender_user_id": OPERATOR}})
  }

  /// A message from `sender` in thread `thread`.
  fn sent_by(id: &str, thread: &str, sender: &str) -> Value {
    json!({"id": id, "type": "agent_message",
      "turnchat": {"message_id": id, "thread": thread, "sender_user_id": sender}})
  }

  /// A bot's post in thread `thread`: its block carries the bot marker and names no sender.
  fn bot_post(id: &str, thread: &str) -> Value {
    json!({"id": id, "type": "agent_message",
      "turnchat": {"message_id": id, "thread": thread, "bot_id": "B_ALERT"}})
  }

  /// A message in thread `thread` with neither a sender nor a bot marker.
  fn unmarked_post(id: &str, thread: &str) -> Value {
    json!({"id": id, "type": "agent_message", "turnchat": {"message_id": id, "thread": thread}})
  }

  fn web_message(id: &str) -> Value {
    json!({"id": id, "type": event_types::USER, "content": "status?"})
  }

  fn scheduled_trigger(id: &str) -> Value {
    json!({"id": id, "type": event_types::SCHEDULED_TRIGGER, "content": "wake"})
  }

  /// One input of each kind that no platform sends, with the kind's name: a scheduled trigger, a child report, and an
  /// agent's message that carries no platform block.
  fn non_chat_inputs(id: &str) -> [(&'static str, Value); 3] {
    [
      ("scheduled trigger", scheduled_trigger(id)),
      ("child report", json!({"id": id, "type": event_types::CHILD_REPORT, "content": "report"})),
      ("agent message", json!({"id": id, "type": event_types::AGENT_MESSAGE, "content": "note"})),
    ]
  }

  #[tokio::test]
  async fn a_colleagues_message_in_the_current_inputs_makes_the_run_read_only() {
    let home = Home::new().await;
    home
      .launch_run(
        "run-colleague",
        vec![sent_by("evt-colleague", THREAD_A, COLLEAGUE)],
        &["evt-colleague"],
      )
      .await;

    assert!(is_read_only(&home.features, SESSION, "run-colleague").await.expect("the turn reads"));
  }

  #[tokio::test]
  async fn a_web_message_merged_with_a_colleagues_message_makes_the_run_read_only() {
    let home = Home::new().await;
    let events = vec![web_message("evt-web"), sent_by("evt-colleague", THREAD_A, COLLEAGUE)];
    home.launch_run("run-merged", events, &["evt-web", "evt-colleague"]).await;

    assert!(is_read_only(&home.features, SESSION, "run-merged").await.expect("the turn reads"));
  }

  #[tokio::test]
  async fn a_chat_message_with_neither_a_sender_nor_a_bot_marker_makes_the_run_read_only() {
    let home = Home::new().await;
    home
      .launch_run("run-unmarked", vec![unmarked_post("evt-unmarked", THREAD_A)], &["evt-unmarked"])
      .await;

    assert!(is_read_only(&home.features, SESSION, "run-unmarked").await.expect("the turn reads"));
  }

  #[tokio::test]
  async fn an_operators_mention_and_web_message_make_a_full_turn() {
    let home = Home::new().await;
    let events = vec![operator_mention("evt-mention", THREAD_A), web_message("evt-web")];
    home.launch_run("run-operator", events, &["evt-mention", "evt-web"]).await;

    assert!(!is_read_only(&home.features, SESSION, "run-operator").await.expect("the turn reads"));
  }

  #[tokio::test]
  async fn a_bot_post_is_a_full_turn_even_in_a_thread_a_colleague_wrote_in() {
    let home = Home::new().await;
    let events =
      vec![sent_by("evt-colleague", THREAD_A, COLLEAGUE), bot_post("evt-alert", THREAD_A)];
    home.launch_run("run-alert", events, &["evt-alert"]).await;

    assert!(!is_read_only(&home.features, SESSION, "run-alert").await.expect("the turn reads"));
  }

  #[tokio::test]
  async fn a_non_chat_input_is_a_full_turn_when_the_stored_history_holds_a_colleagues_message() {
    for (kind, input) in non_chat_inputs("evt-input") {
      let home = Home::new().await;
      let events = vec![sent_by("evt-colleague", THREAD_A, COLLEAGUE), input];
      home.launch_run("run-non-chat", events, &["evt-input"]).await;

      assert!(
        !is_read_only(&home.features, SESSION, "run-non-chat").await.expect("the turn reads"),
        "a {kind} wake is a full turn, whatever the history holds"
      );
    }
  }

  #[tokio::test]
  async fn a_run_that_does_not_claim_a_colleagues_message_is_a_full_turn() {
    let home = Home::new().await;
    let events = vec![sent_by("evt-colleague", THREAD_A, COLLEAGUE), web_message("evt-web")];
    home.launch_run("run-unclaimed", events, &["evt-web"]).await;

    assert!(!is_read_only(&home.features, SESSION, "run-unclaimed").await.expect("the turn reads"));
  }
}

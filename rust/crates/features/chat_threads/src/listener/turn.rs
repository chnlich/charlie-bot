//! The session listener's turn rule: whether a run is read-only.
//!
//! A run is read-only when a chat message it claims comes from a person other than the operator, or when it claims a
//! bot's post in a thread that holds a stored message from such a person. A stored block carrying `bot_id` is a bot's
//! message; a block with neither that marker nor the operator's sender is a person's. The rule reads the stored events
//! on every platform: no platform is read live, and the session's origin plays no part. A run that claims no chat
//! message (a web message, a scheduled trigger, a child report) is not read-only.

use std::sync::Arc;

use anyhow::{Context, Result};
use charliebot_registry::FeatureContext;
use charliebot_registry::caller::CallerIdentity;
use charliebot_registry::colleague_gate::ColleagueGate;
use charliebot_registry::listener::{ListenerPlatform, listener_platforms};
use futures_util::future::BoxFuture;
use serde_json::Value;

use crate::listener::arrival::{BOT_ID, SENDER_USER_ID};
use crate::thread_entry::ThreadEventData;

/// The refusal detail of an agent-work request that a read-only run makes.
pub const READ_ONLY_REFUSAL: &str =
  "refused: this run's input includes a chat message the operator did not send, so the run is read-only";

/// Who wrote a stored chat message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Author {
  /// The operator's account on the platform.
  Operator,
  /// A bot: the block carries a bot marker, whatever sender it names.
  Bot,
  /// A person other than the operator: a block with another sender, or with neither a sender nor a bot marker.
  Person,
}

/// The author of the chat message that `block` stores on `platform`.
fn author_of(features: &FeatureContext, platform: &dyn ListenerPlatform, block: &Value) -> Result<Author> {
  if block.get(BOT_ID).is_some_and(|bot| !bot.is_null()) {
    return Ok(Author::Bot);
  }
  let Some(sender) = block.get(SENDER_USER_ID).and_then(Value::as_str) else {
    return Ok(Author::Person);
  };
  if platform.is_operator(features, sender)? { Ok(Author::Operator) } else { Ok(Author::Person) }
}

/// The thread that the chat message `block` stores on `platform` belongs to: the thread id the block names, if any.
fn thread_of(platform: &dyn ListenerPlatform, block: &Value) -> Option<String> {
  (platform.place().thread_of)(block)
}

/// Whether a stored message of `platform` (block name `name`) in thread `thread` is a person's, not the operator's.
fn thread_has_person(
  features: &FeatureContext,
  platform: &dyn ListenerPlatform,
  name: &str,
  events: &[Value],
  thread: &str,
) -> Result<bool> {
  for event in events {
    let Some(block) = event.get(name).filter(|block| block.is_object()) else {
      continue;
    };
    let in_thread = thread_of(platform, block).as_deref() == Some(thread);
    if in_thread && author_of(features, platform, block)? == Author::Person {
      return Ok(true);
    }
  }
  Ok(false)
}

/// Whether run `run_id` of `session_id` is read-only. A person's message among the run's chat inputs makes it
/// read-only; so does a bot's post among them when a stored message of that post's thread is a person's. Other inputs
/// leave the run a full turn.
pub async fn is_read_only(features: &FeatureContext, session_id: &str, run_id: &str) -> Result<bool> {
  let run = features.store.read_run_sync(session_id, run_id)?.context("the run record is missing")?;
  let events: Vec<Value> =
    features.store.load_all_facts_view_sync(session_id)?.iter().map(|event| event.event_value()).collect();
  let platforms: Vec<(&'static str, Arc<dyn ListenerPlatform>)> = listener_platforms().collect();
  for input in &run.input_event_ids {
    let event = events
      .iter()
      .find(|event| event.get("id").and_then(Value::as_str) == Some(input.as_str()))
      .with_context(|| format!("run {run_id} claims input {input}, which session {session_id} does not hold"))?;
    for (name, platform) in &platforms {
      let Some(block) = event.get(*name).filter(|block| block.is_object()) else {
        continue;
      };
      match author_of(features, platform.as_ref(), block)? {
        Author::Operator => {}
        Author::Person => return Ok(true),
        Author::Bot => {
          let thread = thread_of(platform.as_ref(), block)
            .with_context(|| format!("input {input} is a {name} bot post that names no thread"))?;
          if thread_has_person(features, platform.as_ref(), name, &events, &thread)? {
            return Ok(true);
          }
        }
      }
    }
  }
  Ok(false)
}

/// The session listener's colleague gate: the turn rule, applied to every platform's inputs.
struct ListenerTurnGate;

impl ColleagueGate for ListenerTurnGate {
  fn refuse_agent_work<'a>(
    &'a self,
    features: &'a FeatureContext,
    caller: &'a CallerIdentity,
  ) -> BoxFuture<'a, Option<&'static str>> {
    Box::pin(async move {
      let CallerIdentity::Agent { claims } = caller else {
        return None;
      };
      match is_read_only(features, &claims.session_id, &claims.run_id).await {
        Ok(true) => Some(READ_ONLY_REFUSAL),
        Ok(false) => None,
        Err(error) => {
          tracing::error!(
            event = "listener_turn_check_failed",
            session = %claims.session_id,
            run = %claims.run_id,
            error = %format!("{error:#}"),
          );
          Some(READ_ONLY_REFUSAL)
        }
      }
    })
  }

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

/// The startup step that registers the session listener's colleague gate.
pub fn gate_step(features: Arc<FeatureContext>) -> BoxFuture<'static, anyhow::Result<()>> {
  Box::pin(async move {
    let gate: Arc<dyn ColleagueGate> = Arc::new(ListenerTurnGate);
    features.startup.insert(gate)?;
    Ok(())
  })
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use charliebot_core::credentials::load_credentials;
  use charliebot_core::event_types;
  use charliebot_core::hot_reload::HotReload;
  use charliebot_core::run_token::{RunTokenClaims, sign_run_token};
  use charliebot_registry::caller::CallerIdentity;
  use charliebot_registry::listener::{ListenerPlace, ListenerPlatform, ResolvedPlace, register_platform};
  use charliebot_registry::store_hooks::store_hooks;
  use charliebot_registry::{FeatureContext, Registry, StartupState};
  use charliebot_store::metadata::{TaskApprover, TaskProfile, TaskSpec};
  use charliebot_store::{ChatEvent, CreateTask, Store, TaskCaller};
  use charliebot_tasks::completion::TaskCompletion;
  use charliebot_tasks::turn_merge;
  use futures_util::future::BoxFuture;
  use serde_json::{Map, Value, json};
  use tower::ServiceExt;

  use super::*;
  use crate::listener::place::str_field;

  const OPERATOR: &str = "U_OPERATOR";
  const COLLEAGUE: &str = "U_COLLEAGUE";
  const ACCESS_KEY: &str = "synthetic-access-key";
  const SESSION: &str = "turn-session";

  /// A stand-in chat platform under the block name `turnchat`, whose operator is `OPERATOR`.
  struct TurnChat;

  static TURN_CHAT_PLACE: ListenerPlace =
    ListenerPlace { key_of: no_place, thread_of: thread_field, origin_of_key: no_origin };

  /// The thread a block names in its `thread` field.
  fn thread_field(block: &Value) -> Option<String> {
    str_field(block, "thread")
  }

  fn no_place(_origin: &Value) -> Option<String> {
    None
  }

  fn no_origin(_key: &str) -> Option<Value> {
    None
  }

  impl ListenerPlatform for TurnChat {
    fn place(&self) -> &'static ListenerPlace {
      &TURN_CHAT_PLACE
    }

    fn origin_field(&self) -> &'static str {
      "turnchat_origin"
    }

    fn watermark_field(&self) -> &'static str {
      "turnchat_watermark"
    }

    fn resolve_link<'a>(
      &'a self,
      _features: &'a FeatureContext,
      _link: &'a str,
    ) -> BoxFuture<'a, Option<anyhow::Result<ResolvedPlace>>> {
      Box::pin(async { None })
    }

    fn wake_prefix(&self) -> &'static str {
      "turnchat-follow"
    }

    fn wake_label(&self, floor: &str) -> String {
      format!("turnchat-follow floor={floor}")
    }

    fn is_operator(&self, _features: &FeatureContext, sender: &str) -> anyhow::Result<bool> {
      Ok(sender == OPERATOR)
    }
  }

  /// A synthetic home with a task node for the session, so a run record can be launched over it.
  struct Home {
    _dir: tempfile::TempDir,
    features: Arc<FeatureContext>,
  }

  impl Home {
    async fn new() -> Self {
      let dir = tempfile::tempdir().expect("temporary home");
      std::fs::write(dir.path().join("credentials.yaml"), format!("charliebot:\n  access_key: {ACCESS_KEY}\n"))
        .expect("credentials file");
      let mut registry = Registry::new();
      registry.register_package("runtime.tasks", charliebot_tasks::register).expect("the task slots register");
      let registry = Arc::new(registry);
      register_platform("turnchat", Arc::new(TurnChat));
      let config_value = registry.load_config(dir.path()).expect("test config");
      let store = Arc::new(
        Store::new(config_value.clone(), registry.metadata_slots(), store_hooks(Arc::clone(&registry)))
          .expect("test store"),
      );
      let config_registry = Arc::clone(&registry);
      let config_home = dir.path().to_path_buf();
      let config = Arc::new(HotReload::new(
        config_value.config_file(),
        "turn_test_config_reload_failed",
        Box::new(move || config_registry.load_config(&config_home)),
      ));
      let credential_home = dir.path().to_path_buf();
      let credentials = Arc::new(HotReload::new(
        dir.path().join("credentials.yaml"),
        "turn_test_credentials_reload_failed",
        Box::new(move || load_credentials(&credential_home)),
      ));
      let features =
        Arc::new(FeatureContext { config, credentials, store, registry, startup: Arc::new(StartupState::default()) });
      features.startup.insert(TaskCompletion::new(Arc::clone(&features))).expect("one completion enters startup state");
      features.startup.insert(Arc::new(ListenerTurnGate) as Arc<dyn ColleagueGate>).expect("the gate inserts once");
      add_task_node(&features).await;
      Self { _dir: dir, features }
    }

    /// Store `events` in the session, then launch run `run_id` over the input ids `inputs`. Returns the run's caller.
    async fn launch_run(&self, run_id: &str, events: Vec<Value>, inputs: &[&str]) -> CallerIdentity {
      for event in events {
        self.features.store.append_chat_event(SESSION, event).await.expect("the event appends");
      }
      let run_path = self.features.store.run_metadata_path(SESSION, run_id);
      std::fs::create_dir_all(run_path.parent().expect("a run directory has a parent")).expect("the run directory");
      let record = json!({
        "id": run_id,
        "session_id": SESSION,
        "kind": "manager_turn",
        "pid": 424242,
        "pid_start": "1",
        "input_event_ids": inputs,
      });
      std::fs::write(&run_path, record.to_string()).expect("the run record");
      CallerIdentity::Agent {
        claims: RunTokenClaims {
          session_id: SESSION.to_string(),
          run_id: run_id.to_string(),
          agent: "synthetic".to_string(),
        },
      }
    }

    async fn refused(&self, caller: &CallerIdentity) -> bool {
      charliebot_registry::colleague_gate::refuse_colleague_work(&self.features, caller).await.is_some()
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

  #[tokio::test]
  async fn a_bot_batch_in_a_thread_no_person_wrote_in_is_a_full_turn_that_may_delegate() {
    let home = Home::new().await;
    let events = vec![bot_post("evt-alert-1", "A"), bot_post("evt-alert-2", "A")];
    let caller = home.launch_run("run-alert", events, &["evt-alert-1", "evt-alert-2"]).await;

    assert!(!home.refused(&caller).await);
    assert!(!is_read_only(&home.features, SESSION, "run-alert").await.expect("the turn reads"));
  }

  #[tokio::test]
  async fn a_bot_post_in_a_thread_a_colleague_wrote_in_makes_the_run_read_only() {
    let home = Home::new().await;
    let events = vec![sent_by("evt-colleague", "A", COLLEAGUE), bot_post("evt-alert", "A")];
    let caller = home.launch_run("run-alert-thread", events, &["evt-alert"]).await;

    assert!(home.refused(&caller).await);
    assert!(is_read_only(&home.features, SESSION, "run-alert-thread").await.expect("the turn reads"));
  }

  #[tokio::test]
  async fn a_bot_post_is_a_full_turn_when_a_colleague_wrote_in_another_thread() {
    let home = Home::new().await;
    let events = vec![sent_by("evt-colleague", "A", COLLEAGUE), bot_post("evt-alert", "B")];
    let caller = home.launch_run("run-whole-channel", events, &["evt-alert"]).await;

    assert!(!home.refused(&caller).await, "the colleague's thread A does not make thread B's post read-only");
  }

  #[tokio::test]
  async fn a_run_with_only_the_operators_mention_may_delegate() {
    let home = Home::new().await;
    let caller = home.launch_run("run-mention", vec![operator_mention("evt-mention", "A")], &["evt-mention"]).await;

    assert!(!home.refused(&caller).await);
    assert!(!is_read_only(&home.features, SESSION, "run-mention").await.expect("the turn reads"));
  }

  #[tokio::test]
  async fn a_run_with_only_the_operators_web_message_may_delegate() {
    let home = Home::new().await;
    let caller = home.launch_run("run-web", vec![web_message("evt-web")], &["evt-web"]).await;

    assert!(!home.refused(&caller).await);
  }

  #[tokio::test]
  async fn an_operator_mention_claimed_with_a_bot_post_is_a_full_turn_when_no_person_wrote_in_its_thread() {
    let home = Home::new().await;
    let events = vec![operator_mention("evt-mention", "A"), bot_post("evt-alert", "A")];
    let caller = home.launch_run("run-mixed", events, &["evt-mention", "evt-alert"]).await;

    assert!(!home.refused(&caller).await);
  }

  #[tokio::test]
  async fn a_colleagues_message_makes_the_run_read_only() {
    let home = Home::new().await;
    let events = vec![sent_by("evt-colleague", "A", COLLEAGUE)];
    let caller = home.launch_run("run-colleague", events, &["evt-colleague"]).await;

    assert!(home.refused(&caller).await);
  }

  #[tokio::test]
  async fn a_claimed_post_with_neither_a_sender_nor_a_bot_marker_makes_the_run_read_only() {
    let home = Home::new().await;
    let caller = home.launch_run("run-unmarked", vec![unmarked_post("evt-unmarked", "A")], &["evt-unmarked"]).await;

    assert!(home.refused(&caller).await);
    assert!(is_read_only(&home.features, SESSION, "run-unmarked").await.expect("the turn reads"));
  }

  #[tokio::test]
  async fn a_run_with_no_platform_input_is_not_read_only() {
    let home = Home::new().await;
    let trigger = json!({"id": "evt-schedule", "type": event_types::SCHEDULED_TRIGGER, "content": "wake"});
    let caller = home.launch_run("run-schedule", vec![trigger], &["evt-schedule"]).await;

    assert!(!home.refused(&caller).await);
  }

  #[tokio::test]
  async fn a_web_message_merged_into_a_bot_batch_turn_joins_it_and_that_turn_may_delegate() {
    let home = Home::new().await;
    let web = web_message("evt-web-during-run");
    assert!(turn_merge::joins_running_turn(&ChatEvent::from_value(&web)));
    let caller =
      home.launch_run("run-batch", vec![bot_post("evt-alert", "A"), web], &["evt-alert", "evt-web-during-run"]).await;

    assert!(!home.refused(&caller).await, "the merged web message shares the batch turn, a full turn with no person");
  }

  #[tokio::test]
  async fn an_operator_mention_during_a_bot_batch_waits_for_the_next_turn() {
    let home = Home::new().await;
    let mention = operator_mention("evt-mention", "A");
    let batch = home.launch_run("run-batch", vec![bot_post("evt-alert", "A"), mention.clone()], &["evt-alert"]).await;

    assert!(
      !turn_merge::joins_running_turn(&ChatEvent::from_value(&mention)),
      "the mention is not delivered into the running batch"
    );
    assert!(!home.refused(&batch).await, "the running batch is a full turn: no person wrote in its thread");
    let next = home.launch_run("run-next", vec![], &["evt-mention"]).await;
    assert!(!home.refused(&next).await, "the next turn claims the mention alone and may delegate");
  }

  /// The body of a `charliebot delegate` request from the run that `caller` names.
  async fn delegate_response(home: &Home, caller: &CallerIdentity) -> axum::http::Response<axum::body::Body> {
    let CallerIdentity::Agent { claims } = caller else {
      panic!("a launched run calls as an agent");
    };
    let token = sign_run_token(claims, ACCESS_KEY).expect("run token");
    let body = json!({"session_id": SESSION, "description": "synthetic delegation"});
    let request = axum::http::Request::builder()
      .method(axum::http::Method::POST)
      .uri(charliebot_tasks::routes::DELEGATE_PATH)
      .header(axum::http::header::CONTENT_TYPE, "application/json")
      .header(axum::http::header::AUTHORIZATION, format!("Bearer {token}"))
      .body(axum::body::Body::from(body.to_string()))
      .expect("request builds");
    charliebot_tasks::routes::routes(&home.features).oneshot(request).await.expect("the router answers")
  }

  #[tokio::test]
  async fn the_delegate_route_refuses_a_colleague_started_run() {
    let home = Home::new().await;
    let events = vec![sent_by("evt-colleague", "A", COLLEAGUE), bot_post("evt-alert", "A")];
    let caller = home.launch_run("run-route", events, &["evt-alert"]).await;

    let response = delegate_response(&home, &caller).await;

    assert_eq!(response.status(), axum::http::StatusCode::FORBIDDEN);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("response body");
    let refusal: Value = serde_json::from_slice(&bytes).expect("JSON refusal");
    assert_eq!(refusal["detail"], READ_ONLY_REFUSAL);
  }

  #[tokio::test]
  async fn the_delegate_route_admits_a_bot_started_full_turn() {
    let home = Home::new().await;
    let caller = home.launch_run("run-route-alert", vec![bot_post("evt-alert", "A")], &["evt-alert"]).await;

    let response = delegate_response(&home, &caller).await;

    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("response body");
    let answer: Value = serde_json::from_slice(&bytes).expect("JSON answer");
    assert_ne!(answer["detail"], READ_ONLY_REFUSAL, "a bot-started full turn may delegate");
  }

  /// The headers of a request that the run `caller` names makes: its bearer run token.
  fn run_headers(caller: &CallerIdentity) -> axum::http::HeaderMap {
    let CallerIdentity::Agent { claims } = caller else {
      panic!("a launched run calls as an agent");
    };
    let token = sign_run_token(claims, ACCESS_KEY).expect("run token");
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(axum::http::header::AUTHORIZATION, format!("Bearer {token}").parse().expect("header value"));
    headers
  }

  #[tokio::test]
  async fn the_status_route_guard_admits_a_bot_started_full_turn_and_refuses_a_colleague_started_one() {
    let home = Home::new().await;
    let alert = home.launch_run("run-status-alert", vec![bot_post("evt-alert", "A")], &["evt-alert"]).await;
    let colleague_events = vec![sent_by("evt-colleague", "B", COLLEAGUE), bot_post("evt-alert-b", "B")];
    let colleague = home.launch_run("run-status-colleague", colleague_events, &["evt-alert-b"]).await;

    let guard = charliebot_registry::colleague_gate::guard_agent_work;
    assert!(guard(&home.features, &run_headers(&alert)).await.is_none());
    assert!(guard(&home.features, &run_headers(&colleague)).await.is_some());
  }
}

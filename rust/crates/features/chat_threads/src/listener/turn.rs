//! The session listener's turn rule: whether a run is read-only.
//!
//! A run is read-only when a thread it concerns holds a stored message from a person other than the operator. A run
//! whose inputs are all the operator's is a full turn; an operator's input is a web message or a platform message the
//! operator sent. A platform message concerns its own thread. Any other input (a scheduled trigger, a child report, an
//! agent's message) concerns each thread place the session listens to, read from its listener file; a whole-channel
//! place names no thread, so it concerns none. A stored block carrying `bot_id` is a bot's message; a block with neither
//! that marker nor the operator's sender is a person's. The rule reads the stored events and the listener files on every
//! platform: no platform is read live, and the session's origin plays no part.

use std::sync::Arc;

use anyhow::{Context, Result};
use charliebot_core::event_types;
use charliebot_registry::FeatureContext;
use charliebot_registry::caller::CallerIdentity;
use charliebot_registry::colleague_gate::ColleagueGate;
use charliebot_registry::listener::{ListenerPlatform, listener_platforms};
use charliebot_store::listener_files;
use futures_util::future::BoxFuture;
use serde_json::Value;

use crate::listener::arrival::{BOT_ID, SENDER_USER_ID};
use crate::thread_entry::ThreadEventData;

/// The refusal detail of an agent-work request that a read-only run makes. It names why the run is read-only, the stored
/// message from a person other than the operator, and the routes that serve the run: the blocked step goes in its web
/// reply, and work that must continue past this turn runs in a manager child that a full operator turn creates.
pub const READ_ONLY_REFUSAL: &str = "refused: this run is read-only, because a stored message from a person other than \
  the operator sits in a thread it concerns. Report the blocked step in the web reply; work that must continue past this \
  turn runs in a manager child created in a full operator turn";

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

/// A thread a run concerns: the block name of the platform that holds it, the platform, and the thread's id.
struct ConcernedThread {
  name: &'static str,
  platform: Arc<dyn ListenerPlatform>,
  thread: String,
}

/// Whether the stored event `event` is a person's message in `thread`, not the operator's and not a bot's.
fn is_person_message_in_thread(features: &FeatureContext, thread: &ConcernedThread, event: &Value) -> Result<bool> {
  let Some(block) = event.get(thread.name).filter(|block| block.is_object()) else {
    return Ok(false);
  };
  let in_thread = thread_of(thread.platform.as_ref(), block).as_deref() == Some(thread.thread.as_str());
  Ok(in_thread && author_of(features, thread.platform.as_ref(), block)? == Author::Person)
}

/// Whether the session's stored history holds a person's message in `thread`. The walk parses only the stored lines
/// that name the thread's platform block, newest first, and stops at the first person's message in the thread.
fn thread_has_person(features: &FeatureContext, session_id: &str, thread: &ConcernedThread) -> Result<bool> {
  let needle = serde_json::to_string(thread.name)?;
  let person = features.store.visit_stored_events_from_end(session_id, needle.as_bytes(), |event| {
    is_person_message_in_thread(features, thread, &event.event_value()).map(|person| person.then_some(())).transpose()
  })?;
  Ok(person.transpose()?.is_some())
}

/// The stored event with id `event_id`, found by a walk that parses only the stored lines that name that id.
fn stored_event(features: &FeatureContext, session_id: &str, event_id: &str) -> Result<Option<Value>> {
  let needle = serde_json::to_string(event_id)?;
  let event = features.store.visit_stored_events_from_end(session_id, needle.as_bytes(), |event| {
    let value = event.event_value();
    (value.get("id").and_then(Value::as_str) == Some(event_id)).then_some(value)
  })?;
  Ok(event)
}

/// Whether `event` is a web message, the operator's own input from the web UI.
fn is_web_message(event: &Value) -> bool {
  event.get("type").and_then(Value::as_str) == Some(event_types::USER)
}

/// The threads of the places `session_id` listens to, read from the listener files: a platform's place concerns its
/// thread when its key names one. A whole-channel place names no thread, so it concerns none.
fn listened_threads(
  features: &FeatureContext,
  session_id: &str,
  platforms: &[(&'static str, Arc<dyn ListenerPlatform>)],
) -> Result<Vec<ConcernedThread>> {
  let config = features.config.get().context("load config")?;
  let mut threads = Vec::new();
  for (name, platform) in platforms {
    let Some((key, _)) = listener_files::listener_of_session(&config.charliebot_home, name, session_id)? else {
      continue;
    };
    let place = platform.place();
    let Some(thread) = (place.origin_of_key)(&key).and_then(|origin| (place.thread_of)(&origin)) else {
      continue;
    };
    threads.push(ConcernedThread { name, platform: Arc::clone(platform), thread });
  }
  Ok(threads)
}

/// Whether run `run_id` of `session_id` is read-only. A run whose inputs are all the operator's is a full turn, and so
/// is a run that concerns no thread. Any other run is read-only when a thread it concerns holds a stored message from a
/// person other than the operator. The check reads each input by id and, per concerned thread, only the stored lines
/// of that thread's platform, so no gate call copies the session's history.
pub async fn is_read_only(features: &FeatureContext, session_id: &str, run_id: &str) -> Result<bool> {
  let run = features.store.read_run_sync(session_id, run_id)?.context("the run record is missing")?;
  let platforms: Vec<(&'static str, Arc<dyn ListenerPlatform>)> = listener_platforms().collect();
  let mut operator_only = true;
  let mut needs_listened_threads = false;
  let mut concerned = Vec::new();
  for input in &run.input_event_ids {
    let event = stored_event(features, session_id, input)?
      .with_context(|| format!("run {run_id} claims input {input}, which session {session_id} does not hold"))?;
    let mut platform_input = false;
    for (name, platform) in &platforms {
      let Some(block) = event.get(*name).filter(|block| block.is_object()) else {
        continue;
      };
      platform_input = true;
      if author_of(features, platform.as_ref(), block)? != Author::Operator {
        operator_only = false;
      }
      let thread = thread_of(platform.as_ref(), block)
        .with_context(|| format!("input {input} is a {name} message that names no thread"))?;
      concerned.push(ConcernedThread { name, platform: Arc::clone(platform), thread });
    }
    if !platform_input && !is_web_message(&event) {
      operator_only = false;
      needs_listened_threads = true;
    }
  }
  if operator_only {
    return Ok(false);
  }
  if needs_listened_threads {
    concerned.extend(listened_threads(features, session_id, &platforms)?);
  }
  for thread in &concerned {
    if thread_has_person(features, session_id, thread)? {
      return Ok(true);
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
  use charliebot_store::listener_files::{self, ListenerFile};
  use charliebot_store::metadata::{TaskApprover, TaskProfile, TaskSpec, UtcDateTime};
  use charliebot_store::{ChatEvent, CreateTask, Store, TaskCaller};
  use charliebot_tasks::completion::TaskCompletion;
  use charliebot_tasks::turn_merge;
  use futures_util::future::BoxFuture;
  use serde_json::{Map, Value, json};
  use tower::ServiceExt;

  use super::*;
  use crate::listener::place::{split_key, str_field};

  const OPERATOR: &str = "U_OPERATOR";
  const COLLEAGUE: &str = "U_COLLEAGUE";
  const ACCESS_KEY: &str = "synthetic-access-key";
  const SESSION: &str = "turn-session";
  const CHANNEL: &str = "C";
  const THREAD_A: &str = "A";
  /// The listener key of the whole channel `CHANNEL`, and of its thread `THREAD_A`.
  const CHANNEL_KEY: &str = "C";
  const THREAD_A_KEY: &str = "C-A";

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
      _features: &'a FeatureContext,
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
      _features: &'a Arc<FeatureContext>,
      _session_id: &'a str,
    ) -> BoxFuture<'a, anyhow::Result<()>> {
      Box::pin(async { Ok(()) })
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

    /// Make the session listen to the place `key` on the test platform.
    async fn listen_to(&self, key: &str) {
      let file = ListenerFile {
        session_id: SESSION.to_string(),
        label: "turnchat place".to_string(),
        read_points: Default::default(),
      };
      let guard = self.features.store.control_lock().await;
      listener_files::write_listener(self._dir.path(), "turnchat", key, &file, &guard).expect("the listener file");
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

  /// The `detail` of the 403 that a gate helper answers.
  async fn refusal_detail(response: axum::http::Response<axum::body::Body>) -> Value {
    assert_eq!(response.status(), axum::http::StatusCode::FORBIDDEN);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("response body");
    serde_json::from_slice::<Value>(&bytes).expect("JSON refusal")["detail"].clone()
  }

  /// A read-only run is refused agent-work requests with the new text: a child creation through the helper the session
  /// routes use, and a trigger request through the header guard the trigger routes use.
  #[tokio::test]
  async fn a_read_only_run_is_refused_child_and_trigger_work_with_the_new_text() {
    let home = Home::new().await;
    let events = vec![sent_by("evt-colleague", "A", COLLEAGUE), bot_post("evt-alert", "A")];
    let read_only = home.launch_run("run-guard-read-only", events, &["evt-alert"]).await;

    let child = charliebot_registry::colleague_gate::refuse_colleague_work(&home.features, &read_only).await;
    let trigger = charliebot_registry::colleague_gate::guard_agent_work(&home.features, &run_headers(&read_only)).await;

    assert_eq!(refusal_detail(child.expect("a child creation is refused")).await, READ_ONLY_REFUSAL);
    assert_eq!(refusal_detail(trigger.expect("a trigger is refused")).await, READ_ONLY_REFUSAL);
  }

  #[tokio::test]
  async fn a_non_chat_input_is_read_only_when_a_listened_thread_holds_a_colleagues_message() {
    for (kind, input) in non_chat_inputs("evt-input") {
      let home = Home::new().await;
      home.listen_to(THREAD_A_KEY).await;
      let events = vec![sent_by("evt-colleague", THREAD_A, COLLEAGUE), input];
      let caller = home.launch_run("run-listened-colleague", events, &["evt-input"]).await;

      assert!(home.refused(&caller).await, "a {kind} in a listened thread a colleague wrote in is read-only");
    }
  }

  #[tokio::test]
  async fn a_non_chat_input_is_a_full_turn_when_a_listened_thread_holds_no_colleagues_message() {
    for (kind, input) in non_chat_inputs("evt-input") {
      let home = Home::new().await;
      home.listen_to(THREAD_A_KEY).await;
      let events = vec![bot_post("evt-alert", THREAD_A), input];
      let caller = home.launch_run("run-listened-bot", events, &["evt-input"]).await;

      assert!(
        !home.refused(&caller).await,
        "a {kind} in a listened thread that holds only a bot's post is a full turn"
      );
    }
  }

  #[tokio::test]
  async fn a_non_chat_input_concerns_only_the_thread_the_session_listens_to() {
    let home = Home::new().await;
    home.listen_to(THREAD_A_KEY).await;
    let events = vec![sent_by("evt-colleague", "B", COLLEAGUE), scheduled_trigger("evt-schedule")];
    let caller = home.launch_run("run-other-thread", events, &["evt-schedule"]).await;

    assert!(!home.refused(&caller).await, "a colleague wrote in thread B, which this session does not listen to");
  }

  #[tokio::test]
  async fn a_trigger_in_a_session_listening_only_to_a_whole_channel_is_a_full_turn() {
    let home = Home::new().await;
    home.listen_to(CHANNEL_KEY).await;
    let events = vec![sent_by("evt-colleague", THREAD_A, COLLEAGUE), scheduled_trigger("evt-schedule")];
    let caller = home.launch_run("run-whole-channel", events, &["evt-schedule"]).await;

    assert!(
      !home.refused(&caller).await,
      "a whole-channel place names no thread, so no colleague's thread concerns it"
    );
  }

  #[tokio::test]
  async fn a_trigger_mixed_with_an_operator_platform_input_concerns_that_inputs_thread() {
    let home = Home::new().await;
    home.listen_to(CHANNEL_KEY).await;
    let events = vec![
      sent_by("evt-colleague", THREAD_A, COLLEAGUE),
      operator_mention("evt-mention", THREAD_A),
      scheduled_trigger("evt-schedule"),
    ];
    let caller = home.launch_run("run-operator-input-and-trigger", events, &["evt-mention", "evt-schedule"]).await;

    assert!(home.refused(&caller).await, "the platform input concerns thread A, even with a whole-channel listener");
  }

  #[tokio::test]
  async fn a_web_message_merged_with_a_trigger_in_a_listened_colleague_thread_is_read_only() {
    let home = Home::new().await;
    home.listen_to(THREAD_A_KEY).await;
    let events =
      vec![sent_by("evt-colleague", THREAD_A, COLLEAGUE), web_message("evt-web"), scheduled_trigger("evt-schedule")];
    let caller = home.launch_run("run-web-and-trigger", events, &["evt-web", "evt-schedule"]).await;

    assert!(home.refused(&caller).await, "the trigger is not the operator's, so the run is read-only");
  }

  #[tokio::test]
  async fn a_web_message_alone_is_a_full_turn_in_a_listened_colleague_thread() {
    let home = Home::new().await;
    home.listen_to(THREAD_A_KEY).await;
    let events = vec![sent_by("evt-colleague", THREAD_A, COLLEAGUE), web_message("evt-web")];
    let caller = home.launch_run("run-web-listened", events, &["evt-web"]).await;

    assert!(!home.refused(&caller).await, "the operator's web message is the whole run's input");
  }

  /// Events that name no platform and no run input: a stand-in history that a gate call must skip.
  fn filler(count: usize) -> Vec<Value> {
    (0..count)
      .map(|index| json!({"id": format!("evt-filler-{index}"), "type": "agent_message", "content": "filler"}))
      .collect()
  }

  /// The filler events each test stores. Each append fsyncs the log, so the count sets the test's time.
  /// The assertions count parsed events: a walk that parsed any filler would move that count off its expected value.
  const FILLER_EVENTS: usize = 5;

  #[tokio::test]
  async fn a_non_thread_session_reads_no_full_history_on_either_gate_path() {
    let home = Home::new().await;
    let mut events = filler(FILLER_EVENTS);
    events.push(scheduled_trigger("evt-schedule"));
    let caller = home.launch_run("run-no-thread", events, &["evt-schedule"]).await;
    let before = home.features.store.history_work();

    assert!(!home.refused(&caller).await, "a trigger in a session that listens to no thread is a full turn");
    assert!(!charliebot_registry::colleague_gate::run_read_only(&home.features, SESSION, "run-no-thread").await);

    let after = home.features.store.history_work();
    assert_eq!(after.event_history_views, before.event_history_views, "neither gate path loads the full history");
    assert_eq!(after.stored_events_parsed - before.stored_events_parsed, 2, "each path parses only the input's line");
  }

  #[tokio::test]
  async fn a_thread_check_stops_at_the_first_person_and_parses_no_filler() {
    let home = Home::new().await;
    let mut events = filler(FILLER_EVENTS);
    events.extend([
      bot_post("evt-older-b", "B"),
      sent_by("evt-colleague", THREAD_A, COLLEAGUE),
      bot_post("evt-alert", THREAD_A),
    ]);
    let caller = home.launch_run("run-thread-walk", events, &["evt-alert"]).await;
    let before = home.features.store.history_work();

    assert!(home.refused(&caller).await, "a colleague wrote in thread A, the alert's thread");

    let after = home.features.store.history_work();
    assert_eq!(after.event_history_views, before.event_history_views, "the thread check loads no full history");
    // The input lookup parses the alert. The thread check parses the alert, then the colleague's message, where it
    // stops: the filler and the older post in thread B are never parsed.
    assert_eq!(after.stored_events_parsed - before.stored_events_parsed, 3);
  }

  #[tokio::test]
  async fn a_colleagues_message_in_the_archive_makes_the_run_read_only() {
    let home = Home::new().await;
    home
      .features
      .store
      .append_chat_event(SESSION, sent_by("evt-colleague", THREAD_A, COLLEAGUE))
      .await
      .expect("the colleague's message appends");
    // The archive takes the log's prefix up to the cutoff, so a far-future cutoff moves the colleague's message and the
    // setup events out of the live log.
    let cutoff = UtcDateTime::parse("2999-01-01T00:00:00Z").expect("the cutoff parses");
    let archive = home
      .features
      .store
      .archive_events_before(SESSION, cutoff)
      .await
      .expect("the archive is written")
      .expect("the colleague's message moves to the archive");
    let archived = std::fs::read_to_string(&archive).expect("the archive file");
    assert!(archived.contains("evt-colleague"), "the colleague's message is archived, not live");

    let caller = home.launch_run("run-archived-thread", vec![bot_post("evt-alert", THREAD_A)], &["evt-alert"]).await;
    assert!(home.refused(&caller).await, "the archived colleague message in the alert's thread is still stored");
    let archived_input = home.launch_run("run-archived-input", vec![], &["evt-colleague"]).await;
    assert!(home.refused(&archived_input).await, "an input held only in the archive is found, and it is a colleague's");
  }
}

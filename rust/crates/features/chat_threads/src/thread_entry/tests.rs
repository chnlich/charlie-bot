//! The reply-contract cases. The cases run under a synthetic second
//! platform, "fakechat", with snowflake-ordered ids: the real store, trigger manager and dispatcher run over a temporary
//! home, and a recording executor stands where the agent launch would go. No agent starts.

use crate::thread_entry::reply_parts::paragraph_units;
use charliebot_compat::file_urls::ScanContext;
use std::collections::HashSet;
use std::fs;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use charliebot_agents::backend_pool::build_pool;
use charliebot_core::config::BackendOption;
use charliebot_core::event_types;
use charliebot_core::metadata_slot::{MetadataFile, MetadataSlot, SlotField};
use charliebot_core::run_token::RunTokenClaims;
use charliebot_services::backend::Env;
use charliebot_services::caller_identity::CallerIdentity;
use charliebot_services::turn::{CheckResult, TurnInput};
use charliebot_services::{FeatureContext, HookError, Late, RuntimeHooks, test_home};
use charliebot_session_api::{Handles, build_handles};
use charliebot_store::metadata::{SessionMetadata, SessionStatus, TaskProfile, UtcDateTime};
use charliebot_store::reply_order::Receipt;
use charliebot_store::run_records::{RunOutcome, RunOutcomeKind, RunRecord};
use charliebot_store::trigger_files::PendingTrigger;
use charliebot_store::{CreateTask, SIDEBAR_CHANNEL, StoreError, Subscription, TaskCaller};
use charliebot_tasks::archive_scanner;
use charliebot_tasks::completion::{ArchiveAuthority, CompletionEvidence};
use charliebot_tasks::dispatch::DispatchExecutor;
use charliebot_tasks::session_archive;
use charliebot_tasks::session_turn;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};
use tempfile::TempDir;

use super::reply_check::{THREAD_REPLY_ENTRY, check_thread_reply, show_turn_notice};
use super::*;
use crate::channel_harness::RecordingExecutor;
use crate::listener::place::ListenerPlace;
use crate::listener::sender_role::SenderRole;
use crate::listener::{arrival, attach};
use crate::session_line::LinkForm;
use crate::test_support::post_reply_with_request_id;
use crate::thread_base::{ThreadReplyError, batch_delay_seconds};
use crate::unit_fixtures::{checkout, long_ago};
use charliebot_core::config::{
  CallClass, CallTarget, PoolBilling, PoolConfig, PoolMember, RoutingConfig,
};
use charliebot_services::listener::{ListenerPlatform, ResolvedPlace};
use charliebot_store::ChatEvent;
use charliebot_store::listener_files::{self, ListenerFile};
use charliebot_tasks::session_archive::ArchiveMode;
use std::collections::BTreeMap;
use std::time::SystemTime;
use tempfile::NamedTempFile;

const SCOPE: &str = "fakechat_reply_scope.md";

/// The synthetic platform the cases run under. Its ids sort as integers, so "100" sorts above "99".
const FAKECHAT: ThreadPlatform = ThreadPlatform {
  mention_form: fake_mention,
  name: "fakechat",
  display_name: "Fakechat",
  reply_event_type: "fakechat_reply",
  ack_event_type: "fakechat_ack",
  reply_command: "charliebot fakechat reply",
  max_post_chars: 2000,
  link_form: LinkForm::Plain,
  scope_doc: SCOPE,
  follow_trigger_prefix: "fakechat-thread-follow",
  id_key: IdOrdering::Snowflake,
  recheck_after_failed_post: false,
  origin_field: "fakechat_origin",
  id_label: "id",
  mention_key: "mention_id",
  block_keys: &["channel_id", "thread_ts", "mention_id"],
  summon_line: "fakechat summon",
  listener: ListenerPlace {
    key_of: fake_listener_key,
    thread_of: fake_listener_thread,
    origin_of_key: fake_listener_origin,
    channel_key_of: fake_channel_key,
    thread_origin_in_channel: fake_thread_origin_in_channel,
  },
};

fn fake_mention(user_id: &str) -> String {
  format!("<{user_id}>")
}

/// The fake origin's listener file key: `<channel>-<thread>`.
fn fake_listener_key(origin: &Value) -> Option<String> {
  Some(format!("{}-{}", origin["channel_id"].as_str()?, origin["thread_ts"].as_str()?))
}

/// The fake origin's read-point key: its thread.
fn fake_listener_thread(origin: &Value) -> Option<String> {
  origin["thread_ts"].as_str().map(str::to_string)
}

/// The fake origin a listener file key names.
fn fake_listener_origin(key: &str) -> Option<Value> {
  let (channel, thread) = key.split_once('-')?;
  Some(json!({"channel_id": channel, "thread_ts": thread}))
}

/// The fake origin's channel key: its channel.
fn fake_channel_key(origin: &Value) -> Option<String> {
  origin["channel_id"].as_str().map(str::to_string)
}

/// The origin of one thread of the fake channel `key` names.
fn fake_thread_origin_in_channel(key: &str, thread: &str) -> Option<Value> {
  Some(json!({"channel_id": key, "thread_ts": thread}))
}

/// The synthetic platform with Slack-style text ids, which sort as text rather than as integers.
const TEXT_ORDERED: ThreadPlatform =
  ThreadPlatform { name: "textchat", id_key: IdOrdering::Text, id_label: "ts", ..FAKECHAT };

/// FAKECHAT with Slack-style text ids: the replay fixture's ids are timestamps with a dot, which sort as text. The name
/// stays `fakechat`, so the fixture's blocks still belong to this platform.
const FAKECHAT_TEXT_IDS: ThreadPlatform = ThreadPlatform { id_key: IdOrdering::Text, ..FAKECHAT };

/// The synthetic platform with Feishu-style composite ids, which sort by their milliseconds first.
const TIME_ORDERED: ThreadPlatform =
  ThreadPlatform { name: "timechat", id_key: IdOrdering::TimeThenId, id_label: "id", ..FAKECHAT };

/// The summon block every summon-side case sends.
fn summon_block() -> Value {
  json!({"channel_id": "c1", "thread_ts": "t1", "mention_id": "m1"})
}

/// The summon block as the admitted input stores it: the sent block with the summon's sender (`summon` sends `u1`).
fn stored_summon_block() -> Value {
  json!({"channel_id": "c1", "thread_ts": "t1", "mention_id": "m1", "sender_user_id": "u1", "sender_role": "operator"})
}

/// Stores the fake thread's summon `mention_id` in the session, and records the round that claimed it, as the summon path
/// leaves it. The reply gate reads its answered message from the summon.
async fn store_summon(home: &Home, session_id: &str, mention_id: &str) {
  let summon = json!({
    "type": event_types::AGENT_MESSAGE,
    "content": FAKECHAT.summon_line,
    "fakechat": {"channel_id": "c1", "thread_ts": "t1", "mention_id": mention_id},
  });
  crate::test_support::store_claimed_summon(&home.features, session_id, summon, "summon-run").await;
}

/// A fakechat summon injection as the log holds it.
fn summon_event(event_id: &str) -> Value {
  json!({"id": event_id, "type": event_types::AGENT_MESSAGE, "content": "summon", "fakechat": {"thread": "t1"}})
}

/// The arguments of one fakechat summon into session `s1`, borrowed from the caller's owned origin and block.
fn summon<'a>(origin: &'a Value, block: &'a Value) -> Summon<'a> {
  Summon {
    session_id: "s1",
    label: "Fakechat #c1",
    origin,
    block,
    content: "fakechat summon",
    user: Some("u1"),
    sender: "Fake Person",
    role: SenderRole::Operator,
  }
}

/// The origin of the synthetic thread the cases bind a session to.
fn origin() -> Value {
  json!({"channel_id": "c1", "thread_ts": "t1"})
}

#[tokio::test]
async fn thread_event_reads_share_the_store_snapshot() {
  let home = Home::new();
  home.thread_session("shared-thread-events", origin()).await;
  home.append("shared-thread-events", json!({"type": "user", "content": "question"})).await;

  let first =
    load_chat_events(&home.features, "shared-thread-events").await.expect("the events read");
  let second =
    load_chat_events(&home.features, "shared-thread-events").await.expect("the events read again");

  assert!(Arc::ptr_eq(&first, &second), "both calls hold the same event allocation");
}

async fn thread_with_missing_record(home: &Home) -> Arc<dyn ThreadAdapter> {
  home.thread_session("s1", origin()).await;
  let summon = home
    .append(
      "s1",
      json!({"type": event_types::AGENT_MESSAGE, "content": FAKECHAT.summon_line,
             "fakechat": {"channel_id": "c1", "thread_ts": "t1", "mention_id": "100"}}),
    )
    .await;
  let finish = json!({
    "type": event_types::RUN_FINISHED, "run_id": "lost", "input_event_ids": [summon["id"]]
  });
  home.append("s1", finish).await;
  FakeAdapter::with_thread(&[("100", "summon")])
}

#[tokio::test]
async fn reply_succeeds_with_a_missing_record() {
  let home = Home::new();
  let adapter = thread_with_missing_record(&home).await;
  post_reply_with_request_id(&adapter, &home.handles, "s1", "the answer", Some("reply-run"))
    .await
    .unwrap();
}

#[tokio::test]
async fn ack_succeeds_with_a_missing_record() {
  let home = Home::new();
  let adapter = thread_with_missing_record(&home).await;
  let ack = ack_messages(&adapter, &home.handles, "s1", None, &["100".to_string()]).await.unwrap();
  assert_eq!(ack, json!({"acked": 1, "read_point_id": "100"}));
}

#[tokio::test]
async fn a_missing_record_does_not_make_a_received_summon_lost() {
  let home = Home::new();
  let adapter = thread_with_missing_record(&home).await;
  assert_eq!(backfill_lost_summons(&adapter, &home.handles).await.unwrap(), 0);
}

#[tokio::test]
async fn concurrent_thread_reply_reuses_one_keyed_delivery_and_receipt() {
  let home = Home::new();
  home.thread_session("retry-thread-reply", origin()).await;
  store_summon(&home, "retry-thread-reply", "201").await;
  let adapter = FakeAdapter::with_thread(&[("201", "summon")]);
  let dyn_adapter: Arc<dyn ThreadAdapter> = adapter.clone();
  let (first, second) = tokio::join!(
    post_reply_with_request_id(
      &dyn_adapter,
      &home.handles,
      "retry-thread-reply",
      "the answer",
      Some("reply-run")
    ),
    post_reply_with_request_id(
      &dyn_adapter,
      &home.handles,
      "retry-thread-reply",
      "the answer",
      Some("reply-run")
    ),
  );

  assert_eq!(first, second);
  assert_eq!(adapter.posts.lock().unwrap().len(), 1);
  let replies: Vec<_> = home
    .events("retry-thread-reply")
    .into_iter()
    .filter(|event| event.get("type").and_then(Value::as_str) == Some(FAKECHAT.reply_event_type))
    .collect();
  assert_eq!(replies.len(), 1);
  assert_eq!(replies[0]["request_id"], "reply-run");
}

#[tokio::test]
async fn reply_preflight_requires_a_read_only_for_a_stored_other_message_in_its_target_thread() {
  let home = Home::new();
  home.thread_session("reply-preflight", origin()).await;
  let adapter = FakeAdapter::with_thread(&[]);
  let dyn_adapter: Arc<dyn ThreadAdapter> = adapter;
  home
    .append(
      "reply-preflight",
      json!({
        "type": "user",
        "content": "message from the operator",
        "fakechat": {"channel_id": "c1", "thread_ts": "t1", "message_id": "101", "sender_role": "operator"},
      }),
    )
    .await;
  let operator_message = check_reply_to_thread(
    &dyn_adapter,
    &home.handles,
    "reply-preflight",
    "synthetic reply",
    None,
    None,
    None,
  )
  .await
  .expect("the operator-only thread check reads");
  assert_eq!(operator_message["read_required"], false);

  home
    .append(
      "reply-preflight",
      json!({
        "type": "user",
        "content": "message from another person in another thread",
        "fakechat": {"channel_id": "c1", "thread_ts": "t2", "message_id": "102", "sender_role": "other"},
      }),
    )
    .await;
  let other_thread = check_reply_to_thread(
    &dyn_adapter,
    &home.handles,
    "reply-preflight",
    "synthetic reply",
    None,
    None,
    None,
  )
  .await
  .expect("the other thread does not affect the target");
  assert_eq!(other_thread["read_required"], false);

  home
    .append(
      "reply-preflight",
      json!({
        "type": "user",
        "content": "message from another person",
        "fakechat": {"channel_id": "c1", "thread_ts": "t1", "message_id": "103", "sender_role": "other"},
      }),
    )
    .await;
  let other_message = check_reply_to_thread(
    &dyn_adapter,
    &home.handles,
    "reply-preflight",
    "synthetic reply",
    None,
    None,
    None,
  )
  .await
  .expect("the thread with another person's message needs a read");
  assert_eq!(other_message["read_required"], true);
  assert!(other_message["turn_text"].as_str().is_some(), "{other_message}");
}

#[tokio::test]
async fn the_posted_reply_carries_findings_from_its_held_thread_reply_reads() {
  let home = Home::new();
  home.thread_session("reply-findings", origin()).await;
  store_summon(&home, "reply-findings", "201").await;
  let text = "Synthetic reply with a finding.";
  let digest = charliebot_core::text_repr::sha256_bytes_hex(text.as_bytes());
  for finding in ["first finding", "second finding"] {
    home
      .append(
        "reply-findings",
        json!({
          "type": event_types::COLD_READ_CHECK,
          "name": "thread_reply",
          "reply_sha256": digest,
          "target": "fakechat:t1",
          "findings": [finding],
        }),
      )
      .await;
  }
  let adapter = FakeAdapter::with_thread(&[("201", "summon")]);
  let dyn_adapter: Arc<dyn ThreadAdapter> = adapter;
  post_reply_with_request_id(
    &dyn_adapter,
    &home.handles,
    "reply-findings",
    text,
    Some("reply-findings-request"),
  )
  .await
  .expect("the third submission posts");
  let reply = home
    .events("reply-findings")
    .into_iter()
    .find(|event| event["type"] == FAKECHAT.reply_event_type)
    .expect("the reply event is stored");
  assert_eq!(
    reply[FAKECHAT.reply_event_type]["findings"],
    json!(["first finding", "second finding"])
  );
}

#[tokio::test]
async fn thread_replies_and_assistant_errors_do_not_notify_task_tree_changes() {
  let home = Home::new();
  home.thread_session("reply-session", origin()).await;
  store_summon(&home, "reply-session", "201").await;
  let adapter = FakeAdapter::with_thread(&[("201", "summon")]);
  let dyn_adapter: Arc<dyn ThreadAdapter> = adapter.clone();
  let mut reply_sidebar = home.features.store.subscribe(SIDEBAR_CHANNEL);

  post_reply_with_request_id(
    &dyn_adapter,
    &home.handles,
    "reply-session",
    "the answer",
    Some("reply-run"),
  )
  .await
  .expect("the thread reply posts");

  let reply_frames = home.sidebar_frames(&mut reply_sidebar).await;
  assert!(
    reply_frames.iter().all(|frame| frame["type"] != "task_tree_changed"),
    "{reply_frames:?}"
  );
  let replies: Vec<_> = home
    .events("reply-session")
    .into_iter()
    .filter(|event| event["type"] == FAKECHAT.reply_event_type)
    .collect();
  assert_eq!(replies.len(), 1);

  home.thread_session("error-session", origin()).await;
  let summon = home
    .append(
      "error-session",
      json!({
        "type": event_types::AGENT_MESSAGE,
        "content": FAKECHAT.summon_line,
        "fakechat": {"channel_id": "c1", "thread_ts": "t1", "mention_id": "m1"},
      }),
    )
    .await;
  let mut error_sidebar = home.features.store.subscribe(SIDEBAR_CHANNEL);
  let mut stored = summon.clone();
  stored["received_at"] = summon["timestamp"].clone();

  show_turn_notice(&dyn_adapter, &home.features, "error-session", &[stored], 1, NO_REPLY_NOTICE)
    .await
    .expect("the no-reply notice posts its assistant error");

  let error_frames = home.sidebar_frames(&mut error_sidebar).await;
  assert!(
    error_frames.iter().all(|frame| frame["type"] != "task_tree_changed"),
    "{error_frames:?}"
  );
  let errors: Vec<_> = home
    .events("error-session")
    .into_iter()
    .filter(|event| event["type"] == event_types::ASSISTANT_ERROR)
    .collect();
  assert_eq!(errors.len(), 1);
}

/// The chat-event type of a fakechat reply event, as the platform writes it.
fn reply_type() -> &'static str {
  FAKECHAT.reply_event_type
}

/// The fakechat listener hook: its place functions and wake records, and a `fakechat:<key>` link that names the place
/// of that key, read with `m9`-free newest message `102`.
struct FakeChatListener;

impl ListenerPlatform for FakeChatListener {
  fn place(&self) -> &'static ListenerPlace {
    &FAKECHAT.listener
  }

  fn session_reopened<'a>(
    &'a self,
    _session_id: &'a str,
    _request_id: &'a str,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async { Ok(()) })
  }

  fn origin_field(&self) -> &'static str {
    FAKECHAT.origin_field
  }

  fn resolve_link<'a>(
    &'a self,
    link: &'a str,
  ) -> BoxFuture<'a, Option<anyhow::Result<ResolvedPlace>>> {
    Box::pin(async move {
      let key = link.strip_prefix("fakechat:")?;
      let origin = fake_listener_origin(key)?;
      Some(Ok(ResolvedPlace {
        key: key.to_string(),
        read_key: fake_listener_thread(&origin)?,
        label: format!("fake {key}"),
        newest: Some("102".to_string()),
      }))
    })
  }

  fn wake_prefix(&self) -> &'static str {
    FAKECHAT.follow_trigger_prefix
  }

  fn wake_label(&self) -> String {
    follow_wake_label(&FAKECHAT)
  }

  fn is_operator(&self, sender: &str) -> anyhow::Result<bool> {
    Ok(sender == "fakechat-operator")
  }
}

fn register_fakechat(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.metadata_slot(MetadataSlot {
    owner: "fakechat",
    on: MetadataFile::Session,
    after: None,
    fields: vec![SlotField { name: "fakechat_origin", default: Value::Null }],
  })?;
  registry.listener_platform("fakechat", Arc::new(FakeChatListener))?;
  Ok(())
}

/// A store, trigger manager and dispatcher over a temporary home, with the fakechat slot registered.
struct Home {
  _dir: TempDir,
  features: Arc<FeatureContext>,
  handles: Arc<Handles>,
  executor: Arc<RecordingExecutor>,
}

impl Home {
  fn new() -> Self {
    Self::build(None)
  }

  fn with_router(command: Vec<String>) -> Self {
    Self::build(Some(command))
  }

  /// The same home with the pool `auto` over the synthetic backends and `calls.thread` naming it,
  /// for the unrouted-thread cases.
  fn with_auto() -> Self {
    Self::build_with(None, true)
  }

  fn with_router_and_auto(command: Vec<String>) -> Self {
    Self::build_with(Some(command), true)
  }

  fn build(command: Option<Vec<String>>) -> Self {
    Self::build_with(command, false)
  }

  fn build_with(command: Option<Vec<String>>, auto: bool) -> Self {
    Self::build_home(command, auto, true)
  }

  /// A home whose config names no `backends.calls` target, so an unrouted thread session has no backend.
  fn without_calls() -> Self {
    Self::build_home(None, false, false)
  }

  fn build_home(command: Option<Vec<String>>, auto: bool, new_session: bool) -> Self {
    Self::open(
      tempfile::tempdir().expect("temporary directory exists"),
      "",
      command,
      auto,
      new_session,
    )
  }

  /// The home at `dir` opened as a server start opens it, with `config_body` as its config.yaml.
  fn open(
    dir: TempDir,
    config_body: &str,
    command: Option<Vec<String>>,
    auto: bool,
    new_session: bool,
  ) -> Self {
    fs::write(dir.path().join("config.yaml"), config_body).expect("the config file writes");
    let late_tasks = Late::default();
    let late_handles = Late::default();
    let mut registry = RuntimeHooks::new();
    registry
      .install_package("tests.fakechat", register_fakechat)
      .expect("the fakechat slot registers");
    registry
      .install_package("features.taste", charliebot_taste::register)
      .expect("the taste package registers");
    registry.page_gate(|_, _, _| Ok(Vec::new())).expect("the page gate registers");
    registry
      .install_package("src.runtime.backend_pool", backend_pool::register)
      .expect("the backend pool metadata slot registers");
    registry
      .install_package("runtime.tasks", |hooks| charliebot_tasks::register(hooks, &late_tasks))
      .expect("the task slots register");
    registry
      .install_package("features.chat_threads", |hooks| crate::register(hooks, &late_handles))
      .expect("the thread archive config registers");
    charliebot_tasks::test_support::plan_registry::register(&mut registry)
      .expect("the plan registry reader registers");
    charliebot_tasks::test_support::status_holds::register(&mut registry)
      .expect("the waiting list reader registers");
    let registry = Arc::new(registry);
    let mut loaded =
      registry.load_config(dir.path()).expect("an empty home loads with the defaults");
    // Task creation takes the `backends.calls.new_session` target when a create names none.
    loaded.backends.options.push(BackendOption {
      id: "synthetic-fakechat".to_string(),
      label: "Synthetic fakechat".to_string(),
      model: "synthetic-model".to_string(),
      prompt_overlay: None,
      billing: auto.then_some(PoolBilling::Subscription),
      backend_type: "synthetic".to_string(),
      type_fields: Default::default(),
      visible: true,
    });
    loaded.backends.pools.push(PoolConfig {
      id: "pool".to_string(),
      label: "Pool".to_string(),
      members: vec![PoolMember { backend: "synthetic-fakechat".to_string() }],
      visible: true,
    });
    loaded.backends.options.push(BackendOption {
      id: "synthetic-strong".to_string(),
      label: "Synthetic strong".to_string(),
      model: "synthetic-model".to_string(),
      prompt_overlay: None,
      billing: auto.then_some(PoolBilling::Payg),
      backend_type: "synthetic".to_string(),
      type_fields: Default::default(),
      visible: true,
    });
    loaded.backends.routing = command.map(|command| RoutingConfig { command });
    if new_session {
      loaded.backends.calls =
        [(CallClass::NewSession, CallTarget::Backend("synthetic-fakechat".to_string()))]
          .into_iter()
          .collect();
    }
    if auto {
      loaded.backends.pools.push(PoolConfig {
        id: "auto".to_string(),
        label: "Auto".to_string(),
        members: vec![
          PoolMember { backend: "synthetic-fakechat".to_string() },
          PoolMember { backend: "synthetic-strong".to_string() },
        ],
        visible: true,
      });
      loaded.backends.calls = [
        (CallClass::Thread, CallTarget::Backend("auto".to_string())),
        (CallClass::NewSession, CallTarget::Backend("synthetic-fakechat".to_string())),
      ]
      .into_iter()
      .collect();
    }
    let features =
      test_home::features_with_config(dir.path(), dir.path(), Env::new(), loaded, registry);
    let handles = build_handles(
      Arc::clone(&features),
      build_pool(dir.path(), Arc::clone(&features.hooks), true),
    );
    late_tasks.set(Arc::clone(&handles.tasks));
    late_handles.set(Arc::clone(&handles));
    let executor = Arc::new(RecordingExecutor::default());
    let dyn_executor: Arc<dyn DispatchExecutor> = executor.clone();
    handles.tasks.dispatch.set_executor(Some(dyn_executor));
    Self { _dir: dir, features, handles, executor }
  }

  /// The same directory opened again with `config_body`, as a restart opens it. The stored sessions carry across.
  fn restarted(self, config_body: &str) -> Self {
    let Self { _dir, features, handles, executor } = self;
    drop((features, handles, executor));
    Self::open(_dir, config_body, None, false, true)
  }

  /// The thread session `s1` as a child of the manager `p1`, with `p1` and its subtree archived by the operator. The
  /// archive is task-level: `s1`'s own metadata stays active.
  async fn archived_ancestor_session(&self) {
    let parent = CreateTask {
      request_id: "root-p1".to_string(),
      task_parent_id: None,
      profile: TaskProfile::Manager,
      task: None,
      name: Some("session p1".to_string()),
      backend: None,
      group: None,
      session_id: Some("p1".to_string()),
    };
    self
      .features
      .store
      .create_task(parent, TaskCaller::System, Map::new())
      .await
      .expect("the parent is created");
    let child = CreateTask {
      request_id: "root-s1".to_string(),
      task_parent_id: Some("p1".to_string()),
      profile: TaskProfile::Manager,
      task: None,
      name: Some("session s1".to_string()),
      backend: None,
      group: None,
      session_id: Some("s1".to_string()),
    };
    let slots = Map::from_iter([("fakechat_origin".to_string(), origin())]);
    self
      .features
      .store
      .create_task(child, TaskCaller::System, slots)
      .await
      .expect("the child is created");
    let completion = self.handles.tasks.completion.clone();
    completion
      .archive_subtree(
        "p1",
        Some("archive-p1"),
        "archived by the user",
        &[],
        &[],
        &ArchiveAuthority::Operator,
      )
      .await
      .expect("the subtree archives");
    assert!(self.features.store.archived_of("s1").expect("the archive state reads"));
  }

  /// A manager session `session_id`, created as the summon path creates one, with `origin` in its slot.
  async fn thread_session(&self, session_id: &str, origin: Value) {
    let request = CreateTask {
      request_id: format!("root-{session_id}"),
      task_parent_id: None,
      profile: TaskProfile::Manager,
      task: None,
      name: Some(format!("session {session_id}")),
      backend: None,
      group: None,
      session_id: Some(session_id.to_string()),
    };
    let slots = Map::from_iter([("fakechat_origin".to_string(), origin.clone())]);
    self
      .features
      .store
      .create_task(request, TaskCaller::System, slots)
      .await
      .expect("the session is created");
    self.listen_on(&FAKECHAT, session_id, &origin, None).await;
  }

  /// Write the listener file of the thread `origin` names on `platform`, as a session that listens to it holds it.
  async fn listen_on(
    &self,
    platform: &ThreadPlatform,
    session_id: &str,
    origin: &Value,
    read_point: Option<&str>,
  ) {
    let home = arrival::home_of(&self.features).expect("the home resolves");
    let key = fake_listener_key(origin).expect("the fake origin has a key");
    let thread = fake_listener_thread(origin).expect("the fake origin has a thread");
    let read_points =
      read_point.map(|point| BTreeMap::from([(thread, point.to_string())])).unwrap_or_default();
    let file =
      ListenerFile { session_id: session_id.to_string(), label: "fake".to_string(), read_points };
    let guard = self.features.store.control_lock().await;
    listener_files::write_listener(&home, platform.name, &key, &file, &guard)
      .expect("the listener file writes");
  }

  /// The read point of the thread a session listens to, as the listener file holds it.
  async fn read_point(&self, session_id: &str) -> Option<String> {
    let origin = self
      .meta(session_id)
      .await
      .extra("fakechat_origin")
      .cloned()
      .expect("the session has an origin");
    arrival::read_point(&self.features, &FAKECHAT, &origin).expect("the read point reads")
  }

  /// Hold the whole channel of `origin` instead of its thread: the thread's listener file goes, and the channel's file
  /// names the session.
  async fn listen_channel(&self, session_id: &str, origin: &Value) {
    let home = arrival::home_of(&self.features).expect("the home resolves");
    let guard = self.features.store.control_lock().await;
    let thread_key = fake_listener_key(origin).expect("the origin has a thread key");
    listener_files::remove_listener(&home, FAKECHAT.name, &thread_key, &guard)
      .expect("the thread listener removes");
    let file = ListenerFile {
      session_id: session_id.to_string(),
      label: "fake channel".to_string(),
      read_points: BTreeMap::new(),
    };
    let channel_key = fake_channel_key(origin).expect("the origin names a channel");
    listener_files::write_listener(&home, FAKECHAT.name, &channel_key, &file, &guard)
      .expect("the channel listener writes");
  }

  /// Remove the listener file of the thread `origin` names, as a session that never listened to the thread holds none.
  async fn unlisten(&self, origin: &Value) {
    let home = arrival::home_of(&self.features).expect("the home resolves");
    let guard = self.features.store.control_lock().await;
    let thread_key = fake_listener_key(origin).expect("the origin has a thread key");
    listener_files::remove_listener(&home, FAKECHAT.name, &thread_key, &guard)
      .expect("the thread listener removes");
  }

  /// Move the read point of the thread a session listens to, the test's stand-in for an arrival.
  async fn set_read_point(&self, session_id: &str, point: &str) {
    let origin = self
      .meta(session_id)
      .await
      .extra("fakechat_origin")
      .cloned()
      .expect("the session has an origin");
    self.listen_on(&FAKECHAT, session_id, &origin, Some(point)).await;
  }

  async fn meta(&self, session_id: &str) -> SessionMetadata {
    self
      .features
      .store
      .get_session(session_id)
      .await
      .expect("the metadata reads")
      .expect("the session exists")
  }

  fn events(&self, session_id: &str) -> Vec<Value> {
    self
      .features
      .store
      .load_chat_events_sync(session_id)
      .expect("the chat log reads")
      .iter()
      .map(ChatEvent::to_value)
      .collect()
  }

  async fn append(&self, session_id: &str, event: Value) -> Value {
    self
      .features
      .store
      .append_chat_event(session_id, event)
      .await
      .expect("the chat event appends")
      .to_value()
  }

  /// Writes the session's chat log from `events`, keeping each event's own id and timestamp. The lines the session's
  /// creation wrote stay first: they hold its task boundary, which a recorded log's own events do not carry.
  fn seed_events(&self, session_id: &str, events: &[Value]) {
    let path = self.features.store.chat_events_path(session_id);
    let mut lines = fs::read_to_string(&path).expect("the creation wrote the chat log");
    for event in events {
      lines.push_str(&event.to_string());
      lines.push('\n');
    }
    fs::write(&path, lines).expect("the seeded chat log writes");
  }

  /// Writes the manager run record the order rule reads: `run_id` received `input_event_ids` at `started_at`.
  fn launch_run(&self, session_id: &str, run_id: &str, input_event_ids: &[&str], started_at: &str) {
    let run_path = self.features.store.run_metadata_path(session_id, run_id);
    fs::create_dir_all(run_path.parent().expect("run directory")).expect("run directory");
    let run = json!({
      "id": run_id,
      "session_id": session_id,
      "kind": "manager_turn",
      "input_event_ids": input_event_ids,
      "started_at": started_at,
    });
    fs::write(&run_path, run.to_string()).expect("run record");
  }

  /// Writes the terminal manager run record of a turn that ended before its launch: no start time, only its end.
  fn finish_manager_run_without_start(
    &self,
    session_id: &str,
    run_id: &str,
    input_event_ids: &[&str],
    ended_at: &str,
  ) {
    let run_path = self.features.store.run_metadata_path(session_id, run_id);
    fs::create_dir_all(run_path.parent().expect("run directory")).expect("run directory");
    let run = json!({
      "id": run_id,
      "session_id": session_id,
      "kind": "manager_turn",
      "input_event_ids": input_event_ids,
      "ended_at": ended_at,
    });
    fs::write(&run_path, run.to_string()).expect("run record");
  }

  async fn triggers(&self, session_id: &str) -> Vec<PendingTrigger> {
    let manager = self.handles.triggers.clone();
    manager.list_triggers(session_id).await.expect("the trigger records read")
  }

  fn launches(&self) -> Vec<(String, Vec<Value>)> {
    self.executor.launches.lock().expect("the launch log is never poisoned").clone()
  }

  /// The sidebar frames sent before this call. The helper sends its own sentinel frame on the sidebar channel and reads
  /// up to it: an empty result then means no frame was sent, and a dead subscription fails the read.
  async fn sidebar_frames(&self, subscription: &mut Subscription) -> Vec<Value> {
    const SENTINEL: &str = "test_sentinel";
    self
      .features
      .store
      .broadcast(SIDEBAR_CHANNEL, json!({"type": SENTINEL}))
      .await
      .expect("the sentinel broadcasts");
    let mut frames = Vec::new();
    loop {
      let frame =
        subscription.recv().await.expect("the sidebar subscription stays open until its sentinel");
      let frame: Value = serde_json::from_str(&frame).expect("a sidebar frame is JSON");
      if frame["type"] == SENTINEL {
        return frames;
      }
      frames.push(frame);
    }
  }
}

fn router_command(directory: &TempDir, body: &str, arguments: &[&str]) -> Vec<String> {
  let path = directory.path().join("fake-router.sh");
  fs::write(&path, format!("set -eu\n{body}\n")).unwrap();
  let mut command = vec!["/bin/sh".to_string(), path.to_string_lossy().into_owned()];
  command.extend(arguments.iter().map(|argument| (*argument).to_string()));
  command
}

/// The fakechat adapter over an in-memory thread: posts and acks record, and `read_thread` returns `thread`.
struct FakeAdapter {
  platform: &'static ThreadPlatform,
  posts: Mutex<Vec<(Value, String, String)>>,
  post_keys: Mutex<HashSet<String>>,
  yield_before_post: bool,
  refuse_posts: bool,
  /// Set to make every thread read fail, as the platform refuses it.
  fail_reads: Mutex<bool>,
  /// Set when the operator is not present in the place.
  operator_absent: Mutex<bool>,
  acks: Mutex<Vec<Value>>,
  removed: Mutex<Vec<Value>>,
  thread: Mutex<Vec<ThreadMessage>>,
}

impl FakeAdapter {
  fn with_thread(messages: &[(&str, &str)]) -> Arc<Self> {
    Self::with_thread_yield_before_post(messages, false)
  }

  fn set_operator_absent(&self) {
    *self.operator_absent.lock().expect("the flag lock is never poisoned") = true;
  }

  /// An adapter whose every post fails: the platform refuses each write.
  fn refusing_posts() -> Arc<Self> {
    Arc::new(Self {
      platform: &FAKECHAT,
      posts: Mutex::new(Vec::new()),
      post_keys: Mutex::new(HashSet::new()),
      yield_before_post: false,
      refuse_posts: true,
      fail_reads: Mutex::new(false),
      operator_absent: Mutex::new(false),
      acks: Mutex::new(Vec::new()),
      removed: Mutex::new(Vec::new()),
      thread: Mutex::new(Vec::new()),
    })
  }

  fn with_thread_yield_before_post(
    messages: &[(&str, &str)],
    yield_before_post: bool,
  ) -> Arc<Self> {
    Self::on_platform(&FAKECHAT, messages, yield_before_post)
  }

  /// An adapter for `platform` over `messages`, which posts and acks like the fakechat one.
  fn on_platform(
    platform: &'static ThreadPlatform,
    messages: &[(&str, &str)],
    yield_before_post: bool,
  ) -> Arc<Self> {
    let adapter = Self {
      platform,
      posts: Mutex::new(Vec::new()),
      post_keys: Mutex::new(HashSet::new()),
      yield_before_post,
      refuse_posts: false,
      fail_reads: Mutex::new(false),
      operator_absent: Mutex::new(false),
      acks: Mutex::new(Vec::new()),
      removed: Mutex::new(Vec::new()),
      thread: Mutex::new(Vec::new()),
    };
    *adapter.thread.lock().expect("the thread lock is never poisoned") = messages
      .iter()
      .map(|(id, text)| ThreadMessage {
        author_name: None,
        id: id.to_string(),
        user: Some("u".to_string()),
        text: text.to_string(),
        created_at: None,
        metadata: None,
        bot_id: None,
      })
      .collect();
    Arc::new(adapter)
  }
}

impl ThreadAdapter for FakeAdapter {
  fn platform(&self) -> &ThreadPlatform {
    self.platform
  }

  fn operator_present<'a>(
    &'a self,
    _address: &'a Value,
  ) -> BoxFuture<'a, Result<bool, ThreadReplyError>> {
    let absent = *self.operator_absent.lock().expect("the flag lock is never poisoned");
    Box::pin(async move { Ok(!absent) })
  }

  fn post<'a>(
    &'a self,
    address: &'a Value,
    text: &'a str,
    post_key: &'a str,
    _session_id: &'a str,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    let yield_before_post = self.yield_before_post;
    let refuse_posts = self.refuse_posts;
    Box::pin(async move {
      if yield_before_post {
        tokio::task::yield_now().await;
      }
      if refuse_posts {
        anyhow::bail!("the fake platform refused the post");
      }
      self.posts.lock().expect("the post log is never poisoned").push((
        address.clone(),
        text.to_string(),
        post_key.to_string(),
      ));
      self
        .post_keys
        .lock()
        .expect("the post-key log is never poisoned")
        .insert(post_key.to_string());
      Ok(())
    })
  }

  fn own_post_session(&self, message: &ThreadMessage) -> Result<Option<String>, ThreadReplyError> {
    Ok(
      message
        .metadata
        .as_ref()
        .and_then(|metadata| metadata["event_payload"]["session_id"].as_str())
        .map(str::to_string),
    )
  }

  fn find_own_post_by_key<'a>(
    &'a self,
    _address: &'a Value,
    post_key: &'a str,
    _text: &'a str,
    _created_after: &'a str,
    _messages: Option<&'a [ThreadMessage]>,
  ) -> BoxFuture<'a, anyhow::Result<bool>> {
    Box::pin(async move {
      Ok(self.post_keys.lock().expect("the post-key log is never poisoned").contains(post_key))
    })
  }

  fn add_ack<'a>(&'a self, block: &'a Value) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      self.acks.lock().expect("the ack log is never poisoned").push(block.clone());
      Ok(())
    })
  }

  fn remove_ack<'a>(&'a self, block: &'a Value) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      self.removed.lock().expect("the removal log is never poisoned").push(block.clone());
      Ok(())
    })
  }

  fn read_thread<'a>(
    &'a self,
    _origin: &'a Value,
    _config: &'a CharlieBotConfig,
  ) -> BoxFuture<'a, anyhow::Result<Vec<ThreadMessage>>> {
    Box::pin(async move {
      if *self.fail_reads.lock().expect("the read switch is never poisoned") {
        anyhow::bail!("the fake platform refused the read");
      }
      Ok(self.thread.lock().expect("the thread lock is never poisoned").clone())
    })
  }

  fn address_of(&self, origin: &Value) -> Value {
    origin.clone()
  }

  fn log_fields(&self, address: &Value) -> Value {
    json!({"channel": address["channel_id"]})
  }
}

/// Wait until the background work has run: the predicate holds, or the bound runs out.
async fn settle(done: impl Fn() -> bool) {
  for _ in 0..400 {
    if done() {
      return;
    }
    tokio::time::sleep(Duration::from_millis(5)).await;
  }
  panic!("the background work did not finish");
}

fn all_docs(scope_text: &str) -> Vec<(&str, &str)> {
  vec![
    (SCOPE, scope_text),
    ("thread_reply_redline.md", "red line\n"),
    ("thread_reply_format.md", "\treply format\r\n"),
  ]
}

#[test]
fn a_doc_is_read_fresh_stripped_and_with_universal_newlines() {
  let (dir, repo) = checkout(&[(SCOPE, "\u{1c}first\r\nsecond\rthird\u{3000}\n")]);
  assert_eq!(load_prompt_doc(&repo, SCOPE, "cause").unwrap(), "first\nsecond\nthird");

  fs::write(dir.path().join("prompts").join(SCOPE), "edited\n").unwrap();
  assert_eq!(load_prompt_doc(&repo, SCOPE, "cause").unwrap(), "edited");
}

#[test]
fn a_missing_doc_names_its_path_and_the_likely_cause() {
  let (dir, repo) = checkout(&[]);
  let error = load_prompt_doc(&repo, SCOPE, "the cause").unwrap_err();
  assert_eq!(
    error.to_string(),
    format!("{SCOPE} prompt not found at {}/prompts/{SCOPE} — the cause", dir.path().display())
  );
}

/// A synthetic charliebot home whose `prompts/` holds the given host docs. An empty list leaves no host scope doc.
fn home(docs: &[(&str, &str)]) -> TempDir {
  let dir = tempfile::tempdir().unwrap();
  fs::create_dir(dir.path().join("prompts")).unwrap();
  for (name, text) in docs {
    fs::write(dir.path().join("prompts").join(name), text).unwrap();
  }
  dir
}

#[test]
fn the_contract_joins_the_platform_part_and_the_three_docs() {
  let (_dir, repo) = checkout(&all_docs("scope text"));
  let contract =
    thread_reply_contract(&repo, home(&[]).path(), &FAKECHAT, "platform part").unwrap();
  assert_eq!(contract.platform_text, "platform part\n\nscope text");
  assert_eq!(contract.shared_text, "red line\nreply format");
  assert_eq!(contract.scope_source, format!("prompts/{SCOPE}"));
}

#[test]
fn a_host_scope_doc_replaces_the_repo_scope_doc() {
  let (_dir, repo) = checkout(&all_docs("repo scope"));
  let host = home(&[(SCOPE, "host scope\r\n")]);
  let contract = thread_reply_contract(&repo, host.path(), &FAKECHAT, "platform part").unwrap();
  assert_eq!(contract.platform_text, "platform part\n\nhost scope");
  assert_eq!(contract.scope_source, host.path().join("prompts").join(SCOPE).display().to_string());
}

#[test]
fn an_absent_host_scope_doc_falls_back_to_the_repo_scope_doc() {
  let (_dir, repo) = checkout(&all_docs("repo scope"));
  let plain_home = tempfile::tempdir().unwrap();
  let no_scope_doc = home(&[]);
  let home_is_a_file = NamedTempFile::new().unwrap();
  for host in [plain_home.path(), no_scope_doc.path(), home_is_a_file.path()] {
    let contract = thread_reply_contract(&repo, host, &FAKECHAT, "platform part").unwrap();
    assert_eq!(contract.platform_text, "platform part\n\nrepo scope");
    assert_eq!(contract.scope_source, format!("prompts/{SCOPE}"));
  }
}

#[test]
fn an_unreadable_host_scope_doc_fails_naming_its_path_and_does_not_fall_back() {
  let (_dir, repo) = checkout(&all_docs("repo scope"));
  let directory_at_path = home(&[]);
  fs::create_dir(directory_at_path.path().join("prompts").join(SCOPE)).unwrap();
  let not_utf8 = home(&[(SCOPE, "")]);
  fs::write(not_utf8.path().join("prompts").join(SCOPE), [0xff, 0xfe, b'x']).unwrap();

  for host in [directory_at_path.path(), not_utf8.path()] {
    let path = host.join("prompts").join(SCOPE);
    let error = thread_reply_contract(&repo, host, &FAKECHAT, "part").unwrap_err();
    assert!(format!("{error:#}").contains(&path.display().to_string()), "{error:#}");
  }
}

#[test]
fn an_edited_host_scope_doc_reaches_the_next_contract() {
  let (_dir, repo) = checkout(&all_docs("repo scope"));
  let host = home(&[(SCOPE, "first\n")]);
  let first = thread_reply_contract(&repo, host.path(), &FAKECHAT, "part").unwrap();
  fs::write(host.path().join("prompts").join(SCOPE), "second\n").unwrap();
  let second = thread_reply_contract(&repo, host.path(), &FAKECHAT, "part").unwrap();
  assert!(first.platform_text.ends_with("\n\nfirst"), "{}", first.platform_text);
  assert!(second.platform_text.ends_with("\n\nsecond"), "{}", second.platform_text);
}

#[test]
fn a_missing_contract_doc_fails_with_its_own_likely_cause() {
  let (_dir, repo) = checkout(&[(SCOPE, "scope"), ("thread_reply_redline.md", "red")]);
  let error =
    thread_reply_contract(&repo, home(&[]).path(), &FAKECHAT, "part").unwrap_err().to_string();
  assert!(error.starts_with("thread_reply_format.md prompt not found at "), "{error}");
  assert!(
    error
      .ends_with("— the repo checkout most likely predates the thread-reply-format rename commit"),
    "{error}"
  );
}

#[test]
fn the_segments_name_the_scope_source_and_the_two_repo_docs_as_base_full_sources() {
  let contract = ThreadReplyContract {
    platform_text: "platform".to_string(),
    shared_text: "shared".to_string(),
    scope_source: "/synthetic/home/prompts/fakechat_reply_scope.md".to_string(),
  };
  let segments = thread_reply_segments(contract);
  assert_eq!(
    segments.iter().map(|segment| segment.text.as_str()).collect::<Vec<_>>(),
    ["platform", "shared"]
  );
  let refs: Vec<&str> = segments
    .iter()
    .flat_map(|segment| segment.sources.iter())
    .map(|source| source.source_ref.as_str())
    .collect();
  assert_eq!(
    refs,
    [
      "/synthetic/home/prompts/fakechat_reply_scope.md",
      "prompts/thread_reply_redline.md",
      "prompts/thread_reply_format.md"
    ]
  );
  assert!(segments.iter().all(|segment| segment.delivery == "full"));
  assert!(
    segments
      .iter()
      .flat_map(|segment| segment.sources.iter())
      .all(|source| source.scope == "base" && source.source_session_id.is_none())
  );
}

#[test]
fn fakechat_marker_keys_derive_from_the_name() {
  assert_eq!(FAKECHAT.notice_key(), "fakechat_notice");
  assert_eq!(FAKECHAT.backfill_key(), "fakechat_backfill");
}

#[test]
fn newest_thread_input_picks_the_newest_fakechat_block() {
  // b1 carries no summon block. s3 carries another platform's block.
  let events = vec![
    json!({"id": "b1", "type": event_types::AGENT_MESSAGE}),
    json!({"id": "s1", "type": event_types::AGENT_MESSAGE, "fakechat": {"thread": "t1"}}),
    json!({"id": "s2", "type": event_types::AGENT_MESSAGE, "fakechat": {"thread": "t1", "nudge_of": "s1"}}),
    json!({"id": "s3", "type": event_types::AGENT_MESSAGE, "slack": {"thread": "t1"}}),
  ];
  let ids = |list: &[&str]| list.iter().map(|id| id.to_string()).collect::<Vec<String>>();
  let bound = newest_thread_input(&FAKECHAT, &events, &ids(&["b1", "s1", "s2", "s3"]));
  assert_eq!(bound, Some(("s2".to_string(), json!({"thread": "t1", "nudge_of": "s1"}))));
  assert_eq!(newest_thread_input(&FAKECHAT, &events, &ids(&["b1"])), None);
  assert_eq!(newest_thread_input(&FAKECHAT, &events, &ids(&["s3"])), None);
}

#[test]
fn replied_nudged_noticed_read_the_fakechat_shapes() {
  let receipt = UtcDateTime::parse("2026-11-02T08:22:00Z").unwrap();
  let receipt =
    Receipt { input_event_id: "s1".to_string(), run_id: "run-1".to_string(), at: receipt };
  let events = vec![
    json!({"id": "r1", "type": reply_type(), "timestamp": "2026-11-02T08:21:00Z"}),
    json!({"id": "r2", "type": reply_type(), "timestamp": "2026-11-02T08:23:00Z"}),
    json!({"id": "n1", "type": event_types::AGENT_MESSAGE, "fakechat": {"nudge_of": "s1"}}),
    json!({"id": "x1", "type": event_types::ASSISTANT_ERROR, "fakechat_notice": {event_types::INPUT_EVENT_ID: "s1"}}),
  ];
  assert!(replied(&FAKECHAT, &receipt, &json!({}), &events).unwrap());
  // A reply at the receipt's own instant or before it does not answer the message.
  let later =
    Receipt { at: UtcDateTime::parse("2026-11-02T08:23:00Z").unwrap(), ..receipt.clone() };
  assert!(!replied(&FAKECHAT, &later, &json!({}), &events).unwrap());
  assert!(noticed(&FAKECHAT, &events, "s1"));
  assert!(!noticed(&FAKECHAT, &events, "s2"));
}

#[test]
fn lost_summons_reports_only_the_unreceived_unmarked() {
  let mut events = vec![
    summon_event("s1"),
    summon_event("s2"),
    summon_event("s3"),
    summon_event("s4"),
    json!({"id": "d1", "type": event_types::MASTER_DONE, event_types::INPUT_EVENT_IDS: ["s1"]}),
    json!({"id": "m2", "type": event_types::ASSISTANT_ERROR, "fakechat_backfill": {event_types::INPUT_EVENT_ID: "s2"}}),
  ];
  let ids = |list: &[&str]| list.iter().map(|id| id.to_string()).collect::<HashSet<String>>();
  let ids_of = |lost: Vec<Value>| {
    lost.iter().map(|ev| ev["id"].as_str().unwrap().to_string()).collect::<Vec<_>>()
  };
  // s1 was received, s2 was marked by a backfill. s3 and s4 were neither.
  assert_eq!(ids_of(lost_summons(&FAKECHAT, &events, &ids(&["s1"]))), ["s3", "s4"]);
  // A summon a finished turn received is not lost.
  assert_eq!(ids_of(lost_summons(&FAKECHAT, &events, &ids(&["s1", "s3"]))), ["s4"]);
  // A marker under another platform's backfill key marks nothing here.
  events.push(
    json!({"id": "m3", "type": event_types::ASSISTANT_ERROR, "slack_backfill": {event_types::INPUT_EVENT_ID: "s4"}}),
  );
  assert_eq!(ids_of(lost_summons(&FAKECHAT, &events, &ids(&["s1", "s3"]))), ["s4"]);
}

#[test]
fn unread_after_orders_ids_by_the_platform_key() {
  struct Message {
    id: &'static str,
  }
  let messages = [Message { id: "98" }, Message { id: "99" }, Message { id: "100" }];
  let ids = |read_point: Option<&str>| {
    unread_after(&messages, |m| m.id, read_point, IdOrdering::Snowflake)
      .into_iter()
      .map(|m| m.id)
      .collect::<Vec<_>>()
  };
  // Integer order: "100" sorts above the "99" read point (the string sort would not).
  assert_eq!(ids(Some("99")), ["100"]);
  // A None read point passes every message.
  assert_eq!(ids(None), ["98", "99", "100"]);
  assert!(ids(Some("100")).is_empty());
}

#[test]
fn chunk_text_respects_the_limit_and_keeps_the_content() {
  let text = "first paragraph\n\nsecond paragraph\n\nthird";
  let chunks = chunk_text(text, 20);
  assert!(chunks.iter().all(|chunk| chunk.chars().count() <= 20));
  assert_eq!(chunks.concat(), text);
  assert_eq!(chunk_text("short", 20), ["short"]);
  assert_eq!(chunk_text(&"x".repeat(25), 10), ["x".repeat(10), "x".repeat(10), "x".repeat(5)]);
}

#[test]
fn chunk_posted_keeps_a_link_whole_at_a_hard_cut() {
  // The link straddles where a plain hard cut would fall; the cut moves before it instead.
  let link = "<https://e.com|x>";
  let text = format!("{}{}{}", "x".repeat(15), link, "y".repeat(10));
  let chunks = chunk_posted(&text, 20);
  assert!(chunks.iter().all(|chunk| chunk.chars().count() <= 20), "{chunks:?}");
  assert_eq!(chunks, ["x".repeat(15), link.to_string(), "y".repeat(10)]);
  // A line with no token cuts exactly as `chunk_text` does.
  let plain = format!("{}{}", "x".repeat(15), "y".repeat(30));
  assert_eq!(chunk_posted(&plain, 20), chunk_text(&plain, 20));
}

#[test]
fn chunk_posted_cuts_a_token_longer_than_the_limit() {
  let source = "[&&&&](https://x)";
  assert_eq!(chunk_posted(source, 20), [source]);
  // No post may exceed the limit, so an over-limit token cuts like any text.
  let link = format!("<{}|x>", "u".repeat(30));
  let text = format!("{}{}", "x".repeat(15), link);
  let chunks = chunk_posted(&text, 20);
  assert!(chunks.iter().all(|chunk| chunk.chars().count() <= 20), "{chunks:?}");
  assert_eq!(chunks.concat(), text);
}

#[test]
fn paragraph_units_keep_captured_newline_runs_with_their_paragraphs() {
  assert_eq!(paragraph_units("first\n\nsecond\n\n\nthird"), ["first\n\n", "second\n\n\n", "third"]);
}

#[tokio::test]
async fn no_file_server_links_refuses_the_first_link_and_names_the_publish_command() {
  let link = "http://localhost:18498/absolute_filepath/home/u/caf%C3%A9/page.html";
  let later = "https://charliebot.example/absolute_filepath/home/u/other.html";
  let adapter = FakeAdapter::with_thread(&[]);

  let error = assert_no_file_server_links(
    adapter.as_ref(),
    &json!({}),
    &format!("see {link} or {later}"),
    None,
  )
  .await
  .unwrap_err();

  assert_eq!(error.status, StatusCode::UNPROCESSABLE_ENTITY);
  // The first link is named with its query and fragment as written, and the command carries the path the link names,
  // percent-decoded.
  let detail = error.to_string();
  assert!(detail.contains(link), "{detail}");
  assert!(detail.contains("charliebot publish /home/u/café/page.html"), "{detail}");
}

#[tokio::test]
async fn no_file_server_links_refuses_a_portless_link_the_same_way() {
  let link = "https://charliebot.example/absolute_filepath/home/u/page.html";
  let adapter = FakeAdapter::with_thread(&[]);

  let error =
    assert_no_file_server_links(adapter.as_ref(), &json!({}), &format!("see {link}"), None)
      .await
      .unwrap_err();

  assert_eq!(error.status, StatusCode::UNPROCESSABLE_ENTITY);
  let detail = error.to_string();
  assert!(detail.contains(link), "{detail}");
  assert!(detail.contains("charliebot publish /home/u/page.html"), "{detail}");
}

#[tokio::test]
async fn no_file_server_links_refuses_retired_and_local_paths_with_publish_instruction() {
  let root = tempfile::tempdir().unwrap();
  let context = ScanContext {
    server_port: 18498,
    charliebot_home: root.path().join("charliebot-home"),
    session_dir: root.path().join("sessions").join("synthetic"),
    user_home: root.path().join("user-home"),
  };
  let adapter = FakeAdapter::with_thread(&[]);
  let retired = "https://charliebot.example:18498/files/sessions/synthetic/page.html";
  for (text, named) in [(retired, retired), ("[plan](artifacts/plan.html)", "artifacts/plan.html")]
  {
    let error = assert_no_file_server_links(adapter.as_ref(), &json!({}), text, Some(&context))
      .await
      .expect_err("a dead file link is refused");

    assert_eq!(error.status, StatusCode::UNPROCESSABLE_ENTITY, "{text}");
    let detail = error.to_string();
    assert!(detail.contains(named), "{detail}");
    assert!(detail.contains("Publish the page with `charliebot publish "), "{detail}");
    assert!(detail.contains("write the URL the command prints into the reply"), "{detail}");
  }
}

#[tokio::test]
async fn no_file_server_links_passes_a_published_url_and_names_route_links() {
  let port = 8080;
  let published = "https://publish.example/Ab3dEf6hIj8kLm1nOp2q/page.html";
  let route_url = format!("http://127.0.0.1:{port}/diff");
  let text = format!("open {published} and {route_url}");
  let adapter = FakeAdapter::with_thread(&[]);

  assert!(assert_no_file_server_links(adapter.as_ref(), &json!({}), &text, None).await.is_ok());

  let routes = application_route_links(&text, port);
  assert_eq!(routes, std::slice::from_ref(&route_url));
  let note = operator_only_note(&routes).expect("a route link names the operator line");
  assert!(note.contains(&route_url), "{note}");
  assert_eq!(operator_only_note(&[]), None);
}

#[tokio::test]
async fn ack_messages_orders_ids_by_the_platform_id_key() {
  let home = Home::new();
  home.thread_session("s1", origin()).await;
  // "100" sorts above "99" only as an integer. The string sort would pick "99".
  let adapter: Arc<dyn ThreadAdapter> = FakeAdapter::with_thread(&[("99", "a"), ("100", "b")]);
  let ids = vec!["100".to_string(), "99".to_string()];

  let readback = ack_messages(&adapter, &home.handles, "s1", None, &ids).await.unwrap();

  assert_eq!(readback, json!({"acked": 2, "read_point_id": "100"}));
  assert_eq!(home.read_point("s1").await, Some("100".to_string()));
  // The ack moved the read point inside the thread's own file; no channel file came with it.
  assert_eq!(
    home.listener(&fake_channel_key(&origin()).expect("the origin names a channel")),
    None
  );
  let ack_event = home
    .events("s1")
    .into_iter()
    .find(|ev| ev["type"] == "fakechat_ack")
    .expect("the ack is logged");
  assert_eq!(ack_event["content"], "Fakechat thread ack: 2 message(s) read through 100");
  assert_eq!(
    ack_event["fakechat_ack"],
    json!({"message_ids": ["99", "100"], "read_point_id": "100", "thread": "t1"})
  );
}

#[tokio::test]
async fn an_advance_in_a_listened_channel_moves_the_channel_file_and_creates_no_thread_file() {
  let home = Home::new();
  home.thread_session("s1", origin()).await;
  home.listen_channel("s1", &origin()).await;

  arrival::advance_read_point(&home.features, &FAKECHAT, &origin(), "s1", "100").await.unwrap();

  // The read point lives in the channel's file; the thread gets no file of its own beside the channel's.
  assert_eq!(home.read_point("s1").await, Some("100".to_string()));
  let channel = home.listener(&fake_channel_key(&origin()).expect("the origin names a channel"));
  assert_eq!(
    channel,
    Some((
      "s1".to_string(),
      "fake channel".to_string(),
      BTreeMap::from([("t1".to_string(), "100".to_string())])
    ))
  );
  assert_eq!(home.listener(&fake_listener_key(&origin()).expect("the origin has a key")), None);
}

#[tokio::test]
async fn an_ack_of_a_thread_the_session_does_not_listen_to_records_it_without_a_file() {
  let home = Home::new();
  home.thread_session("s1", origin()).await;
  home.unlisten(&origin()).await;
  let adapter: Arc<dyn ThreadAdapter> = FakeAdapter::with_thread(&[("99", "a")]);

  let readback = ack_messages(&adapter, &home.handles, "s1", None, &["99".to_string()])
    .await
    .expect("an ack of an unlistened thread answers without a refusal");

  // The session holds no listener file of the thread: the ack is recorded in its event log and creates no file.
  assert_eq!(readback, json!({"acked": 1, "read_point_id": "99"}));
  assert_eq!(home.listener(&fake_listener_key(&origin()).expect("the origin has a key")), None);
  assert_eq!(home.read_point("s1").await, None);
  let ack_event = home
    .events("s1")
    .into_iter()
    .find(|ev| ev["type"] == "fakechat_ack")
    .expect("the ack is logged");
  assert_eq!(
    ack_event["fakechat_ack"],
    json!({"message_ids": ["99"], "read_point_id": "99", "thread": "t1"})
  );
}

#[tokio::test]
async fn a_read_of_a_thread_another_session_listens_to_moves_neither_its_read_point_nor_its_file() {
  let home = Home::new();
  home.thread_session("s2", origin()).await;
  home.unlisten(&origin()).await;
  home.listen_on(&FAKECHAT, "s1", &origin(), Some("50")).await;
  let adapter: Arc<dyn ThreadAdapter> = FakeAdapter::with_thread(&[("50", "a"), ("99", "b")]);

  let readback = ack_messages(&adapter, &home.handles, "s2", None, &["99".to_string()])
    .await
    .expect("a read of a thread another session listens to answers without a refusal");

  assert_eq!(readback, json!({"acked": 0, "read_point_id": "50"}));
  assert_eq!(
    home.listener(&fake_listener_key(&origin()).expect("the origin has a key")),
    Some((
      "s1".to_string(),
      "fake".to_string(),
      BTreeMap::from([("t1".to_string(), "50".to_string())])
    ))
  );
  assert!(
    home.events("s2").iter().all(|event| event["type"] != "fakechat_ack"),
    "an unheld read persists no ack event"
  );
}

/// The summon event of the FAKECHAT block, received at `received_at` (the checkpoint stamps the receipt).
fn summon_received(id: &str, content: &str, received_at: &str) -> Value {
  json!({
    "id": id, "type": event_types::AGENT_MESSAGE, "content": content, "timestamp": received_at,
    "received_at": received_at, "fakechat": {"channel_id": "c1", "thread_ts": "t1", "mention_id": "m1"},
  })
}

/// The shared turn input of a FAKECHAT session holding `turn`.
fn fakechat_turn(turn: Vec<Value>, exit_code: i64) -> TurnInput {
  TurnInput {
    session_id: "s1".to_string(),
    run_id: "synthetic-run".to_string(),
    colleague_read_only: false,
    parent_approved: false,
    exit_code,
    continuation_failed: false,
    status: Value::Null,
    status_checked_at: None,
    status_checks: true,
    last_input_provenance: None,
    turn,
  }
}

/// The `turn_hooks` record of a turn whose entry `name` blocked once.
fn blocked_record(name: &str) -> Value {
  json!({"type": event_types::TURN_HOOKS, "id": "record-1", "results": [{"name": name, "result": "block", "reason": "r"}]})
}

#[test]
fn a_summon_round_without_a_reply_blocks_once_then_passes_with_the_notice() {
  let summon = summon_received("s1", FAKECHAT.summon_line, "2026-01-01T00:00:01Z");
  let mut input = fakechat_turn(vec![summon], 0);
  let first = check_thread_reply(&FAKECHAT, &input).unwrap();
  assert!(
    matches!(&first, CheckResult::Block(reason) if reason.starts_with("Fakechat thread: the round answering this mention")),
    "{first:?}"
  );
  input.turn.push(blocked_record(THREAD_REPLY_ENTRY));
  assert_eq!(
    check_thread_reply(&FAKECHAT, &input).unwrap(),
    CheckResult::Notice(NO_REPLY_NOTICE.to_string())
  );
}

/// A summons written while the previous turn ran, which replied in the thread after it and ended: the turn that takes it
/// owes the thread its own reply.
#[tokio::test]
async fn a_summon_that_waited_for_the_turn_needs_its_own_thread_reply() {
  let home = Home::new();
  home.thread_session("s1", thread_100()).await;
  let at = |second: u32| format!("2026-01-01T00:00:{second:02}Z");
  let summon = json!({"id": "waited", "type": event_types::AGENT_MESSAGE, "content": "waiting question", "timestamp": at(1),
    "fakechat": {"channel_id": "c1", "thread_ts": "t1", "mention_id": "m1"}});
  let reply = |id: &str, second: u32| json!({"id": id, "type": FAKECHAT.reply_event_type, "timestamp": at(second)});
  let done = json!({"id": "done-1", "type": event_types::MASTER_DONE, "timestamp": at(3)});
  for event in [summon, reply("earlier-reply", 2), done] {
    home.append("s1", event).await;
  }
  let run = json!({"id": "run-2", "session_id": "s1", "kind": "manager_turn", "input_event_ids": ["waited"],
    "started_at": at(4)});
  let path = home.features.store.run_metadata_path("s1", "run-2");
  std::fs::create_dir_all(path.parent().unwrap()).unwrap();
  std::fs::write(path, run.to_string()).unwrap();
  let check = || {
    let turn = session_turn::current_turn(&home.features, "s1").unwrap();
    check_thread_reply(&FAKECHAT, &fakechat_turn(turn, 0)).unwrap()
  };

  assert!(matches!(check(), CheckResult::Block(reason) if reason.contains("waiting question")));
  home.append("s1", blocked_record(THREAD_REPLY_ENTRY)).await;
  assert_eq!(check(), CheckResult::Notice(NO_REPLY_NOTICE.to_string()));
  home.append("s1", reply("own-reply", 5)).await;
  assert_eq!(check(), CheckResult::Pass);
}

#[test]
fn a_clean_silent_round_on_another_persons_summon_passes_without_a_notice() {
  let mut summon = summon_received("s1", FAKECHAT.summon_line, "2026-01-01T00:00:01Z");
  summon["fakechat"]["sender_role"] = json!("other");
  let mut input = fakechat_turn(vec![summon], 0);
  let first = check_thread_reply(&FAKECHAT, &input).unwrap();
  assert!(matches!(first, CheckResult::Block(_)), "{first:?}");
  input.turn.push(blocked_record(THREAD_REPLY_ENTRY));
  assert_eq!(check_thread_reply(&FAKECHAT, &input).unwrap(), CheckResult::Pass);
  input.exit_code = 1;
  assert_eq!(
    check_thread_reply(&FAKECHAT, &input).unwrap(),
    CheckResult::Notice(NO_REPLY_NOTICE.to_string())
  );
}

#[test]
fn an_operator_summon_keeps_the_notice_after_a_clean_silent_round() {
  let mut summon = summon_received("s1", FAKECHAT.summon_line, "2026-01-01T00:00:01Z");
  summon["fakechat"]["sender_role"] = json!("operator");
  let mut input = fakechat_turn(vec![summon], 0);
  input.turn.push(blocked_record(THREAD_REPLY_ENTRY));
  assert_eq!(
    check_thread_reply(&FAKECHAT, &input).unwrap(),
    CheckResult::Notice(NO_REPLY_NOTICE.to_string())
  );
}

#[test]
fn a_reply_after_the_summon_passes_and_an_errored_round_is_still_checked() {
  let summon = summon_received("s1", FAKECHAT.summon_line, "2026-01-01T00:00:01Z");
  let reply =
    json!({"type": FAKECHAT.reply_event_type, "id": "r1", "timestamp": "2026-01-01T00:00:05Z"});
  assert_eq!(
    check_thread_reply(&FAKECHAT, &fakechat_turn(vec![summon.clone(), reply], 0)).unwrap(),
    CheckResult::Pass
  );
  let errored = check_thread_reply(&FAKECHAT, &fakechat_turn(vec![summon], 1)).unwrap();
  assert!(matches!(errored, CheckResult::Block(_)), "{errored:?}");
}

#[test]
fn a_follow_up_mention_owes_a_reply_and_a_plain_thread_message_does_not() {
  // A message the session took from a listened thread carries the block, but no mention key: it is no summons.
  let plain = json!({
    "id": "p1", "type": event_types::AGENT_MESSAGE, "content": "chatter", "timestamp": "2026-01-01T00:00:01Z",
    "received_at": "2026-01-01T00:00:01Z", "fakechat": {"channel_id": "c1", "thread_ts": "t1"},
  });
  assert_eq!(
    check_thread_reply(&FAKECHAT, &fakechat_turn(vec![plain.clone()], 0)).unwrap(),
    CheckResult::Pass
  );
  // A follow-up `@` in the listened thread carries its mention key, so the turn owes it a reply, as a first `@` does.
  let follow_up = json!({
    "id": "f1", "type": event_types::AGENT_MESSAGE, "content": "follow-up", "timestamp": "2026-01-01T00:00:02Z",
    "received_at": "2026-01-01T00:00:02Z",
    "fakechat": {"channel_id": "c1", "thread_ts": "t1", "mention_id": "m2", "listener_arrival": "mention"},
  });
  let input = fakechat_turn(vec![plain.clone(), follow_up.clone()], 0);
  let blocked = check_thread_reply(&FAKECHAT, &input).unwrap();
  assert!(matches!(&blocked, CheckResult::Block(_)), "{blocked:?}");
  // A reply after the follow-up passes it, even with a plain message received after the follow-up.
  let reply =
    json!({"type": FAKECHAT.reply_event_type, "id": "r2", "timestamp": "2026-01-01T00:00:05Z"});
  let later_plain = json!({
    "id": "p2", "type": event_types::AGENT_MESSAGE, "content": "more", "timestamp": "2026-01-01T00:00:06Z",
    "received_at": "2026-01-01T00:00:06Z", "fakechat": {"channel_id": "c1", "thread_ts": "t1"},
  });
  let answered = fakechat_turn(vec![plain, follow_up, reply, later_plain], 0);
  assert_eq!(check_thread_reply(&FAKECHAT, &answered).unwrap(), CheckResult::Pass);
}

#[test]
fn a_summon_without_the_mention_block_is_left_alone() {
  let mut summon = summon_received("s1", "fakechat marker summon", "2026-01-01T00:00:01Z");
  summon["fakechat"].as_object_mut().expect("the block is an object").remove("mention_id");
  assert_eq!(
    check_thread_reply(&FAKECHAT, &fakechat_turn(vec![summon], 0)).unwrap(),
    CheckResult::Pass
  );
}

#[test]
fn a_summon_with_real_message_text_is_checked_by_its_mention_block() {
  let summon = summon_received("s1", "a real thread question", "2026-01-01T00:00:01Z");
  let checked = check_thread_reply(&FAKECHAT, &fakechat_turn(vec![summon], 0)).unwrap();
  assert!(matches!(checked, CheckResult::Block(_)), "{checked:?}");
}

#[test]
fn an_attachment_only_summon_stores_the_summon_line_and_is_checked() {
  assert_eq!(summon_content(&FAKECHAT, None), FAKECHAT.summon_line);
  assert_eq!(summon_content(&FAKECHAT, Some("   ")), FAKECHAT.summon_line);
  assert_eq!(summon_content(&FAKECHAT, Some("a real thread question")), "a real thread question");
  let summon = summon_received("s1", &summon_content(&FAKECHAT, None), "2026-01-01T00:00:01Z");
  let checked = check_thread_reply(&FAKECHAT, &fakechat_turn(vec![summon], 0)).unwrap();
  assert!(matches!(checked, CheckResult::Block(_)), "{checked:?}");
}

/// The nudge that a failed round leaves for an earlier summon: it copies the summon's block and names it in `nudge_of`.
fn nudge_received(id: &str, summon_id: &str) -> Value {
  json!({
    "id": id, "type": event_types::AGENT_MESSAGE, "content": failed_turn_guidance(&FAKECHAT, None),
    "timestamp": "2026-01-01T00:00:01Z", "received_at": "2026-01-01T00:00:01Z",
    "fakechat": {
      "channel_id": "c1", "thread_ts": "t1", "mention_id": "m1", (event_types::NUDGE_OF): summon_id,
    },
  })
}

#[test]
fn a_nudge_round_is_judged_by_its_reply_and_notices_the_second_miss() {
  let mut input = fakechat_turn(vec![nudge_received("n1", "s1")], 0);
  let first = check_thread_reply(&FAKECHAT, &input).unwrap();
  assert!(matches!(first, CheckResult::Block(_)), "{first:?}");
  input.turn.push(blocked_record(THREAD_REPLY_ENTRY));
  assert_eq!(
    check_thread_reply(&FAKECHAT, &input).unwrap(),
    CheckResult::Notice(NO_REPLY_NOTICE.to_string())
  );

  let reply =
    json!({"type": FAKECHAT.reply_event_type, "id": "r1", "timestamp": "2026-01-01T00:00:05Z"});
  let answered = fakechat_turn(vec![nudge_received("n1", "s1"), reply], 0);
  assert_eq!(check_thread_reply(&FAKECHAT, &answered).unwrap(), CheckResult::Pass);
}

#[test]
fn a_clean_silent_nudge_round_for_another_persons_summon_passes_without_a_notice() {
  let mut nudge = nudge_received("n1", "s1");
  nudge["fakechat"]["sender_role"] = json!("other");
  let mut input = fakechat_turn(vec![nudge], 0);
  let first = check_thread_reply(&FAKECHAT, &input).unwrap();
  assert!(matches!(first, CheckResult::Block(_)), "{first:?}");
  input.turn.push(blocked_record(THREAD_REPLY_ENTRY));
  assert_eq!(check_thread_reply(&FAKECHAT, &input).unwrap(), CheckResult::Pass);
}

#[tokio::test]
async fn a_notice_posts_once_and_is_recorded_after_its_post() {
  let home = Home::new();
  home.thread_session("s1", origin()).await;
  let adapter = FakeAdapter::with_thread(&[]);
  let dyn_adapter: Arc<dyn ThreadAdapter> = adapter.clone();
  let summon = home
    .append(
      "s1",
      json!({"id": "s1", "type": event_types::AGENT_MESSAGE, "content": FAKECHAT.summon_line,
             "fakechat": {"channel_id": "c1", "thread_ts": "t1", "mention_id": "m1"}}),
    )
    .await;
  let mut stored = summon.clone();
  stored["received_at"] = summon["timestamp"].clone();
  let turn = [stored];

  show_turn_notice(&dyn_adapter, &home.features, "s1", &turn, 1, NO_REPLY_NOTICE).await.unwrap();
  show_turn_notice(&dyn_adapter, &home.features, "s1", &turn, 1, NO_REPLY_NOTICE).await.unwrap();

  assert_eq!(adapter.posts.lock().unwrap().len(), 1);
  let notices =
    home.events("s1").into_iter().filter(|event| event.get("fakechat_notice").is_some()).count();
  assert_eq!(notices, 1);
  // The recorded no-reply decision closes the summon's 👀 once, with its notice.
  settle(|| !adapter.removed.lock().expect("the removal log is never poisoned").is_empty()).await;
  let removed = adapter.removed.lock().expect("the removal log is never poisoned").clone();
  assert_eq!(removed, [json!({"channel_id": "c1", "thread_ts": "t1", "mention_id": "m1"})]);
}

#[tokio::test]
async fn a_notice_on_a_turn_without_a_summon_attaches_to_nothing() {
  let home = Home::new();
  home.thread_session("s1", origin()).await;
  let adapter = FakeAdapter::with_thread(&[]);
  let dyn_adapter: Arc<dyn ThreadAdapter> = adapter.clone();

  let attached =
    show_turn_notice(&dyn_adapter, &home.features, "s1", &[], 1, NO_REPLY_NOTICE).await.unwrap();

  assert!(!attached);
  assert!(adapter.posts.lock().unwrap().is_empty());
}

// The test-support feature supplies the retry-delay override this case needs to fail a post without waiting.
#[cfg(feature = "test-support")]
#[tokio::test]
async fn a_refused_notice_post_records_nothing_and_fails_the_delivery() {
  install_keyed_post_retry_delays([Duration::ZERO, Duration::ZERO]);
  let home = Home::new();
  home.thread_session("s1", origin()).await;
  let dyn_adapter: Arc<dyn ThreadAdapter> = FakeAdapter::refusing_posts();
  let summon = home
    .append(
      "s1",
      json!({"id": "s1", "type": event_types::AGENT_MESSAGE, "content": FAKECHAT.summon_line,
             "fakechat": {"channel_id": "c1", "thread_ts": "t1", "mention_id": "m1"}}),
    )
    .await;
  let mut stored = summon.clone();
  stored["received_at"] = summon["timestamp"].clone();

  let result =
    show_turn_notice(&dyn_adapter, &home.features, "s1", &[stored], 1, NO_REPLY_NOTICE).await;
  clear_keyed_post_retry_delays();

  assert!(result.is_err());
  assert!(home.events("s1").iter().all(|event| event.get("fakechat_notice").is_none()));
}

#[tokio::test]
async fn a_failed_summon_with_real_text_still_leaves_its_nudge() {
  let home = Home::new();
  home.thread_session("s1", origin()).await;
  let adapter = FakeAdapter::with_thread(&[]);
  let dyn_adapter: Arc<dyn ThreadAdapter> = adapter.clone();
  let summon = home
    .append(
      "s1",
      json!({"type": event_types::AGENT_MESSAGE, "content": "a real thread question",
             "fakechat": {"channel_id": "c1", "thread_ts": "t1", "mention_id": "m1"}}),
    )
    .await;
  let summon_id = summon["id"].as_str().expect("the summon has an id").to_string();
  let started_at = summon["timestamp"].as_str().expect("the summon has a timestamp");
  home.launch_run("s1", "failed-run", &[summon_id.as_str()], started_at);
  let failed_summon_run = json!({
    "type": event_types::MASTER_DONE,
    "run_id": "failed-run",
    "input_event_ids": [summon_id],
    "exit_code": 1,
  });

  assert!(audit_failed_turn(&dyn_adapter, &home.handles, "s1", &failed_summon_run).await.unwrap());
  settle(|| home.launches().len() == 1).await;
  assert!(
    home.events("s1").iter().any(|event| event["fakechat"]["nudge_of"] == summon["id"]),
    "the failed real-text summon run leaves a nudge"
  );
}

#[tokio::test]
async fn a_failed_turns_nudge_carries_the_summons_sender_role() {
  let home = Home::new();
  home.thread_session("s1", origin()).await;
  let adapter = FakeAdapter::with_thread(&[]);
  let dyn_adapter: Arc<dyn ThreadAdapter> = adapter.clone();
  let summon = home
    .append(
      "s1",
      json!({"type": event_types::AGENT_MESSAGE, "content": "a real thread question",
             "fakechat": {"channel_id": "c1", "thread_ts": "t1", "mention_id": "m1",
                          "sender_role": "other"}}),
    )
    .await;
  let summon_id = summon["id"].as_str().expect("the summon has an id").to_string();
  let started_at = summon["timestamp"].as_str().expect("the summon has a timestamp");
  home.launch_run("s1", "failed-run", &[summon_id.as_str()], started_at);
  let failed_summon_run = json!({
    "type": event_types::MASTER_DONE,
    "run_id": "failed-run",
    "input_event_ids": [summon_id],
    "exit_code": 1,
  });

  assert!(audit_failed_turn(&dyn_adapter, &home.handles, "s1", &failed_summon_run).await.unwrap());
  settle(|| home.launches().len() == 1).await;
  let nudge = home
    .events("s1")
    .into_iter()
    .find(|event| event["fakechat"]["nudge_of"] == summon["id"])
    .expect("the failed summon run leaves a nudge");
  assert_eq!(nudge["fakechat"]["sender_role"], "other");
}

#[tokio::test]
async fn errored_thread_turns_keep_the_nudge_then_notice_path() {
  let home = Home::new();
  home.thread_session("s1", origin()).await;
  let adapter = FakeAdapter::with_thread(&[]);
  let dyn_adapter: Arc<dyn ThreadAdapter> = adapter.clone();
  let summon = home
    .append(
      "s1",
      json!({"type": event_types::AGENT_MESSAGE, "from_session_name": "Fake Person",
             "content": FAKECHAT.summon_line,
             "fakechat": {"channel_id": "c1", "thread_ts": "t1", "mention_id": "m1"}}),
    )
    .await;
  let summon_id = summon["id"].as_str().expect("the summon has an id").to_string();
  let started_at = summon["timestamp"].as_str().expect("the summon has a timestamp");
  home.launch_run("s1", "failed-run", &[summon_id.as_str()], started_at);
  let failed_summon_run = json!({
    "type": event_types::MASTER_DONE,
    "run_id": "failed-run",
    "input_event_ids": [summon_id],
    "exit_code": 1,
  });

  assert!(audit_failed_turn(&dyn_adapter, &home.handles, "s1", &failed_summon_run).await.unwrap());
  settle(|| home.launches().len() == 1).await;
  let nudge = home
    .events("s1")
    .into_iter()
    .find(|event| event["fakechat"]["nudge_of"] == summon["id"])
    .expect("the failed summon run leaves a nudge");
  assert_eq!(nudge["type"], event_types::AGENT_MESSAGE);
  assert_eq!(
    nudge["from_session_name"], "Fakechat",
    "the nudge is the session's own guidance: it names the platform, not the person who summoned"
  );
  let nudge_id = nudge["id"].as_str().expect("the nudge has an id").to_string();
  let nudge_started_at = nudge["timestamp"].as_str().expect("the nudge has a timestamp");
  home.launch_run("s1", "failed-nudge-run", &[nudge_id.as_str()], nudge_started_at);
  let failed_nudge_run = json!({
    "type": event_types::MASTER_DONE,
    "run_id": "failed-nudge-run",
    "input_event_ids": [nudge_id],
    "exit_code": 1,
  });

  assert!(audit_failed_turn(&dyn_adapter, &home.handles, "s1", &failed_nudge_run).await.unwrap());

  let posts = adapter.posts.lock().expect("the post log is never poisoned");
  assert_eq!(posts.len(), 1);
  assert_eq!(posts[0].1, NO_REPLY_NOTICE);
  let notices: Vec<Value> =
    home.events("s1").into_iter().filter(|event| event.get("fakechat_notice").is_some()).collect();
  assert_eq!(notices.len(), 1);
  assert_eq!(notices[0]["fakechat_notice"][event_types::INPUT_EVENT_ID], summon["id"]);
}

/// A reply posted while a resumed turn runs clears the 👀 of the summon that turn's run received, and the reply
/// records no per-message binding.
#[tokio::test]
async fn a_reply_on_a_resumed_turn_clears_the_received_summons_ack() {
  let home = Home::new();
  home.thread_session("s1", origin()).await;
  let summon = home
    .append(
      "s1",
      json!({"type": event_types::AGENT_MESSAGE, "content": FAKECHAT.summon_line,
             "fakechat": {"channel_id": "c1", "thread_ts": "t1", "mention_id": "201"}}),
    )
    .await;
  let summon_id = summon["id"].as_str().expect("an appended event carries its id").to_string();
  let started =
    summon["timestamp"].as_str().expect("an appended event carries its timestamp").to_string();
  home.launch_run("s1", "resumed-run", &[summon_id.as_str()], &started);
  // The thread read holds the summon the reply answers, as the platform's read does.
  let adapter = FakeAdapter::with_thread(&[("201", "summon")]);
  let dyn_adapter: Arc<dyn ThreadAdapter> = adapter.clone();

  let readback =
    post_reply_with_request_id(&dyn_adapter, &home.handles, "s1", "the answer", Some("reply-run"))
      .await
      .expect("the thread reply posts");

  assert_eq!(readback["posted"], json!(true));
  assert!(readback.get("answers").is_none(), "{readback}");
  settle(|| !adapter.removed.lock().expect("the removal log is never poisoned").is_empty()).await;
  let removed = adapter.removed.lock().expect("the removal log is never poisoned").clone();
  assert_eq!(removed, [json!({"channel_id": "c1", "thread_ts": "t1", "mention_id": "201"})]);
  let reply = home
    .events("s1")
    .into_iter()
    .find(|event| event["type"] == reply_type())
    .expect("the reply is persisted");
  assert_eq!(reply["fakechat_reply"], json!({"chars": 10, "chunks": 1, "thread": "t1"}));
}

/// A reply clears the 👀 of the follow-up mention its running turn received, as it clears a summon's. The follow-up's
/// block carries the platform's mention key, which names the mention whose ack it clears.
#[tokio::test]
async fn a_reply_to_a_follow_up_mention_clears_its_ack() {
  let home = Home::new();
  home.thread_session("s1", origin()).await;
  let follow_up = home
    .append(
      "s1",
      json!({"type": event_types::AGENT_MESSAGE, "content": "a follow-up question",
             "fakechat": {"channel_id": "c1", "thread_ts": "t1", "mention_id": "202"}}),
    )
    .await;
  let follow_up_id =
    follow_up["id"].as_str().expect("an appended event carries its id").to_string();
  let started =
    follow_up["timestamp"].as_str().expect("an appended event carries its timestamp").to_string();
  home.launch_run("s1", "follow-up-run", &[follow_up_id.as_str()], &started);
  // The thread's read holds the follow-up the reply answers, as a real read of the thread does.
  let adapter = FakeAdapter::with_thread(&[("202", "a follow-up question")]);
  let dyn_adapter: Arc<dyn ThreadAdapter> = adapter.clone();

  post_reply_with_request_id(&dyn_adapter, &home.handles, "s1", "the answer", Some("reply-run"))
    .await
    .expect("the thread reply posts");

  settle(|| !adapter.removed.lock().expect("the removal log is never poisoned").is_empty()).await;
  let removed = adapter.removed.lock().expect("the removal log is never poisoned").clone();
  assert_eq!(removed, [json!({"channel_id": "c1", "thread_ts": "t1", "mention_id": "202"})]);
}

/// The turn that ends clears the 👀 of each summon it received, on every platform that adds one, whether or not a reply
/// was posted. A summon the turn did not receive keeps its ack.
#[tokio::test]
async fn a_turn_end_clears_the_ack_of_each_summon_it_received_on_every_platform() {
  let platforms: [&'static ThreadPlatform; 4] = [
    &FAKECHAT,
    &crate::platforms::slack::thread_contract::SLACK,
    &crate::platforms::discord::thread_contract::DISCORD,
    &crate::platforms::feishu::thread_contract::FEISHU,
  ];
  for platform in platforms {
    let home = Home::new();
    home.thread_session("s1", origin()).await;
    let summon = home
      .append(
        "s1",
        json!({"type": event_types::AGENT_MESSAGE, "content": "a summon",
               (platform.name): {"channel_id": "c1", "thread_ts": "t1", (platform.mention_key): "m1"}}),
      )
      .await;
    home
      .append(
        "s1",
        json!({"type": event_types::AGENT_MESSAGE, "content": "a later summon",
               (platform.name): {"channel_id": "c1", "thread_ts": "t1", (platform.mention_key): "m9"}}),
      )
      .await;
    let summon_id = summon["id"].as_str().expect("an appended event carries its id").to_string();
    let started =
      summon["timestamp"].as_str().expect("an appended event carries its timestamp").to_string();
    home.launch_run("s1", "turn-run", &[summon_id.as_str()], &started);
    let adapter = FakeAdapter::on_platform(platform, &[], false);
    let dyn_adapter: Arc<dyn ThreadAdapter> = adapter.clone();

    clear_turn_acks(&dyn_adapter, &home.features, "s1").expect("the turn's acks clear");

    settle(|| !adapter.removed.lock().expect("the removal log is never poisoned").is_empty()).await;
    let removed = adapter.removed.lock().expect("the removal log is never poisoned").clone();
    assert_eq!(
      removed,
      [json!({"channel_id": "c1", "thread_ts": "t1", (platform.mention_key): "m1"})],
      "{}",
      platform.name
    );
  }
}

/// A thread reply with a bare taste id is refused before it posts: the gloss check names the id, and no reply reaches
/// the platform.
#[tokio::test]
async fn a_thread_reply_with_a_bare_taste_id_is_refused_before_it_posts() {
  let home = Home::new();
  home.thread_session("gloss-session", origin()).await;
  let row = json!({
    "type": "row",
    "id": "T636",
    "decided_at": "2026-10-05T23:02:19.223756Z",
    "domain": "engineering/scope",
    "kind": "choice",
    "situation": "a synthetic situation",
    "options": ["a", "b"],
    "recommended": null,
    "chosen": "a",
    "reason": "a synthetic reason",
    "source": {"session_id": "synthetic", "url": "/", "event_id": "synthetic-event"},
    "supersedes": null,
  });
  fs::create_dir_all(home._dir.path().join("taste")).expect("the taste directory is created");
  fs::write(home._dir.path().join("taste/rows.jsonl"), format!("{row}\n"))
    .expect("the taste store writes");
  let adapter = FakeAdapter::with_thread(&[]);
  let dyn_adapter: Arc<dyn ThreadAdapter> = adapter.clone();

  let error = post_reply_with_request_id(
    &dyn_adapter,
    &home.handles,
    "gloss-session",
    "推翻 T636 的做法",
    Some("gloss-run"),
  )
  .await
  .expect_err("a bare taste id is refused");

  assert_eq!(error.status, StatusCode::UNPROCESSABLE_ENTITY);
  assert!(error.to_string().contains("shorthand-glossed: T636"), "{error}");
  assert!(adapter.posts.lock().unwrap().is_empty(), "no reply reaches the platform");
}

/// The origin of the thread `100`, whose root message id is its thread id.
fn thread_100() -> Value {
  json!({"channel_id": "c1", "thread_ts": "100"})
}

/// A message of the fake thread from `user`.
fn thread_message(id: &str, user: &str) -> ThreadMessage {
  ThreadMessage {
    author_name: None,
    id: id.to_string(),
    user: Some(user.to_string()),
    text: "text".to_string(),
    created_at: None,
    metadata: None,
    bot_id: None,
  }
}

/// Session `s1` listens to thread `100` and has taken summon `200` from `summoner` in it, a round having claimed the
/// summon. The thread reads as `messages`.
async fn summoned_thread(
  home: &Home,
  summoner: &str,
  messages: Vec<ThreadMessage>,
) -> Arc<FakeAdapter> {
  home.thread_session("s1", thread_100()).await;
  let summon = home
    .append(
      "s1",
      json!({"type": event_types::AGENT_MESSAGE, "content": FAKECHAT.summon_line,
             "fakechat": {"channel_id": "c1", "thread_ts": "100", "mention_id": "200", "sender_user_id": summoner}}),
    )
    .await;
  let summon_id = summon["id"].as_str().expect("an appended event carries its id").to_string();
  let started =
    summon["timestamp"].as_str().expect("an appended event carries its timestamp").to_string();
  home.launch_run("s1", "summon-run", &[summon_id.as_str()], &started);
  let adapter = FakeAdapter::with_thread(&[]);
  *adapter.thread.lock().expect("the thread lock is never poisoned") = messages;
  adapter
}

/// A reply to a summon posts while the operator is present in the place, even when another person started the thread.
#[tokio::test]
async fn a_reply_to_a_summon_in_a_thread_an_outsider_started_posts() {
  let home = Home::new();
  let adapter = summoned_thread(
    &home,
    "member",
    vec![thread_message("100", "outsider"), thread_message("200", "member")],
  )
  .await;
  let dyn_adapter: Arc<dyn ThreadAdapter> = adapter.clone();

  post_reply_with_request_id(&dyn_adapter, &home.handles, "s1", "the answer", Some("reply-run"))
    .await
    .expect("the reply to the summon posts");

  assert_eq!(adapter.posts.lock().unwrap().len(), 1);
}

/// A reply is refused 403 `operator_absent` with the session-page text when the operator is not present in the place,
/// and no reply reaches the platform.
#[tokio::test]
async fn a_reply_is_refused_as_operator_absent_and_posts_nothing() {
  let home = Home::new();
  let adapter = summoned_thread(
    &home,
    "outsider",
    vec![thread_message("100", "member"), thread_message("200", "outsider")],
  )
  .await;
  adapter.set_operator_absent();
  let dyn_adapter: Arc<dyn ThreadAdapter> = adapter.clone();

  let error =
    post_reply_with_request_id(&dyn_adapter, &home.handles, "s1", "the answer", Some("reply-run"))
      .await
      .expect_err("a reply with the operator absent is refused");

  assert_eq!(error.status, StatusCode::FORBIDDEN);
  assert!(error.to_string().contains("operator_absent"), "{error}");
  assert!(error.to_string().contains("write the answer on the session page"), "{error}");
  assert!(adapter.posts.lock().unwrap().is_empty(), "no reply reaches the platform");
}

/// A session with no listener and no origin thread has no place to answer in. A platform without an operator
/// direct-message place keeps the no-thread 409, and the reply posts nothing.
#[tokio::test]
async fn a_reply_with_no_place_is_refused_when_the_platform_has_no_operator_dm() {
  let home = Home::new();
  home.plain_session("s1").await;
  let adapter: Arc<dyn ThreadAdapter> = FakeAdapter::with_thread(&[]);

  let error =
    post_reply_with_request_id(&adapter, &home.handles, "s1", "the answer", Some("reply-run"))
      .await
      .expect_err("a place-less reply on a platform without a DM is refused");

  assert_eq!(error.status, StatusCode::CONFLICT);
  assert!(error.to_string().contains("Session has no Fakechat thread"), "{error}");
  assert!(home.listener("c1-t1").is_none(), "no listener file is written");
}

/// A bot post the session stored after a summon is a message like any other to the reply's judgment: the thread holds
/// it unread, so the reply is refused 412 before any answered-message check.
#[tokio::test]
async fn a_bot_post_the_session_took_after_a_summon_is_judged_like_any_message() {
  let home = Home::new();
  let adapter = summoned_thread(
    &home,
    "outsider",
    vec![
      thread_message("100", "member"),
      thread_message("200", "outsider"),
      ThreadMessage {
        author_name: None,
        id: "300".to_string(),
        user: None,
        text: "bot post".to_string(),
        created_at: None,
        metadata: None,
        bot_id: Some("B1".to_string()),
      },
    ],
  )
  .await;
  home
    .append(
      "s1",
      json!({"type": event_types::AGENT_MESSAGE, "content": "bot post",
           "fakechat": {"channel_id": "c1", "thread_ts": "100", "message_id": "300", "bot_id": "B1"}}),
    )
    .await;
  let dyn_adapter: Arc<dyn ThreadAdapter> = adapter.clone();

  let error =
    post_reply_with_request_id(&dyn_adapter, &home.handles, "s1", "the answer", Some("reply-run"))
      .await
      .expect_err("the unread bot post holds the reply");

  assert_eq!(error.status, StatusCode::PRECONDITION_FAILED);
}

/// In a whole-channel listener, `--thread` naming a message posts while the operator is present, even inside a thread an outsider
/// started: the thread's root is not the answered message.
#[tokio::test]
async fn a_whole_channel_reply_naming_a_message_in_a_thread_an_outsider_started_posts() {
  let home = Home::new();
  let adapter = summoned_thread(
    &home,
    "member",
    vec![thread_message("100", "outsider"), thread_message("200", "member")],
  )
  .await;
  home.listen_channel("s1", &thread_100()).await;
  // The session has read thread `200` up to the message it names, so the outsider's root is not new to it.
  arrival::advance_read_point(
    &home.features,
    &FAKECHAT,
    &json!({"channel_id": "c1", "thread_ts": "200"}),
    "s1",
    "200",
  )
  .await
  .expect("the read point of the named thread advances");
  let dyn_adapter: Arc<dyn ThreadAdapter> = adapter.clone();

  post_reply_to_thread(
    &dyn_adapter,
    &home.handles,
    "s1",
    "the answer",
    Some("200"),
    Some("reply-run"),
    None,
    &[],
    None,
  )
  .await
  .expect("the reply naming the message posts");

  assert_eq!(adapter.posts.lock().unwrap().len(), 1);
}

/// A whole-channel reply is refused when no operator is present, even when it names an otherwise readable message.
#[tokio::test]
async fn a_whole_channel_reply_is_refused_when_the_operator_is_absent() {
  let home = Home::new();
  let adapter = summoned_thread(
    &home,
    "member",
    vec![thread_message("100", "outsider"), thread_message("200", "member")],
  )
  .await;
  home.listen_channel("s1", &thread_100()).await;
  arrival::advance_read_point(
    &home.features,
    &FAKECHAT,
    &json!({"channel_id": "c1", "thread_ts": "200"}),
    "s1",
    "200",
  )
  .await
  .expect("the read point of the named thread advances");
  adapter.set_operator_absent();
  let dyn_adapter: Arc<dyn ThreadAdapter> = adapter.clone();

  let error = post_reply_to_thread(
    &dyn_adapter,
    &home.handles,
    "s1",
    "the answer",
    Some("200"),
    Some("reply-run"),
    None,
    &[],
    None,
  )
  .await
  .expect_err("a whole-channel reply without the operator is refused");

  assert_eq!(error.status, StatusCode::FORBIDDEN);
  assert!(error.to_string().contains("operator_absent"), "{error}");
  assert!(adapter.posts.lock().unwrap().is_empty(), "no reply reaches the platform");
}

/// Whether the record is the reply gate's refusal of a reply to a fakechat summon: its request id names the summon.
fn is_refusal(event: &Value) -> bool {
  event[event_types::REQUEST_ID].as_str().is_some_and(|id| id.starts_with("fakechat-refusal:"))
}

/// The session's error records whose content starts with the refusal `code`.
fn named_refusals(home: &Home, code: &str) -> Vec<Value> {
  let prefix = format!("{code}:");
  home
    .events("s1")
    .into_iter()
    .filter(|event| {
      event["type"] == event_types::ASSISTANT_ERROR
        && event["content"].as_str().is_some_and(|c| c.starts_with(&prefix))
    })
    .collect()
}

/// The id of the summon the cases of `summoned_thread` stored: its mention is `200`.
fn summon_id(home: &Home) -> String {
  let summon = home
    .events("s1")
    .into_iter()
    .find(|event| {
      event["type"] == event_types::AGENT_MESSAGE && event["fakechat"]["mention_id"] == "200"
    })
    .expect("the summon is stored");
  summon["id"].as_str().expect("an event carries its id").to_string()
}

/// A reply whose answered message the thread read does not hold is refused by name, with 409, and posts nothing. The
/// session records the error and names the summon it answers.
#[tokio::test]
async fn a_reply_whose_answered_message_is_missing_from_the_read_is_refused_by_name() {
  let home = Home::new();
  let adapter = summoned_thread(&home, "member", vec![thread_message("100", "member")]).await;
  let dyn_adapter: Arc<dyn ThreadAdapter> = adapter.clone();

  let error =
    post_reply_with_request_id(&dyn_adapter, &home.handles, "s1", "the answer", Some("reply-run"))
      .await
      .expect_err("a reply whose answered message the read lacks is refused");

  assert_eq!(error.status, StatusCode::CONFLICT);
  let ThreadDetail::Structured(detail) = &error.detail else {
    panic!("the refusal names its code: {error}")
  };
  assert_eq!(detail["error"], "answered_message_missing");
  assert!(
    detail["message"].as_str().is_some_and(|message| message.contains("message 200 ")),
    "{error}"
  );
  assert!(adapter.posts.lock().unwrap().is_empty(), "no reply reaches the platform");
  let records = named_refusals(&home, "answered_message_missing");
  assert_eq!(records.len(), 1);
  assert_eq!(records[0][event_types::REQUEST_ID], format!("fakechat-refusal:{}", summon_id(&home)));
}

/// A reply whose gate read of the thread fails is refused by name, with 502, names the read, and posts nothing.
#[tokio::test]
async fn a_reply_whose_thread_read_fails_is_refused_by_name_and_posts_nothing() {
  let home = Home::new();
  let adapter = summoned_thread(
    &home,
    "member",
    vec![thread_message("100", "member"), thread_message("200", "member")],
  )
  .await;
  *adapter.fail_reads.lock().expect("the read switch is never poisoned") = true;
  let dyn_adapter: Arc<dyn ThreadAdapter> = adapter.clone();

  let error =
    post_reply_with_request_id(&dyn_adapter, &home.handles, "s1", "the answer", Some("reply-run"))
      .await
      .expect_err("a reply whose thread read fails is refused");

  assert_eq!(error.status, StatusCode::BAD_GATEWAY);
  let ThreadDetail::Structured(detail) = &error.detail else {
    panic!("the refusal names its code: {error}")
  };
  assert_eq!(detail["error"], "thread_read_failed");
  assert!(
    detail["message"].as_str().is_some_and(|message| message.contains("thread read of 100 failed")),
    "{error}"
  );
  assert!(adapter.posts.lock().unwrap().is_empty(), "no reply reaches the platform");
  assert_eq!(named_refusals(&home, "thread_read_failed").len(), 1);
}

/// A turn whose reply was refused by name ends with no thread notice: the turn-end check passes it, and the session's
/// error record holds the named error. The same turn without the refusal gets the notice.
#[tokio::test]
async fn a_turn_whose_reply_was_refused_by_name_posts_no_notice() {
  let home = Home::new();
  let adapter = summoned_thread(&home, "member", vec![thread_message("100", "member")]).await;
  let dyn_adapter: Arc<dyn ThreadAdapter> = adapter.clone();
  post_reply_with_request_id(&dyn_adapter, &home.handles, "s1", "the answer", Some("reply-run"))
    .await
    .expect_err("the reply is refused");
  let mut turn = home.events("s1");
  let summon = turn
    .iter_mut()
    .find(|event| {
      event["type"] == event_types::AGENT_MESSAGE && event["fakechat"]["mention_id"] == "200"
    })
    .expect("the summon is stored");
  let timestamp = summon["timestamp"].clone();
  summon["received_at"] = timestamp;
  let refusal: Vec<Value> = turn.iter().filter(|event| is_refusal(event)).cloned().collect();
  assert_eq!(refusal.len(), 1, "the refusal is in the turn");
  turn.push(blocked_record(THREAD_REPLY_ENTRY));

  assert_eq!(
    check_thread_reply(&FAKECHAT, &fakechat_turn(turn.clone(), 0)).unwrap(),
    CheckResult::Pass
  );
  let unrefused: Vec<Value> = turn.into_iter().filter(|event| !is_refusal(event)).collect();
  assert_eq!(
    check_thread_reply(&FAKECHAT, &fakechat_turn(unrefused, 0)).unwrap(),
    CheckResult::Notice(NO_REPLY_NOTICE.to_string())
  );
  assert!(adapter.posts.lock().unwrap().is_empty(), "the turn posts no notice into the thread");
  assert_eq!(named_refusals(&home, "answered_message_missing").len(), 1);
}

/// A failed turn whose reply was refused by name keeps its nudge, and its second audit posts no notice into the thread.
#[tokio::test]
async fn a_failed_turn_whose_reply_was_refused_by_name_posts_no_notice() {
  let home = Home::new();
  let adapter = summoned_thread(&home, "member", vec![thread_message("100", "member")]).await;
  let dyn_adapter: Arc<dyn ThreadAdapter> = adapter.clone();
  post_reply_with_request_id(&dyn_adapter, &home.handles, "s1", "the answer", Some("reply-run"))
    .await
    .expect_err("the reply is refused");
  let summon = summon_id(&home);
  let failed_summon_run = json!({
    "type": event_types::MASTER_DONE,
    "run_id": "summon-run",
    "input_event_ids": [summon],
    "exit_code": 1,
  });

  assert!(audit_failed_turn(&dyn_adapter, &home.handles, "s1", &failed_summon_run).await.unwrap());
  settle(|| home.launches().len() == 1).await;
  let nudge = home
    .events("s1")
    .into_iter()
    .find(|event| event["fakechat"]["nudge_of"] == summon.as_str())
    .expect("the failed summon run leaves a nudge");
  let nudge_id = nudge["id"].as_str().expect("the nudge has an id").to_string();
  home.launch_run(
    "s1",
    "failed-nudge-run",
    &[nudge_id.as_str()],
    nudge["timestamp"].as_str().expect("timestamp"),
  );
  let failed_nudge_run = json!({
    "type": event_types::MASTER_DONE,
    "run_id": "failed-nudge-run",
    "input_event_ids": [nudge_id],
    "exit_code": 1,
  });

  assert!(!audit_failed_turn(&dyn_adapter, &home.handles, "s1", &failed_nudge_run).await.unwrap());
  assert!(adapter.posts.lock().unwrap().is_empty(), "no notice reaches the thread");
}

/// A session that stored no message from the thread answers the thread root. The gate reads the thread first, so a failed
/// read refuses the reply by its read, and a readable thread that lacks the root refuses it by name: nothing is let
/// through on the missing message.
#[tokio::test]
async fn a_session_that_stored_no_message_answers_the_thread_root_and_refuses_it_when_unread() {
  let home = Home::new();
  home.thread_session("s1", thread_100()).await;
  let adapter = FakeAdapter::with_thread(&[]);
  let dyn_adapter: Arc<dyn ThreadAdapter> = adapter.clone();

  *adapter.fail_reads.lock().expect("the read switch is never poisoned") = true;
  let read_failed =
    post_reply_with_request_id(&dyn_adapter, &home.handles, "s1", "the answer", Some("reply-run"))
      .await
      .expect_err("a reply whose read fails is refused");
  assert_eq!(read_failed.status, StatusCode::BAD_GATEWAY);

  *adapter.fail_reads.lock().expect("the read switch is never poisoned") = false;
  let refused =
    post_reply_with_request_id(&dyn_adapter, &home.handles, "s1", "the answer", Some("reply-run"))
      .await
      .expect_err("a reply with no answered message is refused");
  assert_eq!(refused.status, StatusCode::CONFLICT);
  let ThreadDetail::Structured(detail) = &refused.detail else {
    panic!("the refusal names its code: {refused}")
  };
  assert_eq!(detail["error"], "answered_message_missing");
  assert!(
    detail["message"].as_str().is_some_and(|message| message.contains("is not in the thread read")),
    "{refused}"
  );
  assert!(adapter.posts.lock().unwrap().is_empty(), "no reply reaches the platform");
}

/// The stale-thread check comes before the answered-message check: a thread with an unread message answers 412, so the
/// session reads it first, even though the summon the reply answers is missing from the thread too.
#[tokio::test]
async fn an_unread_message_is_refused_before_a_missing_answered_message() {
  let home = Home::new();
  let adapter = summoned_thread(&home, "member", vec![thread_message("300", "member")]).await;
  let dyn_adapter: Arc<dyn ThreadAdapter> = adapter.clone();

  let error =
    post_reply_with_request_id(&dyn_adapter, &home.handles, "s1", "the answer", Some("reply-run"))
      .await
      .expect_err("a reply with an unread message is refused");

  assert_eq!(error.status, StatusCode::PRECONDITION_FAILED);
  assert!(adapter.posts.lock().unwrap().is_empty(), "no reply reaches the platform");
}

/// A reply refused as operator-absent (403) gets no thread notice either: the turn's second miss passes, and the
/// session's record of the refusal is the turn's outcome.
#[tokio::test]
async fn a_turn_whose_reply_was_refused_as_operator_absent_posts_no_notice() {
  let home = Home::new();
  let adapter = summoned_thread(
    &home,
    "outsider",
    vec![thread_message("100", "member"), thread_message("200", "outsider")],
  )
  .await;
  adapter.set_operator_absent();
  let dyn_adapter: Arc<dyn ThreadAdapter> = adapter.clone();
  let refused =
    post_reply_with_request_id(&dyn_adapter, &home.handles, "s1", "the answer", Some("reply-run"))
      .await
      .expect_err("a reply with the operator absent is refused");
  assert_eq!(refused.status, StatusCode::FORBIDDEN);
  let mut turn = home.events("s1");
  let summon = turn
    .iter_mut()
    .find(|event| {
      event["type"] == event_types::AGENT_MESSAGE && event["fakechat"]["mention_id"] == "200"
    })
    .expect("the summon is stored");
  let timestamp = summon["timestamp"].clone();
  summon["received_at"] = timestamp;
  turn.push(blocked_record(THREAD_REPLY_ENTRY));

  assert_eq!(check_thread_reply(&FAKECHAT, &fakechat_turn(turn, 0)).unwrap(), CheckResult::Pass);
  assert!(adapter.posts.lock().unwrap().is_empty(), "the turn posts no notice into the thread");
  assert_eq!(
    named_refusals(&home, crate::listener::reply::OPERATOR_ABSENT).len(),
    1,
    "the refusal is on the session"
  );
}

/// Boot backfill reports an unreceived summon while leaving finished turns to the turn-end hook checkpoint.
#[tokio::test]
async fn the_boot_backfill_reports_only_summons_no_finished_turn_received() {
  let home = Home::new();
  home.thread_session("s1", origin()).await;
  let adapter = FakeAdapter::with_thread(&[]);
  let dyn_adapter: Arc<dyn ThreadAdapter> = adapter.clone();
  let received = home
    .append(
      "s1",
      json!({"type": event_types::AGENT_MESSAGE, "content": FAKECHAT.summon_line,
             "fakechat": {"channel_id": "c1", "thread_ts": "t1", "mention_id": "m1"}}),
    )
    .await;
  let received_id = received["id"].as_str().expect("an appended event carries its id").to_string();
  let received_at =
    received["timestamp"].as_str().expect("an appended event carries its timestamp").to_string();
  home.launch_run("s1", "resumed-run", &[received_id.as_str()], &received_at);
  home
    .append(
      "s1",
      json!({"type": event_types::MASTER_DONE, "run_id": "resumed-run", "exit_code": 0, "input_event_ids": []}),
    )
    .await;
  // The reply follows the receipt, so the second pass finds nothing to nudge for this turn.
  home
    .append("s1", json!({"type": reply_type(), "content": "the answer", "fakechat_reply": {"chars": 10, "chunks": 1}}))
    .await;
  let lost = home
    .append(
      "s1",
      json!({"type": event_types::AGENT_MESSAGE, "content": FAKECHAT.summon_line,
             "fakechat": {"channel_id": "c1", "thread_ts": "t1", "mention_id": "m2"}}),
    )
    .await;
  let lost_id = lost["id"].as_str().expect("an appended event carries its id").to_string();

  let reported = backfill_lost_summons(&dyn_adapter, &home.handles).await.unwrap();

  assert_eq!(reported, 1);
  assert_eq!(
    adapter.posts.lock().unwrap().len(),
    1,
    "only the unreceived summon gets the lost notice"
  );
  let events = home.events("s1");
  let markers: Vec<String> = events
    .iter()
    .filter_map(|event| {
      event
        .get(FAKECHAT.backfill_key())
        .and_then(|marker| marker.get(event_types::INPUT_EVENT_ID))
        .and_then(Value::as_str)
        .map(str::to_string)
    })
    .collect();
  assert_eq!(markers, [lost_id]);
}

/// A manager turn that quota exhaustion ends before launch still received its summon: it is neither pending nor lost.
#[tokio::test]
async fn a_run_finished_manager_turn_without_a_start_retires_its_summon() {
  let home = Home::new();
  home.thread_session("s1", origin()).await;
  let adapter = FakeAdapter::with_thread(&[]);
  let dyn_adapter: Arc<dyn ThreadAdapter> = adapter.clone();
  let summon = home
    .append(
      "s1",
      json!({"type": event_types::AGENT_MESSAGE, "content": FAKECHAT.summon_line,
             "fakechat": {"channel_id": "c1", "thread_ts": "t1", "mention_id": "m1"}}),
    )
    .await;
  let summon_id = summon["id"].as_str().expect("an appended event carries its id").to_string();
  home.finish_manager_run_without_start(
    "s1",
    "quota-run",
    &[summon_id.as_str()],
    "2026-11-02T08:20:54Z",
  );
  home
    .append(
      "s1",
      json!({
        "type": event_types::RUN_FINISHED,
        "run_id": "quota-run",
        "outcome": "failed",
        "input_event_ids": [summon_id],
      }),
    )
    .await;

  let events = load_chat_events(&home.features, "s1").await.expect("the events read");
  let pending =
    pending_summon_mention_ids(&FAKECHAT, &home.features.store, "s1", events.as_ref(), |mention| {
      Ok(mention.as_str().expect("the fakechat mention id is a string").to_string())
    })
    .expect("the pending summons read");
  assert!(pending.is_empty(), "{pending:?}");

  let reported = backfill_lost_summons(&dyn_adapter, &home.handles).await.unwrap();

  assert_eq!(reported, 0);
  assert!(adapter.posts.lock().unwrap().is_empty());
  assert!(home.events("s1").iter().all(|event| event.get(FAKECHAT.backfill_key()).is_none()));
}

fn replay_fixture() -> Value {
  serde_json::from_str(include_str!("../../tests/fixtures/replay_thread_summons.json"))
    .expect("the replay fixture reads")
}

/// The fixture master_done that names its run.
fn fixture_done(events: &[Value]) -> Value {
  events
    .iter()
    .find(|event| event["type"] == event_types::MASTER_DONE && event.get("run_id").is_some())
    .cloned()
    .expect("the fixture holds the turn's master_done")
}

/// A session seeded from the fixture and its run record written, with the fixture's summon block as the origin.
async fn fixture_session(home: &Home, fixture: &Value) -> (String, Value) {
  let sid = fixture["session_id"].as_str().expect("the fixture names its session").to_string();
  let events = fixture["events"].as_array().expect("the fixture lists its events");
  let block = events[0]["fakechat"].clone();
  home.thread_session(&sid, block).await;
  home.seed_events(&sid, events);
  let run = &fixture["run"];
  let ids: Vec<&str> = run["input_event_ids"]
    .as_array()
    .expect("the fixture run lists its input ids")
    .iter()
    .map(|id| id.as_str().expect("a fixture input id is a string"))
    .collect();
  home.launch_run(
    &sid,
    run["id"].as_str().expect("the fixture run carries its id"),
    &ids,
    run["started_at"].as_str().expect("the fixture run carries its start time"),
  );
  (sid, events[0].clone())
}

/// The fixture turn with `received_at` on the inputs its run received, as the checkpoint stamps the turn.
fn stamped_turn(events: &[Value], receipts: &[Receipt]) -> Vec<Value> {
  events
    .iter()
    .map(|event| {
      let mut event = event.clone();
      if let Some(receipt) = receipts
        .iter()
        .find(|receipt| event["id"].as_str() == Some(receipt.input_event_id.as_str()))
      {
        event["received_at"] = json!(receipt.at.to_str());
      }
      event
    })
    .collect()
}

/// R3: the reply at 09:52:57 preceded the run start at 09:53:21, so the summon is unanswered and the check blocks the
/// turn once.
#[tokio::test]
async fn replay_r3_blocks_a_summon_whose_reply_preceded_the_run() {
  let fixture = replay_fixture();
  let r3 = &fixture["r3"];
  let home = Home::new();
  let (sid, _) = fixture_session(&home, r3).await;
  let events = r3["events"].as_array().expect("the fixture lists its events");
  let shared = home.features.store.load_chat_events_shared_sync(&sid).expect("the chat log reads");

  let receipts =
    reply_order::turn_receipts(&home.features.store, &sid, &fixture_done(events), shared.as_ref())
      .expect("the turn's receipts read");
  assert_eq!(receipts.len(), 1);
  assert_eq!(
    receipts[0].at,
    UtcDateTime::parse("2026-11-03T09:53:21.751733Z").expect("the fixture time parses")
  );
  assert!(!replied(&FAKECHAT, &receipts[0], &json!({}), shared.as_ref()).expect("the reply reads"));

  let input = fakechat_turn(stamped_turn(events, &receipts), 0);
  let answer = check_thread_reply(&FAKECHAT, &input).expect("the check reads the turn");
  assert!(matches!(answer, CheckResult::Block(_)), "{answer:?}");
}

/// R4: the reply at 09:44:57 followed the run start at 09:40:26, so the summon is answered. The check passes, and the
/// reply clears the summon's 👀.
#[tokio::test]
async fn replay_r4_answers_a_summon_replied_during_the_run_and_clears_its_ack() {
  let fixture = replay_fixture();
  let r4 = &fixture["r4"];
  let home = Home::new();
  let (sid, summon) = fixture_session(&home, r4).await;
  // The thread read holds the summon the reply answers, as the platform's read does.
  let adapter =
    FakeAdapter::on_platform(&FAKECHAT_TEXT_IDS, &[("1793698825.664201", "summon")], false);
  let dyn_adapter: Arc<dyn ThreadAdapter> = adapter.clone();
  let events = r4["events"].as_array().expect("the fixture lists its events");
  let shared = home.features.store.load_chat_events_shared_sync(&sid).expect("the chat log reads");

  let receipts =
    reply_order::turn_receipts(&home.features.store, &sid, &fixture_done(events), shared.as_ref())
      .expect("the turn's receipts read");
  assert_eq!(receipts.len(), 1);
  assert_eq!(
    receipts[0].at,
    UtcDateTime::parse("2026-11-03T09:40:26.064432Z").expect("the fixture time parses")
  );
  assert!(replied(&FAKECHAT, &receipts[0], &json!({}), shared.as_ref()).expect("the reply reads"));

  let input = fakechat_turn(stamped_turn(events, &receipts), 0);
  assert_eq!(
    check_thread_reply(&FAKECHAT, &input).expect("the check reads the turn"),
    CheckResult::Pass
  );
  assert!(home.events(&sid).iter().all(|event| event["fakechat"].get("nudge_of").is_none()));
  post_reply_with_request_id(
    &dyn_adapter,
    &home.handles,
    &sid,
    "The upstream returned 503.",
    Some("replay-reply"),
  )
  .await
  .expect("the thread reply posts");
  settle(|| !adapter.removed.lock().expect("the removal log is never poisoned").is_empty()).await;
  let block = summon["fakechat"].clone();
  assert_eq!(adapter.removed.lock().expect("the removal log is never poisoned").clone(), [block]);
}

#[tokio::test]
async fn consume_mention_advances_the_read_point_by_the_platform_id_key() {
  let home = Home::new();
  home.thread_session("s1", origin()).await;
  home.set_read_point("s1", "99").await;

  // Integer order: "100" sorts above the "99" read point only as an integer.
  consume_mention(&FAKECHAT, &home.handles, "s1", &origin(), "label", "100").await.unwrap();

  assert_eq!(home.read_point("s1").await, Some("100".to_string()));
  assert!(home.triggers("s1").await.is_empty());
}

#[test]
fn chat_threads_archive_mode_config_defaults_and_refuses_bad_values() {
  for (body, expected) in [("", "ttl"), ("chat_threads:\n  archive_mode: self\n", "self")] {
    let home = tempfile::tempdir().unwrap();
    fs::write(home.path().join("config.yaml"), body).unwrap();
    let mut registry = RuntimeHooks::new();
    registry
      .install_package("features.chat_threads", |hooks| crate::register(hooks, &Late::default()))
      .unwrap();
    let config = registry.load_config(home.path()).unwrap();
    assert_eq!(crate::config::configured_mode(&config).as_str(), expected);
  }

  for body in ["chat_threads:\n  archive_mode: forever\n", "chat_threads:\n  unknown: 1\n"] {
    let home = tempfile::tempdir().unwrap();
    fs::write(home.path().join("config.yaml"), body).unwrap();
    let mut registry = RuntimeHooks::new();
    registry
      .install_package("features.chat_threads", |hooks| crate::register(hooks, &Late::default()))
      .unwrap();
    assert!(registry.load_config(home.path()).is_err(), "{body}");
  }
}

/// The sequence that lost a follow-up: the session is archived, an unmentioned follow-up is skipped, then a bare
/// mention reopens the session. The round input carries the follow-up, and the read point moves to the mention.
/// The backlog holds the messages strictly between the read point and the mention, under each platform's id
/// ordering. Messages at or below the read point and above the mention stay out.
#[tokio::test]
async fn summon_backlog_takes_the_messages_between_the_read_point_and_the_mention_on_each_id_order()
{
  let cases: [(&'static ThreadPlatform, [&str; 5]); 3] = [
    (&FAKECHAT, ["40", "50", "60", "70", "80"]),
    (&TEXT_ORDERED, ["1.000040", "1.000050", "1.000060", "1.000070", "1.000080"]),
    (&TIME_ORDERED, ["1000-a", "2000-b", "3000-c", "4000-d", "5000-e"]),
  ];
  for (platform, ids) in cases {
    let home = Home::new();
    home.thread_session("s1", origin()).await;
    home.listen_on(platform, "s1", &origin(), Some(ids[1])).await;
    let texts = ["old", "read_point", "backlog", "mention", "later"];
    let messages: Vec<(&str, &str)> = ids.iter().copied().zip(texts).collect();
    let adapter = FakeAdapter::on_platform(platform, &messages, false);

    let backlog =
      summon_backlog(adapter.as_ref(), &home.features, "s1", &origin(), ids[3]).await.unwrap();

    assert_eq!(
      backlog.iter().map(|message| message.id.as_str()).collect::<Vec<_>>(),
      [ids[2]],
      "{}",
      platform.name
    );
  }
}

/// Whether a sidebar frame is the task-tree change that announces the unarchive of session s1. The frame names only
/// its session.
fn is_unarchive_frame(frame: &Value) -> bool {
  frame.get("type").and_then(Value::as_str) == Some("task_tree_changed")
    && frame.get("session_id").and_then(Value::as_str) == Some("s1")
}

#[tokio::test]
async fn accept_summon_unarchive_broadcasts_the_task_tree_change() {
  let home = Home::new();
  home.thread_session("s1", origin()).await;
  home.features.store.archive_session("s1").await.unwrap();
  let mut sidebar = home.features.store.subscribe(SIDEBAR_CHANNEL);
  let adapter = FakeAdapter::with_thread(&[]);
  let dyn_adapter: Arc<dyn ThreadAdapter> = adapter.clone();

  let (origin_value, block) = (origin(), summon_block());
  let sid =
    accept_summon(&dyn_adapter, &home.handles, summon(&origin_value, &block)).await.unwrap();

  assert_eq!(sid, "s1");
  assert_eq!(home.meta("s1").await.status, SessionStatus::Active);
  // The mention path's unarchive notifies the sidebar the same way the follow path's does.
  let frames = home.sidebar_frames(&mut sidebar).await;
  assert!(frames.iter().any(is_unarchive_frame), "{frames:?}");
  settle(|| home.launches().len() == 1 && adapter.acks.lock().unwrap().len() == 1).await;
}

#[tokio::test]
async fn accept_summon_reopens_an_archived_ancestor_chain_and_admits_the_mention() {
  let home = Home::new();
  home.archived_ancestor_session().await;
  let adapter = FakeAdapter::with_thread(&[]);
  let dyn_adapter: Arc<dyn ThreadAdapter> = adapter.clone();
  let (origin_value, block) = (origin(), summon_block());

  let sid =
    accept_summon(&dyn_adapter, &home.handles, summon(&origin_value, &block)).await.unwrap();

  assert_eq!(sid, "s1");
  assert!(!home.features.store.archived_of("s1").unwrap());
  settle(|| home.launches().len() == 1 && adapter.acks.lock().unwrap().len() == 1).await;
  let (launched_session, pending) = home.launches().remove(0);
  assert_eq!(launched_session, "s1");
  assert_eq!(pending.len(), 1);
  assert_eq!(pending[0]["content"], "fakechat summon");
  assert_eq!(pending[0]["fakechat"], stored_summon_block());
}

#[tokio::test]
async fn summon_creation_and_replay_keep_one_archive_inbound_time() {
  let home = Home::new();
  let adapter = FakeAdapter::with_thread(&[]);
  let dyn_adapter: Arc<dyn ThreadAdapter> = adapter.clone();
  let (origin_value, block) = (origin(), summon_block());

  let sid =
    accept_summon(&dyn_adapter, &home.handles, summon(&origin_value, &block)).await.unwrap();
  assert_eq!(sid, "s1");
  let first = home
    .meta("s1")
    .await
    .extra(session_archive::INBOUND_FIELD)
    .cloned()
    .expect("the binding writes the inbound time");
  assert!(first.is_string(), "{first}");

  let replayed =
    accept_summon(&dyn_adapter, &home.handles, summon(&origin_value, &block)).await.unwrap();

  assert_eq!(replayed, "s1");
  assert_eq!(home.meta("s1").await.extra(session_archive::INBOUND_FIELD), Some(&first));
}

#[tokio::test]
async fn summon_existing_open_and_archived_sessions_write_the_configured_archive_policy() {
  for archived in [false, true] {
    let home = Home::new();
    home.thread_session("s1", origin()).await;
    if archived {
      home.features.store.archive_session("s1").await.unwrap();
    }
    let adapter = FakeAdapter::with_thread(&[]);
    let dyn_adapter: Arc<dyn ThreadAdapter> = adapter.clone();
    let (origin_value, block) = (origin(), summon_block());

    accept_summon(&dyn_adapter, &home.handles, summon(&origin_value, &block)).await.unwrap();

    let meta = home.meta("s1").await;
    assert_eq!(meta.extra(session_archive::MODE_FIELD), Some(&json!("ttl")), "archived={archived}");
    assert!(
      meta.extra(session_archive::INBOUND_FIELD).is_some_and(Value::is_string),
      "archived={archived} {meta:?}"
    );
  }
}

#[tokio::test]
async fn reconcile_aligns_thread_sessions_and_leaves_web_sessions_unwritten() {
  charliebot_services::thread_origin::register_origin_field("fakechat", "fakechat_origin");
  let home = Home::new();
  home.thread_session("thread-open", origin()).await;
  home.thread_session("thread-archived", origin()).await;
  home.features.store.archive_session("thread-archived").await.unwrap();
  home
    .features
    .store
    .create_task(
      CreateTask {
        request_id: "web-root".to_string(),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: None,
        name: Some("web".to_string()),
        backend: Some("synthetic-fakechat".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::System,
      Map::new(),
    )
    .await
    .unwrap();

  // The reconcile lists the sessions from the metadata corpus, so it builds no task-tree index.
  home.features.store.invalidate_tree_index();
  let index_builds = home.features.store.task_tree_index_build_count();
  archive_policy::reconcile(&home.features).await.unwrap();
  assert_eq!(home.features.store.task_tree_index_build_count(), index_builds);

  let mut first_inbound = None;
  for session_id in ["thread-open", "thread-archived"] {
    let meta = home.meta(session_id).await;
    assert_eq!(meta.extra(session_archive::MODE_FIELD), Some(&json!("ttl")), "{session_id}");
    let inbound = meta.extra(session_archive::INBOUND_FIELD).cloned().unwrap();
    assert!(inbound.is_string(), "{session_id}: {inbound}");
    first_inbound.get_or_insert(inbound);
  }
  let web = home
    .features
    .store
    .list_sessions_readonly(SessionStatus::Active)
    .unwrap()
    .into_iter()
    .find(|meta| meta.extra("fakechat_origin").is_none_or(Value::is_null))
    .expect("the web session exists");
  assert_eq!(web.extra(session_archive::MODE_FIELD), Some(&json!("self")));
  assert_eq!(web.extra(session_archive::INBOUND_FIELD), Some(&Value::Null));
  let web_id = web.id.clone();

  // A second start under the same config writes no session: every stored field already holds its value, so each
  // metadata file keeps its bytes and its mtime, and the inbound time keeps its first backfill.
  let session_ids = ["thread-open", "thread-archived", web_id.as_str()];
  let before: Vec<_> =
    session_ids.iter().map(|session_id| metadata_file(&home, session_id)).collect();
  std::thread::sleep(Duration::from_millis(20));
  archive_policy::reconcile(&home.features).await.unwrap();
  let meta = home.meta("thread-open").await;
  assert_eq!(meta.extra(session_archive::INBOUND_FIELD), first_inbound.as_ref());
  let ids_with_before = session_ids.iter().zip(before);
  for (session_id, before) in ids_with_before {
    assert_eq!(metadata_file(&home, session_id), before, "{session_id} was rewritten");
  }
}

/// A session's metadata file as its bytes and modification time.
fn metadata_file(home: &Home, session_id: &str) -> (Vec<u8>, SystemTime) {
  let path = home.features.store.metadata_path(session_id);
  let mtime = fs::metadata(&path).unwrap().modified().unwrap();
  (fs::read(&path).unwrap(), mtime)
}

#[tokio::test]
async fn reconcile_reaches_a_thread_session_archived_through_its_subtree() {
  charliebot_services::thread_origin::register_origin_field("fakechat", "fakechat_origin");
  let home = Home::new();
  home.archived_ancestor_session().await;
  assert_eq!(home.meta("s1").await.extra(session_archive::MODE_FIELD), Some(&json!("self")));

  archive_policy::reconcile(&home.features).await.unwrap();

  assert_eq!(home.meta("s1").await.extra(session_archive::MODE_FIELD), Some(&json!("ttl")));
}

#[tokio::test]
async fn reconcile_writes_the_archive_fields_a_thread_session_does_not_store_yet() {
  charliebot_services::thread_origin::register_origin_field("fakechat", "fakechat_origin");
  let home = Home::new();
  home.thread_session("pre-policy-thread", origin()).await;
  // A thread session stored before the archive fields existed holds neither field. The file is edited while the store
  // is closed, so no cached copy of the old metadata survives the restart.
  let path = home.features.store.metadata_path("pre-policy-thread");
  let mut stored: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
  let object = stored.as_object_mut().unwrap();
  object.remove(session_archive::MODE_FIELD);
  object.remove(session_archive::INBOUND_FIELD);
  fs::write(&path, stored.to_string()).unwrap();
  let home = home.restarted("");
  assert_eq!(home.meta("pre-policy-thread").await.extra(session_archive::MODE_FIELD), None);

  archive_policy::reconcile(&home.features).await.unwrap();

  let meta = home.meta("pre-policy-thread").await;
  assert_eq!(meta.extra(session_archive::MODE_FIELD), Some(&json!("ttl")));
  assert!(meta.extra(session_archive::INBOUND_FIELD).is_some_and(Value::is_string));
}

#[tokio::test]
async fn accept_summon_creates_the_session_and_spawns_the_round_and_ack() {
  let home = Home::new();
  let adapter = FakeAdapter::with_thread(&[]);
  let dyn_adapter: Arc<dyn ThreadAdapter> = adapter.clone();

  let (origin_value, block) = (origin(), summon_block());
  let sid =
    accept_summon(&dyn_adapter, &home.handles, summon(&origin_value, &block)).await.unwrap();

  assert_eq!(sid, "s1");
  let meta = home.meta("s1").await;
  assert!(meta.name.starts_with("Fakechat #c1 "), "{}", meta.name);
  assert_eq!(meta.profile, TaskProfile::Manager);
  assert_eq!(meta.extra("fakechat_origin"), Some(&origin()));
  assert_eq!(meta.extra(session_archive::MODE_FIELD), Some(&json!("ttl")));
  assert!(
    meta.extra(session_archive::INBOUND_FIELD).is_some_and(|value| value.is_string()),
    "{meta:?}"
  );
  assert_eq!(meta.group.as_deref(), Some("Fakechat #c1"));
  let summon_event = home
    .events("s1")
    .into_iter()
    .find(|ev| ev["fakechat"] == stored_summon_block())
    .expect("the summon is persisted under the platform's key");
  assert_eq!(summon_event["type"], event_types::AGENT_MESSAGE);
  assert_eq!(summon_event["from_session_name"], "Fake Person");
  settle(|| home.launches().len() == 1 && adapter.acks.lock().unwrap().len() == 1).await;
  let (launched_session, pending) = home.launches().remove(0);
  assert_eq!(launched_session, "s1");
  // The round wakes on the summon's own id: the admitted input takes it as its event id.
  assert_eq!(pending[0]["id"], summon_event["id"]);
  assert_eq!(*adapter.acks.lock().unwrap(), [summon_block()]);
}

#[tokio::test]
#[ignore = "integration"]
async fn accept_summon_routes_the_full_thread_before_creating_the_session() {
  let router_dir = tempfile::tempdir().unwrap();
  let capture = router_dir.path().join("router-input.json");
  let capture_text = capture.to_string_lossy().into_owned();
  let command = router_command(
    &router_dir,
    "cat > \"$1\"\nprintf '%s' '{\"routed\":true,\"backends\":[\"synthetic-strong\"],\"reason\":\"thread route\"}'",
    &[&capture_text],
  );
  let home = Home::with_router(command);
  let adapter = FakeAdapter::with_thread(&[("100", " first "), ("101", "second\nline")]);
  let dyn_adapter: Arc<dyn ThreadAdapter> = adapter.clone();
  let origin_value = origin();
  let mut block = summon_block();
  block["mention_id"] = json!("102");

  let sid =
    accept_summon(&dyn_adapter, &home.handles, summon(&origin_value, &block)).await.unwrap();

  let meta = home.meta(&sid).await;
  assert_eq!(meta.backend, "synthetic-strong");
  assert_eq!(
    meta.extra("route"),
    Some(&json!({"backends": ["synthetic-strong"], "reason": "thread route"}))
  );
  let input: Value = serde_json::from_slice(&fs::read(capture).unwrap()).unwrap();
  assert_eq!(input["role"], "thread");
  assert_eq!(input["text"], "u:  first \nu: second\nline");
  assert!(input["session_backend"].is_null(), "a thread has no session backend");
  assert_eq!(input["candidates"].as_array().unwrap().len(), 3, "the two options and the pool");
  settle(|| home.launches().len() == 1 && adapter.acks.lock().unwrap().len() == 1).await;
}

#[tokio::test]
#[ignore = "integration"]
async fn accept_summon_takes_the_default_backend_when_the_router_fails_without_posting() {
  let router_dir = tempfile::tempdir().unwrap();
  let command =
    router_command(&router_dir, "cat >/dev/null\nprintf '%s' 'router boom' >&2\nexit 3", &[]);
  let home = Home::with_router(command);
  let adapter = FakeAdapter::with_thread(&[]);
  let dyn_adapter: Arc<dyn ThreadAdapter> = adapter.clone();
  let (origin_value, block) = (origin(), summon_block());

  let sid =
    accept_summon(&dyn_adapter, &home.handles, summon(&origin_value, &block)).await.unwrap();

  let meta = home.meta(&sid).await;
  assert_eq!(meta.backend, "synthetic-fakechat", "the default backend");
  let route = meta.extra("route").expect("the session records its route");
  assert_eq!(route["backends"], json!([]));
  assert!(route["reason"].as_str().unwrap().starts_with("router failed: "), "{route}");
  assert!(route["reason"].as_str().unwrap().contains("router boom"), "{route}");
  assert!(
    adapter.posts.lock().unwrap().is_empty(),
    "a router failure posts nothing into the thread"
  );
  settle(|| home.launches().len() == 1 && adapter.acks.lock().unwrap().len() == 1).await;
}

#[tokio::test]
#[ignore = "integration"]
async fn accept_summon_takes_the_default_backend_when_the_router_does_not_route_the_thread() {
  let router_dir = tempfile::tempdir().unwrap();
  let command = router_command(
    &router_dir,
    "cat >/dev/null\nprintf '%s' '{\"routed\":false,\"backends\":[],\"reason\":\"thread not routed\"}'",
    &[],
  );
  let home = Home::with_router(command);
  let adapter = FakeAdapter::with_thread(&[]);
  let dyn_adapter: Arc<dyn ThreadAdapter> = adapter.clone();
  let (origin_value, block) = (origin(), summon_block());

  let sid =
    accept_summon(&dyn_adapter, &home.handles, summon(&origin_value, &block)).await.unwrap();

  let meta = home.meta(&sid).await;
  assert_eq!(meta.backend, "synthetic-fakechat", "the default backend");
  assert_eq!(meta.extra("route"), Some(&json!({"backends": [], "reason": "thread not routed"})));
  assert!(adapter.posts.lock().unwrap().is_empty(), "an unrouted thread posts nothing");
  settle(|| home.launches().len() == 1 && adapter.acks.lock().unwrap().len() == 1).await;
}

#[tokio::test]
async fn a_thread_session_without_routing_configured_defaults_to_auto() {
  let home = Home::with_auto();
  let adapter: Arc<dyn ThreadAdapter> = FakeAdapter::with_thread(&[]);

  let (backend, route) =
    route_thread_session(&adapter, &home.handles, "s1", &origin()).await.unwrap();

  assert_eq!(backend.as_deref(), Some("auto"));
  assert_eq!(route, None);
}

#[tokio::test]
async fn a_thread_session_without_backends_auto_keeps_the_empty_default_backend() {
  let home = Home::without_calls();
  let adapter: Arc<dyn ThreadAdapter> = FakeAdapter::with_thread(&[]);

  let (backend, route) =
    route_thread_session(&adapter, &home.handles, "s1", &origin()).await.unwrap();

  assert_eq!(backend, None);
  assert_eq!(route, None);
}

#[tokio::test]
#[ignore = "integration"]
async fn accept_summon_defaults_an_unrouted_thread_to_auto() {
  let router_dir = tempfile::tempdir().unwrap();
  let command = router_command(
    &router_dir,
    "cat >/dev/null\nprintf '%s' '{\"routed\":false,\"backends\":[],\"reason\":\"thread not routed\"}'",
    &[],
  );
  let home = Home::with_router_and_auto(command);
  let adapter = FakeAdapter::with_thread(&[]);
  let dyn_adapter: Arc<dyn ThreadAdapter> = adapter.clone();
  let (origin_value, block) = (origin(), summon_block());

  let sid =
    accept_summon(&dyn_adapter, &home.handles, summon(&origin_value, &block)).await.unwrap();

  let meta = home.meta(&sid).await;
  assert_eq!(meta.backend, "auto");
  assert_eq!(meta.extra("route"), Some(&json!({"backends": [], "reason": "thread not routed"})));
  settle(|| home.launches().len() == 1 && adapter.acks.lock().unwrap().len() == 1).await;
}

#[tokio::test]
#[ignore = "integration"]
async fn accept_summon_runs_the_thread_on_the_pool_the_router_names() {
  let router_dir = tempfile::tempdir().unwrap();
  let command = router_command(
    &router_dir,
    "cat >/dev/null\nprintf '%s' '{\"routed\":true,\"backends\":[\"pool\"],\"reason\":\"no preference\"}'",
    &[],
  );
  let home = Home::with_router(command);
  let adapter = FakeAdapter::with_thread(&[]);
  let dyn_adapter: Arc<dyn ThreadAdapter> = adapter.clone();
  let (origin_value, block) = (origin(), summon_block());

  let sid =
    accept_summon(&dyn_adapter, &home.handles, summon(&origin_value, &block)).await.unwrap();

  let meta = home.meta(&sid).await;
  assert_eq!(meta.backend, "pool");
  assert_eq!(meta.extra("route"), Some(&json!({"backends": ["pool"], "reason": "no preference"})));
  settle(|| home.launches().len() == 1 && adapter.acks.lock().unwrap().len() == 1).await;
}

fn live_run(session_id: &str, run_id: &str) -> RunRecord {
  let mut run: RunRecord = serde_json::from_value(json!({
    "id": run_id,
    "session_id": session_id,
    "kind": "manager_turn",
    "input_event_ids": [],
    "started_at": UtcDateTime::now().to_str(),
  }))
  .expect("the run record deserializes");
  run.pid = Some(std::process::id());
  run.pid_start = Some(
    charliebot_core::proc_identity::read_pid_stat(std::process::id())
      .expect("the test process exists")
      .pid_start,
  );
  run
}

fn agent_caller(session_id: &str, run_id: &str) -> CallerIdentity {
  CallerIdentity::Agent {
    claims: RunTokenClaims {
      session_id: session_id.to_string(),
      run_id: run_id.to_string(),
      agent: "synthetic".into(),
    },
  }
}

fn completion_evidence() -> CompletionEvidence {
  CompletionEvidence {
    summary: "done".to_string(),
    result_refs: vec!["run:run-1".to_string()],
    run_ids: vec!["run-1".to_string()],
    review_run_ids: vec![],
    landing: None,
    user_finished: false,
  }
}

/// Register a live run of `session_id`, the run an agent self-archive names as its caller.
async fn register_live_run(home: &Home, session_id: &str, run_id: &str) {
  let guard = home.features.store.control_lock().await;
  home
    .features
    .store
    .register_run_locked(&guard, session_id, live_run(session_id, run_id), None)
    .await
    .unwrap();
}

/// Make `session_id` a due `ttl` session: its only activity is long past its TTL.
async fn make_due_ttl(home: &Home, session_id: &str) {
  session_archive::write_fields(&home.features.store, session_id, "ttl", Some(long_ago()))
    .await
    .unwrap();
}

/// End the run `run_id` of `session_id` at `ended_at`, as its last activity.
async fn end_run_at(home: &Home, session_id: &str, run_id: &str, ended_at: UtcDateTime) {
  let guard = home.features.store.control_lock().await;
  let mut outcome = RunOutcome::new(RunOutcomeKind::Success);
  outcome.ended_at = Some(ended_at);
  home
    .features
    .store
    .record_finish_locked(&guard, session_id, run_id, outcome)
    .await
    .expect("the run finishes");
}

#[tokio::test]
async fn reconcile_after_a_restart_with_self_mode_moves_every_thread_session_back_to_self() {
  charliebot_services::thread_origin::register_origin_field("fakechat", "fakechat_origin");
  let home = Home::new();
  home.thread_session("thread-open", origin()).await;
  home.thread_session("thread-archived", origin()).await;
  home.features.store.archive_session("thread-archived").await.unwrap();
  archive_policy::reconcile(&home.features).await.unwrap();
  for session_id in ["thread-open", "thread-archived"] {
    assert_eq!(
      session_archive::mode_of(&home.meta(session_id).await).unwrap().as_str(),
      "ttl",
      "{session_id}"
    );
  }

  let home = home.restarted("chat_threads:\n  archive_mode: self\n");
  archive_policy::reconcile(&home.features).await.unwrap();

  for session_id in ["thread-open", "thread-archived"] {
    assert_eq!(
      session_archive::mode_of(&home.meta(session_id).await).unwrap().as_str(),
      "self",
      "{session_id}"
    );
  }
}

#[tokio::test]
async fn a_thread_session_in_self_mode_archives_itself_when_its_completion_holds() {
  let home = Home::open(
    tempfile::tempdir().unwrap(),
    "chat_threads:\n  archive_mode: self\n",
    None,
    false,
    true,
  );
  home.thread_session("s1", origin()).await;
  assert_eq!(session_archive::mode_of(&home.meta("s1").await).unwrap(), ArchiveMode::SelfMode);
  register_live_run(&home, "s1", "run-1").await;

  let completion = home.handles.tasks.completion.clone();
  let (status, _) = completion
    .archive_task("s1", "self-archive", &completion_evidence(), &agent_caller("s1", "run-1"), false)
    .await
    .expect("self mode stores the close request");
  assert_eq!(status, 202);
  let dispatcher = home.handles.tasks.dispatch.clone();
  dispatcher.finish_run("s1", "run-1", RunOutcome::new(RunOutcomeKind::Success)).await.unwrap();

  assert_eq!(home.features.store.task_state("s1").unwrap(), "archived");
}

#[tokio::test]
async fn a_ttl_thread_session_and_a_web_manager_refuse_self_archive_and_the_scanner_archives_both()
{
  let home = Home::new();
  home.thread_session("s1", origin()).await;
  let web = home
    .features
    .store
    .create_task(
      CreateTask {
        request_id: "web-ttl".to_string(),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: None,
        name: Some("web".to_string()),
        backend: Some("synthetic-fakechat".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::System,
      Map::new(),
    )
    .await
    .unwrap();
  for session_id in ["s1", web.id.as_str()] {
    make_due_ttl(&home, session_id).await;
    register_live_run(&home, session_id, "run-1").await;
  }
  let completion = home.handles.tasks.completion.clone();
  for session_id in ["s1", web.id.as_str()] {
    let result = completion
      .archive_task(
        session_id,
        "self-archive",
        &completion_evidence(),
        &agent_caller(session_id, "run-1"),
        false,
      )
      .await;
    assert!(matches!(result, Err(StoreError::Conflict(_))), "{session_id} {result:?}");
  }
  assert_eq!(archive_scanner::scan_once(&home.handles.tasks).await.unwrap(), 0);

  for session_id in ["s1", web.id.as_str()] {
    end_run_at(&home, session_id, "run-1", long_ago()).await;
  }
  assert_eq!(archive_scanner::scan_once(&home.handles.tasks).await.unwrap(), 2);
  assert_eq!(home.features.store.task_state("s1").unwrap(), "archived");
  assert_eq!(home.features.store.task_state(&web.id).unwrap(), "archived");
}

// The attach routes and the connect backfill over listener files.

/// The fake origin of a thread: its channel and thread timestamp.
fn fake_origin(channel: &str, thread: &str) -> Value {
  json!({"channel_id": channel, "thread_ts": thread})
}

/// A stored thread message of the fake platform, for `arrival::store_messages`.
fn fake_message(id: &str, text: &str) -> ThreadMessage {
  ThreadMessage {
    author_name: None,
    id: id.to_string(),
    user: Some("u1".to_string()),
    text: text.to_string(),
    created_at: None,
    metadata: None,
    bot_id: None,
  }
}

impl Home {
  fn create_request(session_id: &str) -> CreateTask {
    CreateTask {
      request_id: format!("root-{session_id}"),
      task_parent_id: None,
      profile: TaskProfile::Manager,
      task: None,
      name: Some(format!("session {session_id}")),
      backend: None,
      group: None,
      session_id: Some(session_id.to_string()),
    }
  }

  /// A manager session with no origin and no listener.
  async fn plain_session(&self, session_id: &str) {
    self
      .features
      .store
      .create_task(Self::create_request(session_id), TaskCaller::System, Map::new())
      .await
      .expect("the session is created");
  }

  /// The listener file of `key` on the fake platform, as its session, label and read points.
  fn listener(&self, key: &str) -> Option<(String, String, BTreeMap<String, String>)> {
    let home = arrival::home_of(&self.features).expect("the home resolves");
    listener_files::read_listener(&home, "fakechat", key)
      .expect("the listener file reads")
      .map(|file| (file.session_id, file.label, file.read_points))
  }

  /// The fake-platform arrival inputs of `session_id` for the place `key`, as the session stores them.
  fn arrivals(&self, session_id: &str, key: &str) -> usize {
    self
      .events(session_id)
      .iter()
      .filter(|event| {
        event["type"] == event_types::AGENT_MESSAGE && event["fakechat"]["place"] == key
      })
      .count()
  }
}

#[tokio::test]
async fn an_arrival_stores_the_bot_marker_of_a_bot_post_and_no_marker_for_a_person() {
  let home = Home::new();
  home.thread_session("s1", fake_origin("c1", "t1")).await;
  let adapter: Arc<dyn ThreadAdapter> = FakeAdapter::with_thread(&[]);
  let bot = ThreadMessage {
    author_name: None,
    user: None,
    bot_id: Some("B_ALERT".to_string()),
    ..fake_message("201", "alert")
  };
  let messages = [bot, fake_message("202", "person")];
  arrival::store_messages(&adapter, &home.features, "s1", &fake_origin("c1", "t1"), &messages)
    .await
    .expect("the arrivals store");

  let stored = |id: &str| {
    home
      .events("s1")
      .into_iter()
      .find(|event| event["fakechat"]["message_id"] == id)
      .unwrap_or_else(|| panic!("the arrival {id} is stored"))
  };
  assert_eq!(stored("201")["fakechat"]["bot_id"], "B_ALERT");
  assert!(stored("202")["fakechat"].get("bot_id").is_none());
  assert_eq!(stored("202")["fakechat"]["sender_user_id"], "u1");
}

#[tokio::test]
async fn attach_refuses_a_held_place_then_moves_its_waiting_messages() {
  let home = Home::new();
  home.thread_session("s1", fake_origin("c1", "t1")).await;
  home.plain_session("s2").await;
  let adapter: Arc<dyn ThreadAdapter> = FakeAdapter::with_thread(&[]);
  let messages = [fake_message("101", "one"), fake_message("102", "two")];
  arrival::store_messages(&adapter, &home.features, "s1", &fake_origin("c1", "t1"), &messages)
    .await
    .expect("the arrivals store");
  assert_eq!(home.arrivals("s1", "c1-t1"), 2);

  let refused =
    attach::attach(&home.handles, "s2", "fakechat:c1-t1", Some("fakechat"), false, false)
      .await
      .expect_err("the holder keeps the place");
  assert_eq!(refused.status, StatusCode::CONFLICT);
  assert!(
    matches!(&refused.detail, ThreadDetail::Structured(body) if body["held_by"]["session_id"] == "s1")
  );

  let moved = attach::attach(&home.handles, "s2", "fakechat:c1-t1", Some("fakechat"), true, false)
    .await
    .expect("the move attaches");
  assert_eq!(moved["moved_from"], "s1");
  assert_eq!(moved["moved_messages"], 2);
  assert_eq!(home.listener("c1-t1").map(|(session, _, _)| session), Some("s2".to_string()));
  assert_eq!(home.arrivals("s2", "c1-t1"), 2);
  let waiting_in_s1 =
    home.handles.tasks.dispatch.pending_inputs("s1").expect("the pending inputs read");
  assert!(waiting_in_s1.iter().all(|event| event.to_value()["fakechat"]["place"] != "c1-t1"));
}

#[tokio::test]
async fn a_failed_sync_before_the_listener_move_keeps_the_file_and_the_retry_moves() {
  let home = Home::new();
  home.thread_session("s1", fake_origin("c1", "t1")).await;
  home.plain_session("s2").await;
  let adapter: Arc<dyn ThreadAdapter> = FakeAdapter::with_thread(&[]);
  let messages = [fake_message("101", "one"), fake_message("102", "two")];
  arrival::store_messages(&adapter, &home.features, "s1", &fake_origin("c1", "t1"), &messages)
    .await
    .expect("the arrivals store");

  // The move's facts — the listener_moved record and the copied inputs — lose their fsyncs, so the
  // listener file must not change.
  let from_fault = charliebot_store::write_faults::inject_append_sync_fault(
    &home.features.store,
    &home.features.store.chat_events_path("s1"),
    1,
    5,
  );
  let to_fault = charliebot_store::write_faults::inject_append_sync_fault(
    &home.features.store,
    &home.features.store.chat_events_path("s2"),
    1,
    5,
  );
  attach::attach(&home.handles, "s2", "fakechat:c1-t1", Some("fakechat"), true, false)
    .await
    .expect_err("the failed sync refuses the move");
  drop(from_fault);
  drop(to_fault);

  // The file still names the old session, and the rolled-back record left no listener_moved line.
  assert_eq!(home.listener("c1-t1").map(|(session, _, _)| session), Some("s1".to_string()));
  assert!(listener_events(&home, "s1").iter().all(|event| event["type"] != "listener_moved"));

  let moved = attach::attach(&home.handles, "s2", "fakechat:c1-t1", Some("fakechat"), true, false)
    .await
    .expect("the retry moves the place");
  assert_eq!(moved["moved_from"], "s1");
  assert_eq!(moved["moved_messages"], 2);
  assert_eq!(home.listener("c1-t1").map(|(session, _, _)| session), Some("s2".to_string()));
  assert_eq!(home.arrivals("s2", "c1-t1"), 2);
}

#[tokio::test]
async fn a_session_that_attaches_a_second_place_keeps_the_first() {
  let home = Home::new();
  home.plain_session("s2").await;
  attach::attach(&home.handles, "s2", "fakechat:c1-t1", Some("fakechat"), false, false)
    .await
    .expect("the first place attaches");
  attach::attach(&home.handles, "s2", "fakechat:c1-t2", Some("fakechat"), false, false)
    .await
    .expect("the second place attaches");
  for place in ["c1-t1", "c1-t2"] {
    assert_eq!(home.listener(place).map(|(session, _, _)| session), Some("s2".to_string()));
  }
}

/// The listener events of one session, in log order: the `listener` system events and the `listener_moved` records.
fn listener_events(home: &Home, session_id: &str) -> Vec<Value> {
  home
    .events(session_id)
    .into_iter()
    .filter(|event| event["subtype"] == "listener" || event["type"] == "listener_moved")
    .collect()
}

#[tokio::test]
async fn the_listener_events_name_their_kind_place_scope_and_count_and_dirty_both_rows() {
  let home = Home::new();
  home.thread_session("s1", fake_origin("c1", "t1")).await;
  home.plain_session("s2").await;
  home.plain_session("s3").await;
  attach::attach(&home.handles, "s3", "fakechat:c1-t9", Some("fakechat"), false, false)
    .await
    .expect("s3 attaches");
  assert_eq!(listener_events(&home, "s3").last().expect("an attach event")["kind"], "attached");

  let adapter: Arc<dyn ThreadAdapter> = FakeAdapter::with_thread(&[]);
  let messages = [fake_message("101", "one"), fake_message("102", "two")];
  arrival::store_messages(&adapter, &home.features, "s1", &fake_origin("c1", "t1"), &messages)
    .await
    .expect("the arrivals store");
  charliebot_store::sidebar_state::discard_dirty(&[
    "s1".to_string(),
    "s2".to_string(),
    "s3".to_string(),
  ]);

  attach::attach(&home.handles, "s2", "fakechat:c1-t1", Some("fakechat"), true, false)
    .await
    .expect("the move attaches");
  let departed = listener_events(&home, "s1").last().expect("the holder's departure").clone();
  assert_eq!(departed["type"], "listener_moved");
  assert_eq!(departed["kind"], "moved_away");
  assert_eq!(departed["label"], "fake c1-t1");
  assert_eq!(departed["scope"], "thread");
  assert_eq!(departed["to_session_id"], "s2");
  assert_eq!(departed["input_ids"].as_array().map(Vec::len), Some(2));
  let arrived = listener_events(&home, "s2").last().expect("the arrival").clone();
  assert_eq!(arrived["kind"], "moved_here");
  assert_eq!(arrived["count"], 2);
  assert_eq!(arrived["from_session_id"], "s1");
  assert!(
    charliebot_store::sidebar_state::is_dirty("s1")
      && charliebot_store::sidebar_state::is_dirty("s2")
  );

  attach::attach(&home.handles, "s2", "fakechat:c1-t2", Some("fakechat"), false, false)
    .await
    .expect("s2 adds a second place");
  let newest = listener_events(&home, "s2").last().expect("the attach").clone();
  assert_eq!(newest["kind"], "attached", "the first place leaves no departure event");
  assert_eq!(home.handles.tasks.dispatch.pending_inputs("s2").expect("reads").len(), 2);

  attach::remove(&home.handles, "s2", "fakechat", "c1-t2").await.expect("s2 removes one place");
  let removed = listener_events(&home, "s2").last().expect("the removal").clone();
  assert_eq!(removed["kind"], "removed");
  assert_eq!(removed["label"], "fake c1-t2");
  assert_eq!(removed["input_ids"].as_array().map(Vec::len), Some(0), "no message was waiting");
  assert_eq!(
    home.handles.tasks.dispatch.pending_inputs("s2").expect("reads").len(),
    2,
    "the other place keeps its waiting messages"
  );
  let gone = attach::remove(&home.handles, "s2", "fakechat", "c1-t2").await.expect_err("refused");
  assert_eq!(gone.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn attach_answers_422_for_a_link_no_platform_claims_or_a_wrong_platform() {
  let home = Home::new();
  home.plain_session("s2").await;
  let unclaimed = attach::attach(&home.handles, "s2", "https://example.com/x", None, false, false)
    .await
    .expect_err("no platform claims it");
  assert_eq!(unclaimed.status, StatusCode::UNPROCESSABLE_ENTITY);
  let wrong = attach::attach(&home.handles, "s2", "fakechat:c1-t1", Some("slack"), false, false)
    .await
    .expect_err("slack has no hook here");
  assert_eq!(wrong.status, StatusCode::UNPROCESSABLE_ENTITY);
  assert_eq!(home.listener("c1-t1"), None);
}

#[tokio::test]
async fn an_ordinary_session_keeps_its_archive_mode_across_a_restart() {
  let home = Home::new();
  home.plain_session("plain").await;
  archive_policy::reconcile(&home.features).await.unwrap();
  let before = session_archive::mode_of(&home.meta("plain").await).unwrap().as_str().to_string();

  let home = home.restarted("chat_threads:\n  archive_mode: self\n");
  archive_policy::reconcile(&home.features).await.unwrap();

  assert_eq!(session_archive::mode_of(&home.meta("plain").await).unwrap().as_str(), before);
}

#[tokio::test]
async fn a_thread_session_and_its_move_target_keep_their_archive_mode_when_a_place_moves() {
  charliebot_services::thread_origin::register_origin_field("fakechat", "fakechat_origin");
  let home = Home::new();
  home.thread_session("s1", fake_origin("c1", "t1")).await;
  home.plain_session("s2").await;
  archive_policy::reconcile(&home.features).await.unwrap();
  let s1_before = session_archive::mode_of(&home.meta("s1").await).unwrap().as_str().to_string();
  let s2_before = session_archive::mode_of(&home.meta("s2").await).unwrap().as_str().to_string();
  assert_eq!(s1_before, "ttl");

  attach::attach(&home.handles, "s2", "fakechat:c1-t1", Some("fakechat"), true, false)
    .await
    .expect("the move attaches");

  assert_eq!(home.listener("c1-t1").map(|(session, _, _)| session), Some("s2".to_string()));
  assert_eq!(session_archive::mode_of(&home.meta("s1").await).unwrap().as_str(), s1_before);
  assert_eq!(session_archive::mode_of(&home.meta("s2").await).unwrap().as_str(), s2_before);
}

#[tokio::test]
async fn a_session_with_no_origin_or_listener_ends_its_run_without_error() {
  let home = Home::new();
  home.plain_session("plain").await;
  register_live_run(&home, "plain", "run-1").await;

  let dispatcher = home.handles.tasks.dispatch.clone();
  dispatcher
    .finish_run("plain", "run-1", RunOutcome::new(RunOutcomeKind::Success))
    .await
    .expect("the run ends without a platform call");
}

/// The four messages at 18:49:32 and the one at 18:50:05 make two turns. Each arrival re-arms its batch with the quiet
/// delay from its own time (`batch_delay_seconds`), so the four share one fire time, and 18:50:05 comes after that
/// batch fired and opens a second.
#[test]
fn the_messages_at_1849_32_and_1850_05_make_two_turns() {
  use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};
  let at = |clock: &str| OffsetDateTime::parse(clock, &Rfc3339).expect("the instant parses");
  let fire_at = |now: OffsetDateTime, chain_start: OffsetDateTime| {
    now + Duration::seconds(batch_delay_seconds(now, chain_start))
  };
  let first = at("2026-12-03T18:49:32Z");
  for _ in 0..4 {
    assert_eq!(
      fire_at(first, first),
      at("2026-12-03T18:49:42Z"),
      "the four arrivals share one fire time"
    );
  }
  let late = at("2026-12-03T18:50:05Z");
  assert!(late > at("2026-12-03T18:49:42Z"), "18:50:05 comes after the first batch fired");
  assert_eq!(fire_at(late, late), at("2026-12-03T18:50:15Z"), "18:50:05 opens the second batch");
}

#[tokio::test]
async fn an_ack_succeeds_in_a_clone_whose_history_holds_a_finished_turn() {
  let home = Home::new();
  home.thread_session("s1", origin()).await;
  home.launch_run("s1", "source-run", &["source-input"], &UtcDateTime::now().to_str());
  home.append("s1", json!({"type": event_types::MASTER_DONE, "run_id": "source-run"})).await;
  let clone = home.features.store.fork_session("s1", None, None).await.expect("the clone forks");
  home.unlisten(&origin()).await;
  home.listen_on(&FAKECHAT, &clone.id, &origin(), None).await;
  let adapter: Arc<dyn ThreadAdapter> = FakeAdapter::with_thread(&[("99", "a")]);

  let readback = ack_messages(&adapter, &home.handles, &clone.id, None, &["99".to_string()])
    .await
    .expect("the ack answers");

  assert_eq!(readback, json!({"acked": 1, "read_point_id": "99"}));
}

/// The writes that read a listener file ahead of the control lock and decide on the file read under it.
#[derive(Clone, Copy, Debug)]
enum PlaceWrite {
  Ack,
  Claim,
  Release,
  Attach,
  Land,
}

#[tokio::test]
#[ignore = "integration"]
async fn a_place_taken_while_a_write_waits_for_the_lock_stays_with_its_taker() {
  use PlaceWrite::{Ack, Attach, Claim, Land, Release};
  for write in [Ack, Claim, Release, Attach, Land] {
    let home = Home::new();
    let origin = fake_origin("c1", "t1");
    home.thread_session("s1", origin.clone()).await;
    home.thread_session("s2", fake_origin("c1", "t2")).await;
    if matches!(write, PlaceWrite::Attach) {
      home.unlisten(&origin).await;
    }
    let lists = arrival::home_of(&home.features).unwrap();
    let key = fake_listener_key(&origin).unwrap();

    let guard = home.features.store.control_lock().await;
    let task = tokio::spawn({
      let (features, handles) = (Arc::clone(&home.features), Arc::clone(&home.handles));
      let (origin, key) = (origin.clone(), key.clone());
      async move {
        match write {
          PlaceWrite::Ack => {
            let held =
              arrival::advance_read_point(&features, &FAKECHAT, &origin, "s1", "100").await;
            assert!(!held.unwrap());
          }
          PlaceWrite::Claim => {
            arrival::claim_thread_for_mention(&FAKECHAT, &features, "s1", &origin, "fake", "100")
              .await
              .unwrap();
          }
          PlaceWrite::Release => {
            let kind = event_types::LISTENER_REMOVED;
            let released = attach::release(&handles, "s1", "fakechat", &key, kind, true).await;
            assert_eq!(released.unwrap(), None);
          }
          PlaceWrite::Attach => {
            let link = "fakechat:c1-t1";
            let refused =
              attach::attach(&handles, "s1", link, Some("fakechat"), false, false).await;
            assert_eq!(refused.expect_err("the place is held").status, StatusCode::CONFLICT);
          }
          PlaceWrite::Land => {
            let fake = FakeAdapter::with_thread(&[("100", "hello")]);
            let message = fake.thread.lock().unwrap()[0].clone();
            let adapter: Arc<dyn ThreadAdapter> = fake;
            let target = arrival::Target {
              session_id: "s1".to_string(),
              key,
              read_key: "t1".to_string(),
              thread: true,
            };
            let landed =
              arrival::land(&adapter, &features, &target, &origin, &message, false).await;
            assert!(landed.unwrap().is_none());
          }
        }
      }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let taken = ListenerFile {
      session_id: "s2".to_string(),
      label: "fake".to_string(),
      read_points: BTreeMap::new(),
    };
    listener_files::write_listener(&lists, "fakechat", &key, &taken, &guard).unwrap();
    guard.release().await.unwrap();
    task.await.unwrap();

    let file = listener_files::read_listener(&lists, "fakechat", &key).unwrap().unwrap();
    assert_eq!((file.session_id.as_str(), file.read_points.len()), ("s2", 0), "{write:?}");
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn a_request_event_stored_while_its_write_waits_for_the_lock_is_replayed() {
  let home = Home::new();
  home.thread_session("s1", fake_origin("c1", "t1")).await;
  let event_id = charliebot_store::control_events::stable_request_event_id("s1", "request-1");

  let guard = home.features.store.control_lock().await;
  let write = tokio::spawn({
    let features = Arc::clone(&home.features);
    async move {
      persist_request_event(&features, "s1", "request-1", "system", "notice", Map::new()).await
    }
  });
  tokio::time::sleep(Duration::from_millis(300)).await;
  let event =
    json!({"id": event_id, "request_id": "request-1", "type": "system", "content": "notice"});
  home.features.store.append_chat_event_locked(&guard, "s1", event).unwrap();
  guard.release().await.unwrap();
  write.await.unwrap().unwrap();

  let stored = home.events("s1").into_iter().filter(|event| event["id"] == event_id.as_str());
  assert_eq!(stored.count(), 1);
}

#[tokio::test]
#[ignore = "integration"]
async fn a_session_archived_while_an_inbound_record_waits_for_the_lock_takes_none() {
  let home = Home::new();
  home.thread_session("s1", fake_origin("c1", "t1")).await;

  let guard = home.features.store.control_lock().await;
  let record = tokio::spawn({
    let features = Arc::clone(&home.features);
    async move { crate::archive_policy::record_inbound(&features, "s1").await }
  });
  tokio::time::sleep(Duration::from_millis(300)).await;
  let event = charliebot_store::control_events::archived_close_event(
    "s1",
    "synthetic-archive",
    "archived by the user",
    None,
    None,
    None,
    charliebot_store::control_events::ACTOR_USER,
    &[],
    &[],
  );
  home.features.store.append_control_fact(&guard, "s1", event).await.unwrap();
  home.features.store.invalidate_tree_index();
  guard.release().await.unwrap();

  assert!(!record.await.unwrap().unwrap());
}

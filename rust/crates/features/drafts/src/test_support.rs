//! Fixtures for the draft route tests: a temporary home, a synthetic draft platform, and a session node.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use charliebot_agents::backend_pool::build_pool;
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::event_types::{AI_AUTO_REPLY_PREFIX, without_ai_auto_reply_prefix};
use charliebot_services::backend::{
  AgentBackend, BackendFactory, BackendTraits, BackendTypeRegistration, LaunchArgs, ResumeStyle,
  ReviewImageReads,
};
use charliebot_services::draft::{
  AnswerVerdict, DraftContext, DraftFailureOutcome, DraftPlatform, DraftPlatformFactory,
  DraftSendFailure, DraftSent, EMPTY_BODY, Held,
};
use charliebot_services::hooks::PageAnswerClose;
use charliebot_services::taste_hooks::{ApproverAnswer, PageForksReader};
use charliebot_services::{FeatureContext, HookError, Late, RuntimeHooks, test_home};
use charliebot_session_api::build_handles;
use charliebot_store::compact::CompactValue;
use charliebot_store::metadata::{TaskProfile, UtcDateTime};
use charliebot_store::{ChatEvent, CreateTask, Store, StoreResult, TaskCaller};
use charliebot_tasks::dispatch::DispatchExecutor;
use charliebot_tasks::task_runtime::TaskRuntime;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};
use tempfile::TempDir;
use tokio::sync::Notify;

/// The access key the fixture's `credentials.yaml` holds.
pub const ACCESS_KEY: &str = "synthetic-access-key";

/// The backend option the fixture's `config.yaml` names.
pub const BACKEND_ID: &str = "synthetic-a";

/// What one send of the synthetic platform does.
#[derive(Clone)]
pub enum Reply {
  Sent,
  Failed { detail: String, outcome: DraftFailureOutcome },
  Delayed { millis: u64, then: Box<Reply> },
  Gated(Arc<Gate>),
}

/// The two signals of a held post: the platform reports that it has the message, and the test lets it succeed.
#[derive(Default)]
pub struct Gate {
  pub entered: Notify,
  pub release: Notify,
}

impl Reply {
  /// A successful send that reports the synthetic sender.
  pub fn sent() -> Reply {
    Reply::Sent
  }

  /// A platform error response.
  pub fn rejected(detail: &str) -> Reply {
    Reply::Failed { detail: detail.to_string(), outcome: DraftFailureOutcome::Rejected }
  }

  /// A timeout or lost response.
  pub fn unknown(detail: &str) -> Reply {
    Reply::Failed { detail: detail.to_string(), outcome: DraftFailureOutcome::Unknown }
  }

  /// A success that lands after `millis`, so a concurrent second send overlaps the first.
  pub fn delayed(millis: u64) -> Reply {
    Reply::Delayed { millis, then: Box::new(Reply::Sent) }
  }
}

/// One recorded send.
#[derive(Clone, Debug, PartialEq)]
pub struct Call {
  pub target: Value,
  pub body: String,
}

/// A platform that records every send and answers the scripted replies in order. An unscripted send succeeds.
/// Its agent-send check gives the held verdict when one is set, and sends otherwise. A target with `decision: true` is
/// the operator's own decision: it waits for their click or rests on their own words, and it needs no text.
#[derive(Default)]
pub struct SyntheticPlatform {
  calls: Mutex<Vec<Call>>,
  replies: Mutex<VecDeque<Reply>>,
  answer: Mutex<Option<Held>>,
  answer_checks: Mutex<Vec<Option<String>>>,
}

impl SyntheticPlatform {
  pub fn scripted(replies: Vec<Reply>) -> Arc<Self> {
    Arc::new(Self { replies: Mutex::new(replies.into()), ..Self::default() })
  }

  /// A platform whose agent-send check holds every send with `held`.
  pub fn holding(held: Held) -> Arc<Self> {
    Arc::new(Self { answer: Mutex::new(Some(held)), ..Self::default() })
  }

  pub fn calls(&self) -> Vec<Call> {
    self.calls.lock().expect("the call log mutex is not poisoned").clone()
  }

  /// The `answers` that each agent-send check received, in order.
  pub fn answer_checks(&self) -> Vec<Option<String>> {
    self.answer_checks.lock().expect("the check log mutex is not poisoned").clone()
  }

  fn next_reply(&self) -> Reply {
    self
      .replies
      .lock()
      .expect("the reply queue mutex is not poisoned")
      .pop_front()
      .unwrap_or(Reply::Sent)
  }
}

impl DraftPlatform for SyntheticPlatform {
  fn name(&self) -> &'static str {
    "synthetic"
  }

  fn validate_target(&self, target: &Value) -> Result<Value, String> {
    match target.get("channel").and_then(Value::as_str) {
      Some(channel) if !channel.is_empty() => Ok(if self.operator_only(target) {
        json!({"channel": channel, "decision": true})
      } else {
        json!({"channel": channel})
      }),
      _ => Err("target.channel must be a non-empty string".to_string()),
    }
  }

  fn operator_only(&self, target: &Value) -> bool {
    target.get("decision") == Some(&json!(true))
  }

  fn asked_hold<'a>(
    &'a self,
    _target: &'a Value,
    _asked_at: UtcDateTime,
    _reading: BoxFuture<'a, Result<String, String>>,
  ) -> BoxFuture<'a, Option<String>> {
    Box::pin(async { None })
  }

  fn reply_line<'a>(
    &'a self,
    _home: &'a Path,
    _store: &'a Store,
    session_id: &'a str,
    _target: &'a Value,
    _url: &'a str,
  ) -> BoxFuture<'a, Option<String>> {
    Box::pin(async move { Some(format!("reply line for {session_id}")) })
  }

  fn check_body(&self, target: &Value, body: &str) -> Result<(), String> {
    if body.trim().is_empty() && !self.operator_only(target) {
      return Err(EMPTY_BODY.to_string());
    }
    Ok(())
  }

  fn target_label(&self, target: &Value) -> String {
    format!("Channel {}", target.get("channel").and_then(Value::as_str).unwrap_or_default())
  }

  fn held_body<'a>(&self, body: &'a str) -> Option<&'a str> {
    body.starts_with(AI_AUTO_REPLY_PREFIX).then(|| without_ai_auto_reply_prefix(body))
  }

  fn check_answer<'a>(
    &'a self,
    _target: &'a Value,
    answers: Option<&'a str>,
  ) -> BoxFuture<'a, Result<AnswerVerdict, String>> {
    Box::pin(async move {
      self
        .answer_checks
        .lock()
        .expect("the check log mutex is not poisoned")
        .push(answers.map(str::to_string));
      let verdict = match self.answer.lock().expect("the answer mutex is not poisoned").clone() {
        Some(held) => AnswerVerdict::Held(held),
        None => AnswerVerdict::Send,
      };
      Ok(verdict)
    })
  }

  fn send<'a>(
    &'a self,
    target: &'a Value,
    body: &'a str,
  ) -> BoxFuture<'a, Result<DraftSent, DraftSendFailure>> {
    Box::pin(async move {
      self
        .calls
        .lock()
        .expect("the call log mutex is not poisoned")
        .push(Call { target: target.clone(), body: body.to_string() });
      match self.next_reply() {
        Reply::Sent => Ok(sent()),
        Reply::Failed { detail, outcome } => Err(DraftSendFailure { detail, outcome }),
        Reply::Delayed { millis, then } => {
          tokio::time::sleep(Duration::from_millis(millis)).await;
          match *then {
            Reply::Sent => Ok(sent()),
            Reply::Failed { detail, outcome } => Err(DraftSendFailure { detail, outcome }),
            Reply::Delayed { .. } | Reply::Gated(_) => {
              unreachable!("a delay ends in a plain reply")
            }
          }
        }
        Reply::Gated(gate) => {
          gate.entered.notify_one();
          gate.release.notified().await;
          Ok(sent())
        }
      }
    })
  }
}

fn sent() -> DraftSent {
  DraftSent {
    sender: "U0SYNTHETIC".to_string(),
    url: "https://chat.example/archives/C1/p1".to_string(),
  }
}

thread_local! {
  static CURRENT_PLATFORM: RefCell<Option<Arc<SyntheticPlatform>>> = const { RefCell::new(None) };
}

fn register_test_platform(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  let platform =
    CURRENT_PLATFORM.with(|slot| slot.borrow().clone()).expect("the fixture installed a platform");
  let factory: DraftPlatformFactory =
    Arc::new(move |_context: &DraftContext| Ok(platform.clone() as Arc<dyn DraftPlatform>));
  registry.draft_platform("synthetic", factory)
}

struct NeverBuilt;

impl BackendFactory for NeverBuilt {
  fn build(
    &self,
    _option: Option<&BackendOption>,
    _cfg: &CharlieBotConfig,
    _launch: LaunchArgs,
  ) -> anyhow::Result<Box<dyn AgentBackend>> {
    anyhow::bail!("the drafts test backend is never launched")
  }
}

fn register_test_backend(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.backend_type(BackendTypeRegistration {
    type_name: "synthetic",
    traits: BackendTraits {
      resume: ResumeStyle::CliFlag,
      restart_reattach: false,
      preassigned_session_id: false,
      family_prefix: None,
      manual_compact: false,
      compact_hint: None,
      resume_reloads_instructions: true,
      worker_resume_reloads_instructions: false,
      review_image_reads: ReviewImageReads::None,
    },
    option_model: |_| Ok(()),
    factory: Arc::new(NeverBuilt),
    lifecycle: None,
    translate_fallback: false,
  })
}

/// The takeoff item `item-a` of every session that holds the page `artifacts/waiting_a.html`.
fn takeoff_pages<'a>(
  features: &'a FeatureContext,
  session_id: &'a str,
) -> BoxFuture<'a, anyhow::Result<Vec<(String, PathBuf)>>> {
  let page = features.store.session_dir(session_id).join("artifacts/waiting_a.html");
  Box::pin(async move { Ok(vec![("item-a".to_string(), page)]) })
}

fn no_answered_items<'a>(
  _features: &'a FeatureContext,
  _session_id: &'a str,
  _content: &'a str,
) -> BoxFuture<'a, anyhow::Result<Vec<String>>> {
  Box::pin(async { Ok(Vec::new()) })
}

fn no_notice<'a>(
  _features: &'a FeatureContext,
  _session_id: &'a str,
) -> BoxFuture<'a, anyhow::Result<()>> {
  Box::pin(async { Ok(()) })
}

/// A page's open forks: one when its text holds `OPEN-FORK`.
struct MarkedForks;

impl PageForksReader for MarkedForks {
  fn open_fork_questions(&self, _page: &Path) -> anyhow::Result<Vec<String>> {
    Ok(Vec::new())
  }

  fn open_fork_numbers(&self, page: &Path) -> anyhow::Result<Vec<Option<String>>> {
    Ok(if std::fs::read_to_string(page)?.contains("OPEN-FORK") { vec![None] } else { Vec::new() })
  }

  fn settled_lines(&self, _page: &Path) -> anyhow::Result<Vec<String>> {
    Ok(Vec::new())
  }

  fn numbered_questions(&self, _page: &Path) -> anyhow::Result<Vec<(String, String)>> {
    Ok(Vec::new())
  }

  fn approver_answers(&self, _page: &Path) -> anyhow::Result<Vec<ApproverAnswer>> {
    Ok(Vec::new())
  }
}

fn register_test_page_reads(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.register_page_forks(Arc::new(MarkedForks))?;
  registry.register_page_answer_close(PageAnswerClose {
    answered_items: no_answered_items,
    notify_answered: no_notice,
    takeoff_pages,
  })
}

/// A temporary home with the drafts package and the synthetic platform registered.
pub fn home(platform: Arc<SyntheticPlatform>) -> (TempDir, Arc<FeatureContext>, Arc<TaskRuntime>) {
  CURRENT_PLATFORM.with(|slot| *slot.borrow_mut() = Some(platform));
  let home = tempfile::tempdir().expect("a temporary home");
  std::fs::write(
    home.path().join("credentials.yaml"),
    format!("charliebot:\n  access_key: {ACCESS_KEY}\n"),
  )
  .expect("the credentials file");
  std::fs::write(
    home.path().join("config.yaml"),
    format!("backends:\n  options:\n    - {{id: {BACKEND_ID}, label: Synthetic, type: synthetic, model: model-a}}\n"),
  )
  .expect("the config file");
  let tasks = Late::default();
  let mut registry = RuntimeHooks::new();
  registry
    .install_package("features.drafts", |hooks| crate::register(hooks, &tasks))
    .expect("the drafts package registers");
  registry
    .install_package("test.backend", register_test_backend)
    .expect("the test backend registers");
  registry
    .install_package("test.platform", register_test_platform)
    .expect("the test platform registers");
  registry
    .install_package("features.taste", charliebot_taste::register)
    .expect("the taste package registers");
  registry
    .install_package("test.page_reads", register_test_page_reads)
    .expect("the page reads register");
  CURRENT_PLATFORM.with(|slot| *slot.borrow_mut() = None);
  let features = test_home::features_over(home.path(), Arc::new(registry));
  let handles = build_handles(
    Arc::clone(&features),
    build_pool(home.path(), Arc::clone(&features.hooks), false),
  );
  tasks.set(Arc::clone(&handles.tasks));
  (home, features, Arc::clone(&handles.tasks))
}

/// One manager session node's id, created on the fixture.
pub async fn create_session(features: &FeatureContext, name: &str) -> String {
  let meta = features
    .store
    .create_task(
      CreateTask {
        request_id: name.to_string(),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: None,
        name: Some(name.to_string()),
        backend: Some(BACKEND_ID.to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::System,
      Map::new(),
    )
    .await
    .expect("a synthetic session node");
  meta.id
}

/// One launch the recording executor was asked to make.
#[derive(Clone, Debug, PartialEq)]
pub struct Launch {
  pub session_id: String,
  pub input_types: Vec<String>,
}

/// The executor that records each launch request and answers with a synthetic run id.
#[derive(Default)]
pub struct RecordingExecutor {
  launches: Mutex<Vec<Launch>>,
}

impl RecordingExecutor {
  pub fn launches(&self) -> Vec<Launch> {
    self.launches.lock().expect("the launch log mutex is not poisoned").clone()
  }
}

impl DispatchExecutor for RecordingExecutor {
  fn launch<'a>(
    &'a self,
    session_id: &'a str,
    pending_inputs: &'a [ChatEvent],
    _launch_run_id: Option<&'a str>,
  ) -> BoxFuture<'a, StoreResult<Option<String>>> {
    Box::pin(async move {
      let input_types = pending_inputs
        .iter()
        .map(|event| {
          event.get("type").and_then(CompactValue::as_str).unwrap_or_default().to_string()
        })
        .collect();
      self
        .launches
        .lock()
        .expect("the launch log mutex is not poisoned")
        .push(Launch { session_id: session_id.to_string(), input_types });
      Ok(Some(format!("run-{}", self.launches.lock().unwrap().len())))
    })
  }
}

/// The recorder installed as the task dispatcher's executor, so each launch is recorded and no agent starts.
pub fn install_wake_recorder(tasks: &TaskRuntime) -> Arc<RecordingExecutor> {
  let recorder = Arc::new(RecordingExecutor::default());
  tasks.dispatch.set_executor(Some(recorder.clone()));
  recorder
}

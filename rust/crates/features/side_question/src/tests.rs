//! The route over a temporary home, with a backend whose side fork is a shell script. `restart_tests` covers what the
//! route reads from disk after a restart, over the Claude backend.

use std::cell::RefCell;
use std::fs;
use std::future::{Future, poll_fn};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use anyhow::bail;
use axum::body::{Body, to_bytes};
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_services::backend::{
  AgentBackend, BackendFactory, BackendLifecycle, BackendTraits, BackendTypeRegistration, Env,
  LaunchArgs, RecordedRequest, ResumeStyle, ReviewImageReads, SideAnswer, SideCommand, SideFork,
  SideForkRequest, SideRefusal, SideUsage,
};
use charliebot_services::{HookError, RuntimeHooks, test_home};
use charliebot_store::metadata::{SessionMetadata, TaskProfile, UtcDateTime};
use charliebot_tasks::master_state::{LiveConversation, RequestIdentity, RunTracking};
use charliebot_tasks::task_runtime::TaskRuntime;
use charliebot_tasks::test_support::task_runtime_over;
use http::{Request, StatusCode};
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

/// What the fake fork does: its refusal, or the shell script its process runs.
#[derive(Default)]
struct Fake {
  refusal: Mutex<Option<SideRefusal>>,
  script: Mutex<String>,
}

impl SideFork for Fake {
  fn command(
    &self,
    request: SideForkRequest<'_>,
  ) -> anyhow::Result<Result<SideCommand, SideRefusal>> {
    if let Some(refusal) = *self.refusal.lock().unwrap() {
      return Ok(Err(refusal));
    }
    let script = self.script.lock().unwrap().clone();
    Ok(Ok(SideCommand {
      argv: vec!["/bin/sh".to_string(), "-c".to_string(), script],
      env: request.base_env.clone(),
    }))
  }

  fn tools_note(&self) -> &'static str {
    "No tools."
  }

  fn pinned_login(&self, _option: &BackendOption) -> anyhow::Result<Option<String>> {
    Ok(None)
  }

  fn held_login(
    &self,
    _option: &BackendOption,
    recorded: Option<String>,
  ) -> anyhow::Result<Option<String>> {
    Ok(recorded)
  }

  fn records_requests(&self) -> bool {
    true
  }

  fn recorded_request(
    &self,
    _cfg: &CharlieBotConfig,
    _option: &BackendOption,
    _native_id: &str,
    _base_env: &Env,
  ) -> anyhow::Result<Option<RecordedRequest>> {
    Ok(None)
  }

  fn cache_ttl(&self) -> Duration {
    Duration::from_secs(3600)
  }

  fn cache_expired(&self, _last_request_at: Option<UtcDateTime>) -> bool {
    false
  }

  fn answer(&self, stdout: &str, _model: &str) -> anyhow::Result<SideAnswer> {
    Ok(SideAnswer {
      answer: stdout.to_string(),
      usage: Some(SideUsage { cache_read: 90, cache_write: 5, input: 5, output: 3 }),
      cost_usd: None,
    })
  }
}

struct Lifecycle(Arc<Fake>);

impl BackendLifecycle for Lifecycle {
  fn side_fork(&self, _option: &BackendOption) -> anyhow::Result<Option<Arc<dyn SideFork>>> {
    Ok(Some(Arc::clone(&self.0) as Arc<dyn SideFork>))
  }
}

struct NeverBuilt;

impl BackendFactory for NeverBuilt {
  fn build(
    &self,
    _option: Option<&BackendOption>,
    _cfg: &CharlieBotConfig,
    _launch: LaunchArgs,
  ) -> anyhow::Result<Box<dyn AgentBackend>> {
    bail!("a side question builds no backend")
  }
}

thread_local! {
  static PENDING: RefCell<Option<Arc<Fake>>> = const { RefCell::new(None) };
}

fn register_types(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  let fake = PENDING.with(|slot| slot.borrow_mut().take()).expect("a fake is pending");
  for (type_name, lifecycle) in [
    ("forkable", Some(Arc::new(Lifecycle(fake)) as Arc<dyn BackendLifecycle>)),
    ("unforkable", None),
  ] {
    registry.backend_type(BackendTypeRegistration {
      type_name,
      traits: BackendTraits {
        resume: ResumeStyle::NativeId,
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
      lifecycle,
      translate_fallback: false,
    })?;
  }
  Ok(())
}

struct Home {
  dir: TempDir,
  fake: Arc<Fake>,
  tasks: Arc<TaskRuntime>,
}

impl Home {
  fn new() -> Self {
    let dir = tempfile::tempdir().unwrap();
    let fake = Arc::new(Fake::default());
    PENDING.with(|slot| *slot.borrow_mut() = Some(Arc::clone(&fake)));
    let mut registry = RuntimeHooks::new();
    registry.install_package("fake", register_types).unwrap();
    let options = ["forkable", "unforkable"]
      .map(|kind| format!("    - {{id: {kind}, label: {kind}, type: {kind}, model: m}}\n"))
      .concat()
      + "    - {id: forkable-other, label: other, type: forkable, model: n}\n";
    let config = format!(
      "server:\n  session_memory_max_mb: 0\n  session_tasks_max: 0\nbackends:\n  options:\n{options}"
    );
    fs::write(dir.path().join("config.yaml"), config).unwrap();
    let env = Env::from([("PATH".to_string(), "/bin:/usr/bin".to_string())]);
    let features = test_home::features_at(dir.path(), dir.path(), env, Arc::new(registry));
    let tasks = task_runtime_over(features);
    Self { dir, fake, tasks }
  }

  fn session(&self, profile: TaskProfile, backend: &str, conversation: Option<&str>) {
    let mut meta = SessionMetadata::new("s", "S", profile);
    meta.backend = backend.to_string();
    meta.native_backend = conversation.map(|_| backend.to_string());
    meta.cc_session_id = conversation.map(str::to_string);
    let slots = self.tasks.features.hooks.metadata_slots();
    let path = self.tasks.features.store.metadata_path("s");
    fs::create_dir_all(path.parent().unwrap().join("data")).unwrap();
    fs::write(path, meta.to_json_string(&slots, true)).unwrap();
    self
      .tasks
      .queue
      .record_request("s", RequestIdentity { account_label: None, model: "m".into() });
  }

  async fn ask(&self) -> (StatusCode, Value) {
    let request = Request::post("/api/sessions/s/side-question")
      .header("content-type", "application/json")
      .body(Body::from(json!({"question": "why?"}).to_string()))
      .unwrap();
    let response = crate::entry::routes(Arc::clone(&self.tasks)).oneshot(request).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
  }

  fn marker(&self) -> PathBuf {
    self.dir.path().join("started")
  }

  fn run_script(&self, rest: &str) {
    *self.fake.script.lock().unwrap() = format!("echo $$ > {}; {rest}", self.marker().display());
  }
}

#[tokio::test]
async fn each_refusal_names_its_reason_and_starts_no_process() {
  let cases = [
    (TaskProfile::Worker, "forkable", Some("native"), None, "not_manager"),
    (TaskProfile::Manager, "unforkable", Some("native"), None, "not_supported"),
    (TaskProfile::Manager, "forkable", None, None, "no_conversation"),
    (
      TaskProfile::Manager,
      "forkable",
      Some("native"),
      Some(SideRefusal::CacheExpired),
      "cache_expired",
    ),
  ];
  for (profile, backend, conversation, refusal, reason) in cases {
    let home = Home::new();
    home.session(profile, backend, conversation);
    home.run_script("echo answer");
    *home.fake.refusal.lock().unwrap() = refusal;

    let (status, body) = home.ask().await;

    assert_eq!((status, body["reason"].as_str()), (StatusCode::CONFLICT, Some(reason)), "{body}");
    assert!(!home.marker().exists(), "{reason} started a process");
  }
}

#[tokio::test]
async fn a_new_model_or_account_is_refused_until_it_has_made_a_request() {
  let home = Home::new();
  home.session(TaskProfile::Manager, "forkable", Some("native"));
  home.run_script("echo answer");
  let refused = |body: Value| assert_eq!(body["reason"], "account_or_model_changed", "{body}");

  // Between turns: the session moved to an option of another model.
  let path = home.tasks.features.store.metadata_path("s");
  let text = fs::read_to_string(&path).unwrap();
  let moved = text.replacen(r#""backend": "forkable""#, r#""backend": "forkable-other""#, 1);
  assert_ne!(moved, text);
  fs::write(&path, moved).unwrap();
  refused(home.ask().await.1);

  // Between turns: the metadata holds another login than the one the last request ran on.
  home.session(TaskProfile::Manager, "forkable", Some("native"));
  let tracking: &dyn RunTracking = home.tasks.queue.as_ref();
  let on = |login: &str| RequestIdentity {
    account_label: Some(login.to_string()),
    model: "m".to_string(),
  };
  tracking.record_request("s", on("one"));
  refused(home.ask().await.1);

  // Mid-turn: the running process is on another login and has made no request yet.
  let cfg = home.tasks.features.config.get().unwrap();
  let option = cfg.get_backend_option("forkable").unwrap().clone();
  let after = on("two");
  tracking.record_live_conversation(
    "s",
    LiveConversation {
      native_id: Some("native".to_string()),
      option,
      account_label: after.account_label.clone(),
    },
  );
  refused(home.ask().await.1);
  assert!(!home.marker().exists(), "a refusal started a process");

  tracking.record_request("s", after);
  home.run_script("cat");
  let (status, body) = home.ask().await;
  assert_eq!(status, StatusCode::OK, "{body}");
  assert!(body["answer"].as_str().unwrap().contains(crate::ask::LIVE_CALL));
}

#[tokio::test]
async fn an_answer_leaves_the_session_files_byte_identical() {
  let home = Home::new();
  home.session(TaskProfile::Manager, "forkable", Some("native"));
  home
    .tasks
    .features
    .store
    .append_chat_event("s", json!({"type": "user", "message": "task"}))
    .await
    .unwrap();
  home.run_script("cat");
  let store = &home.tasks.features.store;
  let files = [store.metadata_path("s"), store.chat_events_path("s")];
  let before = files.each_ref().map(|path| fs::read(path).unwrap());

  let (status, body) = home.ask().await;

  assert_eq!(status, StatusCode::OK, "{body}");
  assert!(body["answer"].as_str().unwrap().contains("why?"));
  assert!(!body["answer"].as_str().unwrap().contains(crate::ask::LIVE_CALL));
  assert_eq!(body["cache_hit"], json!(true));
  assert_eq!(files.each_ref().map(|path| fs::read(path).unwrap()), before);
}

impl Home {
  /// The fork's process id, once its script has written it.
  fn fork_pid(&self) -> Option<u32> {
    fs::read_to_string(self.marker()).unwrap_or_default().trim().parse().ok()
  }
}

#[tokio::test]
async fn a_cut_request_ends_the_fork_process() {
  let home = Arc::new(Home::new());
  home.session(TaskProfile::Manager, "forkable", Some("native"));
  home.run_script("exec sleep 30");
  let asking = tokio::spawn({
    let home = Arc::clone(&home);
    async move { home.ask().await }
  });
  let pid = loop {
    if let Some(pid) = home.fork_pid() {
      break pid;
    }
    tokio::time::sleep(Duration::from_millis(20)).await;
  };

  asking.abort();

  assert_ends(pid).await;
}

#[tokio::test]
async fn a_request_cut_before_its_spawn_returned_ends_the_fork_process() {
  let home = Home::new();
  home.session(TaskProfile::Manager, "forkable", Some("native"));
  home.run_script("exec sleep 30");
  let mut asking = Box::pin(home.ask());
  // Between two polls the request cannot learn that the spawn returned, so the fork starts unknown to it.
  let pid = 'spawn: loop {
    let answered = poll_fn(|cx| Poll::Ready(asking.as_mut().poll(cx).is_ready())).await;
    assert!(!answered, "the fork runs until the request is cut");
    // Stop waiting as soon as the child starts. Earlier route work may need another poll.
    let next_poll = tokio::time::Instant::now() + Duration::from_millis(200);
    loop {
      if let Some(pid) = home.fork_pid() {
        break 'spawn pid;
      }
      if tokio::time::Instant::now() >= next_poll {
        break;
      }
      tokio::time::sleep(Duration::from_millis(1)).await;
    }
  };

  drop(asking);

  assert_ends(pid).await;
}

/// Waits until the process `pid` has ended.
async fn assert_ends(pid: u32) {
  let gone = || {
    // A killed child that nobody has waited for yet is a zombie.
    fs::read_to_string(format!("/proc/{pid}/stat"))
      .map_or(true, |stat| stat.rsplit_once(')').is_some_and(|(_, rest)| rest.starts_with(" Z")))
  };
  for _ in 0..200 {
    if gone() {
      return;
    }
    tokio::time::sleep(Duration::from_millis(20)).await;
  }
  panic!("the fork still runs");
}

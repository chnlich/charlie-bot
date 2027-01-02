use crate::test_support::minutes_ago;
use std::path::Path;
use std::sync::Mutex;

use charliebot_backends::drivers::claude_code::claude_compaction;
use charliebot_backends::drivers::claude_code::claude_idle_compaction::IdleCompaction;
use charliebot_services::FeatureContext;
use charliebot_services::caller_identity::CallerIdentity;
use charliebot_store::layout;
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::run_records::{RunKind, RunOutcome, RunOutcomeKind, run_record_text};
use charliebot_store::trigger_files::{self, PendingTrigger, TriggerStatus};
use futures_util::FutureExt;
use serde_json::json;
use tokio::sync::oneshot;

use super::*;
use crate::completion::ArchiveAuthority;
use crate::master_queue::MasterQueue;
use crate::master_queue::tests::{
  MIXED_POOL, OPUS_POOL, OTHER_POOL_MEMBER, POOL_MEMBER, RecordedRun, idle_fire_instant,
  pool_config, pool_features, recording_runner, test_pool, usage_of,
};
use crate::{test_fixtures, test_support};

const CC: &str = "66666666-7777-8888-9999-000000000000";
const OPENCODE_CONFIG: &str = "backends:\n  options:\n    - id: opencode-main\n      label: OpenCode\n      type: opencode\n      model: synthetic-model\n";

type Runs = Arc<Mutex<Vec<RecordedRun>>>;

fn runs() -> Runs {
  Arc::new(Mutex::new(Vec::new()))
}

fn run_count(runs: &Runs) -> usize {
  runs.lock().unwrap().len()
}

/// The task objects over `features`, whose compaction runner records each run instead of starting Claude.
fn startup_runtime(features: &Arc<FeatureContext>, runs: &Runs) -> TaskRuntime {
  let pool = test_pool();
  let queue = Arc::new(MasterQueue::with_compaction_runner(
    Arc::clone(&pool),
    usage_of(features),
    recording_runner(Arc::clone(runs)),
  ));
  TaskRuntime::over_queue(Arc::clone(features), pool, queue)
}

/// Lets any compaction that the armed timers start finish, so that a check for no run is
/// meaningful. The recording runner does no I/O, so 50 ms is ample; a longer wait would
/// push each test past the 0.1 s unit-test limit.
async fn settle() {
  tokio::time::sleep(Duration::from_millis(50)).await;
}

async fn wait_for_runs(runs: &Runs, count: usize) {
  tokio::time::timeout(Duration::from_secs(10), async {
    while run_count(runs) < count {
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
  })
  .await
  .expect("the armed compaction runs");
}

/// A fixed-option `fable` manager session on the login `acct-a`. Its last round ran on `native`, and it holds
/// `tokens` of context with its last request at `request`.
async fn fixed_option_session(
  root: &Path,
  request_id: &str,
  native: &str,
  tokens: i64,
  request: UtcDateTime,
) -> (Arc<FeatureContext>, SessionMetadata) {
  let account_dir = root.join("account-a");
  test_fixtures::write_transcript(&account_dir, CC);
  let features = test_fixtures::claude_features(
    &root.join("home"),
    &test_fixtures::claude_config(Some(&account_dir)),
  );
  let created =
    test_fixtures::manager_session(&features, request_id, "fable", Some("acct-a"), CC).await;
  features.store.persist_cc_session_id(&created.id, CC, Some(native)).await.unwrap();
  test_fixtures::append_reading_and_request(&features, &created.id, tokens, &request.to_str())
    .await;
  let meta = features.store.get_session(&created.id).await.unwrap().unwrap();
  (features, meta)
}

/// A login-pool manager session on `claude-opus`, recorded on `POOL_MEMBER`. Its last round ran on `native`, and it
/// holds `tokens` of context with its last request at `request`.
async fn login_pool_session(
  root: &Path,
  request_id: &str,
  native: &str,
  tokens: i64,
  request: UtcDateTime,
) -> (Arc<FeatureContext>, SessionMetadata) {
  pool_session_on(root, request_id, OPUS_POOL, Some(POOL_MEMBER), native, tokens, request).await
}

/// A login-pool manager session on `backend`, recorded on `recorded` when it is given. The record may name a value the
/// config does not list. Its last round ran on `native`, and it holds `tokens` of context with its last request at
/// `request`.
async fn pool_session_on(
  root: &Path,
  request_id: &str,
  backend: &str,
  recorded: Option<&str>,
  native: &str,
  tokens: i64,
  request: UtcDateTime,
) -> (Arc<FeatureContext>, SessionMetadata) {
  let account_dir = root.join("account-a");
  test_fixtures::write_transcript(&account_dir, CC);
  let features =
    pool_features(&root.join("home"), &pool_config(&account_dir, &format!("[{POOL_MEMBER}]")));
  let created =
    test_fixtures::manager_session(&features, request_id, backend, Some("acct-a"), CC).await;
  if let Some(member) = recorded {
    model_pool::set_current_member(&features, &created.id, member).await.unwrap();
  }
  features.store.persist_cc_session_id(&created.id, CC, Some(native)).await.unwrap();
  test_fixtures::append_reading_and_request(&features, &created.id, tokens, &request.to_str())
    .await;
  let meta = features.store.get_session(&created.id).await.unwrap().unwrap();
  (features, meta)
}

#[test]
fn the_cache_window_mirrors_the_claude_cache_ttl() {
  assert_eq!(IDLE_CACHE_WINDOW, claude_compaction::CACHE_TTL);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_chat_log_written_after_the_clock_was_sampled_is_recent() {
  let root = tempfile::tempdir().unwrap();
  let (features, meta) = fixed_option_session(
    root.path(),
    "a_chat_log_written_after_the_clock_was_sampled_is_recent",
    "fable",
    120_000,
    minutes_ago(30),
  )
  .await;
  // A reattached live run appends to the log after the restart sampled `now`, so the log is newer than `now`.
  let written_later = SystemTime::now() + Duration::from_secs(60 * 60);
  let path = features.store.chat_events_path(&meta.id);
  std::fs::OpenOptions::new().write(true).open(&path).unwrap().set_modified(written_later).unwrap();
  let runtime = startup_runtime(&features, &runs());

  let recent = chat_log_within_window(&runtime, &meta.id, SystemTime::now())
    .expect("a chat log newer than the clock is not an error");

  assert!(recent);
}

#[tokio::test]
async fn startup_scan_runs_in_the_background_without_waiting_for_it() {
  let service = IdleCompactionStartupService::new(Late::new());
  let (started_tx, started_rx) = oneshot::channel();
  let (release_tx, release_rx) = oneshot::channel();
  let (finished_tx, mut finished_rx) = oneshot::channel();
  let scan = async move {
    started_tx.send(()).expect("the startup test waits for the scan");
    release_rx.await.expect("the startup test releases the scan");
    finished_tx.send(()).expect("the startup test waits for completion");
    Ok(())
  };

  assert!(
    service
      .start_scan(scan)
      .now_or_never()
      .expect("starting the scan does not wait for it")
      .is_ok()
  );
  started_rx.await.unwrap();
  assert!(matches!(finished_rx.try_recv(), Err(oneshot::error::TryRecvError::Empty)));

  release_tx.send(()).unwrap();
  finished_rx.await.unwrap();
  service.stop().await.unwrap();
}

#[tokio::test]
async fn stopping_cancels_a_running_startup_scan() {
  let service = IdleCompactionStartupService::new(Late::new());
  let (started_tx, started_rx) = oneshot::channel();
  let (finished_tx, finished_rx) = oneshot::channel::<()>();
  let scan = async move {
    let _finished_tx = finished_tx;
    started_tx.send(()).expect("the startup test waits for the scan");
    std::future::pending::<anyhow::Result<()>>().await
  };

  assert!(
    service
      .start_scan(scan)
      .now_or_never()
      .expect("starting the scan does not wait for it")
      .is_ok()
  );
  started_rx.await.unwrap();

  service.stop().await.unwrap();
  assert!(finished_rx.await.is_err(), "the cancelled scan drops its completion sender");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_returns_and_the_background_scan_arms_the_idle_session() {
  let root = tempfile::tempdir().unwrap();
  let (features, meta) = fixed_option_session(
    root.path(),
    "start_returns_and_the_background_scan_arms_the_idle_session",
    "fable",
    120_000,
    minutes_ago(30),
  )
  .await;
  let runs = runs();
  let late = Late::new();
  late.set(Arc::new(startup_runtime(&features, &runs)));
  let service = IdleCompactionStartupService::new(late);
  let context = ServiceContext {
    features: Arc::clone(&features),
    recovery_done: std::future::ready(()).boxed().shared(),
  };

  service.start(context).await.unwrap();
  // The scan waits for the port and then for the first session list.
  features.services.open_port();
  features.services.list_served();

  tokio::time::timeout(Duration::from_secs(10), async {
    while !IdleCompaction::shared().has_timer(&meta.id) {
      tokio::time::sleep(Duration::from_millis(5)).await;
    }
  })
  .await
  .expect("the background scan arms the idle session");
  assert_eq!(run_count(&runs), 0, "the idle delay has not passed, so nothing compacts yet");
  service.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_inside_the_idle_window_arms_the_remaining_delay_and_compacts_once() {
  let root = tempfile::tempdir().unwrap();
  let request = minutes_ago(30);
  let (features, meta) = fixed_option_session(
    root.path(),
    "a_restart_inside_the_idle_window_arms_the_remaining_delay_and_compacts_once",
    "fable",
    120_000,
    request,
  )
  .await;
  let runs = runs();
  arm_startup_timers(&startup_runtime(&features, &runs)).await.unwrap();

  assert!(IdleCompaction::shared().has_timer(&meta.id));
  settle().await;
  assert_eq!(run_count(&runs), 0, "the idle delay's remaining 24 minutes have not passed");
  let started = IdleCompaction::shared()
    .fire_at(&meta.id, idle_fire_instant(request))
    .unwrap()
    .expect("the idle conditions hold when the timer fires");
  started.await.unwrap();
  assert_eq!(run_count(&runs), 1);

  // The run's compaction is in the chat log now, so the next restart arms a timer that compacts nothing.
  let compacted = json!({"type": "context_compacted", "timestamp": UtcDateTime::now().to_str()});
  features.store.append_chat_event(&meta.id, compacted).await.unwrap();
  arm_startup_timers(&startup_runtime(&features, &runs)).await.unwrap();
  assert!(
    IdleCompaction::shared().fire_at(&meta.id, idle_fire_instant(request)).unwrap().is_none()
  );
  assert_eq!(run_count(&runs), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_login_pool_restart_inside_the_idle_window_compacts_once_on_its_recorded_member() {
  let root = tempfile::tempdir().unwrap();
  let request = minutes_ago(30);
  let (features, meta) = login_pool_session(
    root.path(),
    "a_login_pool_restart_inside_the_idle_window_compacts_once_on_its_recorded_member",
    POOL_MEMBER,
    120_000,
    request,
  )
  .await;
  let runs = runs();
  arm_startup_timers(&startup_runtime(&features, &runs)).await.unwrap();

  assert!(IdleCompaction::shared().has_timer(&meta.id));
  let started = IdleCompaction::shared()
    .fire_at(&meta.id, idle_fire_instant(request))
    .unwrap()
    .expect("the login-pool session on its recorded member passes every idle condition");
  started.await.unwrap();
  let [run]: [RecordedRun; 1] = runs.lock().unwrap().clone().try_into().unwrap();
  assert_eq!(
    (run.session_id.as_str(), run.account_label.as_str(), run.trigger.as_str()),
    (CC, "acct-a", "idle")
  );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_arms_a_pool_session_whose_recorded_member_is_a_pool_id_on_the_member_it_last_ran()
 {
  let root = tempfile::tempdir().unwrap();
  let request = minutes_ago(30);
  let (features, meta) = pool_session_on(
    root.path(),
    "a_restart_arms_a_pool_session_whose_recorded_member_is_a_pool_id_on_the_member_it_last_ran",
    MIXED_POOL,
    Some(OPUS_POOL),
    POOL_MEMBER,
    120_000,
    request,
  )
  .await;
  let runs = runs();
  arm_startup_timers(&startup_runtime(&features, &runs)).await.unwrap();

  assert!(IdleCompaction::shared().has_timer(&meta.id));
  let started = IdleCompaction::shared()
    .fire_at(&meta.id, idle_fire_instant(request))
    .unwrap()
    .expect("the session on the member it last ran on passes every idle condition");
  started.await.unwrap();
  let [run]: [RecordedRun; 1] = runs.lock().unwrap().clone().try_into().unwrap();
  assert_eq!(
    (run.session_id.as_str(), run.account_label.as_str(), run.trigger.as_str()),
    (CC, "acct-a", "idle")
  );
  // The record names the member the session last ran on, which is the member the timer's fire check resolves.
  let recorded = features.store.get_session(&meta.id).await.unwrap().unwrap();
  assert_eq!(recorded.extra(model_pool::POOL_MEMBER_FIELD), Some(&json!(POOL_MEMBER)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_arms_a_pool_session_with_no_recorded_member_on_the_member_it_last_ran() {
  let root = tempfile::tempdir().unwrap();
  let request = minutes_ago(30);
  let (features, meta) = pool_session_on(
    root.path(),
    "a_restart_arms_a_pool_session_with_no_recorded_member_on_the_member_it_last_ran",
    MIXED_POOL,
    None,
    POOL_MEMBER,
    120_000,
    request,
  )
  .await;
  let runs = runs();
  arm_startup_timers(&startup_runtime(&features, &runs)).await.unwrap();

  assert!(IdleCompaction::shared().has_timer(&meta.id));
  let started = IdleCompaction::shared()
    .fire_at(&meta.id, idle_fire_instant(request))
    .unwrap()
    .expect("the session on the member it last ran on passes every idle condition");
  started.await.unwrap();
  let [run]: [RecordedRun; 1] = runs.lock().unwrap().clone().try_into().unwrap();
  assert_eq!(
    (run.session_id.as_str(), run.account_label.as_str(), run.trigger.as_str()),
    (CC, "acct-a", "idle")
  );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_arms_no_timer_for_a_pool_session_whose_recorded_member_the_config_dropped() {
  let root = tempfile::tempdir().unwrap();
  // `OTHER_POOL_MEMBER` is listed by another pool only, so this pool no longer lists the member the session ran on.
  let (features, meta) = pool_session_on(
    root.path(),
    "a_restart_arms_no_timer_for_a_pool_session_whose_recorded_member_the_config_dropped",
    MIXED_POOL,
    Some(OTHER_POOL_MEMBER),
    OTHER_POOL_MEMBER,
    120_000,
    minutes_ago(30),
  )
  .await;
  let runs = runs();

  arm_startup_timers(&startup_runtime(&features, &runs))
    .await
    .expect("a dropped member skips its session, and the scan goes on");

  assert!(!IdleCompaction::shared().has_timer(&meta.id));
  settle().await;
  assert_eq!(run_count(&runs), 0);
  let recorded = features.store.get_session(&meta.id).await.unwrap().unwrap();
  assert_eq!(recorded.extra(model_pool::POOL_MEMBER_FIELD), Some(&json!(OTHER_POOL_MEMBER)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_between_the_idle_delay_and_the_cache_window_compacts_now_once() {
  let root = tempfile::tempdir().unwrap();
  let (features, _meta) = fixed_option_session(
    root.path(),
    "a_restart_between_the_idle_delay_and_the_cache_window_compacts_now_once",
    "fable",
    120_000,
    minutes_ago(56),
  )
  .await;
  let runs = runs();
  arm_startup_timers(&startup_runtime(&features, &runs)).await.unwrap();

  wait_for_runs(&runs, 1).await;
  settle().await;
  assert_eq!(run_count(&runs), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_in_the_window_with_too_few_tokens_compacts_nothing() {
  let root = tempfile::tempdir().unwrap();
  let (features, _meta) = fixed_option_session(
    root.path(),
    "a_restart_in_the_window_with_too_few_tokens_compacts_nothing",
    "fable",
    50_000,
    minutes_ago(56),
  )
  .await;
  let runs = runs();
  arm_startup_timers(&startup_runtime(&features, &runs)).await.unwrap();

  settle().await;
  assert_eq!(run_count(&runs), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_in_the_window_after_a_compaction_compacts_nothing() {
  let root = tempfile::tempdir().unwrap();
  let (features, meta) = fixed_option_session(
    root.path(),
    "a_restart_in_the_window_after_a_compaction_compacts_nothing",
    "fable",
    120_000,
    minutes_ago(56),
  )
  .await;
  let compacted = json!({"type": "context_compacted", "timestamp": UtcDateTime::now().to_str()});
  features.store.append_chat_event(&meta.id, compacted).await.unwrap();
  let runs = runs();
  arm_startup_timers(&startup_runtime(&features, &runs)).await.unwrap();

  settle().await;
  assert_eq!(run_count(&runs), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_in_the_window_of_an_archived_session_compacts_nothing() {
  let root = tempfile::tempdir().unwrap();
  let (features, meta) = fixed_option_session(
    root.path(),
    "a_restart_in_the_window_of_an_archived_session_compacts_nothing",
    "fable",
    120_000,
    minutes_ago(56),
  )
  .await;
  features.store.archive_session(&meta.id).await.unwrap();
  let runs = runs();
  arm_startup_timers(&startup_runtime(&features, &runs)).await.unwrap();

  assert!(!IdleCompaction::shared().has_timer(&meta.id));
  settle().await;
  assert_eq!(run_count(&runs), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_in_the_window_after_a_backend_switch_compacts_nothing() {
  let root = tempfile::tempdir().unwrap();
  let (features, _meta) = login_pool_session(
    root.path(),
    "a_restart_in_the_window_after_a_backend_switch_compacts_nothing",
    OTHER_POOL_MEMBER,
    120_000,
    minutes_ago(56),
  )
  .await;
  let runs = runs();
  arm_startup_timers(&startup_runtime(&features, &runs)).await.unwrap();

  settle().await;
  assert_eq!(run_count(&runs), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_past_the_cache_window_arms_no_timer_and_compacts_nothing() {
  let root = tempfile::tempdir().unwrap();
  let (features, meta) = fixed_option_session(
    root.path(),
    "a_restart_past_the_cache_window_arms_no_timer_and_compacts_nothing",
    "fable",
    120_000,
    minutes_ago(61),
  )
  .await;
  let runs = runs();
  arm_startup_timers(&startup_runtime(&features, &runs)).await.unwrap();

  assert!(!IdleCompaction::shared().has_timer(&meta.id));
  settle().await;
  assert_eq!(run_count(&runs), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_skips_a_session_that_a_run_is_driving() {
  let root = tempfile::tempdir().unwrap();
  let (features, meta) = fixed_option_session(
    root.path(),
    "a_restart_skips_a_session_that_a_run_is_driving",
    "fable",
    120_000,
    minutes_ago(30),
  )
  .await;
  let runs = runs();
  let runtime = startup_runtime(&features, &runs);
  runtime.adapter.mark_driven_for_test(&meta.id);
  arm_startup_timers(&runtime).await.unwrap();

  assert!(!IdleCompaction::shared().has_timer(&meta.id));
  settle().await;
  assert_eq!(run_count(&runs), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_skips_a_session_with_a_queued_or_running_turn() {
  let root = tempfile::tempdir().unwrap();
  let (features, meta) = fixed_option_session(
    root.path(),
    "a_restart_skips_a_session_with_a_queued_or_running_turn",
    "fable",
    120_000,
    minutes_ago(30),
  )
  .await;
  let runs = runs();
  let runtime = startup_runtime(&features, &runs);
  assert!(runtime.queue.reserve_idle_compaction(&meta.id));
  arm_startup_timers(&runtime).await.unwrap();

  assert!(!IdleCompaction::shared().has_timer(&meta.id));
  settle().await;
  assert_eq!(run_count(&runs), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_skips_a_worker_session() {
  let root = tempfile::tempdir().unwrap();
  let account_dir = root.path().join("account-a");
  test_fixtures::write_transcript(&account_dir, CC);
  let features = test_fixtures::claude_features(
    &root.path().join("home"),
    &test_fixtures::claude_config(Some(&account_dir)),
  );
  let parent = test_fixtures::manager_session(
    &features,
    "a_restart_skips_a_worker_session",
    "fable",
    Some("acct-a"),
    CC,
  )
  .await;
  let worker = test_fixtures::dispatched_worker_session(
    &features,
    &parent.id,
    "a_restart_skips_a_worker_session-worker",
    "worker",
    root.path().to_str().unwrap(),
  )
  .await;
  // The worker is otherwise a candidate: its backend is `fable`, and its last round ran on `fable`.
  features.store.persist_cc_session_id(&worker.id, CC, Some("fable")).await.unwrap();
  test_fixtures::append_reading_and_request(
    &features,
    &worker.id,
    120_000,
    &minutes_ago(30).to_str(),
  )
  .await;
  let runs = runs();
  arm_startup_timers(&startup_runtime(&features, &runs)).await.unwrap();

  assert!(!IdleCompaction::shared().has_timer(&worker.id));
  settle().await;
  assert_eq!(run_count(&runs), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_skips_a_session_on_a_backend_without_idle_compaction() {
  let root = tempfile::tempdir().unwrap();
  let features = test_fixtures::features_with(
    &root.path().join("home"),
    root.path(),
    OPENCODE_CONFIG,
    |hooks| {
      charliebot_backends::drivers::opencode::register(hooks)?;
      model_pool::register(hooks)
    },
  );
  let meta = test_fixtures::manager_session(
    &features,
    "a_restart_skips_a_session_on_a_backend_without_idle_compaction",
    "opencode-main",
    None,
    CC,
  )
  .await;
  features.store.persist_cc_session_id(&meta.id, CC, Some("opencode-main")).await.unwrap();
  test_fixtures::append_reading_and_request(
    &features,
    &meta.id,
    120_000,
    &minutes_ago(30).to_str(),
  )
  .await;
  let runs = runs();
  arm_startup_timers(&startup_runtime(&features, &runs)).await.unwrap();

  assert!(!IdleCompaction::shared().has_timer(&meta.id));
  settle().await;
  assert_eq!(run_count(&runs), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_arriving_user_message_disarms_a_startup_timer() {
  let root = tempfile::tempdir().unwrap();
  let request = minutes_ago(30);
  let (features, meta) = fixed_option_session(
    root.path(),
    "an_arriving_user_message_disarms_a_startup_timer",
    "fable",
    120_000,
    request,
  )
  .await;
  let runs = runs();
  arm_startup_timers(&startup_runtime(&features, &runs)).await.unwrap();
  assert!(IdleCompaction::shared().has_timer(&meta.id));

  features.hooks.settle_idle_compaction(&meta.id).await.unwrap();

  assert!(!IdleCompaction::shared().has_timer(&meta.id));
  assert!(
    IdleCompaction::shared().fire_at(&meta.id, idle_fire_instant(request)).unwrap().is_none()
  );
  assert_eq!(run_count(&runs), 0);
}

/// The Claude transcript of `cc_session_id` in the login directory `config_dir`: one main-thread request at `request`
/// that held `tokens` of context.
fn write_request_transcript(
  config_dir: &Path,
  cc_session_id: &str,
  tokens: i64,
  request: UtcDateTime,
) {
  let path = config_dir.join("projects/synthetic-project").join(format!("{cc_session_id}.jsonl"));
  std::fs::create_dir_all(path.parent().unwrap()).unwrap();
  let row = json!({
    "type": "assistant",
    "timestamp": request.to_str(),
    "message": {"usage": {"input_tokens": tokens, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0}},
  });
  std::fs::write(path, format!("{row}\n")).unwrap();
}

/// Writes a run record of `kind` on `session_id` that resumes the Claude session `CC` on the option `fable`, started
/// `minutes` ago. The run directory exists, so a repo-less run resumes in it.
fn write_worker_run(
  features: &FeatureContext,
  session_id: &str,
  run_id: &str,
  kind: RunKind,
  review_of: Option<&str>,
  worktree: Option<&Path>,
  minutes: i64,
) {
  let mut run = test_fixtures::run_record(session_id, run_id, kind);
  run.backend = Some("fable".to_string());
  run.native_session_id = Some(CC.to_string());
  run.review_of_run_id = review_of.map(str::to_string);
  run.worktree_path = worktree.map(|path| path.to_string_lossy().into_owned());
  run.started_at = Some(minutes_ago(minutes));
  std::fs::create_dir_all(features.store.run_dir(session_id, run_id)).unwrap();
  std::fs::write(features.store.run_metadata_path(session_id, run_id), run_record_text(&run))
    .unwrap();
}

/// Leaves a pending trigger in the session directory, which keeps the worker's task waiting on a wake.
fn write_pending_trigger(features: &FeatureContext, session_id: &str) {
  let trigger = PendingTrigger {
    delegate: None,
    delegate_claimed_at: None,
    id: "7f0c6b2a-3d1e-4c5b-9a8f-2e1d0c9b8a71".to_string(),
    session_id: session_id.to_string(),
    fire_at: UtcDateTime::from(UtcDateTime::now().into_inner() + time::Duration::hours(2)),
    message: "wake".to_string(),
    created_at: UtcDateTime::now(),
    status: TriggerStatus::Pending,
    fired_at: None,
    watch_targets: Vec::new(),
    fire_reason: None,
    renewed_at: Vec::new(),
  };
  trigger_files::write_trigger(&features.store.session_dir(session_id), &trigger).unwrap();
}

/// A worker whose latest run, a Work run, paused it on a pending trigger. The run resumes the Claude session `CC`,
/// which held `tokens` of context at its last request `request`, and runs in `worktree` or, without one, in its run
/// directory.
async fn paused_worker(
  root: &Path,
  request_id: &str,
  tokens: i64,
  request: UtcDateTime,
  worktree: Option<&Path>,
) -> (Arc<FeatureContext>, SessionMetadata) {
  let account_dir = root.join("account-a");
  write_request_transcript(&account_dir, CC, tokens, request);
  let features = test_fixtures::claude_features(
    &root.join("home"),
    &test_fixtures::claude_config(Some(&account_dir)),
  );
  let parent =
    test_fixtures::manager_session(&features, request_id, "fable", Some("acct-a"), CC).await;
  let worker = test_fixtures::dispatched_worker_session(
    &features,
    &parent.id,
    &format!("{request_id}-worker"),
    "worker",
    root.to_str().unwrap(),
  )
  .await;
  write_worker_run(&features, &worker.id, "work-run", RunKind::Work, None, worktree, 45);
  write_pending_trigger(&features, &worker.id);
  let meta = features.store.get_session(&worker.id).await.unwrap().unwrap();
  (features, meta)
}

/// Checks that the worker's armed timer waits out the idle delay, fires it at `request` plus that delay, and returns
/// the runs the fired timer started.
async fn fire_armed_worker(
  runs: &Runs,
  session_id: &str,
  request: UtcDateTime,
) -> Vec<RecordedRun> {
  assert!(IdleCompaction::shared().has_timer(session_id));
  settle().await;
  assert_eq!(run_count(runs), 0, "the idle delay's remaining minutes have not passed");
  let started = IdleCompaction::shared()
    .fire_at(session_id, idle_fire_instant(request))
    .unwrap()
    .expect("the worker's conditions hold when the timer fires");
  started.await.unwrap();
  std::mem::take(&mut *runs.lock().unwrap())
}

/// Runs the restart's arm over `features`, then fires the worker's timer as `fire_armed_worker` does.
async fn arm_and_fire_worker(
  features: &Arc<FeatureContext>,
  session_id: &str,
  request: UtcDateTime,
) -> Vec<RecordedRun> {
  let runs = runs();
  arm_startup_timers(&startup_runtime(features, &runs)).await.unwrap();
  fire_armed_worker(&runs, session_id, request).await
}

/// Runs the worker turn end's arm over `features`, as `after_worker_run` does when the run pauses on its trigger,
/// then fires the worker's timer as `fire_armed_worker` does.
async fn turn_end_and_fire_worker(
  features: &Arc<FeatureContext>,
  session_id: &str,
  request: UtcDateTime,
) -> Vec<RecordedRun> {
  let runs = runs();
  let runtime = startup_runtime(features, &runs);
  worker_idle_compaction::arm_paused_worker(&runtime.adapter, session_id).await.unwrap();
  fire_armed_worker(&runs, session_id, request).await
}

/// A worker whose latest run, a repo-less Work run, paused it on a pending trigger. The run names the pool `OPUS_POOL`
/// and no member, as a run recorded before its pool named a member does. The run resumes the Claude session `CC` in its
/// run directory, `request` is the session's last request, and the session's last round ran on `native`. The pool lists
/// `opus_members`.
async fn paused_pool_worker(
  root: &Path,
  request_id: &str,
  request: UtcDateTime,
  opus_members: &str,
  native: &str,
) -> (Arc<FeatureContext>, SessionMetadata) {
  let account_dir = root.join("account-a");
  write_request_transcript(&account_dir, CC, 120_000, request);
  let features = pool_features(&root.join("home"), &pool_config(&account_dir, opus_members));
  let parent =
    test_fixtures::manager_session(&features, request_id, OPUS_POOL, Some("acct-a"), CC).await;
  let worker = test_fixtures::dispatched_worker_session(
    &features,
    &parent.id,
    &format!("{request_id}-worker"),
    "worker",
    root.to_str().unwrap(),
  )
  .await;
  let mut run = test_fixtures::run_record(&worker.id, "work-run", RunKind::Work);
  run.backend = Some(OPUS_POOL.to_string());
  run.native_session_id = Some(CC.to_string());
  run.started_at = Some(minutes_ago(45));
  std::fs::create_dir_all(features.store.run_dir(&worker.id, "work-run")).unwrap();
  std::fs::write(features.store.run_metadata_path(&worker.id, "work-run"), run_record_text(&run))
    .unwrap();
  features.store.persist_native_backend(&worker.id, native).await.unwrap();
  write_pending_trigger(&features, &worker.id);
  let meta = features.store.get_session(&worker.id).await.unwrap().unwrap();
  (features, meta)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_arms_a_paused_worker_whose_run_names_a_pool_on_the_member_it_last_ran() {
  let root = tempfile::tempdir().unwrap();
  let request = minutes_ago(30);
  // The pool's next pick is `POOL_MEMBER`, but the session's Claude conversation last ran on `OTHER_POOL_MEMBER`.
  let members = format!("[{POOL_MEMBER}, {OTHER_POOL_MEMBER}]");
  let (features, worker) = paused_pool_worker(
    root.path(),
    "a_restart_arms_a_paused_worker_whose_run_names_a_pool_on_the_member_it_last_ran",
    request,
    &members,
    OTHER_POOL_MEMBER,
  )
  .await;

  let recorded = arm_and_fire_worker(&features, &worker.id, request).await;

  let [run]: [RecordedRun; 1] = recorded.try_into().unwrap();
  assert_eq!((run.session_id.as_str(), run.account_label.as_str()), (CC, "acct-a"));
  assert_eq!(
    run.model, "claude-fable-5-1",
    "the compaction runs on the member the conversation last ran on"
  );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_arms_a_paused_worker_in_its_worktree_and_compacts_once_when_its_timer_fires() {
  let root = tempfile::tempdir().unwrap();
  let worktree = root.path().join("worktree");
  std::fs::create_dir_all(&worktree).unwrap();
  let request = minutes_ago(30);
  let (features, worker) = paused_worker(
    root.path(),
    "a_restart_arms_a_paused_worker_in_its_worktree_and_compacts_once_when_its_timer_fires",
    120_000,
    request,
    Some(&worktree),
  )
  .await;

  let recorded = arm_and_fire_worker(&features, &worker.id, request).await;

  assert_eq!(recorded.len(), 1);
  assert_eq!(
    recorded[0].session_id, CC,
    "the compaction resumes the Claude session of the worker's run"
  );
  assert_eq!(recorded[0].cwd, worktree);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_arms_a_paused_repo_less_worker_in_its_run_directory() {
  let root = tempfile::tempdir().unwrap();
  let request = minutes_ago(30);
  let (features, worker) = paused_worker(
    root.path(),
    "a_restart_arms_a_paused_repo_less_worker_in_its_run_directory",
    120_000,
    request,
    None,
  )
  .await;
  let run_dir = features.store.run_dir(&worker.id, "work-run");

  let recorded = arm_and_fire_worker(&features, &worker.id, request).await;

  assert_eq!(recorded.len(), 1);
  assert_eq!(recorded[0].cwd, run_dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_arms_a_paused_review_in_the_worktree_of_the_work_run_it_reviews() {
  let root = tempfile::tempdir().unwrap();
  let worktree = root.path().join("worktree");
  std::fs::create_dir_all(&worktree).unwrap();
  let request = minutes_ago(30);
  let (features, worker) = paused_worker(
    root.path(),
    "a_restart_arms_a_paused_review_in_the_worktree_of_the_work_run_it_reviews",
    120_000,
    request,
    Some(&worktree),
  )
  .await;
  write_worker_run(&features, &worker.id, "review-run", RunKind::Review, Some("work-run"), None, 5);

  let recorded = arm_and_fire_worker(&features, &worker.id, request).await;

  assert_eq!(recorded.len(), 1);
  assert_eq!(recorded[0].cwd, worktree);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_arms_no_timer_for_a_worker_without_a_pending_trigger() {
  let root = tempfile::tempdir().unwrap();
  let request = minutes_ago(30);
  let (features, worker) = paused_worker(
    root.path(),
    "a_restart_arms_no_timer_for_a_worker_without_a_pending_trigger",
    120_000,
    request,
    None,
  )
  .await;
  std::fs::remove_dir_all(layout::triggers_dir(&features.store.session_dir(&worker.id))).unwrap();
  let runs = runs();

  arm_startup_timers(&startup_runtime(&features, &runs)).await.unwrap();

  assert!(!IdleCompaction::shared().has_timer(&worker.id));
  settle().await;
  assert_eq!(run_count(&runs), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_between_the_idle_delay_and_the_cache_window_compacts_a_paused_worker_now() {
  let root = tempfile::tempdir().unwrap();
  let (features, _worker) = paused_worker(
    root.path(),
    "a_restart_between_the_idle_delay_and_the_cache_window_compacts_a_paused_worker_now",
    120_000,
    minutes_ago(56),
    None,
  )
  .await;
  let runs = runs();

  arm_startup_timers(&startup_runtime(&features, &runs)).await.unwrap();

  wait_for_runs(&runs, 1).await;
  settle().await;
  assert_eq!(run_count(&runs), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_past_the_cache_window_arms_no_timer_for_a_paused_worker() {
  let root = tempfile::tempdir().unwrap();
  let (features, worker) = paused_worker(
    root.path(),
    "a_restart_past_the_cache_window_arms_no_timer_for_a_paused_worker",
    120_000,
    minutes_ago(61),
    None,
  )
  .await;
  let runs = runs();

  arm_startup_timers(&startup_runtime(&features, &runs)).await.unwrap();

  assert!(!IdleCompaction::shared().has_timer(&worker.id));
  settle().await;
  assert_eq!(run_count(&runs), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_turn_end_with_a_pending_trigger_arms_the_idle_delay_and_compacts_once() {
  let root = tempfile::tempdir().unwrap();
  let worktree = root.path().join("worktree");
  std::fs::create_dir_all(&worktree).unwrap();
  let request = minutes_ago(30);
  let (features, worker) = paused_worker(
    root.path(),
    "a_worker_turn_end_with_a_pending_trigger_arms_the_idle_delay_and_compacts_once",
    120_000,
    request,
    Some(&worktree),
  )
  .await;

  let recorded = turn_end_and_fire_worker(&features, &worker.id, request).await;

  assert_eq!(recorded.len(), 1);
  assert_eq!(recorded[0].cwd, worktree);
}

/// An Opus work run writes a five-minute cache, which is gone at the idle deadline. The same worker on another family
/// compacts (the test above).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_turn_end_on_an_opus_work_run_arms_no_timer() {
  let root = tempfile::tempdir().unwrap();
  let (features, worker) = paused_worker(
    root.path(),
    "a_worker_turn_end_on_an_opus_work_run_arms_no_timer",
    120_000,
    minutes_ago(30),
    None,
  )
  .await;
  let config = root.path().join("home/config.yaml");
  let body = std::fs::read_to_string(&config).unwrap();
  std::fs::write(&config, body.replace("claude-fable-5-1", "claude-opus-5-6")).unwrap();
  let runtime = startup_runtime(&features, &runs());

  worker_idle_compaction::arm_paused_worker(&runtime.adapter, &worker.id).await.unwrap();

  assert!(!IdleCompaction::shared().has_timer(&worker.id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_turn_end_without_a_pending_trigger_arms_no_timer() {
  let root = tempfile::tempdir().unwrap();
  let (features, worker) = paused_worker(
    root.path(),
    "a_worker_turn_end_without_a_pending_trigger_arms_no_timer",
    120_000,
    minutes_ago(30),
    None,
  )
  .await;
  std::fs::remove_dir_all(layout::triggers_dir(&features.store.session_dir(&worker.id))).unwrap();
  let runs = runs();
  let runtime = startup_runtime(&features, &runs);

  worker_idle_compaction::arm_paused_worker(&runtime.adapter, &worker.id).await.unwrap();

  assert!(!IdleCompaction::shared().has_timer(&worker.id));
  settle().await;
  assert_eq!(run_count(&runs), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_turn_end_below_the_compaction_threshold_compacts_nothing() {
  let root = tempfile::tempdir().unwrap();
  let request = minutes_ago(30);
  let (features, worker) = paused_worker(
    root.path(),
    "a_worker_turn_end_below_the_compaction_threshold_compacts_nothing",
    50_000,
    request,
    None,
  )
  .await;
  let runs = runs();
  let runtime = startup_runtime(&features, &runs);

  worker_idle_compaction::arm_paused_worker(&runtime.adapter, &worker.id).await.unwrap();

  assert!(
    IdleCompaction::shared().fire_at(&worker.id, idle_fire_instant(request)).unwrap().is_none()
  );
  assert_eq!(run_count(&runs), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_cancel_disarms_its_armed_idle_compaction() {
  let root = tempfile::tempdir().unwrap();
  let request = minutes_ago(30);
  let (features, worker) = paused_worker(
    root.path(),
    "a_worker_cancel_disarms_its_armed_idle_compaction",
    120_000,
    request,
    None,
  )
  .await;
  let runs = runs();
  let runtime = startup_runtime(&features, &runs);
  worker_idle_compaction::arm_paused_worker(&runtime.adapter, &worker.id).await.unwrap();
  assert!(IdleCompaction::shared().has_timer(&worker.id));

  let tasks = test_support::task_runtime_over(Arc::clone(&features));
  tasks
    .completion
    .cancel_task(&worker.id, "cancel-worker-timer", "stop", &CallerIdentity::Operator)
    .await
    .unwrap();

  assert!(!IdleCompaction::shared().has_timer(&worker.id));
  assert!(
    IdleCompaction::shared().fire_at(&worker.id, idle_fire_instant(request)).unwrap().is_none()
  );
  settle().await;
  assert_eq!(run_count(&runs), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_archive_disarms_its_armed_idle_compaction() {
  let root = tempfile::tempdir().unwrap();
  let request = minutes_ago(30);
  let (features, worker) = paused_worker(
    root.path(),
    "a_worker_archive_disarms_its_armed_idle_compaction",
    120_000,
    request,
    None,
  )
  .await;
  let runs = runs();
  let runtime = startup_runtime(&features, &runs);
  worker_idle_compaction::arm_paused_worker(&runtime.adapter, &worker.id).await.unwrap();
  assert!(IdleCompaction::shared().has_timer(&worker.id));

  let tasks = test_support::task_runtime_over(Arc::clone(&features));
  // A paused worker's run has ended, so its terminal outcome lets the archive pass the run check.
  tasks
    .dispatch
    .finish_run(&worker.id, "work-run", RunOutcome::new(RunOutcomeKind::Success))
    .await
    .unwrap();
  tasks
    .completion
    .archive_subtree(&worker.id, None, "archived", &[], &[], &ArchiveAuthority::Operator)
    .await
    .unwrap();

  assert!(!IdleCompaction::shared().has_timer(&worker.id));
  assert!(
    IdleCompaction::shared().fire_at(&worker.id, idle_fire_instant(request)).unwrap().is_none()
  );
  settle().await;
  assert_eq!(run_count(&runs), 0);
}

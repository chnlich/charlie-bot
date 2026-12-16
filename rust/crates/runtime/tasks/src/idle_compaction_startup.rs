//! The server-start arm of idle compaction. A restart finds each Claude manager session that a round left idle, and arms
//! its idle timer from the session's stored last request time, as the round's end would have armed it.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::Context;
use charliebot_agents::model_pool;
use charliebot_core::config::CharlieBotConfig;
use charliebot_services::Late;
use charliebot_services::hooks::{Phase, Service, ServiceContext};
use charliebot_store::metadata::{SessionMetadata, SessionStatus, TaskProfile};
use futures_util::future::BoxFuture;

use crate::task_runtime::TaskRuntime;

/// The age past which a request's cache has expired. It mirrors the Claude compaction's cache TTL, which this crate
/// cannot name in production code; a test pins the two equal.
pub const IDLE_CACHE_WINDOW: Duration = Duration::from_secs(60 * 60);

/// The margin past `IDLE_CACHE_WINDOW` beyond which a chat log holds no live request: the log is appended on every
/// request, so a log untouched for longer than the window plus this margin predates any request inside the window.
const CHAT_LOG_SLACK: Duration = Duration::from_secs(5 * 60);

/// The service that arms the idle timers of the sessions a restart found idle, once the server is ready.
pub struct IdleCompactionStartupService {
  runtime: Late<TaskRuntime>,
}

impl IdleCompactionStartupService {
  /// The service over the task objects it arms through.
  pub fn new(runtime: Late<TaskRuntime>) -> Self {
    Self { runtime }
  }
}

impl Service for IdleCompactionStartupService {
  fn name(&self) -> &'static str {
    "idle_compaction_startup"
  }

  fn phase(&self) -> Phase {
    Phase::Ready
  }

  fn start<'a>(&'a self, _context: ServiceContext) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      // A failed scan leaves the timers unarmed until the sessions' next rounds; the server keeps starting.
      if let Err(error) = arm_startup_timers(&self.runtime.get()).await {
        tracing::error!(error = ?error, "idle_compaction_startup_failed");
      }
      Ok(())
    })
  }

  fn stop<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async { Ok(()) })
  }
}

/// Arms the idle timers of the Claude manager sessions that are idle now. A session whose own check fails logs a
/// warning and is skipped; the scan fails only when the config or the session list cannot be read.
pub async fn arm_startup_timers(runtime: &TaskRuntime) -> anyhow::Result<()> {
  let cfg = runtime.features.config.get()?;
  let now = SystemTime::now();
  for meta in runtime.features.store.list_sessions_readonly(SessionStatus::Active)? {
    if let Err(error) = arm_session(runtime, &cfg, now, &meta).await {
      tracing::warn!(session_id = %meta.id, error = ?error, "idle_compaction_startup_session_skipped");
    }
  }
  Ok(())
}

/// Arms `meta`'s idle timer when it is a Claude manager session that last ran on its current member and is idle now.
async fn arm_session(
  runtime: &TaskRuntime,
  cfg: &Arc<CharlieBotConfig>,
  now: SystemTime,
  meta: &SessionMetadata,
) -> anyhow::Result<()> {
  if meta.profile != TaskProfile::Manager || meta.backend.is_empty() {
    return Ok(());
  }
  if meta.cc_session_id.as_deref().is_none_or(str::is_empty) {
    return Ok(());
  }
  let member = model_pool::current_member_id(cfg, meta)?;
  let option = cfg.get_backend_option(&member).with_context(|| format!("backend option {member} is not configured"))?;
  let lifecycle = runtime.features.hooks.lifecycle_for(&option.backend_type)?;
  // A session whose last round ran on another member was switched before the restart: its cache is on that member.
  if !lifecycle.supports_idle_compaction() || meta.native_backend.as_deref() != Some(member.as_str()) {
    return Ok(());
  }
  if runtime.queue.session_is_busy(&meta.id) || runtime.adapter.drives_session(&meta.id) {
    return Ok(());
  }
  if !chat_log_within_window(runtime, &meta.id, now)? {
    return Ok(());
  }
  runtime
    .queue
    .arm_idle_for_session(Arc::clone(&runtime.features), Arc::clone(cfg), &meta.id, &meta.backend, &member)
    .await
}

/// Whether the session's chat log was written recently enough to hold a request inside the cache window. A session
/// without a chat log has no request to arm from.
fn chat_log_within_window(runtime: &TaskRuntime, session_id: &str, now: SystemTime) -> anyhow::Result<bool> {
  let path = runtime.features.store.chat_events_path(session_id);
  let modified = match std::fs::metadata(&path) {
    Ok(metadata) => metadata.modified()?,
    Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
    Err(error) => return Err(error).with_context(|| format!("reading the chat log at {}", path.display())),
  };
  let age = now.duration_since(modified).context("the chat log is newer than the clock")?;
  Ok(age <= IDLE_CACHE_WINDOW + CHAT_LOG_SLACK)
}

#[cfg(test)]
mod tests {
  use std::path::Path;
  use std::sync::Mutex;

  use charliebot_backends::drivers::claude_code::claude_compaction;
  use charliebot_backends::drivers::claude_code::claude_idle_compaction::IdleCompaction;
  use charliebot_services::FeatureContext;
  use charliebot_store::metadata::UtcDateTime;
  use serde_json::json;

  use super::*;
  use crate::master_queue::MasterQueue;
  use crate::master_queue::tests::{
    OPUS_POOL, OTHER_POOL_MEMBER, POOL_MEMBER, RecordedRun, idle_fire_instant, pool_config, pool_features,
    recording_runner, test_pool, usage_of,
  };
  use crate::test_fixtures;

  const CC: &str = "66666666-7777-8888-9999-000000000000";
  const OPENCODE_CONFIG: &str = "backends:\n  options:\n    - id: opencode-main\n      label: OpenCode\n      type: opencode\n      model: synthetic-model\n";

  type Runs = Arc<Mutex<Vec<RecordedRun>>>;

  fn runs() -> Runs {
    Arc::new(Mutex::new(Vec::new()))
  }

  fn run_count(runs: &Runs) -> usize {
    runs.lock().unwrap().len()
  }

  /// The instant `minutes` before now: the last request of a session restarted that long after it.
  fn minutes_ago(minutes: i64) -> UtcDateTime {
    UtcDateTime::from(UtcDateTime::now().into_inner() - time::Duration::minutes(minutes))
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
    let features =
      test_fixtures::claude_features(&root.join("home"), &test_fixtures::claude_config(Some(&account_dir)));
    let created = test_fixtures::manager_session(&features, request_id, "fable", Some("acct-a"), CC).await;
    features.store.persist_cc_session_id(&created.id, CC, Some(native)).await.unwrap();
    test_fixtures::append_reading_and_request(&features, &created.id, tokens, &request.to_str()).await;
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
    let account_dir = root.join("account-a");
    test_fixtures::write_transcript(&account_dir, CC);
    let features = pool_features(&root.join("home"), &pool_config(&account_dir, &format!("[{POOL_MEMBER}]")));
    let created = test_fixtures::manager_session(&features, request_id, OPUS_POOL, Some("acct-a"), CC).await;
    model_pool::set_current_member(&features, &created.id, POOL_MEMBER).await.unwrap();
    features.store.persist_cc_session_id(&created.id, CC, Some(native)).await.unwrap();
    test_fixtures::append_reading_and_request(&features, &created.id, tokens, &request.to_str()).await;
    let meta = features.store.get_session(&created.id).await.unwrap().unwrap();
    (features, meta)
  }

  #[test]
  fn the_cache_window_mirrors_the_claude_cache_ttl() {
    assert_eq!(IDLE_CACHE_WINDOW, claude_compaction::CACHE_TTL);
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
    assert!(IdleCompaction::shared().fire_at(&meta.id, idle_fire_instant(request)).unwrap().is_none());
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
    assert_eq!((run.session_id.as_str(), run.account_label.as_str(), run.trigger.as_str()), (CC, "acct-a", "idle"));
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
    let features =
      test_fixtures::claude_features(&root.path().join("home"), &test_fixtures::claude_config(Some(&account_dir)));
    let parent =
      test_fixtures::manager_session(&features, "a_restart_skips_a_worker_session", "fable", Some("acct-a"), CC).await;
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
    test_fixtures::append_reading_and_request(&features, &worker.id, 120_000, &minutes_ago(30).to_str()).await;
    let runs = runs();
    arm_startup_timers(&startup_runtime(&features, &runs)).await.unwrap();

    assert!(!IdleCompaction::shared().has_timer(&worker.id));
    settle().await;
    assert_eq!(run_count(&runs), 0);
  }

  #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
  async fn a_restart_skips_a_session_on_a_backend_without_idle_compaction() {
    let root = tempfile::tempdir().unwrap();
    let features = test_fixtures::features_with(&root.path().join("home"), root.path(), OPENCODE_CONFIG, |hooks| {
      charliebot_backends::drivers::opencode::register(hooks)?;
      model_pool::register(hooks)
    });
    let meta = test_fixtures::manager_session(
      &features,
      "a_restart_skips_a_session_on_a_backend_without_idle_compaction",
      "opencode-main",
      None,
      CC,
    )
    .await;
    features.store.persist_cc_session_id(&meta.id, CC, Some("opencode-main")).await.unwrap();
    test_fixtures::append_reading_and_request(&features, &meta.id, 120_000, &minutes_ago(30).to_str()).await;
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
    let (features, meta) =
      fixed_option_session(root.path(), "an_arriving_user_message_disarms_a_startup_timer", "fable", 120_000, request)
        .await;
    let runs = runs();
    arm_startup_timers(&startup_runtime(&features, &runs)).await.unwrap();
    assert!(IdleCompaction::shared().has_timer(&meta.id));

    features.hooks.settle_idle_compaction(&meta.id).await.unwrap();

    assert!(!IdleCompaction::shared().has_timer(&meta.id));
    assert!(IdleCompaction::shared().fire_at(&meta.id, idle_fire_instant(request)).unwrap().is_none());
    assert_eq!(run_count(&runs), 0);
  }
}
